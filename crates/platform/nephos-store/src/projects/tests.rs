//! Database tests for project and membership persistence.

use super::*;
use crate::{Database, TestDatabase};

const HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$9pXZ0m9K2q3r3H0hH1n2cQ3v0kZ1n3o5Q7s9u1w3y5A8";

async fn fresh() -> Option<(TestDatabase, Database)> {
    let test = TestDatabase::new().await.ok()?;
    let db = Database::connect(test.url()).await.ok()?;
    Some((test, db))
}

async fn new_user(db: &Database, username: &str, is_admin: bool) -> crate::users::User {
    crate::users::create(
        db.pool(),
        None,
        &crate::users::NewUser {
            username: username.to_owned(),
            first_name: "First".to_owned(),
            last_name: "Last".to_owned(),
            email: None,
            is_admin,
            password_hash: Some(HASH.to_owned()),
            must_change: false,
        },
    )
    .await
    .expect("create user")
}

async fn make_project(db: &Database, owner: &crate::users::User, name: &str) -> Project {
    create_project(db.pool(), name, Some("a description"), owner.id, None)
        .await
        .expect("create project")
}

#[test]
fn names_follow_the_schema_rule() {
    for valid in [
        "a",
        "ab",
        "project-1",
        "a-b-c",
        "012345678901234567890123456789",
    ] {
        assert!(valid_name(valid), "{valid:?} should be valid");
    }
    for invalid in [
        "",
        "-a",
        "a-",
        "A",
        "project_1",
        "a b",
        "1234567890123456789012345678901",
    ] {
        assert!(!valid_name(invalid), "{invalid:?} should be invalid");
    }
}

#[test]
fn generated_names_follow_the_schema_rule() {
    for _ in 0..10 {
        let name = generate_name();
        assert!(valid_name(&name), "{name} should be valid");
        assert!(name.starts_with("project-"));
    }
}

#[tokio::test]
async fn create_project_makes_creator_the_owner() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let user = new_user(&db, "tae", false).await;
    let project = create_project(db.pool(), "demo", None, user.id, None)
        .await
        .expect("create project");
    assert_eq!(project.name, "demo");
    assert_eq!(project.created_by, user.id);
    assert!(project.deleting_at.is_none());

    let members = list_members(db.pool(), project.id)
        .await
        .expect("list members");
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].user_id, user.id);
    assert_eq!(members[0].role, "owner");
}

#[tokio::test]
async fn empty_name_is_generated() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let user = new_user(&db, "tae", false).await;
    let project = create_project(db.pool(), "", None, user.id, None)
        .await
        .expect("create project");
    assert!(valid_name(&project.name));
    assert!(!project.name.is_empty());

    // Two generated names do not collide.
    let other = create_project(db.pool(), "", None, user.id, None)
        .await
        .expect("create project");
    assert_ne!(project.name, other.name);
}

#[tokio::test]
async fn invalid_and_taken_names_are_refused() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let user = new_user(&db, "tae", false).await;
    create_project(db.pool(), "demo", None, user.id, None)
        .await
        .expect("create project");

    assert!(matches!(
        create_project(db.pool(), "Demo", None, user.id, None).await,
        Err(Error::InvalidName)
    ));
    assert!(matches!(
        create_project(db.pool(), "demo", None, user.id, None).await,
        Err(Error::NameTaken(_))
    ));
}

#[tokio::test]
async fn list_and_get_projects() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let user = new_user(&db, "tae", false).await;
    let first = make_project(&db, &user, "alpha").await;
    let _second = make_project(&db, &user, "beta").await;

    let list = list_projects(db.pool()).await.expect("list");
    let names: Vec<String> = list.iter().map(|p| p.name.clone()).collect();
    assert_eq!(names, vec!["alpha".to_owned(), "beta".to_owned()]);

    let found = get_project(db.pool(), first.id).await.expect("get");
    assert_eq!(found.id, first.id);
    assert_eq!(found.description.as_deref(), Some("a description"));
    assert!(
        get(db.pool(), Uuid::now_v7())
            .await
            .expect("get missing")
            .is_none()
    );
}

#[tokio::test]
async fn update_project_renames() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let user = new_user(&db, "tae", false).await;
    let project = make_project(&db, &user, "alpha").await;

    let renamed = update_project(db.pool(), project.id, Some("beta"), None)
        .await
        .expect("rename");
    assert_eq!(renamed.name, "beta");

    // An empty name, an illegal name and a taken name are all refused.
    assert!(matches!(
        update_project(db.pool(), project.id, Some(""), None).await,
        Err(Error::InvalidName)
    ));
    assert!(matches!(
        update_project(db.pool(), project.id, Some("Demo"), None).await,
        Err(Error::InvalidName)
    ));
    make_project(&db, &user, "gamma").await;
    assert!(matches!(
        update_project(db.pool(), project.id, Some("gamma"), None).await,
        Err(Error::NameTaken(_))
    ));

    // A missing project is not found.
    assert!(matches!(
        update_project(db.pool(), Uuid::now_v7(), Some("nope"), None).await,
        Err(Error::NotFound)
    ));
}

