use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    routing::post,
    Router,
};
use ququ_coordinator::{decide, successful_tick, valid_event, Decision, Job, Work};
use serde_json::{json, Value};
use std::{
    env,
    error::Error,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

type AnyError = Box<dyn Error + Send + Sync>;
struct App {
    http: reqwest::Client,
    base: String,
    namespace: String,
    job_name: String,
    work_name: String,
    repository: String,
    token_file: String,
    secret: Vec<u8>,
    job_template: Value,
}
impl App {
    fn token(&self) -> Result<String, AnyError> {
        Ok(std::fs::read_to_string(&self.token_file)?)
    }
    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<reqwest::Response, AnyError> {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(self.token()?);
        if let Some(body) = body {
            request = request.json(&body);
        }
        Ok(request.send().await?)
    }
    async fn get(&self, path: &str) -> Result<Option<Value>, AnyError> {
        let response = self.request(reqwest::Method::GET, path, None).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(response.error_for_status()?.json().await?))
    }
    fn work_path(&self) -> String {
        format!(
            "/api/v1/namespaces/{}/configmaps/{}",
            self.namespace, self.work_name
        )
    }
    async fn work(&self) -> Result<(Value, Work), AnyError> {
        let cm = self
            .get(&self.work_path())
            .await?
            .ok_or("work ConfigMap missing")?;
        let raw = cm
            .pointer("/data/work.json")
            .and_then(Value::as_str)
            .ok_or("work state missing")?;
        let work: Work = serde_json::from_str(raw)?;
        work.validate().map_err(|e| -> AnyError { e.into() })?;
        Ok((cm, work))
    }
    // Versioned replace gives event delivery and the coordinator the same atomic update boundary.
    async fn update<F>(&self, mut edit: F) -> Result<Work, AnyError>
    where
        F: FnMut(&mut Work) -> bool,
    {
        for _ in 0..12 {
            let (mut cm, mut work) = self.work().await?;
            if !edit(&mut work) {
                return Ok(work);
            }
            work.validate().map_err(|e| -> AnyError { e.into() })?;
            cm.pointer("/metadata/resourceVersion")
                .and_then(Value::as_str)
                .ok_or("resource version missing")?;
            cm["data"]["work.json"] = json!(serde_json::to_string(&work)?);
            if let Some(metadata) = cm.get_mut("metadata").and_then(Value::as_object_mut) {
                metadata.remove("managedFields");
            }
            let response = self
                .request(reqwest::Method::PUT, &self.work_path(), Some(cm))
                .await?;
            if response.status() == StatusCode::CONFLICT {
                continue;
            }
            response.error_for_status()?;
            return Ok(work);
        }
        Err("too many work ConfigMap conflicts".into())
    }
    fn job_path(&self) -> String {
        format!(
            "/apis/batch/v1/namespaces/{}/jobs/{}",
            self.namespace, self.job_name
        )
    }
    async fn job(&self) -> Result<(Job, Option<Value>), AnyError> {
        let Some(value) = self.get(&self.job_path()).await? else {
            return Ok((Job::Missing, None));
        };
        let status = if !value
            .pointer("/metadata/deletionTimestamp")
            .unwrap_or(&Value::Null)
            .is_null()
        {
            Job::Deleting
        } else if value
            .pointer("/status/conditions")
            .and_then(Value::as_array)
            .is_some_and(|c| {
                c.iter()
                    .any(|x| x["type"] == "Complete" && x["status"] == "True")
            })
        {
            Job::Succeeded
        } else if value
            .pointer("/status/conditions")
            .and_then(Value::as_array)
            .is_some_and(|c| {
                c.iter()
                    .any(|x| x["type"] == "Failed" && x["status"] == "True")
            })
        {
            Job::Failed
        } else {
            Job::Running
        };
        Ok((status, Some(value)))
    }
    fn job_sequence(job: &Value) -> Result<i64, AnyError> {
        Ok(job
            .pointer("/metadata/annotations/ququ-sequence")
            .and_then(Value::as_str)
            .ok_or("job sequence missing")?
            .parse()?)
    }
    async fn delete_job(&self, job: &Value) -> Result<(), AnyError> {
        let uid = job
            .pointer("/metadata/uid")
            .and_then(Value::as_str)
            .ok_or("job uid missing")?;
        self.request(reqwest::Method::DELETE, &self.job_path(), Some(json!({"apiVersion":"v1","kind":"DeleteOptions","propagationPolicy":"Foreground","preconditions":{"uid":uid}}))).await?.error_for_status()?;
        Ok(())
    }
    async fn job_log(&self, job: &Value) -> Result<String, AnyError> {
        let uid = job
            .pointer("/metadata/uid")
            .and_then(Value::as_str)
            .ok_or("job uid missing")?;
        let path = format!(
            "/api/v1/namespaces/{}/pods?labelSelector=job-name%3D{}",
            self.namespace, self.job_name
        );
        let pods = self.get(&path).await?.ok_or("pods unavailable")?;
        let matches: Vec<_> = pods["items"]
            .as_array()
            .ok_or("missing pod list")?
            .iter()
            .filter(|p| {
                p.pointer("/metadata/ownerReferences")
                    .and_then(Value::as_array)
                    .is_some_and(|refs| refs.iter().any(|r| r["uid"] == uid))
            })
            .collect();
        if matches.len() != 1 {
            return Err("job does not have exactly one pod".into());
        }
        let pod = matches[0]
            .pointer("/metadata/name")
            .and_then(Value::as_str)
            .ok_or("pod name missing")?;
        let path = format!(
            "/api/v1/namespaces/{}/pods/{pod}/log?container=controller",
            self.namespace
        );
        Ok(self
            .request(reqwest::Method::GET, &path, None)
            .await?
            .error_for_status()?
            .text()
            .await?)
    }
    async fn retry_job(&self, job: &Value, now: u64) -> Result<(), AnyError> {
        self.update(|work| {
            work.defer_retry(now);
            true
        })
        .await?;
        self.delete_job(job).await
    }
    async fn step(&self) -> Result<(), AnyError> {
        let now = now()?;
        let work = self.update(|w| w.schedule_if_due(now)).await?;
        let (job, object) = self.job().await?;
        if let (Some(seq), Some(object)) = (work.running, object.as_ref()) {
            let job_seq = Self::job_sequence(object)?;
            if job_seq < seq {
                // A stale coordinator may have created a previous pass after this
                // reservation. Wait for it to finish, then remove it without
                // acknowledging the current pass.
                if matches!(job, Job::Succeeded | Job::Failed) {
                    self.delete_job(object).await?;
                }
                return Ok(());
            }
            if job_seq > seq {
                return Err("job sequence exceeds reserved work; refusing to proceed".into());
            }
        }
        match decide(work.requested, work.completed, work.running, job) {
            Decision::RetryFailed => {
                eprintln!("QuQu job failed; retrying the reserved pass in 60 seconds");
                self.retry_job(object.as_ref().ok_or("job missing")?, now)
                    .await?;
            }
            Decision::Wait => (),
            Decision::Reserve => {
                self.update(|w| w.reserve()).await?;
            }
            Decision::Start(seq) if now >= work.next_retry => {
                let mut template = self.job_template.clone();
                template["metadata"]["annotations"]["ququ-sequence"] = json!(seq.to_string());
                let path = format!("/apis/batch/v1/namespaces/{}/jobs", self.namespace);
                self.request(reqwest::Method::POST, &path, Some(template))
                    .await?
                    .error_for_status()?;
            }
            Decision::Start(_) => (),
            Decision::Finish(seq) => {
                let object = object.as_ref().ok_or("job missing")?;
                let log = self.job_log(object).await?;
                let Some(result) = successful_tick(&log) else {
                    eprintln!(
                        "QuQu job did not report a successful final tick; retrying in 60 seconds"
                    );
                    self.retry_job(object, now).await?;
                    return Ok(());
                };
                self.update(|w| w.finish(seq, &result, now)).await?;
            }
            Decision::RemoveCompletedJob => {
                let object = object.as_ref().ok_or("job missing")?;
                if Self::job_sequence(object)? > work.completed {
                    return Err("unreserved job found; refusing deletion".into());
                }
                self.delete_job(object).await?;
            }
        }
        Ok(())
    }
}
fn now() -> Result<u64, AnyError> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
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
    match app.update(|w| w.deliver(delivery)).await {
        Ok(_) => StatusCode::ACCEPTED,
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
    let app = Arc::new(App {
        http,
        base: "https://kubernetes.default.svc".into(),
        namespace,
        job_name,
        work_name: env::var("QUQU_WORK_NAME")?,
        repository: env::var("QUQU_REPOSITORY")?,
        token_file: "/var/run/secrets/kubernetes.io/serviceaccount/token".into(),
        secret,
        job_template,
    });
    app.work().await?; // Missing, corrupt or incompatible state must fail closed.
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
    use std::sync::Mutex;

    struct Fake {
        work: Work,
        version: u64,
        job: Option<Value>,
        conflict: bool,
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
                return (StatusCode::OK, json!({"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"work","namespace":"test","resourceVersion":fake.version.to_string(),"labels":{"owner":"test"}},"data":{"work.json":serde_json::to_string(&fake.work).unwrap(),"note":"keep me"}}).to_string());
            }
            let data: Value = serde_json::from_slice(&body).unwrap();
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
            return (StatusCode::OK,json!({"items":[{"metadata":{"name":"worker","ownerReferences":[{"uid":"test-uid"}]}}]}).to_string());
        }
        if path.ends_with("/pods/worker/log") {
            return (
                StatusCode::OK,
                "{\"event\":\"tick\",\"result\":\"idle\"}".into(),
            );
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
        let state = Arc::new(Mutex::new(Fake {
            work: Work::default(),
            version: 1,
            job: None,
            conflict: true,
        }));
        let router = Router::new().fallback(any(fake)).with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let token =
            std::env::temp_dir().join(format!("ququ-coordinator-test-{}", std::process::id()));
        std::fs::write(&token, "test").unwrap();
        let app = App {
            http: reqwest::Client::new(),
            base: format!("http://{address}"),
            namespace: "test".into(),
            job_name: "pass".into(),
            work_name: "work".into(),
            repository: "owner/repo".into(),
            token_file: token.to_string_lossy().into_owned(),
            secret: vec![1; 32],
            job_template: json!({"metadata":{"name":"pass","namespace":"test","annotations":{}}}),
        };
        app.step().await.unwrap();
        assert_eq!(state.lock().unwrap().work.running, Some(2));
        app.step().await.unwrap();
        assert!(state.lock().unwrap().job.is_some());
        app.update(|work| work.deliver("during-job")).await.unwrap();
        app.step().await.unwrap();
        assert_eq!(state.lock().unwrap().work.completed, 0);
        state.lock().unwrap().job.as_mut().unwrap()["status"] =
            json!({"conditions":[{"type":"Complete","status":"True"}]});
        app.step().await.unwrap();
        assert_eq!(state.lock().unwrap().work.completed, 2);
        assert_eq!(state.lock().unwrap().work.requested, 3);
        app.step().await.unwrap(); // Remove the completed job before reserving the next pass.
        assert!(state.lock().unwrap().job.is_none());
        app.step().await.unwrap();
        assert_eq!(state.lock().unwrap().work.running, Some(3));
        state.lock().unwrap().job = Some(
            json!({"metadata":{"uid":"stale","annotations":{"ququ-sequence":"2"}},"status":{"conditions":[{"type":"Complete","status":"True"}]}}),
        );
        app.step().await.unwrap();
        assert!(state.lock().unwrap().job.is_none());
        assert_eq!(state.lock().unwrap().work.running, Some(3));
        state.lock().unwrap().job = Some(
            json!({"metadata":{"uid":"failed","annotations":{"ququ-sequence":"3"}},"status":{"conditions":[{"type":"Failed","status":"True"}]}}),
        );
        app.step().await.unwrap();
        assert!(state.lock().unwrap().job.is_none());
        assert_eq!(state.lock().unwrap().work.running, Some(3));
        assert!(state.lock().unwrap().work.next_retry > now().unwrap());
        app.step().await.unwrap();
        assert!(state.lock().unwrap().job.is_none());
        server.abort();
        std::fs::remove_file(token).unwrap();
    }
}
