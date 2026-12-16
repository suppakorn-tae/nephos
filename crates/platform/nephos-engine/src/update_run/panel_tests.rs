//! Panel step tests; the database is real, the updater is a local fake, the clock is injected.

use std::sync::{Arc, Mutex};

use axum::{Json, Router, extract::State, http::HeaderMap, http::StatusCode, routing};
use nephos_store::{
    Database, TestDatabase,
    updates::{Release, create_run, get_run, insert_release},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};

use super::{
    panel::{Updater, retry_panel, tick},
    *,
};

const TOKEN: &str = "s3cret-updater-token";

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
    let mut steps = initial_steps();
    for name in STEPS {
        steps[name] = json!({"state": "passed"});
    }
    steps["agents"] = json!({"state": "passed", "hosts": []});
    let run = create_run(db.pool(), "1.1.0", user, STATE_PANEL, &steps)
        .await
        .unwrap();
    Fixture {
        _test: test,
        db,
        run,
    }
}

/// What the fake updater saw and what it answers.
#[derive(Default)]
struct Fake {
    post_code: u16,
    status: Value,
    posts: Vec<(Option<String>, Value, Value)>,
    gets: u32,
}

type Shared = Arc<Mutex<Fake>>;
type App = (Shared, PgPool);

async fn post_update(
    State((fake, pool)): State<App>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> StatusCode {
    // What the run says at the moment the request arrives.
    let steps: Value = sqlx::query_scalar("SELECT steps FROM update_runs LIMIT 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let mut fake = fake.lock().unwrap();
    fake.posts.push((auth, body, steps["panel"].clone()));
    StatusCode::from_u16(fake.post_code).unwrap()
}

async fn get_status(State((fake, _)): State<App>) -> Json<Value> {
    let mut fake = fake.lock().unwrap();
    fake.gets += 1;
    Json(fake.status.clone())
}

async fn updater(f: &Fixture, post_code: u16) -> (Updater, Shared) {
    let fake = Shared::default();
    fake.lock().unwrap().post_code = post_code;
    fake.lock().unwrap().status = json!({"state": "idle"});
    let app = Router::new()
        .route("/v1/update", routing::post(post_update))
        .route("/v1/status", routing::get(get_status))
        .with_state((fake.clone(), f.db.pool().clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (Updater::new(Some(url), Some(format!("{TOKEN}\n"))), fake)
}

async fn unreachable() -> Updater {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    Updater::new(Some(url), Some(TOKEN.to_owned()))
}

fn config(version: &str) -> Config {
    Config {
        data_dir: "/data".into(),
        backup_dir: "/backups".into(),
        min_free_bytes: 0,
        current_version: version.to_owned(),
        pg_dump: "/usr/bin/pg_dump".into(),
        database_url: "postgres://secret@localhost/db".into(),
    }
}

async fn tick_run(
    f: &Fixture,
    version: &str,
    up: &Updater,
    now: OffsetDateTime,
) -> Option<UpdateRun> {
    tick(f.db.pool(), &config(version), up, now).await.unwrap()
}

async fn current(f: &Fixture) -> UpdateRun {
    get_run(f.db.pool(), f.run.id).await.unwrap().unwrap()
}

#[tokio::test]
async fn hand_off_posts_the_target_with_the_token_after_writing_handed_off() {
    let f = fixture().await;
    let (up, fake) = updater(&f, 202).await;
    let now = OffsetDateTime::now_utc();
    let run = tick_run(&f, "1.0.0", &up, now).await.unwrap();
    assert_eq!(run.state, STATE_PANEL);
    assert_eq!(run.steps["panel"]["state"], "handed_off");
    assert_eq!(run.steps["panel"]["from"], "1.0.0");
    let fake = fake.lock().unwrap();
    let (auth, body, panel_at_post) = &fake.posts[0];
    assert_eq!(auth.as_deref(), Some(format!("Bearer {TOKEN}").as_str()));
    assert_eq!(body, &json!({"version": "1.1.0"}));
    assert_eq!(panel_at_post["state"], "handed_off");
    assert!(panel_at_post["requested_at"].is_string());
    assert_eq!(fake.posts.len(), 1);
}

#[tokio::test]
async fn the_restarted_panel_passes_the_step() {
    let f = fixture().await;
    let (up, fake) = updater(&f, 202).await;
    let now = OffsetDateTime::now_utc();
    tick_run(&f, "1.0.0", &up, now).await.unwrap();
    // The new process runs the target version.
    let run = tick_run(&f, "1.1.0", &up, now).await.unwrap();
    assert_eq!(run.state, STATE_GATEWAYS);
    assert_eq!(run.steps["panel"]["state"], "passed");
    assert_eq!(run.steps["panel"]["detail"], "panel running 1.1.0");
    assert!(run.finished_at.is_none());
    assert!(tick_run(&f, "1.1.0", &up, now).await.is_none());
    assert_eq!(fake.lock().unwrap().posts.len(), 1);
}

#[tokio::test]
async fn already_on_the_target_passes_without_asking() {
    let f = fixture().await;
    let (up, fake) = updater(&f, 202).await;
    let run = tick_run(&f, "1.1.0", &up, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert_eq!(run.state, STATE_GATEWAYS);
    assert_eq!(run.steps["panel"]["state"], "passed");
    assert!(fake.lock().unwrap().posts.is_empty());
}

#[tokio::test]
async fn an_update_in_progress_changes_nothing_and_is_idempotent() {
    let f = fixture().await;
    let (up, fake) = updater(&f, 202).await;
    let now = OffsetDateTime::now_utc();
    let first = tick_run(&f, "1.0.0", &up, now).await.unwrap();
    fake.lock().unwrap().status = json!({"state": "updating", "version": "1.1.0"});
    for state in ["updating", "succeeded", "idle"] {
        fake.lock().unwrap().status["state"] = json!(state);
        assert!(tick_run(&f, "1.0.0", &up, now).await.is_none());
        assert!(tick_run(&f, "1.0.0", &up, now).await.is_none());
    }
    // A rollback of an older request is not ours.
    fake.lock().unwrap().status =
        json!({"state": "rolled_back", "version": "1.0.5", "reason": "old"});
    assert!(tick_run(&f, "1.0.0", &up, now).await.is_none());
    assert_eq!(current(&f).await.steps, first.steps);
    assert_eq!(fake.lock().unwrap().posts.len(), 1);
    assert!(fake.lock().unwrap().gets >= 5);
}

#[tokio::test]
async fn a_rollback_fails_the_step_with_the_reason_and_retry_resumes() {
    let f = fixture().await;
    let (up, fake) = updater(&f, 202).await;
    let now = OffsetDateTime::now_utc();
    tick_run(&f, "1.0.0", &up, now).await.unwrap();
    assert!(matches!(
        retry_panel(f.db.pool(), f.run.id).await,
        Err(Error::WrongState { .. })
    ));
    fake.lock().unwrap().status =
        json!({"state": "rolled_back", "version": "1.1.0", "reason": "readyz timeout"});
    let run = tick_run(&f, "1.0.0", &up, now).await.unwrap();
    assert_eq!(run.state, STATE_STOPPED);
    assert_eq!(run.steps["panel"]["state"], "failed");
    assert_eq!(
        run.steps["error"],
        "panel: updater rolled_back: readyz timeout"
    );
    assert!(run.finished_at.is_none());
    assert!(tick_run(&f, "1.0.0", &up, now).await.is_none());
    let run = retry_panel(f.db.pool(), f.run.id).await.unwrap();
    assert_eq!(run.state, STATE_PANEL);
    assert_eq!(run.steps["panel"], json!({"state": "pending"}));
    assert!(run.steps.get("error").is_none());
    assert!(matches!(
        retry_panel(f.db.pool(), f.run.id).await,
        Err(Error::WrongState { .. })
    ));
}

#[tokio::test]
async fn an_updater_failure_fails_the_step() {
    let f = fixture().await;
    let (up, fake) = updater(&f, 202).await;
    let now = OffsetDateTime::now_utc();
    tick_run(&f, "1.0.0", &up, now).await.unwrap();
    fake.lock().unwrap().status = json!({"state": "failed", "version": "1.1.0", "reason": "pull"});
    let run = tick_run(&f, "1.0.0", &up, now).await.unwrap();
    assert_eq!(run.steps["error"], "panel: updater failed: pull");
}

#[tokio::test]
async fn a_conflict_means_our_request_is_running() {
    let f = fixture().await;
    let (up, _) = updater(&f, 409).await;
    let run = tick_run(&f, "1.0.0", &up, OffsetDateTime::now_utc())
        .await
        .unwrap();
    assert_eq!(run.state, STATE_PANEL);
    assert_eq!(run.steps["panel"]["state"], "handed_off");
}

#[tokio::test]
async fn other_answers_fail_the_step() {
    for code in [401, 400, 500] {
        let f = fixture().await;
        let (up, _) = updater(&f, code).await;
        let run = tick_run(&f, "1.0.0", &up, OffsetDateTime::now_utc())
            .await
            .unwrap();
        assert_eq!(run.state, STATE_STOPPED);
        assert_eq!(run.steps["panel"]["state"], "failed");
        assert_eq!(
            run.steps["error"],
            format!("panel: updater answered HTTP {code}")
        );
    }
}

#[tokio::test]
async fn an_unreachable_updater_fails_the_hand_off_but_only_waits_afterwards() {
    let f = fixture().await;
    let now = OffsetDateTime::now_utc();
    let down = unreachable().await;
    let run = tick_run(&f, "1.0.0", &down, now).await.unwrap();
    assert_eq!(run.state, STATE_STOPPED);
    assert!(
        run.steps["error"]
            .as_str()
            .unwrap()
            .starts_with("panel: updater unreachable")
    );

    retry_panel(f.db.pool(), f.run.id).await.unwrap();
    let (up, _) = updater(&f, 202).await;
    tick_run(&f, "1.0.0", &up, now).await.unwrap();
    // The old panel is being replaced: the updater cannot be reached, nothing changes.
    assert!(tick_run(&f, "1.0.0", &down, now).await.is_none());
    assert_eq!(current(&f).await.steps["panel"]["state"], "handed_off");
}

#[tokio::test]
async fn no_result_within_15_minutes_fails_the_step() {
    let f = fixture().await;
    let (up, _) = updater(&f, 202).await;
    let now = OffsetDateTime::now_utc();
    tick_run(&f, "1.0.0", &up, now).await.unwrap();
    assert!(
        tick_run(&f, "1.0.0", &up, now + Duration::minutes(15))
            .await
            .is_none()
    );
    let run = tick_run(&f, "1.0.0", &up, now + Duration::minutes(16))
        .await
        .unwrap();
    assert_eq!(run.state, STATE_STOPPED);
    assert_eq!(run.steps["error"], "panel: no result within 15 minutes");
}

#[tokio::test]
async fn an_unconfigured_updater_fails_closed_and_the_token_is_never_stored() {
    let now = OffsetDateTime::now_utc();
    let f = fixture().await;
    for unset in [
        Updater::new(None, Some(TOKEN.to_owned())),
        Updater::new(Some("http://127.0.0.1:1".to_owned()), None),
        Updater::new(
            Some("http://127.0.0.1:1".to_owned()),
            Some(" \n".to_owned()),
        ),
    ] {
        let run = tick_run(&f, "1.0.0", &unset, now).await.unwrap();
        assert_eq!(run.state, STATE_STOPPED);
        assert_eq!(run.steps["error"], "panel: updater not configured");
        retry_panel(f.db.pool(), f.run.id).await.unwrap();
    }
    assert!(!format!("{:?}", Updater::new(None, Some(TOKEN.to_owned()))).contains(TOKEN));
    let (up, fake) = updater(&f, 202).await;
    tick_run(&f, "1.0.0", &up, now).await.unwrap();
    fake.lock().unwrap().status =
        json!({"state": "rolled_back", "version": "1.1.0", "reason": "x"});
    tick_run(&f, "1.0.0", &up, now).await.unwrap();
    assert!(!current(&f).await.steps.to_string().contains(TOKEN));
}
