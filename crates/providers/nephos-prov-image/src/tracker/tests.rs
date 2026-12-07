//! Tests of the release index parser and the tracker against recorded index
//! files.
//!
//! Tracker tests start their own fresh database and return early when no test
//! PostgreSQL is reachable (the harness prints why).

use super::Tracker;
use super::parser::{self, PullReason};
use crate::sources::model::{CreateSource, ImageSourceKind, ImageTrack, Source, UpdateRule};
use crate::sources::store;
use crate::sources::store as sources_store;
use nephos_store::{Database, TestDatabase};
use std::collections::BTreeSet;
use std::path::PathBuf;
use time::{Date, Month};
use uuid::Uuid;

fn fixture(name: &str) -> String {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("src/tracker/fixtures");
    path.push(name);
    std::fs::read_to_string(path).expect("read fixture")
}

fn ubuntu_source() -> Source {
    Source {
        id: Uuid::now_v7(),
        name: "ubuntu".to_owned(),
        source_kind: ImageSourceKind::Ubuntu,
        distro: "ubuntu".to_owned(),
        index_url: Some("https://example.com/ubuntu/index.json".to_owned()),
        track: ImageTrack::Lts,
        offered: 3,
        update_rule: UpdateRule::Releases_security,
        default_release_id: None,
        keep_builds: 3,
        default_login_user: "ubuntu".to_owned(),
        enabled: true,
    }
}

async fn fresh_db() -> Option<(TestDatabase, Database)> {
    let test = TestDatabase::new().await.ok()?;
    let db = Database::connect(test.url()).await.ok()?;
    Some((test, db))
}

#[test]
fn parser_reads_the_recorded_ubuntu_index() {
    let releases = parser::parse_index(&fixture("ubuntu-index.json")).expect("parse");
    let versions: Vec<String> = releases.iter().map(|r| r.version.clone()).collect();
    assert_eq!(
        versions,
        vec![
            "26.04".to_owned(),
            "24.04".to_owned(),
            "22.04".to_owned(),
            "24.10".to_owned(),
            "20.04".to_owned()
        ]
    );

    let noble = releases
        .iter()
        .find(|r| r.version == "24.04")
        .expect("24.04");
    assert_eq!(noble.codename.as_deref(), Some("noble"));
    assert_eq!(noble.display_name, "Ubuntu 24.04 LTS");
    assert_eq!(noble.track.as_deref(), Some("lts"));
    assert_eq!(
        noble.eol_standard.map(|d| d.to_string()).as_deref(),
        Some("2029-05-31")
    );

    let oracular = releases
        .iter()
        .find(|r| r.version == "24.10")
        .expect("24.10");
    assert_eq!(oracular.track.as_deref(), Some("stable"));
}

#[test]
fn parser_rejects_entries_without_a_version() {
    let content = r#"[{ "display_name": "no version" }]"#;
    let error = parser::parse_index(content).expect_err("parse");
    assert!(matches!(error, parser::ParserError::MissingVersion(0)));
}

#[test]
fn parser_rejects_invalid_json() {
    let error = parser::parse_index("{ not json").expect_err("parse");
    assert!(matches!(error, parser::ParserError::Invalid(_)));
}

#[tokio::test]
async fn tracker_adds_new_releases_as_families() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();

    let source = sources_store::create_source(pool, ubuntu_source().into())
        .await
        .expect("create");
    let result = Tracker::process_source(pool, &source, &fixture("ubuntu-index.json"))
        .await
        .expect("track");

    // Four LTS releases match the track; the stable 24.10 does not.
    assert_eq!(result.parsed, 4);
    let added: Vec<&str> = result.added.iter().map(|a| a.version.as_str()).collect();
    assert_eq!(
        added,
        vec!["26.04", "24.04", "22.04", "20.04"],
        "every new release is pulled for a new_release reason"
    );
    assert!(
        result
            .added
            .iter()
            .all(|a| matches!(a.reason, PullReason::NewRelease)),
        "new releases carry the new_release reason: {result:?}"
    );

    // The newest three LTS releases are offered (offered = 3); 20.04 is not.
    let offered: BTreeSet<String> = store::list_releases_for_source(pool, source.id)
        .await
        .expect("list releases")
        .into_iter()
        .filter(|r| r.offered)
        .map(|r| r.release)
        .collect();
    assert_eq!(
        offered,
        ["22.04".to_owned(), "24.04".to_owned(), "26.04".to_owned()]
            .into_iter()
            .collect()
    );

    // The default release is the newest offered one.
    let default = sources_store::get_source(pool, source.id)
        .await
        .expect("get source");
    let expected_default = store::get_release_by_version(pool, source.id, "26.04")
        .await
        .expect("get release")
        .expect("26.04")
        .id;
    assert_eq!(default.default_release_id, Some(expected_default));
}

