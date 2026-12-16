//! Update run tests: a fake `pg_dump` stands in for the real one; the database is real.

use std::{os::unix::fs::PermissionsExt, path::Path};

use nephos_store::{
    Database, TestDatabase,
    updates::{Release, insert_release},
};
use serde_json::Value;
use sqlx::PgPool;
use tempfile::TempDir;
use time::OffsetDateTime;
use uuid::Uuid;

use super::*;

const URL: &str = "postgres://u:s%40cret@db:5433/nephos";

struct Fixture {
    _test: TestDatabase,
    db: Database,
    dir: TempDir,
    user: Uuid,
    config: Config,
}

fn script(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("pg_dump");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

async fn fixture(dump: &str) -> Fixture {
    let test = TestDatabase::new().await.expect("test postgres");
    let db = Database::connect(test.url()).await.expect("migrate");
    let dir = tempfile::tempdir().unwrap();
    let (data, backups, bin) = (
        dir.path().join("data"),
        dir.path().join("b"),
        dir.path().join("bin"),
    );
    for d in [&data, &backups, &bin] {
        std::fs::create_dir(d).unwrap();
    }
    let now = OffsetDateTime::now_utc();
    for (version, verified) in [
        ("1.1.0", true),
        ("1.2.0", false),
        ("2.0.0", true),
        ("0.9.0", true),
    ] {
        let release = Release {
            version: version.into(),
            notes: String::new(),
            published_at: now,
            agent_sha256: "a".into(),
            agent_minisig: "b".into(),
            agent_path: "/x".into(),
            verified_at: verified.then_some(now),
        };
        insert_release(db.pool(), &release).await.unwrap();
    }
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (username, first_name, last_name) VALUES ('admin', 'A', 'B') RETURNING id",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    let config = Config {
        data_dir: data,
        backup_dir: backups,
        min_free_bytes: 1,
        current_version: "1.0.0".into(),
        pg_dump: script(&bin, dump),
        database_url: URL.into(),
    };
    Fixture {
        _test: test,
        db,
        dir,
        user,
        config,
    }
}

const GOOD_DUMP: &str = "if [ ! -e \"$3\" ]; then echo \"temp file missing\" >&2; exit 1; fi\nif [ \"$(stat -c %a \"$3\")\" != \"600\" ]; then echo \"temp file wrong mode\" >&2; exit 1; fi\nprintf '%s %s %s %s %s' \"$PGHOST\" \"$PGPORT\" \"$PGUSER\" \"$PGPASSWORD\" \"$PGDATABASE\" > \"$(dirname \"$0\")/env\"\nprintf PGDMPdata > \"$3\"";

async fn host(pool: &PgPool, name: &str, seen: Option<OffsetDateTime>) {
    sqlx::query("INSERT INTO hosts (name, pve_node, cpu_threads, memory_mib, agent_seen_at) VALUES ($1, $1, 8, 8192, $2)")
        .bind(name).bind(seen).execute(pool).await.unwrap();
}

fn step<'a>(run: &'a UpdateRun, name: &str) -> &'a Value {
    &run.steps[name]
}