#[tokio::test]
async fn delete_project_marks_deleting_at() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let user = new_user(&db, "tae", false).await;
    let project = make_project(&db, &user, "demo").await;

    delete_project(db.pool(), project.id).await.expect("delete");
    let soft = get(db.pool(), project.id).await.expect("get").expect("row");
    assert!(soft.deleting_at.is_some());

    // Idempotent: deleting again succeeds.
    delete_project(db.pool(), project.id)
        .await
        .expect("delete again");
    assert!(matches!(
        delete_project(db.pool(), Uuid::now_v7()).await,
        Err(Error::NotFound)
    ));
}

#[tokio::test]
async fn delete_project_twice_keeps_the_first_deleting_at() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let user = new_user(&db, "owner", false).await;
    let project = make_project(&db, &user, "demo").await;

    delete_project(db.pool(), project.id).await.expect("delete");
    let first = get_project(db.pool(), project.id)
        .await
        .expect("get project after first delete")
        .deleting_at
        .expect("first delete sets the timestamp");

    // Let PostgreSQL's clock advance past the first timestamp before retrying.
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    delete_project(db.pool(), project.id)
        .await
        .expect("delete again");
    let retried = get_project(db.pool(), project.id)
        .await
        .expect("get project after retry");
    assert_eq!(retried.deleting_at, Some(first));
}

#[tokio::test]
async fn members_add_change_remove() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let owner = new_user(&db, "owner", false).await;
    let member = new_user(&db, "member", false).await;
    let _viewer = new_user(&db, "viewer", false).await;
    let project = make_project(&db, &owner, "demo").await;

    add_member(db.pool(), project.id, member.id, "member", owner.id)
        .await
        .expect("add member");
    let members = list_members(db.pool(), project.id)
        .await
        .expect("list members");
    assert_eq!(members.len(), 2);
    let roles: Vec<String> = members.iter().map(|m| m.role.clone()).collect();
    assert!(roles.contains(&"owner".to_owned()));
    assert!(roles.contains(&"member".to_owned()));

    // Changing role works.
    change_member_role(db.pool(), project.id, member.id, "viewer")
        .await
        .expect("change role");
    let mut roles: Vec<String> = list_members(db.pool(), project.id)
        .await
        .expect("list members")
        .into_iter()
        .map(|m| m.role)
        .collect();
    roles.sort();
    assert_eq!(roles, vec!["owner".to_owned(), "viewer".to_owned()]);

    // Unknown users and unknown memberships are not found.
    assert!(matches!(
        add_member(db.pool(), project.id, Uuid::now_v7(), "member", owner.id).await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        remove_member(db.pool(), project.id, Uuid::now_v7()).await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        change_member_role(db.pool(), project.id, Uuid::now_v7(), "owner").await,
        Err(Error::NotFound)
    ));

    // Adding an existing member is refused.
    assert!(matches!(
        add_member(db.pool(), project.id, member.id, "viewer", owner.id).await,
        Err(Error::MemberExists(_))
    ));

    remove_member(db.pool(), project.id, member.id)
        .await
        .expect("remove member");
    assert_eq!(
        list_members(db.pool(), project.id)
            .await
            .expect("list members")
            .len(),
        1
    );
}

#[tokio::test]
async fn the_last_owner_cannot_leave_or_be_demoted() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let owner = new_user(&db, "owner", false).await;
    let member = new_user(&db, "member", false).await;
    let project = make_project(&db, &owner, "demo").await;
    add_member(db.pool(), project.id, member.id, "member", owner.id)
        .await
        .expect("add member");

    // Demoting the last Owner is refused.
    assert!(matches!(
        change_member_role(db.pool(), project.id, owner.id, "member").await,
        Err(Error::LastOwner)
    ));
    // Removing the last Owner is refused.
    assert!(matches!(
        remove_member(db.pool(), project.id, owner.id).await,
        Err(Error::LastOwner)
    ));

    // With a second Owner, both changes go through.
    add_member(db.pool(), project.id, member.id, "owner", owner.id)
        .await
        .expect_err("member exists");
    let owner2 = new_user(&db, "owner2", false).await;
    add_member(db.pool(), project.id, owner2.id, "owner", owner.id)
        .await
        .expect("add second owner");
    change_member_role(db.pool(), project.id, owner.id, "member")
        .await
        .expect("demote first owner");
    // Removing a non-owner member is fine.
    remove_member(db.pool(), project.id, member.id)
        .await
        .expect("remove member");
    // But removing the last Owner is refused.
    assert!(matches!(
        remove_member(db.pool(), project.id, owner2.id).await,
        Err(Error::LastOwner)
    ));
}

