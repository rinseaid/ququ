//! The running service as a process: it stops promptly on SIGTERM, and a disabled train idles.
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn term(pid: u32) {
    assert!(Command::new("kill").args(["-TERM", &pid.to_string()]).status().unwrap().success());
}

/// Waits up to 20 s: a process that ignores SIGTERM sits in its long wait and fails here.
fn finish(mut child: std::process::Child) -> (std::process::ExitStatus, String) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            let mut rest = String::new();
            child.stdout.take().unwrap().read_to_string(&mut rest).unwrap();
            return (status, rest);
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the process ignored SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_running_loop_exits_promptly_on_sigterm() {
    // Every call fails fast against closed local ports; the loop then waits 60 s for the next pass.
    let dir = std::env::temp_dir().join(format!("ququ-sigterm-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("token"), "t").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ququ"))
        .env_clear()
        .envs([
            ("PATH", std::env::var("PATH").unwrap().as_str()),
            ("TRAIN_ENABLED", "true"),
            ("GITLAB_URL", "http://127.0.0.1:9"),
            ("GITLAB_TOKEN_FILE", dir.join("token").to_str().unwrap()),
            ("TRAIN_PROJECT_PATH", "repos/fixture"),
            ("TRAIN_USER", "train-bot"),
            ("TRAIN_STATE_NAMESPACE", "ququ"),
            ("TRAIN_KUBE_API", "http://127.0.0.1:9"),
            ("TRAIN_KUBE_TOKEN_FILE", ""),
            ("TRAIN_WORKDIR", dir.join("repo").to_str().unwrap()),
            ("TRAIN_POLL_SECONDS", "60"),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut first).unwrap();
    let event: Value = serde_json::from_str(&first).expect(&first);
    assert!(event["event"] == "tick" || event["event"] == "error", "{first}");
    term(child.id());
    let (status, out) = finish(child);
    assert!(status.success(), "{status} {out}");
    assert!(out.contains("stopped-by-sigterm"), "{out}");
}

#[test]
fn a_disabled_train_idles_without_reading_anything_until_sigterm() {
    // TRAIN_ENABLED false keeps the replica Running: it logs `disabled` once, needs no token file and
    // touches no API (both URLs are closed ports), and exits 0 on SIGTERM.
    let mut child = Command::new(env!("CARGO_BIN_EXE_ququ"))
        .env_clear()
        .envs([
            ("PATH", std::env::var("PATH").unwrap().as_str()),
            ("TRAIN_ENABLED", "false"),
            ("TRAIN_FORGE", "forgejo"),
            ("FORGEJO_URL", "http://127.0.0.1:9"),
            ("FORGEJO_TOKEN_FILE", "/nonexistent/token"),
            ("TRAIN_REPO", "youruser/your-repo"),
            ("TRAIN_KUBE_API", "http://127.0.0.1:9"),
            ("TRAIN_POLL_SECONDS", "1"),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut first).unwrap();
    let event: Value = serde_json::from_str(&first).expect(&first);
    assert!(event["event"] == "disabled" && event["train"] == "youruser/your-repo", "{first}");
    std::thread::sleep(Duration::from_secs(2));
    assert!(child.try_wait().unwrap().is_none(), "a disabled train exited instead of idling");
    term(child.id());
    let (status, out) = finish(child);
    assert!(status.success(), "{status} {out}");
    let events: Vec<String> =
        out.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()["event"].as_str().unwrap().to_owned()).collect();
    assert_eq!(events, ["stopped-by-sigterm"], "{out}");
}
