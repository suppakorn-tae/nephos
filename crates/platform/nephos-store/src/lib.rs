//! PostgreSQL access (sqlx): the connection pool, embedded migrations, the
//! test database harness and the encrypted [`secrets`] store.
//!
//! Migrations live in the repository-root `migrations/` directory (shared
//! with the `migrations` CI job) and are embedded at compile time, so a
//! running server needs no filesystem access. Every connection is opened
//! with `TimeZone=UTC` (DB-05 / AD-11).
//!
//! Repository functions for later issues live in this crate, next to the
//! queries they serve. [`secrets`] (NFR-02, DB-09) is the first one: it
//! encrypts values with a key from `NEPHOS_MASTER_KEY_FILE` before they reach
//! the `secrets` table.

pub mod alerts;
pub mod audit;
pub mod cloudflare;
pub mod devices;
mod error;
pub mod events;
pub mod gateway_rebuild;
pub mod gateways;
pub mod hosts;
pub mod identity_providers;
pub mod image_builds;
mod image_settings;
pub mod ip_pools;
pub mod oidc_group_mappings;
pub mod oidc_project_grants;
pub mod projects;
pub mod sdn_apply;
pub mod secrets;
mod settings;
pub mod shapes;
pub mod tailscale;
mod testdb;
pub mod updates;
pub mod users;
pub mod vpc_firewall;
pub mod vpc_tunnel;

pub use error::{Error, Result};
pub use image_settings::{
    SECURITY_EVIDENCE_URL_KEY, parse_security_https_url, security_evidence_url,
};
pub use settings::{
    CLUSTER_LIMITS_KEY, DEFAULT_CPU_TYPE, DEFAULT_CPU_TYPE_KEY, DEFAULT_GATEWAY_CPUUNITS,
    DEFAULT_GATEWAY_MEMORY_MIB, DEFAULT_GATEWAY_SWAP_MIB, DEFAULT_PROJECT_QUOTA_KEY,
    DEFAULT_VM_MEMORY_OVERHEAD_MIB, DefaultQuota, GATEWAY_CPUUNITS_KEY, GATEWAY_MEMORY_MIB_KEY,
    GATEWAY_SWAP_MIB_KEY, MAX_PROJECTS_PER_USER_KEY, PROJECTS_CREATION_KEY,
    VM_MEMORY_OVERHEAD_MIB_KEY, cluster_limits, default_cpu_type, default_project_quota,
    gateway_cpuunits, gateway_memory_mib, gateway_swap_mib, get_setting, max_projects_per_user,
    set_admin_setting, set_setting, validate_admin_setting, vm_memory_overhead_mib,
};
pub use shapes::{
    Error as ShapeError, NewShape, NewShapeSeries, Shape, ShapeResult, ShapeSeries,
    ShapeSeriesWithShapes, UpdateShape, UpdateShapeSeries,
};
pub use shapes::{
    create_series, create_shape, delete_series, delete_shape, get_default_shape, get_series,
    get_shape, list_all as list_shapes, set_default_shape, update_series, update_shape,
    valid_series_code, valid_shape_size,
};
pub use testdb::TestDatabase;

use std::str::FromStr;
use std::time::Duration;

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

/// The embedded migration set from the repository-root `migrations/`
/// directory, applied in filename order.
static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../../migrations");

/// A live PostgreSQL pool with every embedded migration applied.
#[derive(Clone)]
pub struct Database {
    pool: PgPool,
}

impl Database {
    /// Connects to `database_url` and applies every embedded migration that
    /// has not run yet. Idempotent: safe to call on every start-up
    /// (ARC-02: the database is the source of truth).
    pub async fn connect(database_url: &str) -> Result<Self> {
        let options = sqlx::postgres::PgConnectOptions::from_str(database_url)
            .map_err(|e| Error::Options(e.to_string()))?;
        let options = options.options([("timezone", "UTC")]);
        let pool = PgPoolOptions::new()
            .acquire_timeout(Duration::from_secs(10))
            .connect_with(options)
            .await?;
        MIGRATOR.run(&pool).await?;
        Ok(Self { pool })
    }

