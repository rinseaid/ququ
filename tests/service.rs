//! The service as one process: two forges, webhooks that wake the trains, and the status panel.
mod common;
use common::forgejo_fake::{self, REPO};
use common::gitlab_fake::{self, GitLabWorld, PROJECT};
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const SECRET: &str = "a-webhook-secret-of-decent-length";

fn http(method: &str, url: &str, body: &[u8], headers: &[(&str, &str)]) -> (u16, Vec<u8>) {
    let rest = url.strip_prefix("http://").unwrap();
    let (host, path) = rest.split_once('/').map_or((rest, "/".to_owned()), |(h, p)| (h, format!("/{p}")));
    let mut stream = TcpStream::connect(host).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut head = format!("{method} {path} HTTP/1.0\r\nHost: {host}\r\nContent-Length: {}\r\n", body.len());
    for (k, v) in headers {
        head += &format!("{k}: {v}\r\n");
    }
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(b"\r\n").unwrap();
    stream.write_all(body).unwrap();
    let mut raw = vec![];
    stream.read_to_end(&mut raw).unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let status =
        String::from_utf8_lossy(&raw[..split]).lines().next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    (status, raw[split + 4..].to_vec())
}

fn eventually(what: &str, seconds: u64, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn one_service_trains_two_forges_on_webhooks_alone() {
    // The poll interval is far beyond the test: anything that happens after the first pass, a webhook did.
    let fj = forgejo_fake::world(3);
    let gl = gitlab_fake::world(3);
    let dir = fj.tmp.clone();
    std::fs::write(dir.join("token"), "token").unwrap();
    std::fs::write(dir.join("secret"), format!("{SECRET}\n")).unwrap();
    std::fs::create_dir_all(dir.join("state")).unwrap();
    let port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        probe.local_addr().unwrap().port()
    };
    let config = format!(
        r#"
listen = "127.0.0.1:{port}"
poll_seconds = 3600
state_dir = "{d}/state"
work_dir = "{d}/clones"
[defaults]
user = "{user}"
token_file = "{d}/token"
webhook_secret_file = "{d}/secret"
[[repo]]
name = "forgejo-repo"
url = "{fj_url}"
repo = "{REPO}"
git_url = "file://{fj_git}"
autodetect_manual_merge = true
[[repo]]
name = "gitlab-repo"
forge = "gitlab"
url = "{gl_url}"
repo = "{PROJECT}"
git_url = "file://{gl_git}"
"#,
        d = dir.display(),
        user = forgejo_fake::TRAIN,
        fj_url = fj.api.url,
        fj_git = fj.server.path.display(),
        gl_url = gl.api.url,
        gl_git = gl.server.path.display(),
    );
    std::fs::write(dir.join("ququ.toml"), config).unwrap();
    let a = fj.forge().open_pr("a", &[("a.txt", "a")]);
    let b = gl.open_mr("b", &[("b.txt", Some("b"))]);
    let log = std::fs::File::create(dir.join("log")).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ququ"))
        .args(["--config", dir.join("ququ.toml").to_str().unwrap()])
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        eventually("the service to listen", 30, || {
            TcpStream::connect(format!("127.0.0.1:{port}")).is_ok()
                && http("GET", &format!("{base}/healthz"), b"", &[]).0 == 200
        });
        let poke = || {
            let body = br#"{"ref":"refs/heads/a"}"#;
            let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
            mac.update(body);
            let signature = hex::encode(mac.finalize().into_bytes());
            assert_eq!(
                http("POST", &format!("{base}/ququ/hooks/forgejo-repo"), body, &[("X-Forgejo-Signature", &signature)])
                    .0,
                202
            );
            assert_eq!(
                http("POST", &format!("{base}/ququ/hooks/gitlab-repo"), b"{}", &[("X-Gitlab-Token", SECRET)]).0,
                202
            );
            fj.forge().finish();
            let mut gitlab = gl.gl();
            gitlab.process();
            gitlab.finish_all();
        };
        assert_eq!(
            http("POST", &format!("{base}/ququ/hooks/forgejo-repo"), b"{}", &[("X-Forgejo-Signature", "00")]).0,
            401
        );
        assert_eq!(
            http("POST", &format!("{base}/ququ/hooks/gitlab-repo"), b"{}", &[("X-Gitlab-Token", "wrong")]).0,
            401
        );
        assert_eq!(http("POST", &format!("{base}/ququ/hooks/nobody"), b"{}", &[]).0, 404);

        let panel = format!("{base}/ququ/api/{REPO}");
        assert_eq!(http("GET", &panel, b"", &[]).0, 404, "no cookie");
        assert_eq!(http("GET", &panel, b"", &[("Cookie", "session=bad")]).0, 404);
        let (status, body) = http("GET", &panel, b"", &[("Cookie", "session=ok")]);
        assert_eq!(status, 200);
        let view: Value = serde_json::from_slice(&body).unwrap();
        assert!(view["trains"].as_array().unwrap().len() == 1 && view["trains"][0]["branch"] == "main", "{view}");
        assert_eq!(http("GET", &format!("{base}/ququ/api/{PROJECT}"), b"", &[("Cookie", "session=ok")]).0, 404);
        assert!(gl.api.cookies.lock().unwrap().is_empty(), "a Forgejo cookie reached GitLab");
        assert!(String::from_utf8_lossy(&http("GET", &format!("{base}/ququ/panel.js"), b"", &[]).1)
            .contains("QuQu merge train"));

        eventually("both requests to land", 120, || {
            poke();
            std::thread::sleep(Duration::from_secs(1));
            fj.forge().prs[&a].merged && gl.gl().mrs[&b].state == "merged"
        });
    }));
    let _ = Command::new("kill").args(["-TERM", &child.id().to_string()]).status();
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = std::fs::read_to_string(dir.join("log")).unwrap();
    if let Err(panic) = outcome {
        eprintln!("service log:\n{text}");
        std::panic::resume_unwind(panic);
    }
    assert!(status.is_some_and(|s| s.success()), "did not stop cleanly on SIGTERM:\n{text}");
    let events: Vec<Value> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let merged: std::collections::BTreeSet<&str> =
        events.iter().filter(|e| e["event"] == "merged").filter_map(|e| e["repo"].as_str()).collect();
    assert_eq!(merged, ["forgejo-repo", "gitlab-repo"].into(), "{text}");
    assert_eq!(events.last().unwrap()["event"], "stopped-by-sigterm");
    let _ = (Stdio::null(), std::fs::remove_dir_all(&dir));
    let _ = std::fs::remove_dir_all(&gl.tmp);
}
