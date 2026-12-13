//! Integration tests for the configured security build evidence source.

use std::io::{self, Write};
use std::sync::Arc;

use nephos_store::{Database, SECURITY_EVIDENCE_URL_KEY, TestDatabase, set_setting};
use reqwest::{Client, Url};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tracing::instrument::WithSubscriber;

use super::*;
use crate::security::pull::{evidence, job, store};

const FEED_URL: &str = "https://example.com/security-builds.json";

fn recorded_feed() -> Value {
    let image = json!({
        "serial": "20261210",
        "url": "https://example.com/ubuntu-20261210.qcow2",
        "format": "qcow2",
        "sha256": "ab".repeat(32),
        "manifest": fixture("ubuntu-manifest.txt")
    });
    let mut older = image.clone();
    older["serial"] = json!("20261201");
    older["manifest"] = json!("openssl\t3.0.13-0ubuntu3.3\n");
    json!({"version": 1, "releases": [{
        "source": "upstream-ubuntu",
        "distro": "ubuntu",
        "release": "24.04",
        "advisories": [{
            "id": "USN-7001-1",
            "severity": [{"type": "Ubuntu", "score": "high"}],
            "affected": [{
                "package": {"name": "openssl", "ecosystem": "Ubuntu:24.04:LTS"},
                "ranges": [{"events": [{"fixed": "3.0.13-0ubuntu3.4"}]}]
            }]
        }],
        "builds": [image, older]
    }]})
}

#[test]
fn distro_evidence_uses_debian_codename_and_requires_a_supported_manifest() {
    let mut target = store::Target {
        release_id: Uuid::nil(),
        source: "upstream-debian".into(),
        distro: "debian".into(),
        release: "13".into(),
        codename: Some("trixie".into()),
    };
    let mut feed = recorded_feed();
    let row = &mut feed["releases"][0];
    row["source"] = json!(target.source);
    row["distro"] = json!(target.distro);
    row["release"] = json!(target.release);
    row["advisories"] = serde_json::from_str(&fixture("debian-tracker.json")).unwrap();
    row["builds"][0]["manifest"] = json!(fixture("debian-manifest.json"));
    row["builds"][0]["serial"] = json!("20261209-2687");
    row["builds"].as_array_mut().unwrap().truncate(1);
    let parsed = evidence::Feed::parse(feed.to_string().as_bytes()).unwrap();
    let evidence = parsed.for_target(&target).unwrap().unwrap();
    assert!(!evidence.issues.is_empty());
    let candidate = evidence
        .candidate(target.release_id, "20261209-999", None)
        .unwrap();
    assert_eq!(candidate.unwrap().serial, "20261209-2687");

    target.distro = "rocky".into();
    feed["releases"][0]["distro"] = json!(target.distro);
    feed["releases"][0]["advisories"] = json!({"advisories": []});
    let parsed = evidence::Feed::parse(feed.to_string().as_bytes()).unwrap();
    assert!(parsed.for_target(&target).unwrap().is_none());
}

#[test]
fn upload_items_cannot_supply_a_debian_package_manifest() {
    let mut feed = recorded_feed();
    let release = &mut feed["releases"][0];
    release["distro"] = json!("debian");
    release["builds"][0]["manifest"] = json!(
        r#"{"items": [{"kind": "Upload", "data": {"packages": [
            {"name": "openssl", "version": "3.5.4"}]}}]}"#
    );
    release["builds"].as_array_mut().unwrap().truncate(1);
    assert!(matches!(
        evidence::Feed::parse(feed.to_string().as_bytes()),
        Err(evidence::Error::Invalid(
            "candidate package manifest is missing, unsupported or malformed"
        ))
    ));
}

