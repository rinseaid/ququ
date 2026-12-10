"""Offline tests of live_acceptance.py's forge adapters. The scenarios themselves only run live.

    python3 test_live_acceptance.py

The Forgejo adapter is exercised against a fake that validates every request against
forgejo_api_contract.ACCEPTANCE_ROUTES first, so a call the real server would refuse cannot pass.
"""
import io
import json
import sys
import urllib.error
import urllib.parse
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import forgejo_api_contract as contract  # noqa: E402
import live_acceptance as la  # noqa: E402

REPO = "/repos/" + la.ForgejoFixture().repo_path


class FakeForgejo:
    def __init__(self):
        self.calls = []
        self.pulls = {}
        self.branches = ["main"]
        self.runs = []
        self.refuse_create = 0

    def __call__(self, method, url, headers, data=None):
        parts = urllib.parse.urlsplit(url)
        query = urllib.parse.parse_qs(parts.query)
        problem = contract.validate(method, parts.path, query, data, headers, routes=contract.ACCEPTANCE_ROUTES)
        if problem:
            raise urllib.error.HTTPError(url, problem[0], problem[1], {}, io.BytesIO(problem[1].encode()))
        path = parts.path.removeprefix("/api/v1")
        self.calls.append((method, path, query, data))
        if path == "/user":
            return {"login": "merge-train-acceptance", "id": 9}
        if method == "POST" and path == f"{REPO}/pulls":
            if self.refuse_create:
                self.refuse_create -= 1
                raise urllib.error.HTTPError(url, 422, "unrecorded", {}, io.BytesIO(b"{}"))
            n = len(self.pulls) + 1
            self.pulls[n] = {"number": n, "state": "open", "merged": False, "user": {"id": 9},
                             "head": {"ref": data["head"]},
                             "assignees": [{"id": 2, "login": a} for a in data.get("assignees", [])]}
            return self.pulls[n]
        if method == "GET" and path.startswith(f"{REPO}/pulls/"):
            return self.pulls[int(path.rsplit("/", 1)[1])]
        if method == "PATCH" and path.startswith(f"{REPO}/issues/"):
            self.pulls[int(path.rsplit("/", 1)[1])]["assignees"] = []
            return {}
        if method == "GET" and path.endswith("/comments"):
            return [{"body": "Merge train stopped: x"}]
        if method == "GET" and path == f"{REPO}/branches":
            page, limit = int(query["page"][0]), int(query["limit"][0])
            return [{"name": b} for b in self.branches[(page - 1) * limit:page * limit]]
        if method == "GET" and path == f"{REPO}/branches/main":
            return {"commit": {"id": "a" * 40}}
        if method == "GET" and path == f"{REPO}/actions/runs":
            rows = [r for r in self.runs if r["event"] == query["event"][0] and r["ref"] == query["ref"][0]
                    and r["commit_sha"] == query["head_sha"][0]]
            return {"workflow_runs": rows, "total_count": len(rows)}
        raise AssertionError(f"unhandled {method} {path}")


class FakeRepo:
    def __init__(self):
        self.pushed = []

    def git(self, *a):
        self.pushed.append(a)
        return ""


def forgejo():
    fake = FakeForgejo()
    return la.ForgejoFixture(request=fake), fake


def run(id_, workflow, status, ref="refs/heads/merge-train/main/7", sha="c" * 40, event="push"):
    return {"id": id_, "workflow_id": workflow, "status": status, "ref": ref, "commit_sha": sha, "event": event}


def test_open_request_pushes_then_opens_assigned_to_the_bot():
    fixture, fake = forgejo()
    repo = FakeRepo()
    fake.refuse_create = 2  # a branch Forgejo has not finished recording
    number = fixture.open_request(repo, "acc-1-x", "acceptance 1 x", assign=True)
    assert number == 1
    assert repo.pushed == [("push", "-q", "origin", "acc-1-x")]
    posted = [c for c in fake.calls if c[0] == "POST"]
    assert posted == 3 * [("POST", f"{REPO}/pulls", {}, {"head": "acc-1-x", "base": "main",
                                                           "title": "acceptance 1 x", "assignees": ["ququ"]})]


