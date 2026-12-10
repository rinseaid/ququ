"""Speculative merge train controller for GitLab and Forgejo.

GitLab's own merge trains are Premium. This controller gives a fast-forward-only project the same
shape: merge requests assigned to the train's bot account join the queue, and up to TRAIN_DEPTH of
them are tested at once, each against the predicted target. Car k is the target branch plus the
merge requests of cars 1..k rebased in order, pushed to its own branch with its own merge request so
the forge runs a pipeline on exactly that commit. When cars 1..p have passed, the controller
fast-forwards the target to car p's commit: the commit that lands is the commit that was tested.
When car k fails while every car ahead of it passed, merge request k is stopped and assigned back to
its author, and the cars behind it are rebuilt without it. A pipeline that failed is retried once
first (its failed jobs only where the forge has a rerun API; on a forge without one, Forgejo, the
train pushes one empty commit to re-trigger it), so a flaky test costs a rerun rather than a dropped
request.

Landing pushes each merge request's rebased commits to its source branch, waits until the forge shows
that head on the merge request, then pushes the target branch. GitLab marks a merge request merged
when a push to its target contains its head
(MergeRequests::RefreshService#post_merge_manually_merged), and Forgejo does the same with autodetect
manual merge, so nothing calls a merge API in either case.

Durable state is one Kubernetes ConfigMap or one JSON file on a volume, both written with
compare-and-swap. Every tick re-reads the forge before acting, and every external write is preceded
by a state write naming it, so a crash at any step resumes by reconciling the branches and merge
requests as they actually are. The contract each call must match is enforced by the fake-server
suites in test_ququ.py and test_ququ_forgejo.py.
"""
import base64
import fcntl
import json
import os
import shutil
import signal
import ssl
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

__version__ = "0.1.0"
USER_AGENT = f"ququ/{__version__}"
STATE_KEY = "state.json"
STATE_VERSION = 1
HISTORY_LIMIT = 200
STOPPED_LIMIT = 200
CAR_PREFIX = "merge-train"

# Targets another merger owns. Two mergers on one branch invalidate each other's work, so the controller
# refuses to start against one listed here. A project's main was listed here until its
# own train took it over; the set is empty by default.
REFUSED_TARGETS = set()

PASSED = ("success",)
# "manual" is a pipeline blocked on a manual job that is not allowed to fail: it will not pass alone.
FAILED = ("failed", "canceled", "skipped", "manual")


class Halt(RuntimeError):
    """The train must not act this tick (wrong identity, wrong project settings)."""


class StoreConflict(RuntimeError):
    """Another writer changed the train state since it was read. Act on nothing; re-read next tick."""


class Config:
    def __init__(self, url, project_id, project_path, target_branch, train_user, depth=3,
                 required_approvals=0, ci_timeout=3600, pipeline_appear=600, sync_timeout=600,
                 workdir="/work/repo", git_url=None, committer_email=None, forge="gitlab",
                 autodetect_asserted=False):
        self.url = url.rstrip("/")
        if forge not in ("gitlab", "forgejo"):
            raise ValueError("TRAIN_FORGE must be gitlab or forgejo")
        self.forge, self.autodetect_asserted = forge, bool(autodetect_asserted)
        # The path is what is configured; the numeric id, when given, is only cross-checked. A project
        # created by OpenTofu has no id until it is applied.
        self.project_id = int(project_id) if project_id not in (None, "") else None
        self.project_path = project_path.strip("/")
        self.target_branch, self.train_user = target_branch, train_user
        self.depth, self.required_approvals = int(depth), int(required_approvals)
        self.ci_timeout, self.pipeline_appear, self.sync_timeout = ci_timeout, pipeline_appear, sync_timeout
        self.workdir = workdir
        self.git_url = git_url or f"{self.url}/{self.project_path}.git"
        self.committer_email = committer_email or f"{train_user}@noreply.invalid"
        if not 1 <= self.depth <= 10:
            raise ValueError("TRAIN_DEPTH must be between 1 and 10")
        if self.required_approvals < 0:
            raise ValueError("TRAIN_REQUIRED_APPROVALS cannot be negative")
        if (self.project_path, self.target_branch) in REFUSED_TARGETS:
            raise ValueError(f"{self.project_path}:{self.target_branch} is merged by another merger; "
                             "the train must not merge there")

    @classmethod
    def from_env(cls, env):
        if env.get("TRAIN_FORGE", "gitlab") == "forgejo":
            return cls(env["FORGEJO_URL"], env.get("TRAIN_PROJECT_ID"), env["TRAIN_REPO"],
                       env.get("TRAIN_TARGET_BRANCH", "main"), env["TRAIN_USER"],
                       depth=env.get("TRAIN_DEPTH", "3"),
                       required_approvals=env.get("TRAIN_REQUIRED_APPROVALS", "0"),
                       ci_timeout=int(env.get("TRAIN_CI_TIMEOUT_SECONDS", "3600")),
                       workdir=env.get("TRAIN_WORKDIR", "/work/repo"),
                       git_url=env.get("TRAIN_GIT_URL") or None,
                       committer_email=env.get("TRAIN_COMMITTER_EMAIL") or None, forge="forgejo",
                       autodetect_asserted=env.get("TRAIN_FORGEJO_AUTODETECT_MANUAL_MERGE", "").lower() == "true")
        return cls(env["GITLAB_URL"], env.get("TRAIN_PROJECT_ID"), env["TRAIN_PROJECT_PATH"],
                   env.get("TRAIN_TARGET_BRANCH", "main"), env["TRAIN_USER"],
                   depth=env.get("TRAIN_DEPTH", "3"),
                   required_approvals=env.get("TRAIN_REQUIRED_APPROVALS", "0"),
                   ci_timeout=int(env.get("TRAIN_CI_TIMEOUT_SECONDS", "3600")),
                   workdir=env.get("TRAIN_WORKDIR", "/work/repo"),
                   git_url=env.get("TRAIN_GIT_URL") or None,
                   committer_email=env.get("TRAIN_COMMITTER_EMAIL") or None)


def urllib_transport(method, url, headers, body=None, timeout=30, context=None):
    """(status, bytes). The default transport; tests pass their own."""
    req = urllib.request.Request(url, data=body, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout, context=context) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()


