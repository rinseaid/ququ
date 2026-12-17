//! A fake GitLab backed by the real git repository of `Server`, and the wire contract it enforces.
//!
//! The server side is a bare repository with a post-receive hook that logs every ref update and its
//! push options, so rebases, pushes, leases and push options are real git. On top of it the fake models
//! the GitLab behaviour the train depends on: refs/merge-requests/<iid>/head; a pipeline per merge
//! request creation and per source branch push unless ci.skip; a target push marks merged every open
//! request whose recorded head it contains (RefreshService#post_merge_manually_merged), and that
//! record can lag the source push; deleting a source branch closes its request. Every request is
//! checked against the contract first.
//!
//! Pipelines fail on a tree that contains a file named BROKEN, or a file conflicts-with-X next to a
//! file X. The second is a request that passes alone and fails only combined with another: the case
//! a merge train exists for, and the one that makes the speculation observable.
#![allow(dead_code)]
use super::*;
use std::collections::BTreeMap;
use std::sync::MutexGuard;

pub const TRAIN: &str = "train-bot";
pub const TRAIN_ID: i64 = 200;
pub const AUTHOR_ID: i64 = 10;
pub const OPERATOR_ID: i64 = 1;
pub const PROJECT_ID: i64 = 7;
pub const PROJECT: &str = "repos/fixture";
/// How the controller names the project in paths.
pub const PROJECT_REF: &str = "repos%2Ffixture";

pub type Files<'a> = &'a [(&'a str, Option<&'a str>)];
pub type Gl = World<FakeGitLab>;

// The wire contract ---------------------------------------------------------------------------------

const MR_STATES: [&str; 5] = ["opened", "closed", "locked", "merged", "all"];
const ORDER_BY: [&str; 7] =
    ["created_at", "updated_at", "merged_at", "title", "label_priority", "milestone_due", "popularity"];
const UPDATE_KEYS: [&str; 3] = ["state_event", "assignee_ids", "assignee_id"];
const CREATE_REQUIRED: [&str; 3] = ["source_branch", "target_branch", "title"];
const CREATE_KEYS: [&str; 8] = [
    "source_branch",
    "target_branch",
    "title",
    "description",
    "remove_source_branch",
    "assignee_ids",
    "labels",
    "squash",
];
const MR_QUERY: [&str; 8] =
    ["state", "target_branch", "source_branch", "assignee_id", "order_by", "sort", "per_page", "page"];
const NOTE_QUERY: [&str; 4] = ["sort", "order_by", "per_page", "page"];

/// An id, or a url-encoded full path (API::Helpers#find_project).
fn project_segment(seg: &str) -> bool {
    if !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    seg.match_indices("%2F").any(|(i, _)| i >= 1 && i + 3 < seg.len())
}

fn digits(seg: &str) -> bool {
    !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit())
}

/// The allowed query names of the route this request matches, or None when no route matches.
fn route(method: &str, path: &str) -> Option<&'static [&'static str]> {
    let seg: Vec<&str> = path.split('/').collect();
    if seg.first() != Some(&"") {
        return None;
    }
    let none: &[&str] = &[];
    match (method, seg.as_slice()) {
        ("GET", ["", "user"]) => Some(none),
        ("GET", ["", "projects", p]) if project_segment(p) => Some(none),
        ("GET" | "DELETE", ["", "projects", p, "repository", "branches", b]) if project_segment(p) && !b.is_empty() => {
            Some(none)
        }
        ("GET", ["", "projects", p, "merge_requests"]) if project_segment(p) => Some(&MR_QUERY),
        ("POST", ["", "projects", p, "merge_requests"]) if project_segment(p) => Some(none),
        ("GET" | "PUT", ["", "projects", p, "merge_requests", n]) if project_segment(p) && digits(n) => Some(none),
        ("GET" | "POST", ["", "projects", p, "merge_requests", n, "pipelines"]) if project_segment(p) && digits(n) => {
            Some(none)
        }
        ("GET", ["", "projects", p, "merge_requests", n, "approvals"]) if project_segment(p) && digits(n) => Some(none),
        ("GET", ["", "projects", p, "merge_requests", n, "notes"]) if project_segment(p) && digits(n) => {
            Some(&NOTE_QUERY)
        }
        ("POST", ["", "projects", p, "merge_requests", n, "notes"]) if project_segment(p) && digits(n) => Some(none),
        ("POST", ["", "projects", p, "pipelines", n, "cancel" | "retry"]) if project_segment(p) && digits(n) => {
            Some(none)
        }
        _ => None,
    }
}