def test_open_request_gives_up_on_a_lasting_refusal():
    fixture, fake = forgejo()
    fake.refuse_create = 99
    try:
        fixture.open_request(FakeRepo(), "acc-1-x", "t", assign=True)
    except la.Failed as error:
        assert "422" in str(error)
    else:
        raise AssertionError("expected Failed")


def test_request_is_read_in_the_scenarios_shape():
    fixture, fake = forgejo()
    fixture.open_request(FakeRepo(), "acc-1-x", "t", assign=True)
    assert fixture.request(1) == {"state": "opened", "assignees": [2], "author": 9}
    fake.pulls[1].update(state="closed", merged=True)
    assert fixture.request(1)["state"] == "merged"
    fake.pulls[1].update(merged=False)
    assert fixture.request(1)["state"] == "closed"
    assert fixture.source_branch(1) == "acc-1-x"


def test_unassign_clears_every_assignee():
    fixture, fake = forgejo()
    fixture.open_request(FakeRepo(), "acc-1-x", "t", assign=True)
    fixture.unassign(1)
    assert fake.calls[-1][3] == {"assignees": []}
    assert fixture.request(1)["assignees"] == []


def test_run_status_folds_the_newest_run_per_workflow():
    fixture, fake = forgejo()
    branch, sha = "merge-train/main/7", "c" * 40
    assert fixture.run_status(branch, sha) is None, "no run yet: keep waiting"
    fake.runs = [run(1, "ci.yml", "failure"), run(2, "lint.yml", "success")]
    assert fixture.run_status(branch, sha) == "failed"
    fake.runs.append(run(3, "ci.yml", "running"))
    assert fixture.run_status(branch, sha) is None, "the newer ci run replaces the failed one"
    fake.runs.append(run(4, "ci.yml", "success"))
    assert fixture.run_status(branch, sha) == "success"
    fake.runs.append(run(5, "lint.yml", "cancelled"))
    assert fixture.run_status(branch, sha) == "failed"
    fake.runs = [run(1, "ci.yml", "skipped")]
    assert fixture.run_status(branch, sha) is None, "skipped alone is not a pass"
    fake.runs = [run(1, "ci.yml", "success", sha="d" * 40), run(2, "ci.yml", "success", event="pull_request")]
    assert fixture.run_status(branch, sha) is None, "other commits and events do not count"


def test_car_passed_reads_the_landed_cars_branch():
    fixture, fake = forgejo()
    fake.runs = [run(1, "ci.yml", "success"), run(2, "lint.yml", "success")]
    assert fixture.car_passed({"car": 7, "head": "c" * 40, "car_mr": None})
    assert not fixture.car_passed({"car": 8, "head": "c" * 40, "car_mr": None})


def test_car_branches_pages_and_keeps_only_merge_train():
    fixture, fake = forgejo()
    fake.branches = ["main"] + [f"acc-{i}" for i in range(60)] + ["merge-train/main/9", "merge-train/main/acc-1-hand"]
    assert fixture.car_branches() == ["merge-train/main/9", "merge-train/main/acc-1-hand"]
    assert fixture.main_head() == "a" * 40


def test_hand_commit_is_a_car_named_branch_removed_after_the_move():
    """tested-commit-hook.sh moves main only to the tip of a merge-train/main/* branch whose push runs passed."""
    fixture, _ = forgejo()
    assert fixture.hand_prefix.startswith("merge-train/main/")
    repo = FakeRepo()
    fixture.start_hand(repo, "merge-train/main/acc-1-hand", "t")
    fixture.after_hand_push(repo, "merge-train/main/acc-1-hand")
    assert repo.pushed == [("push", "-q", "origin", "merge-train/main/acc-1-hand"),
                           ("push", "-q", "origin", "--delete", "merge-train/main/acc-1-hand")]


