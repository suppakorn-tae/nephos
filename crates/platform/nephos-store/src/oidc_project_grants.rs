//! Reconcile one linked OIDC identity's project grants with its verified
//! groups (ACC-03, PRJ-06, NFR-04).
//!
//! The sign-in flow owns the transaction: it locks the provider, resolves
//! (or inserts) the linked identity, then calls [`reconcile`] so every
//! write lands in the same transaction as the enabled-user check. Grants
//! apply at the next successful login through that provider. Empty claims
//! remove all grants for that identity; another provider's grants and
//! manual membership rows/metadata survive. Nothing here touches
//! `users.is_admin`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;
use sqlx::{AssertSqlSafe, PgConnection};
use uuid::Uuid;

use crate::audit::{self, ActorKind, NewAuditEntry, Outcome};
use crate::identity_providers::{Provider, UserIdentity};

/// The audit action written once per changed grant.
const RECONCILE_ACTION: &str = "oidc.project_grant.reconcile";

/// Role priority: Owner > Member > Viewer (PRJ-06). Picks the strongest
/// grant when several mappings of one identity's groups point at the same
/// project.
fn role_priority(role: &str) -> u8 {
    match role {
        "owner" => 3,
        "member" => 2,
        "viewer" => 1,
        _ => 0,
    }
}

/// One resulting grant: a project and the role the identity now has in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub project_id: Uuid,
    pub role: String,
}

/// Why a grant reconciliation did not happen.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// No identity has this id.
    #[error("no identity has id {0}")]
    IdentityNotFound(Uuid),
    /// No provider has this id.
    #[error("no provider has id {0}")]
    ProviderNotFound(Uuid),
    /// The identity link already exists (same user/provider or same provider/subject).
    #[error("the identity link already exists")]
    IdentityExists,
    /// The database refused the query.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// The audit entry could not be recorded.
    #[error("audit: {0}")]
    Audit(#[from] crate::Error),
}

/// `Result` with the reconciliation error attached.
pub type Result<T> = std::result::Result<T, Error>;

/// The columns every provider query selects, under the `p` alias.
fn provider_fields() -> String {
    "p.id, p.name, p.issuer_url, p.client_id, p.client_secret_id, \
     p.scopes, p.groups_claim, p.auto_create_users, p.enabled, p.created_at"
        .to_owned()
}

/// The columns every identity query selects, under the `i` alias.
fn identity_fields() -> String {
    "i.id, i.user_id, i.provider_id, i.subject, i.linked_at, i.last_login_at".to_owned()
}

/// The columns returned by INSERT ... RETURNING: bare names, no `i` alias
/// (there is no `AS i` on the INSERT statement).
fn identity_return_fields() -> String {
    "id, user_id, provider_id, subject, linked_at, last_login_at".to_owned()
}

/// Looks up the provider and locks its row `FOR NO KEY UPDATE` inside the
/// caller's transaction, so the callback can recheck `enabled` and the
/// issuer/client/claim config used to verify the token.
pub async fn lock_provider(conn: &mut PgConnection, id: Uuid) -> Result<Option<Provider>> {
    let sql = AssertSqlSafe(format!(
        "select {} from identity_providers p where p.id = $1 for no key update",
        provider_fields()
    ));
    let provider = sqlx::query_as::<_, Provider>(sql)
        .bind(id)
        .fetch_optional(conn)
        .await?;
    Ok(provider)
}

/// Finds a linked identity by `(provider_id, subject)` inside the caller's
/// transaction, or `None`.
pub async fn find_identity_by_provider_subject_in_tx(
    conn: &mut PgConnection,
    provider_id: Uuid,
    subject: &str,
) -> Result<Option<UserIdentity>> {
    let sql = AssertSqlSafe(format!(
        "select {} from user_identities i \
         where i.provider_id = $1 and i.subject = $2",
        identity_fields()
    ));
    let identity = sqlx::query_as::<_, UserIdentity>(sql)
        .bind(provider_id)
        .bind(subject)
        .fetch_optional(conn)
        .await?;
    Ok(identity)
}

/// Creates the link between `user_id` and `provider_id`/`subject` inside
/// the caller's transaction and returns the new identity row.
pub async fn insert_identity(
    conn: &mut PgConnection,
    user_id: Uuid,
    provider_id: Uuid,
    subject: &str,
) -> Result<UserIdentity> {
    let sql = AssertSqlSafe(format!(
        "insert into user_identities (user_id, provider_id, subject) \
         values ($1, $2, $3) \
         returning {}",
        identity_return_fields()
    ));
    let identity = sqlx::query_as::<_, UserIdentity>(sql)
        .bind(user_id)
        .bind(provider_id)
        .bind(subject)
        .fetch_one(conn)
        .await
        .map_err(|error| match error {
            sqlx::Error::Database(db_error) if db_error.code().as_deref() == Some("23505") => {
                Error::IdentityExists
            }
            error => Error::Sql(error),
        })?;
    Ok(identity)
}

/// One linked identity by id inside the caller's transaction, or `None`.
async fn find_identity_by_id(conn: &mut PgConnection, id: Uuid) -> Result<Option<UserIdentity>> {
    let sql = AssertSqlSafe(format!(
        "select {} from user_identities i where i.id = $1",
        identity_fields()
    ));
    let identity = sqlx::query_as::<_, UserIdentity>(sql)
        .bind(id)
        .fetch_optional(conn)
        .await?;
    Ok(identity)
}