fn first<'a>(query: &'a [(String, String)], key: &str) -> Option<&'a str> {
    query.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// None when the request is one GitLab accepts, else (status, message).
pub fn validate(
    method: &str,
    path: &str,
    query: &[(String, String)],
    body: &Option<Value>,
    headers: &HashMap<String, String>,
) -> Option<(u16, String)> {
    let path = path.strip_prefix("/api/v4").unwrap_or(path);
    let Some(allowed) = route(method, path) else {
        return Some((404, r#"{"error":"404 Not Found"}"#.into()));
    };
    let token = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("PRIVATE-TOKEN")).map(|(_, v)| v.as_str());
    if token.is_none_or(str::is_empty) {
        return Some((401, r#"{"message":"401 Unauthorized"}"#.into()));
    }
    let mut unexpected: Vec<&str> = query.iter().map(|(k, _)| k.as_str()).filter(|k| !allowed.contains(k)).collect();
    unexpected.sort();
    unexpected.dedup();
    if !unexpected.is_empty() {
        return Some((400, format!(r#"{{"error":"unexpected query {unexpected:?}"}}"#)));
    }
    if let Some(state) = first(query, "state") {
        if !MR_STATES.contains(&state) {
            return Some((400, r#"{"error":"state does not have a valid value"}"#.into()));
        }
    }
    let notes = path.ends_with("/notes");
    if let Some(order) = first(query, "order_by") {
        let ok = if notes { ["created_at", "updated_at"].contains(&order) } else { ORDER_BY.contains(&order) };
        if !ok {
            return Some((400, r#"{"error":"order_by does not have a valid value"}"#.into()));
        }
    }
    if let Some(sort) = first(query, "sort") {
        if !["asc", "desc"].contains(&sort) {
            return Some((400, r#"{"error":"sort does not have a valid value"}"#.into()));
        }
    }
    for key in ["per_page", "page", "assignee_id"] {
        if let Some(raw) = first(query, key) {
            let Ok(value) = raw.parse::<i64>() else {
                return Some((400, format!(r#"{{"error":"{key} is invalid"}}"#)));
            };
            if key == "per_page" && !(1..=100).contains(&value) {
                return Some((400, r#"{"error":"per_page does not have a valid value"}"#.into()));
            }
        }
    }
    let keys = |b: &Option<Value>| -> Option<Vec<String>> {
        b.as_ref().and_then(Value::as_object).map(|o| o.keys().cloned().collect())
    };
    let create = method == "POST" && path.ends_with("/merge_requests");
    if create {
        let bad = match keys(body) {
            None => true,
            Some(k) => {
                CREATE_REQUIRED.iter().any(|r| !k.iter().any(|x| x == r))
                    || k.iter().any(|x| !CREATE_KEYS.contains(&x.as_str()))
            }
        };
        if bad {
            return Some((
                400,
                r#"{"error":"source_branch, target_branch, title are missing, or unknown keys"}"#.into(),
            ));
        }
    }
    if method == "PUT" {
        let k = keys(body);
        if k.as_ref().is_none_or(|k| k.is_empty() || k.iter().any(|x| !UPDATE_KEYS.contains(&x.as_str()))) {
            return Some((400, r#"{"error":"at least one parameter must be provided"}"#.into()));
        }
        let body = body.as_ref().unwrap();
        if let Some(event) = body.get("state_event") {
            if !(event == "close" || event == "reopen") {
                return Some((400, r#"{"error":"state_event does not have a valid value"}"#.into()));
            }
        }
        if let Some(ids) = body.get("assignee_ids") {
            if !ids.as_array().is_some_and(|a| a.iter().all(Value::is_i64)) {
                return Some((400, r#"{"error":"assignee_ids is invalid"}"#.into()));
            }
        }
    }
    if method == "POST" && notes {
        let text = body.as_ref().and_then(|b| b.get("body")).and_then(Value::as_str);
        if body.as_ref().and_then(Value::as_object).is_none() || text.is_none_or(str::is_empty) {
            return Some((400, r#"{"error":"body is missing"}"#.into()));
        }
    }
    None
}

// URL handling --------------------------------------------------------------------------------------

fn decode(text: &str) -> String {
    let raw = text.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let escaped =
            (raw[i] == b'%' && i + 2 < raw.len()).then(|| std::str::from_utf8(&raw[i + 1..i + 3]).ok()).flatten();
        match escaped.and_then(|h| u8::from_str_radix(h, 16).ok()) {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(if raw[i] == b'+' { b' ' } else { raw[i] });
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (decode(k), decode(v))
        })
        .collect()
}

// The fake ------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Mr {
    pub iid: i64,
    pub state: String,
    pub source_branch: String,
    pub target_branch: String,
    pub source_project_id: i64,
    pub target_project_id: i64,
    pub sha: Option<String>,
    pub draft: bool,
    pub author_id: i64,
    pub title: String,
    pub assignees: Vec<i64>,
    pub approved_by: Vec<i64>,
}

#[derive(Clone, Debug)]
pub struct Pipe {
    pub id: i64,
    pub sha: String,
    pub status: String,
    pub mr: i64,
    pub reference: String,
    pub source: String,
    pub retries: i64,
}

impl Pipe {
    fn short(&self) -> Value {
        json!({"id": self.id, "sha": self.sha, "status": self.status})
    }
    fn full(&self) -> Value {
        json!({"id": self.id, "sha": self.sha, "status": self.status, "mr": self.mr, "ref": self.reference,
               "source": self.source})
    }
}

pub struct FakeGitLab {
    repo: PathBuf,
    pub mrs: BTreeMap<i64, Mr>,
    pub pipes: BTreeMap<i64, Pipe>,
    pub notes: Vec<(i64, String)>,
    next_iid: i64,
    next_pipe: i64,
    offset: usize,
    /// How many processing steps GitLab takes to record a pushed head.
    pub lag: i64,
    /// (due, iid, sha) head records still waiting for their time.
    pub pending: Vec<(i64, i64, String)>,
    clock: i64,
    pub writes: Vec<(String, String, Option<Value>)>,
    pub project: Value,
    pub me: Value,
    /// (method, path suffix) -> (status, body), answered once after validation.
    pub fail_next: Vec<((String, String), (u16, Value))>,
    /// (method, path suffix, "before" | "after"): kill the controller once around that request.
    pub crash: Option<(String, String, String)>,
    pub auto_pipelines: bool,
}

impl FakeGitLab {
    pub fn new(repo: &Path) -> FakeGitLab {
        FakeGitLab {
            repo: repo.to_owned(),
            mrs: BTreeMap::new(),
            pipes: BTreeMap::new(),
            notes: vec![],
            next_iid: 1,
            next_pipe: 100,
            offset: 0,
            lag: 0,
            pending: vec![],
            clock: 0,
            writes: vec![],
            project: json!({"id": PROJECT_ID, "path_with_namespace": PROJECT, "merge_method": "ff"}),
            me: json!({"id": TRAIN_ID, "username": TRAIN, "state": "active"}),
            fail_next: vec![],
            crash: None,
            auto_pipelines: true,
        }
    }

    fn git(&self, args: &[&str]) -> String {
        git_in(&self.repo, args, &[])
    }

    fn head(&self, reference: &str) -> Option<String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(["rev-parse", "--verify", "--quiet", reference])
            .output()
            .unwrap();
        let sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (!sha.is_empty()).then_some(sha)
    }

    // GitLab's push processing --------------------------------------------------------------------

    /// Apply the ref updates logged since the last call, the way RefreshService does.
    pub fn process(&mut self) {
        self.clock += 1;
        let clock = self.clock;
        let (due, later): (Vec<_>, Vec<_>) = self.pending.drain(..).partition(|p| p.0 <= clock);
        self.pending = later;
        for (_, iid, sha) in due {
            self.record_head(iid, &sha);
        }
        let text = std::fs::read_to_string(self.repo.join("pushlog")).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        for line in lines.iter().skip(self.offset) {
            let (refs, opts) = line.split_once('|').unwrap();
            let mut it = refs.split_whitespace();
            let (old, new, reference) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
            let skip = opts.split_whitespace().any(|o| o == "ci.skip");
            let Some(branch) = reference.strip_prefix("refs/heads/") else { continue };
            if new == ZERO {
                for mr in self.mrs.values_mut() {
                    if mr.state == "opened" && mr.source_branch == branch {
                        mr.state = "closed".into(); // RefreshService#close_upon_missing_source_branch_ref
                    }
                }
                continue;
            }
            let hits: Vec<i64> =
                self.mrs.values().filter(|m| m.state == "opened" && m.source_branch == branch).map(|m| m.iid).collect();
            for iid in hits {
                if self.lag > 0 {
                    self.pending.push((self.clock + self.lag, iid, new.to_owned()));
                } else {
                    self.record_head(iid, new);
                }
                if !skip && self.auto_pipelines {
                    self.new_pipeline(iid, new);
                }
            }
            if old != ZERO {
                let pushed: Vec<String> = self.commits(old, new);
                for mr in self.mrs.values_mut() {
                    if mr.state == "opened"
                        && mr.target_branch == branch
                        && mr.sha.as_ref().is_some_and(|s| pushed.contains(s))
                    {
                        mr.state = "merged".into();
                    }
                }
            }
        }
        self.offset = lines.len();
    }

    fn commits(&self, old: &str, new: &str) -> Vec<String> {
        self.git(&["rev-list", &format!("{old}..{new}")]).split_whitespace().map(str::to_owned).collect()
    }

    fn record_head(&mut self, iid: i64, sha: &str) {
        if self.mrs[&iid].state == "opened" {
            self.mrs.get_mut(&iid).unwrap().sha = Some(sha.to_owned());
            self.git(&["update-ref", &format!("refs/merge-requests/{iid}/head"), sha]);
        }
    }

    fn new_pipeline(&mut self, iid: i64, sha: &str) -> &Pipe {
        self.next_pipe += 1;
        let id = self.next_pipe;
        self.pipes.insert(
            id,
            Pipe {
                id,
                sha: sha.to_owned(),
                status: "running".into(),
                mr: iid,
                reference: format!("refs/merge-requests/{iid}/head"),
                source: "merge_request_event".into(),
                retries: 0,
            },
        );
        &self.pipes[&id]
    }

    // test helpers --------------------------------------------------------------------------------

    /// Finish running pipelines (optionally only those at `sha` or for merge request `iid`).
    pub fn finish(&mut self, sha: Option<&str>, status: Option<&str>, iid: Option<i64>) {
        let ids: Vec<i64> = self
            .pipes
            .values()
            .filter(|p| p.status == "running" && sha.is_none_or(|s| p.sha == s) && iid.is_none_or(|i| p.mr == i))
            .map(|p| p.id)
            .collect();
        for id in ids {
            let status = match status {
                Some(s) => s.to_owned(),
                None => (if self.broken(&self.pipes[&id].sha) { "failed" } else { "success" }).into(),
            };
            self.pipes.get_mut(&id).unwrap().status = status;
        }
    }

    pub fn finish_all(&mut self) {
        self.finish(None, None, None);
    }

    pub fn finish_mr(&mut self, iid: i64) {
        self.finish(None, None, Some(iid));
    }

    pub fn finish_mr_as(&mut self, iid: i64, status: &str) {
        self.finish(None, Some(status), Some(iid));
    }

    pub fn broken(&self, sha: &str) -> bool {
        let out = self.git(&["ls-tree", "-r", "--name-only", sha]);
        let files: Vec<&str> = out.split('\n').collect();
        files.contains(&"BROKEN")
            || files.iter().any(|f| f.strip_prefix("conflicts-with-").is_some_and(|rest| files.contains(&rest)))
    }

    pub fn running(&self) -> Vec<Pipe> {
        self.pipes.values().filter(|p| p.status == "running").cloned().collect()
    }

    pub fn car_mrs(&self) -> Vec<Mr> {
        self.mrs.values().filter(|m| m.source_branch.starts_with("merge-train/")).cloned().collect()
    }

    /// Notes left on merge request `iid`, oldest first.
    pub fn notes_on(&self, iid: i64) -> Vec<String> {
        self.notes.iter().filter(|(i, _)| *i == iid).map(|(_, t)| t.clone()).collect()
    }

    /// The newest pipeline of a merge request.
    pub fn latest_pipe(&self, iid: i64) -> Pipe {
        self.pipes.values().filter(|p| p.mr == iid).max_by_key(|p| p.id).unwrap().clone()
    }

    fn add_mr(&mut self, name: &str, sha: &str, draft: bool, fork: bool) -> i64 {
        self.next_iid += 1;
        let iid = self.next_iid;
        self.mrs.insert(
            iid,
            Mr {
                iid,
                state: "opened".into(),
                source_branch: name.into(),
                target_branch: "main".into(),
                source_project_id: if fork { 99 } else { PROJECT_ID },
                target_project_id: PROJECT_ID,
                sha: None,
                draft,
                author_id: AUTHOR_ID,
                title: name.into(),
                assignees: vec![TRAIN_ID],
                approved_by: vec![],
            },
        );
        self.record_head(iid, sha);
        if self.auto_pipelines {
            self.new_pipeline(iid, sha);
        }
        iid
    }

    // REST ----------------------------------------------------------------------------------------

    fn public(&self, mr: &Mr) -> Value {
        json!({"iid": mr.iid, "state": mr.state, "source_branch": mr.source_branch,
               "target_branch": mr.target_branch, "source_project_id": mr.source_project_id,
               "target_project_id": mr.target_project_id, "sha": mr.sha, "draft": mr.draft,
               "author": {"id": mr.author_id}, "title": mr.title,
               "assignees": mr.assignees.iter().map(|a| json!({"id": a})).collect::<Vec<_>>()})
    }

    fn route(
        &mut self,
        method: &str,
        path: &str,
        q: &[(String, String)],
        data: &Option<Value>,
    ) -> (u16, Option<Value>) {
        let q = |k: &str| first(q, k);
        let seg: Vec<&str> = path.split('/').collect();
        let at = |i: usize| seg.get(i).copied().unwrap_or("");
        if path == "/user" {
            return (200, Some(self.me.clone()));
        }
        if at(2) != PROJECT_REF {
            return (404, Some(json!({"message": "404 Project Not Found"})));
        }
        if path == format!("/projects/{PROJECT_REF}") {
            return (200, Some(self.project.clone()));
        }
        if at(3) == "repository" && at(4) == "branches" {
            let branch = decode(at(5));
            let sha = self.head(&format!("refs/heads/{branch}"));
            if method == "DELETE" {
                let Some(sha) = sha else { return (404, Some(json!({"message": "404 Branch Not Found"}))) };
                self.git(&["update-ref", "-d", &format!("refs/heads/{branch}")]);
                use std::io::Write;
                let mut log =
                    std::fs::OpenOptions::new().create(true).append(true).open(self.repo.join("pushlog")).unwrap();
                writeln!(log, "{sha} {ZERO} refs/heads/{branch} |").unwrap();
                self.process();
                return (204, None);
            }
            return match sha {
                Some(sha) => (200, Some(json!({"name": branch, "commit": {"id": sha}}))),
                None => (404, Some(json!({"message": "404 Branch Not Found"}))),
            };
        }
        if path == format!("/projects/{PROJECT_REF}/merge_requests") {
            if method == "POST" {
                let data = data.as_ref().unwrap();
                let source = data["source_branch"].as_str().unwrap();
                let Some(sha) = self.head(&format!("refs/heads/{source}")) else {
                    return (400, Some(json!({"message": ["Source branch does not exist"]})));
                };
                self.next_iid += 1;
                let iid = self.next_iid;
                self.mrs.insert(
                    iid,
                    Mr {
                        iid,
                        state: "opened".into(),
                        source_branch: source.into(),
                        target_branch: data["target_branch"].as_str().unwrap().into(),
                        source_project_id: PROJECT_ID,
                        target_project_id: PROJECT_ID,
                        sha: None,
                        draft: false,
                        author_id: TRAIN_ID,
                        title: data["title"].as_str().unwrap().into(),
                        assignees: vec![],
                        approved_by: vec![],
                    },
                );
                self.record_head(iid, &sha);
                if self.auto_pipelines {
                    self.new_pipeline(iid, &sha); // AfterCreateService, async in GitLab
                }
                return (201, Some(self.public(&self.mrs[&iid])));
            }
            let state = q("state").unwrap_or("all");
            let rows: Vec<&Mr> = self
                .mrs
                .values()
                .filter(|m| {
                    (state == "all" || state == m.state)
                        && q("target_branch").is_none_or(|t| t == m.target_branch)
                        && q("source_branch").is_none_or(|s| s == m.source_branch)
                        && q("assignee_id").is_none_or(|a| m.assignees.contains(&a.parse().unwrap()))
                })
                .collect();
            let per: usize = q("per_page").map_or(20, |v| v.parse().unwrap());
            let page: usize = q("page").map_or(1, |v| v.parse().unwrap());
            let rows: Vec<Value> = rows.into_iter().skip((page - 1) * per).take(per).map(|m| self.public(m)).collect();
            return (200, Some(Value::Array(rows)));
        }
        if at(3) == "merge_requests" {
            let Some(iid) = at(4).parse::<i64>().ok().filter(|i| self.mrs.contains_key(i)) else {
                return (404, Some(json!({"message": "404 Not found"})));
            };
            let rest = &seg[5..];
            if rest.is_empty() && method == "GET" {
                return (200, Some(self.public(&self.mrs[&iid])));
            }
            if rest.is_empty() && method == "PUT" {
                let data = data.as_ref().unwrap();
                let mr = self.mrs.get_mut(&iid).unwrap();
                if data.get("state_event") == Some(&json!("close")) && mr.state == "opened" {
                    mr.state = "closed".into();
                }
                if let Some(ids) = data.get("assignee_ids").and_then(Value::as_array) {
                    mr.assignees = ids.iter().filter_map(Value::as_i64).filter(|i| *i != 0).collect();
                }
                return (200, Some(self.public(&self.mrs[&iid])));
            }
            if rest == ["pipelines"] && method == "GET" {
                let rows: Vec<Value> = self
                    .pipes
                    .values()
                    .rev()
                    .filter(|p| p.mr == iid)
                    .map(|p| json!({"id": p.id, "sha": p.sha, "status": p.status, "ref": p.reference, "source": p.source}))
                    .collect();
                return (200, Some(Value::Array(rows)));
            }
            if rest == ["pipelines"] && method == "POST" {
                let sha = self.mrs[&iid].sha.clone().unwrap();
                return (201, Some(self.new_pipeline(iid, &sha).full()));
            }
            if rest == ["approvals"] {
                let by = &self.mrs[&iid].approved_by;
                return (
                    200,
                    Some(json!({"approved": !by.is_empty(),
                                "approved_by": by.iter().map(|u| json!({"user": {"id": u}})).collect::<Vec<_>>()})),
                );
            }
            if rest == ["notes"] && method == "GET" {
                let rows: Vec<Value> = self
                    .notes
                    .iter()
                    .enumerate()
                    .rev()
                    .filter(|(_, (i, _))| *i == iid)
                    .map(|(n, (_, body))| json!({"id": n + 1, "body": body, "author": {"id": TRAIN_ID}}))
                    .collect();
                return (200, Some(Value::Array(rows)));
            }
            if rest == ["notes"] {
                let body = data.as_ref().unwrap()["body"].as_str().unwrap().to_owned();
                self.notes.push((iid, body.clone()));
                return (201, Some(json!({"id": self.notes.len(), "body": body})));
            }
        }
        if at(3) == "pipelines" && seg.len() == 6 && (at(5) == "retry" || at(5) == "cancel") {
            let id: i64 = at(4).parse().unwrap();
            let pipe = self.pipes.get_mut(&id).unwrap();
            if at(5) == "retry" {
                pipe.retries += 1;
                if pipe.status == "failed" {
                    pipe.status = "running".into(); // retry_failed reruns the failed jobs in the same pipeline
                }
                return (201, Some(pipe.short()));
            }
            if pipe.status == "running" {
                pipe.status = "canceled".into();
            }
            return (200, Some(pipe.short()));
        }
        (404, Some(json!({"message": "404 Not found"})))
    }
}

impl Transport for FakeGitLab {
    fn call(&mut self, method: &str, url: &str, headers: &HashMap<String, String>, body: Option<Vec<u8>>) -> Reply {
        let (path, query) = url.split_once('?').unwrap_or((url, ""));
        let query = parse_query(query);
        let data: Option<Value> = body.as_deref().map(|b| serde_json::from_slice(b).unwrap());
        if let Some((status, message)) = validate(method, path, &query, &data, headers) {
            return Ok((status, message.into_bytes()));
        }
        let path = path.strip_prefix("/api/v4").unwrap_or(path).to_owned();
        if method != "GET" {
            self.writes.push((method.to_owned(), path.clone(), data.clone()));
        }
        if let Some(i) =
            self.fail_next.iter().position(|((m, suffix), _)| m == method && path.ends_with(suffix.as_str()))
        {
            let (_, (status, body)) = self.fail_next.remove(i);
            return json_reply(status, &body);
        }
        self.process();
        let crash_at = |c: &Option<(String, String, String)>, when: &str| {
            c.as_ref().is_some_and(|(m, suffix, w)| m == method && path.ends_with(suffix.as_str()) && w == when)
        };
        if crash_at(&self.crash, "before") {
            self.crash = None;
            return Err(Crash);
        }
        let (status, out) = self.route(method, &path, &query, &data);
        if crash_at(&self.crash, "after") {
            self.crash = None;
            return Err(Crash);
        }
        Ok((status, out.map(|v| serde_json::to_vec(&v).unwrap()).unwrap_or_default()))
    }
}

// World building and helpers --------------------------------------------------------------------------

/// A world with a train of the given depth against a fresh fake GitLab.
pub fn world(depth: usize) -> Gl {
    world_with(depth, |_| {})
}

/// As `world`, with the settings adjusted first (required approvals, sync timeout, project id).
pub fn world_with(depth: usize, adjust: impl FnOnce(&mut Cfg)) -> Gl {
    let mut cfg = Cfg {
        kind: Kind::GitLab,
        project_path: PROJECT.into(),
        project_id: None,
        user: TRAIN.into(),
        target: "main".into(),
        depth,
        required_approvals: 0,
        ci_timeout: 3600,
        pipeline_appear: 600,
        sync_timeout: 600,
        early_cars: false,
        autodetect: false,
        committer_email: format!("{TRAIN}@noreply.invalid"),
    };
    adjust(&mut cfg);
    World::new(cfg, |server| FakeGitLab::new(&server.path))
}

/// Requests, as tests drive them: commits are made on the server, the fake notices the pushes.
pub trait GitLabWorld {
    fn gl(&self) -> MutexGuard<'_, FakeGitLab>;
    fn open_mr(&self, name: &str, files: Files) -> i64;
    fn open_mr_flagged(&self, name: &str, files: Files, draft: bool, fork: bool) -> i64;
    fn push_to(&self, iid: i64, files: Files);
}

impl GitLabWorld for Gl {
    fn gl(&self) -> MutexGuard<'_, FakeGitLab> {
        self.forge()
    }

    fn open_mr(&self, name: &str, files: Files) -> i64 {
        self.open_mr_flagged(name, files, false, false)
    }

    fn open_mr_flagged(&self, name: &str, files: Files, draft: bool, fork: bool) -> i64 {
        self.gl().process();
        let sha = self.server.commit_files(name, files, Some("main"), None);
        let mut gl = self.gl();
        gl.process();
        gl.add_mr(name, &sha, draft, fork)
    }

    fn push_to(&self, iid: i64, files: Files) {
        let branch = self.gl().mrs[&iid].source_branch.clone();
        self.server.commit_files(&branch, files, Some(&branch), None);
        self.gl().process();
    }
}

/// between(): every running pipeline finishes, by its tree (BROKEN fails).
pub fn finishing(w: &mut Gl, _result: &str) {
    w.gl().finish_all();
}

/// done(): the train is idle and nothing is left to clean up.
pub fn idle(w: &mut Gl, result: &str) -> bool {
    result == "idle" && w.state().unwrap()["cleanup"].as_array().unwrap().is_empty()
}

/// Whether the train has stopped request `iid` and not yet seen it change.
pub fn is_stopped(w: &Gl, iid: i64) -> bool {
    w.state().unwrap()["stopped"].get(iid.to_string()).is_some()
}

pub fn assert_merged(w: &Gl, iids: &[i64]) {
    for iid in iids {
        let mr = w.gl().mrs[iid].clone();
        assert_eq!(mr.state, "merged", "{iid}: {mr:?} {:?}", w.outcomes());
    }
}

/// Whether the history records `outcome` for request `iid`.
pub fn has_outcome(w: &Gl, iid: i64, outcome: &str) -> bool {
    w.outcomes().contains(&(json!(iid), outcome.to_owned()))
}
