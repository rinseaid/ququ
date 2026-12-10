# Changelog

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