"""Test-only wire contract for the GitLab REST calls ququ.py makes.

Read from the GitLab FOSS source at v19.5.1 (the newest tag on the public mirror; Forge runs
19.6.2-ee unlicensed). README.md, "REST surface", names the Grape endpoint behind each row. The fake
validates every request against this before its routes see it, so a request the real server would
refuse cannot pass a test. It is not a substitute for a live run.
"""
import re

BRANCH = r"[^/]+"  # url-encoded: a branch with slashes arrives as %2F
PROJECT = r"(?:\d+|[^/]+%2F[^/]+)"  # an id, or a url-encoded full path (API::Helpers#find_project)
MR = rf"/projects/{PROJECT}/merge_requests/\d+"

# method, path, allowed query names
ROUTES = [
    ("GET", r"/user", set()),
    ("GET", rf"/projects/{PROJECT}", set()),
    ("GET", rf"/projects/{PROJECT}/repository/branches/{BRANCH}", set()),
    ("DELETE", rf"/projects/{PROJECT}/repository/branches/{BRANCH}", set()),
    # lib/api/helpers/merge_requests_helpers.rb merge_requests_params
    ("GET", rf"/projects/{PROJECT}/merge_requests",
     {"state", "target_branch", "source_branch", "assignee_id", "order_by", "sort", "per_page", "page"}),
    ("POST", rf"/projects/{PROJECT}/merge_requests", set()),
    ("GET", MR, set()),
    ("PUT", MR, set()),
    ("GET", MR + r"/pipelines", set()),
    ("POST", MR + r"/pipelines", set()),
    ("GET", MR + r"/approvals", set()),
    ("GET", MR + r"/notes", {"sort", "order_by", "per_page", "page"}),
    ("POST", MR + r"/notes", set()),
    ("POST", rf"/projects/{PROJECT}/pipelines/\d+/cancel", set()),
    ("POST", rf"/projects/{PROJECT}/pipelines/\d+/retry", set()),
]

MR_STATES = {"opened", "closed", "locked", "merged", "all"}
ORDER_BY = {"created_at", "updated_at", "merged_at", "title", "label_priority", "milestone_due", "popularity"}
# PUT :id/merge_requests/:merge_request_iid optional params the train sends (lib/api/merge_requests.rb:824-833,
# at_least_one_of update_params_at_least_one_of)
UPDATE_KEYS = {"state_event", "assignee_ids", "assignee_id"}
# POST :id/merge_requests: requires title, source_branch, target_branch (lib/api/merge_requests.rb:413-415)
CREATE_REQUIRED = {"source_branch", "target_branch", "title"}
CREATE_KEYS = CREATE_REQUIRED | {"description", "remove_source_branch", "assignee_ids", "labels", "squash"}


def validate(method, path, query, body, headers):
    """None when the request is one GitLab accepts, else (status, message)."""
    path = path.removeprefix("/api/v4")
    route = next((r for r in ROUTES if r[0] == method and re.fullmatch(r[1], path)), None)
    if route is None:
        return 404, '{"error":"404 Not Found"}'
    if not headers.get("PRIVATE-TOKEN"):
        return 401, '{"message":"401 Unauthorized"}'
    allowed = route[2]
    if set(query) - allowed:
        return 400, f'{{"error":"unexpected query {sorted(set(query) - allowed)}"}}'
    if "state" in query and query["state"][0] not in MR_STATES:
        return 400, '{"error":"state does not have a valid value"}'
    if path.endswith("/notes") and "order_by" in query and query["order_by"][0] not in ("created_at", "updated_at"):
        return 400, '{"error":"order_by does not have a valid value"}'
    if not path.endswith("/notes") and "order_by" in query and query["order_by"][0] not in ORDER_BY:
        return 400, '{"error":"order_by does not have a valid value"}'
    if "sort" in query and query["sort"][0] not in ("asc", "desc"):
        return 400, '{"error":"sort does not have a valid value"}'
    for key in ("per_page", "page", "assignee_id"):
        if key in query:
            try:
                value = int(query[key][0])
            except ValueError:
                return 400, f'{{"error":"{key} is invalid"}}'
            if key == "per_page" and not 1 <= value <= 100:
                return 400, '{"error":"per_page does not have a valid value"}'
    if method == "POST" and re.fullmatch(rf"/projects/{PROJECT}/merge_requests", path):
        if not isinstance(body, dict) or CREATE_REQUIRED - set(body) or set(body) - CREATE_KEYS:
            return 400, '{"error":"source_branch, target_branch, title are missing, or unknown keys"}'
    if method == "PUT":
        if not isinstance(body, dict) or not body or set(body) - UPDATE_KEYS:
            return 400, '{"error":"at least one parameter must be provided"}'
        if "state_event" in body and body["state_event"] not in ("close", "reopen"):
            return 400, '{"error":"state_event does not have a valid value"}'
        if "assignee_ids" in body and not (isinstance(body["assignee_ids"], list)
                                           and all(isinstance(i, int) for i in body["assignee_ids"])):
            return 400, '{"error":"assignee_ids is invalid"}'
    if method == "POST" and path.endswith("/notes"):
        if not isinstance(body, dict) or not body.get("body"):
            return 400, '{"error":"body is missing"}'
    return None
