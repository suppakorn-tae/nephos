//! Release checker tests replay a GitHub response and signed assets over loopback.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{Router, extract::Path as RoutePath, http::StatusCode, routing::get};
use nephos_store::{Database, TestDatabase, updates::latest_verified_release};
use tokio::{net::TcpListener, task::JoinHandle};

use super::*;

// A captured GitHub latest-release response adapted to the Nephos asset names.
const FEED: &str = include_str!("fixtures/latest.json");
const TEST_KEY: &str = include_str!("fixtures/test.pub");
const SIGNED_AGENT: &str = "Nephos agent fixture\n";
const SIGNED_CHECKSUM: &str = include_str!("fixtures/agent.sha256");
const VALID_SIGNATURE: &str = include_str!("fixtures/agent.minisig");

struct Replay {
    base: String,
    asset_requests: Arc<AtomicUsize>,
    server: JoinHandle<()>,
}

impl Replay {
    async fn start(checksum: String, signature: String) -> Self {
        Self::start_with_feed(FEED.to_owned(), checksum, signature).await
    }

    async fn start_with_feed(feed: String, checksum: String, signature: String) -> Self {
        let asset_requests = Arc::new(AtomicUsize::new(0));
        let requests = asset_requests.clone();
        let app = Router::new()
            .route("/latest", get(move || async move { feed }))
            .route(
                "/download/v1.2.3/{asset}",
                get(move |RoutePath(asset): RoutePath<String>| {
                    let (requests, checksum, signature) =
                        (requests.clone(), checksum.clone(), signature.clone());
                    async move {
                        requests.fetch_add(1, Ordering::Relaxed);
                        match asset.as_str() {
                            AGENT => Ok(SIGNED_AGENT.to_owned()),
                            CHECKSUM => Ok(checksum),
                            SIGNATURE => Ok(signature),
                            _ => Err(StatusCode::NOT_FOUND),
                        }
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
        let base = format!("http://{}", listener.local_addr().expect("local address"));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
        Self {
            base,
            asset_requests,
            server,
        }
    }

    async fn check(&self, db: &Database, dir: &Path) -> Result<Option<Release>, Error> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        let feed = Feed {
            client: &client,
            latest_url: &format!("{}/latest", self.base),
            download_base: &format!("{}/download", self.base),
        };
        check(db.pool(), &feed, dir, TEST_KEY).await
    }

    fn downloads(&self) -> usize {
        self.asset_requests.load(Ordering::Relaxed)
    }
}

impl Drop for Replay {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn test_db() -> Option<(TestDatabase, Database)> {
    let test = match TestDatabase::new().await {
        Ok(test) => test,
        Err(error) if std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none() => {
            eprintln!("release check tests need Postgres: {error}");
            return None;
        }
        Err(error) => panic!("create release test database: {error}"),
    };
    let db = Database::connect(test.url()).await.expect("migrate");
    Some((test, db))
}

#[tokio::test]
async fn stores_verified_release_and_downloads_only_once() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let dir = tempfile::tempdir().expect("data dir");
    let replay = Replay::start(SIGNED_CHECKSUM.to_owned(), VALID_SIGNATURE.to_owned()).await;
    let (first, overlapping) =
        tokio::join!(replay.check(&db, dir.path()), replay.check(&db, dir.path()));
    let first = first.expect("first check").expect("release");
    let overlapping = overlapping.expect("concurrent check").expect("release");
    let later = replay
        .check(&db, dir.path())
        .await
        .expect("repeat check")
        .expect("release");
    let stored = latest_verified_release(db.pool())
        .await
        .expect("query")
        .expect("stored release");
    assert_eq!(replay.downloads(), 3);
    assert_eq!(stored.version, "1.2.3");
    assert_eq!(stored.notes, "Recorded release notes.");
    assert_eq!(
        stored.agent_sha256,
        SIGNED_CHECKSUM.split_whitespace().next().expect("digest")
    );
    assert_eq!(stored.agent_minisig, VALID_SIGNATURE);
    let stored_at = stored.verified_at.expect("verification timestamp");
    for release in [first, overlapping, later] {
        let verified_at = release.verified_at.expect("verification timestamp");
        // Postgres stores timestamps at microsecond precision.
        assert_eq!(
            verified_at.unix_timestamp_nanos() / 1_000,
            stored_at.unix_timestamp_nanos() / 1_000,
        );
        assert_eq!(release.agent_path, stored.agent_path);
    }
    let cache = dir.path().join("releases/v1.2.3");
    assert_eq!(Path::new(&stored.agent_path), cache.join(AGENT));
    for (name, body) in [
        (AGENT, SIGNED_AGENT),
        (CHECKSUM, SIGNED_CHECKSUM),
        (SIGNATURE, VALID_SIGNATURE),
    ] {
        assert_eq!(
            fs::read_to_string(cache.join(name)).expect("cached file"),
            body
        );
    }

    sqlx::query("delete from releases")
        .execute(db.pool())
        .await
        .expect("simulate lost commit");
    assert!(
        replay
            .check(&db, dir.path())
            .await
            .expect("recover cache")
            .is_some()
    );
    assert_eq!(replay.downloads(), 3);
}

async fn rejects(checksum: String, signature: String, expected: fn(&Error) -> bool) {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let dir = tempfile::tempdir().expect("data dir");
    let replay = Replay::start(checksum, signature).await;
    let error = replay
        .check(&db, dir.path())
        .await
        .expect_err("must reject");
    assert!(expected(&error), "{error}");
    assert_eq!(replay.downloads(), 3);
    assert!(fs::read_dir(dir.path()).expect("data dir").next().is_none());
    assert!(
        get_release(db.pool(), "1.2.3")
            .await
            .expect("query")
            .is_none()
    );
}

#[tokio::test]
async fn bad_checksum_leaves_no_artifact_or_release() {
    let bad_checksum = format!("{}  {AGENT}\n", "0".repeat(64));
    rejects(bad_checksum, VALID_SIGNATURE.to_owned(), |e| {
        matches!(e, Error::Checksum)
    })
    .await;
}

#[tokio::test]
async fn bad_signature_leaves_no_artifact_or_release() {
    // Replace the global signature with a correctly encoded but invalid signature.
    let mut lines = VALID_SIGNATURE
        .lines()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let replacement = if lines[3].starts_with('A') { "B" } else { "A" };
    lines[3].replace_range(..1, replacement);
    rejects(SIGNED_CHECKSUM.to_owned(), lines.join("\n"), |e| {
        matches!(e, Error::Signature)
    })
    .await;
}

#[tokio::test]
async fn failed_release_insert_discards_published_files() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    sqlx::query("ALTER TABLE releases ADD CONSTRAINT reject_fixture CHECK (version <> '1.2.3')")
        .execute(db.pool())
        .await
        .expect("reject the test version on insert");
    let dir = tempfile::tempdir().expect("data dir");
    let replay = Replay::start(SIGNED_CHECKSUM.to_owned(), VALID_SIGNATURE.to_owned()).await;

    let error = replay
        .check(&db, dir.path())
        .await
        .expect_err("insert failed");
    assert!(matches!(error, Error::Store(_)), "{error}");
    assert_eq!(replay.downloads(), 3);
    assert_discarded(&db, dir.path()).await;
}

#[tokio::test]
async fn lost_insert_acknowledgement_keeps_committed_release_files() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let dir = tempfile::tempdir().expect("data dir");
    let cache = seed_cache(dir.path());
    let entry = serde_json::from_str(FEED).expect("recorded feed");
    let version = "1.2.3";
    let release =
        verify_and_cache(entry, version.to_owned(), &cache, None, TEST_KEY).expect("verify output");

    let pool = db.pool();
    let lock = PgAdvisoryLock::new(LOCK_KEY);
    let mut conn = lock
        .acquire(pool.acquire().await.expect("session"))
        .await
        .expect("lock");
    insert_release(&mut *conn, &release)
        .await
        .expect("Postgres commits the insert");
    let disconnected = sqlx::Error::Io(io::ErrorKind::ConnectionReset.into());
    let outcome = Err(Error::Store(disconnected.into()));
    let error = finish_cache_write(pool, &lock, conn, version, &cache, outcome)
        .await
        .expect_err("the check saw the lost acknowledgement");
    assert!(matches!(error, Error::Store(_)), "{error}");

    let stored = latest_verified_release(pool)
        .await
        .expect("query")
        .expect("committed release");
    assert_eq!(stored.agent_path, release.agent_path);
    verify_stored_release(&stored, "v1.2.3", &cache, TEST_KEY).expect("committed files survive");
}

#[tokio::test]
async fn recovery_discards_corrupt_files_and_missing_sidecars() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let replay = Replay::start(SIGNED_CHECKSUM.to_owned(), VALID_SIGNATURE.to_owned()).await;