def test_git_credentials_stay_out_of_argv():
    fixture, _ = forgejo()
    fixture.token = "secret-token"
    env = fixture.git_env()
    assert env["GIT_CONFIG_KEY_0"] == "http.extraHeader"
    assert env["GIT_CONFIG_VALUE_0"].startswith("Authorization: Basic ")
    assert "secret-token" not in fixture.clone_url()


def test_preflight_refuses_a_controller_on_another_repository():
    fixture, _ = forgejo()
    good = {"TRAIN_FORGE": "forgejo", "TRAIN_REPO": la.ForgejoFixture().repo_path, "TRAIN_USER": "ququ"}
    assert fixture.check_deployment(good) is None
    assert "not forgejo" in fixture.check_deployment({**good, "TRAIN_REPO": "someone/else"})
    assert "not forgejo" in fixture.check_deployment({**good, "TRAIN_FORGE": "gitlab"})
    assert "runs as" in fixture.check_deployment({**good, "TRAIN_USER": "other"})
    gitlab = la.GitLabFixture()
    assert gitlab.check_deployment({"TRAIN_PROJECT_PATH": la.GitLabFixture().project,
                                    "TRAIN_USER": gitlab.train_user}) is None
    assert gitlab.check_deployment({"TRAIN_PROJECT_PATH": "someone/else", "TRAIN_USER": gitlab.train_user})


def test_gitlab_adapter_keeps_its_calls():
    seen = []

    def fake(method, url, headers, data=None):
        seen.append((method, url, data))
        if url.endswith("/pipelines"):
            return [{"sha": "c" * 40, "status": "success"}]
        return {}

    gitlab = la.GitLabFixture(request=fake)
    gitlab.base = "http://gitlab"
    assert gitlab.car_passed({"car_mr": 12, "head": "c" * 40, "car": 3})
    gitlab.unassign(5)
    proj = urllib.parse.quote(la.GitLabFixture().project, safe="")
    assert seen == [("GET", f"http://gitlab/api/v4/projects/{proj}/merge_requests/12/pipelines", None),
                    ("PUT", f"http://gitlab/api/v4/projects/{proj}/merge_requests/5",
                     {"assignee_ids": []})]


def test_contract_refuses_bad_pull_requests():
    v = contract.validate
    h = {"Authorization": "token x"}
    routes = contract.ACCEPTANCE_ROUTES
    assert v("POST", f"{REPO}/pulls", {}, {"head": "a", "base": "main", "title": "t"}, h, routes=routes) is None
    assert v("POST", f"{REPO}/pulls", {}, {"head": "a", "base": "main"}, h, routes=routes)[0] == 422
    assert v("POST", f"{REPO}/pulls", {}, {"head": "a", "base": "main", "title": "t", "assignees": [2]}, h,
             routes=routes)[0] == 422
    assert v("POST", f"{REPO}/pulls", {}, {"head": "a", "base": "main", "title": "t"}, h)[0] == 404, \
        "ququ.py's own contract still refuses calls only the acceptance makes"
    assert v("GET", f"{REPO}/branches", {"page": ["1"], "limit": ["50"]}, None, h, routes=routes) is None


def test_testing_accepts_cars_in_any_order():
    # Fixture run 1206185744: !22's own pipeline passed first, so its car rode ahead of !21's.
    s = {"cars": [{"iid": 22, "status": "testing"}, {"iid": 21, "status": "testing"},
                  {"iid": 23, "status": "testing"}]}
    assert la.testing(21, 22, 23)(s)
    assert not la.testing(21, 22, 24)(s)
    assert not la.testing(21)({"cars": [{"iid": 21, "status": "passed"}]})


if __name__ == "__main__":
    tests = [(n, f) for n, f in sorted(globals().items()) if n.startswith("test_") and callable(f)]
    for name, fn in tests:
        fn()
        print("ok", name)
    print(json.dumps({"passed": len(tests)}))
