"""Live acceptance of the merge train on its fixture repository. Asserts outcomes; exits 1 on any failure.

The live counterpart of test_ququ.py and test_ququ_forgejo.py, from the 2026-12-01 rounds that found three
bugs the fake GitLab could not reach. Run it before a cutover, after a forge upgrade, and after any change to
ququ.py:

    python3 live_acceptance.py [scenario ...]
    TRAIN_FORGE=forgejo python3 live_acceptance.py [scenario ...]

Scenarios (default: all but restart): refused, combo, push, unassign, main, conflict, restart.

- refused: a commit no pipeline ran on, pushed straight to main, is refused by the tested-commit hook
  (a server-side tested-commit hook on your forge), and main
  does not move.
- combo: x, y, z where y passes alone and fails after x. Three cars test at once; y is blamed only after
  x's car passes, handed back once; x and z land.
- push: a request is pushed to mid-train. It re-enters after its own pipeline; main has its new content.
- unassign: a request is unassigned mid-train. It is withdrawn silently; the rest land.
- main: main is moved by hand mid-train, to a tested commit (the hook refuses any other). Every car is
  rebuilt on it; the requests land on top of it.
- conflict: q, r conflict with each other, s does not. r waits, q and s land, then r is handed back for
  conflicting with main (the blocked-on-a-landed-car bug).
- restart: one request needing a rebase, with the operator deleting the pod during the landing's sync step
  (the lost-clone bug). Needs the operator; the script prints the command and waits.

GitLab (the default, TRAIN_FORGE unset or gitlab) trains the fixture project (GITLAB_FIXTURE_PROJECT)
with Deployment ququ-fixture. It needs GITLAB_URL answering for an identity that can push to the
fixture.

Forgejo (TRAIN_FORGE=forgejo) trains the fixture repository (FORGEJO_FIXTURE_REPO) with Deployment
ququ-fixture. It needs FORGEJO_URL (a port-forward or service address) and
FORGEJO_TOKEN_FOR_ACCEPTANCE, the token of the acceptance bot user on the fixture repository.
What differs there:
- a request is a pull request opened through the API and assigned to the bot at creation;
- a car's pipeline is the push runs on its branch, read from /actions/runs, since a car has no request;
- a hand move of main must be the tip of a merge-train/main/* branch whose push runs passed, because that is
  the Forgejo hook's rule. The `main` and `restart` scenarios push the hand commit to
  merge-train/main/acc-<run>-<name>, wait for its runs, move main to it and delete the branch.

Both need kubectl read access to the ququ namespace. The script writes to the fixture only and refuses to
start if the controller is configured for anything else. Every branch and file it creates is named after the
run, so runs never collide and the fixture's main only grows.
"""
import base64
import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

NS = "ququ"
RUN = time.strftime("%m%d%H%M%S")
# Seconds per wait. Forgejo's runner is shared with the shadow CI, so a car can queue far longer there.
TIMEOUT = int(os.environ.get("TRAIN_ACCEPTANCE_TIMEOUT", "1200"))


class Failed(AssertionError):
    pass


def kubectl(*args):
    return subprocess.run(["kubectl", "-n", NS, *args], check=True, capture_output=True, text=True).stdout


def log(*a):
    print(time.strftime("%H:%M:%S"), *a, flush=True)


def check(cond, message):
    if not cond:
        raise Failed(message)
    log("  ok:", message)


def http_json(method, url, headers, data=None):
    req = urllib.request.Request(url, method=method, headers={"Content-Type": "application/json", **headers},
                                 data=json.dumps(data).encode() if data is not None else None)
    with urllib.request.urlopen(req, timeout=30) as r:
        raw = r.read()
        return json.loads(raw) if raw else None


