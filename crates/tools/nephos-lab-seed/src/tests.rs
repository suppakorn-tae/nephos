//! Idempotency tests for the seeder (ARC-03): running [`seed`] twice must
//! leave exactly one `hosts`, one `proxmox_connections` and one `secrets` row,
//! with the token secret rotated in place to the newest value. Needs a test
//! Postgres (`NEPHOS_TEST_ADMIN_URL`); it skips cleanly when none is reachable,
//! so `cargo test` stays green on a machine without one. CI runs it against the
//! `postgres:19` service (see `.github/workflows/ci.yml`).

use super::{SeedInput, seed};
use nephos_store::Database;
use nephos_store::TestDatabase;
use nephos_store::secrets::{SecretId, SecretStore};
use sqlx::PgPool;

/// A version 1 key file with one active key, the same shape the other crates'
/// secrets tests use.
const TEST_KEY_FILE: &str = r#"{"version": 1, "active_key_id": "k1", "keys": {"k1": "q6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6s="}}"#;

const FIRST_TOKEN: &str = "pve-token-secret: lab-run-1";
const SECOND_TOKEN: &str = "pve-token-secret: lab-run-2";

/// The inputs [`seed`] needs, with values shaped like the workflow's.
fn test_input(token_secret: &str) -> SeedInput {
    SeedInput {
        api_url: "https://pve.example:8006".to_owned(),
        token_id: "nephos@pve!panel".to_owned(),
        token_secret: token_secret.to_owned(),
        tls_fingerprint: Some(
            "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF".to_owned(),
        ),
        node: "pve-lab".to_owned(),
        vmid_min: 10_000,
        import_storage: "nephos-fixtures".to_owned(),
    }
}

/// A fresh, migrated database; `None` (with a printed reason) when no test
/// Postgres is reachable, mirroring the other crates' test harnesses.
async fn fresh() -> Option<(TestDatabase, Database)> {
    let test = match TestDatabase::new().await {
        Ok(test) => test,
        Err(error) => {
            eprintln!("nephos-lab-seed: no test Postgres (set NEPHOS_TEST_ADMIN_URL): {error}");
            return None;
        }
    };
    let db = match Database::connect(test.url()).await {
        Ok(db) => db,
        Err(error) => {
            eprintln!("nephos-lab-seed: cannot connect to the test database: {error}");
            return None;
        }
    };
    Some((test, db))
}

/// One row per table after two seeding runs, and the secret holding the newest
/// token: the second run must update in place, never add a row.
#[tokio::test]
async fn seeding_twice_leaves_one_row_per_table_and_rotates_the_secret() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let secrets = SecretStore::from_json(TEST_KEY_FILE.as_bytes()).expect("test key file");

    // First run inserts; the second run (a fresh token, as provision mints each
    // run) must rotate the secret and refresh the row instead of adding rows.
    seed(pool, &secrets, &test_input(FIRST_TOKEN))
        .await
        .expect("first seed");
    seed(pool, &secrets, &test_input(SECOND_TOKEN))
        .await
        .expect("second seed");

    let hosts: i64 = sqlx::query_scalar("select count(*) from hosts")
        .fetch_one(pool)
        .await
        .expect("count hosts");
    let host_storages: i64 = sqlx::query_scalar("select count(*) from host_storages")
        .fetch_one(pool)
        .await
        .expect("count host_storages");
    let connections: i64 = sqlx::query_scalar("select count(*) from proxmox_connections")
        .fetch_one(pool)
        .await
        .expect("count proxmox_connections");
    let secrets_rows: i64 = sqlx::query_scalar("select count(*) from secrets")
        .fetch_one(pool)
        .await
        .expect("count secrets");
    assert_eq!(
        (hosts, host_storages, connections, secrets_rows),
        (1, 1, 1, 1),
        "seeding twice must leave exactly one row per table"
    );

    // The connection still points at its one secret, which now holds the newer
    // token (rotated in place by `replace`, not a second row).
    let secret_id: uuid::Uuid =
        sqlx::query_scalar("select token_secret_id from proxmox_connections")
            .fetch_one(pool)
            .await
            .expect("connection secret id");
    let plaintext = secrets
        .get(pool, SecretId::from_uuid(secret_id))
        .await
        .expect("read the stored secret");
    assert_eq!(plaintext.expose(), SECOND_TOKEN.as_bytes());

    // The host row carries the node name in both `name` and `pve_node`, and is
    // sized for the nested PVE boot (`PVE_MEM=10240` in e2e-lab.yml) with the
    // explicit placement ceiling that leaves 1 GiB for PVE's own services —
    // both stable across re-seeds.
    let host: (String, String, i64, Option<i32>) =
        sqlx::query_as("select name, pve_node, memory_mib, memory_limit_mib from hosts")
            .fetch_one(pool)
            .await
            .expect("host row");
    assert_eq!(
        host,
        (
            "pve-lab".to_owned(),
            "pve-lab".to_owned(),
            10_240,
            Some(9_216)
        )
    );
}

