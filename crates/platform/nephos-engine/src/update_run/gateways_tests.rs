//! Gateways step tests; the database is real, the provider is played by SQL, the clock is injected.

use nephos_store::{
    Database, TestDatabase,
    updates::{Release, create_run, get_run, insert_release},
};
use serde_json::json;
use time::{Duration, OffsetDateTime};

use super::{
    gateways::{retry_gateway, skip_gateways, tick},
    *,
};

struct Fixture {
    _test: TestDatabase,
    db: Database,
    run: UpdateRun,
    project: Uuid,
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
    let project: Uuid =
        sqlx::query_scalar("INSERT INTO projects (name) VALUES ('proj') RETURNING id")
            .fetch_one(db.pool())
            .await
            .unwrap();
    let mut steps = initial_steps();
    for name in STEPS {
        steps[name] = json!({"state": "passed"});
    }
    steps["agents"] = json!({"state": "passed", "hosts": []});
    steps["panel"] = json!({"state": "passed"});
    let run = create_run(db.pool(), "1.1.0", user, STATE_GATEWAYS, &steps)
        .await
        .unwrap();
    Fixture {
        _test: test,
        db,
        run,
        project,
    }
}

/// A VPC named `vpc` with its gateway, built on the old template.
async fn gateway(f: &Fixture, vpc: &str, vni: i32) -> Uuid {
    sqlx::query_scalar(
        "WITH parent AS (
             INSERT INTO resources (project_id, kind, name) VALUES ($1, 'vpc', $2) RETURNING id
         ), v AS (
             INSERT INTO vpcs (id, vrf_vni, sdn_zone) SELECT id, $3, 'z' || $3 FROM parent
         ), child AS (
             INSERT INTO resources (project_id, parent_id, kind, name, phase, status)
             SELECT $1, id, 'gateway', 'gw-' || $2, 'ready',
                    '{\"template\": \"old\", \"rebuilt\": 0}' FROM parent RETURNING id, parent_id
         )
         INSERT INTO vpc_gateways (id, vpc_id) SELECT id, parent_id FROM child RETURNING id",
    )
    .bind(f.project)
    .bind(vpc)
    .bind(vni)
    .fetch_one(f.db.pool())
    .await
    .unwrap()
}

/// What the provider does when the gateway runs on the new template again.
async fn settle(f: &Fixture, id: Uuid) {
    sqlx::query(
        "UPDATE resources SET phase = 'ready', observed_generation = generation,
             status = status || jsonb_build_object('template', 'new',
                 'rebuilt', coalesce((spec->>'rebuild')::bigint, 0))
         WHERE id = $1",
    )
    .bind(id)
    .execute(f.db.pool())
    .await
    .unwrap();
}

async fn fail(f: &Fixture, id: Uuid, reason: &str) {
    sqlx::query("UPDATE resources SET phase = 'error', error_reason = $2 WHERE id = $1")
        .bind(id)
        .bind(reason)
        .execute(f.db.pool())
        .await
        .unwrap();
}

async fn rebuild_requests(f: &Fixture, id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT coalesce((spec->>'rebuild')::bigint, 0) FROM resources WHERE id = $1",
    )
    .bind(id)
    .fetch_one(f.db.pool())
    .await
    .unwrap()
}

async fn tick_run(f: &Fixture, now: OffsetDateTime) -> Option<UpdateRun> {
    tick(f.db.pool(), now).await.unwrap()
}

async fn current(f: &Fixture) -> UpdateRun {
    get_run(f.db.pool(), f.run.id).await.unwrap().unwrap()
}

fn states(run: &UpdateRun) -> Vec<(String, String)> {
    run.steps["gateways"]["vpcs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            let text = |key: &str| v[key].as_str().unwrap().to_owned();
            (text("name"), text("state"))
        })
        .collect()
}

fn pair(name: &str, state: &str) -> (String, String) {
    (name.to_owned(), state.to_owned())
}

