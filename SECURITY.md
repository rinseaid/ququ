# Security

QuQu pushes to your target branch and rewrites source branches at landing.
Treat its token as a deployment credential:

- scope it to one repository and give the bot the least role that works;
- keep a tested-commit hook or a push whitelist in place where your forge
  offers one, so the guarantee does not depend on the controller alone;
- the token is never in state, argv or the clone's config; a test asserts it.

The state file or ConfigMap holds the queue, cars and history only, no
secrets. Losing it is harmless: the controller re-clones and rebuilds what it
had not pushed.

Report a vulnerability privately: if your forge supports private issues, open
one there; otherwise contact the maintainer at the address in the repository
metadata. Do not open a public issue with a working exploit.