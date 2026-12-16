# Forgejo status panel

This optional service projects QuQu state into a read-only repository-scoped
JSON endpoint. It checks the viewer's Forgejo session and repository access
before reading state. A WebSocket endpoint validates the browser origin and
session, rechecks access before each change notification, and sends only a
signal; the browser then fetches the projected status. It does not expose the
bot token or raw train state. The browser closes its WebSocket when hidden and
checks every 30 seconds while visible if the connection is down or the last
status request failed. A successful request with an open connection stops
the fallback requests.

The prototype is configured for one repository per service. Set
`UIQUQU_FORGEJO_URL` and `UIQUQU_REPOSITORY` (`owner/repo`). Set
`UIQUQU_LISTEN` as needed. For file mode, set `UIQUQU_STATE_FILE` and omit
the three watch settings. For Kubernetes watch mode,
set `UIQUQU_PUBLIC_ORIGIN` to the exact browser origin and set
`UIQUQU_STATE_NAMESPACE` and `UIQUQU_STATE_CONFIGMAP`; the service account
needs `get`, `list` and `watch` on that named ConfigMap. Watch mode reads the
latest state from the Kubernetes API without requiring a file. Partial watch
configuration fails at startup. Both sources use the same projection. Unknown
car statuses are rejected to avoid displaying misleading progress.

`forgejo/body_inner_post.tmpl` is an example Forgejo custom template. Replace
its `owner/repo` placeholders, serve the status endpoint through the same
origin, and provide the browser assets at the path in the template. Forgejo
custom templates require upgrade testing. They are not an upstream extension
API, and the DOM insertion points can change between releases. The origin
proxy must support WebSocket upgrade; the panel is not an authorization
boundary.

Build and test the Rust service with `cargo test --locked`. Build the browser
crate for `wasm32-unknown-unknown`, then run the `prepare_assets` binary with
wasm-bindgen 0.2.105, the compiled wasm path and an output directory. The
produced assets include generated JavaScript glue and WebAssembly.

The integration CI job runs the browser view test in headless Chromium. To run
it locally, install the `wasm32-unknown-unknown` target, `wasm-bindgen-cli`
version 0.2.105 and Chromium, then from the repository root run:

```sh
cargo build --locked --release --target wasm32-unknown-unknown --manifest-path integrations/forgejo-status/browser/Cargo.toml
cargo run --locked --manifest-path integrations/forgejo-status/Cargo.toml --bin prepare_assets -- "$(command -v wasm-bindgen)" integrations/forgejo-status/browser/target/wasm32-unknown-unknown/release/uiququ_browser.wasm /tmp/uiququ-assets
UIQUQU_BROWSER_ASSETS=/tmp/uiququ-assets UIQUQU_CHROMIUM="$(command -v chromium)" cargo test --locked --manifest-path integrations/forgejo-status/Cargo.toml --test browser_views -- --ignored
```

Set `UIQUQU_BROWSER_NO_SANDBOX=1` only if the local test environment cannot run
Chromium's sandbox. The fixture server listens on an ephemeral loopback port;
the tests do not connect to a live Forgejo instance.