/// Records one changed grant in the change transaction itself, so the
/// audit row exists if and only if the grants committed. `old_role` /
/// `new_role` is null for absence (insert / delete).
async fn audit_change(
    conn: &mut PgConnection,
    user_id: Uuid,
    provider_id: Uuid,
    identity_id: Uuid,
    project_id: Uuid,
    old_role: Option<&str>,
    new_role: Option<&str>,
) -> Result<()> {
    audit::record(
        conn,
        &NewAuditEntry {
            actor_kind: ActorKind::System,
            actor_id: None,
            actor_name: "system".to_owned(),
            project_id: Some(project_id),
            action: RECONCILE_ACTION.to_owned(),
            target_kind: Some("user".to_owned()),
            target_id: Some(user_id),
            operation_id: None,
            outcome: Outcome::Ok,
            source_ip: None,
            detail: Some(json!({
                "provider_id": provider_id,
                "identity_id": identity_id,
                "old_role": old_role,
                "new_role": new_role,
            })),
        },
    )
    .await?;
    Ok(())
}

/// Reconciles `identity`'s stored project grants with `groups`, the exact
/// case-sensitive group names verified from the token.
///
/// Every write happens in `conn`, the caller's transaction: the caller has
/// already locked the provider and resolved (or inserted) the identity;
/// `reconcile` re-locks the provider so concurrent mapping changes
/// serialize on the same row. Matching mappings are selected with a bound
/// string array, the highest role wins per project, and only active
/// projects (`deleting_at is null`) count — their rows are locked
/// `FOR SHARE` in UUID order first.
///
/// Returns the identity's grants after reconciliation, ordered by project
/// id. Empty `groups` removes all grants for that identity. No no-op
/// audit events are written.
pub async fn reconcile(
    conn: &mut PgConnection,
    identity_id: Uuid,
    groups: &[String],
) -> Result<Vec<Grant>> {
    let identity = find_identity_by_id(&mut *conn, identity_id)
        .await?
        .ok_or(Error::IdentityNotFound(identity_id))?;
    lock_provider(&mut *conn, identity.provider_id)
        .await?
        .ok_or(Error::ProviderNotFound(identity.provider_id))?;

    let groups: Vec<String> = groups.to_vec();

    // Lock the desired, active project rows in UUID order before reading
    // their mappings, so concurrent reconciles serialize project by project
    // and a project being deleted cannot suddenly lose a grant mid-read.
    let locked: BTreeSet<Uuid> = sqlx::query_scalar::<_, Uuid>(
        "select j.id \
         from projects j \
         where j.deleting_at is null \
           and j.id in ( \
             select distinct m.project_id \
             from oidc_group_mappings m \
             where m.provider_id = $1 \
               and m.group_name = any($2::text[]) \
           ) \
         order by j.id \
         for share",
    )
    .bind(identity.provider_id)
    .bind(&groups)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();

    // Choose the highest role per project among the matching mappings, but
    // only for active projects whose rows were locked above.
    let mappings: Vec<(Uuid, String)> = sqlx::query_as(
        "select m.project_id, m.role::text \
         from oidc_group_mappings m \
         where m.provider_id = $1 \
           and m.group_name = any($2::text[])",
    )
    .bind(identity.provider_id)
    .bind(&groups)
    .fetch_all(&mut *conn)
    .await?;

    let mut desired: BTreeMap<Uuid, String> = BTreeMap::new();
    for (project_id, role) in &mappings {
        if !locked.contains(project_id) {
            continue;
        }
        let entry = desired.entry(*project_id).or_insert_with(|| role.clone());
        if role_priority(role) > role_priority(entry) {
            *entry = role.clone();
        }
    }

    let stored: BTreeMap<Uuid, String> = sqlx::query_as(
        "select project_id, role::text from oidc_project_grants where identity_id = $1",
    )
    .bind(identity_id)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();

    for (project_id, new_role) in &desired {
        match stored.get(project_id) {
            Some(old_role) if old_role == new_role => continue,
            Some(old_role) => {
                sqlx::query(
                    "update oidc_project_grants set role = $3::project_role \
                     where identity_id = $1 and project_id = $2",
                )
                .bind(identity_id)
                .bind(project_id)
                .bind(new_role)
                .execute(&mut *conn)
                .await?;
                audit_change(
                    &mut *conn,
                    identity.user_id,
                    identity.provider_id,
                    identity_id,
                    *project_id,
                    Some(old_role),
                    Some(new_role),
                )
                .await?;
            }
            None => {
                sqlx::query(
                    "insert into oidc_project_grants (identity_id, project_id, role) \
                     values ($1, $2, $3::project_role)",
                )
                .bind(identity_id)
                .bind(project_id)
                .bind(new_role)
                .execute(&mut *conn)
                .await?;
                audit_change(
                    &mut *conn,
                    identity.user_id,
                    identity.provider_id,
                    identity_id,
                    *project_id,
                    None,
                    Some(new_role),
                )
                .await?;
            }
        }
    }
    for (project_id, old_role) in &stored {
        if !desired.contains_key(project_id) {
            sqlx::query(
                "delete from oidc_project_grants \
                 where identity_id = $1 and project_id = $2",
            )
            .bind(identity_id)
            .bind(project_id)
            .execute(&mut *conn)
            .await?;
            audit_change(
                &mut *conn,
                identity.user_id,
                identity.provider_id,
                identity_id,
                *project_id,
                Some(old_role),
                None,
            )
            .await?;
        }
    }

    Ok(desired
        .into_iter()
        .map(|(project_id, role)| Grant { project_id, role })
        .collect())
}

#[cfg(test)]
mod tests;
