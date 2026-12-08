//! Per-user UI preferences such as the theme.

use super::*;

/// Theme preference. Mirrors the `theme_mode` enum.
#[derive(
    Clone,
    Copy,
    PartialEq,
    Eq,
    Debug,
    sqlx::Type,
    utoipa::ToSchema,
    serde::Serialize,
    serde::Deserialize,
)]
#[sqlx(type_name = "theme_mode", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    /// Follow the operating system / browser preference.
    System,
    /// Always use the light theme.
    Light,
    /// Always use the dark theme.
    Dark,
}

/// Preferences a user can change themselves (AUTH-07, UX-07, UX-09).
#[derive(Clone, Debug)]
pub struct UserPreferences {
    /// First name.
    pub first_name: String,
    /// Last name.
    pub last_name: String,
    /// IANA time zone name (e.g. "Asia/Bangkok"); `None` clears to default.
    pub timezone: Option<String>,
    /// Theme preference: system, light, or dark.
    pub theme: ThemeMode,
}

/// Updates a user's own preferences (name, timezone, theme).
///
/// This does not require admin rights and does not check the last-admin guard.
pub async fn update_preferences(pool: &PgPool, id: Uuid, prefs: &UserPreferences) -> Result<User> {
    let mut tx = pool.begin().await?;
    let _current = match by_id(&mut *tx, id).await? {
        Some(user) => user,
        None => return Err(Error::NotFound(id)),
    };

    apply_preferences(&mut tx, id, prefs).await?;
    let user = by_id(&mut *tx, id).await?.ok_or(Error::NotFound(id))?;
    tx.commit().await?;
    Ok(user)
}

/// Writes the user preferences inside `tx`.
async fn apply_preferences(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
    prefs: &UserPreferences,
) -> Result<()> {
    let sql = "update users set first_name = $2, last_name = $3, timezone = $4, theme = $5, \
               updated_at = now() \
               where id = $1";
    sqlx::query(sql)
        .bind(id)
        .bind(&prefs.first_name)
        .bind(&prefs.last_name)
        .bind(prefs.timezone.as_deref())
        .bind(prefs.theme)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