class GitLab:
    """The REST calls the train makes, and nothing else. Every path is under /api/v4.

    The controller talks to a forge only through the methods of this class; ForgejoForge implements
    the same surface and returns the same shapes (GitLab's field names), so the train logic is one."""

    # A car is a branch plus a merge request: GitLab runs a merge request pipeline on its commit.
    car_requests = True
    # The car's own branch push and the landing's source pushes start no pipeline of their own.
    car_push_options = ("ci.skip",)
    source_push_options = ("ci.skip",)
    # The forge can rerun a failed pipeline through its API, so a flake costs a rerun, not a push.
    api_retry = True
    no_run_reason = "GitLab created no pipeline for it"
    target_unrecorded = "GitLab did not record the rebased heads of "

    def __init__(self, cfg, token, transport=urllib_transport):
        self.cfg, self.token, self.transport = cfg, token, transport
        self.project = f"/projects/{urllib.parse.quote(cfg.project_path, safe='')}"

    def api(self, method, path, data=None, query=None):
        url = f"{self.cfg.url}/api/v4{path}"
        if query:
            url += "?" + urllib.parse.urlencode(query, doseq=True)
        headers = {"User-Agent": USER_AGENT, "PRIVATE-TOKEN": self.token, "Accept": "application/json"}
        body = None
        if data is not None:
            body = json.dumps(data).encode()
            headers["Content-Type"] = "application/json"
        status, payload = self.transport(method, url, headers, body)
        try:
            return status, (json.loads(payload) if payload else None)
        except ValueError:
            return status, payload.decode(errors="replace")[:500]

    def must(self, method, path, data=None, query=None, ok=(200,), kind=(dict, list)):
        status, body = self.api(method, path, data, query)
        if status not in ok or not isinstance(body, kind):
            raise RuntimeError(f"{method} {path} failed: HTTP {status} {str(body)[:300]}")
        return body

    def me(self):
        return self.must("GET", "/user", kind=dict)

    def get_project(self):
        return self.must("GET", self.project, kind=dict)

    def check_project(self):
        """The project's id, or Halt when it is not the configured, fast-forward-only project."""
        project = self.get_project()
        if project.get("path_with_namespace") != self.cfg.project_path or not isinstance(project.get("id"), int):
            raise Halt(f"project {self.cfg.project_path} reads as {project.get('path_with_namespace')}")
        if self.cfg.project_id is not None and project["id"] != self.cfg.project_id:
            raise Halt(f"project {self.cfg.project_path} is id {project['id']}, not {self.cfg.project_id}")
        if project.get("merge_method") != "ff":
            # Landing fast-forwards the target to the tested commit; a project that wants merge
            # commits or semi-linear history would get a history its own merge button never makes.
            raise Halt(f"merge method is {project.get('merge_method')}, not ff")
        return project["id"]

    def mr_ref(self, iid):
        return f"refs/merge-requests/{iid}/head"

    def car_runs(self, car):
        return [p for p in self.pipelines(car["car_mr"]) if p.get("sha") == car["head"]]

    def request_car_run(self, car):
        return self.create_pipeline(car["car_mr"])

    def cancel_car_runs(self, item):
        """Including a pipeline GitLab created after the car was dropped."""
        if item.get("car_mr"):
            for run in self.pipelines(item["car_mr"]):
                if run.get("status") not in PASSED + FAILED:
                    self.cancel_pipeline(run["id"])

    def branch_head(self, branch):
        """The branch's commit id, or None when it does not exist."""
        status, body = self.api("GET", f"{self.project}/repository/branches/{urllib.parse.quote(branch, safe='')}")
        if status == 404:
            return None
        if status != 200 or not isinstance(body, dict) or not (body.get("commit") or {}).get("id"):
            raise RuntimeError(f"branch {branch} read failed: HTTP {status} {str(body)[:200]}")
        return body["commit"]["id"]

    def assigned(self, user_id):
        """Open merge requests on the target assigned to the train, oldest first."""
        out, page = [], 1
        while True:
            rows = self.must("GET", f"{self.project}/merge_requests", kind=list, query={
                "state": "opened", "target_branch": self.cfg.target_branch, "assignee_id": user_id,
                "order_by": "created_at", "sort": "asc", "per_page": 100, "page": page})
            out.extend(rows)
            if len(rows) < 100:
                return out
            page += 1

    def mr(self, iid):
        return self.must("GET", f"{self.project}/merge_requests/{iid}", kind=dict)

    def pipelines(self, iid):
        return self.must("GET", f"{self.project}/merge_requests/{iid}/pipelines", kind=list)

    def approvals(self, iid):
        return self.must("GET", f"{self.project}/merge_requests/{iid}/approvals", kind=dict)

    def open_mrs_from(self, branch):
        return self.must("GET", f"{self.project}/merge_requests", kind=list,
                         query={"state": "opened", "source_branch": branch})

    def create_mr(self, branch, title, description):
        return self.api("POST", f"{self.project}/merge_requests", data={
            "source_branch": branch, "target_branch": self.cfg.target_branch, "title": title,
            "description": description, "remove_source_branch": False})

    def create_pipeline(self, iid):
        return self.api("POST", f"{self.project}/merge_requests/{iid}/pipelines")

    def close_mr(self, iid):
        return self.must("PUT", f"{self.project}/merge_requests/{iid}", {"state_event": "close"}, kind=dict)

    def assign(self, iid, user_ids):
        return self.must("PUT", f"{self.project}/merge_requests/{iid}", {"assignee_ids": user_ids}, kind=dict)

    def notes(self, iid):
        return self.must("GET", f"{self.project}/merge_requests/{iid}/notes", kind=list,
                         query={"sort": "desc", "order_by": "created_at", "per_page": 50})

    def note(self, iid, text):
        return self.must("POST", f"{self.project}/merge_requests/{iid}/notes", {"body": text},
                         ok=(201,), kind=dict)

    def cancel_pipeline(self, pipeline_id):
        return self.api("POST", f"{self.project}/pipelines/{pipeline_id}/cancel")

    def retry_run(self, run):
        """Rerun the failed jobs of a failed pipeline, in place: the pipeline keeps its id."""
        status, body = self.api("POST", f"{self.project}/pipelines/{run['id']}/retry")
        return status in (200, 201), body

    def delete_branch(self, branch):
        status, body = self.api("DELETE", f"{self.project}/repository/branches/{urllib.parse.quote(branch, safe='')}")
        if status not in (204, 404):
            raise RuntimeError(f"delete {branch} failed: HTTP {status} {str(body)[:200]}")


# Forgejo Actions run status (models/actions/status.go at v15.0.12) in GitLab's pipeline vocabulary.
FORGEJO_STATUS = {"success": "success", "failure": "failed", "cancelled": "canceled", "skipped": "skipped",
                  "waiting": "running", "running": "running", "blocked": "running", "unknown": "running"}


