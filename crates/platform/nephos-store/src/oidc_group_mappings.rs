//! Store an OIDC provider's group-to-project role mappings (ACC-03).

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
};

use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::audit::{self, ActorKind, NewAuditEntry, Outcome};

const REPLACE_ACTION: &str = "oidc.group_mappings.replace";

/// One configured group-to-project role mapping.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Mapping {
    /// Exact, case-sensitive group name configured by the administrator.
    pub group_name: String,
    /// Project that the mapping can grant access to.
    pub project_id: Uuid,
    /// Project role as stored in the database: owner, member, or viewer.
    pub role: String,
}

/// The administrator who requested the replacement.
pub struct Actor<'a> {
    /// The administrator's user ID.
    pub user_id: Uuid,
    /// The administrator's username at the time of the change.
    pub username: &'a str,
    /// Request source, when available.
    pub source_ip: Option<IpAddr>,
}

/// Why a mapping read or replacement failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The provider does not exist.
    #[error("no provider has id {0}")]
    ProviderNotFound(Uuid),
    /// The requested project is missing or deleting.
    #[error("project {0} is missing or deleting")]
    ProjectNotFound(Uuid),
    /// The replacement repeats a group and project key.
    #[error("duplicate group mapping for project {0}")]
    DuplicateMapping(Uuid),
    /// The database refused a query.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// The audit entry could not be recorded.
    #[error("audit: {0}")]
    Audit(#[from] crate::Error),
}

/// Returns a provider's mappings for live projects, ordered by group and project ID.
pub async fn list_mappings(pool: &PgPool, provider_id: Uuid) -> Result<Vec<Mapping>, Error> {
    // The outer join distinguishes an empty set from an unknown provider in one snapshot.
    let rows: Vec<(Option<String>, Option<Uuid>, Option<String>)> = sqlx::query_as(
        r#"select m.group_name, m.project_id, m.role::text
           from identity_providers p
           left join (
               oidc_group_mappings m join projects j on j.id = m.project_id and j.deleting_at is null
           ) on m.provider_id = p.id
           where p.id = $1
           order by m.group_name collate "C", m.project_id"#,
    )
    .bind(provider_id)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Err(Error::ProviderNotFound(provider_id));
    }
    Ok(rows
        .into_iter()
        .filter_map(|(group_name, project_id, role)| {
            Some(Mapping {
                group_name: group_name?,
                project_id: project_id?,
                role: role?,
            })
        })
        .collect())
}

/// Replaces a provider's mappings and records the changed keys atomically.
/// Returns the saved mappings in the same order as [`list_mappings`].
pub async fn replace_mappings(
    pool: &PgPool,
    actor: &Actor<'_>,
    provider_id: Uuid,
    mappings: &[Mapping],
) -> Result<Vec<Mapping>, Error> {
    let mut tx = pool.begin().await?;
    let saved = replace_in_tx(&mut tx, actor, provider_id, mappings).await?;
    tx.commit().await?;
    Ok(saved)
}

