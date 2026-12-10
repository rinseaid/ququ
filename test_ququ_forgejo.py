"""The merge train against a fake Forgejo backed by a real git repository (TRAIN_FORGE=forgejo).

Same harness as test_ququ.py (its Server, FakeKube and CrashingGit), with the Forgejo behaviour the
train depends on modelled from the v15.0.12 source (README.md, "Forgejo backend"):

- refs/pull/<n>/head follows the head branch, possibly late (the pull request task queue).
- Actions: opening a pull request runs every workflow with event pull_request, a head push runs them
  with pull_request_sync, both on ref refs/pull/<n>/head; a push to merge-train/** runs them with
  event push. There are no push options, so nothing is skipped, and no run can be cancelled.
- A push to the target marks merged every open pull request on it whose head the push contains, but
  only with autodetect manual merge on (services/pull/merge_manual.go). GET /repos does not report
  that setting, so the controller relies on TRAIN_FORGEJO_AUTODETECT_MANUAL_MERGE.
- Deleting a head branch closes its pull requests.

Two workflows run per event: ci.yml fails on a broken tree (BROKEN, or conflicts-with-X next to X),
lint.yml always passes, so a pipeline is the aggregate of several runs. Every request is checked
against forgejo_api_contract.py first.
"""
import json
import shutil
import sys
import tempfile
import urllib.parse
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import forgejo_api_contract as contract  # noqa: E402
import ququ as mt  # noqa: E402
from test_ququ import ZERO, Crash, CrashingGit, FakeKube, Server  # noqa: E402

TRAIN, TRAIN_ID, AUTHOR, AUTHOR_ID, OPERATOR_ID = "train-bot", 200, "dev", 10, 1
REPO_ID, REPO = 7, "youruser/merge-train-fixture"
NAMESPACE, STATE = "ququ", "ququ-fixture-state"
WORKFLOWS = ("ci.yml", "lint.yml")
USERS = {TRAIN_ID: TRAIN, AUTHOR_ID: AUTHOR, OPERATOR_ID: "operator"}