/// A third run with the same token as the second is a no-op on row counts: the
/// secret is re-encrypted in place and the rows are refreshed, still one each.
#[tokio::test]
async fn seeding_three_times_is_still_one_row_per_table() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let secrets = SecretStore::from_json(TEST_KEY_FILE.as_bytes()).expect("test key file");

    for token in [FIRST_TOKEN, SECOND_TOKEN, SECOND_TOKEN] {
        seed(pool, &secrets, &test_input(token))
            .await
            .expect("seed");
    }

    let hosts: i64 = sqlx::query_scalar("select count(*) from hosts")
        .fetch_one(pool)
        .await
        .expect("count hosts");
    let host_storages: i64 = sqlx::query_scalar("select count(*) from host_storages")
        .fetch_one(pool)
        .await
        .expect("count host_storages");
    let connections: i64 = sqlx::query_scalar("select count(*) from proxmox_connections")
        .fetch_one(pool)
        .await
        .expect("count proxmox_connections");
    let secrets_rows: i64 = sqlx::query_scalar("select count(*) from secrets")
        .fetch_one(pool)
        .await
        .expect("count secrets");
    assert_eq!(
        (hosts, host_storages, connections, secrets_rows),
        (1, 1, 1, 1)
    );
}

/// The seeded `host_storages` row links the node to the image import storage,
/// which is what the import's `eligible_node` joins on to pick a target node.
#[tokio::test]
async fn the_seeded_host_storage_links_the_node_to_the_import_storage() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool: &PgPool = db.pool();
    let secrets = SecretStore::from_json(TEST_KEY_FILE.as_bytes()).expect("test key file");
    seed(pool, &secrets, &test_input(FIRST_TOKEN))
        .await
        .expect("seed");

    let row: Option<(String, String)> = sqlx::query_as(
        "select h.pve_node, s.pve_storage from hosts h
         join host_storages s on s.host_id = h.id",
    )
    .fetch_optional(pool)
    .await
    .expect("read the host_storages join");
    let (pve_node, pve_storage) = row.expect("a host_storages row exists");
    assert_eq!(pve_node, "pve-lab");
    assert_eq!(pve_storage, "nephos-fixtures");
}

/// The seeded connection is the one `connect_pve` reads back: the guard's pool,
/// tag and VMID floor come from the row, and the secret decrypts to the token.
#[tokio::test]
async fn the_seeded_row_is_readable_as_a_proxmox_connection() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool: &PgPool = db.pool();
    let secrets = SecretStore::from_json(TEST_KEY_FILE.as_bytes()).expect("test key file");
    seed(pool, &secrets, &test_input(FIRST_TOKEN))
        .await
        .expect("seed");

    let row: Option<(String, String, String, i32)> = sqlx::query_as(
        "select api_url, token_id, pool, vmid_min from proxmox_connections order by id limit 1",
    )
    .fetch_optional(pool)
    .await
    .expect("read the connection");
    let (api_url, token_id, pool_name, vmid_min) = row.expect("a connection row exists");
    assert_eq!(api_url, "https://pve.example:8006");
    assert_eq!(token_id, "nephos@pve!panel");
    assert_eq!(pool_name, "nephos");
    assert_eq!(vmid_min, 10_000);
}

/// The lab's storage class exists exactly once and is the default (the
/// create-Virtual-Machine form preselects it), and the node's fixtures storage
/// is linked to it with a recorded capacity: a second run must not add a class
/// or overwrite the capacity.
#[tokio::test]
async fn seeding_twice_leaves_one_default_class_and_links_the_storage() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool: &PgPool = db.pool();
    let secrets = SecretStore::from_json(TEST_KEY_FILE.as_bytes()).expect("test key file");
    seed(pool, &secrets, &test_input(FIRST_TOKEN))
        .await
        .expect("first seed");
    seed(pool, &secrets, &test_input(SECOND_TOKEN))
        .await
        .expect("second seed");

    let classes: i64 = sqlx::query_scalar("select count(*) from storage_classes")
        .fetch_one(pool)
        .await
        .expect("count storage_classes");
    assert_eq!(classes, 1, "seeding twice must leave exactly one class");

    let (name, is_default): (String, bool) =
        sqlx::query_as("select name, is_default from storage_classes")
            .fetch_one(pool)
            .await
            .expect("read the class");
    assert_eq!(name, "fast");
    assert!(is_default, "the create form preselects the default class");

    // The fixtures storage is linked to the class (the only one, enforced by
    // the foreign key) and carries the recorded capacity exactly once: the
    // second run's `coalesce` must not overwrite it.
    let row: Option<(bool, Option<i64>, Option<i64>, bool)> = sqlx::query_as(
        "select storage_class_id is not null, total_bytes, used_bytes,
                observed_at is not null
         from host_storages where pve_storage = 'nephos-fixtures'",
    )
    .fetch_optional(pool)
    .await
    .expect("read the host_storages row");
    let (linked, total, used, observed) = row.expect("a host_storages row exists");
    assert!(linked, "the fixtures storage must be linked to the class");
    assert_eq!(total, Some(32 * 1_073_741_824));
    assert_eq!(used, Some(0));
    assert!(observed, "observed_at must be set");
}