#[tokio::test]
async fn configured_source_pulls_the_newest_fix_and_records_it_once() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("skip: no test PostgreSQL reachable");
        return;
    };
    let db = Database::connect(test.url())
        .await
        .expect("migrated database");
    let pool = db.pool();
    let (release, _) = seed_current_build(pool, "upstream-ubuntu").await;
    set_setting(
        pool,
        SECURITY_EVIDENCE_URL_KEY,
        &json!(FEED_URL).to_string(),
    )
    .await
    .expect("save feed URL");
    let image = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image, &guest, pull_config());
    let body = recorded_feed().to_string();
    for _ in 0..2 {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture server");
        let url: Url = format!(
            "http://{}/security-builds.json",
            listener.local_addr().unwrap()
        )
        .parse()
        .unwrap();
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket.write_all(reply.as_bytes()).await.unwrap();
        });
        job::daily_pass(
            &pull,
            || true,
            async |configured| {
                assert_eq!(configured.as_str(), FEED_URL);
                evidence::fetch(&Client::builder().no_proxy().build().unwrap(), url).await
            },
        )
        .await
        .expect("pass reads the configured fixture and checks the release");
        server.await.unwrap();
    }
    // Simulate a worker stopping after test boot and before committing the fixes.
    let guest_calls = guest.state(|state| state.calls.len());
    sqlx::query("delete from image_build_fixes")
        .execute(pool)
        .await
        .unwrap();
    let mut changed = recorded_feed();
    changed["releases"][0]["builds"][0]["sha256"] = json!("de".repeat(32));
    let error = job::daily_pass(
        &pull,
        || true,
        async |_| Ok(changed.to_string().into_bytes()),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("previously recorded image"));
    job::daily_pass(&pull, || true, async |_| Ok(body.into_bytes()))
        .await
        .expect("retry records the fixes for the original image");
    assert_eq!(guest.state(|state| state.calls.len()), guest_calls);
    assert_eq!(image.state(|state| state.downloads), 1);
    let fixes: Vec<(String, String, String)> = sqlx::query_as(
        "select b.serial, b.reason::text, f.issue_id from image_builds b \
         join image_build_fixes f on f.build_id = b.id where b.release_id = $1",
    )
    .bind(release)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        fixes,
        vec![("20261210".into(), "security".into(), "USN-7001-1".into())]
    );
}

#[tokio::test]
async fn absent_unreachable_or_malformed_source_pulls_nothing() {
    let Ok(test) = TestDatabase::new().await else {
        eprintln!("skip: no test PostgreSQL reachable");
        return;
    };
    let db = Database::connect(test.url())
        .await
        .expect("migrated database");
    let pool = db.pool();
    seed_current_build(pool, "upstream-ubuntu").await;
    let image = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image, &guest, pull_config());
    let result = job::daily_pass(
        &pull,
        || true,
        async |_| panic!("no request without a source"),
    )
    .await;
    assert!(matches!(
        result,
        Err(job::Error::Evidence(evidence::Error::Unconfigured))
    ));

    set_setting(
        pool,
        SECURITY_EVIDENCE_URL_KEY,
        &json!(FEED_URL).to_string(),
    )
    .await
    .expect("save feed URL");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let bad_url = format!("http://{address}").parse().unwrap();
    let result = job::daily_pass(
        &pull,
        || true,
        async |_| evidence::fetch(&Client::builder().no_proxy().build().unwrap(), bad_url).await,
    )
    .await;
    assert!(matches!(
        result,
        Err(job::Error::Evidence(evidence::Error::Http(_)))
    ));
    let still_held: bool = sqlx::query_scalar(
        "select exists (select 1 from pg_locks where locktype = 'advisory'
          and database = (select oid from pg_database where datname = current_database()))",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(
        !still_held,
        "the failed pass releases its lock before returning"
    );

    let mut feed = recorded_feed();
    feed["releases"][0]["builds"][0]
        .as_object_mut()
        .unwrap()
        .remove("manifest");
    let result = job::daily_pass(&pull, || true, async |_| Ok(feed.to_string().into_bytes())).await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("candidate package manifest")
    );

    seed_current_build(pool, "z-upstream-ubuntu").await;
    let mut feed = recorded_feed();
    let mut invalid = feed["releases"][0].clone();
    invalid["source"] = json!("z-upstream-ubuntu");
    invalid["builds"][1]["manifest"] = json!("openssl\tmalformed-version");
    feed["releases"].as_array_mut().unwrap().push(invalid);
    let (result, logs) = logged_pass(&pull, &feed).await;
    let error = result.unwrap_err();
    assert!(error.to_string().contains("candidate package manifest"));
    assert!(logs.contains("daily security build pull pass failed"));
    assert_eq!(image.state(|state| state.downloads), 0);
    let builds: i64 =
        sqlx::query_scalar("select count(*) from image_builds where reason = 'security'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(builds, 0);
}

