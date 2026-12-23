//! The fake Forgejo behind the scenario suites, with the behaviour the train depends on modelled
//! from the v15.0.12 source (README.md, "Forgejo backend"):
//!
//! - refs/pull/<n>/head follows the head branch, possibly late (the pull request task queue).
//! - Actions: opening a pull request runs every workflow with event pull_request, a head push runs
//!   them with pull_request_sync, both on ref refs/pull/<n>/head; a push to merge-train/** runs them
//!   with event push. There are no push options, so nothing is skipped, and no run can be cancelled.
//! - A push to the target marks merged every open pull request on it whose head the push contains,
//!   but only with autodetect manual merge on (services/pull/merge_manual.go). GET /repos does not
//!   report that setting, so the controller relies on TRAIN_FORGEJO_AUTODETECT_MANUAL_MERGE.
//! - Deleting a head branch closes its pull requests.
//!
//! Two workflows run per event: ci.yml fails on a broken tree (BROKEN, or conflicts-with-X next to
//! X), lint.yml always passes, so a pipeline is the aggregate of several runs. Every request is
//! checked against the wire contract below first.
use super::*;
use std::collections::BTreeMap;

pub const TRAIN: &str = "train-bot";
pub const TRAIN_ID: i64 = 200;
pub const AUTHOR: &str = "dev";
pub const AUTHOR_ID: i64 = 10;
pub const OPERATOR_ID: i64 = 1;
pub const REPO_ID: i64 = 7;
pub const REPO: &str = "youruser/merge-train-fixture";
pub const WORKFLOWS: [&str; 2] = ["ci.yml", "lint.yml"];

fn login(uid: i64) -> &'static str {
    match uid {
        TRAIN_ID => TRAIN,
        AUTHOR_ID => AUTHOR,
        OPERATOR_ID => "operator",
        other => panic!("unknown user {other}"),
    }
}

fn user(uid: i64) -> Value {
    json!({"id": uid, "login": login(uid)})
}

// The wire contract ---------------------------------------------------------------------------

/// Read from the Forgejo source at v15.0.12. Each row names the route in routers/api/v1/api.go
/// and the handler or option struct that bounds its query and body. The fake validates every
/// request against this before its routes see it, so a request the real server would refuse cannot
/// pass a test. It is not a substitute for a live run.
///
/// Pattern tokens: `{}` is one non-empty segment, `N` is digits, `{*}` is one or more segments
/// (a branch name with slashes arrives with its slashes).
pub type Route = (&'static str, &'static str, &'static [&'static str], &'static str);

pub const ROUTES: &[Route] = &[
    ("GET", "/user", &[], "api.go:635 user.GetAuthenticatedUser"),
    ("GET", "/repos/{}/{}", &[], "api.go:788 repo.Get"),
    ("GET", "/repos/{}/{}/branches/{*}", &[], "api.go:859 repo.GetBranch"),
    ("DELETE", "/repos/{}/{}/branches/{*}", &[], "api.go:860 repo.DeleteBranch"),
    // routers/api/v1/repo/pull.go ListPullRequests: no assignee or base-branch filter
    (
        "GET",
        "/repos/{}/{}/pulls",
        &["state", "sort", "milestone", "labels", "poster", "page", "limit"],
        "api.go:966 repo.ListPullRequests",
    ),
    ("GET", "/repos/{}/{}/pulls/N", &[], "api.go:970 repo.GetPullRequest"),
    ("GET", "/repos/{}/{}/pulls/N/reviews", &["page", "limit"], "api.go:979-981 repo.ListPullReviews"),
    // A pull request is an issue: assignees are edited through the issue (EditIssueOption.Assignees,
    // logins, modules/structs/issue.go:110); the handler answers 201 (routers/api/v1/repo/issue.go:971).
    ("PATCH", "/repos/{}/{}/issues/N", &[], "api.go:1120 repo.EditIssue"),
    ("GET", "/repos/{}/{}/issues/N/comments", &["since", "before"], "api.go:1123 repo.ListIssueComments"),
    ("POST", "/repos/{}/{}/issues/N/comments", &[], "api.go:1124 repo.CreateIssueComment"),
    // routers/api/v1/repo/action.go ListActionRuns
    (
        "GET",
        "/repos/{}/{}/actions/runs",
        &["page", "limit", "event", "status", "run_number", "head_sha", "ref", "workflow_id"],
        "api.go:891 repo.ListActionRuns",
    ),
];

