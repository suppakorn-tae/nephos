//! Unit tests for the users store: usernames, creation and passwords.

use super::*;
use crate::Database;
use crate::TestDatabase;

mod sessions;

pub(super) const HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$\
                    9pXZ0m9K2q3r3H0hH1n2cQ3v0kZ1n3o5Q7s9u1w3y5A8";

pub(super) async fn fresh() -> Option<(TestDatabase, Database)> {
    let test = TestDatabase::new().await.ok()?;
    let db = Database::connect(test.url()).await.ok()?;
    Some((test, db))
}

pub(super) fn new_user(username: &str, is_admin: bool) -> NewUser {
    NewUser {
        username: username.to_owned(),
        first_name: "First".to_owned(),
        last_name: "Last".to_owned(),
        email: None,
        is_admin,
        password_hash: Some(HASH.to_owned()),
        must_change: false,
    }
}

pub(super) fn token(tag: u8) -> Vec<u8> {
    vec![tag; TOKEN_HASH_LEN]
}

#[test]
fn usernames_follow_the_schema_rule() {
    for valid in [
        "ab",
        "tae",
        "tae.krabtong",
        "a_b-c.d9",
        "a2345678901234567890123456789012",
    ] {
        assert!(valid_username(valid), "{valid}");
    }
    for invalid in [
        "",
        "a",
        "Tae",
        "1tae",
        "tae krab",
        "tae@example.com",
        "tae\n",
        "a23456789012345678901234567890123",
    ] {
        assert!(!valid_username(invalid), "{invalid:?}");
    }
}

#[test]
fn usernames_normalize_to_lower_case_and_trim() {
    assert_eq!(normalize_username("  Tae "), "tae");
    assert_eq!(normalize_username("TAE"), "tae");
}

#[tokio::test]
async fn create_reads_back_with_a_password() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let created = create(db.pool(), None, &new_user("tae", true))
        .await
        .expect("create");
    assert_eq!(created.username, "tae");
    assert!(created.is_admin);
    assert!(created.has_password);
    assert!(!created.disabled);
    assert!(!created.must_change);

    assert_eq!(get(db.pool(), created.id).await.expect("get"), created);
    let found = find_by_username(db.pool(), "tae").await.expect("find");
    assert_eq!(found.as_ref(), Some(&created));
    assert!(
        find_by_username(db.pool(), "nobody")
            .await
            .expect("find")
            .is_none()
    );
    assert_eq!(list(db.pool()).await.expect("list").len(), 1);

    let credential = password_credential(db.pool(), created.id)
        .await
        .expect("credential")
        .expect("a credential");
    assert_eq!(credential.hash, HASH);
    assert!(!credential.must_change);
}

#[tokio::test]
async fn a_duplicate_username_is_reported_not_stored() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    create(db.pool(), None, &new_user("tae", false))
        .await
        .expect("first");
    let error = create(db.pool(), None, &new_user("tae", false))
        .await
        .expect_err("duplicate");
    assert!(
        matches!(&error, Error::UsernameTaken(name) if name == "tae"),
        "{error}"
    );
    assert_eq!(list(db.pool()).await.expect("list").len(), 1);
}

#[tokio::test]
async fn a_failed_password_leaves_no_user_behind() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let mut broken = new_user("tae", false);
    broken.password_hash = Some("plaintext".to_owned());
    assert!(create(db.pool(), None, &broken).await.is_err());
    assert!(list(db.pool()).await.expect("list").is_empty());
}

#[tokio::test]
async fn a_password_can_be_reset_and_signing_in_is_recorded() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let user = create(db.pool(), None, &new_user("tae", false))
        .await
        .expect("user");
    assert!(user.last_login_at.is_none());
    record_login(db.pool(), user.id).await.expect("login");
    assert!(
        get(db.pool(), user.id)
            .await
            .expect("get")
            .last_login_at
            .is_some()
    );

    let new_hash = "$argon2id$v=19$m=19456,t=2,p=1$b3RoZXJzYWx0b3RoZXJzYQ$\
                   Xk3r8bJ7v0v9i1w2z3y4A5b6C7d8E9f0G1h2I3j4K5l";
    set_password(db.pool(), user.id, new_hash, true)
        .await
        .expect("reset");
    let credential = password_credential(db.pool(), user.id)
        .await
        .expect("credential")
        .expect("row");
    assert_eq!(credential.hash, new_hash);
    assert!(credential.must_change);
    assert!(get(db.pool(), user.id).await.expect("get").must_change);
}

#[tokio::test]
async fn a_missing_user_is_not_found() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let id = Uuid::now_v7();
    assert!(matches!(get(db.pool(), id).await, Err(Error::NotFound(_))));
    let change = UserChange {
        first_name: "A".to_owned(),
        last_name: "B".to_owned(),
        email: None,
        is_admin: false,
        disabled: false,
    };
    assert!(matches!(
        update(db.pool(), id, &change).await,
        Err(Error::NotFound(_))
    ));
}
