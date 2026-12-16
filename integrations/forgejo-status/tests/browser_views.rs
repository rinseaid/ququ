//! Opt-in end-to-end checks against the compiled browser WebAssembly.
use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, Response, StatusCode},
    response::Html,
    routing::get,
    Router,
};
use std::{path::PathBuf, process::Command, sync::Arc};

async fn view(Path(scenario): Path<String>) -> Html<String> {
    Html(format!(
        r#"<!doctype html><html><body>
        <div class="issue-content-left"><div class="ui timeline"><div class="timeline-item comment merge box"><div class="content"></div></div></div></div>
        <section id="uiququ-panel" data-owner="{scenario}" data-repo="project" data-pr="42"><button>Refresh</button><div class="uiququ-body"></div></section>
        <script type="module" src="/assets/start.js"></script>
        </body></html>"#
    ))
}

async fn status(Path(scenario): Path<String>) -> (StatusCode, &'static str) {
    match scenario.as_str() {
        "empty" => (StatusCode::OK, "[]"),
        "no-title" => (
            StatusCode::OK,
            r#"[{"pull_request":45,"position":1,"status":"passed"}]"#,
        ),
        "absent" => (
            StatusCode::OK,
            r#"[{"pull_request":43,"position":null,"status":"queued"}]"#,
        ),
        "unavailable" => (StatusCode::SERVICE_UNAVAILABLE, ""),
        "multiple" => (
            StatusCode::OK,
            r#"[{"pull_request":42,"position":1,"status":"testing"},{"pull_request":43,"position":null,"status":"queued"},{"pull_request":44,"position":2,"status":"failed"}]"#,
        ),
        _ => (StatusCode::NOT_FOUND, ""),
    }
}

async fn title(Path((_, number)): Path<(String, u64)>) -> Html<String> {
    let title = match number {
        42 => "First change",
        43 => "Second change",
        44 => "Third change",
        _ => return Html(String::new()),
    };
    Html(format!(r#"<meta property="og:title" content="{title}">"#))
}

async fn asset(State(directory): State<Arc<PathBuf>>, Path(name): Path<String>) -> Response<Body> {
    let kind = match name.as_str() {
        "start.js" | "uiququ_browser.js" => "text/javascript",
        "uiququ_browser_bg.wasm" => "application/wasm",
        _ => {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::empty())
                .unwrap()
        }
    };
    match tokio::fs::read(directory.join(name)).await {
        Ok(bytes) => Response::builder()
            .header(header::CONTENT_TYPE, kind)
            .body(Body::from(bytes))
            .unwrap(),
        Err(_) => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .unwrap(),
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires compiled browser assets and a Chromium executable; see README"]
async fn browser_renders_train_states() {
    let assets = PathBuf::from(
        std::env::var_os("UIQUQU_BROWSER_ASSETS").expect("set UIQUQU_BROWSER_ASSETS"),
    );
    let browser = std::env::var_os("UIQUQU_CHROMIUM").expect("set UIQUQU_CHROMIUM");
    let router = Router::new()
        .route("/view/{scenario}", get(view))
        .route("/uiququ/api/{scenario}/project", get(status))
        .route("/{scenario}/project/pulls/{number}", get(title))
        .route("/assets/{name}", get(asset))
        .with_state(Arc::new(assets));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    for scenario in ["multiple", "empty", "absent", "unavailable", "no-title"] {
        let mut command = Command::new(&browser);
        command.args([
            "--headless",
            "--disable-gpu",
            "--disable-dev-shm-usage",
            "--dump-dom",
            "--virtual-time-budget=5000",
        ]);
        if std::env::var_os("UIQUQU_BROWSER_NO_SANDBOX").is_some() {
            command.arg("--no-sandbox");
        }
        command.arg(format!("http://{address}/view/{scenario}"));
        let output = tokio::task::spawn_blocking(move || command.output())
            .await
            .unwrap()
            .expect("start Chromium");
        assert!(
            output.status.success(),
            "{scenario}: Chromium failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let html = String::from_utf8(output.stdout).unwrap();
        match scenario {
            "multiple" => {
                for text in [
                    "uiququ-row current",
                    "uiququ-dot active",
                    "/multiple/project/pulls/42",
                    "First change",
                    "Car 1 · Testing",
                    "This pull request",
                    "Second change",
                    "Waiting",
                    "Third change",
                    "Car 2 · Failed",
                    "uiququ-dot failed",
                ] {
                    assert!(html.contains(text), "{scenario}: missing {text}: {html}");
                }
                assert!(
                    html.find("First change") < html.find("Second change")
                        && html.find("Second change") < html.find("Third change"),
                    "train order: {html}"
                );
            }
            "no-title" => {
                assert!(
                    html.contains(r#"href="/no-title/project/pulls/45">#45</a>"#),
                    "{html}"
                );
                assert!(html.contains("Car 1 · Passed"), "{html}");
            }
            "empty" => assert!(html.contains("The merge train is empty."), "{html}"),
            "absent" => assert!(
                html.contains("This pull request is not in the train.")
                    && html.contains("Second change"),
                "{html}"
            ),
            "unavailable" => assert!(
                html.contains("Merge train status unavailable. Try refreshing."),
                "{html}"
            ),
            _ => unreachable!(),
        }
    }
    server.abort();
}