#[tokio::test]
async fn tracker_is_idempotent() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();

    let source = sources_store::create_source(pool, ubuntu_source().into())
        .await
        .expect("create");
    Tracker::process_source(pool, &source, &fixture("ubuntu-index.json"))
        .await
        .expect("first track");
    let second = Tracker::process_source(pool, &source, &fixture("ubuntu-index.json"))
        .await
        .expect("second track");

    // No new releases are added the second time: they already exist.
    // Releases whose standard support has ended are re-recorded as EOL, but
    // nothing new is pulled.
    assert!(
        second
            .added
            .iter()
            .all(|a| matches!(a.reason, PullReason::Eol)),
        "second run only re-records EOL: {second:?}"
    );
    // The offered set and default release are unchanged.
    let offered: BTreeSet<String> = store::list_releases_for_source(pool, source.id)
        .await
        .expect("list releases")
        .into_iter()
        .filter(|r| r.offered)
        .map(|r| r.release)
        .collect();
    assert_eq!(
        offered,
        ["22.04".to_owned(), "24.04".to_owned(), "26.04".to_owned()]
            .into_iter()
            .collect()
    );
    let source = sources_store::get_source(pool, source.id)
        .await
        .expect("get source");
    let expected_default = store::get_release_by_version(pool, source.id, "26.04")
        .await
        .expect("get release")
        .expect("26.04")
        .id;
    assert_eq!(source.default_release_id, Some(expected_default));
}

#[tokio::test]
async fn tracker_records_eol_for_an_existing_release() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();

    let source = sources_store::create_source(pool, ubuntu_source().into())
        .await
        .expect("create");
    // Pre-create 20.04 with a future end-of-standard-support date.
    store::create_release(
        pool,
        source.id,
        &store::NewRelease {
            distro: "ubuntu".to_owned(),
            release: "20.04".to_owned(),
            codename: Some("focal".to_owned()),
            display_name: "Ubuntu 20.04 LTS".to_owned(),
            eol_standard: Some(Date::from_calendar_date(2030, Month::January, 1).unwrap()),
            offered: false,
            login_user: Some("ubuntu".to_owned()),
            keep_builds: 3,
        },
    )
    .await
    .expect("create release");

    let result = Tracker::process_source(pool, &source, &fixture("ubuntu-index.json"))
        .await
        .expect("track");

    // 20.04 already existed; its end-of-support date is now in the past, so
    // it is recorded as pulled for EOL rather than as a new release.
    let focal = result
        .added
        .iter()
        .find(|a| a.version == "20.04")
        .expect("20.04 recorded");
    assert_eq!(focal.reason, PullReason::Eol);
}

#[tokio::test]
async fn tracker_filters_by_track() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();

    let mut stable = ubuntu_source();
    stable.name = "ubuntu-stable".to_owned();
    stable.track = ImageTrack::Stable;
    let source = sources_store::create_source(pool, stable.into())
        .await
        .expect("create");

    let result = Tracker::process_source(pool, &source, &fixture("ubuntu-index.json"))
        .await
        .expect("track");

    // Only the stable 24.10 matches.
    assert_eq!(result.parsed, 1);
    assert_eq!(result.added[0].version, "24.10");
}

impl From<Source> for CreateSource {
    fn from(source: Source) -> Self {
        Self {
            name: source.name,
            source_kind: source.source_kind,
            distro: source.distro,
            index_url: source.index_url,
            track: source.track,
            offered: source.offered,
            update_rule: source.update_rule,
            default_release_id: source.default_release_id,
            keep_builds: source.keep_builds,
            default_login_user: source.default_login_user,
            enabled: source.enabled,
        }
    }
}
