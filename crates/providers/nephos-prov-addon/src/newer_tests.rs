//! Newer-version note cases over the cached add-on versions.

use super::*;
use crate::{seed_builtins, tests::fresh_database};

fn rows(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(tag, version)| ((*tag).into(), (*version).into()))
        .collect()
}

fn v(value: &str) -> Version {
    Version::parse(value).unwrap()
}

#[test]
fn an_older_installed_version_is_flagged() {
    let cache = rows(&[("latest", "1.25.10"), ("1.25.9", "1.25.9")]);
    assert_eq!(newer(&cache, &v("1.25.9")), Some(v("1.25.10")));
}

#[test]
fn the_same_version_is_not_flagged() {
    let cache = rows(&[("latest", "1.25.10"), ("1.25.10", "1.25.10")]);
    assert_eq!(newer(&cache, &v("1.25.10")), None);
}

#[test]
fn an_installed_version_newer_than_the_cache_is_not_flagged() {
    let cache = rows(&[("latest", "1.25.10")]);
    assert_eq!(newer(&cache, &v("1.26.0")), None);
}

#[test]
fn an_empty_cache_is_not_flagged() {
    assert_eq!(newer(&[], &v("1.0.0")), None);
}

#[test]
fn without_a_latest_alias_the_highest_exact_version_counts() {
    let cache = rows(&[("1.9.0", "1.9.0"), ("1.10.0", "1.10.0"), ("LTS", "1.9.0")]);
    assert_eq!(newer(&cache, &v("1.9.0")), Some(v("1.10.0")));
}

#[test]
fn prereleases_and_unparseable_rows_are_ignored() {
    let cache = rows(&[("latest", "2.0.0-rc.1"), ("2.0.0-rc.1", "2.0.0-rc.1")]);
    assert_eq!(newer(&cache, &v("1.0.0")), None);
    let cache = rows(&[("latest", "2.0.0-rc.1"), ("1.5.0", "1.5.0"), ("x", "junk")]);
    assert_eq!(newer(&cache, &v("1.0.0")), Some(v("1.5.0")));
}

async fn addon_id(pool: &sqlx::PgPool, name: &str) -> Uuid {
    sqlx::query_scalar("SELECT id FROM addons WHERE name = $1")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn reads_the_cache_and_treats_unknown_or_empty_as_none() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    seed_builtins(pool).await.unwrap();
    let go = addon_id(pool, "go").await;
    // Seeded, never refreshed: the cache is empty.
    assert_eq!(newer_version(pool, go, &v("1.0.0")).await.unwrap(), None);

    sqlx::query(
        "INSERT INTO addon_versions (addon_id, tag, version) VALUES
         ($1, 'latest', '1.25.10'), ($1, '1.25.9', '1.25.9'), ($1, '1.25.10', '1.25.10')",
    )
    .bind(go)
    .execute(pool)
    .await
    .unwrap();
    let flagged = newer_version(pool, go, &v("1.25.9")).await.unwrap();
    assert_eq!(flagged, Some(v("1.25.10")));
    assert_eq!(newer_version(pool, go, &v("1.25.10")).await.unwrap(), None);
    assert_eq!(newer_version(pool, go, &v("1.26.0")).await.unwrap(), None);
    let unknown = Uuid::now_v7();
    assert_eq!(
        newer_version(pool, unknown, &v("1.0.0")).await.unwrap(),
        None
    );
}