class ForgejoForge:
    """The same surface as GitLab, over Forgejo's /api/v1 (README.md, "Forgejo backend").

    Forgejo differs from GitLab in four ways the train depends on, and this class absorbs each:

    - No car merge request. Forgejo Actions run a workflow on the car branch push
      (on: push: branches: [merge-train/**]), so a car is its branch and its pipeline is that run.
    - No pipelines on merge requests and no pollable commit status from Actions. A "pipeline" here is
      the aggregate of the newest Actions run per workflow for one commit and one event: failed if any
      failed, running if any is unfinished, success when all passed (skipped runs count only when
      every run was skipped). Run level, not task level: Forgejo creates job rows lazily.
    - No push options. Nothing skips a workflow on push, so the car push is meant to start one and the
      landing's source pushes start pull_request runs on commits the train already tested and trusts.
    - A target push marks a pull request merged only on repositories with "autodetect manual merge"
      on (services/pull/merge_manual.go). The API does not report that setting at v15.0.12
      (modules/structs/repo.go has it on EditRepoOption only), so the operator asserts it with
      TRAIN_FORGEJO_AUTODETECT_MANUAL_MERGE=true; a forge that does report it is checked instead.
    """

    car_requests = False
    car_push_options = ()
    source_push_options = ()
    no_run_reason = "Forgejo started no Actions run for it (does a workflow run on push to merge-train/**?)"
    target_unrecorded = "Forgejo did not record the rebased heads of "
    PAGE = 50  # [api] MAX_RESPONSE_ITEMS default

    def __init__(self, cfg, token, transport=urllib_transport):
        self.cfg, self.token, self.transport = cfg, token, transport
        self.repo = "/repos/" + "/".join(urllib.parse.quote(p, safe="") for p in cfg.project_path.split("/"))
        self.logins = {}  # user id -> login: EditIssueOption.assignees takes logins

    def call(self, method, path, data=None, query=None):
        url = f"{self.cfg.url}/api/v1{path}"
        if query:
            url += "?" + urllib.parse.urlencode(query, doseq=True)
        headers = {"User-Agent": USER_AGENT, "Authorization": f"token {self.token}", "Accept": "application/json"}
        body = None
        if data is not None:
            body = json.dumps(data).encode()
            headers["Content-Type"] = "application/json"
        status, payload = self.transport(method, url, headers, body)
        try:
            return status, (json.loads(payload) if payload else None)
        except ValueError:
            return status, payload.decode(errors="replace")[:500]

    def need(self, method, path, data=None, query=None, ok=(200,), kind=(dict, list)):
        status, body = self.call(method, path, data, query)
        if status not in ok or not isinstance(body, kind):
            raise RuntimeError(f"{method} {path} failed: HTTP {status} {str(body)[:300]}")
        return body

    def _user(self, user):
        user = user or {}
        if isinstance(user.get("id"), int) and user.get("login"):
            self.logins[user["id"]] = user["login"]
        return {"id": user.get("id")}

    # identity and project -------------------------------------------------------------------------

    def me(self):
        user = self.need("GET", "/user", kind=dict)
        self._user(user)
        return {"id": user.get("id"), "username": user.get("login"),
                "state": "active" if user.get("active", True) and not user.get("prohibit_login") else "blocked"}

    def check_project(self):
        repo = self.need("GET", self.repo, kind=dict)
        if repo.get("full_name") != self.cfg.project_path or not isinstance(repo.get("id"), int):
            raise Halt(f"repository {self.cfg.project_path} reads as {repo.get('full_name')}")
        if self.cfg.project_id is not None and repo["id"] != self.cfg.project_id:
            raise Halt(f"repository {self.cfg.project_path} is id {repo['id']}, not {self.cfg.project_id}")
        if not repo.get("has_pull_requests"):
            raise Halt("pull requests are disabled on the repository")
        if "autodetect_manual_merge" in repo:
            if repo["autodetect_manual_merge"] is not True:
                raise Halt("autodetect manual merge is off: a target push would land requests without "
                           "marking them merged")
        elif not self.cfg.autodetect_asserted:
            raise Halt("Forgejo does not report autodetect_manual_merge; enable it on the repository, then "
                       "set TRAIN_FORGEJO_AUTODETECT_MANUAL_MERGE=true")
        return repo["id"]

    # branches ---------------------------------------------------------------------------------------

    def _branch(self, branch):
        return f"{self.repo}/branches/{urllib.parse.quote(branch, safe='/')}"

    def branch_head(self, branch):
        status, body = self.call("GET", self._branch(branch))
        if status == 404:
            return None
        if status != 200 or not isinstance(body, dict) or not (body.get("commit") or {}).get("id"):
            raise RuntimeError(f"branch {branch} read failed: HTTP {status} {str(body)[:200]}")
        return body["commit"]["id"]

    def delete_branch(self, branch):
        # Forgejo 15.0.12 answers 500, not 404, for a DELETE of a branch that does
        # not exist, so a gone branch looks like a permanent failure and cleanup
        # spins on it. The read is the reliable answer: a 404 means already deleted.
        if self.branch_head(branch) is None:
            return
        status, body = self.call("DELETE", self._branch(branch))
        if status not in (204, 404):
            raise RuntimeError(f"delete {branch} failed: HTTP {status} {str(body)[:200]}")

    # pull requests, in GitLab's shape ---------------------------------------------------------------

    def public(self, pr):
        head, base = pr.get("head") or {}, pr.get("base") or {}
        state = "merged" if pr.get("merged") else ("opened" if pr.get("state") == "open" else "closed")
        return {"iid": pr.get("number"), "sha": head.get("sha"), "state": state,
                "source_branch": head.get("ref"), "target_branch": base.get("ref"),
                "source_project_id": (head.get("repo") or {}).get("id"), "draft": bool(pr.get("draft")),
                "author": self._user(pr.get("user")), "title": pr.get("title"),
                "assignees": [self._user(a) for a in pr.get("assignees") or []]}

    def assigned(self, user_id):
        """Open pull requests on the target assigned to the train, oldest first. The list endpoint has
        no assignee or base filter (routers/api/v1/repo/pull.go ListPullRequests), so both are applied
        here."""
        out, page = [], 1
        while True:
            rows = self.need("GET", f"{self.repo}/pulls", kind=list,
                             query={"state": "open", "sort": "oldest", "page": page, "limit": self.PAGE})
            for pr in rows:
                mr = self.public(pr)
                if mr["target_branch"] == self.cfg.target_branch and \
                        user_id in {a["id"] for a in mr["assignees"]}:
                    out.append(mr)
            if len(rows) < self.PAGE:
                return out
            page += 1

    def mr(self, iid):
        return self.public(self.need("GET", f"{self.repo}/pulls/{iid}", kind=dict))

    def mr_ref(self, iid):
        return f"refs/pull/{iid}/head"

    def approvals(self, iid):
        """GitLab's shape: approved_by lists users whose latest official review approves the current head."""
        latest = {}
        for review in sorted(self.need("GET", f"{self.repo}/pulls/{iid}/reviews", kind=list),
                             key=lambda r: r.get("id", 0)):
            user = (review.get("user") or {}).get("id")
            if isinstance(user, int) and review.get("state") in ("APPROVED", "REQUEST_CHANGES"):
                latest[user] = review
        return {"approved_by": [{"user": {"id": u}} for u, r in latest.items()
                                if r.get("state") == "APPROVED" and not r.get("stale") and not r.get("dismissed")]}

    def assign(self, iid, user_ids):
        logins = [self.logins[i] for i in user_ids if i in self.logins]
        return self.need("PATCH", f"{self.repo}/issues/{iid}", {"assignees": logins}, ok=(201,), kind=dict)

    def notes(self, iid):
        return [{"id": c.get("id"), "body": c.get("body"), "author": self._user(c.get("user"))}
                for c in self.need("GET", f"{self.repo}/issues/{iid}/comments", kind=list)]

    def note(self, iid, text):
        return self.need("POST", f"{self.repo}/issues/{iid}/comments", {"body": text}, ok=(201,), kind=dict)

    # Actions runs as pipelines ----------------------------------------------------------------------

    def runs(self, **query):
        out, page = [], 1
        while True:
            body = self.need("GET", f"{self.repo}/actions/runs", kind=dict,
                             query={**query, "page": page, "limit": self.PAGE})
            rows = body.get("workflow_runs") or []
            out.extend(rows)
            if len(rows) < self.PAGE:
                return out
            page += 1

    @staticmethod
    def aggregate(runs):
        """One synthetic pipeline per commit: newest run per workflow, folded into one status."""
        by_sha = {}
        for run in runs:
            if not isinstance(run.get("id"), int) or not run.get("commit_sha"):
                continue
            newest = by_sha.setdefault(run["commit_sha"], {})
            key = run.get("workflow_id") or ""
            if key not in newest or run["id"] > newest[key]["id"]:
                newest[key] = run
        out = []
        for sha, newest in by_sha.items():
            statuses = [FORGEJO_STATUS.get(r.get("status"), "running") for r in newest.values()]
            counted = [s for s in statuses if s != "skipped"]
            if not counted:
                status = "skipped"
            elif any(s in ("failed", "canceled") for s in counted):
                status = "failed" if "failed" in counted else "canceled"
            elif any(s == "running" for s in counted):
                status = "running"
            else:
                status = "success"
            out.append({"id": max(r["id"] for r in newest.values()), "sha": sha, "status": status,
                        "runs": sorted(r["id"] for r in newest.values())})
        return sorted(out, key=lambda p: -p["id"])

    def pipelines(self, iid):
        """The request's own pipelines: the runs Forgejo records on refs/pull/<n>/head, which only pull
        request events produce (services/actions/notifier_helper.go: pull_request on open and
        pull_request_sync on push; pull_request_target runs on the base branch and is not read)."""
        return self.aggregate(self.runs(ref=self.mr_ref(iid)))

    def car_runs(self, car):
        return self.aggregate(self.runs(event="push", ref=f"refs/heads/{car['branch']}", head_sha=car["head"]))

    def request_car_run(self, car):
        # Forgejo has no "run the workflows for this ref" call; a missing run fails the car later.
        return None, "Forgejo cannot be asked to start a push run"

    # No rerun API (see retry_run): the controller re-triggers a failed run with an empty commit.
    api_retry = False

    def retry_run(self, run):
        # Forgejo 15 has no rerun API (routers/api/v1/api.go, /actions/runs is GET only).
        return False, "Forgejo cannot be asked to rerun a run"

    def cancel_car_runs(self, item):
        # Forgejo 15 has no run-cancel API (routers/api/v1/api.go, /actions/runs is GET only): a dropped
        # car's run finishes on its own and is ignored, since nothing reads a dropped car again.
        return None


class Git:
    """One partial clone of the project, used to rebase and to push exact commits.

    Credentials go through GIT_CONFIG_* environment entries, never argv or .git/config. Pushes name
    the expected old value of every ref they move (--force-with-lease=<ref>:<sha>), so a branch that
    moved since it was read is refused rather than overwritten.
    """

    def __init__(self, cfg, token=None, runner=subprocess.run):
        self.cfg, self.dir, self.runner = cfg, cfg.workdir, runner
        # The author as well as the committer: the retrigger's empty commit is the only new commit the
        # train creates, and the pod has no git identity of its own to fall back on.
        self.env = dict(os.environ, GIT_TERMINAL_PROMPT="0", GIT_COMMITTER_NAME=cfg.train_user,
                        GIT_COMMITTER_EMAIL=cfg.committer_email, GIT_AUTHOR_NAME=cfg.train_user,
                        GIT_AUTHOR_EMAIL=cfg.committer_email, GIT_CONFIG_NOSYSTEM="1",
                        HOME=os.path.dirname(cfg.workdir.rstrip("/")) or "/tmp")
        entries = [("commit.gpgSign", "false"), ("advice.detachedHead", "false"),
                   ("rebase.autoSquash", "false"), ("rebase.updateRefs", "false")]
        if token:
            basic = base64.b64encode(f"{cfg.train_user}:{token}".encode()).decode()
            entries.append(("http.extraHeader", f"Authorization: Basic {basic}"))
        self.env["GIT_CONFIG_COUNT"] = str(len(entries))
        for i, (key, value) in enumerate(entries):
            self.env[f"GIT_CONFIG_KEY_{i}"], self.env[f"GIT_CONFIG_VALUE_{i}"] = key, value

    def run(self, *args, check=True):
        r = self.runner(["git", "-C", self.dir, *args], env=self.env, capture_output=True, text=True, timeout=600)
        if check and r.returncode != 0:
            raise RuntimeError(f"git {args[0]} failed: {(r.stderr or r.stdout).strip()[:400]}")
        return r

    def ensure(self):
        if not os.path.isdir(os.path.join(self.dir, ".git")):
            shutil.rmtree(self.dir, ignore_errors=True)
            os.makedirs(os.path.dirname(self.dir.rstrip("/")) or ".", exist_ok=True)
            r = self.runner(["git", "clone", "--filter=blob:none", "--no-checkout", "--quiet", self.cfg.git_url,
                             self.dir], env=self.env, capture_output=True, text=True, timeout=1800)
            if r.returncode != 0:
                shutil.rmtree(self.dir, ignore_errors=True)
                raise RuntimeError(f"git clone failed: {r.stderr.strip()[:400]}")
        # A crash mid-rebase leaves one in progress; nothing in this clone is worth keeping.
        if os.path.isdir(os.path.join(self.dir, ".git", "rebase-merge")) or \
                os.path.isdir(os.path.join(self.dir, ".git", "rebase-apply")):
            self.run("rebase", "--abort", check=False)

    def fetch(self, *refspecs):
        self.run("fetch", "--quiet", "--no-tags", "origin", *refspecs)

    def rev(self, ref):
        r = self.run("rev-parse", "--verify", "--quiet", ref + "^{commit}", check=False)
        return r.stdout.strip() if r.returncode == 0 else None

    def merge_base(self, a, b):
        r = self.run("merge-base", a, b, check=False)
        return r.stdout.strip() if r.returncode == 0 else None

    def is_ancestor(self, a, b):
        return self.run("merge-base", "--is-ancestor", a, b, check=False).returncode == 0

    def rebase(self, head, onto, upstream):
        """head's commits after upstream, replayed onto onto. Returns the new head, or None on conflict.

        A head already descending from onto is returned unchanged, so a merge request already rebased
        on the target keeps its commit ids."""
        if self.is_ancestor(onto, head):
            return head
        self.run("checkout", "--quiet", "--detach", "--force", head)
        r = self.run("rebase", "--quiet", "--onto", onto, upstream, check=False)
        if r.returncode != 0:
            self.run("rebase", "--abort", check=False)
            return None
        return self.rev("HEAD")

    def push(self, src, ref, expect, options=()):
        """Move ref to src only if it is at expect ('' = must not exist). (ok, message)."""
        args = ["push", "--porcelain", f"--force-with-lease={ref}:{expect}"]
        for option in options:
            args += ["-o", option]
        r = self.run(*args, "origin", f"{src}:{ref}", check=False)
        return r.returncode == 0, (r.stderr + r.stdout).strip()[:600]


