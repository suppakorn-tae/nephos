//! Verify volume VMID reservations on fresh and upgraded databases.

use nephos_store::{Database, TestDatabase};
use sqlx::postgres::PgPoolOptions;

const MIGRATIONS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../migrations");

#[tokio::test]
async fn fresh_database_accepts_volume_purpose() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("nephos-store: no test Postgres; skipping");
        return;
    };
    let db = Database::connect(test.url()).await.expect("migrate");
    sqlx::query("insert into vmids (vmid, purpose) values (10000, 'volume')")
        .execute(db.pool())
        .await
        .expect("reserve volume VMID");
}

#[tokio::test]
async fn upgrade_preserves_existing_purposes_and_accepts_volume() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("nephos-store: no test Postgres; skipping");
        return;
    };
    let pool = PgPoolOptions::new()
        .connect(test.url())
        .await
        .expect("connect");
    let mut paths: Vec<_> = std::fs::read_dir(MIGRATIONS)
        .expect("migrations")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sql"))
        .collect();
    paths.sort();
    for path in paths {
        let name = path.file_name().expect("filename").to_str().expect("utf8");
        let version: u32 = name[..4].parse().expect("version");
        if version >= 21 {
            break;
        }
        let sql = std::fs::read_to_string(&path).expect("read migration");
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await
            .expect("apply migration");
    }
    sqlx::query("insert into vmids (vmid, purpose) values (10000, 'vm'), (10001, 'gateway'), (10002, 'template'), (10003, 'cache')")
        .execute(&pool).await.expect("seed existing purposes");
    let sql = std::fs::read_to_string(format!("{MIGRATIONS}/0021_volume_vmid_purpose.sql"))
        .expect("read 0021");
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(&pool)
        .await
        .expect("upgrade");
    sqlx::query("insert into vmids (vmid, purpose) values (10004, 'volume')")
        .execute(&pool)
        .await
        .expect("reserve volume VMID");
    let purposes: Vec<String> = sqlx::query_scalar("select purpose::text from vmids order by vmid")
        .fetch_all(&pool)
        .await
        .expect("read purposes");
    assert_eq!(purposes, ["vm", "gateway", "template", "cache", "volume"]);
}
