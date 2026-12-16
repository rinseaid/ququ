//! The REST calls the train makes, and nothing else. GitLab and Forgejo return the same shapes,
//! so the train logic is one.
use crate::config::{Config, ForgeKind};
use crate::http::Http;
use crate::state::Car;
use crate::util::{clip, encode, other, Error, Result};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};

pub const PASSED: &str = "success";
/// "manual" is a pipeline blocked on a manual job that is not allowed to fail: it will not pass alone.
pub const FAILED: [&str; 4] = ["failed", "canceled", "skipped", "manual"];

#[derive(Clone, Debug, Default)]
pub struct Mr {
    pub iid: u64,
    pub state: String,
    pub source_branch: String,
    pub target_branch: String,
    pub source_project_id: Option<i64>,
    pub sha: String,
    pub draft: bool,
    pub author_id: Option<i64>,
    pub assignees: Vec<i64>,
    pub title: String,
}

#[derive(Clone, Debug)]
pub struct Pipeline {
    pub id: i64,
    pub sha: String,
    pub status: String,
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn query(pairs: &[(&str, String)]) -> String {
    let joined: Vec<String> = pairs.iter().map(|(k, v)| format!("{k}={}", encode(v, false))).collect();
    if joined.is_empty() {
        String::new()
    } else {
        format!("?{}", joined.join("&"))
    }
}

pub struct Forge {
    cfg: Config,
    token: String,
    http: Http,
    /// Forgejo only: user id to login, since EditIssueOption.assignees takes logins.
    logins: RefCell<HashMap<i64, String>>,
}

impl Forge {
    pub fn new(cfg: Config, token: String, http: Http) -> Forge {
        Forge { cfg, token, http, logins: RefCell::default() }
    }

    fn gitlab(&self) -> bool {
        self.cfg.forge == ForgeKind::GitLab
    }

    // What differs between the forges ------------------------------------------------------------