class ConfigMapStore:
    """Train state in one ConfigMap, replaced only at the resourceVersion it was read at.

    A conflicting write (409) means a second controller or a hand edit; the tick then acts on nothing.
    """

    def __init__(self, namespace, name, transport=urllib_transport, api="https://kubernetes.default.svc",
                 token_file="/var/run/secrets/kubernetes.io/serviceaccount/token",
                 ca_file="/var/run/secrets/kubernetes.io/serviceaccount/ca.crt"):
        self.path = f"/api/v1/namespaces/{namespace}/configmaps"
        self.namespace, self.name, self.transport, self.api = namespace, name, transport, api.rstrip("/")
        self.token_file, self.ca_file = token_file, ca_file

    def _call(self, method, path, body=None):
        token = open(self.token_file).read().strip() if self.token_file else ""
        headers = {"Authorization": f"Bearer {token}", "Accept": "application/json",
                   "Content-Type": "application/json", "User-Agent": USER_AGENT}
        kwargs = {}
        if self.transport is urllib_transport and self.ca_file:
            kwargs["context"] = ssl.create_default_context(cafile=self.ca_file)
        status, payload = self.transport(method, self.api + path, headers,
                                         json.dumps(body).encode() if body is not None else None, **kwargs)
        return status, (json.loads(payload) if payload else None)

    def load(self):
        status, cm = self._call("GET", f"{self.path}/{self.name}")
        if status == 404:
            return empty_state(), None
        if status != 200:
            raise RuntimeError(f"state read failed: HTTP {status}")
        raw = (cm.get("data") or {}).get(STATE_KEY)
        state = json.loads(raw) if raw else empty_state()
        if state.get("version") != STATE_VERSION:
            raise Halt(f"state version {state.get('version')} is not {STATE_VERSION}")
        return state, cm["metadata"]["resourceVersion"]

    def save(self, state, version):
        body = {"apiVersion": "v1", "kind": "ConfigMap",
                "metadata": {"name": self.name, "namespace": self.namespace},
                "data": {STATE_KEY: json.dumps(state, sort_keys=True, indent=1)}}
        if version is None:
            status, cm = self._call("POST", self.path, body)
        else:
            body["metadata"]["resourceVersion"] = version
            status, cm = self._call("PUT", f"{self.path}/{self.name}", body)
        if status == 409:
            raise StoreConflict("train state changed underneath this controller")
        if status not in (200, 201):
            raise RuntimeError(f"state write failed: HTTP {status}")
        return cm["metadata"]["resourceVersion"]


class FileStore:
    """Train state in one JSON file on a volume, for running QuQu outside Kubernetes.

    The ConfigMap's compare-and-swap becomes a version field under an flock: a second
    writer on the same host raises StoreConflict exactly like a 409 does, and a write
    goes to a temporary file and os.replace over the real one, so a crash mid-write
    leaves the previous state intact. One host, one writer: this is docker state, not
    a distributed one; two hosts need the ConfigMap store or something that arbitrates.
    """

    def __init__(self, path):
        self.path = path

    def _doc(self):
        try:
            with open(self.path) as h:
                return json.load(h)
        except FileNotFoundError:
            return None

    def load(self):
        doc = self._doc()
        if doc is None:
            return empty_state(), None
        state = doc.get("state") or empty_state()
        if state.get("version") != STATE_VERSION:
            raise Halt(f"state version {state.get('version')} is not {STATE_VERSION}")
        return state, doc.get("version")

    def save(self, state, version):
        with open(self.path + ".lock", "a+") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            doc = self._doc()
            current = doc.get("version") if doc else None
            if current != version:
                raise StoreConflict("train state changed underneath this controller")
            new = 1 if current is None else current + 1
            tmp = self.path + ".tmp"
            with open(tmp, "w") as h:
                json.dump({"version": new, "state": state}, h, sort_keys=True, indent=1)
                h.flush()
                os.fsync(h.fileno())
            os.replace(tmp, self.path)
            return new


def store_from_env(env):
    """The state backend: the Kubernetes ConfigMap by default, one file for docker."""
    backend = env.get("TRAIN_STATE_BACKEND", "k8s")
    if backend == "k8s":
        return ConfigMapStore(env["TRAIN_STATE_NAMESPACE"],
                              env.get("TRAIN_STATE_CONFIGMAP", "ququ-state"),
                              api=env.get("TRAIN_KUBE_API", "https://kubernetes.default.svc"))
    if backend == "file":
        return FileStore(env["TRAIN_STATE_FILE"])
    raise Halt(f"unknown TRAIN_STATE_BACKEND {backend}")


def empty_state():
    return {"version": STATE_VERSION, "seq": 0, "queue": [], "cars": [], "landing": None, "cleanup": [],
            "stopped": {}, "history": [], "halted": None, "landing_failures": 0, "retry_landing_at": 0}


def short(sha):
    return (sha or "?")[:12]


