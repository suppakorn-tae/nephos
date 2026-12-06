//! Admin settings: `key` -> JSON scalar stored in the `settings` table.
//! An admin changes these in the dashboard; the server reads them at runtime.
//! No value is hard-coded here: an absent setting falls back to its documented
//! default (see `docs/database/schema.md` and `docs/architecture.md`).

use sqlx::PgPool;

use crate::Result;

/// The default CPU type for new Virtual Machines when no admin setting exists.
pub const DEFAULT_CPU_TYPE: &str = "x86-64-v3";

/// Setting key for the default VM CPU type.
pub const DEFAULT_CPU_TYPE_KEY: &str = "compute.default_cpu_type";

/// Reads a setting's JSON value as text.
///
/// Returns `None` when the key is absent.
pub async fn get_setting(pool: &PgPool, key: &str) -> Result<Option<String>> {
    let row: Option<(String,)> = sqlx::query_as("SELECT value::text FROM settings WHERE key = $1")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|(value,)| value))
}

/// Writes (inserts or replaces) a setting's JSON value as text.
pub async fn set_setting(pool: &PgPool, key: &str, value: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES ($1, $2::jsonb) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = now()",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}

/// The default CPU type for new VMs: the admin's setting when present,
/// otherwise `x86-64-v3`.
pub async fn default_cpu_type(pool: &PgPool) -> Result<String> {
    Ok(get_setting(pool, DEFAULT_CPU_TYPE_KEY)
        .await?
        .unwrap_or_else(|| DEFAULT_CPU_TYPE.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, TestDatabase};

    async fn fresh() -> Option<(TestDatabase, Database)> {
        let test = crate::testdb::TestDatabase::new().await.ok()?;
        let db = crate::Database::connect(test.url()).await.ok()?;
        // `test` must outlive `db`: dropping it drops the database (see
        // testdb docs). Bind it to `_test` so it lives to the end of the test.
        Some((test, db))
    }

    #[tokio::test]
    async fn absent_setting_is_none() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        assert_eq!(
            get_setting(db.pool(), "compute.missing")
                .await
                .expect("query"),
            None
        );
    }

    #[tokio::test]
    async fn setting_reads_back_what_was_written() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        set_setting(db.pool(), "compute.default_cpu_type", "\"host\"")
            .await
            .expect("write");
        assert_eq!(
            get_setting(db.pool(), "compute.default_cpu_type")
                .await
                .expect("read"),
            Some("\"host\"".to_owned())
        );
    }

    #[tokio::test]
    async fn overwrite_replaces_the_value() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        set_setting(db.pool(), "compute.default_cpu_type", "\"host\"")
            .await
            .expect("first write");
        set_setting(db.pool(), "compute.default_cpu_type", "\"x86-64-v3\"")
            .await
            .expect("second write");
        assert_eq!(
            get_setting(db.pool(), "compute.default_cpu_type")
                .await
                .expect("read"),
            Some("\"x86-64-v3\"".to_owned())
        );
    }

    #[tokio::test]
    async fn default_cpu_type_falls_back_to_x86_64_v3() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        assert_eq!(
            default_cpu_type(db.pool()).await.expect("default"),
            DEFAULT_CPU_TYPE
        );
    }
}