class GitLabFixture:
    """The fixture project on GitLab, trained by Deployment ququ-fixture."""

    project = os.environ.get("GITLAB_FIXTURE_PROJECT", "yourgroup/merge-train-fixture")
    deployment = "ququ-fixture"
    state_configmap = "ququ-fixture-state"
    pod_label = "ququ-fixture"
    train_user = os.environ.get("GITLAB_FIXTURE_TRAIN_USER", "your-train-bot")
    # The main-tested-commit hook's refusal text.
    refusal = "no pipeline passed on"
    # A hand commit is tested by an unassigned request's own pipeline (the hook accepts any tested commit).
    hand_prefix = "acc-"

    def __init__(self, request=http_json):
        self.base = os.environ.get("GITLAB_URL", "").rstrip("/")
        self.http = request
        self.pref = f"/projects/{urllib.parse.quote(self.project, safe='')}"

    def api(self, method, path, data=None):
        headers = {}
        if os.environ.get("GITLAB_TOKEN_FOR_ACCEPTANCE"):
            headers["PRIVATE-TOKEN"] = os.environ["GITLAB_TOKEN_FOR_ACCEPTANCE"]
        return self.http(method, self.base + "/api/v4" + path, headers, data)

    def clone_url(self):
        return f"{self.base}/{self.project}.git"

    def git_env(self):
        return {}

    def check_deployment(self, values):
        if values.get("TRAIN_PROJECT_PATH") != self.project:
            return f"the controller trains {values.get('TRAIN_PROJECT_PATH')}, not {self.project}"
        if values.get("TRAIN_USER") != self.train_user:
            return f"the controller runs as {values.get('TRAIN_USER')}, not {self.train_user}; update this script"
        return None

    def open_request(self, repo, branch, title, assign):
        options = ["-o", "merge_request.create", "-o", "merge_request.target=main", "-o", f"merge_request.title={title}"]
        if assign:
            options += ["-o", f"merge_request.assign={self.train_user}"]
        repo.git("push", "-q", "origin", branch, *options)
        for _ in range(20):
            rows = self.api("GET", f"{self.pref}/merge_requests?source_branch={branch}")
            if rows:
                return rows[0]["iid"]
            time.sleep(1)
        raise Failed(f"merge request for {branch} never appeared")

    def start_hand(self, repo, branch, title):
        self.open_request(repo, branch, title, assign=False)

    def source_branch(self, iid):
        return self.api("GET", f"{self.pref}/merge_requests/{iid}")["source_branch"]

    def request(self, iid):
        m = self.api("GET", f"{self.pref}/merge_requests/{iid}")
        return {"state": m["state"], "assignees": [a["id"] for a in m["assignees"]], "author": m["author"]["id"]}

    def notes(self, iid):
        return [n["body"] for n in self.api("GET", f"{self.pref}/merge_requests/{iid}/notes?per_page=100")
                if not n["system"]]

    def unassign(self, iid):
        self.api("PUT", f"{self.pref}/merge_requests/{iid}", {"assignee_ids": []})

    def hand_status(self, branch, sha):
        """The status of the hand commit's own pipeline: success, failed, or None while unknown or running."""
        iids = [m["iid"] for m in self.api("GET", f"{self.pref}/merge_requests?source_branch={branch}")]
        runs = self.api("GET", f"{self.pref}/merge_requests/{iids[0]}/pipelines") if iids else []
        status = next((p["status"] for p in runs if p["sha"] == sha), None)
        return status if status in ("success", "failed", "canceled", "skipped") else None

    def car_branches(self):
        return [b["name"] for b in self.api("GET", f"{self.pref}/repository/branches?search=merge-train")]

    def main_head(self):
        return self.api("GET", f"{self.pref}/repository/branches/main")["commit"]["id"]

    def car_passed(self, landed):
        runs = self.api("GET", f"{self.pref}/merge_requests/{landed['car_mr']}/pipelines")
        return any(p["sha"] == landed["head"] and p["status"] == "success" for p in runs)

    def after_hand_push(self, repo, branch):
        pass