class Controller:
    def __init__(self, cfg, gitlab, git, store, now=time.time, log=None):
        self.cfg, self.gl, self.git, self.store, self.now = cfg, gitlab, git, store, now
        self.log = log or emit
        self.state, self.version, self.me, self.project_id = None, None, None, None

    # state ------------------------------------------------------------------------------------

    def commit(self):
        self.version = self.store.save(self.state, self.version)

    def record(self, iid, outcome, **extra):
        self.state["history"].append({"mr": iid, "outcome": outcome, "at": int(self.now()), **extra})
        del self.state["history"][:-HISTORY_LIMIT]
        self.log(event=outcome, mr=iid, **extra)

    @property
    def cars(self):
        return self.state["cars"]

    # tick -------------------------------------------------------------------------------------

    def tick(self):
        """One reconcile pass. Returns a short word for tests and logs."""
        self.state, self.version = self.store.load()
        try:
            self.preflight()
        except Halt as reason:
            # Logged when the reason changes; while it holds, the heartbeat tick says so.
            if self.state.get("halted") != str(reason):
                self.state["halted"] = str(reason)
                self.commit()
                self.log(event="halted", reason=str(reason))
            return "halted"
        if self.state.get("halted"):
            self.log(event="unhalted", reason=self.state["halted"])
            self.state["halted"] = None
            self.commit()
        self.cleanup()
        if self.state["landing"]:
            return self.land()
        target = self.gl.branch_head(self.cfg.target_branch)
        if target is None:
            raise RuntimeError(f"target branch {self.cfg.target_branch} does not exist")
        assigned = self.intake()
        self.reconcile(target, assigned)
        verdict = self.evaluate(target)
        if verdict:
            return verdict
        built = self.build(target, assigned)
        if self.cars:
            return "testing"
        return "built" if built else ("waiting" if self.state["queue"] else "idle")

    def preflight(self):
        me = self.gl.me()
        if me.get("username") != self.cfg.train_user or not isinstance(me.get("id"), int) or \
                me.get("state", "active") != "active":
            raise Halt(f"the token is not the active {self.cfg.train_user} account")
        self.me = me["id"]
        self.project_id = self.gl.check_project()

    # intake -----------------------------------------------------------------------------------

    def intake(self):
        """Read the assigned merge requests; enqueue new ones and drop withdrawn waiting ones."""
        assigned = {}
        for mr in self.gl.assigned(self.me):
            if isinstance(mr.get("iid"), int) and mr.get("state") == "opened" and \
                    mr.get("target_branch") == self.cfg.target_branch:
                assigned.setdefault(mr["iid"], mr)
        changed = False
        held = {c["iid"] for c in self.cars} | {e["iid"] for e in self.state["queue"]}
        for iid, mr in assigned.items():
            if iid in held:
                continue
            stopped = self.state["stopped"].get(str(iid))
            if stopped:
                if mr.get("sha") == stopped["head"] and not stopped.get("released"):
                    # Our own hand-back has not happened yet: finish it, do not requeue.
                    self.release(iid, stopped)
                    continue
                # A new head, or a person assigned the train again after it let go: a new request.
                del self.state["stopped"][str(iid)]
            self.enqueue(iid)
            changed = True
        for key, stopped in self.state["stopped"].items():
            if not stopped.get("released") and int(key) not in assigned:
                stopped["released"] = changed = True
        for entry in list(self.state["queue"]):
            if entry["iid"] not in assigned:
                self.state["queue"].remove(entry)
                self.record(entry["iid"], "withdrawn", reason="no longer assigned to the train")
                changed = True
        if changed:
            self.commit()
        return assigned

    def enqueue(self, iid):
        self.state["seq"] += 1
        self.state["queue"].append({"iid": iid, "seq": self.state["seq"], "enqueued_at": int(self.now()),
                                    "trusted": [], "blocked_on": None})
        self.log(event="enqueued", mr=iid, seq=self.state["seq"])

    # reconcile --------------------------------------------------------------------------------

    def reconcile(self, target, assigned):
        """The train must still be a chain on the current target, of unchanged merge requests."""
        if self.cars and self.cars[0]["base"] != target:
            self.discard(0, f"the target branch moved outside the train, to {short(target)}")
            return
        for i, car in enumerate(self.cars):
            mr = assigned.get(car["iid"])
            if mr is None:
                self.record(car["iid"], "withdrawn", reason="no longer assigned to the train")
                self.discard(i, f"!{car['iid']} left the train", requeue_self=False)
                return
            if mr.get("sha") not in (car["mr_head"], car["head"]):
                self.discard(i, f"!{car['iid']} was pushed to ({short(mr.get('sha'))})")
                return
            if mr.get("draft"):
                self.discard(i, f"!{car['iid']} was marked draft", requeue_self=False)
                self.stop(car["entry"], mr.get("sha"), "it was marked draft")
                return

    def discard(self, index, reason, requeue_self=True):
        """Drop cars[index:]. Their merge requests go back to the front of the queue in train order."""
        dropped = self.cars[index:]
        del self.cars[index:]
        back = [c["entry"] for c in (dropped if requeue_self else dropped[1:])]
        for entry in back:
            entry["blocked_on"] = None
        self.state["queue"][:0] = back
        for car in dropped:
            self.state["cleanup"].append({"branch": car["branch"], "car_mr": car["car_mr"], "close": True,
                                          "since": int(self.now())})
        self.log(event="discarded", reason=reason, cars=[c["seq"] for c in dropped],
                 mrs=[c["iid"] for c in dropped])
        self.commit()

    # pipelines --------------------------------------------------------------------------------

    def evaluate(self, target):
        """Read every car's pipeline; blame the first failure whose cars ahead all passed; land the
        leading passed cars."""
        for car in list(self.cars):
            if car not in self.cars:
                continue  # dropped by an earlier car's step this tick
            if car["status"] == "building":
                self.open_car(car)
            elif car["status"] == "testing":
                self.read_car(car)
        for i, car in enumerate(self.cars):
            if car["status"] == "passed":
                continue
            if car["status"] == "failed":
                reason = car["failure"]
                self.discard(i, f"car {car['seq']} failed: {reason}", requeue_self=False)
                self.stop(car["entry"], car["mr_head"], f"its train car failed: {reason}",
                          detail=f"Car {'!' + str(car['car_mr']) if car['car_mr'] else car['branch']} "
                                 f"tested {short(car['head'])}, the target "
                                 f"{short(target)} plus this merge request and the ones ahead of it, "
                                 "which had all passed.")
                return "stopped"
            break
        prefix = []
        for car in self.cars:
            if car["status"] != "passed":
                break
            prefix.append(car)
        if prefix and self.now() >= self.state.get("retry_landing_at", 0):
            return self.start_landing(prefix, target)
        return None

    def read_car(self, car):
        runs = self.gl.car_runs(car)
        now = int(self.now())
        if not runs:
            if not car["pipeline_requested"] and now - car["opened_at"] > self.cfg.pipeline_appear:
                car["pipeline_requested"] = True
                self.commit()
                status, body = self.gl.request_car_run(car)
                self.log(event="pipeline-requested", car=car["seq"], status=status, body=str(body)[:200])
            elif car["pipeline_requested"] and now - car["opened_at"] > 2 * self.cfg.pipeline_appear:
                self.fail_car(car, self.gl.no_run_reason)
            return
        run = max(runs, key=lambda p: p.get("id", 0))
        if car["pipeline"] != run["id"]:
            car["pipeline"] = run["id"]
            self.commit()
        if run.get("status") in PASSED:
            car["status"] = "passed"
            self.commit()
            self.log(event="car-passed", car=car["seq"], mr=car["iid"], pipeline=run["id"], head=car["head"])
        elif run.get("status") == "failed" and not car.get("retried"):
            car["retried"], car["retried_at"] = run["id"], now
            self.commit()
            ok, body = self.gl.retry_run(run)
            self.log(event="car-retried", car=car["seq"], mr=car["iid"], pipeline=run["id"], ok=ok,
                     body=None if ok else str(body)[:200])
            if ok:
                pass  # the forge is rerunning it; the next read sees the new status
            elif not self.gl.api_retry and not car.get("retriggered"):
                # The forge cannot rerun a run: one empty commit re-triggers the car on a new head.
                car["retriggered"] = True
                new = self.retrigger_push(car["branch"], car["head"])
                if new is None:
                    self.fail_car(car, f"pipeline {run['id']} failed and the retrigger push was refused")
                else:
                    car["head"], car["pipeline"], car["opened_at"] = new, None, now
                    self.commit()
                    self.log(event="car-retriggered", car=car["seq"], mr=car["iid"], head=new)
            else:
                self.fail_car(car, f"pipeline {run['id']} failed")
        elif run.get("status") in FAILED:
            self.fail_car(car, f"pipeline {run['id']} {run['status']}"
                          + (" after one retry" if car.get("retried") == run["id"] else ""))
        elif now - car.get("retried_at", car["opened_at"]) > self.cfg.ci_timeout:
            self.fail_car(car, f"pipeline {run['id']} did not finish in {self.cfg.ci_timeout // 60} minutes")

    def fail_car(self, car, reason):
        car["status"], car["failure"] = "failed", reason
        self.commit()
        self.log(event="car-failed", car=car["seq"], mr=car["iid"], reason=reason)

    def retrigger_push(self, branch, expect):
        """One empty commit on top of expect, pushed to branch under a lease, so a forge with no rerun
        API still gets a fresh run of the same code. Returns the new head, or None if the branch moved
        or the push was refused."""
        self.git.ensure()
        self.git.fetch(f"+refs/heads/{branch}:refs/train/retrigger")
        if self.git.rev("refs/train/retrigger") != expect:
            return None
        self.git.run("checkout", "--quiet", "--detach", "--force", "refs/train/retrigger")
        self.git.run("commit", "--quiet", "--allow-empty",
                     "-m", f"merge-train: retrigger {branch} after a failed pipeline")
        new = self.git.rev("HEAD")
        ok, _ = self.git.push(new, f"refs/heads/{branch}", expect)
        return new if ok else None

    # building ---------------------------------------------------------------------------------

    def build(self, target, assigned):
        """Fill the train up to its depth from the queue, in queue order, skipping requests not ready."""
        built = False
        for entry in list(self.state["queue"]):
            if len(self.cars) >= self.cfg.depth:
                break
            mr = assigned.get(entry["iid"])
            if mr is None or not self.ready(entry, mr):
                continue
            base = self.cars[-1]["head"] if self.cars else target
            # A block means "conflicts with the cars ahead; wait until they land". Once the base is the
            # target itself there is nothing ahead to wait for, even when the target is the very commit
            # it was blocked on (the cars landed): retry, which stops it if it conflicts with the target.
            if entry.get("blocked_on") == base and base != target:
                continue
            if self.add_car(entry, mr, base, target):
                built = True
        return built

    def ready(self, entry, mr):
        """Cheap checks before a request may enter the train. False means wait; a stop returns False."""
        sha = mr.get("sha")
        if mr.get("source_project_id") != self.project_id:
            self.stop(entry, sha, "merge requests from forks are not trained")
            return False
        if mr.get("draft"):
            self.stop(entry, sha, "it is a draft")
            return False
        if self.cfg.required_approvals:
            approved = len(self.gl.approvals(entry["iid"]).get("approved_by") or [])
            if approved < self.cfg.required_approvals:
                return False  # stays queued rather than entering the train
        if sha in entry["trusted"]:
            return True
        if entry.get("retriggered") and sha == entry["retried"] and \
                self.now() - entry.get("retriggered_at", 0) < 2 * self.cfg.ci_timeout:
            # The retrigger push landed but Forgejo has not recorded the new head yet (its pull
            # checker lags). Stopping on the old head's failed run now would undo the retrigger:
            # wait for the recording, bounded so a lost push still stops.
            return False
        runs = [p for p in self.gl.pipelines(entry["iid"]) if p.get("sha") == sha]
        if not runs:
            return False
        run = max(runs, key=lambda p: p.get("id", 0))
        if run.get("status") in PASSED:
            return True
        if run.get("status") == "failed" and entry.get("retried") != sha:
            entry["retried"] = sha
            self.commit()
            ok, body = self.gl.retry_run(run)
            self.log(event="own-retried", mr=entry["iid"], pipeline=run["id"], ok=ok,
                     body=None if ok else str(body)[:200])
            if ok:
                return False
            if not self.gl.api_retry and not entry.get("retriggered"):
                # The forge cannot rerun a run: one empty commit re-triggers it on a new head.
                new = self.retrigger_push(mr["source_branch"], sha)
                if new is None:
                    self.log(event="own-retriggered", mr=entry["iid"], head="refused")
                else:
                    entry["retriggered"], entry["retriggered_at"] = True, int(self.now())
                    self.commit()
                    self.log(event="own-retriggered", mr=entry["iid"], head=new)
                    return False
        if run.get("status") in FAILED:
            self.stop(entry, sha, f"its own pipeline {run['id']} is {run['status']}"
                      + (" after one retry" if entry.get("retried") == sha else ""))
        return False

    def add_car(self, entry, mr, base, target):
        iid, head = entry["iid"], mr["sha"]
        self.git.ensure()
        self.git.fetch(f"+refs/heads/{self.cfg.target_branch}:refs/train/target",
                       f"+{self.gl.mr_ref(iid)}:refs/train/mr",
                       f"+refs/heads/{CAR_PREFIX}/*:refs/train/cars/*")
        if self.git.rev("refs/train/target") != target or self.git.rev("refs/train/mr") != head:
            return False  # GitLab moved between the API read and the fetch: next tick
        if self.git.rev(base) is None:
            raise RuntimeError(f"car base {short(base)} is not fetchable")
        upstream = self.git.merge_base(target, head)
        if upstream is None:
            self.stop(entry, head, f"it shares no history with {self.cfg.target_branch}")
            return False
        new = self.git.rebase(head, base, upstream)
        if new is None:
            if base == target:
                self.stop(entry, head, f"it conflicts with {self.cfg.target_branch} ({short(target)}); "
                                       "rebase it and assign the train again")
            else:
                entry["blocked_on"] = base
                self.commit()
                self.log(event="blocked", mr=iid, on=base,
                         reason="conflicts with the merge requests ahead of it; waits until they land")
            return False
        if new == base:
            self.stop(entry, head, f"its changes are already in {self.cfg.target_branch}")
            return False
        self.state["seq"] += 1
        seq = self.state["seq"]
        car = {"seq": seq, "iid": iid, "entry": entry, "mr_head": head, "base": base, "head": new,
               "branch": f"{CAR_PREFIX}/{self.cfg.target_branch}/{seq}", "car_mr": None, "pipeline": None,
               "status": "building", "failure": None, "built_at": int(self.now()), "opened_at": None,
               "pipeline_requested": False, "pushed": False,
               "members": [c["iid"] for c in self.cars] + [iid]}
        self.state["queue"].remove(entry)
        entry["trusted"] = sorted(set(entry["trusted"]) | {new})
        self.cars.append(car)
        self.commit()
        self.log(event="car-built", car=seq, mr=iid, base=base, head=new, members=car["members"])
        self.open_car(car)
        return True

    def open_car(self, car):
        """Push the car branch and open its merge request. Idempotent: each step checks GitLab first."""
        if not self.gl.car_requests:
            return self.push_car(car)
        existing = self.gl.open_mrs_from(car["branch"])
        if existing:
            car["car_mr"], car["status"], car["opened_at"] = existing[0]["iid"], "testing", int(self.now())
            self.commit()
            return
        current = self.gl.branch_head(car["branch"])
        if current is None:
            self.git.ensure()
            if self.git.rev(car["head"]) is None:
                # Built, then the pod restarted before the push: the commit is gone. Not the request's
                # fault, so the car is rebuilt rather than failed.
                self.discard(self.cars.index(car), f"car {car['seq']}'s commit was lost before it was pushed")
                return
            # ci.skip: the branch's own push pipeline is not wanted, only the merge request's.
            ok, message = self.git.push(car["head"], f"refs/heads/{car['branch']}", "",
                                        options=self.gl.car_push_options)
            if not ok:
                self.log(event="car-push-failed", car=car["seq"], message=message)
                return
        elif current != car["head"]:
            self.discard(self.cars.index(car), f"car branch {car['branch']} holds {short(current)}, "
                                               f"not {short(car['head'])}")
            return
        status, body = self.gl.create_mr(car["branch"], self.car_title(car), self.car_description(car))
        if status == 201 and isinstance(body, dict) and isinstance(body.get("iid"), int):
            car["car_mr"], car["status"], car["opened_at"] = body["iid"], "testing", int(self.now())
            self.commit()
            self.log(event="car-opened", car=car["seq"], car_mr=body["iid"])
        else:
            # GitLab can refuse a merge request for a branch it has not finished recording; retried
            # next tick; an earlier standalone wait script hit the same race.
            self.log(event="car-open-failed", car=car["seq"], status=status, body=str(body)[:200])

    def push_car(self, car):
        """A forge without car requests (Forgejo): the car is its branch, and the workflow its push
        triggers (on: push: branches: [merge-train/**]) is the car's pipeline. Idempotent."""
        current = self.gl.branch_head(car["branch"])
        if current is None:
            self.git.ensure()
            if self.git.rev(car["head"]) is None:
                self.discard(self.cars.index(car), f"car {car['seq']}'s commit was lost before it was pushed")
                return
            ok, message = self.git.push(car["head"], f"refs/heads/{car['branch']}", "",
                                        options=self.gl.car_push_options)
            if not ok:
                self.log(event="car-push-failed", car=car["seq"], message=message)
                return
        elif current != car["head"]:
            self.discard(self.cars.index(car), f"car branch {car['branch']} holds {short(current)}, "
                                               f"not {short(car['head'])}")
            return
        car["status"], car["opened_at"] = "testing", int(self.now())
        self.commit()
        self.log(event="car-opened", car=car["seq"], car_mr=car["branch"])

    def car_title(self, car):
        return f"Merge train car {car['seq']}: " + " ".join(f"!{i}" for i in car["members"])

    def car_description(self, car):
        return (f"Speculative merge train car for `{self.cfg.target_branch}`, opened by the train controller "
                "Do not merge, edit or assign it.\n\n"
                f"Tests `{car['head']}`: `{car['base']}` plus !{car['iid']} rebased onto it. Members in "
                "landing order: " + ", ".join(f"!{i}" for i in car["members"]) + ".")

    # landing ----------------------------------------------------------------------------------

    def start_landing(self, prefix, target):
        self.state["landing"] = {"seqs": [c["seq"] for c in prefix], "old": target, "new": prefix[-1]["head"],
                                 "phase": "sources", "since": int(self.now()), "main_pushes": 0}
        self.commit()
        self.log(event="landing", cars=self.state["landing"]["seqs"], old=target, new=prefix[-1]["head"])
        return self.land()

    def landing_cars(self):
        seqs = self.state["landing"]["seqs"]
        cars = [c for c in self.cars if c["seq"] in seqs]
        if [c["seq"] for c in cars] != seqs or self.cars[:len(cars)] != cars:
            raise RuntimeError("landing names cars that are not the head of the train")
        return cars

    def land(self):
        landing = self.state["landing"]
        cars = self.landing_cars()
        if landing["phase"] == "sources":
            for car in cars:
                mr = self.gl.mr(car["iid"])
                if mr.get("state") != "opened" or self.me not in {a.get("id") for a in mr.get("assignees") or []}:
                    return self.abort_landing(f"!{car['iid']} is no longer open and assigned")
                if mr.get("sha") == car["head"]:
                    continue
                source = self.gl.branch_head(mr["source_branch"])
                if source == car["head"]:
                    continue
                if source != car["mr_head"]:
                    return self.abort_landing(f"!{car['iid']} was pushed to during landing")
                self.git.ensure()
                self.git.fetch(f"+refs/heads/{CAR_PREFIX}/*:refs/train/cars/*")
                ok, message = self.git.push(car["head"], f"refs/heads/{mr['source_branch']}", car["mr_head"],
                                            options=self.gl.source_push_options)
                if not ok:
                    return self.abort_landing(f"pushing !{car['iid']}'s rebased head failed: {message}")
            landing["phase"], landing["since"] = "sync", int(self.now())
            self.commit()
        if landing["phase"] == "sync":
            # GitLab marks a request merged only if the target push contains the head it has recorded
            # for it, so the target is pushed only once every request shows its rebased head.
            lagging = [c["iid"] for c in cars if self.gl.mr(c["iid"]).get("sha") != c["head"]]
            if lagging:
                if self.now() - landing["since"] > self.cfg.sync_timeout:
                    return self.abort_landing(self.gl.target_unrecorded
                                              + ", ".join(f"!{i}" for i in lagging))
                return "landing"
            landing["phase"] = "target"
            self.commit()
        if landing["phase"] == "target":
            current = self.gl.branch_head(self.cfg.target_branch)
            if current == landing["old"]:
                if landing["main_pushes"] >= 3:
                    return self.abort_landing(f"{landing['main_pushes']} pushes of {self.cfg.target_branch} "
                                              "did not move it")
                landing["main_pushes"] += 1
                self.commit()
                # A pod that restarted after the source pushes has no clone: the commit to push is on
                # the car branch on the server, so clone and fetch it first.
                self.git.ensure()
                self.git.fetch(f"+refs/heads/{CAR_PREFIX}/*:refs/train/cars/*")
                ok, message = self.git.push(landing["new"], f"refs/heads/{self.cfg.target_branch}", landing["old"])
                self.log(event="target-push", ok=ok, message=message, new=landing["new"])
                current = self.gl.branch_head(self.cfg.target_branch)
                if current == landing["old"]:
                    return "landing"
            if current != landing["new"]:
                return self.abort_landing(f"{self.cfg.target_branch} moved to {short(current)} during landing")
            landing["phase"], landing["since"] = "merged", int(self.now())
            self.commit()
        if landing["phase"] == "merged":
            states = {c["iid"]: self.gl.mr(c["iid"]).get("state") for c in cars}
            if any(s != "merged" for s in states.values()) and self.now() - landing["since"] <= self.cfg.sync_timeout:
                return "landing"
            for car in cars:
                outcome = "merged" if states[car["iid"]] == "merged" else "landed-unmarked"
                self.record(car["iid"], outcome, head=car["head"], car=car["seq"], car_mr=car["car_mr"],
                            pipeline=car["pipeline"], target=landing["new"])
                self.state["cleanup"].append({"branch": car["branch"], "car_mr": car["car_mr"], "close": False,
                                              "since": int(self.now())})
            del self.cars[:len(cars)]
            self.state["landing"] = None
            self.state["landing_failures"], self.state["retry_landing_at"] = 0, 0
            self.commit()
            return "merged"
        raise RuntimeError(f"unknown landing phase {landing['phase']}")

    def abort_landing(self, reason):
        """Give up this landing. Rewritten source branches are harmless: a request whose head is its
        rebased commit still matches its car, and the next tick reconciles everything else."""
        landing = self.state["landing"]
        self.state["landing"] = None
        failures = self.state.get("landing_failures", 0) + 1
        self.state["landing_failures"] = failures
        self.state["retry_landing_at"] = int(self.now()) + min(1800, 30 * 2 ** failures)
        self.log(event="landing-aborted", reason=reason, cars=landing["seqs"], failures=failures)
        self.commit()
        return "landing-aborted"

    # endings ----------------------------------------------------------------------------------

    def cleanup(self):
        """Cancel, close and delete what dropped or landed cars left behind. Each item is idempotent."""
        changed = False
        for item in list(self.state["cleanup"]):
            try:
                if item["close"]:
                    self.gl.cancel_car_runs(item)
                if item.get("car_mr"):
                    state = self.gl.mr(item["car_mr"]).get("state")
                    if state == "opened":
                        # A landed car's merge request is marked merged by GitLab shortly after the
                        # target push. Deleting its branch first would close it instead.
                        if not item["close"] and self.now() - item["since"] < self.cfg.sync_timeout:
                            continue
                        self.gl.close_mr(item["car_mr"])
                    item["car_mr"] = None
                self.gl.delete_branch(item["branch"])
                self.state["cleanup"].remove(item)
                changed = True
            except RuntimeError as error:
                self.log(event="cleanup-failed", branch=item["branch"], error=str(error)[:200])
        if changed:
            self.commit()

    def stop(self, entry, head, reason, detail=""):
        """Stop this request at this head: report, hand back, never retry it unasked."""
        iid = entry["iid"]
        if entry in self.state["queue"]:
            self.state["queue"].remove(entry)
        stopped = {"head": head, "reason": reason, "detail": detail, "at": int(self.now()),
                   "reported": False, "released": False}
        self.state["stopped"][str(iid)] = stopped
        if len(self.state["stopped"]) > STOPPED_LIMIT:
            oldest = sorted(self.state["stopped"], key=lambda k: self.state["stopped"][k]["at"])
            for key in oldest[:len(self.state["stopped"]) - STOPPED_LIMIT]:
                del self.state["stopped"][key]
        self.record(iid, "stopped", reason=reason)
        self.commit()
        self.release(iid, stopped)

    def release(self, iid, stopped):
        """Comment once, then assign back to the author, saving after each step."""
        try:
            if not stopped["reported"]:
                marker = f"<!-- merge-train stop {stopped['head']} {stopped['at']} -->"
                text = (f"Merge train stopped: {stopped['reason']}. {stopped.get('detail', '')}".strip()
                        + f"\n\nHead `{short(stopped['head'])}` will not be retried by the train. Push a fix, "
                        "or assign the train again to re-enqueue.\n" + marker)
                # A crash after the note and before this state write would otherwise post it twice.
                posted = any(marker in (n.get("body") or "") and (n.get("author") or {}).get("id") == self.me
                             for n in self.gl.notes(iid))
                if not posted:
                    self.gl.note(iid, text)
                stopped["reported"] = True
                self.commit()
            if not stopped["released"]:
                mr = self.gl.mr(iid)
                author = (mr.get("author") or {}).get("id")
                self.gl.assign(iid, [author] if isinstance(author, int) and author != self.me else [0])
                stopped["released"] = True
                self.commit()
        except RuntimeError as error:
            self.log(event="report-failed", mr=iid, error=str(error)[:200])

    def status(self):
        state, _ = self.store.load()
        return {"halted": state.get("halted"), "landing": state.get("landing"),
                "cars": [{k: c[k] for k in ("seq", "iid", "status", "car_mr", "pipeline", "head", "failure")}
                         for c in state["cars"]],
                "queue": [e["iid"] for e in state["queue"]],
                "stopped": {k: v["reason"] for k, v in state["stopped"].items()},
                "recent": state["history"][-10:]}