#[tokio::test]
async fn gateways_rebuild_in_vpc_name_order_one_at_a_time() {
    let f = fixture().await;
    let b = gateway(&f, "vpc-b", 6001).await;
    let a = gateway(&f, "vpc-a", 6002).await;
    let c = gateway(&f, "vpc-c", 6003).await;
    let now = OffsetDateTime::now_utc();

    let run = tick_run(&f, now).await.unwrap();
    assert_eq!(run.state, STATE_GATEWAYS);
    assert_eq!(run.steps["gateways"]["state"], "running");
    let vpcs = &run.steps["gateways"]["vpcs"];
    assert_eq!(vpcs[0]["id"], json!(a));
    assert_eq!(vpcs[0]["name"], "vpc-a");
    assert_eq!(vpcs[0]["from"], "old");
    assert_eq!(rebuild_requests(&f, a).await, 0);

    let run = tick_run(&f, now).await.unwrap();
    assert_eq!(
        states(&run),
        [
            pair("vpc-a", "rebuilding"),
            pair("vpc-b", "pending"),
            pair("vpc-c", "pending")
        ]
    );
    assert_eq!(run.steps["gateways"]["vpcs"][0]["requested"], 1);
    assert!(run.steps["gateways"]["vpcs"][0]["started_at"].is_string());
    assert_eq!(rebuild_requests(&f, a).await, 1);
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE resource_id = $1")
        .bind(a)
        .fetch_one(f.db.pool())
        .await
        .unwrap();
    assert_eq!(queued, 1);

    // Still rebuilding: ticking again changes and requests nothing.
    for _ in 0..2 {
        assert!(tick_run(&f, now + Duration::minutes(1)).await.is_none());
    }
    assert_eq!(rebuild_requests(&f, a).await, 1);
    assert_eq!(rebuild_requests(&f, b).await, 0);

    // The request is not answered until the gateway is ready on this generation.
    sqlx::query("UPDATE resources SET status = status || '{\"rebuilt\": 1}' WHERE id = $1")
        .bind(a)
        .execute(f.db.pool())
        .await
        .unwrap();
    assert!(tick_run(&f, now).await.is_none());

    settle(&f, a).await;
    let run = tick_run(&f, now).await.unwrap();
    assert_eq!(
        states(&run),
        [
            pair("vpc-a", "passed"),
            pair("vpc-b", "rebuilding"),
            pair("vpc-c", "pending")
        ]
    );
    assert_eq!(run.steps["gateways"]["vpcs"][0]["to"], "new");
    assert_eq!(
        (rebuild_requests(&f, b).await, rebuild_requests(&f, c).await),
        (1, 0)
    );

    settle(&f, b).await;
    tick_run(&f, now).await.unwrap();
    settle(&f, c).await;
    let run = tick_run(&f, now).await.unwrap();
    assert_eq!(run.state, STATE_DONE);
    assert!(run.finished_at.is_some());
    assert_eq!(run.steps["gateways"]["state"], "passed");
    assert_eq!(
        states(&run),
        [
            pair("vpc-a", "passed"),
            pair("vpc-b", "passed"),
            pair("vpc-c", "passed")
        ]
    );
    assert!(tick_run(&f, now).await.is_none());
    assert_eq!(current(&f).await.steps, run.steps);
}

#[tokio::test]
async fn no_gateways_pass_the_step_at_once() {
    let f = fixture().await;
    let run = tick_run(&f, OffsetDateTime::now_utc()).await.unwrap();
    assert_eq!(run.state, STATE_DONE);
    assert!(run.finished_at.is_some());
    assert_eq!(run.steps["gateways"]["state"], "passed");
    assert_eq!(run.steps["gateways"]["vpcs"], json!([]));
    assert!(tick_run(&f, OffsetDateTime::now_utc()).await.is_none());
}

#[tokio::test]
async fn a_deleting_gateway_is_left_out_and_a_deleted_one_is_skipped() {
    let f = fixture().await;
    let a = gateway(&f, "vpc-a", 6001).await;
    let b = gateway(&f, "vpc-b", 6002).await;
    let c = gateway(&f, "vpc-c", 6003).await;
    sqlx::query("UPDATE resources SET deleting_at = now() WHERE id = $1")
        .bind(a)
        .execute(f.db.pool())
        .await
        .unwrap();
    let now = OffsetDateTime::now_utc();
    let run = tick_run(&f, now).await.unwrap();
    assert_eq!(
        states(&run),
        [pair("vpc-b", "pending"), pair("vpc-c", "pending")]
    );
    sqlx::query("UPDATE resources SET deleting_at = now() WHERE id = $1")
        .bind(b)
        .execute(f.db.pool())
        .await
        .unwrap();
    let run = tick_run(&f, now).await.unwrap();
    assert_eq!(
        states(&run),
        [pair("vpc-b", "skipped"), pair("vpc-c", "pending")]
    );
    assert_eq!(rebuild_requests(&f, b).await, 0);
    let run = tick_run(&f, now).await.unwrap();
    assert_eq!(
        states(&run),
        [pair("vpc-b", "skipped"), pair("vpc-c", "rebuilding")]
    );
    assert_eq!(rebuild_requests(&f, c).await, 1);
}