const PR_STATES: [&str; 3] = ["open", "closed", "all"];
const PR_SORTS: [&str; 7] =
    ["oldest", "recentupdate", "recentclose", "leastupdate", "mostcomment", "leastcomment", "priority"];
// models/actions/status.go StatusFromString
const RUN_STATUSES: [&str; 8] =
    ["unknown", "waiting", "running", "success", "failure", "cancelled", "skipped", "blocked"];
const EDIT_ISSUE_KEYS: [&str; 10] =
    ["title", "body", "ref", "assignee", "assignees", "milestone", "state", "due_date", "unset_due_date", "updated_at"];

pub type Query = HashMap<String, Vec<String>>;

fn matches(pattern: &str, path: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('/').skip(1).collect();
    let path: Vec<&str> = path.split('/').skip(1).collect();
    for (i, token) in pattern.iter().enumerate() {
        match *token {
            "{*}" => return path.len() > i && path[i..].iter().all(|s| !s.is_empty()),
            _ if i >= path.len() => return false,
            "{}" if !path[i].is_empty() => {}
            "N" if !path[i].is_empty() && path[i].bytes().all(|b| b.is_ascii_digit()) => {}
            literal if literal == path[i] => {}
            _ => return false,
        }
    }
    pattern.len() == path.len()
}

fn string_list(value: &Value) -> bool {
    value.as_array().is_some_and(|a| a.iter().all(Value::is_string))
}

/// The further calls the live acceptance run makes as the acceptance user. Not the controller's:
/// kept apart so the fake still refuses them from the controller.
pub fn acceptance_routes() -> Vec<Route> {
    let mut routes = ROUTES.to_vec();
    routes.push(("GET", "/repos/{}/{}/branches", &["page", "limit"], "api.go:858 repo.ListBranches"));
    // modules/structs/pull.go:80 CreatePullRequestOption; head, base and title are required.
    routes.push(("POST", "/repos/{}/{}/pulls", &[], "api.go:967 repo.CreatePullRequest"));
    routes
}

const CREATE_PULL_KEYS: [&str; 9] =
    ["head", "base", "title", "body", "assignee", "assignees", "milestone", "labels", "due_date"];

/// None when the request is one Forgejo accepts, else (status, message).
pub fn validate(
    method: &str,
    path: &str,
    query: &Query,
    body: Option<&Value>,
    headers: &HashMap<String, String>,
) -> Option<(u16, String)> {
    validate_with(ROUTES, method, path, query, body, headers)
}

