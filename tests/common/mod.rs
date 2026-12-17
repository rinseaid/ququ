//! Shared harness for the scenario suites: a real bare git repository with a push log, a fake
//! forge and a fake Kubernetes ConfigMap API served over loopback HTTP, and one `ququ once` process
//! per tick. A crash is that process killed mid-request or mid-push.
//!
//! The forge fakes live in the suites (`gitlab.rs`, `forgejo.rs`); they implement `Transport`.
#![allow(dead_code)]
pub mod forgejo_fake;
pub mod gitlab_fake;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

pub const ZERO: &str = "0000000000000000000000000000000000000000";
pub const NAMESPACE: &str = "ququ";
pub const STATE: &str = "ququ-fixture-state";

/// A process death, as the fake forge or fake Kubernetes API sees it.
#[derive(Debug)]
pub struct Crash;

pub type Reply = Result<(u16, Vec<u8>), Crash>;

/// One HTTP exchange: method, path with query, request headers (lower-cased names), body.
pub trait Transport: Send {
    fn call(&mut self, method: &str, path: &str, headers: &HashMap<String, String>, body: Option<Vec<u8>>) -> Reply;
}

pub fn json_reply(status: u16, value: &Value) -> Reply {
    Ok((status, serde_json::to_vec(value).unwrap()))
}