    for (asset, replacement) in [
        (CHECKSUM, Some("bad checksum")),
        (SIGNATURE, Some("bad signature")),
        (CHECKSUM, None),
        (SIGNATURE, None),
    ] {
        let dir = tempfile::tempdir().expect("data dir");
        let cache = seed_cache(dir.path());
        if let Some(contents) = replacement {
            fs::write(cache.join(asset), contents).expect("corrupt cached sidecar");
        } else {
            fs::remove_file(cache.join(asset)).expect("remove cached sidecar");
        }

        let error = replay
            .check(&db, dir.path())
            .await
            .expect_err("invalid cache");
        match (asset, replacement) {
            (_, None) => {
                assert!(matches!(error, Error::Cache(ref e) if e.kind() == io::ErrorKind::NotFound))
            }
            (CHECKSUM, _) => assert!(matches!(error, Error::Checksum), "{error}"),
            _ => assert!(matches!(error, Error::Signature), "{error}"),
        }
        assert_discarded(&db, dir.path()).await;
    }
    assert_eq!(replay.downloads(), 0);
}

#[tokio::test]
async fn incomplete_feed_is_rejected_with_or_without_a_stored_release() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let dir = tempfile::tempdir().expect("data dir");
    seed_cache(dir.path());
    let mut feed: serde_json::Value = serde_json::from_str(FEED).expect("recorded feed");
    feed["assets"]
        .as_array_mut()
        .expect("recorded assets")
        .retain(|asset| asset["name"] != SIGNATURE);
    let incomplete = Replay::start_with_feed(
        feed.to_string(),
        SIGNED_CHECKSUM.to_owned(),
        VALID_SIGNATURE.to_owned(),
    )
    .await;

    assert_missing_asset(incomplete.check(&db, dir.path()).await);
    assert_discarded(&db, dir.path()).await;

    let complete = Replay::start(SIGNED_CHECKSUM.to_owned(), VALID_SIGNATURE.to_owned()).await;
    let release = complete
        .check(&db, dir.path())
        .await
        .expect("cache a valid release")
        .expect("release");
    assert_missing_asset(incomplete.check(&db, dir.path()).await);
    assert_eq!(incomplete.downloads(), 0);
    assert!(Path::new(&release.agent_path).is_file());
}