class FakeForgejo:
    def __init__(self, server):
        self.server = server
        self.prs, self.runs, self.comments, self.reviews = {}, {}, [], {}
        self.next_n, self.next_run = 0, 0
        self.offset, self.lag, self.pending, self.clock = 0, 0, [], 0
        self.calls, self.writes = [], []
        self.repo = {"id": REPO_ID, "full_name": REPO, "has_pull_requests": True}
        self.autodetect = True  # the repository setting, whether or not the API reports it
        self.me = {"id": TRAIN_ID, "login": TRAIN, "active": True, "prohibit_login": False}
        self.crash = None  # (method, path suffix, "before"|"after"), once

    # Forgejo's push processing ------------------------------------------------------------------

    def process(self):
        self.clock += 1
        due = [p for p in self.pending if p[0] <= self.clock]
        self.pending = [p for p in self.pending if p[0] > self.clock]
        for _, n, sha in due:
            self.record_head(n, sha)
        log = self.server.path / "pushlog"
        lines = log.read_text().splitlines() if log.exists() else []
        for line in lines[self.offset:]:
            refs, _, _ = line.partition("|")
            old, new, ref = refs.split()
            if not ref.startswith("refs/heads/"):
                continue
            branch = ref[len("refs/heads/"):]
            if new == ZERO:
                for pr in self.prs.values():
                    if pr["state"] == "open" and pr["head"] == branch:
                        pr["state"] = "closed"  # services/pull CloseBranchPulls
                continue
            if branch.startswith("merge-train/"):
                self.new_runs(new, ref, "push")
            for pr in self.prs.values():
                if pr["state"] == "open" and pr["head"] == branch:
                    if self.lag:
                        self.pending.append((self.clock + self.lag, pr["number"], new))
                    else:
                        self.record_head(pr["number"], new)
                    self.new_runs(new, f"refs/pull/{pr['number']}/head", "pull_request_sync")
            if old != ZERO and self.autodetect:
                pushed = set(self.server.commits(old, new))
                for pr in self.prs.values():
                    if pr["state"] == "open" and pr["base"] == branch and pr["sha"] in pushed:
                        pr["state"], pr["merged"] = "closed", True  # manuallyMerged
        self.offset = len(lines)

    def record_head(self, n, sha):
        pr = self.prs[n]
        if pr["state"] == "open":
            pr["sha"] = sha
            self.server.git("update-ref", f"refs/pull/{n}/head", sha)

    def new_runs(self, sha, ref, event):
        for workflow in WORKFLOWS:
            self.next_run += 1
            self.runs[self.next_run] = {"id": self.next_run, "workflow_id": workflow, "commit_sha": sha,
                                        "ref": ref, "event": event, "status": "waiting"}

    # test helpers -----------------------------------------------------------------------------

    def open_pr(self, name, files, assign=True, base="main", draft=False, fork=False):
        self.process()
        sha = self.server.commit_files(name, files)
        self.process()
        self.next_n += 1
        n = self.next_n
        self.prs[n] = {"number": n, "state": "open", "merged": False, "head": name, "base": base, "sha": None,
                       "head_repo_id": 99 if fork else REPO_ID, "draft": draft, "user": AUTHOR_ID,
                       "title": ("WIP: " if draft else "") + name, "assignees": [TRAIN_ID] if assign else []}
        self.record_head(n, sha)
        self.new_runs(sha, f"refs/pull/{n}/head", "pull_request")
        return n

    def push_to(self, n, files):
        pr = self.prs[n]
        self.server.commit_files(pr["head"], files, base=pr["head"])
        self.process()

    def finish(self, sha=None, status=None, ref=None):
        self.process()
        for run in self.runs.values():
            if run["status"] in ("waiting", "running") and (sha is None or run["commit_sha"] == sha) \
                    and (ref is None or run["ref"] == ref):
                broken = run["workflow_id"] == "ci.yml" and self.broken(run["commit_sha"])
                run["status"] = status or ("failure" if broken else "success")

    def broken(self, sha):
        files = set(self.server.git("ls-tree", "-r", "--name-only", sha).split("\n"))
        return "BROKEN" in files or any(f.startswith("conflicts-with-") and f[len("conflicts-with-"):] in files
                                        for f in files)

    def car_branches(self):
        out = self.server.git("for-each-ref", "--format=%(refname:short)", "refs/heads/merge-train/")
        return [b for b in out.split("\n") if b]

    def car_runs(self):
        self.process()
        return [r for r in self.runs.values() if r["event"] == "push"]

    def kickbacks(self, n):
        return [b for i, b, _ in self.comments if i == n]

    # REST -------------------------------------------------------------------------------------

    def transport(self, method, url, headers, body=None, timeout=30):
        parts = urllib.parse.urlsplit(url)
        path, query = urllib.parse.unquote(parts.path), urllib.parse.parse_qs(parts.query)
        data = json.loads(body) if body else None
        problem = contract.validate(method, path, query, data, headers)
        if problem:
            return problem[0], problem[1].encode()
        path = path.removeprefix("/api/v1")
        self.calls.append((method, path, query, data))
        if method != "GET":
            self.writes.append((method, path, data))
        self.process()
        if self.crash and self.crash[0] == method and path.endswith(self.crash[1]) and self.crash[2] == "before":
            self.crash = None
            raise Crash(f"crash before {method} {path}")
        status, out = self.route(method, path, query, data)
        if self.crash and self.crash[0] == method and path.endswith(self.crash[1]) and self.crash[2] == "after":
            self.crash = None
            raise Crash(f"crash after {method} {path}")
        return status, json.dumps(out).encode() if out is not None else b""

    @staticmethod
    def user(uid):
        return {"id": uid, "login": USERS[uid]}

    def public(self, pr):
        repo = {"id": pr["head_repo_id"], "full_name": REPO if pr["head_repo_id"] == REPO_ID else "fork/x"}
        return {"number": pr["number"], "state": pr["state"], "merged": pr["merged"], "title": pr["title"],
                "draft": pr["draft"], "user": self.user(pr["user"]),
                "assignees": [self.user(a) for a in pr["assignees"]] or None,
                "head": {"ref": pr["head"], "sha": pr["sha"], "repo": repo},
                "base": {"ref": pr["base"], "repo": {"id": REPO_ID, "full_name": REPO}}}

    def route(self, method, path, query, data):
        q = {k: v for k, v in query.items()}
        if path == "/user":
            return 200, self.me
        prefix = f"/repos/{REPO}"
        if not path.startswith(prefix):
            return 404, {"message": "repository not found"}
        rest = path[len(prefix):]
        if rest == "":
            return 200, self.repo
        if rest.startswith("/branches/"):
            branch = rest[len("/branches/"):]
            sha = self.server.head(f"refs/heads/{branch}")
            if sha is None:
                if method == "DELETE":
                    # Forgejo 15.0.12 answers 500, not 404, for a DELETE of a gone branch.
                    return 500, {"message": "", "url": "https://forgejo.test/api/swagger"}
                return 404, {"message": "branch not found"}
            if method == "DELETE":
                self.server.git("update-ref", "-d", f"refs/heads/{branch}")
                with open(self.server.path / "pushlog", "a") as log:
                    log.write(f"{sha} {ZERO} refs/heads/{branch} |\n")
                self.process()
                return 204, None
            return 200, {"name": branch, "commit": {"id": sha}}
        if rest == "/pulls":
            state = q.get("state", ["open"])[0]
            rows = [p for p in self.prs.values() if state == "all" or p["state"] == state]
            rows.sort(key=lambda p: p["number"], reverse=q.get("sort", [""])[0] != "oldest")
            limit, page = int(q.get("limit", ["30"])[0]), int(q.get("page", ["1"])[0])
            return 200, [self.public(p) for p in rows[(page - 1) * limit:page * limit]]
        seg = rest.split("/")
        if seg[1] in ("pulls", "issues"):
            pr = self.prs.get(int(seg[2]))
            if pr is None:
                return 404, {"message": "not found"}
            if seg[1] == "pulls" and len(seg) == 3:
                return 200, self.public(pr)
            if seg[1:] == ["pulls", seg[2], "reviews"]:
                return 200, self.reviews.get(pr["number"], [])
            if len(seg) == 3 and method == "PATCH":
                ids = {login: uid for uid, login in USERS.items()}
                if any(a not in ids for a in data["assignees"]):
                    return 422, {"message": "user does not exist"}
                pr["assignees"] = [ids[a] for a in data["assignees"]]
                return 201, {"number": pr["number"], "assignees": [self.user(a) for a in pr["assignees"]]}
            if seg[3:] == ["comments"] and method == "GET":
                return 200, [{"id": i, "body": b, "user": self.user(u)}
                             for i, (n, b, u) in enumerate(self.comments, 1) if n == pr["number"]]
            if seg[3:] == ["comments"]:
                self.comments.append((pr["number"], data["body"], TRAIN_ID))
                return 201, {"id": len(self.comments), "body": data["body"], "user": self.user(TRAIN_ID)}
        if rest == "/actions/runs":
            rows = [r for r in sorted(self.runs.values(), key=lambda r: -r["id"])
                    if ("event" not in q or r["event"] in q["event"])
                    and ("ref" not in q or r["ref"] == q["ref"][0])
                    and ("head_sha" not in q or r["commit_sha"] == q["head_sha"][0])]
            limit, page = int(q.get("limit", ["30"])[0]), int(q.get("page", ["1"])[0])
            return 200, {"workflow_runs": rows[(page - 1) * limit:page * limit], "total_count": len(rows)}
        return 404, {"message": "not found"}