pub fn git_in(dir: &Path, args: &[&str], env: &[(String, String)]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(args).envs(env.iter().cloned()).output().unwrap();
    assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

pub fn scratch() -> PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let dir =
        std::env::temp_dir().join(format!("ququ-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst)));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const HOOK: &str = r#"#!/bin/sh
opts=""
i=0
while [ "$i" -lt "${GIT_PUSH_OPTION_COUNT:-0}" ]; do
  eval "o=\$GIT_PUSH_OPTION_$i"
  opts="$opts $o"
  i=$((i + 1))
done
while read -r old new ref; do
  echo "$old $new $ref |$opts" >> "$GIT_DIR/pushlog"
done
"#;

/// The forge's git side: a bare repository whose post-receive hook logs every ref update and push
/// option, plus a developer clone that makes commits.
#[derive(Clone)]
pub struct Server {
    pub root: PathBuf,
    pub path: PathBuf,
    pub dev: PathBuf,
    env: Vec<(String, String)>,
}

impl Server {
    pub fn new(root: &Path) -> Server {
        let env: Vec<(String, String)> = [
            ("HOME", root.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_AUTHOR_NAME", "dev"),
            ("GIT_AUTHOR_EMAIL", "dev@example.test"),
            ("GIT_COMMITTER_NAME", "dev"),
            ("GIT_COMMITTER_EMAIL", "dev@example.test"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into();
        let s = Server { root: root.to_owned(), path: root.join("server.git"), dev: root.join("dev"), env };
        let ok = |c: &mut Command| assert!(c.envs(s.env.iter().cloned()).status().unwrap().success());
        ok(Command::new("git").args(["init", "-q", "--bare", "-b", "main"]).arg(&s.path));
        for (k, v) in [
            ("receive.advertisePushOptions", "true"),
            ("uploadpack.allowFilter", "true"),
            ("uploadpack.allowAnySHA1InWant", "true"),
        ] {
            s.git(&["config", k, v]);
        }
        let hook = s.path.join("hooks/post-receive");
        std::fs::write(&hook, HOOK).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        ok(Command::new("git").args(["init", "-q", "-b", "main"]).arg(&s.dev));
        s.dev_git(&["remote", "add", "origin", s.path.to_str().unwrap()]);
        s.commit_files("main", &[("README", Some("fixture\n")), ("shared.txt", Some("one\ntwo\nthree\n"))], None, None);
        s
    }

    /// A git command on the bare repository.
    pub fn git(&self, args: &[&str]) -> String {
        git_in(&self.path, args, &self.env)
    }

    fn dev_git(&self, args: &[&str]) -> String {
        git_in(&self.dev, args, &self.env)
    }

    /// The sha of a ref, if it exists.
    pub fn head(&self, reference: &str) -> Option<String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.path)
            .args(["rev-parse", "--verify", "--quiet", reference])
            .output()
            .unwrap();
        let sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (!sha.is_empty()).then_some(sha)
    }

    /// Commits in `old..new`, newest first.
    pub fn commits(&self, old: &str, new: &str) -> Vec<String> {
        self.git(&["rev-list", &format!("{old}..{new}")]).split_whitespace().map(str::to_owned).collect()
    }

    pub fn has_file(&self, sha: &str, name: &str) -> bool {
        self.git(&["ls-tree", "-r", "--name-only", sha]).lines().any(|l| l == name)
    }

    pub fn file(&self, sha: &str, name: &str) -> String {
        self.git(&["show", &format!("{sha}:{name}")])
    }

    /// A commit with `files` (None deletes) on top of `base` (a branch on the server or a 40-character
    /// sha; None starts an orphan branch), force-pushed to `branch`. Returns the new sha.
    pub fn commit_files(
        &self,
        branch: &str,
        files: &[(&str, Option<&str>)],
        base: Option<&str>,
        message: Option<&str>,
    ) -> String {
        match base {
            None => {
                self.dev_git(&["checkout", "-q", "--orphan", branch]);
            }
            Some(base) => {
                self.dev_git(&["fetch", "-q", "origin"]);
                let start = if base.len() == 40 { base.to_owned() } else { format!("origin/{base}") };
                self.dev_git(&["checkout", "-q", "--force", "-B", branch, &start]);
            }
        }
        for (name, content) in files {
            let target = self.dev.join(name);
            match content {
                Some(text) => std::fs::write(&target, text).unwrap(),
                None => std::fs::remove_file(&target).unwrap(),
            }
        }
        self.dev_git(&["add", "-A"]);
        let names: Vec<&str> = files.iter().map(|(n, _)| *n).collect();
        let message = message.map(str::to_owned).unwrap_or_else(|| format!("{branch}: {}", names.join(", ")));
        self.dev_git(&["commit", "-q", "-m", &message]);
        self.dev_git(&["push", "-q", "--force", "origin", &format!("{branch}:refs/heads/{branch}")]);
        self.head(&format!("refs/heads/{branch}")).unwrap()
    }

    /// The ref updates logged so far, as (old, new, ref, push options).
    pub fn pushlog(&self) -> Vec<(String, String, String, Vec<String>)> {
        let text = std::fs::read_to_string(self.path.join("pushlog")).unwrap_or_default();
        text.lines()
            .map(|line| {
                let (refs, opts) = line.split_once('|').unwrap();
                let mut it = refs.split_whitespace().map(str::to_owned);
                (
                    it.next().unwrap(),
                    it.next().unwrap(),
                    it.next().unwrap(),
                    opts.split_whitespace().map(str::to_owned).collect(),
                )
            })
            .collect()
    }
}

/// The ConfigMap verbs the state store uses, with resourceVersion compare-and-swap.
#[derive(Default)]
pub struct FakeKube {
    pub objects: HashMap<String, Value>,
    pub rv: u64,
    pub puts: u64,
    /// Kill the process after this many more successful writes.
    pub crash_after_save: Option<u32>,
}

impl FakeKube {
    pub fn state(&self) -> Value {
        let text = self.objects[STATE]["data"]["state.json"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    }
}

impl Transport for FakeKube {
    fn call(&mut self, method: &str, path: &str, _headers: &HashMap<String, String>, body: Option<Vec<u8>>) -> Reply {
        let path = path.split('?').next().unwrap();
        assert!(path.starts_with(&format!("/api/v1/namespaces/{NAMESPACE}/configmaps")), "{path}");
        let mut name = path.rsplit('/').next().unwrap().to_owned();
        let data: Option<Value> = body.as_deref().map(|b| serde_json::from_slice(b).unwrap());
        let conflict = || json_reply(409, &json!({"code": 409}));
        match method {
            "GET" => {
                return match self.objects.get(&name) {
                    Some(object) => json_reply(200, object),
                    None => json_reply(404, &json!({"kind": "Status", "code": 404})),
                }
            }
            "POST" => {
                name = data.as_ref().unwrap()["metadata"]["name"].as_str().unwrap().to_owned();
                if self.objects.contains_key(&name) {
                    return conflict();
                }
            }
            "PUT" => {
                let current = self.objects.get(&name).map(|o| o["metadata"]["resourceVersion"].clone());
                if current.is_none() || current != Some(data.as_ref().unwrap()["metadata"]["resourceVersion"].clone()) {
                    return conflict();
                }
            }
            _ => return Ok((405, vec![])),
        }
        let mut data = data.unwrap();
        self.rv += 1;
        data["metadata"]["resourceVersion"] = json!(self.rv.to_string());
        self.objects.insert(name, data.clone());
        self.puts += 1;
        if let Some(left) = self.crash_after_save.as_mut() {
            *left -= 1;
            if *left == 0 {
                self.crash_after_save = None;
                return Err(Crash);
            }
        }
        json_reply(if method == "POST" { 201 } else { 200 }, &data)
    }
}

/// One loopback server for a world: Kubernetes paths go to the fake Kubernetes API, the rest of
/// `/api/` to the forge fake, anything else to the panel's session check.
pub struct Api {
    pub url: String,
    pub pid: Arc<AtomicU32>,
    pub crashed: Arc<AtomicBool>,
    pub failure: Arc<Mutex<Option<String>>>,
    pub cookies: Arc<Mutex<Vec<Option<String>>>>,
}

impl Api {
    pub fn start(forge: Arc<Mutex<dyn Transport>>, kube: Arc<Mutex<FakeKube>>) -> Api {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
        let api = Api {
            url,
            pid: Arc::new(AtomicU32::new(0)),
            crashed: Arc::new(AtomicBool::new(false)),
            failure: Arc::new(Mutex::new(None)),
            cookies: Arc::new(Mutex::new(vec![])),
        };
        let (pid, crashed, failure, cookies) =
            (api.pid.clone(), api.crashed.clone(), api.failure.clone(), api.cookies.clone());
        std::thread::spawn(move || {
            for mut request in server.incoming_requests() {
                let (method, path) = (request.method().to_string(), request.url().to_owned());
                let headers: HashMap<String, String> = request
                    .headers()
                    .iter()
                    .map(|h| (h.field.to_string().to_ascii_lowercase(), h.value.to_string()))
                    .collect();
                if !path.starts_with("/api/") {
                    let cookie = headers.get("cookie").cloned();
                    let ok = cookie.as_deref() == Some("session=ok");
                    cookies.lock().unwrap().push(cookie);
                    let _ = request.respond(tiny_http::Response::empty(if ok { 200 } else { 303 }));
                    continue;
                }
                let mut body = vec![];
                let _ = request.as_reader().read_to_end(&mut body);
                let body = (!body.is_empty()).then_some(body);
                let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if path.starts_with("/api/v1/namespaces/") {
                        kube.lock().unwrap_or_else(|e| e.into_inner()).call(&method, &path, &headers, body)
                    } else {
                        forge.lock().unwrap_or_else(|e| e.into_inner()).call(&method, &path, &headers, body)
                    }
                }));
                match reply {
                    Ok(Ok((status, payload))) => {
                        let _ = request.respond(tiny_http::Response::from_data(payload).with_status_code(status));
                    }
                    Ok(Err(Crash)) => {
                        crashed.store(true, Ordering::SeqCst);
                        kill(pid.load(Ordering::SeqCst));
                    }
                    Err(panic) => {
                        // A broken fake must fail the test, not hang it.
                        let text = panic
                            .downcast_ref::<String>()
                            .cloned()
                            .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                            .unwrap_or_else(|| "fake panicked".into());
                        *failure.lock().unwrap() = Some(format!("{method} {path}: {text}"));
                        let _ = request.respond(tiny_http::Response::empty(500));
                    }
                }
            }
        });
        api
    }
}

fn kill(pid: u32) {
    if pid != 0 {
        let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    }
}

/// A git wrapper that can kill the controller just before or after a push, and logs every push.
const GIT_SHIM: &str = r#"#!/bin/sh
real="$QUQU_REAL_GIT"
case " $* " in *" push "*) ;; *) exec "$real" "$@" ;; esac
opts=""; expect=""; prev=""
for a; do
  case "$a" in --force-with-lease=*) expect="${a##*:}" ;; esac
  [ "$prev" = "-o" ] && opts="$opts $a"
  prev="$a"; last="$a"
