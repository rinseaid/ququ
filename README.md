# QuQu

A speculative merge train for GitLab and Forgejo. Requests assigned to the
train bot join a queue; up to a configured depth of them are tested at once,
each against the predicted target. When a stack of requests passes, QuQu lands
it and moves the target branch to the exact commit the pipeline passed on.

GitLab's own merge trains are Premium. Forgejo has no merge train. QuQu runs on
Free tiers and self-hosted instances with nothing but merge request pipelines
and git push access.

## What it does

- A request joins the queue when it is open, targets the configured branch and
  is assigned to the train's bot account.
- Car k is the target branch plus the requests of cars 1..k, each rebased onto
  the one before, pushed to `merge-train/<target>/<seq>` with its own merge
  request, so the forge runs that request's pipeline on exactly the car's
  commit.
- When cars 1..p have passed, the controller pushes each request's rebased
  commit to its source branch, then pushes the target from the old head to car
  p's commit. The commit on the target is the commit car p's pipeline passed
  on; the forge marks the requests merged because the push contains their
  heads. No merge API is called.
- When car k fails while every car ahead of it passed, request k is stopped:
  one comment, assigned back to its author, and the cars behind it are rebuilt
  without it.
- A failed pipeline is retried once first, so a flaky test costs a rerun
  rather than a stopped request. GitLab reruns through its API (failed jobs
  only). Forgejo has no rerun API, so the train pushes one empty commit on the
  failed head's branch under a lease and waits for the fresh run of the same
  tree. A second failure stops the request once, as on GitLab.

## What it guarantees

| Property | Mechanism | Enforced? |
|---|---|---|
| Who may move the target | Server-side push restriction (GitLab pre-receive hook or Forgejo branch push whitelist), by username | Yes, where configured |
| The landed commit is a tested commit | A server-side hook that asks the forge whether a pipeline succeeded on exactly the new commit | Yes, where the hook is installed |
| The car pipeline passed | The controller reads the car merge request's pipeline | Orchestrated |

Without the tested-commit hook, the last row is the only guard: a whitelisted
pusher or a leaked train token can still move the target to an untested commit.
Install the hook where your forge offers one.

## Choosing

Five questions decide it, in order:

1. **Which forge holds the write path?** GitHub: use its merge queue. GitLab
   with Premium or Ultimate: use merge trains. The forge owns the queue, you
   own nothing, and no third party needs write access to your repositories.
2. **Self-hosted Forgejo or Gitea, and a minimal ops appetite?** shunt batches
   ready pull requests into one CI run, bisects a failed batch so the good
   subset still lands, and lands one at a time. It is an external service: one
   more thing to run, back up and watch.
3. **Do your reviewers live in comments?** bors ties approval to the thread
   (r+, rollup, try, delegate) and is old and exercised, but archived: read-only
   since April 2024, so adopting it means forking or living with stale code. It
   costs a web app and a database, and its state lives outside the forge.
4. **Free or self-hosted forges, no database, and landing that branch
   protection can enforce?** That is QuQu's niche: one Python file, state in a
   ConfigMap or a file, and a push as the landing, which a pre-receive hook or
   autodetect manual merge can hold the line on. Every car is a real pipeline
   on the exact commit that will land, so blame is per car and the landed
   commit is the tested commit.
5. **One request at a time is enough and you want merge-API semantics?**
   Marge-bot, and accept that nothing batches.

The two questions that actually decide it: how many stateful services are you
willing to run, and whether reviewers live in comments or in labels.

What each gives up is worth saying plainly, because no row wins everywhere:

- QuQu is younger than the others and carries a smaller community. Per-car
  blame and push-enforced landing are advantages of mechanism, not of
  ecosystem: bors's approval culture, rollup, delegate and try have no
  equivalent here, and that culture now lives in an archived repository, so it
  is frozen; stopping the first failing car can also idle the queue behind one
  bad request until someone responds, where shunt's bisect lands the good
  subset by itself.
- The native queues need a tier or a write path you may not control; shunt,
  bors and Marge-bot each add a service or a bot to run and back up. QuQu adds
  neither, which is also why its failure semantics are simpler and its bus
  factor is one.

### The grid, for reference

