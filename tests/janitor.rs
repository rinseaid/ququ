//! `ququ janitor` against a small fake forge: which merged branches it deletes and which it keeps.
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Command;
use std::sync::{Arc, Mutex};

const RECENT: &str = "2999-01-01T00:00:00Z";
const OLD: &str = "2000-01-01T00:00:00Z";

#[derive(Default)]
struct Forge {
    /// Closed pull requests, newest first.
    closed: Vec<Value>,
    open: Vec<Value>,
    /// Branch name to (tip, protected).
    branches: HashMap<String, (String, bool)>,
    /// Pull request number to the commit it merged (refs/pull/N/head).
    refs: HashMap<i64, String>,
    deleted: Vec<String>,
}

fn pr(number: i64, head: &str, sha: &str, merged: bool) -> Value {
    json!({"number": number, "merged": merged, "updated_at": RECENT,
           "base": {"ref": "main", "repo_id": 1}, "head": {"ref": head, "sha": sha, "repo_id": 1}})
}

impl Forge {
    /// Forgejo's behaviour: while a branch exists, a request's head.sha is the branch tip.
    fn with_live_tips(&self, rows: &[Value]) -> Vec<Value> {
        rows.iter()
            .map(|p| {
                let mut p = p.clone();
                if let Some((tip, _)) = self.branches.get(p["head"]["ref"].as_str().unwrap()) {
                    p["head"]["sha"] = json!(tip);
                }
                p
            })
            .collect()
    }

    fn answer(&mut self, method: &str, url: &str) -> (u16, Value) {
        let (path, query) = url.split_once('?').unwrap_or((url, ""));
        let query: HashMap<&str, &str> = query.split('&').filter_map(|kv| kv.split_once('=')).collect();
        let path = path.strip_prefix("/api/v1/repos/o/r").expect(path);
        if path == "/pulls" {
            let rows = if query["state"] == "open" { self.open.clone() } else { self.with_live_tips(&self.closed) };
            let page: usize = query["page"].parse().unwrap();
            let size: usize = query["limit"].parse().unwrap();
            return (200, json!(rows.into_iter().skip((page - 1) * size).take(size).collect::<Vec<_>>()));
        }
        if let Some(number) = path.strip_prefix("/git/refs/pull/").and_then(|p| p.strip_suffix("/head")) {
            return match self.refs.get(&number.parse().unwrap()) {
                Some(sha) => (200, json!([{"ref": format!("refs/pull/{number}/head"), "object": {"sha": sha}}])),
                None => (404, json!({})),
            };
        }
        let name = path.strip_prefix("/branches/").expect(path).to_owned();
        match (method, self.branches.get(&name)) {
            (_, None) => (404, json!({})),
            ("DELETE", Some(_)) => {
                self.branches.remove(&name);
                self.deleted.push(name);
                (204, json!(null))
            }
            (_, Some((tip, protected))) => (200, json!({"protected": protected, "commit": {"id": tip}})),
        }
    }
}

fn serve(forge: Arc<Mutex<Forge>>) -> String {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
    std::thread::spawn(move || {
        for request in server.incoming_requests() {
            let (status, body) = forge.lock().unwrap().answer(&request.method().to_string(), request.url());
            let payload = if body.is_null() { vec![] } else { serde_json::to_vec(&body).unwrap() };
            let _ = request.respond(tiny_http::Response::from_data(payload).with_status_code(status));
        }
    });
    url
}