done
src="${last%%:*}"; ref="${last#*:}"
suffix=""; when=""
[ -f "$QUQU_CRASH" ] && read -r suffix when < "$QUQU_CRASH"
hit=""
case "$ref" in *"$suffix") [ -n "$suffix" ] && hit=1 ;; esac
if [ -n "$hit" ] && [ "$when" = before ]; then : > "$QUQU_CRASH.fired"; kill -9 $PPID; exit 1; fi
"$real" "$@"; rc=$?
echo "$ref|$src|$expect|$opts|$rc" >> "$QUQU_PUSHES"
if [ -n "$hit" ] && [ "$when" = after ]; then : > "$QUQU_CRASH.fired"; kill -9 $PPID; fi
exit $rc
"#;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    GitLab,
    Forgejo,
}

/// The train's settings, as `ququ once` reads them from the environment.
#[derive(Clone)]
pub struct Cfg {
    pub kind: Kind,
    pub project_path: String,
    pub project_id: Option<i64>,
    pub user: String,
    pub target: String,
    pub depth: usize,
    pub required_approvals: i64,
    pub ci_timeout: i64,
    pub pipeline_appear: i64,
    pub sync_timeout: i64,
    pub early_cars: bool,
    pub autodetect: bool,
    pub committer_email: String,
}

