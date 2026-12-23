# Changelog

## 0.2.3

- Fixed a deadlock when a pull request's source branch is deleted while the request remains open
  (such as `refs/pull/<id>/head` on Forgejo or a 404 branch lookup): QuQu now stops the request
  cleanly before building a car, during reconciliation, and during landing instead of misreporting
  it as pushed during landing.
- Capped consecutive `landing-aborted` failures at 5, ejecting the stuck carriage into a siding
  with a stop notice so the remaining train can rebuild and land.

## 0.2.2

- Added an arrival and disembarking animation when a pull request lands on the target branch,
  rotating railway sayings across all train states, Conventional Commit carriage icons (`feat`,
  `fix`, `chore(deps)`, `docs`, `perf`, `refactor`, `test`, `ci`, `style`, `revert`, `security`,
  `ops`/`infra`, `chore`), a clickable locomotive speech bubble, a 3-light header signal aspect,
  `On time` / `Running late` timetable badges, and a red tail lamp on the last coupled car.

## 0.2.1

- Restyled the Forgejo pull request status panel to match Forgejo's native card layout and theme
  variables, mounted it above the PR timeline, and added a visual train consist bar, railway status
  copy, and pure-CSS animations (respecting `prefers-reduced-motion`).

## 0.2.0

- Rewritten in Rust, tests included: `cargo test` runs the scenarios against fake forges with real git and
  a killed process, and nothing needs Python. One service trains many repositories from a TOML file; the
  single-repository `TRAIN_*` form and the state format are unchanged.
- Fixed: the Forgejo branch janitor could delete a branch that moved after its merge or that an open request used.
- Early cars (`TRAIN_EARLY_CARS`), and cars behind a retriggered car are rebuilt.
- Signed webhooks wake a train; polling remains the fallback.
- Optional status panel for Forgejo pull request pages, and `/healthz`.
- The branch janitors are now `ququ janitor`.
- `ququ once` exits non-zero when a pass halts or fails.
- Failing trains back off up to five minutes.

## 0.1.1

Post-0.1.0 corrections: the decision-first Choosing section and reference
grid; the image job pushing to the forge's own registry and tolerating
docker-less runners; the manual image build command; bors corrected to
GitHub-only and archived; a runnable Run-it example; a full configuration
table; the module docstring brought up to date.

Also: a compose smoke job runs the sample on public forks that have a docker
daemon, and a buildah image job builds the release image on private repos.

## 0.1.0

First release.

- Speculative merge train for GitLab (Free and Premium) and Forgejo: assigned
  requests are tested in rebased stacks of cars and landed as the exact
  commit a car's pipeline passed on, by push, with no merge API.
- One empty-commit retrigger per request or car on forges without a rerun API
  (Forgejo), so one flaky run costs a rerun instead of a stopped request.
- State backends: a Kubernetes ConfigMap with resourceVersion compare-and-swap
  (default), or one JSON file with flock compare-and-swap for single-host runs.
- Branch janitors for both forges, a live acceptance harness, fake-server
  contract suites, a container image, a compose sample and a Kubernetes
  manifest set under deploy/.