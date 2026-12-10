"""Delete the source branches of merged merge requests.

The merge train merges with a git push to the target branch. When a source
branch deletion reaches GitLab before its post-receive worker has recognised
that push, GitLab closes the MR instead of marking it merged, which leaves a
merged change behind with a closed request. The project therefore keeps source
branches at merge time, and this job removes them once GitLab has recorded the
merge.

A branch is deleted only when its MR is merged into main, the branch is in the
same project and unprotected, and its head is still the commit the MR merged.
A branch that moved after the merge is left alone.
"""
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

API = os.environ["GITLAB_API"].rstrip("/")
if not os.environ.get("PROJECT"):
    sys.exit("PROJECT is required: the GitLab project path to clean")
PROJECT = urllib.parse.quote(os.environ["PROJECT"], safe="")
TOKEN = open(os.environ["GITLAB_TOKEN_FILE"]).read().strip()
DAYS = int(os.environ.get("LOOKBACK_DAYS", "14"))
DRY_RUN = os.environ.get("DRY_RUN") == "1"


def call(method, path, query=None):
    url = f"{API}/projects/{PROJECT}{path}"
    if query:
        url += "?" + urllib.parse.urlencode(query)
    req = urllib.request.Request(url, method=method, headers={"PRIVATE-TOKEN": TOKEN})
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            body = resp.read()
            return resp.status, (json.loads(body) if body else None), resp.headers
    except urllib.error.HTTPError as err:
        return err.code, None, err.headers


def merged_mrs():
    after = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - DAYS * 86400))
    page = "1"
    while page:
        st, mrs, headers = call("GET", "/merge_requests", {
            "state": "merged", "target_branch": "main", "updated_after": after,
            "per_page": "100", "page": page})
        if st != 200:
            sys.exit(f"listing merged MRs failed: HTTP {st}")
        yield from mrs
        page = headers.get("X-Next-Page", "")


def main():
    deleted = kept = 0
    for mr in merged_mrs():
        if mr["source_project_id"] != mr["target_project_id"]:
            continue
        name = mr["source_branch"]
        st, branch, _ = call("GET", "/repository/branches/" + urllib.parse.quote(name, safe=""))
        if st == 404:
            continue
        if st != 200:
            print(f"!{mr['iid']} {name}: branch lookup HTTP {st}, skipped")
            continue
        if branch["protected"] or branch["default"]:
            continue
        if branch["commit"]["id"] != mr["sha"]:
            print(f"!{mr['iid']} {name}: head moved after merge, kept")
            kept += 1
            continue
        if DRY_RUN:
            print(f"!{mr['iid']} {name}: would delete")
            continue
        st, _, _ = call("DELETE", "/repository/branches/" + urllib.parse.quote(name, safe=""))
        print(f"!{mr['iid']} {name}: delete HTTP {st}")
        deleted += st == 204
    print(f"deleted {deleted}, kept {kept}")


if __name__ == "__main__":
    main()
