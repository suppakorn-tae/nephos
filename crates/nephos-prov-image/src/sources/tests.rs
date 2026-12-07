//! Tests of the image source validation and CRUD against a real database.
//!
//! Each test starts its own fresh database and returns early when no test
//! PostgreSQL is reachable (the harness prints why).

use super::model::{CreateSource, ImageSourceKind, ImageTrack, UpdateRule, UpdateSource};
use super::store;
use crate::sources::Error;
use nephos_store::{Database, TestDatabase};

const DEFAULT_LOGIN_USER: &str = "ubuntu";

fn new_source(name: &str) -> CreateSource {
    CreateSource {
        name: name.to_owned(),
        source_kind: ImageSourceKind::Ubuntu,
        distro: "ubuntu".to_owned(),
        index_url: Some("https://example.com/ubuntu/index.json".to_owned()),
        track: ImageTrack::Lts,
        offered: 3,
        update_rule: UpdateRule::Releases_security,
        default_release_id: None,
        keep_builds: 3,
        default_login_user: DEFAULT_LOGIN_USER.to_owned(),
        enabled: true,
    }
}

async fn fresh_db() -> Option<(TestDatabase, Database)> {
    let test = TestDatabase::new().await.ok()?;
    let db = Database::connect(test.url()).await.ok()?;
    Some((test, db))
}

#[test]
fn source_validation_rejects_bad_input() {
    let source = new_source("ubuntu");
    let parsed: super::model::Source = source.validate().expect("valid");
    assert_eq!(parsed.name, "ubuntu");

    let mut source = new_source("ubuntu");
    source.name = String::new();
    assert!(matches!(
        source.validate(),
        Err(super::model::ValidationError::EmptyName)
    ));

    let mut source = new_source("ubuntu");
    source.name = "x".repeat(101);
    assert!(matches!(
        source.validate(),
        Err(super::model::ValidationError::NameTooLong)
    ));

    let mut source = new_source("ubuntu");
    source.distro = "Ubuntu".to_owned();
    assert!(matches!(
        source.validate(),
        Err(super::model::ValidationError::InvalidDistro)
    ));

    let mut source = new_source("ubuntu");
    source.default_login_user = String::new();
    assert!(matches!(
        source.validate(),
        Err(super::model::ValidationError::EmptyLoginUser)
    ));

    let mut source = new_source("ubuntu");
    source.offered = 0;
    assert!(matches!(
        source.validate(),
        Err(super::model::ValidationError::OfferedMustBePositive)
    ));

    let mut source = new_source("ubuntu");
    source.keep_builds = 0;
    assert!(matches!(
        source.validate(),
        Err(super::model::ValidationError::KeepBuildsMustBePositive)
    ));
}

#[tokio::test]
async fn create_list_get_update_delete_source() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();

    let source = store::create_source(pool, new_source("ubuntu"))
        .await
        .expect("create");

    assert_eq!(source.name, "ubuntu");
    assert_eq!(source.source_kind, ImageSourceKind::Ubuntu);
    assert_eq!(source.track, ImageTrack::Lts);
    assert_eq!(source.offered, 3);
    assert_eq!(source.update_rule, UpdateRule::Releases_security);
    assert!(source.enabled);
    assert!(source.default_release_id.is_none());

    // Listing shows it.
    let list = store::list_sources(pool, false).await.expect("list");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, source.id);

    // Getting it works.
    let found = store::get_source(pool, source.id).await.expect("get");
    assert_eq!(found.id, source.id);

    // Updating changes only the given fields.
    let updated = store::update_source(
        pool,
        source.id,
        UpdateSource {
            name: Some("ubuntu-lts".to_owned()),
            offered: Some(5),
            ..Default::default()
        },
    )
    .await
    .expect("update");
    assert_eq!(updated.name, "ubuntu-lts");
    assert_eq!(updated.offered, 5);
    // Unchanged fields keep their values.
    assert_eq!(updated.track, ImageTrack::Lts);
    assert_eq!(updated.update_rule, UpdateRule::Releases_security);

    // Deleting removes it.
    store::delete_source(pool, source.id).await.expect("delete");
    assert!(matches!(
        store::get_source(pool, source.id).await,
        Err(Error::NotFound)
    ));
}

#[tokio::test]
async fn create_source_validates_and_rejects_duplicates() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();

    // Invalid input is refused before it reaches the database.
    let bad = CreateSource {
        name: String::new(),
        ..new_source("x")
    };
    assert!(matches!(
        store::create_source(pool, bad).await,
        Err(Error::Invalid(_))
    ));

    store::create_source(pool, new_source("ubuntu"))
        .await
        .expect("create");

    // The unique name constraint is surfaced as NameTaken.
    assert!(matches!(
        store::create_source(pool, new_source("ubuntu")).await,
        Err(Error::NameTaken(_))
    ));
}

#[tokio::test]
async fn list_sources_filters_by_enabled() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();

    let enabled = store::create_source(pool, new_source("enabled"))
        .await
        .expect("create");
    let mut disabled = new_source("disabled");
    disabled.enabled = false;
    let disabled = store::create_source(pool, disabled).await.expect("create");

    let all = store::list_sources(pool, false).await.expect("list all");
    assert_eq!(all.len(), 2);

    let only_enabled = store::list_sources(pool, true).await.expect("list enabled");
    assert_eq!(only_enabled.len(), 1);
    assert_eq!(only_enabled[0].id, enabled.id);
    assert_ne!(only_enabled[0].id, disabled.id);
}

#[tokio::test]
async fn get_and_delete_missing_source_are_not_found() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let missing = uuid::Uuid::now_v7();
    assert!(matches!(
        store::get_source(pool, missing).await,
        Err(Error::NotFound)
    ));
    assert!(matches!(
        store::delete_source(pool, missing).await,
        Err(Error::NotFound)
    ));
}
