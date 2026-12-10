"""The merge train against a fake GitLab backed by a real git repository.

The server side is a bare repository with a post-receive hook that logs every ref update and its
push options, so rebases, pushes, leases and push options are real git. On top of it the fake models
the GitLab behaviour the train depends on (README.md, "REST surface" and "GitLab behaviour relied
on"): refs/merge-requests/<iid>/head; a pipeline per merge request creation and per source branch
push unless ci.skip; a target push marks merged every open request whose recorded head it contains
(RefreshService#post_merge_manually_merged), and that record can lag the source push; deleting a
source branch closes its request. Every request is checked against api_contract.py first. State
goes through the real ConfigMapStore over a fake Kubernetes API with resourceVersion semantics, and
every tick is a fresh controller, so nothing survives in memory.

Pipelines fail on a tree that contains a file named BROKEN, or a file conflicts-with-X next to a file
X. The second is a request that passes alone and fails only combined with another: the case a
merge train exists for, and the one that makes the speculation observable.
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.parse
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import api_contract  # noqa: E402
import ququ as mt  # noqa: E402

TRAIN, TRAIN_ID, AUTHOR_ID, OPERATOR_ID = "train-bot", 200, 10, 1
PROJECT_ID, PROJECT = 7, "repos/fixture"
PROJECT_REF = urllib.parse.quote(PROJECT, safe="")  # how the controller names the project in paths
ZERO = "0" * 40
NAMESPACE = "ququ"


class Crash(BaseException):
    """A process death: not an Exception, so nothing in the controller can swallow it."""


def run(cwd, *args, env=None):
    r = subprocess.run(["git", "-C", str(cwd), *args], capture_output=True, text=True, env=env)
    if r.returncode != 0:
        raise AssertionError(f"git {args} failed: {r.stderr}")
    return r.stdout.strip()


HOOK = """#!/bin/sh
opts=""
i=0
while [ "$i" -lt "${GIT_PUSH_OPTION_COUNT:-0}" ]; do
  eval "o=\\$GIT_PUSH_OPTION_$i"
  opts="$opts $o"
  i=$((i + 1))
done
while read -r old new ref; do
  echo "$old $new $ref |$opts" >> "$GIT_DIR/pushlog"