def stop_on_sigterm():
    """An Event set by SIGTERM. The controller runs as PID 1, which ignores SIGTERM by default, so
    without this a deleted pod keeps ticking through its grace period beside its replacement
    (seen live on 2026-12-01). Stopping between ticks leaves no step half done; a tick still running
    when the grace period ends is killed, which crash recovery already covers."""
    stop = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: stop.set())
    return stop


# ---- what QuQu says -------------------------------------------------------------------------------
# Every log line keeps its structured fields; `msg` is for people reading the log. Queries, alerts and
# tests key on `event` and the fields, never on `msg`, so the wording can change freely.

def _mrs(values):
    return ", ".join(f"!{v}" for v in values) if values else "nobody"


def _cars(values):
    values = list(values or [])
    return f"car {values[0]}" if len(values) == 1 else "cars " + ", ".join(str(v) for v in values)


def _short(value):
    return (value or "?")[:8]


SAYINGS = {
    "enqueued": lambda e: f"All aboard! !{e['mr']} has a ticket to main. Seat {e['seq']} in the queue.",
    "car-built": lambda e: (f"Coupling car {e['car']}: !{e['mr']} hitched behind {_mrs(e['members'][:-1])}, "
                            f"leaving {_short(e.get('base'))}." if len(e.get("members") or []) > 1 else
                            f"Coupling car {e['car']}: !{e['mr']} rides up front, leaving {_short(e.get('base'))}."),
    "car-opened": lambda e: (f"Car {e['car']} is out on the test track (!{e['car_mr']}). Full steam ahead."
                             if isinstance(e.get("car_mr"), int) else
                             f"Car {e['car']} is out on the test track ({e['car_mr']}). Full steam ahead."),
    "pipeline-requested": lambda e: f"Car {e['car']} won't get up steam. Shovelling more coal into the pipeline.",
    "car-passed": lambda e: (f"Car {e['car']} cleared the signal: pipeline {e['pipeline']} is green. "
                             "A Really Useful Engine."),
    "car-retried": lambda e: f"Signal failure on car {e['car']}. Giving pipeline {e['pipeline']} one more go.",
    "own-retried": lambda e: f"!{e['mr']} missed its connection. Pipeline {e['pipeline']} gets one more go.",
    "car-retriggered": lambda e: f"Car {e['car']} gets a fresh set of track: {_short(e.get('head'))} pushed, one more run.",
    "own-retriggered": lambda e: (f"!{e['mr']} gets one more run on {_short(e.get('head'))}."
                                  if e.get("head") != "refused" else
                                  f"The retrigger push for !{e['mr']} was refused."),
    "car-failed": lambda e: f"Off the rails! Car {e['car']} derailed: {e['reason']}.",
    "blocked": lambda e: f"!{e['mr']} waits in a siding: it would collide with the cars ahead.",
    "discarded": lambda e: (f"Change of plan on the line: {e['reason']}. Uncoupling {_cars(e.get('cars'))} "
                            "and re-forming the train."),
    "stopped": lambda e: (f"Tickets, please. !{e['mr']} has caused confusion and delay ({e['reason']}), and the "
                          "Fat Controller puts it off at the next station. Note left on the platform."),
    "withdrawn": lambda e: f"!{e['mr']} got off before the whistle blew ({e['reason']}).",
    "landing": lambda e: (f"Now arriving at main: {_cars(e.get('cars'))}, {_short(e.get('old'))} to "
                          f"{_short(e.get('new'))}. Please mind the gap."),
    "target-push": lambda e: (f"Right on schedule: main is now {_short(e.get('new'))}. Absolutely chuffed." if e.get("ok")
                              else "The points were against us on main. Checking where it went."),
    "merged": lambda e: f"!{e['mr']} has reached its destination. Thank you for travelling with QuQu.",
    "landed-unmarked": lambda e: f"!{e['mr']} made it to main, but GitLab never punched its ticket.",
    "landing-aborted": lambda e: (f"Overshot the platform: {e['reason']}. Backing up for another go "
                                  f"(attempt {e.get('failures', '?')})."),
    "car-open-failed": lambda e: (f"The points aren't set for car {e['car']} yet (HTTP {e.get('status')}). "
                                  "Waiting at the signal."),
    "car-push-failed": lambda e: f"Car {e['car']} couldn't leave the yard. Trying again next pass.",
    "cleanup-failed": lambda e: f"Couldn't shunt {e['branch']} to the scrapyard. Trying again next pass.",
    "report-failed": lambda e: f"Couldn't pin the notice on !{e['mr']}'s platform. Trying again next pass.",
    "halted": lambda e: f"Signal failure: {e['reason']}. Holding at the platform until it clears.",
    "unhalted": lambda e: f"Green signal at last ({e['reason']} has cleared). Rolling again.",
    "error": lambda e: f"Leaves on the line: {e['error']}. Holding until the next tick.",
    "conflict": lambda e: "Two drivers grabbed the same lever. Stepping back for a tick.",
    "stopped-by-sigterm": lambda e: "End of the line. Heading back to the shed.",
    "disabled": lambda e: f"Out of service: {e['train']} stays in the shed until TRAIN_ENABLED is true.",
}

