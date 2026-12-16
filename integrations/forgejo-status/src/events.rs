//! Per-viewer Kubernetes watch. No train state is sent over the socket: a
//! notification only prompts the existing authenticated status request.
use crate::App;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use std::{sync::Arc, time::Duration};

#[derive(Clone)]
pub(crate) struct WatchConfig {
    pub client: reqwest::Client,
    pub origin: String,
    pub namespace: String,
    pub configmap: String,
    pub api_base: String,
    pub token_file: String,
}

impl WatchConfig {
    pub(crate) async fn read_state(&self) -> Result<Vec<uiququ::QueueItem>, String> {
        let token = tokio::fs::read_to_string(&self.token_file)
            .await
            .map_err(|_| "token unavailable")?;
        let url = format!(
            "{}/api/v1/namespaces/{}/configmaps/{}",
            self.api_base, self.namespace, self.configmap
        );
        let state: serde_json::Value = self
            .client
            .get(url)
            .bearer_auth(token)
            .send()
            .await
            .map_err(|_| "state unavailable")?
            .error_for_status()
            .map_err(|_| "state unavailable")?
            .json()
            .await
            .map_err(|_| "state unavailable")?;
        let raw = state
            .pointer("/data/state.json")
            .and_then(serde_json::Value::as_str)
            .ok_or("state unavailable")?;
        uiququ::project_state(raw)
    }
}

pub(crate) async fn upgrade(
    State(app): State<Arc<App>>,
    Path((owner, repo)): Path<(String, String)>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(watch) = app.watch.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if format!("{owner}/{repo}") != app.repository
        || headers.get(header::ORIGIN).and_then(|h| h.to_str().ok()) != Some(watch.origin.as_str())
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(cookie) = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !app.auth.can_read(&app.repository, cookie).await {
        return StatusCode::NOT_FOUND.into_response();
    }
    let cookie = cookie.to_owned();
    ws.on_upgrade(move |socket| stream(socket, app, watch, cookie))
        .into_response()
}

async fn notify(socket: &mut WebSocket, app: &App, cookie: &str) -> bool {
    if !app.auth.can_read(&app.repository, cookie).await {
        return false;
    }
    socket.send(Message::Text("changed".into())).await.is_ok()
}

