# nephos-store

PostgreSQL access for the Nephos server (sqlx): a connection pool, the
embedded migrations, the test database harness, and the encrypted secrets
store. Repository functions for later issues live in this crate, next to the
queries they serve.

## Secrets

`nephos_store::secrets` stores secret values in the `secrets` table as
XChaCha20-Poly1305 ciphertext (NFR-02, DB-09, ARC-10). The data keys come from
the file named by **`NEPHOS_MASTER_KEY_FILE`** (`/etc/nephos/master.key` by
default in the server config), never from the database or its backups.

```rust
use nephos_store::secrets::SecretStore;

let store = SecretStore::from_env()?;          // or from_file(&config.master_key_file)
let id = store.put(db.pool(), "pve_token", b"s3cr3t").await?;
let value = store.get(db.pool(), id).await?;   // Plaintext, redacting Debug
assert_eq!(value.expose(), b"s3cr3t");
store.replace(db.pool(), id, b"rotated").await?; // re-encrypt under the active key
store.delete(db.pool(), id).await?;             // idempotent
```

- **Key file format, version 1.** JSON with the active key id and one or more
  32-byte keys in standard padded base64; more than one key per file so
  rotation is a reload, not a re-encryption of every row:

  ```json
  {
    "version": 1,
    "active_key_id": "2026-01",
    "keys": {
      "2026-01": "q6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6s=",
      "2023-06": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
    }
  }
  ```

  Unknown fields, an unsupported `version`, bad base64, a key that is not 32
  bytes, and an `active_key_id` that is missing from `keys` are all rejected
  when the keys are loaded. The file is the only copy of the platform's
  secrets: keep it outside the database backups, mode `0600`.
- **Rotation.** New writes use `active_key_id`; reads pick the key by the
  row's `key_id`, so old rows stay readable. `get` + `replace` moves a row to
  the active key and stamps `rotated_at`; remove an old key once no row
  references it.
- **AAD.** The row's `purpose` is the associated data, so a ciphertext cannot
  be moved to a different purpose (and changing `purpose` makes the row
  undecryptable).
- **Never leaks.** `Plaintext` has a redacting `Debug` and no `Display`, the
  key handle's `Debug` only lists key ids, key material and plaintext are
  zeroized on drop, and errors name ids but never values (a malformed key file
  reports only the parse position, never the offending value).
- **Residual risks.** The AAD is the `purpose` only, not the row id: someone
  with write access to the database can move a ciphertext (with its nonce)
  onto another row with the same purpose and it still decrypts — DB write
  access already exposes every ciphertext, so this is a documented boundary,
  not a new one. And the key file is the **only** copy of the data keys: there
  is no escrow or backup, so losing it loses every stored secret.
- **Tests.** The unit tests use the [test database harness](#test-database-harness)
  and skip with a printed reason when no Postgres is reachable.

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