async fn replace_in_tx(
    conn: &mut PgConnection,
    actor: &Actor<'_>,
    provider_id: Uuid,
    mappings: &[Mapping],
) -> Result<Vec<Mapping>, Error> {
    // Serialize replacements and sign-in reconciliation on the same provider row.
    sqlx::query_scalar::<_, Uuid>(
        "select id from identity_providers where id = $1 for no key update",
    )
    .bind(provider_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(Error::ProviderNotFound(provider_id))?;

    let project_ids: Vec<_> = mappings
        .iter()
        .map(|mapping| mapping.project_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let live = sqlx::query_scalar::<_, Uuid>(
        "select id from projects where id = any($1) and deleting_at is null order by id for share",
    )
    .bind(&project_ids)
    .fetch_all(&mut *conn)
    .await?;
    if let Some(id) = project_ids
        .iter()
        .find(|id| live.binary_search(id).is_err())
    {
        return Err(Error::ProjectNotFound(*id));
    }

    let current: Vec<Mapping> = sqlx::query_as(
        "select group_name, project_id, role::text from oidc_group_mappings
         where provider_id = $1 for update",
    )
    .bind(provider_id)
    .fetch_all(&mut *conn)
    .await?;
    let old: BTreeMap<_, _> = current.iter().map(mapping_entry).collect();
    let mut new = BTreeMap::new();
    for mapping in mappings {
        let (key, role) = mapping_entry(mapping);
        if new.insert(key, role).is_some() {
            return Err(Error::DuplicateMapping(mapping.project_id));
        }
    }

    if old != new {
        write_replacement(&mut *conn, provider_id, mappings).await?;
        audit::record(
            &mut *conn,
            &NewAuditEntry {
                actor_kind: ActorKind::User,
                actor_id: Some(actor.user_id),
                actor_name: actor.username.to_owned(),
                project_id: None,
                action: REPLACE_ACTION.to_owned(),
                target_kind: Some("identity_provider".to_owned()),
                target_id: Some(provider_id),
                operation_id: None,
                outcome: Outcome::Ok,
                source_ip: actor.source_ip,
                detail: Some(json!({ "changes": changed_roles(&old, &new) })),
            },
        )
        .await?;
    }
    Ok(new
        .into_iter()
        .map(|((group_name, project_id), role)| Mapping {
            group_name: group_name.to_owned(),
            project_id,
            role: role.to_owned(),
        })
        .collect())
}

type RolesByKey<'a> = BTreeMap<(&'a str, Uuid), &'a str>;

fn mapping_entry(mapping: &Mapping) -> ((&str, Uuid), &str) {
    ((&mapping.group_name, mapping.project_id), &mapping.role)
}

fn changed_roles(old: &RolesByKey<'_>, new: &RolesByKey<'_>) -> Vec<Value> {
    let keys: BTreeSet<_> = old.keys().chain(new.keys()).collect();
    keys.into_iter()
        .filter_map(|key @ (group_name, project_id)| {
            let old_role = old.get(key);
            let new_role = new.get(key);
            (old_role != new_role).then(|| {
                json!({
                    "group_name": group_name, "project_id": project_id,
                    "old_role": old_role, "new_role": new_role,
                })
            })
        })
        .collect()
}

async fn write_replacement(
    conn: &mut PgConnection,
    provider_id: Uuid,
    mappings: &[Mapping],
) -> Result<(), sqlx::Error> {
    sqlx::query("delete from oidc_group_mappings where provider_id = $1")
        .bind(provider_id)
        .execute(&mut *conn)
        .await?;

    let groups: Vec<_> = mappings
        .iter()
        .map(|mapping| mapping.group_name.as_str())
        .collect();
    let projects: Vec<_> = mappings.iter().map(|mapping| mapping.project_id).collect();
    let roles: Vec<_> = mappings
        .iter()
        .map(|mapping| mapping.role.as_str())
        .collect();
    sqlx::query(
        "insert into oidc_group_mappings (provider_id, group_name, project_id, role)
         select $1, group_name, project_id, role::project_role
         from unnest($2::text[], $3::uuid[], $4::text[]) as m(group_name, project_id, role)",
    )
    .bind(provider_id)
    .bind(groups)
    .bind(projects)
    .bind(roles)
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, TestDatabase, tests::fresh_database};
    use std::time::Duration;

    async fn fixture() -> Option<(TestDatabase, Database, Uuid, Uuid, Uuid, Vec<Uuid>)> {
        let (test, db) = fresh_database().await?;
        let pool = db.pool();
        let (admin, first, second) = sqlx::query_as(
            "with admin as (
                insert into users (username, first_name, last_name, is_admin)
                values ('admin', 'Test', 'Admin', true) returning id
             ), secret as (
                insert into secrets (purpose, key_id, nonce, ciphertext)
                values ('oidc', 'test', decode(repeat('00', 24), 'hex'), '') returning id
             ), providers as (
                insert into identity_providers (name, issuer_url, client_id, client_secret_id, enabled)
                select name, 'https://' || name || '.example.com', 'client', secret.id, false
                from secret cross join (values ('first'), ('second')) as names(name)
                returning id, name
             )
             select admin.id, first.id, second.id from admin
             cross join providers first cross join providers second
             where first.name = 'first' and second.name = 'second'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        let mut projects = sqlx::query_scalar(
            "with created as (insert into projects (name, created_by) values ('alpha', $1), ('beta', $1) returning id)
             insert into project_members (project_id, user_id, role)
             select id, $1, 'owner' from created returning project_id",
        )
        .bind(admin)
        .fetch_all(pool)
        .await
        .unwrap();
        projects.sort_unstable();
        Some((test, db, admin, first, second, projects))
    }

    fn actor(user_id: Uuid) -> Actor<'static> {
        Actor {
            user_id,
            username: "admin",
            source_ip: None,
        }
    }

    fn mapping(group_name: &str, project_id: Uuid, role: &str) -> Mapping {
        Mapping {
            group_name: group_name.into(),
            project_id,
            role: role.into(),
        }
    }

    #[tokio::test]
    async fn lists_live_mappings_and_replaces_or_clears_one_provider() {
        let Some((_test, db, admin, provider, other, projects)) = fixture().await else {
            return;
        };
        let (pool, actor) = (db.pool(), actor(admin));
        let missing = list_mappings(pool, Uuid::nil()).await;
        assert!(matches!(missing, Err(Error::ProviderNotFound(_))));
        assert!(list_mappings(pool, provider).await.unwrap().is_empty());
        let owner = mapping("Group", projects[0], "owner");
        let member = mapping("Group", projects[1], "member");
        let viewer = mapping("group", projects[0], "viewer");
        let unordered = [viewer.clone(), member.clone(), owner.clone()];
        let sorted = [owner.clone(), member, viewer.clone()];
        let saved = replace_mappings(pool, &actor, provider, &unordered).await;
        assert_eq!(saved.unwrap(), sorted);
        assert_eq!(list_mappings(pool, provider).await.unwrap(), sorted);
        let other_set = [owner.clone()];
        let saved = replace_mappings(pool, &actor, other, &other_set).await;
        assert_eq!(saved.unwrap(), other_set);
        let unchanged = replace_mappings(pool, &actor, provider, &sorted).await;
        assert_eq!(unchanged.unwrap(), sorted);
        let events = audit::for_target(pool, provider, 10).await.unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.actor_id, Some(admin));
        assert_eq!(event.actor_name, "admin");
        assert_eq!(event.actor_kind, ActorKind::User);
        assert_eq!(event.action, REPLACE_ACTION);
        assert_eq!(event.target_kind.as_deref(), Some("identity_provider"));
        assert_eq!(event.target_id, Some(provider));
        let expected = json!({"changes": [
            {"group_name": "Group", "project_id": projects[0], "old_role": null, "new_role": "owner"},
            {"group_name": "Group", "project_id": projects[1], "old_role": null, "new_role": "member"},
            {"group_name": "group", "project_id": projects[0], "old_role": null, "new_role": "viewer"},
        ]});
        assert_eq!(event.detail, Some(expected));
        crate::projects::delete_project(pool, projects[1])
            .await
            .unwrap();
        let live = [owner, viewer];
        assert_eq!(list_mappings(pool, provider).await.unwrap(), live);
        for unavailable in [Uuid::nil(), projects[1]] {
            let invalid = [mapping("invalid", unavailable, "owner")];
            let rejected = replace_mappings(pool, &actor, provider, &invalid).await;
            assert!(matches!(rejected, Err(Error::ProjectNotFound(id)) if id == unavailable));
            assert_eq!(list_mappings(pool, provider).await.unwrap(), live);
        }
        let reject_audit = "alter table audit_log add constraint reject_replacement
            check (action <> 'oidc.group_mappings.replace') not valid";
        sqlx::query(reject_audit).execute(pool).await.unwrap();
        let rejected = replace_mappings(pool, &actor, provider, &[]).await;
        assert!(matches!(rejected, Err(Error::Audit(_))));
        assert_eq!(list_mappings(pool, provider).await.unwrap(), live);
        let restore_project = "update projects set deleting_at = null where id = $1";
        let restored = sqlx::query(restore_project)
            .bind(projects[1])
            .execute(pool)
            .await;
        assert_eq!(restored.unwrap().rows_affected(), 1);
        assert_eq!(list_mappings(pool, provider).await.unwrap(), sorted);
        let restore_audit = "alter table audit_log drop constraint reject_replacement";
        sqlx::query(restore_audit).execute(pool).await.unwrap();
        let cleared = replace_mappings(pool, &actor, provider, &[]).await;
        assert!(cleared.unwrap().is_empty());
        assert!(list_mappings(pool, provider).await.unwrap().is_empty());
        assert_eq!(list_mappings(pool, other).await.unwrap(), other_set);
    }

    #[tokio::test]
    async fn competing_replacements_wait_and_last_commit_wins() {
        let Some((_test, db, admin, provider, _, projects)) = fixture().await else {
            return;
        };
        let (pool, actor) = (db.pool(), actor(admin));
        let first = [mapping("first", projects[0], "owner")];
        let second = [
            mapping("second", projects[0], "member"),
            mapping("second", projects[1], "viewer"),
        ];
        let mut tx = pool.begin().await.unwrap();
        let saved = replace_in_tx(&mut tx, &actor, provider, &first).await;
        assert_eq!(saved.unwrap(), first);
        let competing = replace_mappings(pool, &actor, provider, &second);
        tokio::pin!(competing);
        let waiting = tokio::time::timeout(Duration::from_millis(200), &mut competing).await;
        assert!(waiting.is_err());
        tx.commit().await.unwrap();
        assert_eq!(competing.await.unwrap(), second);
        assert_eq!(list_mappings(pool, provider).await.unwrap(), second);
    }
}
