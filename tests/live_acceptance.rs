//! Live acceptance of the merge train on its fixture repository, and offline tests of its forge adapters.
//!
//! The live counterpart of `tests/gitlab.rs` and `tests/forgejo.rs`, from the 2026-12-01 rounds that
//! found three bugs the fake GitLab could not reach. Run it before a cutover, after a forge upgrade,
//! and after any change to the controller. It asserts outcomes and fails on any failure:
//!
//! ```text
//! cargo test --test live_acceptance -- --ignored --nocapture
//! TRAIN_FORGE=forgejo cargo test --test live_acceptance -- --ignored --nocapture
//! TRAIN_ACCEPTANCE_SCENARIOS=refused,combo cargo test --test live_acceptance -- --ignored --nocapture
//! ```
//!
//! Scenarios (default: all but restart): refused, combo, push, unassign, main, conflict, restart.
//!
//! - refused: a commit no pipeline ran on, pushed straight to main, is refused by the tested-commit
//!   hook (a server-side hook on your forge), and main does not move.
//! - combo: x, y, z where y passes alone and fails after x. Three cars test at once; y is blamed only
//!   after x's car passes, handed back once; x and z land.
//! - push: a request is pushed to mid-train. It re-enters after its own pipeline; main has its new content.
//! - unassign: a request is unassigned mid-train. It is withdrawn silently; the rest land.
//! - main: main is moved by hand mid-train, to a tested commit (the hook refuses any other). Every car
//!   is rebuilt on it; the requests land on top of it.
//! - conflict: q, r conflict with each other, s does not. r waits, q and s land, then r is handed back
//!   for conflicting with main (the blocked-on-a-landed-car bug).
//! - restart: one request needing a rebase, with the operator deleting the pod during the landing's
//!   sync step (the lost-clone bug). Needs the operator; the run prints the command and waits.
//!
//! Environment:
//!
//! - `TRAIN_FORGE`: `gitlab` (default) or `forgejo`.
//! - `TRAIN_ACCEPTANCE_SCENARIOS`: comma-separated scenario names (default: all but restart).
//! - `TRAIN_ACCEPTANCE_TIMEOUT`: seconds per wait (default 1200). Forgejo's runner is shared with the
//!   shadow CI, so a car can queue far longer there.
//! - GitLab trains the fixture project with Deployment ququ-fixture: `GITLAB_URL` must answer for an
//!   identity that can push to the fixture; `GITLAB_TOKEN_FOR_ACCEPTANCE` (optional private token),
//!   `GITLAB_FIXTURE_PROJECT` (default `yourgroup/merge-train-fixture`) and
//!   `GITLAB_FIXTURE_TRAIN_USER` (default `your-train-bot`).
//! - Forgejo trains the fixture repository with Deployment ququ-fixture: `FORGEJO_URL` (a port-forward
//!   or service address), `FORGEJO_TOKEN_FOR_ACCEPTANCE` (the token of the acceptance bot user on the
//!   fixture repository) and `FORGEJO_FIXTURE_REPO` (default `youruser/merge-train-fixture`).
//!
//! What differs on Forgejo:
//! - a request is a pull request opened through the API and assigned to the bot at creation;
//! - a car's pipeline is the push runs on its branch, read from /actions/runs, since a car has no request;
//! - a hand move of main must be the tip of a merge-train/main/* branch whose push runs passed, because
//!   that is the Forgejo hook's rule. The `main` and `restart` scenarios push the hand commit to
//!   merge-train/main/acc-<run>-<name>, wait for its runs, move main to it and delete the branch.
//!
//! Both need kubectl read access to the ququ namespace. The run writes to the fixture only and refuses
//! to start if the controller is configured for anything else. Every branch and file it creates is named
//! after the run, so runs never collide and the fixture's main only grows.
mod common;
use common::forgejo_fake::{acceptance_routes, parse_query, validate, validate_with};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const NS: &str = "ququ";

// Plumbing ----------------------------------------------------------------------------------------

/// A failed check or a refused call. `code` is the HTTP status when a forge refused a request.
#[derive(Debug, Clone)]
struct Failed {
    message: String,
    code: Option<u16>,
}

fn failed(message: impl Into<String>) -> Failed {
    Failed { message: message.into(), code: None }
}

type Res<T> = Result<T, Failed>;
type HttpFn = Box<dyn Fn(&str, &str, &[(String, String)], Option<&Value>) -> Res<Value>>;

fn civil(seconds: u64) -> (u64, u64, u64, u64, u64, u64) {
    let (days, rest) = (seconds / 86400 + 719_468, seconds % 86400);
    let era = days / 146_097;
    let doe = days % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (month, day, rest / 3600, rest / 60 % 60, rest % 60, yoe + era * 400)
}

fn epoch() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

/// The run's name: month, day, hour, minute, second (UTC), so runs never collide.
fn run_name() -> String {
    let (mo, d, h, mi, s, _) = civil(epoch());
    format!("{mo:02}{d:02}{h:02}{mi:02}{s:02}")
}

fn log(message: &str) {
    let (_, _, h, m, s, _) = civil(epoch());
    println!("{h:02}:{m:02}:{s:02} {message}");
    let _ = std::io::stdout().flush();
}

fn check(condition: bool, message: &str) -> Res<()> {
    if !condition {
        return Err(failed(message));
    }
    log(&format!("  ok: {message}"));
    Ok(())
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::Bool(true) => true,
    }
}

/// Percent-encodes like Python's `quote`: unreserved characters stay, and `/` only when `keep_slash` is false.
fn quote(text: &str, keep_slash: bool) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            out += &format!("%{b:02X}");
        }
    }
    out
}

fn curl_quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '\\' => out += "\\\\",
            '"' => out += "\\\"",
            '\n' => out += "\\n",
            '\r' => out += "\\r",
            '\t' => out += "\\t",
            c => out.push(c),
        }
    }
    out + "\""
}

