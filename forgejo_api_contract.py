"""Test-only wire contract for the Forgejo REST calls ququ.py makes (TRAIN_FORGE=forgejo), and, in
ACCEPTANCE_ROUTES, the further calls live_acceptance.py makes.

Read from the Forgejo source at v15.0.12. Each row names the
route in routers/api/v1/api.go and the handler or option struct that bounds its query and body. The
fake Forgejo in test_ququ_forgejo.py validates every request against this before its routes see it,
so a request the real server would refuse cannot pass a test. It is not a substitute for a live run.
"""
import re

REPO = r"/repos/[^/]+/[^/]+"
# Branch routes are wildcards (m.Get("/*", ...)): a branch with slashes arrives with its slashes.
BRANCH = r".+"
N = r"\d+"

# method, path, allowed query names, source reference
ROUTES = [
    ("GET", r"/user", set(), "api.go:635 user.GetAuthenticatedUser"),
    ("GET", REPO, set(), "api.go:788 repo.Get"),
    ("GET", rf"{REPO}/branches/{BRANCH}", set(), "api.go:859 repo.GetBranch"),
    ("DELETE", rf"{REPO}/branches/{BRANCH}", set(), "api.go:860 repo.DeleteBranch"),
    # routers/api/v1/repo/pull.go ListPullRequests: no assignee or base-branch filter
    ("GET", rf"{REPO}/pulls", {"state", "sort", "milestone", "labels", "poster", "page", "limit"},
     "api.go:966 repo.ListPullRequests"),
    ("GET", rf"{REPO}/pulls/{N}", set(), "api.go:970 repo.GetPullRequest"),
    ("GET", rf"{REPO}/pulls/{N}/reviews", {"page", "limit"}, "api.go:979-981 repo.ListPullReviews"),
    # A pull request is an issue: assignees are edited through the issue (EditIssueOption.Assignees,
    # logins, modules/structs/issue.go:110); the handler answers 201 (routers/api/v1/repo/issue.go:971).
    ("PATCH", rf"{REPO}/issues/{N}", set(), "api.go:1120 repo.EditIssue"),
    ("GET", rf"{REPO}/issues/{N}/comments", {"since", "before"}, "api.go:1123 repo.ListIssueComments"),
    ("POST", rf"{REPO}/issues/{N}/comments", set(), "api.go:1124 repo.CreateIssueComment"),
    # routers/api/v1/repo/action.go ListActionRuns
    ("GET", rf"{REPO}/actions/runs",
     {"page", "limit", "event", "status", "run_number", "head_sha", "ref", "workflow_id"},
     "api.go:891 repo.ListActionRuns"),
]

# The further calls live_acceptance.py makes as the acceptance user. Not ququ.py's: kept apart so the fake
# in test_ququ_forgejo.py still refuses them from the controller.
ACCEPTANCE_ROUTES = ROUTES + [
    ("GET", rf"{REPO}/branches", {"page", "limit"}, "api.go:858 repo.ListBranches"),
    # modules/structs/pull.go:80 CreatePullRequestOption; head, base and title are required.
    ("POST", rf"{REPO}/pulls", set(), "api.go:967 repo.CreatePullRequest"),
]
CREATE_PULL_KEYS = {"head", "base", "title", "body", "assignee", "assignees", "milestone", "labels", "due_date"}

PR_STATES = {"open", "closed", "all"}
PR_SORTS = {"oldest", "recentupdate", "recentclose", "leastupdate", "mostcomment", "leastcomment", "priority"}
# models/actions/status.go StatusFromString
RUN_STATUSES = {"unknown", "waiting", "running", "success", "failure", "cancelled", "skipped", "blocked"}
EDIT_ISSUE_KEYS = {"title", "body", "ref", "assignee", "assignees", "milestone", "state", "due_date",
                   "unset_due_date", "updated_at"}


def validate(method, path, query, body, headers, routes=ROUTES):
    """None when the request is one Forgejo accepts, else (status, message)."""
    path = path.removeprefix("/api/v1")
    route = next((r for r in routes if r[0] == method and re.fullmatch(r[1], path)), None)
    if route is None:
        return 404, '{"message":"not found"}'
    if not (headers.get("Authorization") or "").startswith("token "):
        return 401, '{"message":"token is required"}'
    if set(query) - route[2]:
        return 400, f'{{"message":"unexpected query {sorted(set(query) - route[2])}"}}'
    if "state" in query and query["state"][0] not in PR_STATES:
        return 422, '{"message":"invalid state"}'
    if path.endswith("/pulls") and "sort" in query and query["sort"][0] not in PR_SORTS:
        return 422, '{"message":"invalid sort"}'
    if path.endswith("/actions/runs") and any(s not in RUN_STATUSES for s in query.get("status", [])):
        return 400, '{"message":"unknown status"}'
    for key in ("page", "limit", "run_number"):
        if key in query:
            try:
                int(query[key][0])
            except ValueError:
                return 422, f'{{"message":"{key} is invalid"}}'
    if method == "PATCH":
        if not isinstance(body, dict) or not body or set(body) - EDIT_ISSUE_KEYS:
            return 422, '{"message":"unknown EditIssueOption keys"}'
        if "assignees" in body and not (isinstance(body["assignees"], list)
                                        and all(isinstance(a, str) for a in body["assignees"])):
            return 422, '{"message":"assignees must be logins"}'
    if method == "POST" and path.endswith("/pulls"):
        if not isinstance(body, dict) or set(body) - CREATE_PULL_KEYS or \
                not all(isinstance(body.get(k), str) and body[k] for k in ("head", "base", "title")):
            return 422, '{"message":"invalid CreatePullRequestOption"}'
        if "assignees" in body and not (isinstance(body["assignees"], list)
                                        and all(isinstance(a, str) for a in body["assignees"])):
            return 422, '{"message":"assignees must be logins"}'
    if method == "POST" and path.endswith("/comments"):
        if not isinstance(body, dict) or not body.get("body") or set(body) - {"body"}:
            return 422, '{"message":"body is required"}'
    return None