# A tick is logged when the result changes, and otherwise as a heartbeat (Heartbeat below).
TICK_SAYINGS = {
    "idle": ("Platform's empty. Polishing the buffers.",
             "No passengers. The Fat Controller checks his pocket watch.",
             "All quiet on the line. Steam up, ready to roll.",
             "Still on track. Assign me a merge request and I'll choo-choose it.",
             "Quiet as Thomas's shed on a Sunday.",
             "Loco-motivation: maximum. Merge requests: zero."),
    "waiting": ("Passengers on the platform ({queue}), listening for their own pipelines to whistle.",
                "Passengers on the platform ({queue}). No green ticket, no ride."),
    "testing": ("Chuffing along: {cars} on the test track, {queue} on the platform.",
                "Puff, puff: {cars} out testing. Nobody pull the emergency cord.",
                "{cars} on the test track. Gordon would call this slow."),
    "built": ("New carriages coupled: {cars} heading out.",),
    "landing": ("Now arriving at main.",),
    "merged": ("Another happy arrival. All change at main.",),
    "stopped": ("Someone was put off at the next station. The rest of the train rolls on.",),
    "halted": ("Held at a red signal. Not moving until it clears.",),
    "landing-aborted": ("Overshot the platform; backing up for another go.",),
}

def narrate(event):
    """The `msg` for a log event, or None. Never raises: a missing field falls back to no message."""
    try:
        if event.get("event") == "tick":
            lines = TICK_SAYINGS.get(event.get("result"))
            if not lines:
                return None
            cars = int(event.get("cars", 0))
            line = lines[int(event.get("beat", 0)) % len(lines)]
            return line.format(cars=f"{cars} car{'' if cars == 1 else 's'}", queue=f"{int(event.get('queue', 0))} waiting")
        saying = SAYINGS.get(event.get("event"))
        return saying(event) if saying else None
    except (KeyError, TypeError, ValueError, IndexError):
        return None


