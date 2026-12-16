use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    routing::get,
    Router,
};
use futures_util::future::BoxFuture;
use std::{env, sync::Arc, time::Duration};
use uiququ::QueueItem;
mod events;

type AuthFuture<'a> = BoxFuture<'a, bool>;
trait Authorizer: Send + Sync {
    fn can_read<'a>(&'a self, repository: &'a str, cookie: &'a str) -> AuthFuture<'a>;
}
type ReadFuture<'a> = BoxFuture<'a, Result<Vec<QueueItem>, String>>;
trait StateSource: Send + Sync {
    fn read(&self) -> ReadFuture<'_>;
    fn watch(&self) -> Option<&events::WatchConfig> {
        None
    }
}
struct ForgejoAuthorizer {
    client: reqwest::Client,
    base: String,
}
impl Authorizer for ForgejoAuthorizer {
    fn can_read<'a>(&'a self, repository: &'a str, cookie: &'a str) -> AuthFuture<'a> {
        Box::pin(async move {
            for path in ["/user/settings".to_owned(), format!("/{repository}/pulls")] {
                let response = self
                    .client
                    .get(format!("{}{path}", self.base))
                    .header(header::COOKIE, cookie)
                    .send()
                    .await;
                if !matches!(response, Ok(r) if r.status() == StatusCode::OK) {
                    return false;
                }
            }
            true
        })
    }
}
struct FileSource {
    path: String,
}
impl StateSource for FileSource {
    fn read(&self) -> ReadFuture<'_> {
        Box::pin(async move {
            let raw = tokio::fs::read_to_string(&self.path)
                .await
                .map_err(|_| "state unavailable")?;
            uiququ::project_state(&raw)
        })
    }
}
struct App {
    auth: Box<dyn Authorizer>,
    source: Box<dyn StateSource>,
    repository: String,
}

impl App {
    async fn authorized_cookie<'a>(
        &self,
        owner: &str,
        repo: &str,
        headers: &'a HeaderMap,
    ) -> Option<&'a str> {
        if format!("{owner}/{repo}") != self.repository {
            return None;
        }
        let cookie = headers
            .get(header::COOKIE)?
            .to_str()
            .ok()
            .filter(|v| !v.is_empty())?;
        self.auth
            .can_read(&self.repository, cookie)
            .await
            .then_some(cookie)
    }
}

async fn status(
    State(app): State<Arc<App>>,
    Path((owner, repo)): Path<(String, String)>,
    headers: HeaderMap,
) -> (StatusCode, [(header::HeaderName, &'static str); 1], String) {
    let denied = || {
        (
            StatusCode::NOT_FOUND,
            [(header::CACHE_CONTROL, "no-store")],
            "unavailable".to_owned(),
        )
    };
    if app
        .authorized_cookie(&owner, &repo, &headers)
        .await
        .is_none()
    {
        return denied();
    }
    let data = match app.source.read().await {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::CACHE_CONTROL, "no-store")],
                "unavailable".into(),
            )
        }
    };
    let body = match serde_json::to_string(&data) {
        Ok(v) => v,
        Err(_) => return denied(),
    };
    (StatusCode::OK, [(header::CACHE_CONTROL, "no-store")], body)
}

