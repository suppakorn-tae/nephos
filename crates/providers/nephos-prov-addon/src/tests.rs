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

async fn select_addon(pool: &PgPool, name: &str, requires: &[&str]) -> install::Selection {
    let manifest = serde_json::json!({
        "name": name,
        "category": "tool",
        "version": {"static": {"versions": [
            {"version": "1.2.3", "tag": "stable", "preferred": true}
        ]}},
        "scripts": {"ubuntu": {"install": format!("echo {name}")}},
        "requires": requires.iter().map(|dep| serde_json::json!({
            "addon": dep, "version": ">=1.2"
        })).collect::<Vec<_>>(),
    });
    let addon_id = sqlx::query_scalar(
        "INSERT INTO addons (name, display_name, manifest, enabled)
         VALUES ($1, $1, $2, true) RETURNING id",
    )
    .bind(name)
    .bind(manifest.to_string())
    .fetch_one(pool)
    .await
    .unwrap();
    install::Selection {
        addon_id,
        version: "1.2.3".into(),
        tag: "stable".into(),
    }
}

#[tokio::test]
async fn install_plan_orders_dependencies_and_rejects_bad_selections() {
    use install::{Error, Plan};

    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    let first = select_addon(pool, "z-first", &[]).await;
    let second = select_addon(pool, "a-second", &["z-first"]).await;
    let peer = select_addon(pool, "b-peer", &[]).await;
    let third = select_addon(pool, "c-third", &["a-second", "z-first"]).await;
    let mut selection = [third.clone(), second.clone(), first.clone(), peer.clone()];
    let plan = Plan::validate(pool, "ubuntu", &selection).await.unwrap();
    let ordered = [peer, first.clone(), second.clone(), third];
    assert!(plan.installs().iter().map(|i| &i.selection).eq(&ordered));
    selection.reverse();
    assert_eq!(
        Plan::validate(pool, "ubuntu", &selection)
            .await
            .unwrap()
            .installs(),
        plan.installs(),
    );
    assert!(matches!(
        Plan::validate(pool, "ubuntu", std::slice::from_ref(&second)).await,
        Err(Error::Missing { dependency, .. }) if dependency == "z-first"
    ));
    let unknown = install::Selection {
        addon_id: uuid::Uuid::now_v7(),
        ..first
    };
    assert!(matches!(
        Plan::validate(pool, "ubuntu", std::slice::from_ref(&unknown)).await,
        Err(Error::Unknown(id)) if id == unknown.addon_id
    ));

    let left = select_addon(pool, "left", &["right"]).await;
    let right = select_addon(pool, "right", &["left"]).await;
    assert!(matches!(
        Plan::validate(pool, "ubuntu", &[right, left]).await,
        Err(Error::Cycle)
    ));
}

#[tokio::test]
async fn install_plan_records_pending_and_replay_preserves_status() {
    use install::{Error, Plan};

    let Some((_test, db)) = fresh_database().await else {
        return;
    };
    let pool = db.pool();
    sqlx::raw_sql(
        "INSERT INTO image_releases (distro, release, display_name) VALUES ('ubuntu', '24.04', 'Ubuntu');
         INSERT INTO image_builds (release_id, serial, reason)
           SELECT id, '1', 'new_release' FROM image_releases;
         INSERT INTO projects (name) VALUES ('example');
         INSERT INTO resources (project_id, kind, name)
           SELECT id, 'vpc', 'example-vpc' FROM projects;
         INSERT INTO vpcs (id, vrf_vni, sdn_zone)
           SELECT id, 6000, 'zone1' FROM resources WHERE kind = 'vpc';
         INSERT INTO resources (project_id, kind, name, parent_id)
           SELECT project_id, 'subnet', 'example-subnet', id FROM resources WHERE kind = 'vpc';
         INSERT INTO subnets (id, vpc_id, cidr, vni, vnet_id)
           SELECT id, parent_id, '10.10.40.0/24', 7000, 'subnet1' FROM resources WHERE kind = 'subnet';
         INSERT INTO resources (project_id, kind, name, parent_id)
           SELECT project_id, 'vm', 'example-machine', id FROM resources WHERE kind = 'subnet';
         INSERT INTO vmids (vmid, purpose) VALUES (10000, 'vm');
         INSERT INTO storage_classes (name) VALUES ('example');
         INSERT INTO virtual_machines (id, vmid, subnet_id, image_build_id, vcpu, memory_mib,
                                       boot_disk_gib, boot_storage_class_id, mac_address, login_user)
           SELECT id, 10000, parent_id, (SELECT id FROM image_builds), 1, 512,
                  10, (SELECT id FROM storage_classes), '02:00:00:00:00:01', 'example'
             FROM resources WHERE kind = 'vm';",
    )
    .execute(pool)
    .await
    .unwrap();
    let vm = sqlx::query_scalar("SELECT id FROM virtual_machines")
        .fetch_one(pool)
        .await
        .unwrap();
    let chosen = select_addon(pool, "chosen", &[]).await;
    let plan = Plan::validate(pool, "ubuntu", std::slice::from_ref(&chosen))
        .await
        .unwrap();

    let mut tx = pool.begin().await.unwrap();
    plan.record_pending(&mut tx, vm).await.unwrap();
    tx.commit().await.unwrap();
    let initial: (uuid::Uuid, String, String, String) = sqlx::query_as(
        "SELECT addon_id, version, tag, status::text FROM vm_addons WHERE vm_id = $1",
    )
    .bind(vm)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        initial,
        (
            chosen.addon_id,
            chosen.version,
            chosen.tag,
            "pending".into()
        )
    );

    sqlx::query("UPDATE vm_addons SET status = 'installed' WHERE vm_id = $1")
        .bind(vm)
        .execute(pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    plan.record_pending(&mut tx, vm).await.unwrap();
    let changed = Plan::validate(pool, "ubuntu", &[]).await.unwrap();
    assert!(matches!(
        changed.record_pending(&mut tx, vm).await,
        Err(Error::SelectionChanged(id)) if id == vm
    ));
    tx.commit().await.unwrap();
    let states: Vec<String> =
        sqlx::query_scalar("SELECT status::text FROM vm_addons WHERE vm_id = $1")
            .bind(vm)
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(states, ["installed"]);
}