/// `validate` against a given route table (`ROUTES` or `acceptance_routes()`).
pub fn validate_with(
    routes: &[Route],
    method: &str,
    path: &str,
    query: &Query,
    body: Option<&Value>,
    headers: &HashMap<String, String>,
) -> Option<(u16, String)> {
    let path = path.strip_prefix("/api/v1").unwrap_or(path);
    let Some(route) = routes.iter().find(|r| r.0 == method && matches(r.1, path)) else {
        return Some((404, r#"{"message":"not found"}"#.into()));
    };
    if !headers.get("authorization").is_some_and(|a| a.starts_with("token ")) {
        return Some((401, r#"{"message":"token is required"}"#.into()));
    }
    let mut unexpected: Vec<&String> = query.keys().filter(|k| !route.2.contains(&k.as_str())).collect();
    unexpected.sort();
    if !unexpected.is_empty() {
        return Some((400, format!(r#"{{"message":"unexpected query {unexpected:?}"}}"#)));
    }
    if query.get("state").is_some_and(|v| !PR_STATES.contains(&v[0].as_str())) {
        return Some((422, r#"{"message":"invalid state"}"#.into()));
    }
    if path.ends_with("/pulls") && query.get("sort").is_some_and(|v| !PR_SORTS.contains(&v[0].as_str())) {
        return Some((422, r#"{"message":"invalid sort"}"#.into()));
    }
    if path.ends_with("/actions/runs")
        && query.get("status").is_some_and(|v| v.iter().any(|s| !RUN_STATUSES.contains(&s.as_str())))
    {
        return Some((400, r#"{"message":"unknown status"}"#.into()));
    }
    for key in ["page", "limit", "run_number"] {
        if query.get(key).is_some_and(|v| v[0].parse::<i64>().is_err()) {
            return Some((422, format!(r#"{{"message":"{key} is invalid"}}"#)));
        }
    }
    if method == "PATCH" {
        let object = body.and_then(Value::as_object).filter(|o| !o.is_empty());
        if object.is_none_or(|o| o.keys().any(|k| !EDIT_ISSUE_KEYS.contains(&k.as_str()))) {
            return Some((422, r#"{"message":"unknown EditIssueOption keys"}"#.into()));
        }
        if object.is_some_and(|o| o.get("assignees").is_some_and(|a| !string_list(a))) {
            return Some((422, r#"{"message":"assignees must be logins"}"#.into()));
        }
    }
    if method == "POST" && path.ends_with("/pulls") {
        let object = body.and_then(Value::as_object);
        let required = |k: &str| object.and_then(|o| o.get(k)).and_then(Value::as_str).is_some_and(|v| !v.is_empty());
        if object.is_none_or(|o| o.keys().any(|k| !CREATE_PULL_KEYS.contains(&k.as_str())))
            || !["head", "base", "title"].into_iter().all(required)
        {
            return Some((422, r#"{"message":"invalid CreatePullRequestOption"}"#.into()));
        }
        if object.is_some_and(|o| o.get("assignees").is_some_and(|a| !string_list(a))) {
            return Some((422, r#"{"message":"assignees must be logins"}"#.into()));
        }
    }
    if method == "POST" && path.ends_with("/comments") {
        let object = body.and_then(Value::as_object);
        let text = object.and_then(|o| o.get("body")).and_then(Value::as_str).filter(|s| !s.is_empty());
        if text.is_none() || object.is_some_and(|o| o.len() > 1) {
            return Some((422, r#"{"message":"body is required"}"#.into()));
        }
    }
    None
}

fn percent_decode(text: &str, plus: bool) -> String {
    let raw = text.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        match raw[i] {
            b'%' if i + 2 < raw.len() && raw[i + 1].is_ascii_hexdigit() && raw[i + 2].is_ascii_hexdigit() => {
                out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap());
                i += 3;
                continue;
            }
            b'+' if plus => out.push(b' '),
            byte => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `urllib.parse.parse_qs`: values grouped by key, blank values dropped.
pub fn parse_query(raw: &str) -> Query {
    let mut query = Query::new();
    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = percent_decode(value, true);
        if !value.is_empty() {
            query.entry(percent_decode(key, true)).or_default().push(value);
        }
    }
    query
}

// The fake -------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Pr {
    pub number: i64,
    pub state: String,
    pub merged: bool,
    pub head: String,
    pub base: String,
    pub sha: Option<String>,
    pub head_repo_id: i64,
    pub draft: bool,
    pub user: i64,
    pub title: String,
    pub assignees: Vec<i64>,
}

#[derive(Clone, Debug)]
pub struct Run {
    pub id: i64,
    pub workflow_id: String,
    pub commit_sha: String,
    pub reference: String,
    pub event: String,
    pub status: String,
}

impl Run {
    fn json(&self) -> Value {
        json!({"id": self.id, "workflow_id": self.workflow_id, "commit_sha": self.commit_sha,
               "ref": self.reference, "event": self.event, "status": self.status})
    }
}

/// One request the fake answered: method, path without `/api/v1`, query, body.
pub type Call = (String, String, Query, Option<Value>);

pub struct OpenOptions {
    pub assign: bool,
    pub base: &'static str,
    pub draft: bool,
    pub fork: bool,
}

impl Default for OpenOptions {
    fn default() -> Self {
        OpenOptions { assign: true, base: "main", draft: false, fork: false }
    }
}

pub struct FakeForgejo {
    pub server: Server,
    pub prs: BTreeMap<i64, Pr>,
    pub runs: BTreeMap<i64, Run>,
    /// (pull request, body, author)
    pub comments: Vec<(i64, String, i64)>,
    pub reviews: HashMap<i64, Vec<Value>>,
    next_n: i64,
    next_run: i64,
    offset: usize,
    /// Pushes to a head branch are recorded this many processing rounds late.
    pub lag: i64,
    pub pending: Vec<(i64, i64, String)>,
    clock: i64,
    pub calls: Vec<Call>,
    pub writes: Vec<(String, String, Option<Value>)>,
    pub repo: Value,
    /// The repository setting, whether or not the API reports it.
    pub autodetect: bool,
    pub me: Value,
    /// (method, path suffix, "before" | "after"), once.
    pub crash: Option<(String, String, String)>,
}

fn files_of<'a>(files: &[(&'a str, &'a str)]) -> Vec<(&'a str, Option<&'a str>)> {
    files.iter().map(|(n, c)| (*n, Some(*c))).collect()
}

impl FakeForgejo {
    pub fn new(server: &Server) -> FakeForgejo {
        FakeForgejo {
            server: server.clone(),
            prs: BTreeMap::new(),
            runs: BTreeMap::new(),
            comments: vec![],
            reviews: HashMap::new(),
            next_n: 0,
            next_run: 0,
            offset: 0,
            lag: 0,
            pending: vec![],
            clock: 0,
            calls: vec![],
            writes: vec![],
            repo: json!({"id": REPO_ID, "full_name": REPO, "has_pull_requests": true}),
            autodetect: true,
            me: json!({"id": TRAIN_ID, "login": TRAIN, "active": true, "prohibit_login": false}),
            crash: None,
        }
    }

    pub fn set_crash(&mut self, method: &str, suffix: &str, when: &str) {
        self.crash = Some((method.into(), suffix.into(), when.into()));
    }

    // Forgejo's push processing -----------------------------------------------------------------

    /// Apply the ref updates logged since the last call, the way Forgejo's push handling does.
    pub fn process(&mut self) {
        self.clock += 1;
        let clock = self.clock;
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending).into_iter().partition(|p| p.0 <= clock);
        self.pending = later;
        for (_, n, sha) in due {
            self.record_head(n, &sha);
        }
        let log = std::fs::read_to_string(self.server.path.join("pushlog")).unwrap_or_default();
        let lines: Vec<&str> = log.lines().collect();
        for line in lines.iter().skip(self.offset) {
            let refs = line.split('|').next().unwrap();
            let mut it = refs.split_whitespace();
            let (old, new, reference) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
            let Some(branch) = reference.strip_prefix("refs/heads/") else { continue };
            if new == ZERO {
                for pr in self.prs.values_mut() {
                    if pr.state == "open" && pr.head == branch {
                        pr.state = "closed".into(); // services/pull CloseBranchPulls
                    }
                }
                continue;
            }
            if branch.starts_with("merge-train/") {
                self.new_runs(new, reference, "push");
            }
            let heads: Vec<i64> =
                self.prs.values().filter(|p| p.state == "open" && p.head == branch).map(|p| p.number).collect();
            for n in heads {
                if self.lag > 0 {
                    self.pending.push((clock + self.lag, n, new.to_owned()));
                } else {
                    self.record_head(n, new);
                }
                self.new_runs(new, &format!("refs/pull/{n}/head"), "pull_request_sync");
            }
            if old != ZERO && self.autodetect {
                let pushed = self.server.commits(old, new);
                for pr in self.prs.values_mut() {
                    if pr.state == "open" && pr.base == branch && pr.sha.as_ref().is_some_and(|s| pushed.contains(s)) {
                        pr.state = "closed".into();
                        pr.merged = true; // manuallyMerged
                    }
                }
            }
        }
        self.offset = lines.len();
    }

    fn record_head(&mut self, n: i64, sha: &str) {
        let pr = self.prs.get_mut(&n).unwrap();
        if pr.state == "open" {
            pr.sha = Some(sha.to_owned());
            self.server.git(&["update-ref", &format!("refs/pull/{n}/head"), sha]);
        }
    }

    fn new_runs(&mut self, sha: &str, reference: &str, event: &str) {
        for workflow in WORKFLOWS {
            self.next_run += 1;
            self.runs.insert(
                self.next_run,
                Run {
                    id: self.next_run,
                    workflow_id: workflow.into(),
                    commit_sha: sha.into(),
                    reference: reference.into(),
                    event: event.into(),
                    status: "waiting".into(),
                },
            );
        }
    }

    // test helpers ------------------------------------------------------------------------------

    pub fn open_pr(&mut self, name: &str, files: &[(&str, &str)]) -> i64 {
        self.open_pr_with(name, files, OpenOptions::default())
    }

    pub fn open_pr_with(&mut self, name: &str, files: &[(&str, &str)], o: OpenOptions) -> i64 {
        self.process();
        let sha = self.server.commit_files(name, &files_of(files), Some("main"), None);
        self.process();
        self.next_n += 1;
        let n = self.next_n;
        self.prs.insert(
            n,
            Pr {
                number: n,
                state: "open".into(),
                merged: false,
                head: name.into(),
                base: o.base.into(),
                sha: None,
                head_repo_id: if o.fork { 99 } else { REPO_ID },
                draft: o.draft,
                user: AUTHOR_ID,
                title: format!("{}{name}", if o.draft { "WIP: " } else { "" }),
                assignees: if o.assign { vec![TRAIN_ID] } else { vec![] },
            },
        );
        self.record_head(n, &sha);
        self.new_runs(&sha, &format!("refs/pull/{n}/head"), "pull_request");
        n
    }

    /// A new commit on the request's head branch, as its author pushing again.
    pub fn push_to(&mut self, n: i64, files: &[(&str, &str)]) {
        let head = self.prs[&n].head.clone();
        self.server.commit_files(&head, &files_of(files), Some(&head), None);
        self.process();
    }

    /// Finish every waiting or running run matching `sha` and `reference` (None matches all): by its
    /// tree (ci.yml fails on a broken one), or with `status`.
    pub fn finish_matching(&mut self, sha: Option<&str>, status: Option<&str>, reference: Option<&str>) {
        self.process();
        let ids: Vec<i64> = self
            .runs
            .values()
            .filter(|r| {
                (r.status == "waiting" || r.status == "running")
                    && sha.is_none_or(|s| r.commit_sha == s)
                    && reference.is_none_or(|f| r.reference == f)
            })
            .map(|r| r.id)
            .collect();
        for id in ids {
            let (workflow, commit) = (self.runs[&id].workflow_id.clone(), self.runs[&id].commit_sha.clone());
            let broken = workflow == "ci.yml" && self.broken(&commit);
            let result = status.unwrap_or(if broken { "failure" } else { "success" });
            self.runs.get_mut(&id).unwrap().status = result.into();
        }
    }

    /// Every running run finishes, by its tree.
    pub fn finish(&mut self) {
        self.finish_matching(None, None, None);
    }

    pub fn finish_ref(&mut self, reference: &str) {
        self.finish_matching(None, None, Some(reference));
    }

    pub fn finish_with(&mut self, status: &str) {
        self.finish_matching(None, Some(status), None);
    }

    pub fn finish_ref_with(&mut self, reference: &str, status: &str) {
        self.finish_matching(None, Some(status), Some(reference));
    }

    pub fn set_run(&mut self, id: i64, status: &str) {
        self.runs.get_mut(&id).unwrap().status = status.into();
    }

    pub fn broken(&self, sha: &str) -> bool {
        let listing = self.server.git(&["ls-tree", "-r", "--name-only", sha]);
        let files: Vec<&str> = listing.lines().collect();
        files.contains(&"BROKEN")
            || files.iter().any(|f| f.strip_prefix("conflicts-with-").is_some_and(|rest| files.contains(&rest)))
    }

    pub fn car_branches(&self) -> Vec<String> {
        let out = self.server.git(&["for-each-ref", "--format=%(refname:short)", "refs/heads/merge-train/"]);
        out.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect()
    }

    pub fn car_runs(&mut self) -> Vec<Run> {
        self.process();
        self.runs.values().filter(|r| r.event == "push").cloned().collect()
    }

    pub fn kickbacks(&self, n: i64) -> Vec<String> {
        self.comments.iter().filter(|c| c.0 == n).map(|c| c.1.clone()).collect()
    }

    // REST --------------------------------------------------------------------------------------

    fn public(&self, pr: &Pr) -> Value {
        let repo = json!({"id": pr.head_repo_id,
                          "full_name": if pr.head_repo_id == REPO_ID { REPO } else { "fork/x" }});
        let assignees: Vec<Value> = pr.assignees.iter().map(|a| user(*a)).collect();
        json!({"number": pr.number, "state": pr.state, "merged": pr.merged, "title": pr.title,
               "draft": pr.draft, "user": user(pr.user),
               "assignees": if assignees.is_empty() { Value::Null } else { json!(assignees) },
               "head": {"ref": pr.head, "sha": pr.sha, "repo": repo},
               "base": {"ref": pr.base, "repo": {"id": REPO_ID, "full_name": REPO}}})
    }

    fn route(&mut self, method: &str, path: &str, query: &Query, data: Option<&Value>) -> (u16, Option<Value>) {
        let first = |key: &str, default: &str| query.get(key).map_or(default.to_owned(), |v| v[0].clone());
        if path == "/user" {
            return (200, Some(self.me.clone()));
        }
        let prefix = format!("/repos/{REPO}");
        let Some(rest) = path.strip_prefix(&prefix) else {
            return (404, Some(json!({"message": "repository not found"})));
        };
        if rest.is_empty() {
            return (200, Some(self.repo.clone()));
        }
        if let Some(branch) = rest.strip_prefix("/branches/") {
            let sha = self.server.head(&format!("refs/heads/{branch}"));
            let Some(sha) = sha else {
                if method == "DELETE" {
                    // Forgejo 15.0.12 answers 500, not 404, for a DELETE of a gone branch.
                    return (500, Some(json!({"message": "", "url": "https://forgejo.test/api/swagger"})));
                }
                return (404, Some(json!({"message": "branch not found"})));
            };
            if method == "DELETE" {
                self.server.git(&["update-ref", "-d", &format!("refs/heads/{branch}")]);
                let mut log = std::fs::OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(self.server.path.join("pushlog"))
                    .unwrap();
                use std::io::Write;
                writeln!(log, "{sha} {ZERO} refs/heads/{branch} |").unwrap();
                self.process();
                return (204, None);
            }
            return (200, Some(json!({"name": branch, "commit": {"id": sha}})));
        }
        let page_of = |rows: Vec<Value>| -> Vec<Value> {
            let limit: usize = first("limit", "30").parse().unwrap();
            let page: usize = first("page", "1").parse().unwrap();
            rows.into_iter().skip((page - 1) * limit).take(limit).collect()
        };
        if rest == "/pulls" {
            let state = first("state", "open");
            let mut rows: Vec<&Pr> = self.prs.values().filter(|p| state == "all" || p.state == state).collect();
            rows.sort_by_key(|p| p.number);
            if first("sort", "") != "oldest" {
                rows.reverse();
            }
            let rows = rows.into_iter().map(|p| self.public(p)).collect();
            return (200, Some(json!(page_of(rows))));
        }
        let seg: Vec<&str> = rest.split('/').collect();
        if seg.len() > 2 && (seg[1] == "pulls" || seg[1] == "issues") {
            let Some(pr) = seg[2].parse::<i64>().ok().and_then(|n| self.prs.get(&n)).cloned() else {
                return (404, Some(json!({"message": "not found"})));
            };
            if seg[1] == "pulls" && seg.len() == 3 {
                return (200, Some(self.public(&pr)));
            }
            if seg[1] == "pulls" && seg.len() == 4 && seg[3] == "reviews" {
                return (200, Some(json!(self.reviews.get(&pr.number).cloned().unwrap_or_default())));
            }
            if seg.len() == 3 && method == "PATCH" {
                let logins: Vec<&str> =
                    data.unwrap()["assignees"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
                let ids = [TRAIN_ID, AUTHOR_ID, OPERATOR_ID];
                let mut found = vec![];
                for name in logins {
                    match ids.iter().find(|id| login(**id) == name) {
                        Some(id) => found.push(*id),
                        None => return (422, Some(json!({"message": "user does not exist"}))),
                    }
                }
                let pr = self.prs.get_mut(&pr.number).unwrap();
                pr.assignees = found;
                let assignees: Vec<Value> = pr.assignees.iter().map(|a| user(*a)).collect();
                return (201, Some(json!({"number": pr.number, "assignees": assignees})));
            }
            if seg.len() == 4 && seg[3] == "comments" && method == "GET" {
                let rows: Vec<Value> = self
                    .comments
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.0 == pr.number)
                    .map(|(i, c)| json!({"id": i + 1, "body": c.1, "user": user(c.2)}))
                    .collect();
                return (200, Some(json!(rows)));
            }
            if seg.len() == 4 && seg[3] == "comments" {
                let body = data.unwrap()["body"].as_str().unwrap().to_owned();
                self.comments.push((pr.number, body.clone(), TRAIN_ID));
                return (201, Some(json!({"id": self.comments.len(), "body": body, "user": user(TRAIN_ID)})));
            }
        }
        if rest == "/actions/runs" {
            let events = query.get("event");
            let mut rows: Vec<&Run> = self
                .runs
                .values()
                .filter(|r| events.is_none_or(|e| e.contains(&r.event)))
                .filter(|r| query.get("ref").is_none_or(|v| r.reference == v[0]))
                .filter(|r| query.get("head_sha").is_none_or(|v| r.commit_sha == v[0]))
                .collect();
            rows.reverse(); // newest first
            let total = rows.len();
            let rows = page_of(rows.into_iter().map(Run::json).collect());
            return (200, Some(json!({"workflow_runs": rows, "total_count": total})));
        }
        (404, Some(json!({"message": "not found"})))
    }
}

impl Transport for FakeForgejo {
    fn call(&mut self, method: &str, path: &str, headers: &HashMap<String, String>, body: Option<Vec<u8>>) -> Reply {
        let (raw_path, raw_query) = path.split_once('?').unwrap_or((path, ""));
        let path = percent_decode(raw_path, false);
        let query = parse_query(raw_query);
        let data: Option<Value> = body.as_deref().map(|b| serde_json::from_slice(b).unwrap());
        if let Some((status, message)) = validate(method, &path, &query, data.as_ref(), headers) {
            return Ok((status, message.into_bytes()));
        }
        let path = path.strip_prefix("/api/v1").unwrap_or(&path).to_owned();
        self.calls.push((method.to_owned(), path.clone(), query.clone(), data.clone()));
        if method != "GET" {
            self.writes.push((method.to_owned(), path.clone(), data.clone()));
        }
        self.process();
        let fires = |crash: &Option<(String, String, String)>, when: &str| {
            crash.as_ref().is_some_and(|c| c.0 == method && path.ends_with(&c.1) && c.2 == when)
        };
        if fires(&self.crash, "before") {
            self.crash = None;
            return Err(Crash);
        }
        let (status, out) = self.route(method, &path, &query, data.as_ref());
        if fires(&self.crash, "after") {
            self.crash = None;
            return Err(Crash);
        }
        Ok((status, out.map(|v| serde_json::to_vec(&v).unwrap()).unwrap_or_default()))
    }
}

// The world ------------------------------------------------------------------------------------

pub fn cfg(depth: usize) -> Cfg {
    Cfg {
        kind: Kind::Forgejo,
        project_path: REPO.into(),
        project_id: None,
        user: TRAIN.into(),
        target: "main".into(),
        depth,
        required_approvals: 0,
        ci_timeout: 3600,
        pipeline_appear: 600,
        sync_timeout: 600,
        early_cars: false,
        autodetect: true,
        committer_email: format!("{TRAIN}@noreply.invalid"),
    }
}

pub fn world(depth: usize) -> World<FakeForgejo> {
    World::new(cfg(depth), FakeForgejo::new)
}

/// A world whose settings are adjusted before it first runs.
pub fn world_with(depth: usize, tweak: impl FnOnce(&mut Cfg)) -> World<FakeForgejo> {
    let mut c = cfg(depth);
    tweak(&mut c);
    World::new(c, FakeForgejo::new)
}
