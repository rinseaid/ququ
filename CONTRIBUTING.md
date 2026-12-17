# Contributing

Code changes move through the repository's own merge train: open a pull
request against `main`, assign the train bot; the train pushes once the car
and every request ahead of it pass. Issues are welcome on their own.

Before opening a pull request:

- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  and `cargo test` must pass (the GitLab suite takes about five minutes);
- anything that changes landing or cleanup behaviour must also pass
  the live acceptance test (`cargo test --test live_acceptance -- --ignored`)
  against a scratch repository you own;
- no secrets, hostnames or deployment paths in code or docs: the repository is
  public and a sanitization grep is part of cutting a release.

Keep the dependency list short: the only runtime requirement beyond the binary is
`git` and `curl`.
