//! Router tests for the administrator updates API with a fresh PostgreSQL database per case.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use nephos_store::updates::{self, Release, UpdateRun};
use nephos_store::users::{self, NewUser};
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use tower::ServiceExt;
use uuid::Uuid;

use super::{ACTIVE_RUN_PATH, CHECK_PATH, RUNS_PATH, UPDATES_PATH};
use crate::AppState;
use crate::auth::{LOGIN_PATH, hash};

const PASSWORD: &str = "correct horse battery";

struct Server {
    app: Router,
    pool: PgPool,
    _database: TestDatabase,
}

impl Server {
    async fn start() -> Self {
        let db = TestDatabase::new().await.expect("test postgres");
        let database = Database::connect(db.url()).await.expect("migrate");
        let pool = database.pool().clone();
        let app = crate::router(AppState::new(database));
        Self {
            app,
            pool,
            _database: db,
        }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        let body = match body {
            Some(value) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let response = self
            .app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        let bytes = to_bytes(body, 1 << 20).await.unwrap();
        (
            parts.status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn sign_in(&self, username: &str, is_admin: bool) -> (String, Uuid) {
        let user = users::create(
            &self.pool,
            None,
            &NewUser {
                username: username.to_owned(),
                first_name: "Test".to_owned(),
                last_name: "User".to_owned(),
                email: None,
                is_admin,
                password_hash: Some(hash(PASSWORD).unwrap()),
                must_change: false,
            },
        )
        .await
        .unwrap();
        let login = Request::builder()
            .method(Method::POST)
            .uri(LOGIN_PATH)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"username": username, "password": PASSWORD}).to_string(),
            ))
            .unwrap();
        let response = self.app.clone().oneshot(login).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        (cookie, user.id)
    }

    async fn release(&self, version: &str, verified: bool, age_days: i64) {
        let published_at = OffsetDateTime::now_utc() - time::Duration::days(age_days);
        let release = Release {
            version: version.to_owned(),
            notes: format!("notes {version}"),
            published_at,
            agent_sha256: "a".into(),
            agent_minisig: "b".into(),
            agent_path: "/x".into(),
            verified_at: verified.then_some(published_at),
        };
        updates::insert_release(&self.pool, &release).await.unwrap();
    }

    async fn host(&self, name: &str, version: Option<&str>) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO hosts (name, pve_node, cpu_threads, memory_mib, agent_version) \
             VALUES ($1, $1, 8, 8192, $2) RETURNING id",
        )
        .bind(name)
        .bind(version)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    /// An unfinished run in `state` with `steps`.
    async fn run(&self, user: Uuid, state: &str, steps: Value) -> UpdateRun {
        updates::create_run(&self.pool, "1.1.0", user, state, &steps)
            .await
            .unwrap()
    }
}

fn stopped_agents() -> Value {
    json!({
        "agents": {"state": "stopped", "hosts": [
            {"id": Uuid::now_v7(), "name": "node-1", "state": "timed_out"}]},
        "agent_host_id": Uuid::now_v7(),
        "error": "agents: node-1 did not report 1.1.0 within 10 minutes",
    })
}

fn host_state(run: &Value) -> &Value {
    &run["steps"]["agents"]["hosts"][0]["state"]
}