class ForgejoFixture:
    """The fixture repository on Forgejo, trained by Deployment ququ-fixture."""

    repo_path = os.environ.get("FORGEJO_FIXTURE_REPO", "youruser/merge-train-fixture")
    deployment = "ququ-fixture"
    state_configmap = "ququ-fixture-state"
    pod_label = "ququ-fixture"
    train_user = "ququ"
    # tested-commit-hook.sh refuses with "<branch> in <repo> moves only to a tested commit".
    refusal = "moves only to a tested commit"
    # The hook accepts only the tip of a merge-train/main/* branch whose push runs passed.
    hand_prefix = "merge-train/main/acc-"
    PAGE = 50

    def __init__(self, request=http_json):
        self.base = os.environ.get("FORGEJO_URL", "").rstrip("/")
        self.token = os.environ.get("FORGEJO_TOKEN_FOR_ACCEPTANCE", "")
        self.http = request
        self.pref = "/repos/" + self.repo_path
        self._login = None

    def api(self, method, path, data=None):
        return self.http(method, self.base + "/api/v1" + path, {"Authorization": f"token {self.token}"}, data)

    def login(self):
        if self._login is None:
            self._login = self.api("GET", "/user")["login"]
        return self._login

    def clone_url(self):
        return f"{self.base}/{self.repo_path}.git"

    def git_env(self):
        """Credentials for git over HTTP through GIT_CONFIG_* entries, never argv, as ququ.py does."""
        basic = base64.b64encode(f"{self.login()}:{self.token}".encode()).decode()
        return {"GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": "http.extraHeader",
                "GIT_CONFIG_VALUE_0": f"Authorization: Basic {basic}", "GIT_TERMINAL_PROMPT": "0"}

    def check_deployment(self, values):
        if values.get("TRAIN_FORGE") != "forgejo" or values.get("TRAIN_REPO") != self.repo_path:
            return (f"the controller trains {values.get('TRAIN_FORGE')} {values.get('TRAIN_REPO')}, "
                    f"not forgejo {self.repo_path}")
        if values.get("TRAIN_USER") != self.train_user:
            return f"the controller runs as {values.get('TRAIN_USER')}, not {self.train_user}; update this script"
        return None

    def open_request(self, repo, branch, title, assign):
        repo.git("push", "-q", "origin", branch)
        body = {"head": branch, "base": "main", "title": title}
        if assign:
            body["assignees"] = [self.train_user]
        for attempt in range(10):
            try:
                return self.api("POST", f"{self.pref}/pulls", body)["number"]
            except urllib.error.HTTPError as error:
                # Forgejo can answer 404 or 422 for a branch it has not finished recording.
                if error.code not in (404, 422) or attempt == 9:
                    raise Failed(f"pull request for {branch} was refused: HTTP {error.code}") from error
                time.sleep(1)

    def start_hand(self, repo, branch, title):
        # The branch push starts the car workflow (on: push: branches: [merge-train/**]).
        repo.git("push", "-q", "origin", branch)

    def source_branch(self, iid):
        return self.api("GET", f"{self.pref}/pulls/{iid}")["head"]["ref"]

    def request(self, iid):
        p = self.api("GET", f"{self.pref}/pulls/{iid}")
        state = "merged" if p.get("merged") else ("opened" if p["state"] == "open" else "closed")
        return {"state": state, "assignees": [a["id"] for a in p.get("assignees") or []], "author": p["user"]["id"]}

    def notes(self, iid):
        # ListIssueComments returns comments only, no system events.
        return [c["body"] for c in self.api("GET", f"{self.pref}/issues/{iid}/comments")]

    def unassign(self, iid):
        # EditIssue replaces the assignees whenever the key is present, so [] clears them.
        self.api("PATCH", f"{self.pref}/issues/{iid}", {"assignees": []})

    def run_status(self, branch, sha):
        """The push runs on a branch for one commit, folded as ququ.py does: newest run per workflow;
        failed if any failed or was cancelled, None while any is unfinished or none exists, else success."""
        query = urllib.parse.urlencode({"event": "push", "ref": f"refs/heads/{branch}", "head_sha": sha,
                                        "limit": self.PAGE})
        newest = {}
        for run in self.api("GET", f"{self.pref}/actions/runs?{query}").get("workflow_runs") or []:
            key = run.get("workflow_id") or ""
            if key not in newest or run["id"] > newest[key]["id"]:
                newest[key] = run
        statuses = [r.get("status") for r in newest.values()]
        if any(s in ("failure", "cancelled") for s in statuses):
            return "failed"
        counted = [s for s in statuses if s != "skipped"]
        if not counted or any(s != "success" for s in counted):
            return None
        return "success"

    def hand_status(self, branch, sha):
        return self.run_status(branch, sha)

    def car_branches(self):
        out, page = [], 1
        while True:
            rows = self.api("GET", f"{self.pref}/branches?page={page}&limit={self.PAGE}")
            out += [b["name"] for b in rows if b["name"].startswith("merge-train/")]
            if len(rows) < self.PAGE:
                return out
            page += 1

    def main_head(self):
        return self.api("GET", f"{self.pref}/branches/main")["commit"]["id"]

    def car_passed(self, landed):
        return self.run_status(f"merge-train/main/{landed['car']}", landed["head"]) == "success"

    def after_hand_push(self, repo, branch):
        # The hand branch looks like a car; leaving it would fail "no car branches left".
        repo.git("push", "-q", "origin", "--delete", branch)