async fn configure_feed(pool: &sqlx::PgPool) {
    set_setting(
        pool,
        SECURITY_EVIDENCE_URL_KEY,
        &json!(FEED_URL).to_string(),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn malformed_package_name_in_another_release_rejects_the_whole_snapshot() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    seed_current_build(pool, "upstream-ubuntu").await;
    seed_current_build(pool, "z-upstream-ubuntu").await;
    configure_feed(pool).await;
    let mut feed = recorded_feed();
    let mut invalid = feed["releases"][0].clone();
    invalid["source"] = json!("z-upstream-ubuntu");
    feed["releases"].as_array_mut().unwrap().push(invalid);
    let image = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image, &guest, pull_config());

    for name in ["openssl!", "openssl:amd64!"] {
        feed["releases"][1]["builds"][1]["manifest"] =
            json!(format!("{name}\t3.0.13-0ubuntu3.3\n"));
        let error = pass(&pull, &feed, || true).await.unwrap_err();
        assert!(error.to_string().contains("candidate package manifest"));
        assert_eq!(image.state(|state| state.downloads), 0);
    }
}

#[tokio::test]
async fn malformed_advisories_for_unmatched_releases_reject_the_whole_snapshot() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    seed_current_build(pool, "upstream-ubuntu").await;
    configure_feed(pool).await;
    let image = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image, &guest, pull_config());

    for unmatched in [
        json!({
            "source": "example-ubuntu", "distro": "ubuntu", "release": "22.04",
            "advisories": [{
                "id": "USN-7001-1",
                "affected": [{
                    "package": {"name": "openssl", "ecosystem": "Ubuntu:22.04:LTS"},
                    "ranges": [{"events": [{"fixed": "invalid"}]}]
                }]
            }],
            "builds": []
        }),
        json!({
            "source": "example-debian", "distro": "debian", "release": "13",
            "advisories": {
                "openssl": {
                    "CVE-2026-1234": {
                        "releases": {"trixie": {"fixed_version": "invalid"}}
                    }
                }
            },
            "builds": []
        }),
    ] {
        let mut feed = recorded_feed();
        feed["releases"].as_array_mut().unwrap().push(unmatched);
        let error = pass(&pull, &feed, || true).await.unwrap_err();
        assert!(matches!(error, job::Error::Evidence(_)));
        assert_eq!(image.state(|state| state.downloads), 0);
    }
}

