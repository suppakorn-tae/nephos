//! Database fixtures shared by the module tests: a fresh database, and the
//! seeding of a release (family) with builds (issue #40).

use crate::sources::model::{CreateSource, ImageSourceKind, ImageTrack, UpdateRule};
use crate::sources::store as sources_store;
use nephos_store::{Database, TestDatabase};
use sqlx::PgPool;
use uuid::Uuid;

/// Start a database of one's own; `None` when no test PostgreSQL is
/// reachable (the calling test prints why and returns).
pub async fn fresh_db() -> Option<(TestDatabase, Database)> {
    let test = TestDatabase::new().await.ok()?;
    let db = Database::connect(test.url()).await.ok()?;
    Some((test, db))
}

/// Everything needed to plant one build under a fresh release.
pub struct Seed<'a> {
    /// The upstream serial of the build.
    pub serial: &'a str,
    /// Why it was pulled (`new_release`, `security`, `manual`).
    pub reason: &'a str,
    /// The label it carries (`pending`, `full`, `basic`, `failed`).
    pub label: &'a str,
    /// The template it owns; a row in the allocation table comes with it,
    /// as the download flow leaves it.
    pub template_vmid: Option<i32>,
    /// The pull time is `now() - pulled_minutes`, so "newest" is stable.
    pub pulled_minutes: i32,
    /// Whether the build has been trimmed away.
    pub removed: bool,
}

impl Default for Seed<'_> {
    fn default() -> Self {
        Self {
            serial: "20261203",
            reason: "new_release",
            label: "pending",
            template_vmid: None,
            pulled_minutes: 0,
            removed: false,
        }
    }
}

/// A fresh source with one Ubuntu 24.04 release (a family); the release id.
pub async fn seed_release(pool: &PgPool, source_name: &str) -> Uuid {
    let source = sources_store::create_source(
        pool,
        CreateSource {
            name: source_name.to_owned(),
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
        },
    )
    .await
    .expect("source row");
    sources_store::create_release(
        pool,
        source.id,
        &sources_store::NewRelease {
            distro: "ubuntu".to_owned(),
            release: "24.04".to_owned(),
            codename: Some("noble".to_owned()),
            display_name: "Ubuntu 24.04 LTS".to_owned(),
            eol_standard: None,
            offered: true,
            login_user: Some("ubuntu".to_owned()),
            keep_builds: 3,
        },
    )
    .await
    .expect("release row")
    .id
}

/// Plant one build under `release_id`; its id.
pub async fn seed_build(pool: &PgPool, release_id: Uuid, seed: &Seed<'_>) -> Uuid {
    // The template VMID has an owning row in the allocation table, as the
    // download flow leaves it (allocate first, then reference).
    if let Some(vmid) = seed.template_vmid {
        hold_template_vmid(pool, vmid).await;
    }
    sqlx::query_scalar::<_, Uuid>(
        "insert into image_builds (release_id, serial, reason, test_result, template_vmid, \
                nas_volid, pulled_at, removed_at) \
         values ($1, $2, $3::build_reason, $4::test_result, $5, \
                 format('backup-nfs:import/seed-%s-%s.qcow2', $1::text, $2), \
                 now() - make_interval(mins => $6::int), \
                 case when $7::boolean then now() end) \
         returning id",
    )
    .bind(release_id)
    .bind(seed.serial)
    .bind(seed.reason)
    .bind(seed.label)
    .bind(seed.template_vmid)
    .bind(seed.pulled_minutes)
    .bind(seed.removed)
    .fetch_one(pool)
    .await
    .expect("build row")
}

/// Give a template VMID its owning row in the allocation table (`image_builds`
/// references it by foreign key), as the download flow leaves it: allocated
/// first, then referenced. A plain no-op when the row is already there.
pub async fn hold_template_vmid(pool: &PgPool, vmid: i32) {
    sqlx::query("insert into vmids (vmid, purpose) values ($1, 'template') on conflict do nothing")
        .bind(vmid)
        .execute(pool)
        .await
        .expect("vmid row");
}

/// Serves a guarded Proxmox mock on loopback for provider tests.
pub(crate) async fn mock_pve(router: axum::Router) -> pve_client::PveClient {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    pve_client::PveClient::new(
        pve_client::Config::new(&format!("http://{addr}"), "nephos@pve!test", "test-token")
            .unwrap(),
    )
    .unwrap()
}

/// Like [`mock_pve`], with a separate recovery token configured.
pub(crate) async fn mock_pve_recovery(router: axum::Router) -> pve_client::PveClient {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let config =
        pve_client::Config::new(&format!("http://{addr}"), "nephos@pve!test", "test-token")
            .unwrap()
            .with_recovery_token("recovery@pve!cleanup", "recovery-secret")
            .unwrap();
    pve_client::PveClient::new(config).unwrap()
}
