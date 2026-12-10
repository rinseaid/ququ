# Contributing

Code changes move through the repository's own merge train: open a pull
request against `main`, assign the train bot; the train pushes once the car
and every request ahead of it pass. Issues are welcome on their own.

Before opening a pull request:

- the fake-server suites must pass: `python3 test_ququ.py`,
  `python3 test_ququ_forgejo.py`, `python3 test_branch_janitor_forgejo.py`,
  `python3 test_live_acceptance.py`;
- anything that changes landing or cleanup behaviour must also pass
  `live_acceptance.py` against a scratch repository you own;
- no secrets, hostnames or deployment paths in code or docs: the repository is
  public and a sanitization grep is part of cutting a release.

The controller stays one file with no dependencies beyond the standard library
and git. Keep it that way.