def fixture_for(forge):
    if forge == "gitlab":
        return GitLabFixture()
    if forge == "forgejo":
        return ForgejoFixture()
    raise SystemExit(f"TRAIN_FORGE={forge}: choose gitlab or forgejo")


FIXTURE = fixture_for(os.environ.get("TRAIN_FORGE", "gitlab"))


def state():
    return json.loads(kubectl("get", "configmap", FIXTURE.state_configmap, "-o", "jsonpath={.data.state\\.json}"))


class Repo:
    def __init__(self, fixture):
        self.fixture = fixture
        self.env = dict(os.environ, **fixture.git_env())
        self.dir = tempfile.mkdtemp(prefix="train-acceptance-")
        subprocess.run(["git", "clone", "-q", fixture.clone_url(), self.dir], check=True, capture_output=True,
                       env=self.env)

    def run(self, *a):
        return subprocess.run(["git", "-C", self.dir, "-c", "user.name=train-acceptance",
                               "-c", "user.email=train-acceptance@noreply.invalid", *a],
                              capture_output=True, text=True, env=self.env)

    def git(self, *a):
        result = self.run(*a)
        if result.returncode != 0:
            raise Failed(f"git {a[0]} failed: {(result.stderr or result.stdout).strip()[-400:]}")
        return result.stdout.strip()

    def commit(self, branch, files, base="origin/main", message=None):
        self.git("fetch", "-q", "origin")
        self.git("checkout", "-q", "-B", branch, base)
        for name, content in files.items():
            with open(os.path.join(self.dir, name), "w") as h:
                h.write(content)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", message or f"acceptance {RUN}: {branch}")
        return self.git("rev-parse", "HEAD")

    def open_mr(self, name, files, base="origin/main"):
        branch = f"acc-{RUN}-{name}"
        self.commit(branch, files, base)
        iid = self.fixture.open_request(self, branch, f"acceptance {RUN} {name}", assign=True)
        log("opened", name, f"!{iid}")
        return iid

    def push_to(self, iid, files):
        branch = self.fixture.source_branch(iid)
        self.commit(branch, files, base=f"origin/{branch}")
        self.git("push", "-q", "origin", branch)

    def start_tested(self, files, name):
        """Start the pipeline that makes a hand commit tested: an unassigned request's own pipeline on
        GitLab, the push runs of a car-named branch on Forgejo."""
        branch = f"{self.fixture.hand_prefix}{RUN}-{name}"
        sha = self.commit(branch, files)
        self.fixture.start_hand(self, branch, f"acceptance {RUN} {name} (moved to main by hand)")
        return branch, sha

    def wait_tested(self, branch, sha):
        end = time.time() + TIMEOUT
        while time.time() < end:
            status = self.fixture.hand_status(branch, sha)
            if status == "success":
                return
            if status is not None:
                raise Failed(f"the hand commit's own pipeline {status}")
            time.sleep(3)
        raise Failed("the hand commit's pipeline did not finish")

    def push_sha_to_main(self, sha, branch=None):
        result = self.run("push", "origin", f"{sha}:refs/heads/main")
        if result.returncode != 0:
            raise Failed(f"moving main by hand to tested {sha[:10]} was refused: {result.stderr.strip()[-300:]}")
        if branch:
            self.fixture.after_hand_push(self, branch)

    def push_main(self, files, name="hand"):
        """Move main by hand with a tested commit: the tested-commit hook refuses any other."""
        branch, sha = self.start_tested(files, name)
        self.wait_tested(branch, sha)
        self.push_sha_to_main(sha, branch)
        return sha

    def push_untested_main(self, files):
        """(ok, output) of pushing a commit no pipeline ran on straight to main."""
        sha = self.commit(f"acc-{RUN}-untested", files)
        result = self.run("push", "origin", f"{sha}:refs/heads/main")
        return result.returncode == 0, result.stdout + result.stderr

    def main_has(self, name):
        self.git("fetch", "-q", "origin")
        return name in self.git("ls-tree", "--name-only", "origin/main").split("\n")

    def main_file(self, name):
        self.git("fetch", "-q", "origin")
        return self.git("show", f"origin/main:{name}")

    def main_contains(self, sha):
        self.git("fetch", "-q", "origin")
        return self.run("merge-base", "--is-ancestor", sha, "origin/main").returncode == 0


