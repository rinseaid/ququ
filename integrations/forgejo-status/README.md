# Forgejo status panel

This optional service projects QuQu state into a read-only repository-scoped
JSON endpoint. It checks the viewer's Forgejo session and repository access
before reading state. A WebSocket endpoint validates the browser origin and
session, rechecks access before each change notification, and sends only a
signal; the browser then fetches the projected status. It does not expose the
bot token or raw train state. The browser closes its WebSocket when hidden and
falls back to a 30-second refresh when the connection is unavailable.

The prototype is configured for one repository per service. Set
`UIQUQU_FORGEJO_URL`, `UIQUQU_REPOSITORY` (`owner/repo`), and
`UIQUQU_STATE_FILE`. Set `UIQUQU_LISTEN` as needed. For Kubernetes watch mode,
set `UIQUQU_PUBLIC_ORIGIN` to the exact browser origin and set
`UIQUQU_STATE_NAMESPACE` and `UIQUQU_STATE_CONFIGMAP`; the service account
needs `get`, `list` and `watch` on that named ConfigMap. Watch mode reads the
latest state from the Kubernetes API. Without it, the service reads the state
file and the browser uses its refresh fallback.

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