class World:
    def __init__(self, depth=3, **cfg):
        self.tmp = Path(tempfile.mkdtemp(prefix="merge-train-forgejo-"))
        self.server = Server(self.tmp)
        self.fj = FakeForgejo(self.server)
        self.kube = FakeKube()
        cfg.setdefault("autodetect_asserted", True)
        self.cfg = mt.Config("http://forgejo.test", None, REPO, "main", TRAIN, depth=depth, forge="forgejo",
                             workdir=str(self.tmp / "work" / "repo"), git_url=f"file://{self.server.path}", **cfg)
        self.clock = [1_000_000]
        self.events = []
        CrashingGit.crash, CrashingGit.pushes = None, []

    def controller(self):
        store = mt.ConfigMapStore(NAMESPACE, STATE, transport=self.kube.transport,
                                  api="https://kube.test", token_file=None, ca_file=None)
        git = CrashingGit(self.cfg)
        git.env["HOME"] = str(self.tmp)
        return mt.Controller(self.cfg, mt.ForgejoForge(self.cfg, "token", transport=self.fj.transport), git,
                             store, now=lambda: self.clock[0], log=lambda **e: self.events.append(e))

    def tick(self, n=1):
        result = None
        for _ in range(n):
            self.clock[0] += 15
            result = self.controller().tick()
        return result

    def run_until(self, done, limit=60, between=None):
        for _ in range(limit):
            result = self.tick()
            if between:
                between(result)
            if done(result):
                return result
        raise AssertionError(f"not done after {limit} ticks; last {result}; state {self.state()}")

    def state(self):
        return json.loads(self.kube.objects[STATE]["data"]["state.json"]) if STATE in self.kube.objects else None

    def main(self):
        return self.server.head("refs/heads/main")

    def outcomes(self):
        return [(h["mr"], h["outcome"]) for h in (self.state() or {"history": []})["history"]]

    def close(self):
        shutil.rmtree(self.tmp, ignore_errors=True)