|                  | Forges | Batching | What a failure costs | How it merges | Footprint |
|---|---|---|---|---|---|
| QuQu | GitLab Free and Premium, Forgejo | Up to a depth of stacks ("cars") at once, each a pipeline on the exact stack commit | The first car that fails while its cars ahead passed is stopped once with a note; the cars behind rebuild | A push; the forge marks requests merged because the push contains their heads | One Python file plus git; state is a ConfigMap or a file |
| Marge-bot | GitLab | None: one request at a time, rebased onto the target | Only that request; nothing ahead or behind is affected | The merge API, once its pipeline and approvals pass | Self-hosted bot or hosted service |
| shunt | Forgejo, Gitea | Ready pull requests batched into one CI run, landed one at a time | On a failed batch run it bisects: the good pull requests land, the bad one bounces | Forgejo's scheduled auto-merge | External service |
| GitLab merge trains | GitLab Premium and Ultimate | Merged-results pipelines that include the requests ahead, several trains at once | The train whose merged-results pipeline fails is dropped and re-queued later | The forge merges on a green train | Premium tier only; absent from Free |
| GitHub merge queue | GitHub | Queued batches tested with merge commits | The queue item that fails its checks bounces; the rest continue | The forge's merge commit (or rebase) on a green queue item | Org-owned repositories; private ones need the enterprise tier |
| Bors | GitHub; archived, read-only since April 2024 | A patch queue; each patch tested rebased on a testing branch | The queued patch that fails; the rest wait behind it | The bot merges the patch on green | A bot plus a testing branch; serialized |

