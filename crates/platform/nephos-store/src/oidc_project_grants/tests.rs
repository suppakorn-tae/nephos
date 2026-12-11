//! Database tests for OIDC project grant reconciliation (ACC-03, PRJ-06,
//! NFR-04): the grant diff, identity isolation and audits.

use super::*;
use crate::{Database, TestDatabase, audit, tests::fresh_database};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

async fn fresh() -> Option<(TestDatabase, Database)> {
    fresh_database().await
}

async fn create_provider(pool: &PgPool, name: &str) -> Uuid {
    let secret: (Uuid,) = sqlx::query_as(
        "insert into secrets (purpose, key_id, nonce, ciphertext) \
         values ('oidc', 'test', decode(repeat('00', 24), 'hex'), '') returning id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let issuer = format!("https://{name}.example.com");
    sqlx::query_scalar::<_, Uuid>(
        "insert into identity_providers (name, issuer_url, client_id, client_secret_id, enabled) \
         values ($1, $2, $3, $4, true) returning id",
    )
    .bind(name)
    .bind(&issuer)
    .bind("client")
    .bind(secret.0)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn create_user(pool: &PgPool, username: &str) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "insert into users (username, first_name, last_name) values ($1, 'Test', 'User') returning id",
    )
    .bind(username)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn create_project(pool: &PgPool, name: &str, created_by: Uuid) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "insert into projects (name, created_by) values ($1, $2) returning id",
    )
    .bind(name)
    .bind(created_by)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn create_identity(pool: &PgPool, user_id: Uuid, provider_id: Uuid, subject: &str) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "insert into user_identities (user_id, provider_id, subject) values ($1, $2, $3) returning id",
    )
    .bind(user_id)
    .bind(provider_id)
    .bind(subject)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn create_mapping(
    pool: &PgPool,
    provider_id: Uuid,
    group: &str,
    project_id: Uuid,
    role: &str,
) {
    sqlx::query(
        "insert into oidc_group_mappings (provider_id, group_name, project_id, role) \
         values ($1, $2, $3, $4::project_role)",
    )
    .bind(provider_id)
    .bind(group)
    .bind(project_id)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
}

fn detail_role(event: &audit::AuditEntry, key: &str) -> Option<String> {
    event
        .detail
        .as_ref()
        .and_then(|detail| detail.get(key))
        .and_then(Value::as_str)
        .map(String::from)
}

async fn reconcile_events(pool: &PgPool, user_id: Uuid) -> Vec<audit::AuditEntry> {
    audit::for_target(pool, user_id, 100)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.action == RECONCILE_ACTION)
        .collect()
}

/// Two groups with conflicting roles, punctuation and case-sensitive
/// matching, and an active/deleting project pair: only live matches grant
/// access and Owner wins conflicts.
#[tokio::test]
async fn reconcile_owner_wins_conflicting_roles_case_sensitive_live_projects_only() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let user = create_user(pool, "alice").await;
    let provider = create_provider(pool, "provider-one").await;
    let identity = create_identity(pool, user, provider, "sub-alice").await;
    let alpha = create_project(pool, "alpha", user).await;
    let beta = create_project(pool, "beta", user).await;
    let gamma = create_project(pool, "gamma", user).await;
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(gamma)
        .execute(pool)
        .await
        .unwrap();
    create_mapping(pool, provider, "Admins", alpha, "owner").await;
    create_mapping(pool, provider, "admins", alpha, "viewer").await; // case differs: no match
    create_mapping(pool, provider, "Developers", beta, "owner").await; // one group, strongest role wins
    create_mapping(pool, provider, "SREs", beta, "member").await; // same project, different group
    create_mapping(pool, provider, "Admins", gamma, "owner").await; // deleting project: excluded
    create_mapping(pool, provider, "SREs!", beta, "viewer").await; // punctuation: not in claims

    let mut tx = pool.begin().await.unwrap();
    let mut grants = reconcile(
        &mut tx,
        identity,
        &[
            "Admins".to_owned(),
            "Developers".to_owned(),
            "SREs".to_owned(),
        ],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    grants.sort_by_key(|grant| grant.project_id);
    assert_eq!(
        grants,
        vec![
            Grant {
                project_id: alpha,
                role: "owner".to_owned()
            },
            Grant {
                project_id: beta,
                role: "owner".to_owned()
            },
        ],
        "case-sensitive match, owner wins conflicts, deleting project excluded, punctuation ignored"
    );
    let stored: Vec<(Uuid, String)> = sqlx::query_as(
        "select project_id, role::text from oidc_project_grants where identity_id = $1 order by project_id",
    )
    .bind(identity)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        stored,
        vec![(alpha, "owner".to_owned()), (beta, "owner".to_owned())]
    );
}