fn janitor(forge: &Arc<Mutex<Forge>>, dry_run: bool) -> String {
    let url = serve(forge.clone());
    let dir = std::env::temp_dir().join(format!("ququ-janitor-{}-{dry_run}-{:p}", std::process::id(), forge));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("token"), "t").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ququ"))
        .arg("janitor")
        .env_clear()
        .envs([
            ("PATH", std::env::var("PATH").unwrap().as_str()),
            ("TRAIN_FORGE", "forgejo"),
            ("FORGEJO_URL", url.as_str()),
            ("TRAIN_REPO", "o/r"),
            ("TRAIN_USER", "bot"),
            ("FORGEJO_TOKEN_FILE", dir.join("token").to_str().unwrap()),
            ("TRAIN_STATE_BACKEND", "file"),
            ("TRAIN_STATE_FILE", dir.join("state.json").to_str().unwrap()),
            ("DRY_RUN", if dry_run { "1" } else { "0" }),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn branch(sha: &str) -> (String, bool) {
    (sha.to_owned(), false)
}

fn forge_with(closed: Vec<Value>, branches: Vec<(&str, (String, bool))>) -> Arc<Mutex<Forge>> {
    let refs =
        closed.iter().map(|p| (p["number"].as_i64().unwrap(), p["head"]["sha"].as_str().unwrap().to_owned())).collect();
    let branches = branches.into_iter().map(|(n, b)| (n.to_owned(), b)).collect();
    Arc::new(Mutex::new(Forge { closed, branches, refs, ..Forge::default() }))
}

#[test]
fn deletes_only_merged_same_repo_unmoved_unprotected_branches() {
    let mut fork = pr(4, "feat/fork", "ddd", true);
    fork["head"]["repo_id"] = json!(2);
    let mut gate = pr(6, "feat/gate", "fff", true);
    gate["base"]["ref"] = json!("gate");
    let mut old = pr(8, "feat/old", "hhh", true);
    old["updated_at"] = json!(OLD);
    let mut older = pr(9, "feat/older-still", "iii", true);
    older["updated_at"] = json!(OLD);
    let forge = forge_with(
        vec![
            pr(1, "feat/a", "aaa", true),
            pr(2, "feat/moved", "bbb", true),
            pr(3, "feat/closed", "ccc", false),
            fork,
            pr(5, "feat/protected", "eee", true),
            gate,
            pr(7, "feat/gone", "ggg", true),
            old,
            older,
        ],
        vec![
            ("feat/a", branch("aaa")),
            ("feat/moved", branch("zzz")),
            ("feat/closed", branch("ccc")),
            ("feat/fork", branch("ddd")),
            ("feat/protected", ("eee".into(), true)),
            ("feat/gate", branch("fff")),
            ("feat/old", branch("hhh")),
            ("feat/older-still", branch("iii")),
        ],
    );
    // The listing is newest first and stops at the first request older than the cutoff.
    forge.lock().unwrap().closed.sort_by_key(|p| std::cmp::Reverse(p["updated_at"].as_str().unwrap().to_owned()));
    // feat/moved merged at bbb; the branch has since moved to zzz.
    let out = janitor(&forge, false);
    assert!(out.contains("deleted 1, kept 1"), "{out}");
    let f = forge.lock().unwrap();
    assert_eq!(f.deleted, ["feat/a"]);
    assert!(f.branches.contains_key("feat/moved") && f.branches.len() == 7);
}

#[test]
fn a_dry_run_deletes_nothing() {
    let forge = forge_with(vec![pr(1, "feat/a", "aaa", true)], vec![("feat/a", branch("aaa"))]);
    let out = janitor(&forge, true);
    assert!(out.contains("feat/a: would delete") && out.contains("deleted 0, kept 0"), "{out}");
    assert!(forge.lock().unwrap().deleted.is_empty());
}

#[test]
fn pages_until_empty() {
    let count = 53;
    let closed = (0..count).map(|n| pr(n + 1, &format!("b/{n}"), &n.to_string(), true)).collect();
    let branches = (0..count).map(|n| (format!("b/{n}"), n.to_string())).collect::<Vec<_>>();
    let forge = forge_with(closed, vec![]);
    forge.lock().unwrap().branches = branches.into_iter().map(|(n, s)| (n, (s, false))).collect();
    let out = janitor(&forge, false);
    assert!(out.contains(&format!("deleted {count}, kept 0")), "{out}");
}

#[test]
fn keeps_a_branch_an_open_request_uses() {
    let forge = forge_with(vec![pr(1, "renovate/x", "aaa", true)], vec![("renovate/x", branch("aaa"))]);
    forge.lock().unwrap().open = vec![pr(2, "renovate/x", "aaa", false)];
    let out = janitor(&forge, false);
    assert!(out.contains("deleted 0, kept 0"), "{out}");
    assert!(forge.lock().unwrap().branches.contains_key("renovate/x"));
}

#[test]
fn keeps_a_branch_whose_merged_head_is_unreadable() {
    let forge = forge_with(vec![pr(1, "feat/a", "aaa", true)], vec![("feat/a", branch("aaa"))]);
    forge.lock().unwrap().refs.clear();
    let out = janitor(&forge, false);
    assert!(out.contains("merged head unreadable, kept"), "{out}");
    assert!(forge.lock().unwrap().branches.contains_key("feat/a"));
}

#[test]
fn a_branch_that_moved_after_the_merge_is_kept_even_though_the_api_reports_the_new_tip() {
    // Forgejo reports head.sha as the live tip while the branch exists, so only refs/pull/N/head shows the move.
    let forge = forge_with(vec![pr(1, "reused", "aaa", true)], vec![("reused", branch("new"))]);
    let out = janitor(&forge, false);
    assert!(out.contains("reused: head moved after merge, kept") && out.contains("deleted 0, kept 1"), "{out}");
}

#[test]
fn the_gitlab_janitor_deletes_a_merged_unmoved_branch_and_keeps_a_moved_one() {
    let branches = Arc::new(Mutex::new(HashMap::from([
        ("feat/a".to_owned(), ("aaa".to_owned(), false)),
        ("feat/moved".to_owned(), ("zzz".to_owned(), false)),
        ("feat/protected".to_owned(), ("eee".to_owned(), true)),
    ])));
    let deleted = Arc::new(Mutex::new(Vec::<String>::new()));
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
    let (b, d) = (branches.clone(), deleted.clone());
    std::thread::spawn(move || {
        for request in server.incoming_requests() {
            let (method, path) = (request.method().to_string(), request.url().to_owned());
            let (status, body) = if path.contains("/merge_requests") {
                let page = path.contains("page=1");
                let mr = |iid: i64, branch: &str, sha: &str| json!({"iid": iid, "source_branch": branch, "sha": sha, "source_project_id": 7, "target_project_id": 7});
                let rows = [mr(1, "feat/a", "aaa"), mr(2, "feat/moved", "bbb"), mr(3, "feat/protected", "eee")];
                (200, json!(if page { rows.to_vec() } else { vec![] }))
            } else {
                let name = path.split("/repository/branches/").nth(1).unwrap().replace("%2F", "/");
                let mut branches = b.lock().unwrap();
                match (method.as_str(), branches.get(&name).cloned()) {
                    (_, None) => (404, json!({})),
                    ("DELETE", Some(_)) => {
                        branches.remove(&name);
                        d.lock().unwrap().push(name);
                        (204, json!(null))
                    }
                    (_, Some((tip, protected))) => {
                        (200, json!({"protected": protected, "default": false, "commit": {"id": tip}}))
                    }
                }
            };
            let payload = if body.is_null() { vec![] } else { serde_json::to_vec(&body).unwrap() };
            let _ = request.respond(tiny_http::Response::from_data(payload).with_status_code(status));
        }
    });
    let dir = std::env::temp_dir().join(format!("ququ-janitor-gl-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("token"), "t").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ququ"))
        .arg("janitor")
        .env_clear()
        .envs([
            ("PATH", std::env::var("PATH").unwrap().as_str()),
            ("GITLAB_URL", url.as_str()),
            ("TRAIN_PROJECT_PATH", "repos/fixture"),
            ("TRAIN_USER", "bot"),
            ("GITLAB_TOKEN_FILE", dir.join("token").to_str().unwrap()),
            ("TRAIN_STATE_BACKEND", "file"),
            ("TRAIN_STATE_FILE", dir.join("state.json").to_str().unwrap()),
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("deleted 1, kept 1"),
        "{stdout} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(*deleted.lock().unwrap(), ["feat/a"]);
}