async fn pass(
    pull: &SecurityPull<'_>,
    feed: &Value,
    writes_enabled: impl Fn() -> bool,
) -> Result<usize, job::Error> {
    job::daily_pass(pull, writes_enabled, async |_| {
        Ok(feed.to_string().into_bytes())
    })
    .await
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn logged_pass(pull: &SecurityPull<'_>, feed: &Value) -> (Result<usize, job::Error>, String) {
    let buffer = LogBuffer::default();
    let writer = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let result = pass(pull, feed, || true).with_subscriber(subscriber).await;
    let logs = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
    (result, logs)
}

#[tokio::test]
async fn a_fixed_package_cannot_match_a_different_package_in_the_same_advisory() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (_, current) = seed_current_build(pool, "upstream-ubuntu").await;
    configure_feed(pool).await;
    sqlx::query("update image_builds set packages = $2 where id = $1")
        .bind(current)
        .bind(packages_json(&[
            ("openssl", "3.0.13-0ubuntu3.3"),
            ("curl", "8.5.0-2ubuntu10.3"),
        ]))
        .execute(pool)
        .await
        .unwrap();
    let mut feed = recorded_feed();
    feed["releases"][0]["advisories"][0]["affected"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "package": {"name": "curl", "ecosystem": "Ubuntu:24.04:LTS"},
            "ranges": [{"events": [{"fixed": "8.5.0-2ubuntu10.3"}]}]
        }));
    feed["releases"][0]["builds"][0]["manifest"] =
        json!("openssl\t3.0.13-0ubuntu3.3\ncurl\t8.5.0-2ubuntu10.4\n");

    let image = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image, &guest, pull_config());
    assert_eq!(pass(&pull, &feed, || true).await.unwrap(), 1);
    assert_eq!(image.state(|state| state.downloads), 0);
}

#[tokio::test]
async fn rocky_with_malformed_unicode_advisory_is_skipped_and_next_pass_runs() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (rocky, _) = seed_current_build(pool, "upstream-rocky").await;
    sqlx::query("update image_releases set distro = 'rocky', release = '9' where id = $1")
        .bind(rocky)
        .execute(pool)
        .await
        .unwrap();
    configure_feed(pool).await;
    let mut feed = recorded_feed();
    let mut rocky_feed = feed["releases"][0].clone();
    rocky_feed["source"] = json!("upstream-rocky");
    rocky_feed["distro"] = json!("rocky");
    rocky_feed["release"] = json!("9");
    rocky_feed["advisories"] = serde_json::from_str(&fixture("rocky-errata.json")).unwrap();
    rocky_feed["advisories"]["advisories"][0]["severity"] = json!("aaaaaaaaé");
    rocky_feed["builds"][0]
        .as_object_mut()
        .unwrap()
        .remove("manifest");
    let ubuntu_feed = feed["releases"].as_array_mut().unwrap().pop().unwrap();
    feed["releases"].as_array_mut().unwrap().push(rocky_feed);

    let image = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image, &guest, pull_config());
    let (result, logs) = logged_pass(&pull, &feed).await;
    assert_eq!(result.unwrap(), 1);
    assert!(logs.contains("Rocky package manifests are unsupported"));
    assert_eq!(image.state(|state| state.downloads), 0);

    seed_current_build(pool, "upstream-ubuntu").await;
    feed["releases"].as_array_mut().unwrap().push(ubuntu_feed);
    assert_eq!(pass(&pull, &feed, || true).await.unwrap(), 2);
    assert_eq!(image.state(|state| state.downloads), 1);
}

#[tokio::test]
async fn malformed_candidate_url_is_redacted_in_the_worker_error() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    seed_current_build(pool, "upstream-ubuntu").await;
    configure_feed(pool).await;
    let image = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image, &guest, pull_config());

    for bad_url in [
        "https://[malformed?token=example-secret",
        "https://example.com/image?token=example-secret",
    ] {
        let mut feed = recorded_feed();
        feed["releases"][0]["builds"][0]["url"] = json!(bad_url);
        let (result, logs) = logged_pass(&pull, &feed).await;
        let error = result.unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid security build evidence: invalid candidate image URL or format"
        );
        assert!(logs.contains("invalid candidate image URL or format"));
        assert!(!logs.contains(bad_url));
        assert!(!logs.contains("example-secret"));
        assert!(!format!("{error:?}").contains("example-secret"));
    }

    // Serde's own type errors may echo values. A wrong JSON type stays redacted too.
    let mut feed = recorded_feed();
    feed["releases"][0]["builds"][0]["url"] = json!({"token": "example-secret"});
    let error = pass(&pull, &feed, || true).await.unwrap_err();
    assert!(matches!(
        error,
        job::Error::Evidence(evidence::Error::Json { .. })
    ));
    assert!(!error.to_string().contains("example-secret"));
    assert_eq!(image.state(|state| state.downloads), 0);
}