/// A downgrade and removal of the last grant, then a retry: one audit per
/// changed grant, null for the absent role, and no further grant audit on
/// the no-op retry.
#[tokio::test]
async fn downgrade_then_removal_audits_each_change_once_with_null_roles() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let user = create_user(pool, "bob").await;
    let provider = create_provider(pool, "provider-two").await;
    let identity = create_identity(pool, user, provider, "sub-bob").await;
    let alpha = create_project(pool, "alpha", user).await;
    create_mapping(pool, provider, "Admins", alpha, "owner").await;

    let mut tx = pool.begin().await.unwrap();
    let grants = reconcile(&mut tx, identity, &["Admins".to_owned()])
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        grants,
        vec![Grant {
            project_id: alpha,
            role: "owner".to_owned()
        }]
    );

    let events = reconcile_events(pool, user).await;
    assert_eq!(events.len(), 1, "one audit for the insert");
    assert_eq!(events[0].actor_kind, ActorKind::System);
    assert_eq!(events[0].actor_id, None);
    assert_eq!(events[0].target_kind.as_deref(), Some("user"));
    assert_eq!(events[0].target_id, Some(user));
    assert_eq!(events[0].project_id, Some(alpha));
    assert_eq!(detail_role(&events[0], "old_role"), None);
    assert_eq!(
        detail_role(&events[0], "new_role"),
        Some("owner".to_owned())
    );

    // Downgrade: the same group now maps to Member.
    sqlx::query(
        "update oidc_group_mappings set role = 'member'::project_role \
         where provider_id = $1 and group_name = $2",
    )
    .bind(provider)
    .bind("Admins")
    .execute(pool)
    .await
    .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let grants = reconcile(&mut tx, identity, &["Admins".to_owned()])
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        grants,
        vec![Grant {
            project_id: alpha,
            role: "member".to_owned()
        }]
    );

    let events = reconcile_events(pool, user).await;
    assert_eq!(events.len(), 2, "one audit for the downgrade");
    assert_eq!(
        detail_role(&events[0], "old_role"),
        Some("owner".to_owned())
    );
    assert_eq!(
        detail_role(&events[0], "new_role"),
        Some("member".to_owned())
    );

    // Remove the last grant: empty claims remove every grant.
    let mut tx = pool.begin().await.unwrap();
    let grants = reconcile(&mut tx, identity, &[]).await.unwrap();
    tx.commit().await.unwrap();
    assert!(grants.is_empty(), "empty claims remove all grants");

    let events = reconcile_events(pool, user).await;
    assert_eq!(events.len(), 3, "one audit for the removal");
    assert_eq!(
        detail_role(&events[0], "old_role"),
        Some("member".to_owned())
    );
    assert_eq!(detail_role(&events[0], "new_role"), None);

    // Retry with no claims: nothing changed, so no further audit.
    let before = reconcile_events(pool, user).await.len();
    let mut tx = pool.begin().await.unwrap();
    let grants = reconcile(&mut tx, identity, &[]).await.unwrap();
    tx.commit().await.unwrap();
    assert!(grants.is_empty());
    assert_eq!(
        reconcile_events(pool, user).await.len(),
        before,
        "no no-op events"
    );
}

