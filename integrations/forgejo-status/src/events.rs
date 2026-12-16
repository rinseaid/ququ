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

impl crate::StateSource for WatchConfig {
    fn watch(&self) -> Option<&Self> {
        Some(self)
    }

    fn read(&self) -> crate::ReadFuture<'_> {
        Box::pin(async move {
            let state = self.configmap(&self.read_token().await?).await?;
            let raw = state
                .pointer("/data/state.json")
                .and_then(serde_json::Value::as_str)
                .ok_or("state unavailable")?;
            uiququ::project_state(raw)
        })
    }
}

impl WatchConfig {
    async fn read_token(&self) -> Result<String, String> {
        tokio::fs::read_to_string(&self.token_file)
            .await
            .map_err(|_| "token unavailable".into())
    }

    fn configmaps_url(&self) -> String {
        format!(
            "{}/api/v1/namespaces/{}/configmaps",
            self.api_base, self.namespace
        )
    }

    async fn configmap(&self, token: &str) -> Result<serde_json::Value, String> {
        let response = self
            .client
            .get(format!("{}/{}", self.configmaps_url(), self.configmap))
            .bearer_auth(token)
            .send()
            .await
            .map_err(|_| "state unavailable")?;
        if !response.status().is_success() {
            return Err("state unavailable".into());
        }
        response
            .json()
            .await
            .map_err(|_| "state unavailable".into())
    }

    async fn changes(&self, token: &str, version: &str) -> Option<reqwest::Response> {
        let response = self
            .client
            .get(self.configmaps_url())
            .bearer_auth(token)
            .query(&[
                ("watch", "true"),
                (
                    "fieldSelector",
                    &format!("metadata.name={}", self.configmap),
                ),
                ("resourceVersion", version),
                ("timeoutSeconds", "60"),
            ])
            .send()
            .await
            .ok()?;
        response.status().is_success().then_some(response)
    }
}

pub(crate) async fn upgrade(
    State(app): State<Arc<App>>,
    Path((owner, repo)): Path<(String, String)>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(watch) = app.source.watch().cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if headers.get(header::ORIGIN).and_then(|h| h.to_str().ok()) != Some(watch.origin.as_str()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(cookie) = app.authorized_cookie(&owner, &repo, &headers).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let cookie = cookie.to_owned();
    ws.on_upgrade(move |socket| stream(socket, app, watch, cookie))
        .into_response()
}

struct Viewer {
    socket: WebSocket,
    app: Arc<App>,
    cookie: String,
}

impl Viewer {
    async fn notify(&mut self) -> bool {
        if !self
            .app
            .auth
            .can_read(&self.app.repository, &self.cookie)
            .await
        {
            return false;
        }
        self.socket
            .send(Message::Text("changed".into()))
            .await
            .is_ok()
    }

    async fn relay_changes(
        &mut self,
        response: reqwest::Response,
        configmap: &str,
        last_version: &mut Option<String>,
        ping: &mut tokio::time::Interval,
    ) -> WatchEnd {
        let mut stream = response.bytes_stream();
        let mut buffer = Vec::new();
        loop {
            tokio::select! {
                message = self.socket.recv() => {
                    if matches!(message, Some(Ok(Message::Close(_))) | None | Some(Err(_))) {
                        return WatchEnd::Disconnect;
                    }
                }
                _ = ping.tick() => {
                    if self.socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                        return WatchEnd::Disconnect;
                    }
                }
                chunk = stream.next() => {
                    let Some(Ok(bytes)) = chunk else { return WatchEnd::Reconnect };
                    buffer.extend_from_slice(&bytes);
                    if buffer.len() > 1_048_576 {
                        return WatchEnd::Disconnect;
                    }
                    while let Some(end) = buffer.iter().position(|&b| b == b'\n') {
                        let line: Vec<_> = buffer.drain(..=end).collect();
                        match parse_change(&line, configmap) {
                            Ok(Change::Ignore) => {}
                            Ok(Change::Reconnect) => return WatchEnd::Reconnect,
                            Err(()) => return WatchEnd::Disconnect,
                            Ok(Change::Notify(version)) => {
                                if version.is_some() {
                                    *last_version = version;
                                }
                                if !self.notify().await {
                                    return WatchEnd::Disconnect;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

enum WatchEnd {
    Reconnect,
    Disconnect,
}

enum Change {
    Ignore,
    Reconnect,
    Notify(Option<String>),
}

fn resource_version(value: &serde_json::Value) -> Option<&str> {
    value.pointer("/metadata/resourceVersion")?.as_str()
}

fn parse_change(line: &[u8], configmap: &str) -> Result<Change, ()> {
    let event: serde_json::Value = serde_json::from_slice(line).map_err(|_| ())?;
    match event.get("type").and_then(serde_json::Value::as_str) {
        Some("ERROR") => Ok(Change::Reconnect),
        Some("ADDED" | "MODIFIED" | "DELETED") => {
            if event
                .pointer("/object/metadata/name")
                .and_then(serde_json::Value::as_str)
                != Some(configmap)
            {
                return Err(());
            }
            Ok(Change::Notify(
                event
                    .get("object")
                    .and_then(resource_version)
                    .map(str::to_owned),
            ))
        }
        _ => Ok(Change::Ignore),
    }
}

async fn stream(socket: WebSocket, app: Arc<App>, watch: WatchConfig, cookie: String) {
    let mut viewer = Viewer {
        socket,
        app,
        cookie,
    };
    let mut last_version = None;
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    while let Ok(token) = watch.read_token().await {
        let Ok(configmap) = watch.configmap(&token).await else {
            break;
        };
        let Some(version) = resource_version(&configmap) else {
            break;
        };
        if last_version.as_deref() != Some(version) && !viewer.notify().await {
            break;
        }
        last_version = Some(version.to_owned());
        let Some(response) = watch.changes(&token, version).await else {
            break;
        };
        if matches!(
            viewer
                .relay_changes(response, &watch.configmap, &mut last_version, &mut ping)
                .await,
            WatchEnd::Disconnect
        ) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AuthFuture, Authorizer};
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
            repository: "example/project".into(),
            source: Box::new(WatchConfig {
                client: reqwest::Client::new(),
                origin: "https://git.example".into(),
                namespace: "test".into(),
                configmap: "state".into(),
                api_base: format!("http://{kube_addr}"),
                token_file: token_file.to_string_lossy().into_owned(),
            }),
        });
        let (code, _, body) = crate::status(
            State(app.clone()),
            Path(("example".into(), "project".into())),
            HeaderMap::from_iter([(header::COOKIE, "session=valid".parse().unwrap())]),
        )
        .await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body, "[]");
        assert!(app.source.watch().is_some());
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