#[tokio::test]
async fn create_project_refuses_past_the_limit() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let user = new_user(&db, "tae", false).await;
    let other = new_user(&db, "other", false).await;
    for name in ["one", "two"] {
        create_project(db.pool(), name, None, user.id, Some(2))
            .await
            .expect("under the limit");
    }
    assert!(matches!(
        create_project(db.pool(), "three", None, user.id, Some(2)).await,
        Err(Error::ProjectLimit(2))
    ));
    // The cap is per creator.
    create_project(db.pool(), "three", None, other.id, Some(2))
        .await
        .expect("another user is not capped by this one");
}

#[tokio::test]
async fn deleted_projects_do_not_count() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let user = new_user(&db, "tae", false).await;
    let first = create_project(db.pool(), "one", None, user.id, Some(1))
        .await
        .expect("create");
    delete_project(db.pool(), first.id).await.expect("delete");
    create_project(db.pool(), "two", None, user.id, Some(1))
        .await
        .expect("a deleting project frees its slot");
}

#[tokio::test]
async fn no_limit_is_unlimited() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let user = new_user(&db, "tae", false).await;
    for name in ["one", "two", "three"] {
        create_project(db.pool(), name, None, user.id, None)
            .await
            .expect("unlimited");
    }
}

/// Seeds an OIDC identity provider, links `user` to it and grants `role` on
/// `project`, without any manual `project_members` row.
async fn add_oidc_grant(pool: &PgPool, user: Uuid, project: Uuid, role: &str) {
    let provider = format!("provider-{}", Uuid::now_v7());
    sqlx::query(
        "with secret as (
             insert into secrets (purpose, key_id, nonce, ciphertext)
             values ('oidc', 'test', repeat('a', 24)::bytea, ''::bytea) returning id
         ), prov as (
             insert into identity_providers (name, issuer_url, client_id, client_secret_id, enabled)
             select $2, 'https://oidc.example.com', 'test-client', id, true from secret returning id
         ), ident as (
             insert into user_identities (user_id, provider_id, subject)
             select $1, id, 'subject-test' from prov returning id
         )
         insert into oidc_project_grants (identity_id, project_id, role)
         select id, $3, $4::project_role from ident",
    )
    .bind(user)
    .bind(&provider)
    .bind(project)
    .bind(role)
    .execute(pool)
    .await
    .expect("seed oidc grant");
}

fn role_of(members: &[MemberView], user_id: Uuid) -> Option<String> {
    members
        .iter()
        .find(|m| m.user_id == user_id)
        .map(|m| m.role.clone())
}

#[tokio::test]
async fn list_members_resolves_effective_roles() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let pool = db.pool();
    let owner = new_user(&db, "owner", false).await;
    let mapped = new_user(&db, "mapped", false).await;
    let project = make_project(&db, &owner, "demo").await;

    // An OIDC-only grant resolves to a member row for a user without any
    // manual membership.
    add_oidc_grant(pool, mapped.id, project.id, "owner").await;
    let members = list_members(pool, project.id).await.expect("list members");
    assert_eq!(members.len(), 2);
    assert_eq!(role_of(&members, mapped.id).as_deref(), Some("owner"));

    // Disagreeing sources: the strongest role wins (manual viewer vs OIDC owner).
    add_member(pool, project.id, mapped.id, "viewer", owner.id)
        .await
        .expect("add manual viewer");
    let members = list_members(pool, project.id).await.expect("list members");
    assert_eq!(members.len(), 2); // one row per user: the view dedupes
    assert_eq!(role_of(&members, mapped.id).as_deref(), Some("owner"));

    // Removing the manual grant leaves the OIDC grant in effect.
    remove_member(pool, project.id, mapped.id)
        .await
        .expect("remove manual grant");
    let members = list_members(pool, project.id).await.expect("list members");
    assert_eq!(members.len(), 2);
    assert_eq!(role_of(&members, mapped.id).as_deref(), Some("owner"));

    // The project list for the mapped user picks the grant up.
    let list = list_projects_for_user(pool, mapped.id)
        .await
        .expect("list projects");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, project.id);
}