    /// A GitLab car is a branch plus a merge request; a Forgejo car is its branch.
    pub fn car_requests(&self) -> bool {
        self.gitlab()
    }
    /// GitLab: the car's own branch push and the landing's source pushes start no pipeline.
    pub fn push_options(&self) -> &'static [&'static str] {
        if self.gitlab() {
            &["ci.skip"]
        } else {
            &[]
        }
    }
    /// Forgejo 15 has no rerun API, so the train re-triggers with an empty commit instead.
    pub fn api_retry(&self) -> bool {
        self.gitlab()
    }
    pub fn no_run_reason(&self) -> &'static str {
        if self.gitlab() {
            "GitLab created no pipeline for it"
        } else {
            "Forgejo started no Actions run for it (does a workflow run on push to merge-train/**?)"
        }
    }
    pub fn target_unrecorded(&self) -> &'static str {
        if self.gitlab() {
            "GitLab did not record the rebased heads of "
        } else {
            "Forgejo did not record the rebased heads of "
        }
    }
    pub fn mr_ref(&self, iid: u64) -> String {
        if self.gitlab() {
            format!("refs/merge-requests/{iid}/head")
        } else {
            format!("refs/pull/{iid}/head")
        }
    }

    // Transport ------------------------------------------------------------------------------------

    pub fn call(&self, method: &str, path: &str, data: Option<Value>) -> Result<(u16, Value)> {
        let (base, header, value) = if self.gitlab() {
            ("api/v4", "PRIVATE-TOKEN", self.token.clone())
        } else {
            ("api/v1", "Authorization", format!("token {}", self.token))
        };
        let url = format!("{}/{base}{path}", self.cfg.url);
        self.http.json(method, &url, &[(header, &value)], data.as_ref())
    }

    fn need(&self, method: &str, path: &str, data: Option<Value>, ok: u16) -> Result<Value> {
        let (status, body) = self.call(method, path, data)?;
        if status != ok || !(body.is_object() || body.is_array()) {
            return Err(other(format!("{method} {path} failed: HTTP {status} {}", clip(&body.to_string(), 300))));
        }
        Ok(body)
    }

    fn get(&self, path: &str) -> Result<Value> {
        self.need("GET", path, None, 200)
    }

    pub fn project(&self) -> String {
        if self.gitlab() {
            format!("/projects/{}", encode(&self.cfg.project_path, false))
        } else {
            let parts: Vec<String> = self.cfg.project_path.split('/').map(|p| encode(p, false)).collect();
            format!("/repos/{}", parts.join("/"))
        }
    }

    // Identity and project -------------------------------------------------------------------------

    /// The token's user id, or Halt when it is not the active train account.
    pub fn check_identity(&self) -> Result<i64> {
        let user = self.get("/user")?;
        let (name, active) = if self.gitlab() {
            (&user["username"], user["state"].as_str().unwrap_or("active") == "active")
        } else {
            let active = user["active"].as_bool().unwrap_or(true) && user["prohibit_login"] != true;
            (&user["login"], active)
        };
        match user["id"].as_i64() {
            Some(id) if name.as_str() == Some(&self.cfg.train_user) && active => {
                self.learn(&user);
                Ok(id)
            }
            _ => Err(Error::Halt(format!("the token is not the active {} account", self.cfg.train_user))),
        }
    }

    /// The project's id, or Halt when it is not the configured project with the settings landing needs.
    pub fn check_project(&self) -> Result<i64> {
        let project = self.get(&self.project())?;
        let want = &self.cfg.project_path;
        let (noun, path) = if self.gitlab() {
            ("project", &project["path_with_namespace"])
        } else {
            ("repository", &project["full_name"])
        };
        let id = match project["id"].as_i64() {
            Some(id) if path.as_str() == Some(want) => id,
            _ => return Err(Error::Halt(format!("{noun} {want} reads as {}", path.as_str().unwrap_or("nothing")))),
        };
        if let Some(expected) = self.cfg.project_id.filter(|expected| *expected != id) {
            return Err(Error::Halt(format!("{noun} {want} is id {id}, not {expected}")));
        }
        let halt = |m: &str| Err(Error::Halt(m.to_owned()));
        if self.gitlab() {
            // Landing fast-forwards the target to the tested commit.
            if project["merge_method"] != "ff" {
                return halt(&format!("merge method is {}, not ff", text(&project["merge_method"])));
            }
        } else if project["has_pull_requests"] != true {
            return halt("pull requests are disabled on the repository");
        } else if let Some(setting) = project.get("autodetect_manual_merge") {
            if *setting != true {
                return halt(
                    "autodetect manual merge is off: a target push would land requests without \
                             marking them merged",
                );
            }
        } else if !self.cfg.autodetect_asserted {
            return halt(
                "Forgejo does not report autodetect_manual_merge; enable it on the repository, then \
                         set TRAIN_FORGEJO_AUTODETECT_MANUAL_MERGE=true",
            );
        }
        Ok(id)
    }

    // Branches ---------------------------------------------------------------------------------------

    fn branch_path(&self, branch: &str) -> String {
        if self.gitlab() {
            format!("{}/repository/branches/{}", self.project(), encode(branch, false))
        } else {
            format!("{}/branches/{}", self.project(), encode(branch, true))
        }
    }

    /// The branch's commit id, or None when it does not exist.
    pub fn branch_head(&self, branch: &str) -> Result<Option<String>> {
        let (status, body) = self.call("GET", &self.branch_path(branch), None)?;
        if status == 404 {
            return Ok(None);
        }
        match body.pointer("/commit/id").and_then(Value::as_str) {
            Some(id) if status == 200 => Ok(Some(id.to_owned())),
            _ => Err(other(format!("branch {branch} read failed: HTTP {status} {}", clip(&body.to_string(), 200)))),
        }
    }

    pub fn delete_branch(&self, branch: &str) -> Result<()> {
        // Forgejo 15 answers 500, not 404, for a DELETE of a gone branch, so read first.
        if !self.gitlab() && self.branch_head(branch)?.is_none() {
            return Ok(());
        }
        let (status, body) = self.call("DELETE", &self.branch_path(branch), None)?;
        if status != 204 && status != 404 {
            return Err(other(format!("delete {branch} failed: HTTP {status} {}", clip(&body.to_string(), 200))));
        }
        Ok(())
    }

    // Merge requests -----------------------------------------------------------------------------

    fn learn(&self, user: &Value) -> Option<i64> {
        let id = user["id"].as_i64()?;
        if let Some(login) = user["login"].as_str() {
            self.logins.borrow_mut().insert(id, login.to_owned());
        }
        Some(id)
    }

    fn read_mr(&self, v: &Value) -> Mr {
        let assignees = list(&v["assignees"]).iter().filter_map(|a| self.learn(a)).collect();
        let author = if self.gitlab() { &v["author"] } else { &v["user"] };
        let mut mr = Mr {
            draft: v["draft"] == true,
            title: text(&v["title"]),
            author_id: self.learn(author),
            assignees,
            ..Mr::default()
        };
        if self.gitlab() {
            mr.iid = v["iid"].as_u64().unwrap_or(0);
            mr.state = text(&v["state"]);
            mr.sha = text(&v["sha"]);
            mr.source_branch = text(&v["source_branch"]);
            mr.target_branch = text(&v["target_branch"]);
            mr.source_project_id = v["source_project_id"].as_i64();
        } else {
            mr.iid = v["number"].as_u64().unwrap_or(0);
            mr.state = if v["merged"] == true {
                "merged"
            } else if v["state"] == "open" {
                "opened"
            } else {
                "closed"
            }
            .to_owned();
            mr.sha = text(&v["head"]["sha"]);
            mr.source_branch = text(&v["head"]["ref"]);
            mr.target_branch = text(&v["base"]["ref"]);
            mr.source_project_id = v["head"]["repo"]["id"].as_i64();
        }
        mr
    }

    /// Open requests on the target assigned to the train, oldest first.
    pub fn assigned(&self, user_id: i64) -> Result<Vec<Mr>> {
        let mut out = vec![];
        let size = if self.gitlab() { 100 } else { 50 };
        for page in 1.. {
            let path = if self.gitlab() {
                format!(
                    "{}/merge_requests{}",
                    self.project(),
                    query(&[
                        ("state", "opened".into()),
                        ("target_branch", self.cfg.target_branch.clone()),
                        ("assignee_id", user_id.to_string()),
                        ("order_by", "created_at".into()),
                        ("sort", "asc".into()),
                        ("per_page", size.to_string()),
                        ("page", page.to_string())
                    ])
                )
            } else {
                // The list endpoint has no assignee or base filter, so both are applied here.
                format!(
                    "{}/pulls{}",
                    self.project(),
                    query(&[
                        ("state", "open".into()),
                        ("sort", "oldest".into()),
                        ("page", page.to_string()),
                        ("limit", size.to_string())
                    ])
                )
            };
            let rows = self.get(&path)?;
            let mine = list(&rows).iter().map(|r| self.read_mr(r)).filter(|mr| {
                mr.iid > 0
                    && mr.state == "opened"
                    && mr.target_branch == self.cfg.target_branch
                    && (self.gitlab() || mr.assignees.contains(&user_id))
            });
            out.extend(mine);
            if list(&rows).len() < size {
                break;
            }
        }
        Ok(out)
    }

    pub fn mr(&self, iid: u64) -> Result<Mr> {
        let kind = if self.gitlab() { "merge_requests" } else { "pulls" };
        Ok(self.read_mr(&self.get(&format!("{}/{kind}/{iid}", self.project()))?))
    }

    /// How many users' latest verdict approves the current head.
    pub fn approvals(&self, iid: u64) -> Result<usize> {
        if self.gitlab() {
            let body = self.get(&format!("{}/merge_requests/{iid}/approvals", self.project()))?;
            return Ok(list(&body["approved_by"]).len());
        }
        let body = self.get(&format!("{}/pulls/{iid}/reviews", self.project()))?;
        let mut reviews: Vec<&Value> = list(&body).iter().collect();
        reviews.sort_by_key(|r| r["id"].as_i64().unwrap_or(0));
        let mut latest = HashMap::new();
        for review in reviews {
            let verdict = matches!(review["state"].as_str(), Some("APPROVED" | "REQUEST_CHANGES"));
            if let Some(user) = review["user"]["id"].as_i64().filter(|_| verdict) {
                latest.insert(user, review);
            }
        }
        Ok(latest.values().filter(|r| r["state"] == "APPROVED" && r["stale"] != true && r["dismissed"] != true).count())
    }

    pub fn assign(&self, iid: u64, user_id: Option<i64>) -> Result<()> {
        if self.gitlab() {
            let path = format!("{}/merge_requests/{iid}", self.project());
            self.need("PUT", &path, Some(json!({"assignee_ids": [user_id.unwrap_or(0)]})), 200)?;
        } else {
            let logins: Vec<String> =
                user_id.and_then(|id| self.logins.borrow().get(&id).cloned()).into_iter().collect();
            let path = format!("{}/issues/{iid}", self.project());
            self.need("PATCH", &path, Some(json!({"assignees": logins})), 201)?;
        }
        Ok(())
    }

    /// Comments as (body, author id), newest first enough to find a recent marker.
    pub fn notes(&self, iid: u64) -> Result<Vec<(String, Option<i64>)>> {
        let (path, author) = if self.gitlab() {
            let q = query(&[("sort", "desc".into()), ("order_by", "created_at".into()), ("per_page", "50".into())]);
            (format!("{}/merge_requests/{iid}/notes{q}", self.project()), "author")
        } else {
            (format!("{}/issues/{iid}/comments", self.project()), "user")
        };
        Ok(list(&self.get(&path)?).iter().map(|n| (text(&n["body"]), n[author]["id"].as_i64())).collect())
    }

    pub fn note(&self, iid: u64, body: &str) -> Result<()> {
        let path = if self.gitlab() {
            format!("{}/merge_requests/{iid}/notes", self.project())
        } else {
            format!("{}/issues/{iid}/comments", self.project())
        };
        self.need("POST", &path, Some(json!({"body": body})), 201)?;
        Ok(())
    }

    // Car merge requests (GitLab only) -------------------------------------------------------------

    pub fn open_mrs_from(&self, branch: &str) -> Result<Vec<Mr>> {
        let q = query(&[("state", "opened".into()), ("source_branch", branch.into())]);
        let rows = self.get(&format!("{}/merge_requests{q}", self.project()))?;
        Ok(list(&rows).iter().map(|r| self.read_mr(r)).collect())
    }

    /// The new request's iid, or the status and body of the refusal.
    pub fn create_mr(
        &self,
        branch: &str,
        title: &str,
        description: &str,
    ) -> Result<std::result::Result<u64, (u16, Value)>> {
        let data = json!({"source_branch": branch, "target_branch": self.cfg.target_branch, "title": title,
                          "description": description, "remove_source_branch": false});
        let (status, body) = self.call("POST", &format!("{}/merge_requests", self.project()), Some(data))?;
        Ok(match body["iid"].as_u64() {
            Some(iid) if status == 201 => Ok(iid),
            _ => Err((status, body)),
        })
    }

    pub fn close_mr(&self, iid: u64) -> Result<()> {
        let path = format!("{}/merge_requests/{iid}", self.project());
        self.need("PUT", &path, Some(json!({"state_event": "close"})), 200)?;
        Ok(())
    }

    // Pipelines --------------------------------------------------------------------------------------

    fn runs(&self, filter: &[(&str, String)]) -> Result<Vec<Value>> {
        let mut out = vec![];
        for page in 1.. {
            let mut q = filter.to_vec();
            q.extend([("page", page.to_string()), ("limit", "50".to_owned())]);
            let body = self.get(&format!("{}/actions/runs{}", self.project(), query(&q)))?;
            let rows = list(&body["workflow_runs"]);
            out.extend_from_slice(rows);
            if rows.len() < 50 {
                break;
            }
        }
        Ok(out)
    }

    /// The request's own pipelines.
    pub fn pipelines(&self, iid: u64) -> Result<Vec<Pipeline>> {
        if !self.gitlab() {
            // Only pull request events record runs on refs/pull/<n>/head.
            return Ok(aggregate(&self.runs(&[("ref", self.mr_ref(iid))])?));
        }
        let rows = self.get(&format!("{}/merge_requests/{iid}/pipelines", self.project()))?;
        Ok(list(&rows)
            .iter()
            .filter_map(|p| Some(Pipeline { id: p["id"].as_i64()?, sha: text(&p["sha"]), status: text(&p["status"]) }))
            .collect())
    }

    pub fn car_runs(&self, car: &Car) -> Result<Vec<Pipeline>> {
        if !self.gitlab() {
            let filter = [
                ("event", "push".into()),
                ("ref", format!("refs/heads/{}", car.branch)),
                ("head_sha", car.head.clone()),
            ];
            return Ok(aggregate(&self.runs(&filter)?));
        }
        let Some(mr) = car.car_mr else { return Ok(vec![]) };
        Ok(self.pipelines(mr)?.into_iter().filter(|p| p.sha == car.head).collect())
    }

    pub fn request_car_run(&self, car: &Car) -> Result<(Value, Value)> {
        if !self.gitlab() {
            return Ok((Value::Null, "Forgejo cannot be asked to start a push run".into()));
        }
        let path = format!("{}/merge_requests/{}/pipelines", self.project(), car.car_mr.unwrap_or(0));
        let (status, body) = self.call("POST", &path, None)?;
        Ok((status.into(), body))
    }

    /// Rerun the failed jobs of a pipeline in place. Err carries why the forge would not.
    pub fn retry_run(&self, run: &Pipeline) -> Result<std::result::Result<(), String>> {
        if !self.gitlab() {
            return Ok(Err("Forgejo cannot be asked to rerun a run".into()));
        }
        let (status, body) = self.call("POST", &format!("{}/pipelines/{}/retry", self.project(), run.id), None)?;
        Ok(if status == 200 || status == 201 { Ok(()) } else { Err(body.to_string()) })
    }

    /// Cancel what a dropped car left running. Forgejo has no cancel API; its runs finish unread.
    pub fn cancel_car_runs(&self, car_mr: Option<u64>) -> Result<()> {
        let Some(mr) = car_mr.filter(|_| self.gitlab()) else { return Ok(()) };
        for run in self.pipelines(mr)? {
            if run.status != PASSED && !FAILED.contains(&run.status.as_str()) {
                self.call("POST", &format!("{}/pipelines/{}/cancel", self.project(), run.id), None)?;
            }
        }
        Ok(())
    }
}