fn assert_missing_asset(outcome: Result<Option<Release>, Error>) {
    let error = outcome.expect_err("incomplete feed");
    assert!(matches!(
        error,
        Error::InvalidRelease("missing a required uploaded agent asset")
    ));
}

#[tokio::test]
async fn stored_release_refuses_corrupt_or_missing_sidecars() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let dir = tempfile::tempdir().expect("data dir");
    let replay = Replay::start(SIGNED_CHECKSUM.to_owned(), VALID_SIGNATURE.to_owned()).await;
    replay
        .check(&db, dir.path())
        .await
        .expect("cache a release");
    let cache = dir.path().join("releases/v1.2.3");

    fs::write(cache.join(CHECKSUM), "bad checksum").expect("corrupt checksum");
    let outcome = replay.check(&db, dir.path()).await;
    assert!(matches!(outcome, Err(Error::Checksum)), "{outcome:?}");
    fs::write(cache.join(CHECKSUM), SIGNED_CHECKSUM).expect("restore checksum");
    fs::write(cache.join(SIGNATURE), "bad signature").expect("corrupt signature");
    let outcome = replay.check(&db, dir.path()).await;
    assert!(matches!(outcome, Err(Error::Signature)), "{outcome:?}");
    fs::remove_file(cache.join(SIGNATURE)).expect("remove signature");
    let outcome = replay.check(&db, dir.path()).await;
    assert!(matches!(outcome, Err(Error::Cache(e)) if e.kind() == io::ErrorKind::NotFound));
    assert_eq!(replay.downloads(), 3);
}

fn seed_cache(dir: &Path) -> PathBuf {
    let cache = dir.join("releases/v1.2.3");
    fs::create_dir_all(&cache).expect("seed cache directory");
    for (name, contents) in [
        (AGENT, SIGNED_AGENT),
        (CHECKSUM, SIGNED_CHECKSUM),
        (SIGNATURE, VALID_SIGNATURE),
    ] {
        fs::write(cache.join(name), contents).expect("seed cache file");
    }
    cache
}

async fn assert_discarded(db: &Database, dir: &Path) {
    assert!(!dir.join("releases/v1.2.3").exists());
    assert!(
        get_release(db.pool(), "1.2.3")
            .await
            .expect("query")
            .is_none()
    );
}