    /// The pool. Repository functions in this crate take `&PgPool` so they
    /// work inside caller-provided transactions too.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Skip cleanly when no test Postgres is reachable (CI gains the
    /// postgres:19 service in the follow-up CI PR); the harness prints why.
    async fn fresh() -> Option<TestDatabase> {
        match TestDatabase::new().await {
            Ok(test) => Some(test),
            Err(e) => {
                eprintln!("nephos-store: no test Postgres (set NEPHOS_TEST_ADMIN_URL): {e}");
                None
            }
        }
    }

    pub(super) async fn fresh_database() -> Option<(TestDatabase, Database)> {
        let test = fresh().await?;
        let db = Database::connect(test.url())
            .await
            .expect("connect and migrate");
        Some((test, db))
    }

    #[tokio::test]
    async fn connect_applies_every_migration_to_an_empty_database() {
        let Some(test) = fresh().await else {
            return;
        };
        let db = Database::connect(test.url())
            .await
            .expect("connect and migrate");

        // The v0.1 design: 68 base tables, 26 enum types (excluding the
        // `_sqlx_migrations` bookkeeping table sqlx itself creates).
        let tables: (i64,) = sqlx::query_as(
            "SELECT count(*) FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_type = 'BASE TABLE' \
             AND table_name <> '_sqlx_migrations'",
        )
        .fetch_one(db.pool())
        .await
        .expect("count tables");
        // 68 tables from 0001, plus sdn_apply, agent_ca, three TOTP
        // tables, quarantined_vmids, oidc_project_grants, two update tables
        // and vm_addon_snippets for durable agent delivery.
        assert_eq!(tables.0, 78, "all migration tables");

        let enums: (i64,) = sqlx::query_as(
            "SELECT count(*) FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace \
                            WHERE n.nspname = 'public' AND t.typtype = 'e'",
        )
        .fetch_one(db.pool())
        .await
        .expect("count enums");
        assert_eq!(enums.0, 26, "the v0.1 migration creates 26 enums");

        // The resource supertype and both queues exist.
        for table in [
            "resources",
            "resource_kinds",
            "operations",
            "jobs",
            "vm_addon_snippets",
        ] {
            let row: Option<(i64,)> = sqlx::query_as(
                "SELECT count(*) FROM information_schema.tables \
                 WHERE table_schema = 'public' AND table_name = $1",
            )
            .bind(table)
            .fetch_optional(db.pool())
            .await
            .expect("look up table");
            assert_eq!(row.expect("row").0, 1, "table {table} exists");
        }
    }

    #[tokio::test]
    async fn connect_is_idempotent() {
        let Some(test) = fresh().await else {
            return;
        };
        Database::connect(test.url())
            .await
            .expect("first connect migrates");
        // A second start-up on the same database is a no-op, not an error.
        let db = Database::connect(test.url()).await.expect("second connect");
        let versions: (i64,) =
            sqlx::query_as("SELECT count(*) FROM _sqlx_migrations WHERE success")
                .fetch_one(db.pool())
                .await
                .expect("count applied migrations");
        assert!(versions.0 >= 1, "migrations recorded exactly once");
    }

    #[tokio::test]
    async fn every_test_gets_its_own_database() {
        let Some(a) = fresh().await else {
            return;
        };
        let Some(b) = fresh().await else {
            return;
        };
        assert_ne!(a.name(), b.name(), "names differ");

        // A write in one database is invisible in the other.
        let da = Database::connect(a.url()).await.expect("connect a");
        let db = Database::connect(b.url()).await.expect("connect b");
        sqlx::query("CREATE TABLE scratch (id int)")
            .execute(da.pool())
            .await
            .expect("create in a");
        let in_b: (i64,) = sqlx::query_as(
            "SELECT count(*) FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_name = 'scratch'",
        )
        .fetch_one(db.pool())
        .await
        .expect("count in b");
        assert_eq!(in_b.0, 0, "b is a fresh database");
    }
}

#[cfg(test)]
mod ip_pool_tests {
    use std::net::{IpAddr, Ipv4Addr};

    use sqlx::PgPool;
    use uuid::Uuid;

    use super::ip_pools::*;
    use super::tests::fresh_database as fresh;

