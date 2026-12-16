use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    routing::post,
    Router,
};
use ququ_coordinator::{valid_event, Timestamp};
use serde_json::Value;
mod coordinator;
mod kubernetes;
use coordinator::Coordinator;
use kubernetes::Kubernetes;
use std::{
    env,
    error::Error,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

type AnyError = Box<dyn Error + Send + Sync>;
struct App {
    coordinator: Coordinator<Kubernetes>,
    repository: String,
    secret: Vec<u8>,
}
impl App {
    async fn step(&self) -> Result<(), AnyError> {
        self.coordinator.step(now()?).await
    }
}
fn now() -> Result<Timestamp, AnyError> {
    Ok(Timestamp(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
    ))
}
async fn webhook(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> StatusCode {
    if !valid_event(&app.secret, &headers, &body, &app.repository) {
        return StatusCode::UNAUTHORIZED;
    }
    let Some(delivery) = headers
        .get("x-forgejo-delivery")
        .or_else(|| headers.get("x-gitea-delivery"))
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty() && v.len() <= 128)
    else {
        return StatusCode::BAD_REQUEST;
    };
    match app.coordinator.deliver(delivery).await {
        Ok(()) => StatusCode::ACCEPTED,
        Err(e) => {
            eprintln!("unable to persist event: {e}");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}
#[tokio::main]
async fn main() -> Result<(), AnyError> {
    let secret = std::fs::read(env::var("WEBHOOK_SECRET_FILE")?)?;
    if secret.len() < 32 {
        return Err("webhook secret must be at least 32 bytes".into());
    }
    let kube_ca = std::fs::read("/var/run/secrets/kubernetes.io/serviceaccount/ca.crt")?;
    let http = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(&kube_ca)?)
        .timeout(Duration::from_secs(10))
        .build()?;
    let job_template: Value =
        serde_json::from_slice(&std::fs::read(env::var("QUQU_JOB_TEMPLATE")?)?)?;
    let namespace = env::var("QUQU_NAMESPACE")?;
    let job_name = env::var("QUQU_JOB_NAME")?;
    if job_template
        .pointer("/metadata/name")
        .and_then(Value::as_str)
        != Some(job_name.as_str())
        || job_template
            .pointer("/metadata/namespace")
            .and_then(Value::as_str)
            != Some(namespace.as_str())
    {
        return Err("job template identity mismatch".into());
    }
    let kube = Kubernetes {
        http,
        base: "https://kubernetes.default.svc".into(),
        namespace,
        job_name,
        work_name: env::var("QUQU_WORK_NAME")?,
        token_file: "/var/run/secrets/kubernetes.io/serviceaccount/token".into(),
        job_template,
    };
    kube.work().await?; // Missing, corrupt or incompatible state must fail closed.
    let app = Arc::new(App {
        coordinator: Coordinator { backend: kube },
        repository: env::var("QUQU_REPOSITORY")?,
        secret,
    });
    let worker = app.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        loop {
            interval.tick().await;
            if let Err(e) = worker.step().await {
                eprintln!("coordinator: {e}");
            }
        }
    });
    let router = Router::new()
        .route("/hooks/forgejo", post(webhook))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .with_state(app);
    let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await?;
    axum::serve(listener, router).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::Request, response::IntoResponse, routing::any};
    use ququ_coordinator::{Sequence, Work};
    use serde_json::json;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    };

    struct Fake {
        work: Work,
        version: u64,
        job: Option<Value>,
        conflict: bool,
        conflicts_left: usize,
        unavailable: bool,
        corrupt: bool,
        log: String,
        missing_pod: bool,
        log_error: Option<StatusCode>,
    }
    impl Default for Fake {
        fn default() -> Self {
            Self {
                work: Work::default(),
                version: 1,
                job: None,
                conflict: false,
                conflicts_left: 0,
                missing_pod: false,
                log_error: None,
                unavailable: false,
                corrupt: false,
                log: "{\"event\":\"tick\",\"result\":\"idle\"}".into(),
            }
        }
    }
    async fn fake(State(fake): State<Arc<Mutex<Fake>>>, request: Request) -> impl IntoResponse {
        let method = request.method().clone();
        let path = request.uri().path().to_owned();
        let body = axum::body::to_bytes(request.into_body(), 1_000_000)
            .await
            .unwrap();
        let mut fake = fake.lock().unwrap();
        if path.ends_with("/configmaps/work") {
            if method == reqwest::Method::GET {
                if fake.unavailable {
                    return (StatusCode::SERVICE_UNAVAILABLE, "{}".into());
                }
                if fake.corrupt {
                    return (
                        StatusCode::OK,
                        json!({"metadata":{"resourceVersion":"1"},"data":{"work.json":"not-json"}})
                            .to_string(),
                    );
                }
                return (StatusCode::OK, json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"work","namespace":"test","resourceVersion":fake.version.to_string(),"labels":{"owner":"test"}},"data":{"work.json":serde_json::to_string(&fake.work).unwrap(),"note":"keep me"}}).to_string());
            }
            let data: Value = serde_json::from_slice(&body).unwrap();
            if fake.conflicts_left > 0 {
                fake.conflicts_left -= 1;
                return (StatusCode::CONFLICT, "{}".into());
            }
            if fake.conflict {
                fake.conflict = false;
                fake.work.deliver("concurrent-event");
                fake.version += 1;
                return (StatusCode::CONFLICT, "{}".into());
            }
            if data["metadata"]["resourceVersion"]
                .as_str()
                .and_then(|v| v.parse::<u64>().ok())
                != Some(fake.version)
            {
                return (StatusCode::CONFLICT, "{}".into());
            }
            if data["metadata"]["labels"]["owner"] != "test" || data["data"]["note"] != "keep me" {
                return (
                    StatusCode::BAD_REQUEST,
                    "ConfigMap metadata or unrelated data was lost".into(),
                );
            }
            fake.work = serde_json::from_str(data["data"]["work.json"].as_str().unwrap()).unwrap();
            fake.version += 1;
            return (StatusCode::OK, "{}".into());
        }
        if path.ends_with("/pods") {
            if fake.missing_pod {
                return (StatusCode::OK, json!({"items":[]}).to_string());
            }
            return (StatusCode::OK,json!({"items":[{"metadata":{"name":"worker","ownerReferences":[{"uid":"test-uid"}]}}]}).to_string());
        }
        if path.ends_with("/pods/worker/log") {
            return (fake.log_error.unwrap_or(StatusCode::OK), fake.log.clone());
        }
        if path.ends_with("/jobs") && method == reqwest::Method::POST {
            assert!(fake.job.is_none(), "overlapping job creation");
            let mut job: Value = serde_json::from_slice(&body).unwrap();
            job["metadata"]["uid"] = json!("test-uid");
            fake.job = Some(job);
            return (StatusCode::CREATED, "{}".into());
        }
        if path.ends_with("/jobs/pass") {
            if method == reqwest::Method::DELETE {
                fake.job = None;
                return (StatusCode::OK, "{}".into());
            }
            return fake
                .job
                .as_ref()
                .map_or((StatusCode::NOT_FOUND, "{}".into()), |j| {
                    (StatusCode::OK, j.to_string())
                });
        }
        (StatusCode::NOT_FOUND, "{}".into())
    }
    #[tokio::test]
    async fn coordinator_recovers_conflicts_and_events_during_job() {
        let fixture = Fixture::start().await;
        let app = fixture.app();
        let state = &fixture.state;
        state.lock().unwrap().conflict = true;
        app.step().await.unwrap();
        assert_eq!(state.lock().unwrap().work.running, Some(Sequence(2)));
        app.step().await.unwrap();
        assert!(state.lock().unwrap().job.is_some());
        app.coordinator.deliver("during-job").await.unwrap();
        app.step().await.unwrap();
        assert_eq!(state.lock().unwrap().work.completed, Sequence(0));
        fixture.mark_complete();
        app.step().await.unwrap();
        assert_eq!(state.lock().unwrap().work.completed, Sequence(2));
        assert_eq!(state.lock().unwrap().work.requested, Sequence(3));
        app.step().await.unwrap(); // Remove the completed job before reserving the next pass.
        assert!(state.lock().unwrap().job.is_none());
        app.step().await.unwrap();
        assert_eq!(state.lock().unwrap().work.running, Some(Sequence(3)));
        state.lock().unwrap().job = Some(
            json!({"metadata":{"uid":"stale","annotations":{"ququ-sequence":"2"}},"status":{"conditions":[{"type":"Complete","status":"True"}]}}),
        );
        app.step().await.unwrap();
        assert!(state.lock().unwrap().job.is_none());
        assert_eq!(state.lock().unwrap().work.running, Some(Sequence(3)));
        state.lock().unwrap().job = Some(
            json!({"metadata":{"uid":"failed","annotations":{"ququ-sequence":"3"}},"status":{"conditions":[{"type":"Failed","status":"True"}]}}),
        );
        app.step().await.unwrap();
        assert!(state.lock().unwrap().job.is_none());
        assert_eq!(state.lock().unwrap().work.running, Some(Sequence(3)));
        assert!(state.lock().unwrap().work.next_retry > now().unwrap());
        app.step().await.unwrap();
        assert!(state.lock().unwrap().job.is_none());
    }

    struct Fixture {
        state: Arc<Mutex<Fake>>,
        address: std::net::SocketAddr,
        token: std::path::PathBuf,
        server: tokio::task::JoinHandle<()>,
    }
    impl Fixture {
        async fn start() -> Self {
            static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
            let state = Arc::new(Mutex::new(Fake::default()));
            let router = Router::new().fallback(any(fake)).with_state(state.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let token = std::env::temp_dir().join(format!(
                "ququ-coordinator-test-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::write(&token, "test").unwrap();
            Self {
                state,
                address,
                token,
                server,
            }
        }
        fn app(&self) -> App {
            App {
                coordinator: Coordinator {
                    backend: Kubernetes {
                        http: reqwest::Client::new(),
                        base: format!("http://{}", self.address),
                        namespace: "test".into(),
                        job_name: "pass".into(),
                        work_name: "work".into(),
                        token_file: self.token.to_string_lossy().into_owned(),
                        job_template: json!({"metadata":{"name":"pass","namespace":"test","annotations":{}}}),
                    },
                },
                repository: "owner/repo".into(),
                secret: vec![1; 32],
            }
        }

        async fn completed_job() -> Self {
            let fixture = Self::start().await;
            let app = fixture.app();
            app.coordinator.step(Timestamp(98)).await.unwrap();
            app.coordinator.step(Timestamp(99)).await.unwrap();
            fixture.mark_complete();
            fixture
        }
        fn mark_complete(&self) {
            self.state.lock().unwrap().job.as_mut().unwrap()["status"] =
                json!({"conditions":[{"type":"Complete","status":"True"}]});
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.abort();
            let _ = std::fs::remove_file(&self.token);
        }
    }

    #[tokio::test]
    async fn missing_pod_or_log_retries_the_reservation_without_losing_new_events() {
        for missing_pod in [true, false] {
            let fixture = Fixture::completed_job().await;
            {
                let mut fake = fixture.state.lock().unwrap();
                fake.missing_pod = missing_pod;
                if !missing_pod {
                    fake.log_error = Some(StatusCode::NOT_FOUND);
                }
            }
            fixture.app().coordinator.deliver("later").await.unwrap();
            // Recreate the coordinator between checks to exercise durable recovery.
            for t in [100, 105, 115, 129] {
                fixture.app().coordinator.step(Timestamp(t)).await.unwrap();
                assert!(fixture.state.lock().unwrap().job.is_some());
            }
            let coordinator = fixture.app().coordinator;
            coordinator.step(Timestamp(130)).await.unwrap();
            coordinator.step(Timestamp(189)).await.unwrap();
            {
                let mut fake = fixture.state.lock().unwrap();
                assert!(fake.job.is_none());
                assert_eq!(fake.work.running, Some(Sequence(1)));
                assert_eq!(fake.work.completed, Sequence(0));
                fake.missing_pod = false;
                fake.log_error = None;
            }
            coordinator.step(Timestamp(190)).await.unwrap();
            fixture.mark_complete();
            for t in 191..=193 {
                coordinator.step(Timestamp(t)).await.unwrap();
            }
            let fake = fixture.state.lock().unwrap();
            assert_eq!(fake.work.completed, Sequence(1));
            assert_eq!(fake.work.running, Some(Sequence(2)));
        }
    }

    #[tokio::test]
    async fn transient_log_failure_keeps_the_original_job() {
        let fixture = Fixture::completed_job().await;
        let coordinator = fixture.app().coordinator;
        fixture.state.lock().unwrap().log_error = Some(StatusCode::SERVICE_UNAVAILABLE);
        assert!(coordinator.step(Timestamp(100)).await.is_err());
        fixture.state.lock().unwrap().log_error = Some(StatusCode::NOT_FOUND);
        coordinator.step(Timestamp(105)).await.unwrap();
        fixture.state.lock().unwrap().log_error = None;
        coordinator.step(Timestamp(120)).await.unwrap();
        let fake = fixture.state.lock().unwrap();
        assert!(fake.job.is_some());
        assert_eq!(fake.work.completed, Sequence(1));
    }

    #[tokio::test]
    async fn unavailable_or_corrupt_work_state_never_starts_a_job() {
        let fixture = Fixture::start().await;
        let app = fixture.app();
        fixture.state.lock().unwrap().unavailable = true;
        assert!(app.step().await.is_err());
        assert!(fixture.state.lock().unwrap().job.is_none());
        fixture.state.lock().unwrap().unavailable = false;
        fixture.state.lock().unwrap().corrupt = true;
        assert!(app.step().await.is_err());
        assert!(fixture.state.lock().unwrap().job.is_none());
    }

    #[tokio::test]
    async fn webhook_is_idempotent_and_fails_closed_on_conflicts() {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        let fixture = Fixture::start().await;
        let app = Arc::new(fixture.app());
        let body = Bytes::from_static(br#"{"repository":{"full_name":"owner/repo"}}"#);
        let mut headers = HeaderMap::new();
        headers.insert("x-forgejo-event", "push".parse().unwrap());
        headers.insert("x-forgejo-delivery", "delivery-1".parse().unwrap());
        assert_eq!(
            webhook(State(app.clone()), headers.clone(), body.clone()).await,
            StatusCode::UNAUTHORIZED
        );
        let mut mac = Hmac::<Sha256>::new_from_slice(&app.secret).unwrap();
        mac.update(&body);
        headers.insert(
            "x-forgejo-signature",
            hex::encode(mac.finalize().into_bytes()).parse().unwrap(),
        );
        assert_eq!(
            webhook(State(app.clone()), headers.clone(), body.clone()).await,
            StatusCode::ACCEPTED
        );
        assert_eq!(
            webhook(State(app.clone()), headers.clone(), body.clone()).await,
            StatusCode::ACCEPTED
        );
        assert_eq!(fixture.state.lock().unwrap().work.requested, Sequence(2));
        headers.insert("x-forgejo-delivery", "delivery-2".parse().unwrap());
        fixture.state.lock().unwrap().conflicts_left = 12;
        assert_eq!(
            webhook(State(app), headers, body).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(fixture.state.lock().unwrap().work.requested, Sequence(2));
        assert!(!fixture
            .state
            .lock()
            .unwrap()
            .work
            .deliveries
            .iter()
            .any(|id| id == "delivery-2"));
    }

    #[tokio::test]
    async fn restart_and_unsuccessful_tick_keep_reserved_work_until_success() {
        let fixture = Fixture::start().await;
        let first = fixture.app();
        first.step().await.unwrap(); // reserve before job creation
        drop(first);
        let restarted = fixture.app();
        restarted.step().await.unwrap(); // start the reserved job after restart
        restarted.coordinator.deliver("during-job").await.unwrap();
        fixture.mark_complete();
        fixture.state.lock().unwrap().log = "{\"event\":\"error\"}".into();
        restarted.step().await.unwrap();
        {
            let mut fake = fixture.state.lock().unwrap();
            assert!(fake.job.is_none());
            assert_eq!(
                (fake.work.requested, fake.work.completed, fake.work.running),
                (Sequence(2), Sequence(0), Some(Sequence(1)))
            );
            assert!(fake.work.next_retry > now().unwrap());
            fake.work.next_retry = Timestamp(0); // simulate the retry delay elapsing
            fake.log = "{\"event\":\"tick\",\"result\":\"idle\"}".into();
        }
        drop(restarted);
        let recovered = fixture.app();
        recovered.step().await.unwrap();
        fixture.mark_complete();
        recovered.step().await.unwrap();
        let fake = fixture.state.lock().unwrap();
        assert_eq!(
            (fake.work.requested, fake.work.completed, fake.work.running),
            (Sequence(2), Sequence(1), None)
        );
    }
}
