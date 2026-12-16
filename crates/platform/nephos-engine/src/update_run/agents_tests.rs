//! Rolling agent update tests; the database is real, the clock is injected.

use nephos_store::{
    Database, TestDatabase,
    updates::{Release, get_run, insert_release},
};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};

use super::{
    agents::{retry_host, skip_host, tick},
    *,
};
use serde_json::{Map, Value, json};

struct Fixture {
    _test: TestDatabase,
    db: Database,
    run: UpdateRun,
}

async fn fixture() -> Fixture {
    let test = TestDatabase::new().await.expect("test postgres");
    let db = Database::connect(test.url()).await.expect("migrate");
    let now = OffsetDateTime::now_utc();
    let release = Release {
        version: "1.1.0".into(),
        notes: String::new(),
        published_at: now,
        agent_sha256: "a".into(),
        agent_minisig: "b".into(),
        agent_path: "/x".into(),
        verified_at: Some(now),
    };
    insert_release(db.pool(), &release).await.unwrap();
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (username, first_name, last_name) VALUES ('admin', 'A', 'B') RETURNING id",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    let steps: Value = STEPS
        .iter()
        .map(|s| ((*s).to_owned(), json!({"state": "passed"})))
        .collect::<Map<_, _>>()
        .into();
    let run = nephos_store::updates::create_run(db.pool(), "1.1.0", user, STATE_PREFLIGHT, &steps)
        .await
        .unwrap();
    Fixture {
        _test: test,
        db,
        run,
    }
}

async fn host(pool: &PgPool, name: &str, version: Option<&str>, maintenance: bool) -> Uuid {
    sqlx::query_scalar("INSERT INTO hosts (name, pve_node, cpu_threads, memory_mib, agent_version, maintenance) VALUES ($1, $1, 8, 8192, $2, $3) RETURNING id")
        .bind(name).bind(version).bind(maintenance).fetch_one(pool).await.unwrap()
}

async fn report(pool: &PgPool, id: Uuid, version: &str) {
    sqlx::query("UPDATE hosts SET agent_version = $2 WHERE id = $1")
        .bind(id)
        .bind(version)
        .execute(pool)
        .await
        .unwrap();
}

async fn tick_run(f: &Fixture, now: OffsetDateTime) -> Option<UpdateRun> {
    tick(f.db.pool(), now).await.unwrap()
}

async fn current(f: &Fixture) -> UpdateRun {
    get_run(f.db.pool(), f.run.id).await.unwrap().unwrap()
}

