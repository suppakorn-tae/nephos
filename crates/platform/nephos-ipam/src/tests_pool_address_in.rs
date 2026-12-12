//! Transactional pseudo-public IP allocation with real foreign keys.

use nephos_store::{Database, TestDatabase};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::allocate_pool_address_in;

async fn setup() -> Option<(TestDatabase, PgPool, Uuid, Uuid)> {
    let database = match TestDatabase::new().await {
        Ok(database) => database,
        Err(error) => {
            eprintln!("nephos-ipam: no test Postgres (set NEPHOS_TEST_ADMIN_URL): {error}");
            return None;
        }
    };
    let db = Database::connect(database.url()).await.expect("migrate");
    let pool = db.pool().clone();
    let project = sqlx::query_scalar("insert into projects (name) values ('lab') returning id")
        .fetch_one(&pool)
        .await
        .expect("project");
    let pool_id = sqlx::query_scalar(
        "insert into ip_pools (name, subnet, range_start, range_end, gateway)
         values ('lan', '10.10.40.0/24', '10.10.40.100', '10.10.40.107', '10.10.40.1')
         returning id",
    )
    .fetch_one(&pool)
    .await
    .expect("IP pool");
    Some((database, pool, project, pool_id))
}

async fn new_ip(conn: &mut PgConnection, project: Uuid, name: &str) -> Uuid {
    sqlx::query_scalar(
        "insert into resources (project_id, kind, name) values ($1, 'ip', $2) returning id",
    )
    .bind(project)
    .bind(name)
    .fetch_one(conn)
    .await
    .expect("IP resource")
}

#[tokio::test]
async fn create_rollback_frees_the_pool_address() {
    let Some((_database, pool, project, pool_id)) = setup().await else {
        return;
    };
    let mut tx = pool.begin().await.expect("transaction");
    let ip = new_ip(&mut tx, project, "rolled-back").await;
    let address = allocate_pool_address_in(&mut tx, pool_id, ip)
        .await
        .expect("allocate against the uncommitted resource");
    tx.rollback().await.expect("rollback");
    let mut tx = pool.begin().await.expect("new transaction");
    let replacement = new_ip(&mut tx, project, "replacement").await;
    assert_eq!(
        allocate_pool_address_in(&mut tx, pool_id, replacement)
            .await
            .expect("reallocate"),
        address
    );
    tx.commit().await.expect("commit");
}

#[tokio::test]
async fn concurrent_create_transactions_allocate_distinct_addresses() {
    let Some((_database, pool, project, pool_id)) = setup().await else {
        return;
    };
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(8));
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..8 {
        let pool = pool.clone();
        let start = start.clone();
        tasks.spawn(async move {
            start.wait().await;
            let mut tx = pool.begin().await.expect("transaction");
            let ip = new_ip(&mut tx, project, &format!("ip-{index}")).await;
            let address = allocate_pool_address_in(&mut tx, pool_id, ip)
                .await
                .expect("allocate");
            tx.commit().await.expect("commit");
            address
        });
    }
    let addresses = tasks.join_all().await;
    assert_eq!(
        addresses
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        8
    );
}