def wait(desc, cond, limit=TIMEOUT):
    end = time.time() + limit
    while time.time() < end:
        s = state()
        if cond(s):
            log("reached:", desc)
            return s
        time.sleep(2)
    raise Failed(f"timed out waiting for {desc}; cars {[(c['iid'], c['status']) for c in state()['cars']]}")


def testing(*iids):
    """Every one of iids rides a testing car, in any order: the train skips a request whose own pipeline
    has not passed yet, so cars follow pipeline completion, not the order the requests were opened."""
    return lambda s: set(iids) <= {c["iid"] for c in s["cars"] if c["status"] == "testing"}


def settled(*iids):
    """Every request has a final outcome and the train is idle with nothing left to clean up."""
    def cond(s):
        final = {h["mr"] for h in s["history"] if h["outcome"] in ("merged", "stopped", "withdrawn")}
        return set(iids) <= final and not s["cars"] and not s["landing"] and not s["cleanup"] and \
            not {e["iid"] for e in s["queue"]} & set(iids)
    return cond


def mr(iid):
    return FIXTURE.request(iid)


def notes(iid):
    return FIXTURE.notes(iid)


def merged(*iids):
    for iid in iids:
        check(mr(iid)["state"] == "merged", f"!{iid} merged")


def handed_back(iid, words):
    m = mr(iid)
    check(m["state"] == "opened" and m["assignees"] == [m["author"]], f"!{iid} open and assigned back to its author")
    said = [n for n in notes(iid) if n.startswith("Merge train stopped")]
    check(len(said) == 1 and words in said[0], f"!{iid} has exactly one stop note saying '{words}'")


def common(repo, iids):
    check(not FIXTURE.car_branches(), "no car branches left")
    main = FIXTURE.main_head()
    s = state()
    landed = [h for h in s["history"] if h["mr"] in iids and h["outcome"] == "merged"]
    if landed:
        check(any(h["target"] == main for h in landed), "main is the commit the last landing's car tested")
        for h in landed:
            check(FIXTURE.car_passed(h), f"!{h['mr']}'s car pipeline passed on {h['head'][:10]}")
    check(not s["halted"], "train not halted")


