# nephos-store

PostgreSQL access for the Nephos server (sqlx): a connection pool, the
embedded migrations, and the test database harness. Repository functions for
later issues live in this crate, next to the queries they serve. `src/secrets`
(secret encryption) is a separate issue (#12).

## Migrations

Migrations live in the repository-root `migrations/` directory (shared with
the `migrations` CI job) and are **embedded at compile time**; a running
server needs no filesystem access.

```rust
let db = nephos_store::Database::connect(database_url).await?;
// db.pool() is ready to query; every migration has been applied.
```

- `Database::connect` is idempotent: it applies only the migrations that
  have not run yet, so it is safe on every start-up (ARC-02).
- Every connection is opened with `TimeZone=UTC` (DB-05, AD-11).
- Applied migrations are never edited (AGENTS.md); add a new numbered file
  instead.

## Test database harness

Every test gets its own fresh database, created and dropped automatically:

```rust
#[tokio::test]
async fn my_test() {
    let test = nephos_store::TestDatabase::new().await.expect("test Postgres");
    let db = nephos_store::Database::connect(test.url()).await.expect("migrate");
    // ... query through db.pool(); `test` and its database are dropped at
    // the end of the test.
}
```

- **Server.** `NEPHOS_TEST_ADMIN_URL` — a URL whose role can create
  databases (the superuser). Default:
  `postgres://postgres:postgres@localhost:5432/postgres` (the CI postgres:19
  service user).
- **Freshness.** The database is empty when created; migrations run through
  `Database::connect(test.url())`, which also proves the "start on an empty
  database" path in every test.
- **Cleanup.** Dropping the handle terminates remaining connections and
  drops the database; a failure is reported on stderr. Declare the handle
  before any pool obtained from it so the pool goes away first.
- **CI.** The `rust` job runs the tests against a postgres:19 service
  (added by a small CI PR); without a reachable server the tests print a
  notice and skip.