CLEANUP = []


def world(*args, **kwargs):
    w = World(*args, **kwargs)
    CLEANUP.append(w)
    return w


def finishing(w):
    return lambda result: w.fj.finish()


def idle(w):
    return lambda result: result == "idle" and not w.state()["cleanup"]


def assert_merged(w, *ns):
    for n in ns:
        pr = w.fj.prs[n]
        assert pr["merged"] and pr["state"] == "closed", (n, pr, w.outcomes())


# tests ------------------------------------------------------------------------------------------


def test_intake_takes_open_requests_on_the_target_assigned_to_the_train_after_their_own_runs():
    w = world()
    a = w.fj.open_pr("a", {"a.txt": "a"})
    w.fj.open_pr("u", {"u.txt": "u"}, assign=False)
    w.fj.open_pr("o", {"o.txt": "o"}, base="other")
    assert w.tick() == "waiting" and not w.fj.car_branches(), "own runs still going: waits"
    assert [e["iid"] for e in w.state()["queue"]] == [a], "only the assigned request on the target"
    w.fj.finish(ref=f"refs/pull/{a}/head")
    assert w.tick() == "testing"
    assert w.fj.car_branches() == ["merge-train/main/2"]
    fetches = [c for c in w.fj.calls if c[1].endswith("/actions/runs") and "event" not in c[2]]
    assert fetches and all(c[2]["ref"] == [f"refs/pull/{a}/head"] for c in fetches)


def test_a_failed_own_run_is_retriggered_once_and_only_then_stops_the_request():
    w = world()
    a = w.fj.open_pr("a", {"a.txt": "a", "BROKEN": "x"})
    old = w.fj.prs[a]["sha"]
    w.fj.finish()
    w.tick()  # its own run failed: Forgejo has no rerun API, so one empty commit re-triggers it
    assert any(e["event"] == "own-retriggered" and e.get("head") != "refused" for e in w.events), w.events
    assert w.fj.prs[a]["assignees"] == [TRAIN_ID], "a flake is not handed back"
    assert not w.fj.kickbacks(a)
    w.tick()  # Forgejo has not recorded the retrigger head yet: wait, do not stop on the old head
    assert w.fj.prs[a]["assignees"] == [TRAIN_ID], "the recording lag must not stop the request"
    w.fj.process()
    head = w.fj.prs[a]["sha"]
    assert head != old and w.server.git("rev-parse", head + "^") == old, "the retrigger is one empty commit"
    assert w.server.has_file(head, "BROKEN")
    w.fj.finish()  # the retriggered run fails too: the tree is still broken
    w.tick()
    assert w.fj.prs[a]["assignees"] == [AUTHOR_ID]
    assert len(w.fj.kickbacks(a)) == 1 and "own pipeline" in w.fj.kickbacks(a)[0]
    assert ("PATCH", f"/repos/{REPO}/issues/{a}", {"assignees": [AUTHOR]}) in w.fj.writes
    assert not w.fj.car_branches()