#[tokio::test]
async fn a_failed_gateway_pauses_the_run_and_retry_requests_it_again() {
    let f = fixture().await;
    let a = gateway(&f, "vpc-a", 6001).await;
    let b = gateway(&f, "vpc-b", 6002).await;
    let now = OffsetDateTime::now_utc();
    tick_run(&f, now).await.unwrap();
    tick_run(&f, now).await.unwrap();
    fail(&f, a, "no host has room").await;

    let run = tick_run(&f, now).await.unwrap();
    assert_eq!(run.state, STATE_STOPPED);
    assert!(run.finished_at.is_none());
    assert_eq!(run.steps["gateways"]["state"], "stopped");
    assert_eq!(
        run.steps["error"],
        "gateways: vpc-a failed: no host has room"
    );
    assert_eq!(
        states(&run),
        [pair("vpc-a", "failed"), pair("vpc-b", "pending")]
    );
    assert!(tick_run(&f, now).await.is_none());
    assert_eq!(rebuild_requests(&f, b).await, 0);

    let run = retry_gateway(f.db.pool(), f.run.id).await.unwrap();
    assert_eq!(run.state, STATE_GATEWAYS);
    assert_eq!(run.steps["gateways"]["state"], "running");
    assert!(run.steps.get("error").is_none());
    assert_eq!(
        states(&run),
        [pair("vpc-a", "rebuilding"), pair("vpc-b", "pending")]
    );
    assert_eq!(run.steps["gateways"]["vpcs"][0]["requested"], 2);
    assert_eq!(rebuild_requests(&f, a).await, 2);

    settle(&f, a).await;
    let run = tick_run(&f, now).await.unwrap();
    assert_eq!(
        states(&run),
        [pair("vpc-a", "passed"), pair("vpc-b", "rebuilding")]
    );
}

#[tokio::test]
async fn a_gateway_not_ready_within_15_minutes_pauses_the_run() {
    let f = fixture().await;
    let a = gateway(&f, "vpc-a", 6001).await;
    let now = OffsetDateTime::now_utc();
    tick_run(&f, now).await.unwrap();
    let run = tick_run(&f, now).await.unwrap();
    let started = OffsetDateTime::parse(
        run.steps["gateways"]["vpcs"][0]["started_at"]
            .as_str()
            .unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    // Exactly 15 minutes is still waiting.
    assert!(
        tick_run(&f, started + Duration::minutes(15))
            .await
            .is_none()
    );
    let run = tick_run(&f, started + Duration::minutes(16)).await.unwrap();
    assert_eq!(run.state, STATE_STOPPED);
    assert!(run.finished_at.is_none());
    assert_eq!(states(&run), [pair("vpc-a", "timed_out")]);
    assert_eq!(
        run.steps["error"],
        "gateways: vpc-a was not ready again within 15 minutes"
    );
    assert!(tick_run(&f, started + Duration::hours(1)).await.is_none());
    let run = retry_gateway(f.db.pool(), f.run.id).await.unwrap();
    assert_eq!(states(&run), [pair("vpc-a", "rebuilding")]);
    assert_eq!(rebuild_requests(&f, a).await, 2);
}

#[tokio::test]
async fn skip_marks_the_step_skipped_and_finishes_the_run() {
    for paused in [false, true] {
        let f = fixture().await;
        let a = gateway(&f, "vpc-a", 6001).await;
        gateway(&f, "vpc-b", 6002).await;
        gateway(&f, "vpc-c", 6003).await;
        let now = OffsetDateTime::now_utc();
        tick_run(&f, now).await.unwrap();
        tick_run(&f, now).await.unwrap();
        let expected = if paused {
            fail(&f, a, "boom").await;
            tick_run(&f, now).await.unwrap();
            [
                pair("vpc-a", "skipped"),
                pair("vpc-b", "skipped"),
                pair("vpc-c", "skipped"),
            ]
        } else {
            // A gateway already rebuilding keeps rebuilding.
            [
                pair("vpc-a", "rebuilding"),
                pair("vpc-b", "skipped"),
                pair("vpc-c", "skipped"),
            ]
        };
        let run = skip_gateways(f.db.pool(), f.run.id).await.unwrap();
        assert_eq!(run.state, STATE_DONE);
        assert!(run.finished_at.is_some());
        assert_eq!(run.steps["gateways"]["state"], "skipped");
        assert!(run.steps.get("error").is_none());
        assert_eq!(states(&run), expected);
        assert_eq!(rebuild_requests(&f, a).await, 1);
        assert!(tick_run(&f, now).await.is_none());
        assert!(matches!(
            skip_gateways(f.db.pool(), f.run.id).await,
            Err(Error::WrongState { .. })
        ));
    }
}

#[tokio::test]
async fn retry_and_skip_need_the_gateways_step() {
    let f = fixture().await;
    gateway(&f, "vpc-a", 6001).await;
    let now = OffsetDateTime::now_utc();
    tick_run(&f, now).await.unwrap();
    // Running, not stopped: nothing to retry.
    assert!(matches!(
        retry_gateway(f.db.pool(), f.run.id).await,
        Err(Error::WrongState { .. })
    ));
    // Another step's run is not a gateways run.
    let steps = current(&f).await.steps;
    write(f.db.pool(), f.run.id, STATE_PANEL, &steps, None)
        .await
        .unwrap();
    assert!(matches!(
        skip_gateways(f.db.pool(), f.run.id).await,
        Err(Error::WrongState { .. })
    ));
    // A run stopped by an administrator is finished and stays so.
    stop(f.db.pool(), f.run.id).await.unwrap();
    for result in [
        skip_gateways(f.db.pool(), f.run.id).await,
        retry_gateway(f.db.pool(), f.run.id).await,
    ] {
        assert!(matches!(result, Err(Error::WrongState { .. })));
    }
    assert!(tick_run(&f, now).await.is_none());
}