async fn stream(mut socket: WebSocket, app: Arc<App>, watch: WatchConfig, cookie: String) {
    let base = format!(
        "{}/api/v1/namespaces/{}/configmaps",
        watch.api_base, watch.namespace
    );
    let mut last_version = None::<String>;
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    loop {
        let token = match tokio::fs::read_to_string(&watch.token_file).await {
            Ok(t) => t,
            Err(_) => break,
        };
        let cm = match watch
            .client
            .get(format!("{base}/{}", watch.configmap))
            .bearer_auth(&token)
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => match r.json::<serde_json::Value>().await {
                Ok(cm) => cm,
                Err(_) => break,
            },
            _ => break,
        };
        let Some(version) = cm
            .pointer("/metadata/resourceVersion")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
        else {
            break;
        };
        if last_version.as_ref().is_none_or(|v| v != &version)
            && !notify(&mut socket, &app, &cookie).await
        {
            break;
        }
        last_version = Some(version.clone());
        let response = match watch
            .client
            .get(&base)
            .bearer_auth(&token)
            .query(&[
                ("watch", "true"),
                (
                    "fieldSelector",
                    &format!("metadata.name={}", watch.configmap),
                ),
                ("resourceVersion", &version),
                ("timeoutSeconds", "60"),
            ])
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r,
            _ => break,
        };
        let mut stream = response.bytes_stream();
        let mut buffer = Vec::new();
        'watch: loop {
            tokio::select! {
                message = socket.recv() => match message { Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return, _ => {} },
                _ = ping.tick() => if socket.send(Message::Ping(Vec::new().into())).await.is_err() { return; },
                chunk = stream.next() => {
                    let Some(Ok(bytes)) = chunk else { break };
                    buffer.extend_from_slice(&bytes);
                    if buffer.len() > 1_048_576 { return; }
                    while let Some(end) = buffer.iter().position(|&b| b == b'\n') {
                        let line: Vec<u8> = buffer.drain(..=end).collect();
                        let Ok(event) = serde_json::from_slice::<serde_json::Value>(&line) else { return };
                        let kind = event.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
                        if kind == "ERROR" { break 'watch; }
                        if !matches!(kind, "ADDED" | "MODIFIED" | "DELETED") { continue; }
                        if event.pointer("/object/metadata/name").and_then(serde_json::Value::as_str) != Some(watch.configmap.as_str()) { return; }
                        if let Some(version) = event.pointer("/object/metadata/resourceVersion").and_then(serde_json::Value::as_str) { last_version = Some(version.to_owned()); }
                        if !notify(&mut socket, &app, &cookie).await { return; }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AuthFuture, Authorizer, StateSource};
    use axum::{body::Body, routing::get, Router};
    use futures_util::StreamExt;
    use std::{
        convert::Infallible,
        sync::atomic::{AtomicBool, Ordering},
    };
    use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest};

    struct Auth(Arc<AtomicBool>);
    impl Authorizer for Auth {
        fn can_read<'a>(&'a self, _: &'a str, cookie: &'a str) -> AuthFuture<'a> {
            Box::pin(async move { cookie == "session=valid" && self.0.load(Ordering::SeqCst) })
        }
    }
    struct Source;
    impl StateSource for Source {
        fn read(&self) -> Result<Vec<uiququ::QueueItem>, String> {
            Ok(vec![])
        }
    }
    #[tokio::test]
    async fn socket_requires_origin_and_session_and_rechecks_access_on_change() {
        let kube = Router::new()
            .route("/api/v1/namespaces/test/configmaps/state", get(|| async { axum::Json(serde_json::json!({"metadata":{"resourceVersion":"1"},"data":{"state.json":"{\"version\":1,\"queue\":[],\"cars\":[]}"}})) }))
            .route("/api/v1/namespaces/test/configmaps", get(|| async {
                Body::from_stream(futures_util::stream::once(async {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Ok::<_, Infallible>(axum::body::Bytes::from_static(b"{\"type\":\"MODIFIED\",\"object\":{\"metadata\":{\"name\":\"state\",\"resourceVersion\":\"2\"}}}\n"))
                }))
            }));
        let kube_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let kube_addr = kube_listener.local_addr().unwrap();
        let kube_server =
            tokio::spawn(async move { axum::serve(kube_listener, kube).await.unwrap() });
        let token_file =
            std::env::temp_dir().join(format!("uiququ-watch-test-{}", std::process::id()));
        std::fs::write(&token_file, "test-token").unwrap();
        let allowed = Arc::new(AtomicBool::new(true));
        let app = Arc::new(App {
            auth: Box::new(Auth(allowed.clone())),
            source: Box::new(Source),
            repository: "example/project".into(),
            watch: Some(WatchConfig {
                client: reqwest::Client::new(),
                origin: "https://git.example".into(),
                namespace: "test".into(),
                configmap: "state".into(),
                api_base: format!("http://{kube_addr}"),
                token_file: token_file.to_string_lossy().into_owned(),
            }),
        });
        assert!(app
            .watch
            .as_ref()
            .unwrap()
            .read_state()
            .await
            .unwrap()
            .is_empty());
        let router = Router::new()
            .route("/uiququ/api/{owner}/{repo}/events", get(upgrade))
            .with_state(app);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let url = format!("ws://{address}/uiququ/api/example/project/events");
        let request = |origin: &str, cookie: &str| {
            let mut req = url.clone().into_client_request().unwrap();
            req.headers_mut().insert("origin", origin.parse().unwrap());
            req.headers_mut().insert("cookie", cookie.parse().unwrap());
            req
        };
        assert!(
            connect_async(request("https://bad.example", "session=valid"))
                .await
                .is_err()
        );
        assert!(
            connect_async(request("https://git.example", "session=invalid"))
                .await
                .is_err()
        );
        let (mut socket, _) = connect_async(request("https://git.example", "session=valid"))
            .await
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(first.to_text().unwrap(), "changed");
        allowed.store(false, Ordering::SeqCst);
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match socket.next().await {
                    None
                    | Some(Err(_))
                    | Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => break,
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                        panic!("unauthorized status notification: {text}")
                    }
                    _ => {}
                }
            }
        })
        .await;
        assert!(closed.is_ok());
        kube_server.abort();
        server.abort();
        std::fs::remove_file(token_file).unwrap();
    }
}