def test_a_flaky_own_run_is_retriggered_and_the_request_rides_the_train():
    w = world()
    a = w.fj.open_pr("a", {"a.txt": "a"})
    w.fj.finish(status="failure")  # flake: a healthy tree fails once
    w.tick()
    assert any(e["event"] == "own-retriggered" for e in w.events), w.events
    w.fj.process()
    w.fj.finish()  # the retriggered run passes
    w.tick(3)
    assert w.fj.car_branches(), "the request should ride the train after a flake"
    assert not w.fj.kickbacks(a)


def test_a_flaky_car_pipeline_is_retriggered_and_the_car_can_still_pass():
    w = world()
    a = w.fj.open_pr("a", {"a.txt": "a"})
    w.fj.finish()
    w.tick()  # car built and opened
    w.fj.process()  # Forgejo runs the workflows on the car branch
    push_runs = [r for r in w.fj.runs.values() if r["event"] == "push"]
    assert push_runs
    for r in push_runs:
        r["status"] = "failure"  # flake on the car's own pipeline
    w.tick()  # no rerun API: one empty commit re-triggers the car
    assert any(e["event"] == "car-retriggered" for e in w.events), w.events
    assert len(w.fj.car_branches()) == 1
    w.fj.process()  # the new car head has its push run
    w.fj.finish()   # and it passes
    w.run_until(idle(w), between=finishing(w))
    assert_merged(w, a)


def test_draft_fork_and_approvals_from_reviews():
    w = world(required_approvals=1)
    d = w.fj.open_pr("d", {"d.txt": "d"}, draft=True)
    f = w.fj.open_pr("f", {"f.txt": "f"}, fork=True)
    p = w.fj.open_pr("p", {"p.txt": "p"})
    w.fj.finish()
    w.tick(2)
    assert w.fj.prs[d]["assignees"] == [AUTHOR_ID] and w.fj.prs[f]["assignees"] == [AUTHOR_ID]
    assert w.fj.prs[p]["assignees"] == [TRAIN_ID] and not w.state()["cars"], "unapproved: stays queued"
    w.fj.reviews[p] = [{"id": 1, "user": {"id": OPERATOR_ID}, "state": "APPROVED", "stale": True},
                       {"id": 2, "user": {"id": AUTHOR_ID}, "state": "COMMENT"}]
    w.tick()
    assert not w.state()["cars"], "a stale approval does not count"
    w.fj.reviews[p].append({"id": 3, "user": {"id": OPERATOR_ID}, "state": "APPROVED", "stale": False})
    w.run_until(idle(w), between=finishing(w))
    assert_merged(w, p)


