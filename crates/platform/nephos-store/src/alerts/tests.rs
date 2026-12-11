//! Database tests for alerts with per-user read state (MON-05): create is
//! deduplicated by resource and type while open, resolve and re-open, and
//! read state is per user.

use super::*;
use crate::{Database, TestDatabase, projects, tests::fresh_database, users};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

const PASSWORD_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$9pXZ0m9K2q3r3H0hH1n2cQ3v0kZ1n3o5Q7s9u1w3y5A8";

async fn fresh() -> Option<(TestDatabase, Database)> {
    fresh_database().await
}

async fn create_user(pool: &PgPool, username: &str) -> Uuid {
    users::create(
        pool,
        None,
        &users::NewUser {
            username: username.to_owned(),
            first_name: "Test".to_owned(),
            last_name: "User".to_owned(),
            email: None,
            is_admin: false,
            password_hash: Some(PASSWORD_HASH.to_owned()),
            must_change: false,
        },
    )
    .await
    .expect("create user")
    .id
}

async fn create_project(pool: &PgPool, owner: Uuid, name: &str) -> Uuid {
    projects::create_project(pool, name, Some("test project"), owner, None)
        .await
        .expect("create project")
        .id
}

async fn add_member(pool: &PgPool, project_id: Uuid, user_id: Uuid, added_by: Uuid) {
    projects::add_member(pool, project_id, user_id, "member", added_by)
        .await
        .expect("add member");
}

async fn create_resource(pool: &PgPool, project_id: Uuid, kind: &str, name: &str) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "insert into resources (project_id, kind, name) values ($1, $2, $3) returning id",
    )
    .bind(project_id)
    .bind(kind)
    .bind(name)
    .fetch_one(pool)
    .await
    .expect("create resource")
}

async fn fixture(pool: &PgPool) -> (Uuid, Uuid, Uuid, Uuid) {
    // Two users in one project with one resource.
    let alice = create_user(pool, "alice").await;
    let bob = create_user(pool, "bob").await;
    let project = create_project(pool, alice, "alpha").await;
    add_member(pool, project, bob, alice).await;
    let resource = create_resource(pool, project, "vm", "alpha-vm").await;
    (alice, bob, project, resource)
}

/// A duplicate open alert for the same resource and type is not created:
/// the second call returns the existing alert and only one row exists.
#[tokio::test]
async fn duplicate_open_alert_is_not_created() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let (_alice, _bob, project, resource) = fixture(pool).await;
    let alert_type = "vm_stopped";
    let message = "alpha-vm stopped unexpectedly";

    let first = create(pool, project, resource, alert_type, message)
        .await
        .expect("create first");
    let second = create(pool, project, resource, alert_type, message)
        .await
        .expect("create duplicate");

    assert_eq!(first, second, "the duplicate returns the existing alert");
    assert_eq!(first.resolved_at, None);

    let count: (i64,) =
        sqlx::query_as("select count(*) from alerts where resource_id = $1 and alert_type = $2")
            .bind(resource)
            .bind(alert_type)
            .fetch_one(pool)
            .await
            .expect("count alerts");
    assert_eq!(count.0, 1, "only one row exists for the open pair");
}

/// Resolving sets `resolved_at`, re-resolving is a no-op, and creating the
/// same kind+subject after resolve makes a new, open alert.
#[tokio::test]
async fn resolve_and_reopen_creates_a_new_alert() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let (_alice, _bob, project, resource) = fixture(pool).await;
    let alert_type = "fs_full";
    let message = "alpha-vm root filesystem over 90%";

    let first = create(pool, project, resource, alert_type, message)
        .await
        .expect("create");
    assert!(
        resolve(pool, first.id).await.expect("resolve"),
        "open alert resolved"
    );
    assert!(
        !resolve(pool, first.id).await.expect("re-resolve"),
        "re-resolving is a no-op"
    );

    let resolved: (Option<OffsetDateTime>,) =
        sqlx::query_as("select resolved_at from alerts where id = $1")
            .bind(first.id)
            .fetch_one(pool)
            .await
            .expect("read resolved_at");
    assert!(resolved.0.is_some(), "resolved_at is set");

    let second = create(pool, project, resource, alert_type, message)
        .await
        .expect("create after resolve");
    assert_ne!(second.id, first.id, "a new alert is created");
    assert_eq!(second.resolved_at, None, "the new alert is open");
    assert_eq!(second.alert_type, alert_type);
    assert_eq!(second.message, message);

    let count: (i64,) = sqlx::query_as("select count(*) from alerts where resource_id = $1")
        .bind(resource)
        .fetch_one(pool)
        .await
        .expect("count alerts");
    assert_eq!(
        count.0, 2,
        "the resolved alert stays and a new one is added"
    );
}

/// Read state is per user: after one user marks the alert read, the other
/// user's list still shows it unread. Marking read is idempotent.
#[tokio::test]
async fn read_state_is_per_user() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let (alice, bob, project, resource) = fixture(pool).await;
    let alert_type = "cpu_high";
    let message = "alpha-vm cpu above 95% for 15 minutes";

    let alert = create(pool, project, resource, alert_type, message)
        .await
        .expect("create");

    // Both users see the same alert, unread.
    let alice_list = list_for_user(pool, alice).await.expect("alice lists");
    assert_eq!(alice_list.len(), 1);
    assert_eq!(alice_list[0].id, alert.id);
    assert_eq!(alice_list[0].read_at, None, "alice's copy is unread");

    let bob_list = list_for_user(pool, bob).await.expect("bob lists");
    assert_eq!(bob_list.len(), 1);
    assert_eq!(bob_list[0].id, alert.id);
    assert_eq!(bob_list[0].read_at, None, "bob's copy is unread");

    // Alice marks it read; repeating the call is a no-op.
    mark_read(pool, alert.id, alice)
        .await
        .expect("alice marks read");
    mark_read(pool, alert.id, alice)
        .await
        .expect("alice marks read again");

    let alice_list = list_for_user(pool, alice).await.expect("alice lists again");
    assert_eq!(alice_list.len(), 1);
    assert!(alice_list[0].read_at.is_some(), "alice's copy is read");

    // Bob's list is unchanged: still unread.
    let bob_list = list_for_user(pool, bob).await.expect("bob lists again");
    assert_eq!(bob_list.len(), 1);
    assert_eq!(bob_list[0].read_at, None, "bob's copy is still unread");
}

/// A user who is not a member of the alert's project sees no alerts.
#[tokio::test]
async fn non_member_sees_no_alerts() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let (alice, _bob, project, resource) = fixture(pool).await;
    let stranger = create_user(pool, "stranger").await;

    let _alert = create(
        pool,
        project,
        resource,
        "cluster_readonly",
        "alpha is read-only",
    )
    .await
    .expect("create");

    let alice_list = list_for_user(pool, alice).await.expect("alice lists");
    assert_eq!(alice_list.len(), 1);
    let stranger_list = list_for_user(pool, stranger).await.expect("stranger lists");
    assert!(stranger_list.is_empty(), "a non-member sees no alerts");
}
