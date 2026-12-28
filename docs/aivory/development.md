# Development and releases

## Branches

| Branch | For |
|---|---|
| `cerveau-main` | The main branch: a ZeroClaw release with Aivory's patches on top. There is no `main` |
| `feat/…`, `fix/…`, `docs/…` | One change each, merged by pull request into `cerveau-main` |

This repository is public. Keep secrets, customer data and details of the servers out of code, commits and pull requests. Report a security problem as [SECURITY.md](../../SECURITY.md) says, not in an issue.

## A change to the engine

1. Keep it small and in as few ZeroClaw files as possible, so the next update stays easy.
2. Without the new header or setting, everything must work as before.
3. Give it the next patch number and a row in [CERVEAU_PATCHES.md](../../CERVEAU_PATCHES.md): what, why, files, tests. The rows for patches 0012 to 0038 are missing there; the commits of 0028 to 0038 name their number.
4. Add tests. A change that touches tenants needs one that shows two customers stay apart.

Settings, instructions and skills are not patches. They change without a new build.

## Tests

The toolchain is Rust 1.96.1. The quick tests need no database:

```bash
cargo test --locked -p zeroclaw-memory --test tenant_isolation
cargo test --locked -p zeroclaw-runtime tenant
cargo test --locked -p zeroclaw-gateway tenant::
```

The tests for memory need PostgreSQL with pgvector, those for shared limits need Redis:

```bash
export CERVEAU_TEST_PG_URL="host=127.0.0.1 port=5432 user=cerveau password=cerveau dbname=cerveau_test"
export CERVEAU_TEST_REDIS_URL="redis://127.0.0.1:6379"
cargo test --locked -p zeroclaw-memory --features memory-postgres --test pg_lifecycle
cargo test --locked -p zeroclaw-gateway --lib redis_rate_limiter::
```

| Workflow | Runs | Does |
|---|---|---|
| `cerveau-quick` | On every pull request | The quick tests |
| `cerveau-build` | On `cerveau-main`, or by hand | All Aivory tests, then the release build |

Changes to documentation alone do not start `cerveau-build`.

## Building and releasing

`cerveau-build` makes one program, `zeroclaw`, for 64-bit Linux, and publishes it with its checksum under the release tag `cerveau-cd`. A build from another branch gets a tag of its own.

A merge does not install anything. To install a build:

1. Check that the build is green, and check the checksum of the download.
2. Try it beside the running engine: another port, other folders, an empty database, made-up data.
3. Keep the running program and its settings, so that going back takes one restart.
4. Restart when it is quiet, because running turns end.
5. Check more than `/health`: a request without the secret and one with a wrong secret are refused with 401, a wrong tenant id with 400, and a good request gets an answer. Then ask one agent of the dashboard and one in Suite.

To go back, put the program and settings from before in place and restart.

## Updating from ZeroClaw

```bash
git remote add upstream https://github.com/zeroclaw-labs/zeroclaw.git
git fetch upstream --tags
```

[CERVEAU_PATCHES.md](../../CERVEAU_PATCHES.md) has the steps and the notes for each update. When ZeroClaw has solved the same thing in the meantime, drop our patch and its row.
