//! Writes platform settings and validates security evidence URLs before storage.

use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{Error, Result, SECURITY_EVIDENCE_URL_KEY, security_evidence_url};

fn validate_image_setting(key: &str, value: &Value) -> Result<()> {
    if key == SECURITY_EVIDENCE_URL_KEY && !value.is_null() {
        security_evidence_url(value).map_err(Error::InvalidSetting)?;
    }
    Ok(())
}

/// Stores a validated admin setting, or deletes the row to restore its default.
pub async fn set_admin_setting(
    pool: &PgPool,
    key: &str,
    value: &Value,
    updated_by: Uuid,
) -> Result<()> {
    validate_image_setting(key, value)?;
    if value.is_null() {
        sqlx::query("DELETE FROM settings WHERE key = $1")
            .bind(key)
            .execute(pool)
            .await?;
    } else {
        sqlx::query(
            "INSERT INTO settings (key, value, updated_by) VALUES ($1, $2, $3) \
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, \
             updated_by = EXCLUDED.updated_by, updated_at = now()",
        )
        .bind(key)
        .bind(value)
        .bind(updated_by)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Writes (inserts or replaces) a setting's JSON value as text.
pub async fn set_setting(pool: &PgPool, key: &str, value: &str) -> Result<()> {
    if key == SECURITY_EVIDENCE_URL_KEY {
        let parsed = serde_json::from_str(value).map_err(|_| {
            Error::InvalidSetting("security evidence URL must be a JSON string or null")
        })?;
        validate_image_setting(key, &parsed)?;
    }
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
