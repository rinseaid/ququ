"""Run: python3 test_branch_janitor_forgejo.py"""
import time

import branch_janitor_forgejo as janitor

NOW = time.mktime((2026, 12, 5, 0, 0, 0, 0, 0, 0))


def pr(number, ref, sha, merged=True, base="main", head_repo=1, updated="2026-12-04T00:00:00Z"):
    return {"number": number, "merged": merged, "updated_at": updated,
            "base": {"ref": base, "repo_id": 1},
            "head": {"ref": ref, "sha": sha, "repo_id": head_repo}}


class Fake:
    """As Forgejo answers: while a branch exists, a request's head.sha is that branch's tip,
    merged or not. Only refs/pull/N/head holds the commit the request merged."""

    def __init__(self, prs, branches, open_prs=()):
        self.prs, self.branches, self.open, self.calls = prs, branches, list(open_prs), []
        self.refs = {p["number"]: p["head"]["sha"] for p in prs}

    def __call__(self, method, path, query=None):
        self.calls.append((method, path, query))
        if path == "/pulls":
            page = int(query["page"])
            if query["state"] == "open":
                rows = self.open
            else:
                assert query["state"] == "closed" and query["sort"] == "recentupdate"
                rows = [dict(p, head=dict(p["head"], sha=self.branches.get(p["head"]["ref"], {}).get(
                    "commit", {}).get("id", p["head"]["sha"]))) for p in self.prs]
            return 200, rows[(page - 1) * janitor.PAGE:page * janitor.PAGE]
        if path.startswith("/git/refs/pull/"):
            number = int(path.split("/")[4])
            if number not in self.refs:
                return 404, None
            return 200, [{"ref": f"refs/pull/{number}/head", "object": {"sha": self.refs[number]}}]
        name = path[len("/branches/"):]
        if name not in self.branches:
            return 404, None
        if method == "DELETE":
            del self.branches[name]
            return 204, None
        return 200, self.branches[name]


def branch(sha, protected=False):
    return {"protected": protected, "commit": {"id": sha}}


def test_deletes_only_merged_same_repo_unmoved_unprotected():
    fake = Fake(
        [pr(1, "feat/a", "aaa"),
         pr(2, "feat/moved", "bbb"),
         pr(3, "feat/closed", "ccc", merged=False),
         pr(4, "feat/fork", "ddd", head_repo=2),
         pr(5, "feat/protected", "eee"),
         pr(6, "feat/gate", "fff", base="gate"),
         pr(7, "feat/gone", "ggg"),
         pr(8, "feat/old", "hhh", updated="2026-11-01T00:00:00Z"),
         pr(9, "feat/older-still", "iii")],
        {"feat/a": branch("aaa"), "feat/moved": branch("zzz"), "feat/closed": branch("ccc"),
         "feat/fork": branch("ddd"), "feat/protected": branch("eee", protected=True),
         "feat/gate": branch("fff"), "feat/old": branch("hhh"), "feat/older-still": branch("iii")})
    assert janitor.run(fake, now=NOW) == (1, 1)
    # Only feat/a went; the listing stopped at the first request past the cutoff.
    assert "feat/a" not in fake.branches and len(fake.branches) == 7
    assert [c for c in fake.calls if c[0] == "DELETE"] == [("DELETE", "/branches/feat/a", None)]


def test_dry_run_deletes_nothing():
    fake = Fake([pr(1, "feat/a", "aaa")], {"feat/a": branch("aaa")})
    assert janitor.run(fake, dry_run=True, now=NOW) == (0, 0)
    assert "feat/a" in fake.branches


def test_pages_until_empty():
    prs = [pr(n, f"b/{n}", str(n)) for n in range(janitor.PAGE + 3)]
    fake = Fake(prs, {f"b/{n}": branch(str(n)) for n in range(janitor.PAGE + 3)})
    assert janitor.run(fake, now=NOW) == (janitor.PAGE + 3, 0)


def test_keeps_a_branch_an_open_request_uses():
    fake = Fake([pr(1, "renovate/x", "aaa")], {"renovate/x": branch("aaa")},
                open_prs=[pr(2, "renovate/x", "aaa", merged=False)])
    assert janitor.run(fake, now=NOW) == (0, 0)
    assert "renovate/x" in fake.branches


def test_keeps_a_branch_whose_merged_head_is_unreadable():
    fake = Fake([pr(1, "feat/a", "aaa")], {"feat/a": branch("aaa")})
    fake.refs.clear()
    assert janitor.run(fake, now=NOW) == (0, 0)
    assert "feat/a" in fake.branches


if __name__ == "__main__":
    for name, fn in sorted(globals().items()):
        if name.startswith("test_"):
            fn()
            print("ok", name)
