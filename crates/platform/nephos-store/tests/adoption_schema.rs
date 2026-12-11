//! Adoption lifecycle migration and source reservation schema tests.

use nephos_store::{Database, TestDatabase};
use sqlx::postgres::{PgPool, PgPoolOptions};
use uuid::Uuid;

const MIGRATIONS_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../migrations");

async fn project(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("insert into projects (name) values ('adoption-test') returning id")
        .fetch_one(pool)
        .await
        .expect("insert project")
}

async fn insert_adoption(
    pool: &PgPool,
    project: Uuid,
    vmid: i32,
    node: &str,
    status: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("insert into adoptions (project_id, source_vmid, source_node, method, status) values ($1, $2, $3, 'full_clone', $4::adoption_status)")
        .bind(project).bind(vmid).bind(node).bind(status).execute(pool).await?;
    Ok(())
}

async fn check_reservations(pool: &PgPool, project: Uuid) {
    for (offset, status) in ["copying", "awaiting_confirm", "failed"].iter().enumerate() {
        let vmid = 200 + offset as i32;
        insert_adoption(pool, project, vmid, "node-1", status)
            .await
            .expect("first reservation");
        for other in ["copying", "awaiting_confirm", "failed"] {
            let error = insert_adoption(pool, project, vmid, "node-2", other)
                .await
                .expect_err("duplicate reservation");
            let db_error = error.as_database_error().expect("unique index violation");
            assert_eq!(
                db_error.constraint(),
                Some("adoptions_active_source_vmid_idx")
            );
            assert_eq!(db_error.code().as_deref(), Some("23505"));
        }
    }
    for (offset, status) in ["confirmed", "rolled_back"].iter().enumerate() {
        let vmid = 300 + offset as i32;
        insert_adoption(pool, project, vmid, "node-1", status)
            .await
            .expect("terminal adoption");
        insert_adoption(pool, project, vmid, "node-2", "copying")
            .await
            .expect("new reservation");
    }
    let error = sqlx::query("update adoptions set decision = 'invalid' where source_vmid = 200")
        .execute(pool)
        .await
        .expect_err("invalid decision");
    assert_eq!(
        error.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("23514")
    );
    sqlx::query("update adoptions set decision = 'confirm', source_identity = 'identity', source_task_upid = 'task' where source_vmid = 200")
        .execute(pool).await.expect("valid lifecycle state");
    let nullable: String = sqlx::query_scalar("select is_nullable from information_schema.columns where table_schema = 'public' and table_name = 'virtual_machines' and column_name = 'image_build_id'")
        .fetch_one(pool).await.expect("image column");
    assert_eq!(nullable, "YES");
}

#[tokio::test]
async fn fresh_database_reserves_sources() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("nephos-store: no test Postgres (set NEPHOS_TEST_ADMIN_URL); skipping");
        return;
    };
    let db = Database::connect(test.url())
        .await
        .expect("migrate from empty");
    let project = project(db.pool()).await;
    check_reservations(db.pool(), project).await;
}

#[tokio::test]
async fn upgrade_from_0019_preserves_legacy_rows() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("nephos-store: no test Postgres (set NEPHOS_TEST_ADMIN_URL); skipping");
        return;
    };
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(test.url())
        .await
        .expect("connect");
    let mut paths: Vec<_> = std::fs::read_dir(MIGRATIONS_DIR)
        .expect("migrations directory")
        .map(|entry| entry.expect("migration entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sql"))
        .collect();
    paths.sort();
    for path in paths {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("migration name");
        let version: u32 = name[..4].parse().expect("migration version");
        if version >= 20 {
            break;
        }
        let sql = std::fs::read_to_string(&path).expect("read migration");
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
    }
    let project = project(&pool).await;
    sqlx::query(
        "insert into adoptions (project_id, source_vmid, source_node, method, status, created_at) values
         ($1, 100, 'node-1', 'full_clone', 'copying', '2026-01-01 00:00:00+00'),
         ($1, 100, 'node-2', 'full_clone', 'awaiting_confirm', '2026-01-02 00:00:00+00'),
         ($1, 100, 'node-2', 'full_clone', 'failed', '2026-01-03 00:00:00+00'),
         ($1, 101, 'node-1', 'full_clone', 'failed', '2026-01-01 00:00:00+00'),
         ($1, 101, 'node-1', 'full_clone', 'failed', '2026-01-02 00:00:00+00'),
         ($1, 101, 'node-1', 'full_clone', 'confirmed', '2026-01-03 00:00:00+00')",
    )
        .bind(project)
        .execute(&pool)
        .await
        .expect("seed cross-node and failed duplicates allowed by 0019");
    let legacy_ids: Vec<Uuid> = sqlx::query_scalar("select id from adoptions order by id")
        .fetch_all(&pool)
        .await
        .expect("legacy adoption ids");
    let sql = std::fs::read_to_string(format!("{MIGRATIONS_DIR}/0020_adoption_lifecycle.sql"))
        .expect("read 0020");
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&pool)
        .await
        .expect("upgrade to 0020");
    let legacy: Vec<Uuid> = sqlx::query_scalar(
        "select id from adoptions
         where source_identity is null and source_task_upid is null and decision is null
         order by id",
    )
    .fetch_all(&pool)
    .await
    .expect("legacy adoptions survive");
    assert_eq!(legacy, legacy_ids);
    let statuses: Vec<String> =
        sqlx::query_scalar("select status::text from adoptions order by source_vmid, created_at")
            .fetch_all(&pool)
            .await
            .expect("resolved legacy statuses");
    assert_eq!(
        statuses,
        [
            "rolled_back",
            "awaiting_confirm",
            "rolled_back",
            "rolled_back",
            "failed",
            "confirmed"
        ]
    );
    sqlx::raw_sql(include_str!(
        "../../../../migrations/0021_volume_vmid_purpose.sql"
    ))
    .execute(&pool)
    .await
    .expect("upgrade to 0021");
    sqlx::raw_sql(include_str!(
        "../../../../migrations/0022_adoption_copy_identity.sql"
    ))
    .execute(&pool)
    .await
    .expect("upgrade to 0022");
    let upgraded: Vec<Uuid> = sqlx::query_scalar(
        "select id from adoptions where copy_smbios_uuid is null and copy_vmgenid is null order by id",
    )
    .fetch_all(&pool)
    .await
    .expect("legacy adoptions keep nullable copy identifiers");
    assert_eq!(upgraded, legacy_ids);
    check_reservations(&pool, project).await;
}