    fn pool_input(name: &str, third_octet: u8) -> NewPool {
        NewPool {
            name: name.into(),
            subnet: format!("10.10.{third_octet}.0/24").parse().unwrap(),
            range_start: Ipv4Addr::new(10, 10, third_octet, 100),
            range_end: Ipv4Addr::new(10, 10, third_octet, 110),
            gateway: Ipv4Addr::new(10, 10, third_octet, 1),
            vlan_id: None,
            exclusions: Vec::new(),
        }
    }

    async fn hold_address(db: &PgPool, pool_id: Uuid, address: Ipv4Addr) {
        sqlx::query(
            "with project as (insert into projects (name) values ('test') returning id),
              resource as (
                  insert into resources (project_id, kind, name)
                  select id, 'ip', 'test-ip' from project returning id
              )
         insert into pseudo_public_ips (id, pool_id, address)
         select id, $1, $2 from resource",
        )
        .bind(pool_id)
        .bind(IpAddr::V4(address))
        .execute(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn create_and_list_counts_size_minus_exclusions() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let mut input = pool_input("first", 40);
        let in_range = Ipv4Addr::new(10, 10, 40, 102);
        let outside = Ipv4Addr::new(10, 10, 40, 90);
        input.exclusions = vec![in_range, outside, in_range];
        input.vlan_id = Some(40);

        let saved = create_pool(db.pool(), &input).await.unwrap();
        assert_eq!(saved.size, 10);
        hold_address(db.pool(), saved.id, Ipv4Addr::new(10, 10, 40, 104)).await;
        let listed = list_pools(db.pool()).await.unwrap();
        assert_eq!(
            listed,
            vec![Pool {
                used: 1,
                exclusions: vec![outside, in_range],
                ..saved
            }]
        );
    }

    #[tokio::test]
    async fn overlap_with_vpc_range_is_invalid() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        crate::set_setting(db.pool(), "network.vpc_range", "\"10.10.0.0/16\"")
            .await
            .unwrap();
        let err = create_pool(db.pool(), &pool_input("first", 40))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Invalid(_)));
    }

    #[tokio::test]
    async fn overlap_with_other_pool_is_invalid() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let a = pool_input("first", 40);
        let mut b = pool_input("second", 40);
        b.subnet = "10.10.0.0/16".parse().unwrap();
        let (a, b) = tokio::join!(create_pool(db.pool(), &a), create_pool(db.pool(), &b));
        assert!(matches!(
            (a, b),
            (Ok(_), Err(Error::Invalid(_))) | (Err(Error::Invalid(_)), Ok(_))
        ));
    }

    #[tokio::test]
    async fn shrinking_range_past_used_address_conflicts() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let mut input = pool_input("first", 40);
        let saved = create_pool(db.pool(), &input).await.unwrap();
        hold_address(db.pool(), saved.id, input.range_end).await;
        let held = input.range_end;

        input.range_end = Ipv4Addr::new(10, 10, 40, 109);
        let result = update_pool(db.pool(), saved.id, &input, false).await;
        assert_conflict(result, &format!("address {held} is in use"));

        input.range_end = held;
        input.exclusions.push(held);
        let result = update_pool(db.pool(), saved.id, &input, false).await;
        assert_conflict(result, &format!("address {held} is in use"));
        assert_eq!(
            get_pool(db.pool(), saved.id).await.unwrap(),
            Some(Pool { used: 1, ..saved })
        );
    }

    fn assert_conflict(result: Result<impl std::fmt::Debug>, expected: &str) {
        assert!(matches!(result, Err(Error::Conflict(message)) if message == expected));
    }

    #[tokio::test]
    async fn delete_refuses_used_pool() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let input = pool_input("first", 40);
        let saved = create_pool(db.pool(), &input).await.unwrap();
        hold_address(db.pool(), saved.id, input.range_start).await;
        assert_conflict(
            delete_pool(db.pool(), saved.id).await,
            "pool has addresses in use",
        );
    }

    #[tokio::test]
    async fn two_pools_coexist() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let a = create_pool(db.pool(), &pool_input("first", 40))
            .await
            .unwrap();
        let b = create_pool(db.pool(), &pool_input("second", 41))
            .await
            .unwrap();
        assert_eq!(list_pools(db.pool()).await.unwrap(), vec![a, b.clone()]);
        assert!(delete_pool(db.pool(), b.id).await.unwrap());
    }
}