Names above are projects of record: [shunt](https://github.com/rbtr/shunt),
[bors-ng](https://github.com/bors-ng/bors-ng), archived April 2024; [GitLab
merge trains](https://docs.gitlab.com/ci/pipelines/merge_trains/); [GitHub
merge queue](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue).

## Requirements per platform

### GitLab (Free or Premium)

- A train bot user with Developer role.
- Merge request pipelines enabled; car pipelines are the test surface.
- Recommended: a pre-receive hook restricting who pushes the target branch and
  refusing commits no pipeline passed on. Optional, but without it the
  tested-commit guarantee is orchestrated, not enforced.

### Forgejo

- A train bot user, write collaborator, on the target branch push whitelist.
- "Autodetect manual merge" on the repository: a fast-forward of the target
  marks a pull request merged only with that setting. The API does not report
  it, so the controller halts unless `TRAIN_FORGEJO_AUTODETECT_MANUAL_MERGE`
  asserts it.
- The tested-commit hook needs `DISABLE_GIT_HOOKS = false` on the instance, an
  admin decision. Without the hook the guarantee is orchestrated only.

## Run it

One Deployment per trained repository; every behaviour is an environment
variable. See `deploy/deployment.yaml`, which is commented per variable, and
"Requirements per platform" above.

    TRAIN_ENABLED=true TRAIN_FORGE=forgejo FORGEJO_URL=http://forgejo:3000 \
    FORGEJO_TOKEN_FILE=/run/secrets/forgejo-token \
    TRAIN_REPO=youruser/your-repo TRAIN_USER=your-train-bot \
    TRAIN_STATE_BACKEND=file TRAIN_STATE_FILE=/var/lib/ququ/state.json \
    python3 ququ.py

The example uses the file store so it runs on a single host; the ConfigMap
store is the Kubernetes default and `deploy/` shows it. Either store writes
with compare-and-swap, so two controllers cannot both write. Losing the clone
is harmless: the controller re-clones and rebuilds what it had not pushed.
`ququ.py status` prints the state, `ququ.py once` runs a single tick, and
`ququ.py --version` prints the version.

## Configuration

Every knob is an environment variable. Required per forge: `FORGEJO_URL` or
`GITLAB_URL`, `FORGEJO_TOKEN_FILE` or `GITLAB_TOKEN_FILE`, and the repository
(`TRAIN_REPO` for Forgejo, `TRAIN_PROJECT_PATH` plus `TRAIN_PROJECT_ID` for
GitLab). The rest have defaults:

| Variable | Default | Meaning |
|---|---|---|
| `TRAIN_ENABLED` | unset | must be `true`; anything else idles without reading |
| `TRAIN_FORGE` | `gitlab` | `gitlab` or `forgejo` |
| `TRAIN_USER` | required | the bot account the token belongs to |
| `TRAIN_TARGET_BRANCH` | `main` | the branch cars land on |
| `TRAIN_DEPTH` | `3` | cars tested at once |
| `TRAIN_REQUIRED_APPROVALS` | `0` | approvals a request needs before a car |
| `TRAIN_FORGEJO_AUTODETECT_MANUAL_MERGE` | unset | Forgejo halts unless `true` |
| `TRAIN_CI_TIMEOUT_SECONDS` | `3600` | a car's pipeline budget |
| `TRAIN_POLL_SECONDS` | `15` | tick interval |
| `TRAIN_HEARTBEAT_SECONDS` | `600` | idle log cadence |
| `TRAIN_WORKDIR` | `/work/repo` | clone location |
| `TRAIN_COMMITTER_EMAIL` | derived | identity of the train's own commits |
| `TRAIN_GIT_URL` | derived | clone URL override |
| `TRAIN_STATE_BACKEND` | `k8s` | `k8s` or `file` |
| `TRAIN_STATE_NAMESPACE` | required with `k8s` | ConfigMap namespace |
| `TRAIN_STATE_CONFIGMAP` | `ququ-state` | ConfigMap name |
| `TRAIN_KUBE_API` | in-cluster | API server override |
| `TRAIN_STATE_FILE` | required with `file` | state path |

## Running outside Kubernetes

`TRAIN_STATE_BACKEND=file` moves the durable state from a ConfigMap into a single
JSON file named by `TRAIN_STATE_FILE`. The file store keeps the same
compare-and-swap contract under an flock, so a second writer on the same host is
refused exactly like a 409 is, and a crash mid-write leaves the previous state
intact. One host, one writer: two hosts need the ConfigMap store or something that
arbitrates between them.

The image is a `Dockerfile` at the repository root: one Python file plus git.
A single-host compose sample, token as a file and state on a volume, is
`compose.yaml`.

## Deploying on Kubernetes

`deploy/` holds `deployment.yaml` (one commented Deployment per trained
repository) and `rbac.yaml` (the ServiceAccount and the one Role it needs).
The root `kustomization.yaml` generates the code ConfigMap from the
repository's `ququ.py` and pulls both in, so manifest and controller cannot
drift. Create the token Secret, edit the names, then `kubectl apply -k .`.

## Releases

Versions are tags; `ququ.py --version` reports the running one and
`CHANGELOG.md` records what shipped. A tag push runs the suites and, where the
runner has a docker daemon, builds and pushes the image as the tag to your
forge's own container registry; that job tolerates failure on runners without
a daemon, and the image is always buildable by hand from the Dockerfile.
By hand: `docker build -t <forge-host>/<owner>/ququ:<tag> .`, then `docker
push` with a token that may write packages.
Cutting a release is a tag, and the sanitization grep over the tree is part of
it; the Choosing section and its reference grid name other projects on
purpose, and are the only place such words belong.

## Testing

    python3 test_ququ.py            # fake GitLab, in-process
    python3 test_ququ_forgejo.py    # fake Forgejo, in-process
    python3 test_branch_janitor_forgejo.py
    python3 test_live_acceptance.py # the acceptance adapters, offline

`live_acceptance.py` runs the train against a real repository you own, both
backends, and asserts outcomes end to end. Read it before running it: it opens
requests, pushes to the target and deletes the train pod during the restart
scenario.

    TRAIN_FORGE=forgejo FORGEJO_URL=http://127.0.0.1:3104 \
    FORGEJO_TOKEN_FOR_ACCEPTANCE=<token> TRAIN_ACCEPTANCE_TIMEOUT=3600 \
    python3 live_acceptance.py

## Safety

QuQu pushes to your target branch, rewrites source branches at landing and
closes merge requests it drops. Run `live_acceptance.py` against a scratch
repository first, keep the push restriction and the tested-commit hook in place
where your forge supports them, and read the landing sequence in the module
docstring of `ququ.py` before enabling it on a repository you care about.

## License

Apache-2.0. See `LICENSE`.