def test_three_requests_ride_parallel_cars_and_land_in_one_push_marked_merged_by_autodetect():
    w = world()
    old_main = w.main()
    prs = [w.fj.open_pr(n, {f"{n}.txt": n}) for n in ("a", "b", "c")]
    w.fj.finish()
    assert w.tick() == "testing"
    cars = w.fj.car_branches()
    assert cars == ["merge-train/main/4", "merge-train/main/5", "merge-train/main/6"]
    heads = [w.server.head(f"refs/heads/{c}") for c in cars]
    assert w.server.git("rev-parse", f"{heads[0]}^") == old_main
    assert w.server.git("rev-parse", f"{heads[1]}^") == heads[0]
    assert w.server.git("rev-parse", f"{heads[2]}^") == heads[1]
    running = [r for r in w.fj.car_runs() if r["status"] == "waiting"]
    assert len(running) == 3 * len(WORKFLOWS), "every car's workflows run at once, from its branch push"
    assert {r["ref"] for r in running} == {f"refs/heads/{c}" for c in cars}
    w.fj.finish()
    w.run_until(idle(w))
    assert w.main() == heads[2], "the target is the commit the last car tested"
    assert_merged(w, *prs)
    assert [o for o in w.outcomes()] == [(n, "merged") for n in prs]
    for n, head in zip(prs, heads):
        assert w.fj.prs[n]["sha"] == head
    assert not w.fj.car_branches(), "car branches deleted"
    to_main = [p for p in CrashingGit.pushes if p[0] == "refs/heads/main"]
    assert len(to_main) == 1 and to_main[0][2] == old_main, "one push, leased on the old target"
    assert all(p[3] == () for p in CrashingGit.pushes), "Forgejo takes no push options"


def test_a_car_waits_for_every_workflow_and_fails_on_any():
    w = world()
    a = w.fj.open_pr("a", {"a.txt": "a"})
    w.fj.finish()
    w.tick()
    branch, = w.fj.car_branches()
    car = w.server.head(f"refs/heads/{branch}")
    lint = next(r for r in w.fj.car_runs() if r["workflow_id"] == "lint.yml")
    lint["status"] = "success"
    assert w.tick() == "testing", "ci.yml is still running"
    ci = next(r for r in w.fj.car_runs() if r["workflow_id"] == "ci.yml")
    ci["status"] = "failure"
    w.tick()  # Forgejo has no rerun API: one empty commit re-triggers the car
    assert any(e["event"] == "car-retriggered" for e in w.events), w.events
    w.fj.process()
    ci2 = next(r for r in w.fj.car_runs() if r["workflow_id"] == "ci.yml" and r["commit_sha"] != car)
    ci2["status"] = "failure"  # the retriggered run fails too
    w.tick()
    assert (a, "stopped") in w.outcomes() and w.main() != car
    assert branch in w.fj.kickbacks(a)[0], "the comment names the car by its branch"


def test_a_failing_request_is_blamed_kicked_back_once_and_the_train_rebuilt():
    w = world()
    a = w.fj.open_pr("a", {"a.txt": "a"})
    b = w.fj.open_pr("b", {"b.txt": "b", "conflicts-with-a.txt": "x"})  # passes alone, fails after a
    c = w.fj.open_pr("c", {"c.txt": "c"})
    w.fj.finish()
    w.tick()
    w.fj.crash = ("POST", "/comments", "after")  # dies after the comment, before recording it
    try:
        w.fj.finish()
        w.run_until(idle(w), between=finishing(w))
    except Crash:
        pass
    assert w.fj.crash is None, "the crash fired"
    w.run_until(idle(w), between=finishing(w))
    assert_merged(w, a, c)
    assert w.fj.prs[b]["state"] == "open" and not w.fj.prs[b]["merged"]
    assert w.fj.prs[b]["assignees"] == [AUTHOR_ID], "handed back to its author by login"
    notes = w.fj.kickbacks(b)
    assert len(notes) == 1 and "its train car failed" in notes[0], notes
    assert not w.server.has_file(w.main(), "b.txt") and w.server.has_file(w.main(), "c.txt")


def test_a_request_pushed_to_in_the_train_is_requeued_and_waits_for_its_own_runs():
    w = world()
    a = w.fj.open_pr("a", {"a.txt": "a"})
    b = w.fj.open_pr("b", {"b.txt": "b"})
    w.fj.finish()
    w.tick()
    w.fj.push_to(a, {"a.txt": "a2"})
    w.tick()
    state = w.state()
    assert [e["iid"] for e in state["queue"]] == [a] and [c["iid"] for c in state["cars"]] == [b]
    w.fj.finish(ref=f"refs/pull/{a}/head")
    w.run_until(idle(w), between=finishing(w))
    assert_merged(w, a, b)
    assert w.server.file(w.main(), "a.txt") == "a2"