/// One synthetic pipeline per commit from Forgejo Actions runs: the newest run per workflow, folded
/// into one status (models/actions/status.go at v15.0.12).
pub fn aggregate(runs: &[Value]) -> Vec<Pipeline> {
    let mut by_sha: BTreeMap<&str, BTreeMap<&str, &Value>> = BTreeMap::new();
    for run in runs {
        let (Some(id), Some(sha)) = (run["id"].as_i64(), run["commit_sha"].as_str()) else { continue };
        let newest = by_sha.entry(sha).or_default();
        let key = run["workflow_id"].as_str().unwrap_or("");
        if newest.get(key).is_none_or(|old| id > old["id"].as_i64().unwrap_or(0)) {
            newest.insert(key, run);
        }
    }
    let mut out: Vec<Pipeline> = by_sha
        .into_iter()
        .map(|(sha, newest)| {
            let status: Vec<&str> = newest
                .values()
                .map(|r| match r["status"].as_str() {
                    Some("success") => PASSED,
                    Some("failure") => "failed",
                    Some("cancelled") => "canceled",
                    Some("skipped") => "skipped",
                    _ => "running",
                })
                .filter(|s| *s != "skipped")
                .collect();
            let status = if status.is_empty() {
                "skipped"
            } else {
                ["failed", "canceled", "running"].into_iter().find(|s| status.contains(s)).unwrap_or(PASSED)
            };
            let id = newest.values().filter_map(|r| r["id"].as_i64()).max().unwrap_or(0);
            Pipeline { id, sha: sha.to_owned(), status: status.to_owned() }
        })
        .collect();
    out.sort_by_key(|p| -p.id);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: i64, workflow: &str, status: &str) -> Value {
        json!({"id": id, "workflow_id": workflow, "commit_sha": "abc", "status": status})
    }

    #[test]
    fn newest_run_per_workflow_decides() {
        let status = |runs: &[Value]| aggregate(runs)[0].status.clone();
        assert_eq!(status(&[run(1, "ci", "failure"), run(2, "ci", "success")]), "success");
        assert_eq!(status(&[run(1, "ci", "success"), run(2, "lint", "failure")]), "failed");
        assert_eq!(status(&[run(1, "ci", "success"), run(2, "lint", "waiting")]), "running");
        assert_eq!(status(&[run(1, "ci", "skipped")]), "skipped");
        assert_eq!(status(&[run(1, "ci", "cancelled"), run(2, "lint", "running")]), "canceled");
    }
}