done
"""


class Server:
    """GitLab stand-in: a bare repository plus a developer clone that makes commits."""

    def __init__(self, root):
        self.root = Path(root)
        self.path = self.root / "server.git"
        self.env = dict(os.environ, HOME=str(self.root), GIT_CONFIG_NOSYSTEM="1", GIT_AUTHOR_NAME="dev",
                        GIT_AUTHOR_EMAIL="dev@example.test", GIT_COMMITTER_NAME="dev",
                        GIT_COMMITTER_EMAIL="dev@example.test")
        subprocess.run(["git", "init", "-q", "--bare", "-b", "main", str(self.path)], check=True, env=self.env)
        for key, value in (("receive.advertisePushOptions", "true"), ("uploadpack.allowFilter", "true"),
                           ("uploadpack.allowAnySHA1InWant", "true")):
            run(self.path, "config", key, value)
        hook = self.path / "hooks" / "post-receive"
        hook.write_text(HOOK)
        hook.chmod(0o755)
        self.dev = self.root / "dev"
        subprocess.run(["git", "init", "-q", "-b", "main", str(self.dev)], check=True, env=self.env)
        run(self.dev, "remote", "add", "origin", str(self.path), env=self.env)
        self.commit_files("main", {"README": "fixture\n", "shared.txt": "one\ntwo\nthree\n"}, base=None)

    def git(self, *args):
        return run(self.path, *args, env=self.env)

    def head(self, ref):
        r = subprocess.run(["git", "-C", str(self.path), "rev-parse", "--verify", "--quiet", ref],
                           capture_output=True, text=True)
        return r.stdout.strip() or None

    def commits(self, old, new):
        return self.git("rev-list", f"{old}..{new}").split()

    def has_file(self, sha, name):
        return name in self.git("ls-tree", "-r", "--name-only", sha).split("\n")

    def file(self, sha, name):
        return self.git("show", f"{sha}:{name}")

    def commit_files(self, branch, files, base="main", message=None):
        """A commit with files on top of base (a ref on the server or a sha), pushed to branch."""
        env = self.env
        if base is None:
            run(self.dev, "checkout", "-q", "--orphan", branch, env=env)
        else:
            run(self.dev, "fetch", "-q", "origin", env=env)
            start = base if len(base) == 40 else f"origin/{base}"
            run(self.dev, "checkout", "-q", "--force", "-B", branch, start, env=env)
        for name, content in files.items():
            target = self.dev / name
            if content is None:
                target.unlink()
            else:
                target.write_text(content)
        run(self.dev, "add", "-A", env=env)
        run(self.dev, "commit", "-q", "-m", message or f"{branch}: {', '.join(files)}", env=env)
        run(self.dev, "push", "-q", "--force", "origin", f"{branch}:refs/heads/{branch}", env=env)
        return self.head(f"refs/heads/{branch}")


class FakeGitLab:
    api_retry = True  # GitLab has a rerun API; the controller retries through it, never by pushing.

    def __init__(self, server):
        self.server = server
        self.mrs, self.pipes, self.notes = {}, {}, []
        self.next_iid, self.next_pipe = 1, 100
        self.offset, self.lag, self.pending, self.clock = 0, 0, [], 0
        self.calls, self.writes = [], []
        self.project = {"id": PROJECT_ID, "path_with_namespace": PROJECT, "merge_method": "ff"}
        self.me = {"id": TRAIN_ID, "username": TRAIN, "state": "active"}
        self.fail_next = {}   # (method, path suffix) -> (status, body), answered once after validation
        self.crash = None     # (method, path suffix, "before"|"after"), once
        self.auto_pipelines = True

    # GitLab's push processing -------------------------------------------------------------------

    def process(self):
        """Apply the ref updates logged since the last call, the way RefreshService does."""
        self.clock += 1
        due = [p for p in self.pending if p[0] <= self.clock]
        self.pending = [p for p in self.pending if p[0] > self.clock]
        for _, iid, sha in due:
            self.record_head(iid, sha)
        log = self.server.path / "pushlog"
        lines = log.read_text().splitlines() if log.exists() else []
        for line in lines[self.offset:]:
            refs, _, opts = line.partition("|")
            old, new, ref = refs.split()
            skip = "ci.skip" in opts.split()
            if not ref.startswith("refs/heads/"):
                continue
            branch = ref[len("refs/heads/"):]
            if new == ZERO:
                for mr in self.mrs.values():
                    if mr["state"] == "opened" and mr["source_branch"] == branch:
                        mr["state"] = "closed"  # RefreshService#close_upon_missing_source_branch_ref
                continue
            for mr in self.mrs.values():
                if mr["state"] == "opened" and mr["source_branch"] == branch:
                    if self.lag:
                        self.pending.append((self.clock + self.lag, mr["iid"], new))
                    else:
                        self.record_head(mr["iid"], new)
                    if not skip and self.auto_pipelines:
                        self.new_pipeline(mr["iid"], new)
            if old != ZERO:
                pushed = set(self.server.commits(old, new))
                for mr in self.mrs.values():
                    if mr["state"] == "opened" and mr["target_branch"] == branch and mr["sha"] in pushed:
                        mr["state"] = "merged"
        self.offset = len(lines)

    def record_head(self, iid, sha):
        mr = self.mrs[iid]
        if mr["state"] == "opened":
            mr["sha"] = sha
            self.server.git("update-ref", f"refs/merge-requests/{iid}/head", sha)

    def new_pipeline(self, iid, sha):
        self.next_pipe += 1
        self.pipes[self.next_pipe] = {"id": self.next_pipe, "sha": sha, "status": "running", "mr": iid,
                                      "ref": f"refs/merge-requests/{iid}/head", "source": "merge_request_event"}
        return self.pipes[self.next_pipe]

    # test helpers -----------------------------------------------------------------------------

    def open_mr(self, name, files, assign=True, base="main", draft=False, fork=False):
        self.process()
        sha = self.server.commit_files(name, files, base=base)
        self.process()
        self.next_iid += 1
        iid = self.next_iid
        self.mrs[iid] = {"iid": iid, "state": "opened", "source_branch": name, "target_branch": "main",
                         "source_project_id": 99 if fork else PROJECT_ID, "target_project_id": PROJECT_ID,
                         "sha": None, "draft": draft, "author": {"id": AUTHOR_ID}, "title": name,
                         "assignees": [TRAIN_ID] if assign else [], "approved_by": []}
        self.record_head(iid, sha)
        if self.auto_pipelines:
            self.new_pipeline(iid, sha)
        return iid

    def push_to(self, iid, files):
        mr = self.mrs[iid]
        self.server.commit_files(mr["source_branch"], files, base=mr["source_branch"])
        self.process()

    def finish(self, sha=None, status=None, iid=None):
        """Finish running pipelines (optionally only those at sha or for merge request iid)."""
        for p in self.pipes.values():
            if p["status"] == "running" and (sha is None or p["sha"] == sha) and (iid is None or p["mr"] == iid):
                p["status"] = status or ("failed" if self.broken(p["sha"]) else "success")

    def broken(self, sha):
        files = set(self.server.git("ls-tree", "-r", "--name-only", sha).split("\n"))
        return "BROKEN" in files or any(f.startswith("conflicts-with-") and f[len("conflicts-with-"):] in files
                                        for f in files)

    def running(self):
        return [p for p in self.pipes.values() if p["status"] == "running"]

    def car_mrs(self):
        return [m for m in self.mrs.values() if m["source_branch"].startswith("merge-train/")]

    # REST -------------------------------------------------------------------------------------

    def transport(self, method, url, headers, body=None, timeout=30):
        parts = urllib.parse.urlsplit(url)
        path, query = parts.path, urllib.parse.parse_qs(parts.query)
        data = json.loads(body) if body else None
        problem = api_contract.validate(method, path, query, data, headers)
        if problem:
            return problem[0], problem[1].encode()
        path = path.removeprefix("/api/v4")
        self.calls.append((method, path, query, data))
        if method != "GET":
            self.writes.append((method, path, data))
        for (m, suffix), answer in list(self.fail_next.items()):
            if m == method and path.endswith(suffix):
                del self.fail_next[(m, suffix)]
                return answer[0], json.dumps(answer[1]).encode()
        self.process()
        if self.crash and self.crash[0] == method and path.endswith(self.crash[1]) and self.crash[2] == "before":
            self.crash = None
            raise Crash(f"crash before {method} {path}")
        status, out = self.route(method, path, query, data)
        if self.crash and self.crash[0] == method and path.endswith(self.crash[1]) and self.crash[2] == "after":
            self.crash = None
            raise Crash(f"crash after {method} {path}")
        return status, json.dumps(out).encode() if out is not None else b""

    def public(self, mr):
        return {"iid": mr["iid"], "state": mr["state"], "source_branch": mr["source_branch"],
                "target_branch": mr["target_branch"], "source_project_id": mr["source_project_id"],
                "target_project_id": mr["target_project_id"], "sha": mr["sha"], "draft": mr["draft"],
                "author": mr["author"], "title": mr["title"], "assignees": [{"id": a} for a in mr["assignees"]]}

    def route(self, method, path, query, data):
        q = {k: v[0] for k, v in query.items()}
        seg = path.split("/")
        if path == "/user":
            return 200, self.me
        if seg[2] != PROJECT_REF and path != "/user":
            return 404, {"message": "404 Project Not Found"}
        if path == f"/projects/{PROJECT_REF}":
            return 200, self.project
        if seg[3:5] == ["repository", "branches"]:
            branch = urllib.parse.unquote(seg[5])
            sha = self.server.head(f"refs/heads/{branch}")
            if method == "DELETE":
                if sha is None:
                    return 404, {"message": "404 Branch Not Found"}
                self.server.git("update-ref", "-d", f"refs/heads/{branch}")
                with open(self.server.path / "pushlog", "a") as log:
                    log.write(f"{sha} {ZERO} refs/heads/{branch} |\n")
                self.process()
                return 204, None
            return (200, {"name": branch, "commit": {"id": sha}}) if sha else (404, {"message": "404 Branch Not Found"})
        if path == f"/projects/{PROJECT_REF}/merge_requests":
            if method == "POST":
                if not self.server.head(f"refs/heads/{data['source_branch']}"):
                    return 400, {"message": ["Source branch does not exist"]}
                self.next_iid += 1
                iid = self.next_iid
                self.mrs[iid] = {"iid": iid, "state": "opened", "source_branch": data["source_branch"],
                                 "target_branch": data["target_branch"], "source_project_id": PROJECT_ID,
                                 "target_project_id": PROJECT_ID, "sha": None, "draft": False,
                                 "author": {"id": TRAIN_ID}, "title": data["title"], "assignees": [], "approved_by": []}
                self.record_head(iid, self.server.head(f"refs/heads/{data['source_branch']}"))
                if self.auto_pipelines:
                    self.new_pipeline(iid, self.mrs[iid]["sha"])  # AfterCreateService, async in GitLab
                return 201, self.public(self.mrs[iid])
            rows = [m for m in sorted(self.mrs.values(), key=lambda m: m["iid"])
                    if (q.get("state", "all") in ("all", m["state"]))
                    and q.get("target_branch", m["target_branch"]) == m["target_branch"]
                    and q.get("source_branch", m["source_branch"]) == m["source_branch"]
                    and ("assignee_id" not in q or int(q["assignee_id"]) in m["assignees"])]
            per, page = int(q.get("per_page", 20)), int(q.get("page", 1))
            return 200, [self.public(m) for m in rows[(page - 1) * per:page * per]]
        if seg[3] == "merge_requests":
            mr = self.mrs.get(int(seg[4]))
            if mr is None:
                return 404, {"message": "404 Not found"}
            rest = seg[5:]
            if not rest and method == "GET":
                return 200, self.public(mr)
            if not rest and method == "PUT":
                if data.get("state_event") == "close" and mr["state"] == "opened":
                    mr["state"] = "closed"
                if "assignee_ids" in data:
                    mr["assignees"] = [i for i in data["assignee_ids"] if i]
                return 200, self.public(mr)
            if rest == ["pipelines"] and method == "GET":
                return 200, [{k: p[k] for k in ("id", "sha", "status", "ref", "source")}
                             for p in sorted(self.pipes.values(), key=lambda p: -p["id"]) if p["mr"] == mr["iid"]]
            if rest == ["pipelines"] and method == "POST":
                return 201, self.new_pipeline(mr["iid"], mr["sha"])
            if rest == ["approvals"]:
                return 200, {"approved": bool(mr["approved_by"]),
                             "approved_by": [{"user": {"id": u}} for u in mr["approved_by"]]}
            if rest == ["notes"] and method == "GET":
                return 200, [{"id": n, "body": body, "author": {"id": TRAIN_ID}}
                             for n, (i, body) in reversed(list(enumerate(self.notes, 1))) if i == mr["iid"]]
            if rest == ["notes"]:
                self.notes.append((mr["iid"], data["body"]))
                return 201, {"id": len(self.notes), "body": data["body"]}
        if seg[3] == "pipelines" and seg[5:] == ["retry"]:
            p = self.pipes[int(seg[4])]
            p["retries"] = p.get("retries", 0) + 1
            if p["status"] == "failed":
                p["status"] = "running"  # retry_failed reruns the failed jobs in the same pipeline
            return 201, {k: p[k] for k in ("id", "sha", "status")}
        if seg[3] == "pipelines" and seg[5:] == ["cancel"]:
            p = self.pipes[int(seg[4])]
            if p["status"] == "running":
                p["status"] = "canceled"
            return 200, {k: p[k] for k in ("id", "sha", "status")}
        return 404, {"message": "404 Not found"}


class FakeKube:
    """The ConfigMap verbs ConfigMapStore uses, with resourceVersion compare-and-swap."""

    def __init__(self):
        self.objects, self.rv, self.puts = {}, 0, 0
        self.crash_after_save = None

    def transport(self, method, url, headers, body=None, timeout=30):
        path = urllib.parse.urlsplit(url).path
        assert path.startswith(f"/api/v1/namespaces/{NAMESPACE}/configmaps")
        name = path.rsplit("/", 1)[1]
        data = json.loads(body) if body else None
        if method == "GET":
            if name not in self.objects:
                return 404, b'{"kind":"Status","code":404}'
            return 200, json.dumps(self.objects[name]).encode()
        if method == "POST":
            name = data["metadata"]["name"]
            if name in self.objects:
                return 409, b'{"code":409}'
        elif method == "PUT":
            if name not in self.objects or data["metadata"].get("resourceVersion") != \
                    self.objects[name]["metadata"]["resourceVersion"]:
                return 409, b'{"code":409}'
        else:
            return 405, b""
        self.rv += 1
        data["metadata"]["resourceVersion"] = str(self.rv)
        self.objects[name] = data
        self.puts += 1
        if self.crash_after_save is not None:
            self.crash_after_save -= 1
            if self.crash_after_save == 0:
                self.crash_after_save = None
                raise Crash("crash after state write")
        return (201 if method == "POST" else 200), json.dumps(data).encode()

    def state(self):
        return json.loads(self.objects["ququ-fixture-state"]["data"]["state.json"])


class CrashingGit(mt.Git):
    """The real Git class, with a one-shot crash before or after a push."""

    crash = None  # ("push", ref suffix, "before"|"after")
    pushes = []

    def push(self, src, ref, expect, options=()):
        c = CrashingGit.crash
        if c and ref.endswith(c[1]) and c[2] == "before":
            CrashingGit.crash = None
            raise Crash(f"crash before push {ref}")
        result = super().push(src, ref, expect, options)
        CrashingGit.pushes.append((ref, src, expect, tuple(options), result[0]))
        if c and ref.endswith(c[1]) and c[2] == "after":
            CrashingGit.crash = None
            raise Crash(f"crash after push {ref}")
        return result


class World:
    def __init__(self, depth=3, **cfg):
        self.tmp = Path(tempfile.mkdtemp(prefix="merge-train-"))
        self.server = Server(self.tmp)
        self.gl = FakeGitLab(self.server)
        self.kube = FakeKube()
        self.cfg = mt.Config("http://gitlab.test", None, PROJECT, "main", TRAIN, depth=depth,
                             workdir=str(self.tmp / "work" / "repo"), git_url=f"file://{self.server.path}", **cfg)
        self.clock = [1_000_000]
        self.events = []
        CrashingGit.crash, CrashingGit.pushes = None, []

    def controller(self):
        store = mt.ConfigMapStore(NAMESPACE, "ququ-fixture-state", transport=self.kube.transport,
                                  api="https://kube.test", token_file=None, ca_file=None)
        git = CrashingGit(self.cfg)
        git.env["HOME"] = str(self.tmp)
        return mt.Controller(self.cfg, mt.GitLab(self.cfg, "token", transport=self.gl.transport), git, store,
                             now=lambda: self.clock[0], log=lambda **e: self.events.append(e))

    def tick(self, n=1):
        result = None
        for _ in range(n):
            self.clock[0] += 15
            result = self.controller().tick()
        return result

    def run_until(self, done, limit=40, between=None):
        for _ in range(limit):
            result = self.tick()
            if between:
                between(result)
            if done(result):
                return result
        raise AssertionError(f"not done after {limit} ticks; last {result}; state {self.state()}")

    def state(self):
        return self.kube.state() if self.kube.objects else None

    def main(self):
        return self.server.head("refs/heads/main")

    def outcomes(self):
        return [(h["mr"], h["outcome"]) for h in (self.state() or {"history": []})["history"]]

    def close(self):
        shutil.rmtree(self.tmp, ignore_errors=True)


def world(*args, **kwargs):
    w = World(*args, **kwargs)
    TESTS_CLEANUP.append(w)
    return w


TESTS_CLEANUP = []


def finishing(w):
    """between(): every running pipeline finishes, by its tree (BROKEN fails)."""
    return lambda result: w.gl.finish()


def idle(w):
    return lambda result: result == "idle" and not w.state()["cleanup"]


def assert_merged(w, *iids):
    for iid in iids:
        assert w.gl.mrs[iid]["state"] == "merged", (iid, w.gl.mrs[iid], w.outcomes())


# tests ------------------------------------------------------------------------------------------


def test_one_request_lands_the_exact_commit_it_tested():
    w = world()
    a = w.gl.open_mr("a", {"a.txt": "a\n"})
    head = w.gl.mrs[a]["sha"]
    w.gl.finish(iid=a)
    assert w.tick() == "testing"
    cars = w.gl.car_mrs()
    assert len(cars) == 1 and cars[0]["sha"] == head  # already on main: the car is the request's own commit
    w.gl.finish()
    w.run_until(idle(w))
    assert w.main() == head
    assert_merged(w, a)
    assert w.gl.car_mrs()[0]["state"] == "merged"
    assert w.server.head("refs/heads/merge-train/main/2") is None  # car branch cleaned up
    tested = [p for p in w.gl.pipes.values() if p["mr"] == cars[0]["iid"]]
    assert [p["sha"] for p in tested] == [w.main()] and tested[0]["status"] == "success"


def test_three_requests_are_tested_in_parallel_against_the_predicted_target():
    w = world()
    old_main = w.main()
    mrs = [w.gl.open_mr(n, {f"{n}.txt": n + "\n"}) for n in ("a", "b", "c")]
    w.gl.finish()
    assert w.tick() == "testing"
    cars = sorted(w.gl.car_mrs(), key=lambda m: m["iid"])
    assert len(cars) == 3
    running = [p for p in w.gl.running() if p["mr"] in {c["iid"] for c in cars}]
    assert len(running) == 3, "all three cars test at once"
    # car k = main + requests 1..k, in order, a linear chain on the current target
    heads = [c["sha"] for c in cars]
    assert w.server.git("rev-parse", f"{heads[0]}^") == old_main
    assert w.server.git("rev-parse", f"{heads[1]}^") == heads[0]
    assert w.server.git("rev-parse", f"{heads[2]}^") == heads[1]
    assert w.server.has_file(heads[2], "a.txt") and w.server.has_file(heads[2], "b.txt")
    assert [c["title"] for c in cars] == [f"Merge train car {s}: " + " ".join(f"!{i}" for i in mrs[:k])
                                          for s, k in ((4, 1), (5, 2), (6, 3))]
    w.gl.finish()
    w.run_until(idle(w))
    assert w.main() == heads[2], "the target is the commit the last car tested"
    assert_merged(w, *mrs)
    for iid, head in zip(mrs, heads):
        assert w.gl.mrs[iid]["sha"] == head  # each request ends at its tested, rebased commit
    pushes_to_main = [p for p in CrashingGit.pushes if p[0] == "refs/heads/main"]
    assert len(pushes_to_main) == 1 and pushes_to_main[0][2] == old_main, "one atomic push, leased on the old target"


def test_landing_does_not_start_pipelines_for_rebased_source_branches():
    w = world()
    mrs = [w.gl.open_mr(n, {f"{n}.txt": n}) for n in ("a", "b")]
    w.gl.finish()
    w.tick()
    before = len(w.gl.pipes)
    w.gl.finish()
    w.run_until(idle(w))
    assert len(w.gl.pipes) == before
    for ref, _, _, options, ok in CrashingGit.pushes:
        if ref != "refs/heads/main":
            assert options == ("ci.skip",) and ok


def test_a_failing_request_is_removed_and_the_train_rebuilt_without_it():
    w = world()
    a = w.gl.open_mr("a", {"a.txt": "a"})
    b = w.gl.open_mr("b", {"b.txt": "b", "conflicts-with-a.txt": "x"})  # passes alone, fails after a
    c = w.gl.open_mr("c", {"c.txt": "c"})
    w.gl.finish()
    assert w.gl.pipes[max(p for p in w.gl.pipes if w.gl.pipes[p]["mr"] == b)]["status"] == "success"
    w.tick()
    w.gl.finish()  # car 1 passes, cars 2 and 3 fail: both contain a and b
    w.run_until(idle(w), between=finishing(w))
    assert_merged(w, a, c)
    assert w.gl.mrs[b]["state"] == "opened" and w.gl.mrs[b]["assignees"] == [AUTHOR_ID]
    assert not w.server.has_file(w.main(), "b.txt") and w.server.has_file(w.main(), "c.txt")
    notes = [t for i, t in w.gl.notes if i == b]
    assert len(notes) == 1 and "its train car failed" in notes[0]
    assert (b, "stopped") in w.outcomes() and (c, "merged") in w.outcomes()
    assert not [p for p in w.gl.pipes.values() if p["status"] == "running"]


def test_a_failure_is_not_blamed_while_a_car_ahead_is_still_running():
    w = world()
    a = w.gl.open_mr("a", {"a.txt": "a", "conflicts-with-m.txt": "x"})
    b = w.gl.open_mr("b", {"b.txt": "b"})
    w.gl.finish()  # a passes alone; then main gains m.txt, which a breaks with
    w.server.commit_files("main", {"m.txt": "m"})
    w.tick()
    car1, car2 = sorted(w.gl.car_mrs(), key=lambda m: m["iid"])
    w.gl.finish(iid=car2["iid"])  # car 2 fails first, because it contains a
    assert w.tick() == "testing"
    assert w.gl.mrs[b]["assignees"] == [TRAIN_ID] and not w.gl.notes, "b is not blamed for a's failure"
    w.gl.finish(iid=car1["iid"])
    w.run_until(idle(w), between=finishing(w))
    assert w.gl.mrs[a]["state"] == "opened" and w.gl.mrs[a]["assignees"] == [AUTHOR_ID]
    assert_merged(w, b)
    assert [i for i, _ in w.gl.notes] == [a]


def test_the_train_never_exceeds_its_depth():
    w = world(depth=2)
    mrs = [w.gl.open_mr(n, {f"{n}.txt": n}) for n in "abcde"]
    w.gl.finish()
    peak = []

    def between(result):
        peak.append(len(w.state()["cars"]))
        w.gl.finish()

    w.run_until(idle(w), between=between)
    assert max(peak) == 2
    assert_merged(w, *mrs)
    assert [o for o in w.outcomes() if o[1] == "merged"] == [(i, "merged") for i in mrs], "landed in queue order"


def test_a_target_moved_outside_the_train_rebuilds_every_car():
    w = world()
    a = w.gl.open_mr("a", {"a.txt": "a"})
    b = w.gl.open_mr("b", {"b.txt": "b"})
    w.gl.finish()
    w.tick()
    first_cars = {m["iid"] for m in w.gl.car_mrs()}
    operator = w.server.commit_files("main", {"op.txt": "op"})
    w.tick(2)  # discarded on the first tick, cleaned up at the start of the next
    assert all(w.gl.mrs[i]["state"] == "closed" for i in first_cars), "old cars closed"
    old_runs = [p for p in w.gl.pipes.values() if p["mr"] in first_cars]
    assert old_runs and all(p["status"] == "canceled" for p in old_runs), "their running pipelines cancelled"
    w.gl.finish()
    w.run_until(idle(w), between=finishing(w))
    assert_merged(w, a, b)
    assert w.server.git("merge-base", "--is-ancestor", operator, w.main()) == ""


def test_a_request_pushed_to_in_the_train_is_requeued_and_waits_for_its_own_pipeline():
    w = world()
    a = w.gl.open_mr("a", {"a.txt": "a"})
    b = w.gl.open_mr("b", {"b.txt": "b"})
    w.gl.finish()
    w.tick()
    w.gl.push_to(a, {"a.txt": "a2"})
    w.tick()
    state = w.state()
    # a waits for its own pipeline on the new head; b is ready, so it is rebuilt without a
    assert [e["iid"] for e in state["queue"]] == [a] and [c["iid"] for c in state["cars"]] == [b]
    w.gl.finish(iid=a)  # a's own pipeline for its new head
    w.run_until(idle(w), between=finishing(w))
    assert_merged(w, a, b)
    assert w.server.file(w.main(), "a.txt") == "a2"


def test_a_request_unassigned_in_the_train_is_withdrawn_and_the_cars_behind_rebuilt():
    w = world()
    a = w.gl.open_mr("a", {"a.txt": "a"})
    b = w.gl.open_mr("b", {"b.txt": "b"})
    w.gl.finish()
    w.tick()
    w.gl.mrs[a]["assignees"] = []
    w.gl.finish()
    w.run_until(idle(w), between=finishing(w))
    assert w.gl.mrs[a]["state"] == "opened" and (a, "withdrawn") in w.outcomes()
    assert_merged(w, b)
    assert not w.server.has_file(w.main(), "a.txt")


def test_own_pipeline_gates_entry():
    w = world()
    a = w.gl.open_mr("a", {"a.txt": "a"})
    assert w.tick() == "waiting" and not w.gl.car_mrs(), "running own pipeline: waits"
    w.gl.finish(iid=a, status="failed")
    w.tick()
    assert w.gl.mrs[a]["assignees"] == [TRAIN_ID] and not w.gl.notes, "first failure: retried, not stopped"
    w.gl.finish(iid=a, status="failed")
    w.tick()
    assert w.gl.mrs[a]["assignees"] == [AUTHOR_ID] and "own pipeline" in w.gl.notes[0][1]
    assert "after one retry" in w.gl.notes[0][1]
    assert not w.gl.car_mrs()


def test_a_flaky_own_pipeline_is_retried_once_and_the_request_rides():
    w = world()
    a = w.gl.open_mr("a", {"a.txt": "a"})
    w.gl.finish(iid=a, status="failed")
    w.tick()
    pipe = max(p for p in w.gl.pipes if w.gl.pipes[p]["mr"] == a)
    assert w.gl.pipes[pipe]["retries"] == 1 and w.gl.pipes[pipe]["status"] == "running"
    w.run_until(idle(w), between=finishing(w))
    assert_merged(w, a)
    assert not w.gl.notes


def test_a_flaky_car_is_retried_once_and_lands():
    w = world()
    a = w.gl.open_mr("a", {"a.txt": "a"})
    b = w.gl.open_mr("b", {"b.txt": "b"})
    w.gl.finish()
    w.tick()
    car1 = min(w.gl.car_mrs(), key=lambda m: m["iid"])
    w.gl.finish(iid=car1["iid"], status="failed")  # a flake: the tree itself is fine
    w.tick()
    assert any(e.get("event") == "car-retried" for e in w.events)
    assert w.gl.mrs[a]["assignees"] == [TRAIN_ID] and not w.gl.notes
    w.run_until(idle(w), between=finishing(w))
    assert_merged(w, a, b)
    assert not w.gl.notes
    assert not [p for p in w.gl.pipes.values() if p.get("retries", 0) > 1], "never more than one retry"


def test_a_car_that_fails_its_retry_stops_its_request():
    w = world()
    a = w.gl.open_mr("a", {"a.txt": "a"})
    w.gl.finish()
    w.tick()
    car = w.gl.car_mrs()[0]
    w.gl.finish(iid=car["iid"], status="failed")
    w.tick()
    w.gl.finish(iid=car["iid"], status="failed")
    w.run_until(idle(w), between=finishing(w))
    assert w.gl.mrs[a]["state"] == "opened" and w.gl.mrs[a]["assignees"] == [AUTHOR_ID]
    notes = [t for i, t in w.gl.notes if i == a]
    assert len(notes) == 1 and "after one retry" in notes[0]


def test_conflict_with_the_target_stops():
    w = world()
    a = w.gl.open_mr("a", {"shared.txt": "one\nTWO-a\nthree\n"})
    w.server.commit_files("main", {"shared.txt": "one\nTWO-main\nthree\n"})
    w.gl.finish()
    w.tick()
    assert w.gl.mrs[a]["assignees"] == [AUTHOR_ID] and "conflicts with main" in w.gl.notes[0][1]


def test_conflict_with_a_request_ahead_waits_until_it_lands_then_stops_on_the_target():
    w = world()
    a = w.gl.open_mr("a", {"shared.txt": "one\nTWO-a\nthree\n"})
    b = w.gl.open_mr("b", {"shared.txt": "one\nTWO-b\nthree\n"})
    c = w.gl.open_mr("c", {"c.txt": "c"})
    w.gl.finish()
    w.tick()
    cars = w.state()["cars"]
    assert [car["iid"] for car in cars] == [a, c], "b is skipped, c is not held up by it"
    assert w.state()["queue"][0]["blocked_on"] == cars[0]["head"]
    assert not w.gl.notes
    w.gl.finish()
    w.run_until(idle(w), between=finishing(w))
    assert_merged(w, a, c)
    assert w.gl.mrs[b]["assignees"] == [AUTHOR_ID] and "conflicts with main" in w.gl.notes[0][1]


def test_a_request_blocked_on_the_last_car_is_retried_once_that_car_lands():
    """Live run 2026-12-01, fixture !32: blocked on the last car's head, which became main when the cars
    landed, so 'the base has not changed' held forever and the request sat queued."""
    w = world()
    a = w.gl.open_mr("a", {"shared.txt": "one\nTWO-a\nthree\n"})
    b = w.gl.open_mr("b", {"shared.txt": "one\nTWO-b\nthree\n"})
    c = w.gl.open_mr("c", {"c.txt": "c"})
    w.gl.finish()
    w.tick()
    w.tick()  # cars still testing: b is re-checked against car 2 and blocked on the last car's head
    cars = w.state()["cars"]
    assert w.state()["queue"][0]["blocked_on"] == cars[-1]["head"]
    w.gl.finish()
    w.run_until(lambda r: str(b) in w.state()["stopped"], between=finishing(w))
    assert_merged(w, a, c)
    assert w.gl.mrs[b]["assignees"] == [AUTHOR_ID] and "conflicts with main" in w.gl.notes[0][1]


def test_conflict_ahead_that_resolves_when_the_request_ahead_fails():
    w = world()
    a = w.gl.open_mr("a", {"shared.txt": "one\nTWO-a\nthree\n", "BROKEN": "x"})
    b = w.gl.open_mr("b", {"shared.txt": "one\nTWO-b\nthree\n"})
    w.gl.finish()
    w.run_until(idle(w), between=finishing(w))
    assert w.gl.mrs[a]["state"] == "opened" and w.gl.mrs[a]["assignees"] == [AUTHOR_ID]
    assert_merged(w, b)
    assert w.server.file(w.main(), "shared.txt") == "one\nTWO-b\nthree"


def test_gitlab_recording_heads_late_delays_the_target_push():
    w = world()
    w.gl.lag = 6
    a = w.gl.open_mr("a", {"a.txt": "a"})
    w.server.commit_files("main", {"m.txt": "m"})  # forces a rebase, so landing rewrites a's branch
    w.gl.finish()
    w.gl.lag = 0
    w.tick()
    w.gl.lag = 6
    w.gl.finish()
    results = []
    w.run_until(idle(w), between=lambda r: results.append(r))
    assert "landing" in results, "waited for GitLab to record the rebased head"
    assert_merged(w, a)


def test_head_never_recorded_aborts_landing_and_backs_off():
    w = world(sync_timeout=60)
    a = w.gl.open_mr("a", {"a.txt": "a"})
    w.server.commit_files("main", {"m.txt": "m"})
    w.gl.finish()
    w.tick()
    w.gl.lag = 10_000
    w.gl.finish()
    w.run_until(lambda r: r == "landing-aborted")
    assert w.main() != w.state()["cars"][0]["head"], "the target was never pushed"
    assert w.state()["retry_landing_at"] > w.clock[0]
    w.gl.lag = 0
    w.gl.pending = [(0, i, s) for _, i, s in w.gl.pending]
    w.run_until(idle(w), limit=80)
    assert_merged(w, a)


def test_draft_fork_and_approvals():
    w = world(required_approvals=1)
    d = w.gl.open_mr("d", {"d.txt": "d"}, draft=True)
    f = w.gl.open_mr("f", {"f.txt": "f"}, fork=True)
    p = w.gl.open_mr("p", {"p.txt": "p"})
    w.gl.finish()
    w.tick(2)
    assert w.gl.mrs[d]["assignees"] == [AUTHOR_ID] and w.gl.mrs[f]["assignees"] == [AUTHOR_ID]
    assert w.gl.mrs[p]["assignees"] == [TRAIN_ID] and not w.state()["cars"], "unapproved: stays queued"
    w.gl.mrs[p]["approved_by"] = [OPERATOR_ID]
    w.run_until(idle(w), between=finishing(w))
    assert_merged(w, p)


def test_a_request_marked_draft_in_the_train_stops():
    w = world()
    a = w.gl.open_mr("a", {"a.txt": "a"})
    w.gl.finish()
    w.tick()
    w.gl.mrs[a]["draft"] = True
    w.tick()
    assert w.gl.mrs[a]["assignees"] == [AUTHOR_ID] and not w.state()["cars"]


def test_car_merge_request_refused_while_gitlab_records_the_branch_is_retried():
    w = world()
    a = w.gl.open_mr("a", {"a.txt": "a"})
    w.gl.finish()
    w.gl.fail_next[("POST", "/merge_requests")] = (400, {"message": ["Source branch does not exist"]})
    w.tick()
    assert w.state()["cars"][0]["status"] == "building"
    w.gl.finish()
    w.run_until(idle(w), between=finishing(w))
    assert_merged(w, a)
    assert len(w.gl.car_mrs()) == 1


def test_a_car_pipeline_that_never_appears_is_requested_once_then_fails_the_car():
    w = world()
    a = w.gl.open_mr("a", {"a.txt": "a"})
    w.gl.finish()
    w.gl.auto_pipelines = False
    w.run_until(lambda r: any(e.get("event") == "pipeline-requested" for e in w.events), limit=60)
    requested = [x for x in w.gl.writes if x[0] == "POST" and x[1].endswith("/pipelines")]
    assert len(requested) == 1
    w.gl.pipes.clear()  # the requested pipeline vanished as well
    w.run_until(lambda r: r == "stopped", limit=60)
    assert w.gl.mrs[a]["assignees"] == [AUTHOR_ID] and "created no pipeline" in w.gl.notes[0][1]


def test_a_stopped_request_with_a_new_head_or_reassigned_is_a_new_request():
    w = world()
    b = w.gl.open_mr("b", {"BROKEN": "x"})
    w.gl.finish()
    w.run_until(lambda r: str(b) in w.state()["stopped"], between=finishing(w))
    w.tick()
    assert not w.state()["queue"]
    w.gl.push_to(b, {"BROKEN": None, "b.txt": "fixed"})
    w.gl.mrs[b]["assignees"] = [TRAIN_ID]
    w.gl.finish()
    w.run_until(idle(w), between=finishing(w))
    assert_merged(w, b)
    assert len(w.gl.notes) == 1


def scenario(w):
    """Three requests, the middle one broken; plus GitLab lag. The result every crash must reach."""
    a = w.gl.open_mr("a", {"a.txt": "a"})
    b = w.gl.open_mr("b", {"b.txt": "b", "conflicts-with-a.txt": "x"})
    c = w.gl.open_mr("c", {"c.txt": "c"})
    w.server.commit_files("main", {"m.txt": "m"})
    w.gl.finish()
    return a, b, c


def settle(w, limit=120):
    for _ in range(limit):
        try:
            result = w.tick()
        except Crash:
            continue
        w.gl.finish()
        if result == "idle" and not w.state()["cleanup"]:
            return
    raise AssertionError(f"did not settle: {w.state()}")


def assert_scenario_result(w, a, b, c):
    assert_merged(w, a, c)
    assert w.gl.mrs[b]["state"] == "opened" and w.gl.mrs[b]["assignees"] == [AUTHOR_ID]
    assert w.server.has_file(w.main(), "a.txt") and w.server.has_file(w.main(), "c.txt")
    assert not w.server.has_file(w.main(), "b.txt")
    assert len([t for i, t in w.gl.notes if i == b]) == 1, "reported exactly once"
    assert not [n for n in w.gl.notes if n[0] != b]
    assert not [m for m in w.gl.car_mrs() if m["state"] == "opened"]
    assert not [r for r in w.server.git("for-each-ref", "--format=%(refname)", "refs/heads/merge-train").split() if r]
    tested = {p["sha"] for p in w.gl.pipes.values() if p["status"] == "success"}
    assert w.main() in tested, "the target is a commit a car pipeline passed"


def test_crash_after_every_state_write_resumes_by_reconciling():
    baseline = world()
    args = scenario(baseline)
    settle(baseline)
    assert_scenario_result(baseline, *args)
    writes = baseline.kube.puts
    for n in range(1, writes + 1):
        w = world()
        args = scenario(w)
        w.kube.crash_after_save = n
        settle(w)
        assert_scenario_result(w, *args)


def test_crash_around_every_gitlab_write_and_push_resumes():
    points = [("POST", "/merge_requests", "after"), ("POST", "/notes", "after"), ("PUT", "", "before"),
              ("PUT", "", "after"), ("DELETE", "", "after")]
    pushes = [("push", "merge-train/main/5", "after"), ("push", "refs/heads/a", "after"),
              ("push", "refs/heads/main", "before"), ("push", "refs/heads/main", "after")]
    for point in points + pushes:
        w = world()
        args = scenario(w)
        if point[0] == "push":
            CrashingGit.crash = point
        else:
            w.gl.crash = point
        settle(w)
        assert_scenario_result(w, *args)
        assert CrashingGit.crash is None and w.gl.crash is None, f"{point} never fired"


def test_lost_workdir_rebuilds_from_gitlab():
    w = world()
    a = w.gl.open_mr("a", {"a.txt": "a"})
    b = w.gl.open_mr("b", {"b.txt": "b"})
    w.server.commit_files("main", {"m.txt": "m"})
    w.gl.finish()
    w.tick()
    shutil.rmtree(w.cfg.workdir)  # a pod restart loses the emptyDir clone
    w.gl.finish()
    w.run_until(idle(w), between=finishing(w))
    assert_merged(w, a, b)


def test_a_configured_project_id_is_cross_checked():
    w = world()
    w.cfg.project_id = PROJECT_ID + 1
    assert w.tick() == "halted" and "not 8" in w.state()["halted"]
    w.cfg.project_id = PROJECT_ID
    assert w.tick() == "idle"


def test_clone_lost_between_rewriting_sources_and_pushing_the_target():
    """A pod restart after the source branches were rewritten (landing phase sync or target) starts
    with no clone; the target push must still happen, from a fresh clone."""
    for phase in ("sync", "target"):
        w = world()
        a = w.gl.open_mr("a", {"a.txt": "a"})
        w.server.commit_files("main", {"m.txt": "m"})  # forces a rebase, so landing rewrites a's branch
        w.gl.finish()
        w.tick()
        w.gl.finish()
        if phase == "sync":
            w.gl.lag = 3  # GitLab records the rebased head late: the landing waits in sync
            w.run_until(lambda r: (w.state()["landing"] or {}).get("phase") == "sync")
        else:
            CrashingGit.crash = ("push", "refs/heads/main", "before")  # dies with phase target saved
            try:
                w.run_until(lambda r: False, limit=10)
            except Crash:
                pass
            assert w.state()["landing"]["phase"] == "target"
        shutil.rmtree(w.cfg.workdir)  # the new pod has no clone
        w.gl.lag = 0
        w.run_until(idle(w))
        assert_merged(w, a)
        assert w.main() == w.gl.mrs[a]["sha"]


def test_sigterm_stops_the_loop_between_ticks():
    """PID 1 ignores SIGTERM by default; the controller must stop on it, not run on beside its
    replacement until the grace period kills it."""
    import signal
    previous = signal.getsignal(signal.SIGTERM)
    try:
        stop = mt.stop_on_sigterm()
        assert not stop.is_set()
        os.kill(os.getpid(), signal.SIGTERM)
        assert stop.wait(5), "SIGTERM did not set the stop event"
    finally:
        signal.signal(signal.SIGTERM, previous)


def test_the_running_loop_exits_promptly_on_sigterm():
    """The real controller process, not the helper: started, ticking (every call fails fast against
    closed local ports), then SIGTERM. It must exit 0 within seconds, not run on for the grace period."""
    import signal
    tmp = Path(tempfile.mkdtemp(prefix="merge-train-sigterm-"))
    TESTS_CLEANUP.append(type("C", (), {"close": lambda self: shutil.rmtree(tmp, ignore_errors=True)})())
    (tmp / "token").write_text("t")
    env = dict(os.environ, TRAIN_ENABLED="true", GITLAB_URL="http://127.0.0.1:9", GITLAB_TOKEN_FILE=str(tmp / "token"),
               TRAIN_PROJECT_PATH="repos/fixture", TRAIN_USER=TRAIN, TRAIN_STATE_NAMESPACE=NAMESPACE,
               TRAIN_KUBE_API="http://127.0.0.1:9", TRAIN_WORKDIR=str(tmp / "repo"), TRAIN_POLL_SECONDS="60")
    proc = subprocess.Popen([sys.executable, "-I", str(HERE / "ququ.py")], env=env, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, text=True)
    try:
        first = proc.stdout.readline()
        assert '"event": "tick"' in first or '"event": "error"' in first, first
        proc.send_signal(signal.SIGTERM)
        # 20 s, not 5: a loaded CI runner timed 5 s out once. A process that ignores
        # SIGTERM still fails here, because it sits in its 60 s wait.
        out, _ = proc.communicate(timeout=20)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
    assert proc.returncode == 0, (proc.returncode, out)
    assert "stopped-by-sigterm" in out, out


def test_a_disabled_train_idles_without_reading_anything_until_sigterm():
    """TRAIN_ENABLED false keeps the replica Running: it logs `disabled` once, needs no token file
    and touches no API (both URLs are closed ports), and exits 0 on SIGTERM."""
    import signal
    env = dict(os.environ, TRAIN_ENABLED="false", TRAIN_FORGE="forgejo", FORGEJO_URL="http://127.0.0.1:9",
               FORGEJO_TOKEN_FILE="/nonexistent/token", TRAIN_REPO="youruser/your-repo",
               TRAIN_KUBE_API="http://127.0.0.1:9", TRAIN_POLL_SECONDS="1")
    proc = subprocess.Popen([sys.executable, "-I", str(HERE / "ququ.py")], env=env, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, text=True)
    try:
        first = json.loads(proc.stdout.readline())
        assert first["event"] == "disabled" and first["train"] == "youruser/your-repo", first
        time.sleep(2)
        assert proc.poll() is None, "a disabled train exited instead of idling"
        proc.send_signal(signal.SIGTERM)
        out, _ = proc.communicate(timeout=20)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
    assert proc.returncode == 0, (proc.returncode, out)
    assert [json.loads(line)["event"] for line in out.splitlines()] == ["stopped-by-sigterm"], out
    assert mt.narrate(first), first


def test_every_event_the_controller_logs_has_a_train_saying():
    """Run the scenario that exercises the most paths, then check QuQu narrates every event it logged.
    Queries key on `event` and the fields; `msg` only adds to them."""
    w = world()
    args = scenario(w)
    settle(w)
    assert_scenario_result(w, *args)
    seen = {e["event"] for e in w.events}
    assert {"enqueued", "car-built", "car-passed", "car-failed", "discarded", "stopped", "landing", "merged"} <= seen
    for event in w.events:
        said = mt.narrate(event)
        assert said, f"no saying for {event}"
        assert "{" not in said and "None" not in said, said
    assert set(mt.SAYINGS) >= seen - {"tick"}, f"events without a saying: {seen - set(mt.SAYINGS) - {'tick'}}"


def test_the_narrator_never_breaks_logging():
    assert mt.narrate({"event": "merged"}) is None          # missing field: no msg, no exception
    assert mt.narrate({"event": "no-such-event"}) is None
    assert mt.narrate({"event": "tick", "result": "no-such-result"}) is None
    import io
    import contextlib
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        mt.emit(event="merged", mr=1, head="a" * 40)
    line = json.loads(out.getvalue())
    assert line["event"] == "merged" and line["mr"] == 1 and line["head"] == "a" * 40
    assert line["msg"] == "!1 has reached its destination. Thank you for travelling with QuQu."


def test_ticks_rotate_their_sayings_and_name_the_counts():
    idle = {mt.narrate({"event": "tick", "result": "idle", "beat": b}) for b in range(len(mt.TICK_SAYINGS["idle"]))}
    assert len(idle) == len(mt.TICK_SAYINGS["idle"]) > 1
    busy = mt.narrate({"event": "tick", "result": "testing", "beat": 0, "cars": 1, "queue": 2})
    assert "1 car on" in busy and "2 waiting" in busy


def test_the_heartbeat_logs_changes_at_once_and_sameness_every_ten_minutes():
    times = iter([0, 15, 30, 45, 600, 615, 1215])
    beat = mt.Heartbeat(600, clock=lambda: next(times))
    results = ["idle", "idle", "idle", "testing", "testing", "testing", "testing"]
    assert [beat.due(r) for r in results] == [True, False, False, True, False, False, True]
    assert beat.beats == 3


def test_two_controllers_cannot_both_write():
    w = world()
    w.gl.open_mr("a", {"a.txt": "a"})
    first, second = w.controller(), w.controller()
    first.state, first.version = first.store.load()
    second.state, second.version = second.store.load()
    first.state["seq"] = 1
    first.commit()
    second.state["seq"] = 2
    try:
        second.commit()
    except mt.StoreConflict:
        pass
    else:
        raise AssertionError("second writer was not refused")


def test_file_store_cas_round_trip_and_conflict():
    root = tempfile.mkdtemp(prefix="ququ-filestore-")
    try:
        store = mt.FileStore(root + "/state.json")
        state, version = store.load()
        assert state == mt.empty_state() and version is None
        state["seq"] = 7
        assert store.save(state, None) == 1
        again, version = store.load()
        assert again["seq"] == 7 and version == 1
        rival, rival_version = mt.FileStore(root + "/state.json").load()
        state["seq"] = 8
        store.save(state, version)
        rival["seq"] = 9
        try:
            mt.FileStore(root + "/state.json").save(rival, rival_version)
        except mt.StoreConflict:
            pass
        else:
            raise AssertionError("a stale writer was accepted")
        final, version = store.load()
        assert final["seq"] == 8 and version == 2
        with open(root + "/state.json", "w") as h:
            json.dump({"version": 1, "state": {**mt.empty_state(), "version": 99}}, h)
        try:
            store.load()
        except mt.Halt:
            pass
        else:
            raise AssertionError("a foreign state version was accepted")
    finally:
        shutil.rmtree(root, ignore_errors=True)


def test_preflight_halts_without_acting():
    for change, word in ((lambda gl: gl.me.update(username="someone"), "is not the active"),
                         (lambda gl: gl.project.update(merge_method="merge"), "not ff"),
                         (lambda gl: gl.project.update(path_with_namespace="repos/other"), "reads as repos/other")):
        w = world()
        w.gl.open_mr("a", {"a.txt": "a"})
        w.gl.finish()
        change(w.gl)
        assert w.tick() == "halted"
        assert word in w.state()["halted"]
        assert not [x for x in w.gl.writes], "nothing written to GitLab"


def test_a_standing_halt_is_logged_once_and_its_clearing_once():
    w = world()
    w.gl.project["merge_method"] = "merge"
    for _ in range(5):
        assert w.tick() == "halted"
    halts = [e for e in w.events if e["event"] == "halted"]
    assert len(halts) == 1 and "not ff" in halts[0]["reason"]
    w.gl.project["merge_method"] = "ff"
    assert w.tick() == "idle"
    assert [e["event"] for e in w.events if e["event"] in ("halted", "unhalted")] == ["halted", "unhalted"]
    assert mt.narrate([e for e in w.events if e["event"] == "unhalted"][0]).startswith("Green signal at last")


def test_configuration_refuses_bad_depths_and_listed_targets():
    for kwargs in ({"depth": 0}, {"depth": 11}, {"required_approvals": -1}):
        args = {"url": "http://x", "project_id": 1, "project_path": "repos/fixture", "target_branch": "main",
                "train_user": TRAIN, **kwargs}
        try:
            mt.Config(**args)
        except ValueError:
            continue
        raise AssertionError(f"accepted {kwargs}")
    previous = set(mt.REFUSED_TARGETS)
    try:
        mt.REFUSED_TARGETS.add(("repos/fixture", "main"))
        try:
            mt.Config("http://x", 1, "repos/fixture", "main", TRAIN)
        except ValueError:
            pass
        else:
            raise AssertionError("a listed target was accepted")
    finally:
        mt.REFUSED_TARGETS.clear()
        mt.REFUSED_TARGETS.update(previous)


def test_disabled_unless_explicitly_enabled():
    lines = []
    original = print
    try:
        import builtins
        builtins.print = lambda *a, **k: lines.append(" ".join(map(str, a)))
        # The subcommands return at once; the loop idles instead (the test above).
        assert mt.main(["ququ.py", "status"], {}) == 0
        assert mt.main(["ququ.py", "once"], {"TRAIN_ENABLED": "yes"}) == 0
    finally:
        builtins.print = original
    assert len(lines) == 2 and all("doing nothing" in line for line in lines)


def test_credentials_stay_out_of_argv_and_the_clone_config():
    cfg = mt.Config("http://gitlab.test", 1, "repos/fixture", "main", TRAIN, workdir="/tmp/x/repo")
    seen = []
    git = mt.Git(cfg, token="s3cret", runner=lambda argv, **kw: seen.append((argv, kw)) or
                 subprocess.CompletedProcess(argv, 0, "", ""))
    git.push("abc", "refs/heads/main", "def")
    argv, kw = seen[0]
    assert "s3cret" not in " ".join(argv)
    assert any("Authorization: Basic" in v for k, v in kw["env"].items() if k.startswith("GIT_CONFIG_VALUE"))
    assert argv[-3:] == ["--force-with-lease=refs/heads/main:def", "origin", "abc:refs/heads/main"][-3:] or \
        "--force-with-lease=refs/heads/main:def" in argv


def test_every_call_matched_the_wire_contract():
    """The fake refuses anything outside api_contract.py, so a test passing means every call matched.
    This one checks the contract itself refuses what GitLab refuses."""
    headers = {"PRIVATE-TOKEN": "t"}
    v = api_contract.validate
    assert v("GET", "/api/v4/projects/7/merge_requests", {"per_page": ["101"]}, None, headers)[0] == 400
    assert v("GET", "/api/v4/projects/7/merge_requests", {"state": ["open"]}, None, headers)[0] == 400
    assert v("PUT", "/api/v4/projects/7/merge_requests/3", {}, {}, headers)[0] == 400
    assert v("PUT", "/api/v4/projects/7/merge_requests/3", {}, {"state_event": "merge"}, headers)[0] == 400
    assert v("POST", "/api/v4/projects/7/merge_requests", {}, {"source_branch": "x"}, headers)[0] == 400
    assert v("POST", "/api/v4/projects/7/merge_requests/3/merge", {}, None, headers)[0] == 404
    assert v("GET", "/api/v4/user", {}, None, {})[0] == 401
    assert v("GET", "/api/v4/projects/7/repository/branches/merge-train%2Fmain%2F4", {}, None, headers) is None
    assert v("GET", "/api/v4/projects/repos%2Ffixture/merge_requests/3", {}, None, headers) is None
    assert v("GET", "/api/v4/projects/repos/fixture/merge_requests/3", {}, None, headers)[0] == 404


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
            while TESTS_CLEANUP:
                TESTS_CLEANUP.pop().close()
    print(f"{len(tests) - failed if not only else 'selected'} passed, {failed} failed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
