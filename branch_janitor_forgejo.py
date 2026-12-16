"""Delete the source branches of merged pull requests on Forgejo.

The Forgejo counterpart of branch_janitor.py, for the same reason. The train
lands by pushing the target, and Forgejo marks a request merged afterwards,
from the pull request checker (services/pull/check.go at v15.0.12). A source
branch deleted before that leaves the request closed, not merged. So nothing
deletes a branch at landing, and this job removes it once Forgejo has recorded
the merge.

A branch is deleted only when its request is merged into the target, the
branch is in the same repository and unprotected, no open request uses it,
and its tip is still the commit the request merged. That commit is read from
refs/pull/N/head: while the branch exists, the request's own head.sha follows
the branch, so comparing with it would never notice a move.

Routes and fields are from templates/swagger/v1_json.tmpl at v15.0.12:
GET /repos/{owner}/{repo}/pulls (state, sort, page, limit), GET and DELETE
/repos/{owner}/{repo}/branches/{branch}, PullRequest.merged, PRBranchInfo
(ref, repo_id), Branch (protected, commit), GET /git/refs/{ref}.
"""
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

# [api] MAX_RESPONSE_ITEMS defaults to 50; a larger limit is clamped.
PAGE = 50


def make_call(base, repo, token):
    def call(method, path, query=None):
        url = f"{base}/api/v1/repos/{repo}{path}"
        if query:
            url += "?" + urllib.parse.urlencode(query)
        req = urllib.request.Request(url, method=method, headers={"Authorization": f"token {token}"})
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:
                body = resp.read()
                return resp.status, (json.loads(body) if body else None)
        except urllib.error.HTTPError as err:
            return err.code, None
    return call


def merged_prs(call, target, cutoff):
    """Merged requests into target, newest update first, back to the cutoff."""
    page = 1
    while True:
        st, prs = call("GET", "/pulls", {
            "state": "closed", "sort": "recentupdate", "limit": str(PAGE), "page": str(page)})
        if st != 200:
            sys.exit(f"listing closed pull requests failed: HTTP {st}")
        if not prs:
            return
        for pr in prs:
            if pr["updated_at"] < cutoff:
                return
            if pr.get("merged") and pr["base"]["ref"] == target:
                yield pr
        page += 1


def open_branches(call):
    """Branches an open request is from or into."""
    names, page = set(), 1
    while True:
        st, prs = call("GET", "/pulls", {"state": "open", "limit": str(PAGE), "page": str(page)})
        if st != 200:
            sys.exit(f"listing open pull requests failed: HTTP {st}")
        if not prs:
            return names
        for pr in prs:
            names.add(pr["base"]["ref"])
            if pr["head"]["repo_id"] == pr["base"]["repo_id"]:
                names.add(pr["head"]["ref"])
        page += 1


def merged_head(call, number):
    """The commit a merged request's head was at, or None."""
    ref = f"refs/pull/{number}/head"
    st, found = call("GET", f"/git/{ref}")
    if st != 200:
        return None
    rows = found if isinstance(found, list) else [found]
    return next((r["object"]["sha"] for r in rows if r["ref"] == ref), None)


def run(call, target="main", days=14, dry_run=False, now=None):
    now = time.time() if now is None else now
    cutoff = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now - days * 86400))
    deleted = kept = 0
    # Listed in full first: deleting while paging must not shift what a later page holds.
    merged = list(merged_prs(call, target, cutoff))
    in_use = open_branches(call)
    for pr in merged:
        head = pr["head"]
        if head["repo_id"] != pr["base"]["repo_id"]:
            continue
        name = head["ref"]
        # The branch route is a wildcard: slashes in the name stay literal.
        path = "/branches/" + urllib.parse.quote(name, safe="/")
        st, branch = call("GET", path)
        if st == 404:
            continue
        if st != 200:
            print(f"#{pr['number']} {name}: branch lookup HTTP {st}, skipped")
            continue
        if branch["protected"] or name == target or name in in_use:
            continue
        sha = merged_head(call, pr["number"])
        if sha is None:
            print(f"#{pr['number']} {name}: merged head unreadable, kept")
            continue
        if branch["commit"]["id"] != sha:
            print(f"#{pr['number']} {name}: head moved after merge, kept")
            kept += 1
            continue
        if dry_run:
            print(f"#{pr['number']} {name}: would delete")
            continue
        st, _ = call("DELETE", path)
        print(f"#{pr['number']} {name}: delete HTTP {st}")
        deleted += st == 204
    print(f"deleted {deleted}, kept {kept}")
    return deleted, kept


if __name__ == "__main__":
    run(make_call(os.environ["FORGEJO_URL"].rstrip("/"), os.environ["TRAIN_REPO"],
                  open(os.environ["FORGEJO_TOKEN_FILE"]).read().strip()),
        target=os.environ.get("TRAIN_TARGET_BRANCH", "main"),
        days=int(os.environ.get("LOOKBACK_DAYS", "14")),
        dry_run=os.environ.get("DRY_RUN") == "1")