fn host_state(run: &UpdateRun, name: &str) -> String {
    let hosts = run.steps["agents"]["hosts"].as_array().unwrap();
    let host = hosts.iter().find(|h| h["name"] == name).unwrap();
    host["state"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn hosts_update_one_at_a_time_in_name_order() {
    let f = fixture().await;
    let pool = f.db.pool();
    let c = host(pool, "c", Some("1.0.0"), false).await;
    let a = host(pool, "a", Some("1.0.0"), false).await;
    let b = host(pool, "b", Some("1.0.0"), false).await;
    let now = OffsetDateTime::now_utc();
    let run = tick_run(&f, now).await.unwrap();
    assert_eq!(run.state, STATE_AGENTS);
    assert!(run.steps.get("agent_host_id").is_none());
    for id in [a, b, c] {
        let run = tick_run(&f, now).await.unwrap();
        assert_eq!(run.steps["agent_host_id"], json!(id));
        // Still waiting: nothing changes and the same host stays targeted.
        assert!(tick_run(&f, now).await.is_none());
        report(pool, id, "1.1.0").await;
    }
    let run = tick_run(&f, now).await.unwrap();
    assert_eq!(run.state, STATE_PANEL);
    assert_eq!(run.steps["agents"]["state"], "passed");
    assert!(run.steps.get("agent_host_id").is_none());
    assert!(run.finished_at.is_none());
    assert_eq!(run.steps["agents"]["hosts"][0]["to"], "1.1.0");
    assert_eq!(run.steps["agents"]["hosts"][0]["from"], "1.0.0");
    assert!(tick_run(&f, now).await.is_none());
}

#[tokio::test]
async fn hosts_at_target_or_left_out_are_not_targeted() {
    let f = fixture().await;
    let pool = f.db.pool();
    host(pool, "a", Some("1.2.0"), false).await;
    let b = host(pool, "b", Some("1.0.0"), false).await;
    host(pool, "m", Some("1.0.0"), true).await;
    sqlx::query(
        "INSERT INTO hosts (name, pve_node, cpu_threads, memory_mib) VALUES ('n', 'n', 8, 8192)",
    )
    .execute(pool)
    .await
    .unwrap();
    let now = OffsetDateTime::now_utc();
    let run = tick_run(&f, now).await.unwrap();
    assert_eq!(run.steps["agents"]["hosts"].as_array().unwrap().len(), 2);
    assert_eq!(host_state(&run, "a"), "passed");
    let run = tick_run(&f, now).await.unwrap();
    assert_eq!(run.steps["agent_host_id"], json!(b));
}

#[tokio::test]
async fn silent_host_stops_the_run_and_retry_or_skip_resumes() {
    for skip in [false, true] {
        let f = fixture().await;
        let pool = f.db.pool();
        let a = host(pool, "node-a", Some("1.0.0"), false).await;
        let b = host(pool, "node-b", Some("1.0.0"), false).await;
        let now = OffsetDateTime::now_utc();
        tick_run(&f, now).await;
        tick_run(&f, now).await;
        report(pool, a, "1.1.0").await;
        tick_run(&f, now).await;
        assert_eq!(current(&f).await.steps["agent_host_id"], json!(b));
        // Exactly ten minutes is still waiting.
        assert!(tick_run(&f, now + Duration::minutes(10)).await.is_none());
        let run = tick_run(&f, now + Duration::minutes(11)).await.unwrap();
        assert_eq!(run.state, STATE_STOPPED);
        assert!(run.finished_at.is_none());
        assert_eq!(
            run.steps["error"],
            "agents: node-b did not report 1.1.0 within 10 minutes"
        );
        assert!(run.steps.get("agent_host_id").is_none());
        assert_eq!(host_state(&run, "node-b"), "timed_out");
        assert!(tick_run(&f, now + Duration::minutes(30)).await.is_none());
        if skip {
            let run = skip_host(pool, run.id).await.unwrap();
            assert_eq!(host_state(&run, "node-b"), "skipped");
            assert_eq!(run.state, STATE_AGENTS);
            assert!(run.steps.get("error").is_none());
            let run = tick_run(&f, now + Duration::minutes(31)).await.unwrap();
            assert_eq!(run.state, STATE_PANEL);
        } else {
            let run = retry_host(pool, run.id).await.unwrap();
            assert_eq!(host_state(&run, "node-b"), "pending");
            assert_eq!(run.state, STATE_AGENTS);
            assert!(run.steps.get("error").is_none());
            let later = now + Duration::minutes(31);
            let run = tick_run(&f, later).await.unwrap();
            assert_eq!(run.steps["agent_host_id"], json!(b));
            report(pool, b, "1.1.0").await;
            let run = tick_run(&f, later).await.unwrap();
            assert_eq!(run.state, STATE_PANEL);
        }
    }
}

#[tokio::test]
async fn retry_and_skip_need_a_stopped_run() {
    let f = fixture().await;
    host(f.db.pool(), "a", Some("1.0.0"), false).await;
    for _ in 0..2 {
        let now = OffsetDateTime::now_utc();
        tick_run(&f, now).await;
        for result in [
            retry_host(f.db.pool(), f.run.id).await,
            skip_host(f.db.pool(), f.run.id).await,
        ] {
            assert!(matches!(result, Err(Error::WrongState { .. })));
        }
    }
}

#[tokio::test]
async fn failed_runs_and_failed_preflight_are_never_advanced() {
    let f = fixture().await;
    host(f.db.pool(), "a", Some("1.0.0"), false).await;
    let now = OffsetDateTime::now_utc();
    let mut steps = f.run.steps.clone();
    steps["disk"]["state"] = json!("failed");
    write(f.db.pool(), f.run.id, STATE_PREFLIGHT, &steps, None)
        .await
        .unwrap();
    assert!(tick_run(&f, now).await.is_none());
    write(f.db.pool(), f.run.id, STATE_FAILED, &steps, Some(now))
        .await
        .unwrap();
    assert!(tick_run(&f, now).await.is_none());
    let run = current(&f).await;
    assert_eq!(run.state, STATE_FAILED);
    assert!(run.steps.get("agents").is_none());
}
