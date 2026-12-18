# Forgejo webhook coordinator

The coordinator allows an idle train to have no QuQu controller pod. A signed
Forgejo event is recorded in a separate ConfigMap before a response is returned.
The coordinator creates a single named Job, runs QuQu's existing `once`
command, and waits for it to complete. QuQu's own ConfigMap remains its
source of truth. Events arriving during a Job trigger another pass; duplicate
recent delivery IDs are ignored. A periodic check covers missed events and
QuQu timeouts: 60 seconds after a non-idle pass and 10 minutes after an idle
pass. Thus this is event-driven with a polling fallback, not guaranteed
instant delivery.

The API requires HMAC-SHA256 in `X-Forgejo-Signature`, the repository identity
in the signed payload, and a delivery ID. Forgejo 15's Actions-completion
payload places the repository under `run.repository`; supported event names
are listed in `valid_event`. Configure webhooks for push, pull request,
assignment, synchronization, review, and action-run success, failure and
recovery as appropriate for the Forgejo version. Other forge versions must be
verified separately. Limit inbound traffic and protect the signing secret.

## Configuration

Build with `cargo build --release --locked`; run `cargo test --locked` to test.
The process expects an in-cluster service-account token and CA, listens on
port 8080 at `/hooks/forgejo`, and reads:

| Variable | Meaning |
| --- | --- |
| `QUQU_NAMESPACE` | Namespace for Jobs and the coordinator's work ConfigMap |
| `QUQU_JOB_NAME` | Fixed Job name; it must match the Job template |
| `QUQU_WORK_NAME` | Existing ConfigMap holding `work.json` |
| `QUQU_REPOSITORY` | Forgejo repository in `owner/repo` form |
| `QUQU_JOB_TEMPLATE` | Path to the JSON Job template |
| `WEBHOOK_SECRET_FILE` | Path to the webhook signing secret, at least 32 bytes |

Initialize the work ConfigMap **once**, with a `work.json` key containing:

```json
{"version":1,"requested":1,"completed":0,"running":null,"next_check":0,"next_retry":0,"last_result":null,"deliveries":[]}
```

Never overwrite it to redeploy: pending work and delivery IDs live there. The
separate QuQu state ConfigMap must also be retained. See `examples/job.json`
for a template to adapt; its image, repository, URL, namespace and secret name
are placeholders. Match its Job and namespace to the coordinator settings,
and configure QuQu's target branch, bot, access token and forge settings for
your deployment. The example explicitly assumes Forgejo automatically
recognizes manual merges; verify that setting before using it.

The scheduler uses a backend interface for durable work and Job operations;
the Kubernetes adapter implements it with ConfigMap and Job API calls. This
keeps scheduling decisions testable independently of Kubernetes. The current
binary provides only the Kubernetes adapter.

Run one coordinator replica with a non-overlapping rollout. Its service account
needs `get` and `update` on the named work ConfigMap, `get`, `create` and
`delete` on Jobs, `list` on pods and `get` on pod logs in the Job namespace.
The Job's service account needs `get` and `update` on QuQu's named state
ConfigMap. Job creation grants indirect access to secrets in its namespace;
use a dedicated namespace without unrelated credentials. Do not run this
alongside the original continuous controller for the same train.

QuQu `once` may catch an error and still exit zero, so the coordinator checks
its final tick log and retries unsuccessful runs. If a completed Job has no
owned pod or the log returns 404, the coordinator checks up to three times
at 15-second intervals. The optional `log_retry` field in `work.json` preserves
the attempts and next check across restarts. After the third miss it retains
the reservation, deletes the completed Job and retries the same pass after
60 seconds. A new pass may repeat a reconciliation whose result was lost.
API failures and ambiguous pod ownership leave the Job in place for inspection.
Jobs are deleted with
foreground propagation and a UID precondition. Operators should monitor failed
Jobs, unavailable webhooks and a work reservation that never completes. If
pausing, stop the coordinator, wait for any running Job to finish and disappear,
and only then start a continuous controller if desired. Never delete state to
clear a failure.