def test_a_request_unassigned_in_the_train_is_withdrawn():
    w = world()
    a = w.fj.open_pr("a", {"a.txt": "a"})
    b = w.fj.open_pr("b", {"b.txt": "b"})
    w.fj.finish()
    w.tick()
    w.fj.prs[a]["assignees"] = []
    w.run_until(idle(w), between=finishing(w))
    assert w.fj.prs[a]["state"] == "open" and (a, "withdrawn") in w.outcomes()
    assert_merged(w, b)
    assert not w.server.has_file(w.main(), "a.txt")


def test_a_target_moved_outside_the_train_rebuilds_every_car():
    w = world()
    a = w.fj.open_pr("a", {"a.txt": "a"})
    b = w.fj.open_pr("b", {"b.txt": "b"})
    w.fj.finish()
    w.tick()
    first = set(w.fj.car_branches())
    operator = w.server.commit_files("main", {"op.txt": "op"})
    w.tick(2)
    assert not first & set(w.fj.car_branches()), "old car branches deleted"
    stale = [r for r in w.fj.car_runs() if r["ref"] in {f"refs/heads/{c}" for c in first}]
    assert stale and all(r["status"] == "waiting" for r in stale), "no cancel API: left to finish"
    w.fj.finish()
    w.run_until(idle(w), between=finishing(w))
    assert_merged(w, a, b)
    assert w.server.git("merge-base", "--is-ancestor", operator, w.main()) == ""


def test_landing_waits_for_forgejo_to_record_the_rebased_heads():
    w = world()
    w.fj.open_pr("x", {"x.txt": "x"})
    a = w.fj.open_pr("a", {"a.txt": "a"})
    w.fj.finish()
    w.tick()
    w.fj.lag = 3
    w.fj.finish()
    w.run_until(idle(w), between=finishing(w))
    assert_merged(w, a)


def test_refuses_to_run_unless_autodetect_manual_merge_is_asserted_or_reported_on():
    cases = ((dict(autodetect_asserted=False), lambda fj: None, "does not report autodetect_manual_merge"),
             (dict(), lambda fj: fj.repo.update(autodetect_manual_merge=False), "autodetect manual merge is off"),
             (dict(), lambda fj: fj.repo.update(has_pull_requests=False), "pull requests are disabled"),
             (dict(), lambda fj: fj.repo.update(full_name="forge/other"), "reads as forge/other"))
    for cfg, change, word in cases:
        w = world(**cfg)
        w.fj.open_pr("a", {"a.txt": "a"})
        w.fj.finish()
        change(w.fj)
        assert w.tick() == "halted", word
        assert word in w.state()["halted"], (word, w.state()["halted"])
        assert not w.fj.writes and not CrashingGit.pushes, "nothing written to Forgejo"
    w = world()
    w.fj.repo["autodetect_manual_merge"] = True  # a Forgejo that reports it is believed
    w.fj.open_pr("a", {"a.txt": "a"})
    w.fj.finish()
    assert w.tick() == "testing"


def test_an_assertion_that_is_wrong_lands_but_records_the_requests_unmarked():
    w = world(sync_timeout=60)
    w.fj.autodetect = False
    a = w.fj.open_pr("a", {"a.txt": "a"})
    w.fj.finish()
    w.run_until(idle(w), between=finishing(w))
    assert w.main() == w.fj.prs[a]["sha"] and not w.fj.prs[a]["merged"]
    assert (a, "landed-unmarked") in w.outcomes()


def test_landing_source_pushes_start_pull_request_runs_the_train_does_not_wait_for():
    w = world()
    w.fj.open_pr("x", {"x.txt": "x"})
    a = w.fj.open_pr("a", {"a.txt": "a"})
    w.fj.finish()
    w.tick()
    w.fj.finish(ref="refs/heads/merge-train/main/3")
    w.fj.finish(ref="refs/heads/merge-train/main/4")
    w.run_until(idle(w))  # nothing finishes the landing's pull_request_sync runs
    assert_merged(w, a)
    syncs = [r for r in w.fj.runs.values() if r["event"] == "pull_request_sync" and r["ref"] == f"refs/pull/{a}/head"]
    assert syncs and all(r["status"] == "waiting" for r in syncs)