def emit(**event):
    said = narrate(event)
    if said:
        event["msg"] = said
    print(json.dumps(event, sort_keys=True), flush=True)


class Heartbeat:
    """Logs a tick only when its result changes, or every `every` seconds while it does not.

    A train that logs nothing at all for longer than `every` is stuck: that silence is the hung-controller
    signal (docs/app-health-infrastructure.md), so the heartbeat must never be turned off."""

    def __init__(self, every=600, clock=time.monotonic):
        self.every, self.clock = every, clock
        self.last_result, self.last_at, self.beats = None, None, 0

    def due(self, result):
        now = self.clock()
        if result != self.last_result or self.last_at is None or now - self.last_at >= self.every:
            self.last_result, self.last_at = result, now
            self.beats += 1
            return True
        return False


def main(argv, env):
    if argv[1:] == ["--version"]:
        print(__version__)
        return 0
    if env.get("TRAIN_ENABLED", "").lower() != "true":
        if argv[1:]:
            print("ququ: TRAIN_ENABLED is not true; doing nothing", flush=True)
            return 0
        # A disabled Deployment keeps one replica that reads nothing and writes nothing until
        # SIGTERM, so turning a train on is one env change, not a crash-looping replica to scale.
        emit(event="disabled", train=env.get("TRAIN_REPO") or env.get("TRAIN_PROJECT_PATH") or "")
        stop_on_sigterm().wait()
        emit(event="stopped-by-sigterm")
        return 0
    cfg = Config.from_env(env)
    forgejo = cfg.forge == "forgejo"
    token = open(env["FORGEJO_TOKEN_FILE" if forgejo else "GITLAB_TOKEN_FILE"]).read().strip()
    store = store_from_env(env)
    forge = ForgejoForge(cfg, token) if forgejo else GitLab(cfg, token)
    controller = Controller(cfg, forge, Git(cfg, token), store)
    if argv[1:] == ["status"]:
        print(json.dumps(controller.status(), indent=1, sort_keys=True))
        return 0
    once = argv[1:] == ["once"]
    stop = stop_on_sigterm()
    heartbeat = Heartbeat(int(env.get("TRAIN_HEARTBEAT_SECONDS", "600")))
    while not stop.is_set():
        try:
            result = controller.tick()
            if once or heartbeat.due(result):
                state = controller.state or {}
                controller.log(event="tick", result=result, beat=heartbeat.beats,
                               cars=len(state.get("cars") or []), queue=len(state.get("queue") or []))
        except StoreConflict as error:
            controller.log(event="conflict", error=str(error))
        except Exception as error:  # a failed read: nothing was decided, try again next tick
            controller.log(event="error", error=f"{type(error).__name__}: {str(error)[:300]}")
        if once:
            return 0
        stop.wait(int(env.get("TRAIN_POLL_SECONDS", "15")))
    controller.log(event="stopped-by-sigterm")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv, os.environ))