def combo(repo):
    x = repo.open_mr("x", {f"x-{RUN}.txt": "x\n"})
    y = repo.open_mr("y", {f"y-{RUN}.txt": "y\n", f"conflicts-with-x-{RUN}.txt": "y\n"})
    z = repo.open_mr("z", {f"z-{RUN}.txt": "z\n"})
    s = wait("three cars testing at once", testing(x, y, z))
    # x and y fail only together, so whichever rides ahead lands and the one behind is handed back.
    order = [c["iid"] for c in s["cars"] if c["status"] == "testing"]
    (ahead, name_a), (behind, name_b) = sorted([(x, "x"), (y, "y")], key=lambda r: order.index(r[0]))
    log(f"!{ahead} ({name_a}) rides ahead of !{behind} ({name_b})")
    wait("settled", settled(x, y, z))
    merged(ahead, z)
    handed_back(behind, "its train car failed")
    check(repo.main_has(f"{name_a}-{RUN}.txt"), f"{name_a}'s change is on main")
    check(not repo.main_has(f"{name_b}-{RUN}.txt"), f"{name_b}'s change is not on main")
    common(repo, [x, y, z])


def push(repo):
    e = repo.open_mr("e", {f"e-{RUN}.txt": "e\n"})
    f = repo.open_mr("f", {f"f-{RUN}.txt": "f1\n"})
    g = repo.open_mr("g", {f"g-{RUN}.txt": "g\n"})
    wait("three cars testing", testing(e, f, g))
    repo.push_to(f, {f"f-{RUN}.txt": "f2\n"})
    log("pushed to", f"!{f}")
    wait("settled", settled(e, f, g))
    merged(e, f, g)
    check(repo.main_file(f"f-{RUN}.txt") == "f2", "main has the pushed content, not the tested-before-push one")
    common(repo, [e, f, g])


def unassign(repo):
    i = repo.open_mr("i", {f"i-{RUN}.txt": "i\n"})
    j = repo.open_mr("j", {f"j-{RUN}.txt": "j\n"})
    k = repo.open_mr("k", {f"k-{RUN}.txt": "k\n"})
    wait("three cars testing", testing(i, j, k))
    FIXTURE.unassign(j)
    log("unassigned", f"!{j}")
    wait("settled", settled(i, j, k))
    merged(i, k)
    m = mr(j)
    check(m["state"] == "opened" and not m["assignees"] and not notes(j), f"!{j} withdrawn silently, left open")
    check(not repo.main_has(f"j-{RUN}.txt"), "the unassigned change is not on main")
    common(repo, [i, j, k])


def main_moved(repo):
    # The hand commit's own pipeline runs alongside the requests', so it is tested before the cars land.
    branch, hand = repo.start_tested({f"hand-{RUN}.txt": "pushed by hand\n"}, "hand")
    l_ = repo.open_mr("l", {f"l-{RUN}.txt": "l\n"})
    m_ = repo.open_mr("m", {f"m-{RUN}.txt": "m\n"})
    wait("two cars testing", testing(l_, m_))
    repo.wait_tested(branch, hand)
    repo.push_sha_to_main(hand, branch)
    log("pushed main by hand", hand[:10])
    wait("settled", settled(l_, m_))
    merged(l_, m_)
    check(repo.main_contains(hand), "the hand-pushed commit is kept, under the landed requests")
    common(repo, [l_, m_])


def conflict(repo):
    shared = f"shared-{RUN}.txt"
    q = repo.open_mr("q", {shared: "q\n"})
    r = repo.open_mr("r", {shared: "r\n"})
    s_ = repo.open_mr("s", {f"s-{RUN}.txt": "s\n"})
    wait("settled", settled(q, r, s_))
    merged(q, s_)
    handed_back(r, "conflicts with main")
    common(repo, [q, r, s_])