def test_every_call_matched_the_wire_contract():
    """The fake refuses anything outside forgejo_api_contract.py; this checks the contract refuses
    what Forgejo refuses, and that every route names its source."""
    h = {"Authorization": "token t"}
    v = contract.validate
    r = f"/api/v1/repos/{REPO}"
    assert v("GET", r + "/pulls", {"state": ["opened"]}, None, h)[0] == 422
    assert v("GET", r + "/pulls", {"assignee": ["x"]}, None, h)[0] == 400
    assert v("PATCH", r + "/issues/3", {}, {"assignees": [10]}, h)[0] == 422
    assert v("PATCH", r + "/issues/3", {}, {"assignee_ids": [10]}, h)[0] == 422
    assert v("POST", r + "/pulls/3/merge", {}, {}, h)[0] == 404
    assert v("POST", r + "/actions/runs/5/cancel", {}, None, h)[0] == 404
    assert v("GET", r + "/actions/runs", {"status": ["failed"]}, None, h)[0] == 400
    assert v("GET", "/api/v1/user", {}, None, {})[0] == 401
    assert v("GET", r + "/branches/merge-train/main/4", {}, None, h) is None
    assert all(len(route) == 4 and "api.go:" in route[3] for route in contract.ROUTES)


def test_configuration_reads_the_forgejo_environment():
    env = {"TRAIN_FORGE": "forgejo", "FORGEJO_URL": "http://forgejo-http.forgejo.svc.cluster.local:3000/",
           "TRAIN_REPO": REPO, "TRAIN_USER": TRAIN, "TRAIN_FORGEJO_AUTODETECT_MANUAL_MERGE": "true"}
    cfg = mt.Config.from_env(env)
    assert cfg.forge == "forgejo" and cfg.autodetect_asserted and cfg.project_path == REPO
    assert cfg.git_url == f"http://forgejo-http.forgejo.svc.cluster.local:3000/{REPO}.git"
    assert not mt.Config.from_env({**env, "TRAIN_FORGEJO_AUTODETECT_MANUAL_MERGE": "1"}).autodetect_asserted
    try:
        mt.Config("http://x", None, REPO, "main", TRAIN, forge="gitea")
    except ValueError:
        pass
    else:
        raise AssertionError("unknown forge accepted")


def test_cleanup_drains_a_gone_branch_even_though_delete_answers_500():
    """Forgejo 15.0.12 answers 500, not 404, for a DELETE of a branch that does not
    exist. A cleanup item whose branch is already gone must drain through the
    existence check instead of spinning on the 500 every tick."""
    w = world()
    w.fj.open_pr("a", {"a.txt": "a"})
    w.fj.finish()
    w.tick()  # car built and opened
    branch, = w.fj.car_branches()
    w.server.git("update-ref", "-d", f"refs/heads/{branch}")  # gone behind the train's back
    st = json.loads(w.kube.objects[STATE]["data"]["state.json"])
    st["cleanup"].append({"branch": branch, "car_mr": None, "close": True, "since": 0})
    w.kube.objects[STATE]["data"]["state.json"] = json.dumps(st)
    w.tick(2)
    st = json.loads(w.kube.objects[STATE]["data"]["state.json"])
    assert st["cleanup"] == [], st["cleanup"]


def main():
    tests = [(name, fn) for name, fn in sorted(globals().items()) if name.startswith("test_") and callable(fn)]
    only = sys.argv[1:]
    failed = 0
    for name, fn in tests:
        if only and not any(o in name for o in only):
            continue
        try:
            fn()
            print(f"ok   {name}")
        except Exception as error:  # noqa: BLE001
            failed += 1
            print(f"FAIL {name}: {type(error).__name__}: {error}")
        finally:
            while CLEANUP:
                CLEANUP.pop().close()
    print(f"{len(tests) - failed if not only else 'selected'} passed, {failed} failed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