#[tokio::test]
async fn losing_quorum_during_download_defers_template_creation_until_recovery() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    seed_current_build(pool, "upstream-ubuntu").await;
    configure_feed(pool).await;
    let image = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image, &guest, pull_config());

    assert_eq!(
        job::daily_pass(&pull, || false, async |_| panic!("read-only first tick"))
            .await
            .unwrap(),
        0
    );
    let feed = recorded_feed();
    pass(&pull, &feed, || image.state(|state| state.downloads == 0))
        .await
        .unwrap();
    assert_eq!(
        image.state(|state| (state.downloads, state.creates)),
        (1, 0)
    );
    assert!(guest.state(|state| state.calls.is_empty()));

    pass(&pull, &feed, || true).await.unwrap();
    assert_eq!(
        image.state(|state| (state.downloads, state.creates)),
        (1, 1)
    );
}

#[tokio::test]
async fn losing_quorum_during_vm_lookup_prevents_template_writes() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (release, _) = seed_current_build(pool, "upstream-ubuntu").await;
    configure_feed(pool).await;
    let image = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image, &guest, pull_config());
    let feed = recorded_feed();

    pass(&pull, &feed, || image.state(|state| state.vm_lookups == 0))
        .await
        .unwrap();
    assert_eq!(
        image.state(|state| (state.downloads, state.vm_lookups, state.creates)),
        (1, 1, 0)
    );
    assert!(image.state(|state| state.vms.is_empty()));
    assert!(guest.state(|state| state.calls.is_empty()));

    // The next lookup finds a tagged VM, as after a crash before mark_created.
    let vmid: i32 = sqlx::query_scalar(
        "select template_vmid from image_builds where release_id = $1 and reason = 'security'",
    )
    .bind(release)
    .fetch_one(pool)
    .await
    .unwrap();
    let vmid = u32::try_from(vmid).unwrap();
    image.state(|state| state.vms.insert(vmid, false));
    pass(&pull, &feed, || image.state(|state| state.vm_lookups == 1))
        .await
        .unwrap();
    assert_eq!(
        image.state(|state| (state.vm_lookups, state.creates, state.vms[&vmid])),
        (2, 0, false)
    );
    assert!(guest.state(|state| state.calls.is_empty()));

    pass(&pull, &feed, || true).await.unwrap();
    assert_eq!(
        image.state(|state| (state.downloads, state.creates, state.vms[&vmid])),
        (1, 0, true)
    );
}

#[tokio::test]
async fn tested_plan_is_published_when_the_next_snapshot_omits_the_release() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (release, _) = seed_current_build(pool, "upstream-ubuntu").await;
    configure_feed(pool).await;
    let feed = recorded_feed();
    let parsed = evidence::Feed::parse(feed.to_string().as_bytes()).unwrap();
    let targets = store::security_targets(pool).await.unwrap();
    let release_evidence = parsed.for_target(&targets[0]).unwrap().unwrap();
    let candidate = release_evidence
        .candidate(release, "20261201", None)
        .unwrap()
        .unwrap();
    let (build, pending) =
        store::reserve_build(pool, release, &candidate, &[&release_evidence.issues[0]])
            .await
            .unwrap();
    assert!(pending);
    sqlx::query("update image_builds set tested_at = now(), packages = '[]' where id = $1")
        .bind(build)
        .execute(pool)
        .await
        .unwrap();
    let image = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image, &guest, pull_config());

    let missing = json!({"version": 1, "releases": []});
    let invalid = json!({"version": 0, "releases": []});
    assert!(pass(&pull, &invalid, || true).await.is_err());
    assert!(store::pending_build(pool, release).await.unwrap().is_some());
    pass(&pull, &missing, || true).await.unwrap();
    let fixes: Vec<String> =
        sqlx::query_scalar("select issue_id from image_build_fixes where build_id = $1")
            .bind(build)
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(fixes, ["USN-7001-1"]);
    assert!(store::pending_build(pool, release).await.unwrap().is_none());
    let current = store::current_build(pool, release).await.unwrap().unwrap();
    assert_eq!(current.serial, candidate.serial);
    assert_eq!(
        image.state(|state| (state.downloads, state.creates)),
        (0, 0)
    );
    assert!(guest.state(|state| state.calls.is_empty()));
}