#[tokio::test]
async fn every_route_refuses_non_admins_and_anonymous_callers() {
    let s = Server::start().await;
    let (user, _) = s.sign_in("alice", false).await;
    let id = Uuid::now_v7();
    let routes = [
        (Method::GET, UPDATES_PATH.to_owned()),
        (Method::POST, CHECK_PATH.to_owned()),
        (Method::POST, RUNS_PATH.to_owned()),
        (Method::GET, ACTIVE_RUN_PATH.to_owned()),
        (Method::GET, format!("{RUNS_PATH}/{id}")),
        (Method::POST, format!("{RUNS_PATH}/{id}/retry")),
        (Method::POST, format!("{RUNS_PATH}/{id}/skip")),
        (Method::POST, format!("{RUNS_PATH}/{id}/stop")),
    ];
    for (method, path) in routes {
        let body = Some(json!({"target_version": "1.1.0"}));
        let (status, _) = s
            .request(method.clone(), &path, Some(&user), body.clone())
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
        let (status, _) = s.request(method.clone(), &path, None, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
}

#[tokio::test]
async fn overview_matches_the_store() {
    let s = Server::start().await;
    let (admin, id) = s.sign_in("admin", true).await;
    let (status, empty) = s
        .request(Method::GET, UPDATES_PATH, Some(&admin), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["panel_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(empty["agents"], json!([]));
    assert!(empty["latest_release"].is_null() && empty["active_run"].is_null());

    s.host("node-b", Some("1.0.0")).await;
    s.host("node-a", None).await;
    s.release("1.0.0", true, 30).await;
    s.release("1.1.0", true, 10).await;
    s.release("1.2.0", false, 1).await;
    let run = s.run(id, "preflight", json!({})).await;

    let (_, body) = s
        .request(Method::GET, UPDATES_PATH, Some(&admin), None)
        .await;
    let names: Vec<_> = body["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["node-a", "node-b"]);
    assert!(body["agents"][0]["agent_version"].is_null());
    assert!(body["agents"][0]["agent_seen_at"].is_null());
    assert_eq!(body["agents"][1]["agent_version"], "1.0.0");
    assert!(body["agents"][1]["host_id"].is_string());
    assert_eq!(body["latest_release"]["version"], "1.1.0");
    assert_eq!(body["latest_release"]["notes"], "notes 1.1.0");
    assert!(body["latest_release"]["published_at"].is_string());
    assert_eq!(body["active_run"]["id"], run.id.to_string());
}

#[tokio::test]
async fn start_returns_the_run_and_refuses_while_one_is_active() {
    let s = Server::start().await;
    let (admin, id) = s.sign_in("admin", true).await;
    s.release("1.1.0", true, 1).await;
    s.release("1.2.0", false, 1).await;
    let start = |version: &'static str| {
        s.request(
            Method::POST,
            RUNS_PATH,
            Some(&admin),
            Some(json!({"target_version": version})),
        )
    };

    let (status, body) = start("9.9.9").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _) = start("1.2.0").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = s
        .request(Method::POST, RUNS_PATH, Some(&admin), Some(json!({"x": 1})))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // No host reports, so pre-flight fails: the run is still created (201).
    let (status, body) = start("1.1.0").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["state"], "failed");
    assert_eq!(body["target_version"], "1.1.0");
    assert_eq!(body["started_by"], id.to_string());
    assert!(
        body["steps"]["error"]
            .as_str()
            .unwrap()
            .starts_with("hosts:")
    );
    assert!(body["finished_at"].is_string());

    let active = s.run(id, "preflight", json!({})).await;
    let (status, body) = start("1.1.0").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains(&active.id.to_string())
    );
}

#[tokio::test]
async fn run_progress_matches_the_store() {
    let s = Server::start().await;
    let (admin, id) = s.sign_in("admin", true).await;
    s.release("1.1.0", true, 1).await;
    let (status, _) = s
        .request(Method::GET, ACTIVE_RUN_PATH, Some(&admin), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = s
        .request(
            Method::GET,
            &format!("{RUNS_PATH}/{}", Uuid::now_v7()),
            Some(&admin),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let run = s.run(id, "agents", stopped_agents()).await;
    let stored = updates::get_run(&s.pool, run.id).await.unwrap().unwrap();
    for path in [
        ACTIVE_RUN_PATH.to_owned(),
        format!("{RUNS_PATH}/{}", run.id),
    ] {
        let (status, body) = s.request(Method::GET, &path, Some(&admin), None).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body["id"], stored.id.to_string());
        assert_eq!(body["state"], stored.state);
        assert_eq!(body["steps"], stored.steps);
        assert_eq!(body["target_version"], stored.target_version);
        assert_eq!(body["started_by"], stored.started_by.to_string());
        assert!(body["started_at"].is_string() && body["updated_at"].is_string());
        assert!(body["finished_at"].is_null());
    }
}

#[tokio::test]
async fn retry_and_skip_dispatch_on_the_stopped_step() {
    let s = Server::start().await;
    let (admin, id) = s.sign_in("admin", true).await;
    s.release("1.1.0", true, 1).await;
    let post = |action: &str, run: Uuid| {
        let path = format!("{RUNS_PATH}/{run}/{action}");
        let admin = admin.clone();
        let app = &s;
        async move { app.request(Method::POST, &path, Some(&admin), None).await }
    };

    let (status, _) = post("retry", Uuid::now_v7()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = post("skip", Uuid::now_v7()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A run that stopped nowhere has nothing to retry or skip.
    let plain = s
        .run(id, "preflight", json!({"hosts": {"state": "passed"}}))
        .await;
    assert_eq!(post("retry", plain.id).await.0, StatusCode::CONFLICT);
    assert_eq!(post("skip", plain.id).await.0, StatusCode::CONFLICT);
    sqlx::query("UPDATE update_runs SET finished_at = now()")
        .execute(&s.pool)
        .await
        .unwrap();

    let retried = s.run(id, "stopped", stopped_agents()).await;
    let (status, body) = post("retry", retried.id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "agents");
    assert_eq!(host_state(&body), "pending");
    assert_eq!(post("retry", retried.id).await.0, StatusCode::CONFLICT);
    assert_eq!(post("skip", retried.id).await.0, StatusCode::CONFLICT);
    sqlx::query("UPDATE update_runs SET finished_at = now()")
        .execute(&s.pool)
        .await
        .unwrap();

    let skipped = s.run(id, "stopped", stopped_agents()).await;
    let (status, body) = post("skip", skipped.id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(host_state(&body), "skipped");
    sqlx::query("UPDATE update_runs SET finished_at = now()")
        .execute(&s.pool)
        .await
        .unwrap();

    // A failed panel step is retried, but only the agents step can be skipped.
    let panel = json!({"panel": {"state": "failed"}, "error": "panel: failed"});
    let failed = s.run(id, "stopped", panel).await;
    assert_eq!(post("skip", failed.id).await.0, StatusCode::CONFLICT);
    let (status, body) = post("retry", failed.id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "panel");
    assert_eq!(body["steps"]["panel"]["state"], "pending");
}

/// A VPC with its gateway, built on an old template.
async fn gateway(s: &Server) -> Uuid {
    sqlx::query_scalar(
        "WITH project AS (INSERT INTO projects (name) VALUES ('proj') RETURNING id),
         parent AS (
             INSERT INTO resources (project_id, kind, name)
             SELECT id, 'vpc', 'vpc-1' FROM project RETURNING id, project_id
         ), vpc AS (
             INSERT INTO vpcs (id, vrf_vni, sdn_zone) SELECT id, 6000, 'testvpc' FROM parent
         ), child AS (
             INSERT INTO resources (project_id, parent_id, kind, name, phase, status)
             SELECT project_id, id, 'gateway', 'gateway-1', 'ready', '{\"template\": \"old\"}'
             FROM parent RETURNING id, parent_id
         )
         INSERT INTO vpc_gateways (id, vpc_id) SELECT id, parent_id FROM child RETURNING id",
    )
    .fetch_one(&s.pool)
    .await
    .unwrap()
}

fn gateways_step(gateway: Uuid, step: &str, entry: &str) -> Value {
    json!({"gateways": {"state": step, "vpcs": [
        {"id": gateway, "vpc_id": Uuid::now_v7(), "name": "vpc-1", "from": "old",
         "state": entry, "requested": 1}]},
        "error": "gateways: vpc-1 failed: boom"})
}

#[tokio::test]
async fn retry_and_skip_dispatch_on_the_gateways_step() {
    let s = Server::start().await;
    let (admin, id) = s.sign_in("admin", true).await;
    s.release("1.1.0", true, 1).await;
    let gateway = gateway(&s).await;
    let post = |action: &str, run: Uuid| {
        let path = format!("{RUNS_PATH}/{run}/{action}");
        let admin = admin.clone();
        let app = &s;
        async move { app.request(Method::POST, &path, Some(&admin), None).await }
    };
    let finish = || async {
        sqlx::query("UPDATE update_runs SET finished_at = now() WHERE finished_at IS NULL")
            .execute(&s.pool)
            .await
            .unwrap();
    };

    // A failed gateway is requested again and the run resumes at the gateways step.
    let stopped = s
        .run(id, "stopped", gateways_step(gateway, "stopped", "failed"))
        .await;
    let (status, body) = post("retry", stopped.id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "gateways");
    assert_eq!(body["steps"]["gateways"]["state"], "running");
    assert_eq!(body["steps"]["gateways"]["vpcs"][0]["state"], "rebuilding");
    assert_eq!(body["steps"]["gateways"]["vpcs"][0]["requested"], 1);
    assert!(body["steps"].get("error").is_none());
    let rebuilds: i64 =
        sqlx::query_scalar("SELECT (spec->>'rebuild')::bigint FROM resources WHERE id = $1")
            .bind(gateway)
            .fetch_one(&s.pool)
            .await
            .unwrap();
    assert_eq!(rebuilds, 1);
    // Running again: nothing to retry; skipping ends the run.
    assert_eq!(post("retry", stopped.id).await.0, StatusCode::CONFLICT);
    let (status, body) = post("skip", stopped.id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "done");
    assert_eq!(body["steps"]["gateways"]["state"], "skipped");
    assert!(body["finished_at"].is_string());
    assert_eq!(post("skip", stopped.id).await.0, StatusCode::CONFLICT);
    assert_eq!(post("retry", stopped.id).await.0, StatusCode::CONFLICT);
    finish().await;

    // Skipping a paused gateways step skips the failed gateway.
    let paused = s
        .run(
            id,
            "stopped",
            gateways_step(gateway, "stopped", "timed_out"),
        )
        .await;
    let (status, body) = post("skip", paused.id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "done");
    assert_eq!(body["steps"]["gateways"]["vpcs"][0]["state"], "skipped");
    finish().await;

    // Skipping a run that is still at the gateways step; there is nothing to retry.
    let running = s
        .run(id, "gateways", gateways_step(gateway, "running", "pending"))
        .await;
    assert_eq!(post("retry", running.id).await.0, StatusCode::CONFLICT);
    let (status, body) = post("skip", running.id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "done");
    finish().await;

    // Other states keep their conflict, and a stopped run stays stopped.
    let panel = s
        .run(id, "panel", json!({"panel": {"state": "handed_off"}}))
        .await;
    assert_eq!(post("skip", panel.id).await.0, StatusCode::CONFLICT);
    assert_eq!(post("retry", panel.id).await.0, StatusCode::CONFLICT);
    assert_eq!(
        updates::get_run(&s.pool, panel.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        "panel"
    );
}

#[tokio::test]
async fn stop_finishes_the_run_and_clears_the_offered_host() {
    let s = Server::start().await;
    let (admin, id) = s.sign_in("admin", true).await;
    s.release("1.1.0", true, 1).await;
    let run = s
        .run(id, "agents", json!({"agent_host_id": Uuid::now_v7()}))
        .await;
    let path = format!("{RUNS_PATH}/{}/stop", run.id);
    let (status, body) = s.request(Method::POST, &path, Some(&admin), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "stopped");
    assert!(body["finished_at"].is_string());
    assert_eq!(body["steps"]["error"], "stopped by an administrator");
    assert!(body["steps"].get("agent_host_id").is_none());
    let stored = updates::get_run(&s.pool, run.id).await.unwrap().unwrap();
    assert!(stored.finished_at.is_some() && stored.steps.get("agent_host_id").is_none());

    let (status, _) = s.request(Method::POST, &path, Some(&admin), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = s
        .request(Method::GET, ACTIVE_RUN_PATH, Some(&admin), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let missing = format!("{RUNS_PATH}/{}/stop", Uuid::now_v7());
    let (status, _) = s.request(Method::POST, &missing, Some(&admin), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn mutating_routes_write_audit_entries() {
    let s = Server::start().await;
    let (admin, id) = s.sign_in("admin", true).await;
    s.release("1.1.0", true, 1).await;
    let run = s.run(id, "stopped", stopped_agents()).await;
    for action in ["skip", "stop"] {
        let path = format!("{RUNS_PATH}/{}/{action}", run.id);
        let (status, _) = s.request(Method::POST, &path, Some(&admin), None).await;
        assert_eq!(status, StatusCode::OK, "{action}");
    }
    let rows: Vec<(String, Option<Uuid>, Option<Uuid>, String)> = sqlx::query_as(
        "SELECT action, actor_id, target_id, outcome FROM audit_log \
         WHERE action LIKE 'update.%' ORDER BY id",
    )
    .fetch_all(&s.pool)
    .await
    .unwrap();
    let expected = |action: &str| (action.to_owned(), Some(id), Some(run.id), "ok".to_owned());
    assert_eq!(rows, [expected("update.skip"), expected("update.stop")]);
}

#[tokio::test]
async fn check_now_without_a_reachable_feed_answers_cleanly() {
    let s = Server::start().await;
    let (admin, _) = s.sign_in("admin", true).await;
    let (status, body) = s
        .request(Method::POST, CHECK_PATH, Some(&admin), None)
        .await;
    match status {
        StatusCode::OK => assert!(body.get("latest_release").is_some(), "{body}"),
        StatusCode::BAD_GATEWAY => {
            let message = body["error"].as_str().unwrap();
            assert!(
                !message.contains("http") && message.len() < 100,
                "{message}"
            );
        }
        other => panic!("unexpected status {other}: {body}"),
    }
}