def restart(repo):
    old = repo.git("rev-parse", "origin/main")
    t = repo.open_mr("t", {f"t-{RUN}.txt": "t\n"}, base=old)
    repo.push_main({f"t-base-{RUN}.txt": "moves main so t needs a rebase\n"}, name="t-base")
    pods = set(kubectl("get", "pods", "-l", f"app.kubernetes.io/name={FIXTURE.pod_label}",
                       "-o", "jsonpath={.items[*].metadata.name}").split())
    # Follow the running pod's log: it vanishes with the pod, and its last line proves the SIGTERM fix.
    followed = tempfile.NamedTemporaryFile("w+", prefix="train-old-pod-", suffix=".log", delete=False)
    followers = [subprocess.Popen(["kubectl", "-n", NS, "logs", "-f", "--since=1s", p], stdout=followed,
                                  stderr=subprocess.DEVNULL) for p in pods]
    print("\nOPERATOR: run this now; it deletes the controller pod once the train starts\n"
          "landing. The state's sync phase can commit and clear between two polls, so watch\n"
          "the log instead:\n\n"
          f"  kubectl -n {NS} logs -f deploy/{FIXTURE.deployment} | "
          "grep -m1 -q '\"event\": \"landing\"' && sleep 2 && \\\n"
          f"  kubectl -n {NS} delete pod -l app.kubernetes.io/name={FIXTURE.pod_label} --wait=false\n",
          flush=True)
    wait("settled", settled(t))
    merged(t)
    now = set(kubectl("get", "pods", "-l", f"app.kubernetes.io/name={FIXTURE.pod_label}",
                      "-o", "jsonpath={.items[*].metadata.name}").split())
    check(now - pods, "the controller pod was replaced during the run")
    for follower in followers:
        try:
            follower.wait(timeout=60)
        except subprocess.TimeoutExpired:
            follower.kill()
    followed.seek(0)
    check("stopped-by-sigterm" in followed.read(), "the deleted pod stopped on SIGTERM instead of ticking on")
    common(repo, [t])


def refused(repo):
    before = FIXTURE.main_head()
    ok, output = repo.push_untested_main({f"untested-{RUN}.txt": "no pipeline ran on this\n"})
    check(not ok, "a push of an untested commit to main is refused")
    check(FIXTURE.refusal in output, "the refusal is the tested-commit hook's")
    check(FIXTURE.main_head() == before, "main did not move")


SCENARIOS = {"refused": refused, "combo": combo, "push": push, "unassign": unassign, "main": main_moved, "conflict": conflict,
             "restart": restart}


def preflight():
    env = json.loads(kubectl("get", "deploy", FIXTURE.deployment, "-o",
                             "jsonpath={.spec.template.spec.containers[0].env}"))
    problem = FIXTURE.check_deployment({e["name"]: e.get("value") for e in env})
    if problem:
        raise SystemExit(f"{problem}; refusing to run")
    s = state()
    if s["cars"] or s["queue"] or s["landing"] or s["halted"]:
        raise SystemExit(f"the train is not idle; wait for it, or read `kubectl -n ququ get "
                         f"configmap {FIXTURE.state_configmap}` first")


def main(argv):
    names = argv[1:] or [n for n in SCENARIOS if n != "restart"]
    unknown = [n for n in names if n not in SCENARIOS]
    if unknown:
        raise SystemExit(f"unknown scenario(s) {unknown}; choose from {sorted(SCENARIOS)}")
    preflight()
    repo = Repo(FIXTURE)
    failed = []
    for name in names:
        log("=" * 12, name, "run", RUN)
        try:
            SCENARIOS[name](repo)
        except Failed as error:
            failed.append(name)
            log("FAIL", name, ":", error)
            wait("train idle before the next scenario", lambda s: not s["cars"] and not s["landing"]
                 and not s["queue"], limit=TIMEOUT)
    log("passed:", [n for n in names if n not in failed], "failed:", failed)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
