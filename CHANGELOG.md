# Changelog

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