/// A JSON request through curl; the configuration (and so the token) goes in on stdin, never argv.
fn curl_json(method: &str, url: &str, headers: &[(String, String)], data: Option<&Value>) -> Res<Value> {
    let mut config = format!("url = {}\nrequest = {}\n", curl_quote(url), curl_quote(method));
    config += "header = \"Content-Type: application/json\"\n";
    for (k, v) in headers {
        config += &format!("header = {}\n", curl_quote(&format!("{k}: {v}")));
    }
    if let Some(data) = data {
        config += &format!("data-raw = {}\n", curl_quote(&data.to_string()));
    }
    let mut child = Command::new("curl")
        .args(["-q", "-sS", "--max-time", "30", "-w", "\n%{http_code}", "-K", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| failed(format!("curl is required: {e}")))?;
    child.stdin.take().unwrap().write_all(config.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    if !out.status.success() {
        return Err(failed(format!("curl failed: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let (body, code) = text.rsplit_once('\n').ok_or_else(|| failed("no status line from curl"))?;
    let code: u16 = code.trim().parse().map_err(|_| failed("bad status line from curl"))?;
    if code >= 400 {
        return Err(Failed { message: format!("HTTP {code}: {}", body.trim()), code: Some(code) });
    }
    Ok(if body.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(body).map_err(|e| failed(e.to_string()))?
    })
}

fn kubectl(args: &[&str]) -> Res<String> {
    let out = Command::new("kubectl")
        .args(["-n", NS])
        .args(args)
        .output()
        .map_err(|e| failed(format!("kubectl is required: {e}")))?;
    if !out.status.success() {
        return Err(failed(format!("kubectl {args:?} failed: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn train_state(fx: &Fixture) -> Res<Value> {
    let text = kubectl(&["get", "configmap", fx.state_configmap(), "-o", r"jsonpath={.data.state\.json}"])?;
    serde_json::from_str(&text).map_err(|e| failed(format!("state is not JSON: {e}")))
}

/// The git calls an adapter makes: a real clone live, a recorder offline.
trait Git {
    fn git(&self, args: &[&str]) -> Res<String>;
}

fn sleep(seconds: f64) {
    std::thread::sleep(Duration::from_secs_f64(seconds));
}

fn int_list(value: &Value) -> Vec<i64> {
    value.as_array().map(|a| a.iter().filter_map(|x| x["id"].as_i64()).collect()).unwrap_or_default()
}

// The forge adapters --------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Forge {
    GitLab,
    Forgejo,
}

/// A request as the scenarios read it.
#[derive(Debug, PartialEq, Eq)]
struct Req {
    state: String,
    assignees: Vec<i64>,
    author: i64,
}

struct Fixture {
    forge: Forge,
    base: String,
    token: String,
    /// The fixture project (GitLab) or repository (Forgejo), as `owner/name`.
    project: String,
    train_user: String,
    http: HttpFn,
    login: RefCell<Option<String>>,
}

const PAGE: usize = 50;

impl Fixture {
    fn from_env(forge: &str) -> Fixture {
        let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_owned());
        match forge {
            "gitlab" => Fixture::gitlab(
                env("GITLAB_URL", "").trim_end_matches('/'),
                &env("GITLAB_TOKEN_FOR_ACCEPTANCE", ""),
                &env("GITLAB_FIXTURE_PROJECT", "yourgroup/merge-train-fixture"),
                &env("GITLAB_FIXTURE_TRAIN_USER", "your-train-bot"),
                Box::new(curl_json),
            ),
            "forgejo" => Fixture::forgejo(
                env("FORGEJO_URL", "").trim_end_matches('/'),
                &env("FORGEJO_TOKEN_FOR_ACCEPTANCE", ""),
                &env("FORGEJO_FIXTURE_REPO", "youruser/merge-train-fixture"),
                Box::new(curl_json),
            ),
            other => panic!("TRAIN_FORGE={other}: choose gitlab or forgejo"),
        }
    }

    fn gitlab(base: &str, token: &str, project: &str, train_user: &str, http: HttpFn) -> Fixture {
        Fixture {
            forge: Forge::GitLab,
            base: base.into(),
            token: token.into(),
            project: project.into(),
            train_user: train_user.into(),
            http,
            login: RefCell::new(None),
        }
    }

    fn forgejo(base: &str, token: &str, repo: &str, http: HttpFn) -> Fixture {
        Fixture {
            forge: Forge::Forgejo,
            base: base.into(),
            token: token.into(),
            project: repo.into(),
            train_user: "ququ".into(),
            http,
            login: RefCell::new(None),
        }
    }

    fn gl(&self) -> bool {
        self.forge == Forge::GitLab
    }

    fn pref(&self) -> String {
        if self.gl() {
            format!("/projects/{}", quote(&self.project, false))
        } else {
            format!("/repos/{}", self.project)
        }
    }

    fn api(&self, method: &str, path: &str, data: Option<&Value>) -> Res<Value> {
        let (prefix, headers) = if self.gl() {
            let mut h = vec![];
            if !self.token.is_empty() {
                h.push(("PRIVATE-TOKEN".to_owned(), self.token.clone()));
            }
            ("/api/v4", h)
        } else {
            ("/api/v1", vec![("Authorization".to_owned(), format!("token {}", self.token))])
        };
        (self.http)(method, &format!("{}{prefix}{path}", self.base), &headers, data)
    }

    fn deployment(&self) -> &'static str {
        "ququ-fixture"
    }

    fn state_configmap(&self) -> &'static str {
        "ququ-fixture-state"
    }

    fn pod_label(&self) -> &'static str {
        "ququ-fixture"
    }

    /// The tested-commit hook's refusal text.
    fn refusal(&self) -> &'static str {
        if self.gl() {
            "no pipeline passed on"
        } else {
            "moves only to a tested commit"
        }
    }

    /// GitLab: a hand commit is tested by an unassigned request's own pipeline (the hook accepts any
    /// tested commit). Forgejo: the hook accepts only the tip of a merge-train/main/* branch whose
    /// push runs passed.
    fn hand_prefix(&self) -> &'static str {
        if self.gl() {
            "acc-"
        } else {
            "merge-train/main/acc-"
        }
    }

    fn login(&self) -> Res<String> {
        if self.login.borrow().is_none() {
            let who = self.api("GET", "/user", None)?;
            *self.login.borrow_mut() = Some(who["login"].as_str().ok_or_else(|| failed("no login"))?.to_owned());
        }
        Ok(self.login.borrow().clone().unwrap())
    }

    fn clone_url(&self) -> String {
        format!("{}/{}.git", self.base, self.project)
    }

    /// Credentials for git over HTTP through GIT_CONFIG_* entries, never argv, as the controller does (Forgejo).
    fn git_env(&self) -> Res<Vec<(String, String)>> {
        if self.gl() {
            return Ok(vec![]);
        }
        use base64::Engine;
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", self.login()?, self.token));
        Ok(vec![
            ("GIT_CONFIG_COUNT".into(), "1".into()),
            ("GIT_CONFIG_KEY_0".into(), "http.extraHeader".into()),
            ("GIT_CONFIG_VALUE_0".into(), format!("Authorization: Basic {basic}")),
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ])
    }

    /// A problem with the controller's own configuration, or None.
    fn check_deployment(&self, values: &HashMap<String, String>) -> Option<String> {
        let get = |k: &str| values.get(k).map(String::as_str).unwrap_or("None");
        if self.gl() {
            if get("TRAIN_PROJECT_PATH") != self.project {
                return Some(format!("the controller trains {}, not {}", get("TRAIN_PROJECT_PATH"), self.project));
            }
        } else if get("TRAIN_FORGE") != "forgejo" || get("TRAIN_REPO") != self.project {
            return Some(format!(
                "the controller trains {} {}, not forgejo {}",
                get("TRAIN_FORGE"),
                get("TRAIN_REPO"),
                self.project
            ));
        }
        if get("TRAIN_USER") != self.train_user {
            return Some(format!(
                "the controller runs as {}, not {}; update this script",
                get("TRAIN_USER"),
                self.train_user
            ));
        }
        None
    }

    fn open_request(&self, repo: &dyn Git, branch: &str, title: &str, assign: bool) -> Res<i64> {
        if self.gl() {
            let mut args: Vec<String> = ["push", "-q", "origin", branch].map(str::to_owned).into();
            for o in ["merge_request.create", "merge_request.target=main", &format!("merge_request.title={title}")] {
                args.extend(["-o".into(), o.to_owned()]);
            }
            if assign {
                args.extend(["-o".into(), format!("merge_request.assign={}", self.train_user)]);
            }
            repo.git(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
            for _ in 0..20 {
                let rows = self.api("GET", &format!("{}/merge_requests?source_branch={branch}", self.pref()), None)?;
                if let Some(first) = rows.as_array().and_then(|r| r.first()) {
                    return first["iid"].as_i64().ok_or_else(|| failed("merge request without an iid"));
                }
                sleep(1.0);
            }
            return Err(failed(format!("merge request for {branch} never appeared")));
        }
        repo.git(&["push", "-q", "origin", branch])?;
        let mut body = json!({"head": branch, "base": "main", "title": title});
        if assign {
            body["assignees"] = json!([self.train_user]);
        }
        for attempt in 0..10 {
            match self.api("POST", &format!("{}/pulls", self.pref()), Some(&body)) {
                Ok(pull) => return pull["number"].as_i64().ok_or_else(|| failed("pull request without a number")),
                Err(error) => {
                    // Forgejo can answer 404 or 422 for a branch it has not finished recording.
                    let code = error.code.unwrap_or(0);
                    if ![404, 422].contains(&code) || attempt == 9 {
                        return Err(failed(format!("pull request for {branch} was refused: HTTP {code}")));
                    }
                    sleep(1.0);
                }
            }
        }
        unreachable!()
    }

    fn start_hand(&self, repo: &dyn Git, branch: &str, title: &str) -> Res<()> {
        if self.gl() {
            self.open_request(repo, branch, title, false).map(|_| ())
        } else {
            // The branch push starts the car workflow (on: push: branches: [merge-train/**]).
            repo.git(&["push", "-q", "origin", branch]).map(|_| ())
        }
    }

    fn source_branch(&self, iid: i64) -> Res<String> {
        let branch = if self.gl() {
            self.api("GET", &format!("{}/merge_requests/{iid}", self.pref()), None)?["source_branch"].clone()
        } else {
            self.api("GET", &format!("{}/pulls/{iid}", self.pref()), None)?["head"]["ref"].clone()
        };
        branch.as_str().map(str::to_owned).ok_or_else(|| failed("no source branch"))
    }

    fn request(&self, iid: i64) -> Res<Req> {
        if self.gl() {
            let m = self.api("GET", &format!("{}/merge_requests/{iid}", self.pref()), None)?;
            return Ok(Req {
                state: m["state"].as_str().unwrap_or("").to_owned(),
                assignees: int_list(&m["assignees"]),
                author: m["author"]["id"].as_i64().unwrap_or(0),
            });
        }
        let p = self.api("GET", &format!("{}/pulls/{iid}", self.pref()), None)?;
        let state = if p["merged"] == true {
            "merged"
        } else if p["state"] == "open" {
            "opened"
        } else {
            "closed"
        };
        Ok(Req {
            state: state.into(),
            assignees: int_list(&p["assignees"]),
            author: p["user"]["id"].as_i64().unwrap_or(0),
        })
    }

    fn notes(&self, iid: i64) -> Res<Vec<String>> {
        let rows = if self.gl() {
            self.api("GET", &format!("{}/merge_requests/{iid}/notes?per_page=100", self.pref()), None)?
        } else {
            // ListIssueComments returns comments only, no system events.
            self.api("GET", &format!("{}/issues/{iid}/comments", self.pref()), None)?
        };
        Ok(rows
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter(|n| n["system"] != true)
            .map(|n| n["body"].as_str().unwrap_or("").to_owned())
            .collect())
    }

    fn unassign(&self, iid: i64) -> Res<()> {
        if self.gl() {
            self.api("PUT", &format!("{}/merge_requests/{iid}", self.pref()), Some(&json!({"assignee_ids": []})))?;
        } else {
            // EditIssue replaces the assignees whenever the key is present, so [] clears them.
            self.api("PATCH", &format!("{}/issues/{iid}", self.pref()), Some(&json!({"assignees": []})))?;
        }
        Ok(())
    }

    /// The push runs on a branch for one commit, folded as the controller does: newest run per workflow;
    /// failed if any failed or was cancelled, None while any is unfinished or none exists, else success.
    fn run_status(&self, branch: &str, sha: &str) -> Res<Option<String>> {
        let query =
            format!("event=push&ref={}&head_sha={sha}&limit={PAGE}", quote(&format!("refs/heads/{branch}"), false));
        let runs = self.api("GET", &format!("{}/actions/runs?{query}", self.pref()), None)?;
        let mut newest: BTreeMap<String, Value> = BTreeMap::new();
        for run in runs["workflow_runs"].as_array().cloned().unwrap_or_default() {
            let key = run["workflow_id"].as_str().unwrap_or("").to_owned();
            if newest.get(&key).is_none_or(|old| run["id"].as_i64() > old["id"].as_i64()) {
                newest.insert(key, run);
            }
        }
        let statuses: Vec<&str> = newest.values().map(|r| r["status"].as_str().unwrap_or("")).collect();
        if statuses.iter().any(|s| ["failure", "cancelled"].contains(s)) {
            return Ok(Some("failed".into()));
        }
        let counted: Vec<&&str> = statuses.iter().filter(|s| **s != "skipped").collect();
        if counted.is_empty() || counted.iter().any(|s| ***s != *"success") {
            return Ok(None);
        }
        Ok(Some("success".into()))
    }

    /// The status of the hand commit's own pipeline: success, failed, or None while unknown or running.
    fn hand_status(&self, branch: &str, sha: &str) -> Res<Option<String>> {
        if !self.gl() {
            return self.run_status(branch, sha);
        }
        let rows = self.api("GET", &format!("{}/merge_requests?source_branch={branch}", self.pref()), None)?;
        let iid = rows.as_array().and_then(|r| r.first()).and_then(|m| m["iid"].as_i64());
        let runs = match iid {
            Some(iid) => self.api("GET", &format!("{}/merge_requests/{iid}/pipelines", self.pref()), None)?,
            None => json!([]),
        };
        let status =
            runs.as_array().and_then(|r| r.iter().find(|p| p["sha"] == sha)).and_then(|p| p["status"].as_str());
        Ok(status.filter(|s| ["success", "failed", "canceled", "skipped"].contains(s)).map(str::to_owned))
    }

    fn car_branches(&self) -> Res<Vec<String>> {
        if self.gl() {
            let rows = self.api("GET", &format!("{}/repository/branches?search=merge-train", self.pref()), None)?;
            return Ok(rows
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(|b| b["name"].as_str().map(str::to_owned))
                .collect());
        }
        let (mut out, mut page) = (vec![], 1);
        loop {
            let rows = self.api("GET", &format!("{}/branches?page={page}&limit={PAGE}", self.pref()), None)?;
            let rows = rows.as_array().cloned().unwrap_or_default();
            out.extend(
                rows.iter()
                    .filter_map(|b| b["name"].as_str())
                    .filter(|n| n.starts_with("merge-train/"))
                    .map(str::to_owned),
            );
            if rows.len() < PAGE {
                return Ok(out);
            }
            page += 1;
        }
    }

    fn main_head(&self) -> Res<String> {
        let branch = self.api(
            "GET",
            &format!("{}/{}branches/main", self.pref(), if self.gl() { "repository/" } else { "" }),
            None,
        )?;
        branch["commit"]["id"].as_str().map(str::to_owned).ok_or_else(|| failed("no main head"))
    }

    fn car_passed(&self, landed: &Value) -> Res<bool> {
        if self.gl() {
            let runs =
                self.api("GET", &format!("{}/merge_requests/{}/pipelines", self.pref(), landed["car_mr"]), None)?;
            return Ok(runs
                .as_array()
                .is_some_and(|r| r.iter().any(|p| p["sha"] == landed["head"] && p["status"] == "success")));
        }
        Ok(self
            .run_status(&format!("merge-train/main/{}", landed["car"]), landed["head"].as_str().unwrap_or(""))?
            .as_deref()
            == Some("success"))
    }

    fn after_hand_push(&self, repo: &dyn Git, branch: &str) -> Res<()> {
        if self.gl() {
            return Ok(());
        }
        // The hand branch looks like a car; leaving it would fail "no car branches left".
        repo.git(&["push", "-q", "origin", "--delete", branch]).map(|_| ())
    }
}

// The live run ----------------------------------------------------------------------------------------

struct Acc {
    fx: Fixture,
    run: String,
    timeout: u64,
    dir: PathBuf,
    env: Vec<(String, String)>,
}

impl Git for Acc {
    fn git(&self, args: &[&str]) -> Res<String> {
        let out = self.run_git(args);
        if !out.status.success() {
            let text = String::from_utf8_lossy(if out.stderr.is_empty() { &out.stdout } else { &out.stderr })
                .trim()
                .to_owned();
            let tail: String = text.chars().rev().take(400).collect::<Vec<_>>().into_iter().rev().collect();
            return Err(failed(format!("git {} failed: {tail}", args[0])));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }
}

impl Acc {
    fn new(fx: Fixture, run: String, timeout: u64) -> Res<Acc> {
        let env = fx.git_env()?;
        let dir = std::env::temp_dir().join(format!("train-acceptance-{}-{run}", std::process::id()));
        let out = Command::new("git")
            .args(["clone", "-q", &fx.clone_url()])
            .arg(&dir)
            .envs(env.iter().cloned())
            .output()
            .unwrap();
        if !out.status.success() {
            return Err(failed(format!("clone failed: {}", String::from_utf8_lossy(&out.stderr).trim())));
        }
        Ok(Acc { fx, run, timeout, dir, env })
    }

    fn run_git(&self, args: &[&str]) -> std::process::Output {
        Command::new("git")
            .arg("-C")
            .arg(&self.dir)
            .args(["-c", "user.name=train-acceptance", "-c", "user.email=train-acceptance@noreply.invalid"])
            .args(args)
            .envs(self.env.iter().cloned())
            .output()
            .unwrap()
    }

    fn state(&self) -> Res<Value> {
        train_state(&self.fx)
    }

    fn wait(&self, desc: &str, cond: &dyn Fn(&Value) -> bool, limit: u64) -> Res<Value> {
        let end = Instant::now() + Duration::from_secs(limit);
        while Instant::now() < end {
            let s = self.state()?;
            if cond(&s) {
                log(&format!("reached: {desc}"));
                return Ok(s);
            }
            sleep(2.0);
        }
        let cars: Vec<(Value, Value)> = self.state()?["cars"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|c| (c["iid"].clone(), c["status"].clone()))
            .collect();
        Err(failed(format!("timed out waiting for {desc}; cars {cars:?}")))
    }

    fn commit(&self, branch: &str, files: &[(String, String)], base: &str, message: Option<&str>) -> Res<String> {
        self.git(&["fetch", "-q", "origin"])?;
        self.git(&["checkout", "-q", "-B", branch, base])?;
        for (name, content) in files {
            std::fs::write(self.dir.join(name), content).map_err(|e| failed(e.to_string()))?;
        }
        self.git(&["add", "-A"])?;
        let message = message.map(str::to_owned).unwrap_or_else(|| format!("acceptance {}: {branch}", self.run));
        self.git(&["commit", "-q", "-m", &message])?;
        self.git(&["rev-parse", "HEAD"])
    }

    fn open_mr(&self, name: &str, files: &[(String, String)], base: &str) -> Res<i64> {
        let branch = format!("acc-{}-{name}", self.run);
        self.commit(&branch, files, base, None)?;
        let iid = self.fx.open_request(self, &branch, &format!("acceptance {} {name}", self.run), true)?;
        log(&format!("opened {name} !{iid}"));
        Ok(iid)
    }

    fn push_to(&self, iid: i64, files: &[(String, String)]) -> Res<()> {
        let branch = self.fx.source_branch(iid)?;
        self.commit(&branch, files, &format!("origin/{branch}"), None)?;
        self.git(&["push", "-q", "origin", &branch]).map(|_| ())
    }

    /// Start the pipeline that makes a hand commit tested: an unassigned request's own pipeline on
    /// GitLab, the push runs of a car-named branch on Forgejo.
    fn start_tested(&self, files: &[(String, String)], name: &str) -> Res<(String, String)> {
        let branch = format!("{}{}-{name}", self.fx.hand_prefix(), self.run);
        let sha = self.commit(&branch, files, "origin/main", None)?;
        self.fx.start_hand(self, &branch, &format!("acceptance {} {name} (moved to main by hand)", self.run))?;
        Ok((branch, sha))
    }

    fn wait_tested(&self, branch: &str, sha: &str) -> Res<()> {
        let end = Instant::now() + Duration::from_secs(self.timeout);
        while Instant::now() < end {
            match self.fx.hand_status(branch, sha)?.as_deref() {
                Some("success") => return Ok(()),
                Some(other) => return Err(failed(format!("the hand commit's own pipeline {other}"))),
                None => sleep(3.0),
            }
        }
        Err(failed("the hand commit's pipeline did not finish"))
    }

    fn push_sha_to_main(&self, sha: &str, branch: Option<&str>) -> Res<()> {
        let out = self.run_git(&["push", "origin", &format!("{sha}:refs/heads/main")]);
        if !out.status.success() {
            let text = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            let tail: String = text.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
            return Err(failed(format!("moving main by hand to tested {} was refused: {tail}", &sha[..10])));
        }
        match branch {
            Some(branch) => self.fx.after_hand_push(self, branch),
            None => Ok(()),
        }
    }

    /// Move main by hand with a tested commit: the tested-commit hook refuses any other.
    fn push_main(&self, files: &[(String, String)], name: &str) -> Res<String> {
        let (branch, sha) = self.start_tested(files, name)?;
        self.wait_tested(&branch, &sha)?;
        self.push_sha_to_main(&sha, Some(&branch))?;
        Ok(sha)
    }

    /// (ok, output) of pushing a commit no pipeline ran on straight to main.
    fn push_untested_main(&self, files: &[(String, String)]) -> Res<(bool, String)> {
        let sha = self.commit(&format!("acc-{}-untested", self.run), files, "origin/main", None)?;
        let out = self.run_git(&["push", "origin", &format!("{sha}:refs/heads/main")]);
        Ok((
            out.status.success(),
            format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)),
        ))
    }

    fn main_has(&self, name: &str) -> Res<bool> {
        self.git(&["fetch", "-q", "origin"])?;
        Ok(self.git(&["ls-tree", "--name-only", "origin/main"])?.lines().any(|l| l == name))
    }

    fn main_file(&self, name: &str) -> Res<String> {
        self.git(&["fetch", "-q", "origin"])?;
        self.git(&["show", &format!("origin/main:{name}")])
    }

    fn main_contains(&self, sha: &str) -> Res<bool> {
        self.git(&["fetch", "-q", "origin"])?;
        Ok(self.run_git(&["merge-base", "--is-ancestor", sha, "origin/main"]).status.success())
    }

    fn merged(&self, iids: &[i64]) -> Res<()> {
        for iid in iids {
            check(self.fx.request(*iid)?.state == "merged", &format!("!{iid} merged"))?;
        }
        Ok(())
    }

    fn handed_back(&self, iid: i64, words: &str) -> Res<()> {
        let m = self.fx.request(iid)?;
        check(
            m.state == "opened" && m.assignees == [m.author],
            &format!("!{iid} open and assigned back to its author"),
        )?;
        let said: Vec<String> =
            self.fx.notes(iid)?.into_iter().filter(|n| n.starts_with("Merge train stopped")).collect();
        check(said.len() == 1 && said[0].contains(words), &format!("!{iid} has exactly one stop note saying '{words}'"))
    }

    fn common(&self, iids: &[i64]) -> Res<()> {
        check(self.fx.car_branches()?.is_empty(), "no car branches left")?;
        let main = self.fx.main_head()?;
        let s = self.state()?;
        let landed: Vec<Value> = s["history"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|h| h["mr"].as_i64().is_some_and(|m| iids.contains(&m)) && h["outcome"] == "merged")
            .collect();
        if !landed.is_empty() {
            check(
                landed.iter().any(|h| h["target"] == main.as_str()),
                "main is the commit the last landing's car tested",
            )?;
            for h in &landed {
                let head = h["head"].as_str().unwrap_or("");
                check(
                    self.fx.car_passed(h)?,
                    &format!("!{}'s car pipeline passed on {}", h["mr"], &head[..10.min(head.len())]),
                )?;
            }
        }
        check(!truthy(&s["halted"]), "train not halted")
    }
}

/// Every one of `iids` rides a testing car, in any order: the train skips a request whose own pipeline
/// has not passed yet, so cars follow pipeline completion, not the order the requests were opened.
fn testing(iids: Vec<i64>) -> impl Fn(&Value) -> bool {
    move |s| {
        let riding: Vec<i64> = s["cars"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| c["status"] == "testing")
            .filter_map(|c| c["iid"].as_i64())
            .collect();
        iids.iter().all(|i| riding.contains(i))
    }
}

/// Every request has a final outcome and the train is idle with nothing left to clean up.
fn settled(iids: Vec<i64>) -> impl Fn(&Value) -> bool {
    move |s| {
        let done: Vec<i64> = s["history"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|h| ["merged", "stopped", "withdrawn"].contains(&h["outcome"].as_str().unwrap_or("")))
            .filter_map(|h| h["mr"].as_i64())
            .collect();
        let queued: Vec<i64> = s["queue"].as_array().into_iter().flatten().filter_map(|e| e["iid"].as_i64()).collect();
        iids.iter().all(|i| done.contains(i))
            && !truthy(&s["cars"])
            && !truthy(&s["landing"])
            && !truthy(&s["cleanup"])
            && !queued.iter().any(|q| iids.contains(q))
    }
}

fn idle(s: &Value) -> bool {
    !truthy(&s["cars"]) && !truthy(&s["landing"]) && !truthy(&s["queue"])
}

fn file(name: String, content: &str) -> (String, String) {
    (name, content.to_owned())
}

// The scenarios ---------------------------------------------------------------------------------------

fn combo(a: &Acc) -> Res<()> {
    let run = &a.run;
    let x = a.open_mr("x", &[file(format!("x-{run}.txt"), "x\n")], "origin/main")?;
    let y = a.open_mr(
        "y",
        &[file(format!("y-{run}.txt"), "y\n"), file(format!("conflicts-with-x-{run}.txt"), "y\n")],
        "origin/main",
    )?;
    let z = a.open_mr("z", &[file(format!("z-{run}.txt"), "z\n")], "origin/main")?;
    let s = a.wait("three cars testing at once", &testing(vec![x, y, z]), a.timeout)?;
    // x and y fail only together, so whichever rides ahead lands and the one behind is handed back.
    let order: Vec<i64> = s["cars"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["status"] == "testing")
        .filter_map(|c| c["iid"].as_i64())
        .collect();
    let position = |iid: i64| order.iter().position(|o| *o == iid).unwrap();
    let mut pair = [(x, "x"), (y, "y")];
    pair.sort_by_key(|(iid, _)| position(*iid));
    let [(ahead, name_a), (behind, name_b)] = pair;
    log(&format!("!{ahead} ({name_a}) rides ahead of !{behind} ({name_b})"));
    a.wait("settled", &settled(vec![x, y, z]), a.timeout)?;
    a.merged(&[ahead, z])?;
    a.handed_back(behind, "its train car failed")?;
    check(a.main_has(&format!("{name_a}-{run}.txt"))?, &format!("{name_a}'s change is on main"))?;
    check(!a.main_has(&format!("{name_b}-{run}.txt"))?, &format!("{name_b}'s change is not on main"))?;
    a.common(&[x, y, z])
}

fn push(a: &Acc) -> Res<()> {
    let run = &a.run;
    let e = a.open_mr("e", &[file(format!("e-{run}.txt"), "e\n")], "origin/main")?;
    let f = a.open_mr("f", &[file(format!("f-{run}.txt"), "f1\n")], "origin/main")?;
    let g = a.open_mr("g", &[file(format!("g-{run}.txt"), "g\n")], "origin/main")?;
    a.wait("three cars testing", &testing(vec![e, f, g]), a.timeout)?;
    a.push_to(f, &[file(format!("f-{run}.txt"), "f2\n")])?;
    log(&format!("pushed to !{f}"));
    a.wait("settled", &settled(vec![e, f, g]), a.timeout)?;
    a.merged(&[e, f, g])?;
    check(
        a.main_file(&format!("f-{run}.txt"))? == "f2",
        "main has the pushed content, not the tested-before-push one",
    )?;
    a.common(&[e, f, g])
}

fn unassign(a: &Acc) -> Res<()> {
    let run = &a.run;
    let i = a.open_mr("i", &[file(format!("i-{run}.txt"), "i\n")], "origin/main")?;
    let j = a.open_mr("j", &[file(format!("j-{run}.txt"), "j\n")], "origin/main")?;
    let k = a.open_mr("k", &[file(format!("k-{run}.txt"), "k\n")], "origin/main")?;
    a.wait("three cars testing", &testing(vec![i, j, k]), a.timeout)?;
    a.fx.unassign(j)?;
    log(&format!("unassigned !{j}"));
    a.wait("settled", &settled(vec![i, j, k]), a.timeout)?;
    a.merged(&[i, k])?;
    let m = a.fx.request(j)?;
    check(
        m.state == "opened" && m.assignees.is_empty() && a.fx.notes(j)?.is_empty(),
        &format!("!{j} withdrawn silently, left open"),
    )?;
    check(!a.main_has(&format!("j-{run}.txt"))?, "the unassigned change is not on main")?;
    a.common(&[i, j, k])
}

fn main_moved(a: &Acc) -> Res<()> {
    let run = &a.run;
    // The hand commit's own pipeline runs alongside the requests', so it is tested before the cars land.
    let (branch, hand) = a.start_tested(&[file(format!("hand-{run}.txt"), "pushed by hand\n")], "hand")?;
    let l = a.open_mr("l", &[file(format!("l-{run}.txt"), "l\n")], "origin/main")?;
    let m = a.open_mr("m", &[file(format!("m-{run}.txt"), "m\n")], "origin/main")?;
    a.wait("two cars testing", &testing(vec![l, m]), a.timeout)?;
    a.wait_tested(&branch, &hand)?;
    a.push_sha_to_main(&hand, Some(&branch))?;
    log(&format!("pushed main by hand {}", &hand[..10]));
    a.wait("settled", &settled(vec![l, m]), a.timeout)?;
    a.merged(&[l, m])?;
    check(a.main_contains(&hand)?, "the hand-pushed commit is kept, under the landed requests")?;
    a.common(&[l, m])
}

fn conflict(a: &Acc) -> Res<()> {
    let run = &a.run;
    let shared = format!("shared-{run}.txt");
    let q = a.open_mr("q", &[file(shared.clone(), "q\n")], "origin/main")?;
    let r = a.open_mr("r", &[file(shared, "r\n")], "origin/main")?;
    let s = a.open_mr("s", &[file(format!("s-{run}.txt"), "s\n")], "origin/main")?;
    a.wait("settled", &settled(vec![q, r, s]), a.timeout)?;
    a.merged(&[q, s])?;
    a.handed_back(r, "conflicts with main")?;
    a.common(&[q, r, s])
}

fn pods(a: &Acc) -> Res<Vec<String>> {
    let out = kubectl(&[
        "get",
        "pods",
        "-l",
        &format!("app.kubernetes.io/name={}", a.fx.pod_label()),
        "-o",
        "jsonpath={.items[*].metadata.name}",
    ])?;
    Ok(out.split_whitespace().map(str::to_owned).collect())
}

fn restart(a: &Acc) -> Res<()> {
    let run = &a.run;
    let old = a.git(&["rev-parse", "origin/main"])?;
    let t = a.open_mr("t", &[file(format!("t-{run}.txt"), "t\n")], &old)?;
    a.push_main(&[file(format!("t-base-{run}.txt"), "moves main so t needs a rebase\n")], "t-base")?;
    let before = pods(a)?;
    // Follow the running pod's log: it vanishes with the pod, and its last line proves the SIGTERM fix.
    let followed = std::env::temp_dir().join(format!("train-old-pod-{}-{run}.log", std::process::id()));
    let mut followers: Vec<std::process::Child> = before
        .iter()
        .map(|p| {
            Command::new("kubectl")
                .args(["-n", NS, "logs", "-f", "--since=1s", p])
                .stdout(std::fs::OpenOptions::new().create(true).append(true).open(&followed).unwrap())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    println!(
        "\nOPERATOR: run this now; it deletes the controller pod once the train starts\nlanding. The state's sync phase can commit and clear between two polls, so watch\nthe log instead:\n\n  kubectl -n {NS} logs -f deploy/{} | grep -m1 -q '\"event\": \"landing\"' && sleep 2 && \\\n  kubectl -n {NS} delete pod -l app.kubernetes.io/name={} --wait=false\n",
        a.fx.deployment(),
        a.fx.pod_label()
    );
    a.wait("settled", &settled(vec![t]), a.timeout)?;
    a.merged(&[t])?;
    let now = pods(a)?;
    check(now.iter().any(|p| !before.contains(p)), "the controller pod was replaced during the run")?;
    for follower in &mut followers {
        let end = Instant::now() + Duration::from_secs(60);
        while follower.try_wait().unwrap().is_none() {
            if Instant::now() > end {
                let _ = follower.kill();
                let _ = follower.wait();
                break;
            }
            sleep(0.2);
        }
    }
    let text = std::fs::read_to_string(&followed).unwrap_or_default();
    check(text.contains("stopped-by-sigterm"), "the deleted pod stopped on SIGTERM instead of ticking on")?;
    a.common(&[t])
}

fn refused(a: &Acc) -> Res<()> {
    let before = a.fx.main_head()?;
    let (ok, output) = a.push_untested_main(&[file(format!("untested-{}.txt", a.run), "no pipeline ran on this\n")])?;
    check(!ok, "a push of an untested commit to main is refused")?;
    check(output.contains(a.fx.refusal()), "the refusal is the tested-commit hook's")?;
    check(a.fx.main_head()? == before, "main did not move")
}

type Scenario = fn(&Acc) -> Res<()>;

const SCENARIOS: [(&str, Scenario); 7] = [
    ("refused", refused),
    ("combo", combo),
    ("push", push),
    ("unassign", unassign),
    ("main", main_moved),
    ("conflict", conflict),
    ("restart", restart),
];

/// Refuses to run unless the controller is configured for the fixture and idle.
fn preflight(fx: &Fixture) -> Result<(), String> {
    let text = kubectl(&["get", "deploy", fx.deployment(), "-o", "jsonpath={.spec.template.spec.containers[0].env}"])
        .map_err(|e| e.message)?;
    let env: Vec<Value> = serde_json::from_str(&text).map_err(|e| format!("deployment env is not JSON: {e}"))?;
    let values: HashMap<String, String> =
        env.iter().filter_map(|e| Some((e["name"].as_str()?.to_owned(), e["value"].as_str()?.to_owned()))).collect();
    if let Some(problem) = fx.check_deployment(&values) {
        return Err(format!("{problem}; refusing to run"));
    }
    let s = train_state(fx).map_err(|e| e.message)?;
    if truthy(&s["cars"]) || truthy(&s["queue"]) || truthy(&s["landing"]) || truthy(&s["halted"]) {
        return Err(format!(
            "the train is not idle; wait for it, or read `kubectl -n ququ get configmap {}` first",
            fx.state_configmap()
        ));
    }
    Ok(())
}

/// The live run: needs a real forge, a fixture repository, a token and kubectl. See the module comment.
#[test]
#[ignore = "runs against a real forge and cluster; see the module comment"]
fn live_acceptance() {
    let wanted: Vec<String> = match std::env::var("TRAIN_ACCEPTANCE_SCENARIOS") {
        Ok(list) if !list.is_empty() => list.split(',').map(|s| s.trim().to_owned()).collect(),
        _ => SCENARIOS.iter().map(|s| s.0.to_owned()).filter(|n| n != "restart").collect(),
    };
    let unknown: Vec<&String> = wanted.iter().filter(|n| !SCENARIOS.iter().any(|s| s.0 == n.as_str())).collect();
    assert!(unknown.is_empty(), "unknown scenario(s) {unknown:?}; choose from {:?}", SCENARIOS.map(|s| s.0));
    let timeout = std::env::var("TRAIN_ACCEPTANCE_TIMEOUT").ok().and_then(|v| v.parse().ok()).unwrap_or(1200);
    let fixture = Fixture::from_env(&std::env::var("TRAIN_FORGE").unwrap_or_else(|_| "gitlab".into()));
    let run = run_name();
    if let Err(problem) = preflight(&fixture) {
        panic!("{problem}");
    }
    let acc = Acc::new(fixture, run.clone(), timeout).unwrap_or_else(|e| panic!("{}", e.message));
    let mut failures = vec![];
    for name in &wanted {
        log(&format!("============ {name} run {run}"));
        let scenario = SCENARIOS.iter().find(|s| s.0 == name).unwrap().1;
        if let Err(error) = scenario(&acc) {
            failures.push(name.clone());
            log(&format!("FAIL {name} : {}", error.message));
            acc.wait("train idle before the next scenario", &idle, timeout).unwrap_or_else(|e| panic!("{}", e.message));
        }
    }
    let passed: Vec<&String> = wanted.iter().filter(|n| !failures.contains(n)).collect();
    log(&format!("passed: {passed:?} failed: {failures:?}"));
    assert!(failures.is_empty(), "failed scenarios: {failures:?}");
}

// Offline tests of the adapters -------------------------------------------------------------------------
//
// The scenarios themselves only run live. The Forgejo adapter is exercised against a fake that
// validates every request against the acceptance routes of the Forgejo contract first, so a call the
// real server would refuse cannot pass.

const REPO: &str = "/repos/youruser/merge-train-fixture";
const FORGEJO_REPO: &str = "youruser/merge-train-fixture";

type Call = (String, String, HashMap<String, Vec<String>>, Option<Value>);

#[derive(Default)]
struct FakeForgejo {
    calls: Vec<Call>,
    pulls: BTreeMap<i64, Value>,
    branches: Vec<String>,
    runs: Vec<Value>,
    refuse_create: u32,
}

fn forgejo_fixture() -> (Fixture, Rc<RefCell<FakeForgejo>>) {
    let fake = Rc::new(RefCell::new(FakeForgejo { branches: vec!["main".into()], ..FakeForgejo::default() }));
    let shared = fake.clone();
    let http: HttpFn = Box::new(move |method, url, headers, data| {
        let mut fake = shared.borrow_mut();
        let rest = url.strip_prefix("http://forgejo.test").unwrap();
        let (path, raw) = rest.split_once('?').unwrap_or((rest, ""));
        let query = parse_query(raw);
        let headers: HashMap<String, String> =
            headers.iter().map(|(k, v)| (k.to_ascii_lowercase(), v.clone())).collect();
        if let Some((code, message)) = validate_with(&acceptance_routes(), method, path, &query, data, &headers) {
            return Err(Failed { message, code: Some(code) });
        }
        let path = path.strip_prefix("/api/v1").unwrap().to_owned();
        fake.calls.push((method.to_owned(), path.clone(), query.clone(), data.cloned()));
        let number = |p: &str| p.rsplit('/').next().unwrap().parse::<i64>().unwrap();
        match (method, path.as_str()) {
            ("GET", "/user") => Ok(json!({"login": "merge-train-acceptance", "id": 9})),
            ("POST", p) if p == format!("{REPO}/pulls") => {
                if fake.refuse_create > 0 {
                    fake.refuse_create -= 1;
                    return Err(Failed { message: "unrecorded".into(), code: Some(422) });
                }
                let n = fake.pulls.len() as i64 + 1;
                let data = data.unwrap();
                let assignees: Vec<Value> =
                    data["assignees"].as_array().into_iter().flatten().map(|a| json!({"id": 2, "login": a})).collect();
                fake.pulls.insert(n, json!({"number": n, "state": "open", "merged": false, "user": {"id": 9}, "head": {"ref": data["head"]}, "assignees": assignees}));
                Ok(fake.pulls[&n].clone())
            }
            ("GET", p) if p.starts_with(&format!("{REPO}/pulls/")) => Ok(fake.pulls[&number(p)].clone()),
            ("PATCH", p) if p.starts_with(&format!("{REPO}/issues/")) => {
                fake.pulls.get_mut(&number(p)).unwrap()["assignees"] = json!([]);
                Ok(json!({}))
            }
            ("GET", p) if p.ends_with("/comments") => Ok(json!([{"body": "Merge train stopped: x"}])),
            ("GET", p) if p == format!("{REPO}/branches") => {
                let page: usize = query["page"][0].parse().unwrap();
                let limit: usize = query["limit"][0].parse().unwrap();
                Ok(json!(fake
                    .branches
                    .iter()
                    .skip((page - 1) * limit)
                    .take(limit)
                    .map(|b| json!({"name": b}))
                    .collect::<Vec<_>>()))
            }
            ("GET", p) if p == format!("{REPO}/branches/main") => Ok(json!({"commit": {"id": "a".repeat(40)}})),
            ("GET", p) if p == format!("{REPO}/actions/runs") => {
                let rows: Vec<Value> = fake
                    .runs
                    .iter()
                    .filter(|r| {
                        r["event"] == query["event"][0].as_str()
                            && r["ref"] == query["ref"][0].as_str()
                            && r["commit_sha"] == query["head_sha"][0].as_str()
                    })
                    .cloned()
                    .collect();
                Ok(json!({"total_count": rows.len(), "workflow_runs": rows}))
            }
            _ => panic!("unhandled {method} {path}"),
        }
    });
    (Fixture::forgejo("http://forgejo.test", "token", FORGEJO_REPO, http), fake)
}

#[derive(Default)]
struct FakeRepo {
    pushed: RefCell<Vec<Vec<String>>>,
}

impl Git for FakeRepo {
    fn git(&self, args: &[&str]) -> Res<String> {
        self.pushed.borrow_mut().push(args.iter().map(|a| (*a).to_owned()).collect());
        Ok(String::new())
    }
}

fn run_row(id: i64, workflow: &str, status: &str, reference: &str, sha: &str, event: &str) -> Value {
    json!({"id": id, "workflow_id": workflow, "status": status, "ref": reference, "commit_sha": sha, "event": event})
}

fn run(id: i64, workflow: &str, status: &str) -> Value {
    run_row(id, workflow, status, "refs/heads/merge-train/main/7", &"c".repeat(40), "push")
}

#[test]
fn open_request_pushes_then_opens_assigned_to_the_bot() {
    let (fixture, fake) = forgejo_fixture();
    let repo = FakeRepo::default();
    fake.borrow_mut().refuse_create = 2; // a branch Forgejo has not finished recording
    let number = fixture.open_request(&repo, "acc-1-x", "acceptance 1 x", true).unwrap();
    assert_eq!(number, 1);
    assert_eq!(*repo.pushed.borrow(), [["push", "-q", "origin", "acc-1-x"]]);
    let posted: Vec<Call> = fake.borrow().calls.iter().filter(|c| c.0 == "POST").cloned().collect();
    let expected = json!({"head": "acc-1-x", "base": "main", "title": "acceptance 1 x", "assignees": ["ququ"]});
    assert_eq!(posted.len(), 3);
    for call in posted {
        assert_eq!(
            (call.0.as_str(), call.1.as_str(), call.2.len(), call.3.as_ref()),
            ("POST", format!("{REPO}/pulls").as_str(), 0, Some(&expected))
        );
    }
}

#[test]
fn open_request_gives_up_on_a_lasting_refusal() {
    let (fixture, fake) = forgejo_fixture();
    fake.borrow_mut().refuse_create = 99;
    let error = fixture.open_request(&FakeRepo::default(), "acc-1-x", "t", true).unwrap_err();
    assert!(error.message.contains("422"), "{}", error.message);
}

#[test]
fn request_is_read_in_the_scenarios_shape() {
    let (fixture, fake) = forgejo_fixture();
    fixture.open_request(&FakeRepo::default(), "acc-1-x", "t", true).unwrap();
    assert_eq!(fixture.request(1).unwrap(), Req { state: "opened".into(), assignees: vec![2], author: 9 });
    fake.borrow_mut()
        .pulls
        .get_mut(&1)
        .unwrap()
        .as_object_mut()
        .unwrap()
        .extend([("state".into(), json!("closed")), ("merged".into(), json!(true))]);
    assert_eq!(fixture.request(1).unwrap().state, "merged");
    fake.borrow_mut().pulls.get_mut(&1).unwrap()["merged"] = json!(false);
    assert_eq!(fixture.request(1).unwrap().state, "closed");
    assert_eq!(fixture.source_branch(1).unwrap(), "acc-1-x");
}

#[test]
fn unassign_clears_every_assignee() {
    let (fixture, fake) = forgejo_fixture();
    fixture.open_request(&FakeRepo::default(), "acc-1-x", "t", true).unwrap();
    fixture.unassign(1).unwrap();
    assert_eq!(fake.borrow().calls.last().unwrap().3, Some(json!({"assignees": []})));
    assert!(fixture.request(1).unwrap().assignees.is_empty());
}

#[test]
fn run_status_folds_the_newest_run_per_workflow() {
    let (fixture, fake) = forgejo_fixture();
    let (branch, sha) = ("merge-train/main/7", "c".repeat(40));
    assert_eq!(fixture.run_status(branch, &sha).unwrap(), None, "no run yet: keep waiting");
    fake.borrow_mut().runs = vec![run(1, "ci.yml", "failure"), run(2, "lint.yml", "success")];
    assert_eq!(fixture.run_status(branch, &sha).unwrap().as_deref(), Some("failed"));
    fake.borrow_mut().runs.push(run(3, "ci.yml", "running"));
    assert_eq!(fixture.run_status(branch, &sha).unwrap(), None, "the newer ci run replaces the failed one");
    fake.borrow_mut().runs.push(run(4, "ci.yml", "success"));
    assert_eq!(fixture.run_status(branch, &sha).unwrap().as_deref(), Some("success"));
    fake.borrow_mut().runs.push(run(5, "lint.yml", "cancelled"));
    assert_eq!(fixture.run_status(branch, &sha).unwrap().as_deref(), Some("failed"));
    fake.borrow_mut().runs = vec![run(1, "ci.yml", "skipped")];
    assert_eq!(fixture.run_status(branch, &sha).unwrap(), None, "skipped alone is not a pass");
    fake.borrow_mut().runs = vec![
        run_row(1, "ci.yml", "success", "refs/heads/merge-train/main/7", &"d".repeat(40), "push"),
        run_row(2, "ci.yml", "success", "refs/heads/merge-train/main/7", &"c".repeat(40), "pull_request"),
    ];
    assert_eq!(fixture.run_status(branch, &sha).unwrap(), None, "other commits and events do not count");
}

#[test]
fn car_passed_reads_the_landed_cars_branch() {
    let (fixture, fake) = forgejo_fixture();
    fake.borrow_mut().runs = vec![run(1, "ci.yml", "success"), run(2, "lint.yml", "success")];
    assert!(fixture.car_passed(&json!({"car": 7, "head": "c".repeat(40), "car_mr": null})).unwrap());
    assert!(!fixture.car_passed(&json!({"car": 8, "head": "c".repeat(40), "car_mr": null})).unwrap());
}

#[test]
fn car_branches_pages_and_keeps_only_merge_train() {
    let (fixture, fake) = forgejo_fixture();
    let mut branches = vec!["main".to_owned()];
    branches.extend((0..60).map(|i| format!("acc-{i}")));
    branches.extend(["merge-train/main/9".into(), "merge-train/main/acc-1-hand".into()]);
    fake.borrow_mut().branches = branches;
    assert_eq!(fixture.car_branches().unwrap(), ["merge-train/main/9", "merge-train/main/acc-1-hand"]);
    assert_eq!(fixture.main_head().unwrap(), "a".repeat(40));
}

#[test]
fn hand_commit_is_a_car_named_branch_removed_after_the_move() {
    // tested-commit-hook.sh moves main only to the tip of a merge-train/main/* branch whose push runs passed.
    let (fixture, _) = forgejo_fixture();
    assert!(fixture.hand_prefix().starts_with("merge-train/main/"));
    let repo = FakeRepo::default();
    fixture.start_hand(&repo, "merge-train/main/acc-1-hand", "t").unwrap();
    fixture.after_hand_push(&repo, "merge-train/main/acc-1-hand").unwrap();
    assert_eq!(
        *repo.pushed.borrow(),
        [
            vec!["push", "-q", "origin", "merge-train/main/acc-1-hand"],
            vec!["push", "-q", "origin", "--delete", "merge-train/main/acc-1-hand"]
        ]
    );
}

#[test]
fn git_credentials_stay_out_of_argv() {
    let (mut fixture, _) = forgejo_fixture();
    fixture.token = "secret-token".into();
    // The adapter asks the forge who the token belongs to; the fake answers.
    let env: HashMap<String, String> = fixture.git_env().unwrap().into_iter().collect();
    assert_eq!(env["GIT_CONFIG_KEY_0"], "http.extraHeader");
    assert!(env["GIT_CONFIG_VALUE_0"].starts_with("Authorization: Basic "));
    assert!(!fixture.clone_url().contains("secret-token"));
}

#[test]
fn preflight_refuses_a_controller_on_another_repository() {
    let (fixture, _) = forgejo_fixture();
    let good: HashMap<String, String> =
        [("TRAIN_FORGE", "forgejo"), ("TRAIN_REPO", FORGEJO_REPO), ("TRAIN_USER", "ququ")]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .into();
    assert_eq!(fixture.check_deployment(&good), None);
    let with = |k: &str, v: &str| {
        let mut m = good.clone();
        m.insert(k.into(), v.into());
        m
    };
    assert!(fixture.check_deployment(&with("TRAIN_REPO", "someone/else")).unwrap().contains("not forgejo"));
    assert!(fixture.check_deployment(&with("TRAIN_FORGE", "gitlab")).unwrap().contains("not forgejo"));
    assert!(fixture.check_deployment(&with("TRAIN_USER", "other")).unwrap().contains("runs as"));
    let gitlab = Fixture::gitlab(
        "http://gitlab",
        "",
        "yourgroup/merge-train-fixture",
        "your-train-bot",
        Box::new(|_, _, _, _| Ok(json!({}))),
    );
    let gl_good: HashMap<String, String> =
        [("TRAIN_PROJECT_PATH", "yourgroup/merge-train-fixture"), ("TRAIN_USER", "your-train-bot")]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .into();
    assert_eq!(gitlab.check_deployment(&gl_good), None);
    let mut other = gl_good.clone();
    other.insert("TRAIN_PROJECT_PATH".into(), "someone/else".into());
    assert!(gitlab.check_deployment(&other).is_some());
}

#[test]
fn gitlab_adapter_keeps_its_calls() {
    type Seen = Rc<RefCell<Vec<(String, String, Option<Value>)>>>;
    let seen: Seen = Rc::default();
    let record = seen.clone();
    let http: HttpFn = Box::new(move |method, url, _headers, data| {
        record.borrow_mut().push((method.to_owned(), url.to_owned(), data.cloned()));
        Ok(if url.ends_with("/pipelines") { json!([{"sha": "c".repeat(40), "status": "success"}]) } else { json!({}) })
    });
    let gitlab = Fixture::gitlab("http://gitlab", "", "yourgroup/merge-train-fixture", "your-train-bot", http);
    assert!(gitlab.car_passed(&json!({"car_mr": 12, "head": "c".repeat(40), "car": 3})).unwrap());
    gitlab.unassign(5).unwrap();
    let project = quote("yourgroup/merge-train-fixture", false);
    assert_eq!(
        *seen.borrow(),
        [
            ("GET".to_owned(), format!("http://gitlab/api/v4/projects/{project}/merge_requests/12/pipelines"), None),
            (
                "PUT".to_owned(),
                format!("http://gitlab/api/v4/projects/{project}/merge_requests/5"),
                Some(json!({"assignee_ids": []}))
            ),
        ]
    );
}

#[test]
fn contract_refuses_bad_pull_requests() {
    let headers: HashMap<String, String> = [("authorization".to_owned(), "token x".to_owned())].into();
    let routes = acceptance_routes();
    let none = HashMap::new();
    let pulls = format!("{REPO}/pulls");
    let check = |body: Value| validate_with(&routes, "POST", &pulls, &none, Some(&body), &headers).map(|v| v.0);
    assert_eq!(check(json!({"head": "a", "base": "main", "title": "t"})), None);
    assert_eq!(check(json!({"head": "a", "base": "main"})), Some(422));
    assert_eq!(check(json!({"head": "a", "base": "main", "title": "t", "assignees": [2]})), Some(422));
    // The controller's own contract still refuses calls only the acceptance makes.
    let body = json!({"head": "a", "base": "main", "title": "t"});
    assert_eq!(validate("POST", &pulls, &none, Some(&body), &headers).map(|v| v.0), Some(404));
    let page = parse_query("page=1&limit=50");
    assert_eq!(validate_with(&routes, "GET", &format!("{REPO}/branches"), &page, None, &headers), None);
}

#[test]
fn testing_accepts_cars_in_any_order() {
    // Fixture run 1206185744: !22's own pipeline passed first, so its car rode ahead of !21's.
    let s = json!({"cars": [{"iid": 22, "status": "testing"}, {"iid": 21, "status": "testing"}, {"iid": 23, "status": "testing"}]});
    assert!(testing(vec![21, 22, 23])(&s));
    assert!(!testing(vec![21, 22, 24])(&s));
    assert!(!testing(vec![21])(&json!({"cars": [{"iid": 21, "status": "passed"}]})));
}