#[tokio::test]
async fn interrupted_fix_transaction_recovers_every_fix_before_a_newer_serial() {
    let Some((_test, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (release, _) = seed_current_build(pool, "upstream-ubuntu").await;
    configure_feed(pool).await;
    let mut feed = recorded_feed();
    let mut second = feed["releases"][0]["advisories"][0].clone();
    second["id"] = json!("USN-7002-1");
    feed["releases"][0]["advisories"]
        .as_array_mut()
        .unwrap()
        .push(second);
    sqlx::raw_sql(
        r#"create function interrupt_fixes() returns trigger language plpgsql as $$
        begin
            if NEW.issue_id = 'USN-7002-1' and exists
                (select 1 from image_build_fixes where issue_id = 'USN-7001-1') then
                raise exception 'interrupted after the first fix insert';
            end if;
            return NEW;
        end $$;
        create trigger interrupt_fixes before insert on image_build_fixes
          for each row execute function interrupt_fixes();"#,
    )
    .execute(pool)
    .await
    .unwrap();

    let image = ImageFake::default();
    let guest = FakeGuest::default();
    let pull = SecurityPull::new(pool, &image, &guest, pull_config());
    pass(&pull, &feed, || true).await.unwrap();
    assert_eq!(image.state(|state| state.downloads), 1);
    let pending = store::pending_build(pool, release).await.unwrap().unwrap();
    assert!(pending.tested);
    let fixes_for_build = || {
        sqlx::query_scalar::<_, String>(
            "select issue_id from image_build_fixes where build_id = $1 order by issue_id",
        )
        .bind(pending.id)
        .fetch_all(pool)
    };
    assert!(fixes_for_build().await.unwrap().is_empty());
    sqlx::query("drop trigger interrupt_fixes on image_build_fixes")
        .execute(pool)
        .await
        .unwrap();
    // Even if a partially written fix row already exists, the pending plan
    // keeps this build out of the baseline until every fix is recorded.
    sqlx::query("insert into image_build_fixes values ($1, 'USN-7001-1', 'high')")
        .bind(pending.id)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        store::current_build(pool, release)
            .await
            .unwrap()
            .unwrap()
            .serial,
        "20261201"
    );

    feed["releases"][0]["builds"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    feed["releases"][0]["builds"][0]["serial"] = json!("20261211");
    feed["releases"][0]["advisories"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    feed["releases"][0]["advisories"][0]["id"] = json!("USN-7003-1");
    feed["releases"][0]["advisories"][0]["affected"][0]["ranges"][0]["events"][0]["fixed"] =
        json!("3.0.13-0ubuntu3.17");
    feed["releases"][0]["builds"][0]["manifest"] = json!("openssl\t3.0.13-0ubuntu3.18\n");
    pass(&pull, &feed, || true).await.unwrap();

    assert_eq!(
        fixes_for_build().await.unwrap(),
        ["USN-7001-1", "USN-7002-1"]
    );
    assert_eq!(
        store::current_build(pool, release)
            .await
            .unwrap()
            .unwrap()
            .serial,
        "20261210"
    );
    assert!(store::pending_build(pool, release).await.unwrap().is_none());
    assert_eq!(image.state(|state| state.downloads), 1);
}