/// With manual membership (including added_by/added_at) and two linked
/// providers on the same user, clearing one provider's identity grants
/// leaves the other provider and the manual metadata intact.
#[tokio::test]
async fn manual_membership_and_other_provider_survive_clearing_one_identity() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let user = create_user(pool, "carol").await;
    let provider_a = create_provider(pool, "provider-three").await;
    let provider_b = create_provider(pool, "provider-four").await;
    let identity_a = create_identity(pool, user, provider_a, "sub-carol-a").await;
    let identity_b = create_identity(pool, user, provider_b, "sub-carol-b").await;
    let alpha = create_project(pool, "alpha", user).await;
    let beta = create_project(pool, "beta", user).await;

    // Manual membership with its added_by / added_at metadata.
    sqlx::query(
        "insert into project_members (project_id, user_id, role, added_by, added_at) \
         values ($1, $2, 'owner'::project_role, $3, now())",
    )
    .bind(alpha)
    .bind(user)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    create_mapping(pool, provider_a, "Admins", alpha, "owner").await;
    create_mapping(pool, provider_b, "Admins", beta, "owner").await;

    let mut tx = pool.begin().await.unwrap();
    let grants_a = reconcile(&mut tx, identity_a, &["Admins".to_owned()])
        .await
        .unwrap();
    let grants_b = reconcile(&mut tx, identity_b, &["Admins".to_owned()])
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        grants_a,
        vec![Grant {
            project_id: alpha,
            role: "owner".to_owned()
        }]
    );
    assert_eq!(
        grants_b,
        vec![Grant {
            project_id: beta,
            role: "owner".to_owned()
        }]
    );

    // Clear provider A's identity grants at the next login through A.
    let mut tx = pool.begin().await.unwrap();
    let grants_a = reconcile(&mut tx, identity_a, &[]).await.unwrap();
    tx.commit().await.unwrap();
    assert!(grants_a.is_empty(), "provider A's identity grants cleared");

    // Provider B's grant survives.
    let stored_b: Vec<(Uuid, String)> = sqlx::query_as(
        "select project_id, role::text from oidc_project_grants where identity_id = $1 order by project_id",
    )
    .bind(identity_b)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(stored_b, vec![(beta, "owner".to_owned())]);

    // The manual membership row and its metadata survive.
    let manual = sqlx::query_as::<_, (String, Option<Uuid>, Option<time::OffsetDateTime>)>(
        "select role::text, added_by, added_at from project_members \
         where project_id = $1 and user_id = $2",
    )
    .bind(alpha)
    .bind(user)
    .fetch_optional(pool)
    .await
    .unwrap()
    .expect("manual membership row survives");
    assert_eq!(manual.0, "owner");
    assert_eq!(manual.1, Some(user));
    assert!(manual.2.is_some(), "added_at is recorded");

    // Provider A's mapping configuration itself survives (admin data).
    let mappings_a: Vec<String> = sqlx::query_scalar(
        "select group_name from oidc_group_mappings where provider_id = $1 order by group_name",
    )
    .bind(provider_a)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(mappings_a, vec!["Admins".to_owned()]);

    // Effective membership still reflects the manual row and provider B's grant.
    let effective: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "select project_id, user_id, role::text from project_effective_members \
         where user_id = $1 order by project_id, user_id, role",
    )
    .bind(user)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        effective,
        vec![
            (alpha, user, "owner".to_owned()),
            (beta, user, "owner".to_owned()),
        ]
    );
}

/// Inject an audit failure and roll back the caller transaction: prior
/// grants and identity state remain intact.
#[tokio::test]
async fn audit_failure_rolls_back_the_caller_transaction() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let user = create_user(pool, "dave").await;
    let provider = create_provider(pool, "provider-five").await;
    let identity = create_identity(pool, user, provider, "sub-dave").await;
    let alpha = create_project(pool, "alpha", user).await;
    let beta = create_project(pool, "beta", user).await;
    create_mapping(pool, provider, "Admins", alpha, "owner").await;
    create_mapping(pool, provider, "Developers", beta, "member").await;

    // A prior committed grant.
    let mut tx = pool.begin().await.unwrap();
    let grants = reconcile(&mut tx, identity, &["Admins".to_owned()])
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        grants,
        vec![Grant {
            project_id: alpha,
            role: "owner".to_owned()
        }]
    );

    // Make the next reconcile actually change a grant (alpha owner -> member)
    // so it attempts an audit write.
    sqlx::query(
        "update oidc_group_mappings set role = 'member'::project_role \
         where provider_id = $1 and group_name = $2 and project_id = $3",
    )
    .bind(provider)
    .bind("Admins")
    .bind(alpha)
    .execute(pool)
    .await
    .unwrap();

    // Inject an audit failure: reject the reconcile action on new rows.
    sqlx::query(
        "alter table audit_log add constraint reject_reconcile \
         check (action <> 'oidc.project_grant.reconcile') not valid",
    )
    .execute(pool)
    .await
    .unwrap();

    let mut tx = pool.begin().await.unwrap();
    let result = reconcile(&mut tx, identity, &["Admins".to_owned()]).await;
    assert!(
        matches!(result, Err(Error::Audit(_))),
        "the audit failure fails the reconciliation: {result:?}"
    );
    tx.rollback().await.unwrap();

    // Prior grant intact, nothing from the failed transaction persisted,
    // identity state intact.
    let stored: Vec<(Uuid, String)> = sqlx::query_as(
        "select project_id, role::text from oidc_project_grants where identity_id = $1 order by project_id",
    )
    .bind(identity)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(stored, vec![(alpha, "owner".to_owned())]);
    let identities: Vec<(Uuid, Uuid, String)> =
        sqlx::query_as("select id, user_id, subject from user_identities where id = $1")
            .bind(identity)
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(identities, vec![(identity, user, "sub-dave".to_owned())]);

    // Restore the audit table for the rest of the run.
    sqlx::query("alter table audit_log drop constraint reject_reconcile")
        .execute(pool)
        .await
        .unwrap();
}
