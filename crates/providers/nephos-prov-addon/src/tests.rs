//! Validation and PostgreSQL replay tests for the built-in catalog.

use nephos_core::addon::VersionSource;
use nephos_store::{Database, TestDatabase};

use super::*;

const NAMES: [&str; 6] = ["docker", "go", "nodejs", "nvidia-cuda", "python", "rust"];

#[test]
fn every_builtin_validates() {
    let mut names = Vec::new();
    for builtin in BUILTINS {
        let manifest = Manifest::from_json(builtin.json)
            .unwrap_or_else(|error| panic!("{}: {error}", builtin.display_name));
        assert!(matches!(manifest.version, VersionSource::Upstream { .. }));
        assert!(manifest.requires.is_empty());
        assert_eq!(
            manifest.devices,
            if manifest.name == "nvidia-cuda" {
                &["gpu"][..]
            } else {
                &[]
            }
        );
        assert!(manifest.scripts["ubuntu"].verify.is_some());
        names.push(manifest.name);
    }
    names.sort();
    assert_eq!(names, NAMES);
}

pub(super) async fn fresh_database() -> Option<(TestDatabase, Database)> {
    let test = match TestDatabase::new().await {
        Ok(test) => test,
        Err(error) if std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none() => {
            eprintln!("nephos-prov-addon: no test Postgres: {error}");
            return None;
        }
        Err(error) => panic!("create the test database: {error}"),
    };
    let db = Database::connect(test.url()).await.expect("migrate");
    Some((test, db))
}

#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
struct CatalogRow {
    name: String,
    id: String,
    manifest: String,
    default_tag: String,
    requires_device: Option<String>,
    enabled: bool,
    builtin: bool,
}

async fn rows(pool: &PgPool) -> Vec<CatalogRow> {
    sqlx::query_as(
        "SELECT name, id::text, manifest, default_tag, requires_device::text, enabled, builtin
         FROM addons ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .expect("read catalog rows")
}

#[tokio::test]
async fn seeding_twice_keeps_one_row_per_builtin() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    seed_builtins(db.pool()).await.expect("first seed");
    let first = rows(db.pool()).await;
    seed_builtins(db.pool()).await.expect("second seed");
    assert_eq!(rows(db.pool()).await, first);
    assert_eq!(
        first
            .iter()
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>(),
        NAMES
    );
    for row in first {
        let embedded = BUILTINS
            .iter()
            .find(|entry| entry.json == row.manifest)
            .expect("raw manifest");
        assert_eq!(
            Manifest::from_json(&row.manifest)
                .expect("stored manifest")
                .name,
            row.name
        );
        assert_eq!(row.default_tag, embedded.default_tag);
        assert_eq!(
            row.requires_device.as_deref(),
            (row.name == "nvidia-cuda").then_some("gpu")
        );
        assert!(row.builtin);
        assert!(!row.enabled);
    }
    let distros: Vec<(String, String)> = sqlx::query_as(
        "SELECT a.name, d.distro FROM addon_distros d JOIN addons a ON a.id = d.addon_id
         ORDER BY a.name, d.distro",
    )
    .fetch_all(db.pool())
    .await
    .expect("read supported distros");
    assert_eq!(
        distros,
        NAMES.map(|name| (name.to_owned(), "ubuntu".to_owned()))
    );
}

#[tokio::test]
async fn reseed_preserves_custom_rows_and_requires_retest_for_changed_manifests() {
    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO addons (name, display_name, manifest) VALUES ('go', 'Custom Go', '{}')",
    )
    .execute(pool)
    .await
    .expect("insert custom entry");
    seed_builtins(pool).await.expect("first seed");
    sqlx::query(
        "UPDATE addons SET enabled = true, tested_at = now() WHERE name IN ('rust', 'python')",
    )
    .execute(pool)
    .await
    .expect("mark two entries as tested");
    sqlx::query("UPDATE addons SET manifest = '{}' WHERE name = 'rust'")
        .execute(pool)
        .await
        .expect("simulate earlier built-in manifest");
    seed_builtins(pool).await.expect("reseed");
    let state: Vec<(String, String, bool, bool, bool)> = sqlx::query_as(
        "SELECT name, manifest, builtin, enabled, tested_at IS NOT NULL
         FROM addons WHERE name IN ('go', 'python', 'rust') ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .expect("read reseeded rows");
    assert_eq!(
        state,
        [
            ("go".into(), "{}".into(), false, false, false),
            (
                "python".into(),
                include_str!("../manifests/python.json").into(),
                true,
                true,
                true
            ),
            (
                "rust".into(),
                include_str!("../manifests/rust.json").into(),
                true,
                false,
                false
            ),
        ]
    );
}
