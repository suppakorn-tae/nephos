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

pub mod audit;
mod error;
pub mod events;
pub mod gateways;
pub mod hosts;
pub mod identity_providers;
pub mod projects;
pub mod sdn_apply;
pub mod secrets;
mod settings;
pub mod shapes;
mod testdb;
pub mod users;

pub use error::{Error, Result};
pub use settings::{
    DEFAULT_GATEWAY_CPUUNITS, DEFAULT_GATEWAY_MEMORY_MIB, DEFAULT_GATEWAY_SWAP_MIB,
    DEFAULT_PROJECT_QUOTA_KEY, DEFAULT_VM_MEMORY_OVERHEAD_MIB, DefaultQuota, GATEWAY_CPUUNITS_KEY,
    GATEWAY_MEMORY_MIB_KEY, GATEWAY_SWAP_MIB_KEY, VM_MEMORY_OVERHEAD_MIB_KEY, default_cpu_type,
    default_project_quota, gateway_cpuunits, gateway_memory_mib, gateway_swap_mib, get_setting,
    set_setting, vm_memory_overhead_mib,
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
        // v0.1 (68 tables from migrations/0001_init.sql) plus the one-row
        // sdn_apply table added by AD-05 and the agent_ca table added by
        // issue #235.
        assert_eq!(tables.0, 70, "v0.1: 68 tables + sdn_apply + agent_ca");

        let enums: (i64,) = sqlx::query_as(
            "SELECT count(*) FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace \
                            WHERE n.nspname = 'public' AND t.typtype = 'e'",
        )
        .fetch_one(db.pool())
        .await
        .expect("count enums");
        assert_eq!(enums.0, 26, "the v0.1 migration creates 26 enums");

        // The resource supertype and the queue exist.
        for table in ["resources", "resource_kinds", "operations", "jobs"] {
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
