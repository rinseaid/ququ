# Optional Forgejo integration

This proposal adds two optional Rust components alongside QuQu:

- `forgejo-coordinator` receives signed Forgejo webhooks and schedules one
  Kubernetes Job running `ququ once` per reconciliation pass.
- `forgejo-status` presents a read-only queue projection, with an optional
  browser panel and WebSocket notifications.

QuQu remains the authority for train state and keeps its existing interface.
Neither component requires changes to Forgejo or to QuQu's controller. These
components are experimental and need maintainer review, particularly around
lifecycle, permissions and upstream packaging. No Kubernetes setup is applied
by adding the source.

The implementation has been exercised against Forgejo 15 and QuQu v0.1.1 in a
single-repository pilot. Its examples use placeholders: operators must supply
their own repository, image, URLs, credentials and access policies.