fn backups(f: &Fixture) -> Vec<String> {
    std::fs::read_dir(&f.config.backup_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

#[tokio::test]
async fn healthy_cluster_passes_and_leaves_a_backup() {
    let f = fixture(GOOD_DUMP).await;
    host(f.db.pool(), "node-1", Some(OffsetDateTime::now_utc())).await;
    let run = start(f.db.pool(), &f.config, "1.1.0", f.user)
        .await
        .unwrap();
    assert_eq!(run.state, STATE_PREFLIGHT);
    assert!(run.finished_at.is_none());
    for name in STEPS {
        assert_eq!(step(&run, name)["state"], "passed", "{name}");
    }
    let file = format!("nephos-preupdate-{}.dump", run.id);
    assert_eq!(backups(&f), vec![file.clone()]);
    let path = f.config.backup_dir.join(&file);
    assert_eq!(step(&run, "backup")["path"], path.to_str().unwrap());
    assert!(std::fs::read(&path).unwrap().starts_with(b"PGDMP"));
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let env = std::fs::read_to_string(f.dir.path().join("bin/env")).unwrap();
    assert_eq!(env, "db 5433 u s@cret nephos");
}

#[tokio::test]
async fn offline_host_stops_the_run_before_any_backup() {
    let f = fixture(GOOD_DUMP).await;
    host(f.db.pool(), "node-1", Some(OffsetDateTime::now_utc())).await;
    host(
        f.db.pool(),
        "node-2",
        Some(OffsetDateTime::now_utc() - time::Duration::hours(1)),
    )
    .await;
    host(f.db.pool(), "node-3", None).await;
    let run = start(f.db.pool(), &f.config, "1.1.0", f.user)
        .await
        .unwrap();
    assert_eq!(run.state, STATE_FAILED);
    assert!(run.finished_at.is_some());
    assert_eq!(step(&run, "hosts")["state"], "failed");
    assert_eq!(
        run.steps["error"],
        "hosts: hosts not reporting: node-2, node-3"
    );
    assert_eq!(step(&run, "backup")["state"], "pending");
    assert!(backups(&f).is_empty());
}

#[tokio::test]
async fn no_hosts_fails_closed() {
    let f = fixture(GOOD_DUMP).await;
    let run = start(f.db.pool(), &f.config, "1.1.0", f.user)
        .await
        .unwrap();
    assert_eq!(run.state, STATE_FAILED);
    assert!(backups(&f).is_empty());
}

#[tokio::test]
async fn low_disk_stops_the_run_before_any_backup() {
    let mut f = fixture(GOOD_DUMP).await;
    host(f.db.pool(), "node-1", Some(OffsetDateTime::now_utc())).await;
    f.config.min_free_bytes = u64::MAX;
    let run = start(f.db.pool(), &f.config, "1.1.0", f.user)
        .await
        .unwrap();
    assert_eq!(run.state, STATE_FAILED);
    assert_eq!(step(&run, "hosts")["state"], "passed");
    assert_eq!(step(&run, "disk")["state"], "failed");
    assert!(step(&run, "disk")["free_bytes"].is_u64());
    assert!(backups(&f).is_empty());
    f.config.data_dir = f.dir.path().join("missing");
    f.config.min_free_bytes = 1;
    let run = start(f.db.pool(), &f.config, "1.1.0", f.user)
        .await
        .unwrap();
    assert_eq!(step(&run, "disk")["state"], "failed");
}

#[tokio::test]
async fn incompatible_targets_fail() {
    let f = fixture(GOOD_DUMP).await;
    host(f.db.pool(), "node-1", Some(OffsetDateTime::now_utc())).await;
    for target in ["2.0.0", "0.9.0"] {
        let run = start(f.db.pool(), &f.config, target, f.user).await.unwrap();
        assert_eq!(run.state, STATE_FAILED, "{target}");
        assert_eq!(step(&run, "protocol")["state"], "failed");
    }
    assert!(backups(&f).is_empty());
}

#[tokio::test]
async fn failed_dump_leaves_no_file() {
    for dump in [
        "if [ ! -e \"$3\" ]; then echo \"temp file missing\" >&2; exit 1; fi\nif [ \"$(stat -c %a \"$3\")\" != \"600\" ]; then echo \"temp file wrong mode\" >&2; exit 1; fi\necho boom >&2; exit 3",
        "if [ ! -e \"$3\" ]; then echo \"temp file missing\" >&2; exit 1; fi\nif [ \"$(stat -c %a \"$3\")\" != \"600\" ]; then echo \"temp file wrong mode\" >&2; exit 1; fi\nprintf junk > \"$3\"",
    ] {
        let f = fixture(dump).await;
        host(f.db.pool(), "node-1", Some(OffsetDateTime::now_utc())).await;
        let run = start(f.db.pool(), &f.config, "1.1.0", f.user)
            .await
            .unwrap();
        assert_eq!(run.state, STATE_FAILED, "{dump}");
        assert_eq!(step(&run, "backup")["state"], "failed");
        assert!(backups(&f).is_empty(), "{dump}");
    }
}

#[tokio::test]
async fn one_unfinished_run_and_verified_target_only() {
    let f = fixture(GOOD_DUMP).await;
    host(f.db.pool(), "node-1", Some(OffsetDateTime::now_utc())).await;
    for target in ["1.2.0", "9.9.9"] {
        let error = start(f.db.pool(), &f.config, target, f.user)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::UnknownRelease(_)), "{target}");
    }
    let run = start(f.db.pool(), &f.config, "1.1.0", f.user)
        .await
        .unwrap();
    let error = start(f.db.pool(), &f.config, "1.1.0", f.user)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::InProgress(id) if id == run.id));
}

#[tokio::test]
async fn stop_finishes_an_unfinished_run_once() {
    let f = fixture(GOOD_DUMP).await;
    host(f.db.pool(), "node-1", Some(OffsetDateTime::now_utc())).await;
    let run = start(f.db.pool(), &f.config, "1.1.0", f.user)
        .await
        .unwrap();
    let mut steps = run.steps.clone();
    steps["agent_host_id"] = serde_json::json!(Uuid::now_v7());
    write(f.db.pool(), run.id, STATE_AGENTS, &steps, None)
        .await
        .unwrap();
    let stopped = stop(f.db.pool(), run.id).await.unwrap();
    assert_eq!(stopped.state, STATE_STOPPED);
    assert!(stopped.finished_at.is_some());
    assert_eq!(stopped.steps["error"], "stopped by an administrator");
    assert!(stopped.steps.get("agent_host_id").is_none());
    let again = stop(f.db.pool(), run.id).await.unwrap_err();
    assert!(matches!(again, Error::WrongState { id, .. } if id == run.id));
    let missing = stop(f.db.pool(), Uuid::now_v7()).await.unwrap_err();
    assert!(matches!(missing, Error::Missing(_)));
    // The run is finished, so a new one may start.
    start(f.db.pool(), &f.config, "1.1.0", f.user)
        .await
        .unwrap();
}

#[tokio::test]
async fn stop_during_the_backup_is_not_overwritten() {
    let slow = "touch \"$(dirname \"$0\")/started\"\nsleep 1\nprintf PGDMPdata > \"$3\"";
    let f = fixture(slow).await;
    host(f.db.pool(), "node-1", Some(OffsetDateTime::now_utc())).await;
    let (pool, config, user) = (f.db.pool().clone(), f.config.clone(), f.user);
    let starting = tokio::spawn(async move { start(&pool, &config, "1.1.0", user).await });
    let marker = f.dir.path().join("bin/started");
    while !marker.exists() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let id: Uuid = sqlx::query_scalar("SELECT id FROM update_runs")
        .fetch_one(f.db.pool())
        .await
        .unwrap();
    stop(f.db.pool(), id).await.unwrap();
    let run = starting.await.unwrap().unwrap();
    assert_eq!((run.id, run.state.as_str()), (id, STATE_STOPPED));
    assert!(run.finished_at.is_some());
    assert_eq!(run.steps["error"], "stopped by an administrator");
    let stored = nephos_store::updates::get_run(f.db.pool(), id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.state, STATE_STOPPED);
    assert_eq!(stored.finished_at, run.finished_at);
}