/// One push the controller made, from the git shim's log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Push {
    pub reference: String,
    pub src: String,
    pub expect: String,
    pub options: Vec<String>,
    pub ok: bool,
}

pub struct World<F: Transport + 'static> {
    pub tmp: PathBuf,
    pub server: Server,
    pub forge: Arc<Mutex<F>>,
    pub kube: Arc<Mutex<FakeKube>>,
    pub api: Api,
    pub cfg: Cfg,
    pub clock: i64,
    /// Every event except ticks, with `msg` removed.
    pub events: Vec<Value>,
    pub pushes: Vec<Push>,
    /// Kill the controller around the next push whose ref ends with this suffix: (suffix, "before" | "after").
    pub crash: Option<(String, String)>,
    pub last_output: String,
}

impl<F: Transport + 'static> World<F> {
    pub fn new(cfg: Cfg, make: impl FnOnce(&Server) -> F) -> World<F> {
        let tmp = scratch();
        let server = Server::new(&tmp);
        let forge = Arc::new(Mutex::new(make(&server)));
        let kube = Arc::new(Mutex::new(FakeKube::default()));
        let api = Api::start(forge.clone() as Arc<Mutex<dyn Transport>>, kube.clone());
        std::fs::write(tmp.join("token"), "token\n").unwrap();
        World {
            tmp,
            server,
            forge,
            kube,
            api,
            cfg,
            clock: 1_000_000,
            events: vec![],
            pushes: vec![],
            crash: None,
            last_output: String::new(),
        }
    }

    pub fn forge(&self) -> std::sync::MutexGuard<'_, F> {
        self.forge.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn kube(&self) -> std::sync::MutexGuard<'_, FakeKube> {
        self.kube.lock().unwrap()
    }

    pub fn state(&self) -> Option<Value> {
        let kube = self.kube();
        (!kube.objects.is_empty()).then(|| kube.state())
    }

    pub fn main(&self) -> String {
        self.server.head("refs/heads/main").unwrap()
    }

    /// (request, outcome) for every finished request, oldest first.
    pub fn outcomes(&self) -> Vec<(Value, String)> {
        let state = self.state().unwrap_or(json!({"history": []}));
        state["history"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| (h["mr"].clone(), h["outcome"].as_str().unwrap_or("").to_owned()))
            .collect()
    }

    pub fn push_log(&self) -> &[Push] {
        &self.pushes
    }

    pub fn workdir(&self) -> PathBuf {
        self.tmp.join("work/repo")
    }

    /// One `ququ once` pass at the current clock. Err(Crash) when the process was killed by a fake
    /// or by the git shim; a pass that fails any other way panics with its output.
    pub fn run_once(&mut self) -> Result<String, Crash> {
        let shim = self.tmp.join("shim");
        if !shim.exists() {
            std::fs::create_dir_all(&shim).unwrap();
            std::fs::write(shim.join("git"), GIT_SHIM).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(shim.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (crash, pushes) = (self.tmp.join("crash"), self.tmp.join("pushes"));
        let fired = self.tmp.join("crash.fired");
        for path in [&crash, &fired, &pushes] {
            let _ = std::fs::remove_file(path);
        }
        if let Some((suffix, when)) = &self.crash {
            std::fs::write(&crash, format!("{suffix} {when}\n")).unwrap();
        }
        let c = self.cfg.clone();
        let real_git = String::from_utf8(Command::new("sh").args(["-c", "command -v git"]).output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_owned();
        let path = format!("{}:{}", shim.display(), std::env::var("PATH").unwrap());
        let mut env: Vec<(String, String)> = vec![
            ("PATH".into(), path),
            ("QUQU_REAL_GIT".into(), real_git),
            ("QUQU_CRASH".into(), crash.display().to_string()),
            ("QUQU_PUSHES".into(), pushes.display().to_string()),
            ("QUQU_NOW".into(), self.clock.to_string()),
            ("TRAIN_ENABLED".into(), "true".into()),
            ("TRAIN_FORGE".into(), if c.kind == Kind::GitLab { "gitlab" } else { "forgejo" }.into()),
            ("TRAIN_USER".into(), c.user.clone()),
            ("TRAIN_TARGET_BRANCH".into(), c.target.clone()),
            ("TRAIN_DEPTH".into(), c.depth.to_string()),
            ("TRAIN_REQUIRED_APPROVALS".into(), c.required_approvals.to_string()),
            ("TRAIN_CI_TIMEOUT_SECONDS".into(), c.ci_timeout.to_string()),
            ("TRAIN_PIPELINE_APPEAR_SECONDS".into(), c.pipeline_appear.to_string()),
            ("TRAIN_SYNC_TIMEOUT_SECONDS".into(), c.sync_timeout.to_string()),
            ("TRAIN_WORKDIR".into(), self.workdir().display().to_string()),
            ("TRAIN_GIT_URL".into(), format!("file://{}", self.server.path.display())),
            ("TRAIN_COMMITTER_EMAIL".into(), c.committer_email.clone()),
            ("TRAIN_PROJECT_ID".into(), c.project_id.map(|i| i.to_string()).unwrap_or_default()),
            ("TRAIN_STATE_NAMESPACE".into(), NAMESPACE.into()),
            ("TRAIN_STATE_CONFIGMAP".into(), STATE.into()),
            ("TRAIN_KUBE_API".into(), self.api.url.clone()),
            ("TRAIN_KUBE_TOKEN_FILE".into(), String::new()),
            ("TRAIN_EARLY_CARS".into(), c.early_cars.to_string()),
            ("HOME".into(), self.tmp.display().to_string()),
        ];
        let token = self.tmp.join("token").display().to_string();
        match c.kind {
            Kind::Forgejo => env.extend([
                ("FORGEJO_URL".into(), self.api.url.clone()),
                ("FORGEJO_TOKEN_FILE".into(), token),
                ("TRAIN_REPO".into(), c.project_path.clone()),
                ("TRAIN_FORGEJO_AUTODETECT_MANUAL_MERGE".into(), c.autodetect.to_string()),
            ]),
            Kind::GitLab => env.extend([
                ("GITLAB_URL".into(), self.api.url.clone()),
                ("GITLAB_TOKEN_FILE".into(), token),
                ("TRAIN_PROJECT_PATH".into(), c.project_path.clone()),
            ]),
        }
        self.api.crashed.store(false, Ordering::SeqCst);
        *self.api.failure.lock().unwrap() = None;
        let child = Command::new(env!("CARGO_BIN_EXE_ququ"))
            .arg("once")
            .env_clear()
            .envs(env)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        self.api.pid.store(child.id(), Ordering::SeqCst);
        let out = child.wait_with_output().unwrap();
        self.api.pid.store(0, Ordering::SeqCst);
        if let Ok(text) = std::fs::read_to_string(&pushes) {
            for line in text.lines() {
                let p: Vec<&str> = line.split('|').collect();
                self.pushes.push(Push {
                    reference: p[0].into(),
                    src: p[1].into(),
                    expect: p[2].into(),
                    options: p[3].split_whitespace().map(str::to_owned).collect(),
                    ok: p[4] == "0",
                });
            }
        }
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        self.last_output = format!("{stdout}{}", String::from_utf8_lossy(&out.stderr));
        let events: Vec<Value> = stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .map(|mut e| {
                e.as_object_mut().unwrap().remove("msg");
                e
            })
            .collect();
        self.events.extend(events.iter().filter(|e| e["event"] != "tick").cloned());
        if let Some(failure) = self.api.failure.lock().unwrap().take() {
            panic!("a fake failed: {failure}");
        }
        if self.api.crashed.load(Ordering::SeqCst) {
            return Err(Crash);
        }
        if fired.exists() {
            self.crash = None;
            return Err(Crash);
        }
        match events.last() {
            Some(e) if e["event"] == "tick" => Ok(e["result"].as_str().unwrap().to_owned()),
            _ => panic!("pass failed ({}): {}", out.status, self.last_output),
        }
    }

    /// Advance 15 seconds and run one pass; a crash panics (use `try_tick` to expect one).
    pub fn tick(&mut self) -> String {
        self.try_tick().expect("the controller crashed")
    }

    pub fn try_tick(&mut self) -> Result<String, Crash> {
        self.clock += 15;
        self.run_once()
    }

    pub fn ticks(&mut self, n: usize) -> String {
        let mut result = String::new();
        for _ in 0..n {
            result = self.tick();
        }
        result
    }

    /// Run passes until `done(result)` holds, calling `between(result)` after each; panics after `limit`.
    pub fn run_until(
        &mut self,
        mut done: impl FnMut(&mut Self, &str) -> bool,
        limit: usize,
        mut between: impl FnMut(&mut Self, &str),
    ) -> String {
        let mut last = String::new();
        for _ in 0..limit {
            last = self.tick();
            between(self, &last);
            if done(self, &last) {
                return last;
            }
        }
        panic!("not done after {limit} ticks; last {last}; state {:?}", self.state());
    }
}
