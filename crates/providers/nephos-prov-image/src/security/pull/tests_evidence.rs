//! Integration tests for the configured security build evidence source.

use nephos_store::{Database, SECURITY_EVIDENCE_URL_KEY, TestDatabase, set_setting};
use reqwest::{Client, Url};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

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
    let (issues, candidate) = parsed.for_target(&target, "20261209-999").unwrap();
    assert!(!issues.is_empty());
    assert_eq!(candidate.unwrap().serial, "20261209-2687");

    target.distro = "rocky".into();
    feed["releases"][0]["distro"] = json!(target.distro);
    feed["releases"][0]["advisories"] = json!({"advisories": []});
    let parsed = evidence::Feed::parse(feed.to_string().as_bytes()).unwrap();
    assert!(parsed.for_target(&target, "20261209-999").is_err());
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
    let feed = evidence::Feed::parse(changed.to_string().as_bytes()).unwrap();
    let target = store::security_targets(pool).await.unwrap().remove(0);
    let error = job::check_target(&pull, &feed, &target).await.unwrap_err();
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

    let mut feed = recorded_feed();
    feed["releases"][0]["builds"][0]
        .as_object_mut()
        .unwrap()
        .remove("manifest");
    let result = job::daily_pass(&pull, || true, async |_| Ok(feed.to_string().into_bytes())).await;
    assert!(matches!(
        result,
        Err(job::Error::Evidence(evidence::Error::Json(_)))
    ));

    let mut feed = recorded_feed();
    feed["releases"][0]["builds"][1]["manifest"] = json!("openssl\tmalformed-version");
    let parsed = evidence::Feed::parse(feed.to_string().as_bytes()).unwrap();
    let target = store::security_targets(pool).await.unwrap().remove(0);
    let error = job::check_target(&pull, &parsed, &target)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("candidate package manifest"));
    job::daily_pass(&pull, || true, async |_| Ok(feed.to_string().into_bytes()))
        .await
        .unwrap();
    assert_eq!(image.state(|state| state.downloads), 0);
    let builds: i64 =
        sqlx::query_scalar("select count(*) from image_builds where reason = 'security'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(builds, 0);
}
