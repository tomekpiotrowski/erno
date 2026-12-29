---
title: Testing
description: Request specs, factories, and erno test — the consumer test harness
sidebar:
  order: 3
---

Erno apps test at two HTTP-adjacent levels:

| Level | Where | Style |
|-------|--------|--------|
| **Unit** | `#[cfg(test)]` next to the code | `lets_expect!` for domain math |
| **Request** | `api/tests/<family>.rs` | `#[tokio::test]` + `assert_eq!(status)` |

Do **not** retest login, register, password reset, or admin — those live in this crate. Test your routes, `401` on your `CurrentUser` handlers, and a **unit** test of your `UserDataDeleter` if you have one.

Completeness means every input the code accepts has an example for empty, missing, malformed, boundary, and unexpected values — and for the error they produce. There is no coverage-percentage gate.

The Angular app has its own three types (unit, feature, e2e). See [Getting started](/getting-started/) and `erno test`.

## Boot the app you ship

`setup_test` takes the same [`BootConfig`](/api/boot/) `boot()` uses. Sync registry, `UserDataDeleter`, ExtraConfig, and the job-failure hook come along. Do not rebuild `App` by hand.

```toml
[dev-dependencies]
erno-test-utils = { git = "https://github.com/tomekpiotrowski/erno" }
```

```rust
use erno_test_utils::{no_fixtures, setup_test};

#[tokio::test]
async fn health_is_public() {
    let t = setup_test::<Migrator, _>(boot_config(), no_fixtures).await;
    let response = t.server.get("/api/health").await;
    assert_eq!(response.status_code(), 200);
}
```

The test helpers are a crate of their own, not a feature of `erno`, so that `cargo test` and `cargo build` compile `erno` and everything below it only once. That also needs these settings in the `Cargo.toml` at the root of your build:

```toml
[profile.dev]
debug = "line-tables-only"

[profile.dev.build-override]
debug = "line-tables-only"
```

Without them Cargo drops debug information from crates that only macros use, but keeps it once a test dependency uses the same crates, and so compiles them and everything above them twice. Backtraces still show files and lines. Set both to `true` when you need to inspect variables in a debugger. Features you turn on only in `[dev-dependencies]` for a crate `erno` also uses have the same effect, so keep those equal too.

Each call creates a one-connection pool and `BEGIN`. Dropping `TestUtils` issues `ROLLBACK`. Schema drop + migrate + optional fixtures run once per process.

## A database per test run

Each test program (the library's tests, and each `tests/*.rs` file) runs on a Postgres database of its own, so two runs never share one. That holds whether the second run comes from another git worktree of the project or starts in the same one while the first is still going.

The first `setup_test` in a process:

1. **Finds admin access.** It uses `ERNO_ADMIN_DATABASE_URL`, or failing that `[postgres].admin_url` in `~/.erno/config.toml`, which `erno setup` writes.
2. **Drops leftovers.** Any run database of the same test database left by a process that has finished on this machine is dropped.
3. **Creates its own database**, named `<test database>_run_<process id>`, for example `acme_api_test_run_48121`. It is created as the admin role and owned by the role in `config/test.toml`. If the admin role can't hand ownership to that role, the database stays admin-owned, and the app role is granted access and its public schema. The app role never needs permission to create databases.
4. **Labels it** with the comment `erno test run: host=<machine> pid=<process id>`. On Linux, `<machine>` is the machine's name plus its process-id namespace, so a container sharing the host's name still counts as a different machine. Only databases carrying that label, named that way and made on this machine are ever dropped. A database that already has this run's name but can't be shown to be a finished run from here is left alone, and the tests fall back.
5. **Points every connection at it**: the schema set-up, each test's connection, `TestUtils.config` and `test.app()`.

Rust tests have no hook that runs after the last test, so a run's database stays until the next test run on the machine drops it. Until then you can look inside it after a failure. `erno clean` drops leftovers too.

Without admin access, as in continuous integration, or if creating the database fails, tests use the database in `config/test.toml` exactly as before. A failure is printed with the reason. The same happens when the address in `config/test.toml` names no role, because there would be no one to give the database to.

`erno_test_utils::test_boot(router)` builds a minimal `BootConfig<()>` for this crate's own tests.

## Factories, not YAML fixtures

Request specs need per-example rows. Use factories:

```rust
use erno_test_utils::{bearer, no_fixtures, setup_test, verified_user};

#[tokio::test]
async fn list_is_owner_only() {
    let t = setup_test::<Migrator, _>(boot_config(), no_fixtures).await;
    let me = verified_user(&t.db, "a@example.com", "password123").await;
    let response = t
        .server
        .get("/api/sessions")
        .add_header("Authorization", bearer(&t, &me))
        .await;
    assert_eq!(response.status_code(), 200);
}
```

Also exported: `unverified_user`, `no_fixtures`.

`FixtureLoader` runs **once** on the schema-init connection (committed). Use it only for stable reference data every example should see. Mutations in a test still roll back. There is no YAML/JSON fixture format.

## What `TestUtils` gives you

| Field / method | Use |
|----------------|-----|
| `server` | `axum_test::TestServer` |
| `db` | Same connection as the app (inside the test transaction) |
| `sent_emails()` | Mock mailer records |
| `enqueued_jobs()` / `enqueued_jobs_of_type` | Mock job queue |
| `execute_job::<J>(args)` | Run a job against the test DB |

`test.app()` gives a second `App` on the same transaction, for calling code that takes an `App` directly, or for serving a router with changed configuration:

```rust
let mut app = test.app();
app.config.auth.registration = Registration::Closed;
let server = TestServer::new(router(app, my_router)).unwrap();
```

## `erno test`

From the project root (or any subdirectory):

```sh
erno test                    # every default package, e2e last
erno test --api
erno test --app              # Karma unit + feature
erno test --e2e              # Playwright against a live test API
erno test --no-e2e
erno test --package puzzles  # one package by name
erno test --api -- health    # pass-through; one package only
```

The test database in `api/config/test.toml` is created if missing. It is what everything falls back to without admin access. With admin access, each test program runs on [a database of its own](#a-database-per-test-run), and so does the API that the end-to-end tests talk to. Which packages exist, and what each one runs, comes from [`erno.toml`](/cli/#the-package-manifest) in the project root.

`erno test --e2e` binds the API and `ng serve` to unused ports (not `3000`/`4200`) and passes `API_URL` / `APP_URL` into Playwright and the app bundle. It compiles the API (`cargo build`) before waiting on `/liveness`, so a cold compile does not burn the boot window. A leftover `erno dev` on the usual ports cannot satisfy `/liveness`. The API runs on `<test database>_run_<erno's process id>`, so a second `erno test` at the same time keeps its own job queue and mock inbox. The database is dropped after a passing run. After a failing one it is kept and its name printed, and the next test run drops it.

Apps from `erno new` ship `.github/workflows/ci.yml` that mirrors `erno lint` and `erno test`.

## Account deletion

The hook contract and `DELETE /api/account` HTTP behaviour are tested in Erno. Your app unit-tests the deleter impl (insert rows, call `delete_user_data`, assert they are gone). Wiring is covered automatically when request tests pass `boot_config()`.