fn state_source() -> Result<Box<dyn StateSource>, Box<dyn std::error::Error>> {
    match (
        env::var("UIQUQU_PUBLIC_ORIGIN"),
        env::var("UIQUQU_STATE_NAMESPACE"),
        env::var("UIQUQU_STATE_CONFIGMAP"),
    ) {
        (Ok(origin), Ok(namespace), Ok(configmap)) => {
            let ca = std::fs::read("/var/run/secrets/kubernetes.io/serviceaccount/ca.crt")?;
            let client = reqwest::Client::builder()
                .add_root_certificate(reqwest::Certificate::from_pem(&ca)?)
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(75))
                .build()?;
            Ok(Box::new(events::WatchConfig {
                client,
                origin,
                namespace,
                configmap,
                api_base: "https://kubernetes.default.svc".into(),
                token_file: "/var/run/secrets/kubernetes.io/serviceaccount/token".into(),
            }))
        }
        (
            Err(env::VarError::NotPresent),
            Err(env::VarError::NotPresent),
            Err(env::VarError::NotPresent),
        ) => Ok(Box::new(FileSource {
            path: env::var("UIQUQU_STATE_FILE")?,
        })),
        _ => {
            Err("watch mode requires public origin, state namespace and ConfigMap together".into())
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()?;
    let app = Arc::new(App {
        auth: Box::new(ForgejoAuthorizer {
            client,
            base: env::var("UIQUQU_FORGEJO_URL")?.trim_end_matches('/').into(),
        }),
        source: state_source()?,
        repository: env::var("UIQUQU_REPOSITORY")?,
    });
    let router = Router::new()
        .route("/uiququ/api/{owner}/{repo}", get(status))
        .route("/uiququ/api/{owner}/{repo}/events", get(events::upgrade))
        .with_state(app);
    let listener = tokio::net::TcpListener::bind(
        env::var("UIQUQU_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into()),
    )
    .await?;
    axum::serve(listener, router).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Auth(bool);
    impl Authorizer for Auth {
        fn can_read<'a>(&'a self, _: &'a str, _: &'a str) -> AuthFuture<'a> {
            Box::pin(async move { self.0 })
        }
    }
    struct Source {
        calls: Arc<AtomicUsize>,
        invalid: bool,
    }
    impl StateSource for Source {
        fn read(&self) -> ReadFuture<'_> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.invalid {
                    Err("bad state".into())
                } else {
                    Ok(vec![QueueItem {
                        pull_request: 42,
                        position: Some(1),
                        status: uiququ::TrainStatus::Testing,
                    }])
                }
            })
        }
    }
    async fn call(
        authorized: bool,
        cookie: bool,
        repo: &str,
        invalid: bool,
    ) -> (StatusCode, String, usize) {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Arc::new(App {
            auth: Box::new(Auth(authorized)),
            source: Box::new(Source {
                calls: calls.clone(),
                invalid,
            }),
            repository: "example/project".into(),
        });
        let mut headers = HeaderMap::new();
        if cookie {
            headers.insert(header::COOKIE, "session=test".parse().unwrap());
        }
        let (code, _, body) =
            status(State(app), Path(("example".into(), repo.into())), headers).await;
        (code, body, calls.load(Ordering::SeqCst))
    }
    #[tokio::test]
    async fn file_source_reads_the_wrapped_state_without_a_watch() {
        let path = env::temp_dir().join(format!("ququ-file-source-{}", std::process::id()));
        tokio::fs::write(
            &path,
            r#"{"version":7,"state":{"version":1,"queue":[{"iid":42}],"cars":[]}}"#,
        )
        .await
        .unwrap();
        let source: Box<dyn StateSource> = Box::new(FileSource {
            path: path.to_string_lossy().into_owned(),
        });
        let items = source.read().await.unwrap();
        tokio::fs::remove_file(path).await.unwrap();
        assert_eq!(items[0].pull_request, 42);
        assert!(source.watch().is_none());
        assert!(source.read().await.is_err());
    }

    #[tokio::test]
    async fn authorized_viewer_gets_projected_data() {
        let (code, body, reads) = call(true, true, "project", false).await;
        assert_eq!(code, StatusCode::OK);
        assert!(body.contains("\"pull_request\":42"));
        assert_eq!(reads, 1);
    }
    #[tokio::test]
    async fn unauthorized_requests_never_read_state() {
        for (auth, cookie, repo) in [
            (false, true, "project"),
            (true, false, "project"),
            (true, true, "other"),
        ] {
            let (code, body, reads) = call(auth, cookie, repo, false).await;
            assert_eq!(code, StatusCode::NOT_FOUND);
            assert_eq!(body, "unavailable");
            assert_eq!(reads, 0);
        }
    }
    #[tokio::test]
    async fn corrupt_or_missing_state_is_unavailable() {
        let (code, body, _) = call(true, true, "project", true).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, "unavailable");
    }

    #[tokio::test]
    async fn forgejo_authorizer_rejects_login_redirect_and_repository_denial() {
        use axum::http::header::COOKIE;
        let app = Router::new()
            .route(
                "/user/settings",
                get(|headers: HeaderMap| async move {
                    if headers.get(COOKIE).and_then(|v| v.to_str().ok()) == Some("session=valid") {
                        StatusCode::OK
                    } else {
                        StatusCode::SEE_OTHER
                    }
                }),
            )
            .route("/example/project/pulls", get(|| async { StatusCode::OK }))
            .route(
                "/example/private/pulls",
                get(|| async { StatusCode::NOT_FOUND }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let auth = ForgejoAuthorizer {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            base: format!("http://{address}"),
        };
        assert!(!auth.can_read("example/project", "session=invalid").await);
        assert!(!auth.can_read("example/private", "session=valid").await);
        assert!(auth.can_read("example/project", "session=valid").await);
        task.abort();
    }
}
