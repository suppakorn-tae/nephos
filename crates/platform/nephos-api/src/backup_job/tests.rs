//! Tests for the pool backup job routes: only administrators reach them; a
//! first view shows the defaults (weekly, keep two); an edit applies to
//! Proxmox exactly once and keeps a single stored job; an invalid schedule
//! or retention is refused before any call. They go through the real router
//! and a fresh database, and return early when no test PostgreSQL is
//! reachable.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use nephos_store::{
    Database, TestDatabase,
    users::{self, NewSession, NewUser},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use tower::ServiceExt as _;

use super::*;

/// What the fake Proxmox answers with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Outcome {
    /// Proxmox has the pool job: reads return it, updates replace it.
    #[default]
    Ok,
    /// Proxmox does not have the pool job yet.
    NoJob,
    /// Reading the job fails with an API error whose text must not leak.
    ReadFails,
    /// Updating the job fails with an API error whose text must not leak.
    UpdateFails,
    /// Proxmox could not be reached at all (a transport failure).
    Unreachable,
}

/// A real client pointed at a loopback port nothing listens on: its calls
/// fail at the connection level, which is how "Proxmox unreachable" reaches
/// the route (the client's own `reqwest::Error` cannot be built by hand).
fn unreachable_client() -> pve_client::PveClient {
    let config = pve_client::Config::new("http://127.0.0.1:1", "nephos@pve!test", "test-secret")
        .expect("config");
    pve_client::PveClient::new(config).expect("client")
}

/// The pool job Proxmox is canned with: the default weekly job on the
/// Nephos pool.
fn canned_job() -> pve_client::BackupJob {
    pve_client::BackupJob {
        id: "nephos-weekly".to_owned(),
        pool: Some(pve_client::DEFAULT_POOL.to_owned()),
        storage: Some("backup-nfs".to_owned()),
        schedule: Some(DEFAULT_SCHEDULE.to_owned()),
        retention: Some("2".to_owned()),
        enabled: true,
        comment: Some("weekly Nephos pool backup".to_owned()),
    }
}

/// A fake backup job source: records every call and keeps the jobs it was
/// given. An update replaces the job with the same id (Proxmox's replace
/// semantics), so the job count shows whether an edit duplicated anything.
#[derive(Default)]
struct FakeSource {
    calls: Mutex<Vec<String>>,
    jobs: Mutex<Vec<pve_client::BackupJob>>,
    outcome: Mutex<Outcome>,
}

impl FakeSource {
    /// A fake that starts with the canned pool job.
    fn with_canned_job() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            jobs: Mutex::new(vec![canned_job()]),
            outcome: Mutex::new(Outcome::default()),
        }
    }

    fn recorded(&self) -> Vec<String> {
        self.calls.lock().expect("calls").clone()
    }

    fn jobs(&self) -> Vec<pve_client::BackupJob> {
        self.jobs.lock().expect("jobs").clone()
    }

    fn set_outcome(&self, outcome: Outcome) {
        *self.outcome.lock().expect("outcome") = outcome;
    }

    fn record(&self, call: &str) {
        self.calls.lock().expect("calls").push(call.to_owned());
    }

    /// The canned failure whose text must never reach a client.
    fn leaking_error() -> pve_client::Error {
        pve_client::Error::Api {
            status: 500,
            message: "internal detail: token-secret-xyz".to_owned(),
        }
    }
}

#[async_trait::async_trait]
impl BackupJobSource for FakeSource {
    async fn backup_job(&self) -> pve_client::Result<Option<pve_client::BackupJob>> {
        self.record("read");
        // The outcome is copied out before any await: the future must be
        // `Send`, and a `MutexGuard` is not.
        let outcome = *self.outcome.lock().expect("outcome");
        match outcome {
            Outcome::Ok => Ok(self.jobs.lock().expect("jobs").first().cloned()),
            Outcome::NoJob => Ok(None),
            Outcome::ReadFails => Err(Self::leaking_error()),
            Outcome::UpdateFails => Ok(self.jobs.lock().expect("jobs").first().cloned()),
            Outcome::Unreachable => Err(unreachable_client()
                .backup_job()
                .await
                .expect_err("dead port")),
        }
    }

    async fn update_backup_job(&self, job: &pve_client::BackupJob) -> pve_client::Result<()> {
        self.record("update");
        let outcome = *self.outcome.lock().expect("outcome");
        if outcome == Outcome::UpdateFails {
            return Err(Self::leaking_error());
        }
        if outcome == Outcome::Unreachable {
            return Err(unreachable_client()
                .update_backup_job(job)
                .await
                .expect_err("dead port"));
        }
        // Proxmox replaces the job with the same values: an edit twice is
        // the same result, never a second job.
        let mut jobs = self.jobs.lock().expect("jobs");
        match jobs.iter().position(|existing| existing.id == job.id) {
            Some(index) => jobs[index] = job.clone(),
            None => jobs.push(job.clone()),
        }
        Ok(())
    }
}

/// Makes usernames unique within the process (one test may create several).
static USER_SEQ: AtomicU64 = AtomicU64::new(0);

struct TestServer {
    state: AppState,
    source: Arc<FakeSource>,
    _database: TestDatabase,
}

impl TestServer {
    async fn start() -> Option<Self> {
        let database = TestDatabase::new().await.ok()?;
        let db = Database::connect(database.url()).await.ok()?;
        let source = Arc::new(FakeSource::with_canned_job());
        let state = AppState::new(db).with_backup_job_source(source.clone());
        Some(Self {
            state,
            source,
            _database: database,
        })
    }

    fn app(&self) -> Router {
        crate::router(self.state.clone())
    }

    fn pool(&self) -> &sqlx::PgPool {
        self.state.db().pool()
    }

    /// A signed-in user and their session token, created directly.
    async fn user(&self, admin: bool) -> (uuid::Uuid, String) {
        let username = format!("admin{}", USER_SEQ.fetch_add(1, Ordering::Relaxed));
        let user = users::create(
            self.pool(),
            None,
            &NewUser {
                username: username.clone(),
                first_name: "Test".to_owned(),
                last_name: "Person".to_owned(),
                email: None,
                is_admin: admin,
                password_hash: None,
                must_change: false,
            },
        )
        .await
        .expect("user");
        let token = format!("backup-job-{username}-session");
        users::create_session(
            self.pool(),
            &NewSession {
                token_hash: &Sha256::digest(token.as_bytes()),
                user_id: user.id,
                source_ip: None,
                user_agent: None,
                expires_at: OffsetDateTime::now_utc() + Duration::hours(1),
            },
            "password",
            None,
        )
        .await
        .expect("session");
        (user.id, token)
    }

    /// The stored pool job rows: schedule, keep-last, storage, enabled and
    /// the Proxmox job id.
    async fn stored_rows(&self) -> Vec<(String, i16, String, bool, Option<String>)> {
        sqlx::query_as(
            "select schedule, keep_last, target_storage, enabled, pve_job_id \
             from backup_jobs where scope = 'pool' and vm_id is null \
             order by id",
        )
        .fetch_all(self.pool())
        .await
        .expect("rows")
    }

    async fn send(
        &self,
        method: axum::http::Method,
        token: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(BACKUP_JOB_PATH)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = token {
            builder = builder.header(header::COOKIE, format!("__Host-nephos={token}"));
        }
        let response = self
            .app()
            .oneshot(builder.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, body)
    }

    async fn get(&self, token: Option<&str>) -> (StatusCode, Value) {
        self.send(axum::http::Method::GET, token, Value::Null).await
    }

    async fn put(&self, token: Option<&str>, body: Value) -> (StatusCode, Value) {
        self.send(axum::http::Method::PUT, token, body).await
    }

    /// An edit request with the given schedule and retention.
    fn edit(schedule: &str, retention: i64) -> Value {
        json!({"schedule": schedule, "retention": retention, "storage": "backup-nfs", "enabled": true})
    }
}

#[tokio::test]
async fn only_administrators_reach_the_routes() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, admin_token) = server.user(true).await;
    let (_, member_token) = server.user(false).await;

    // No session: 401 on both routes.
    let (status, _) = server.get(None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = server.put(None, TestServer::edit("0 1 * * 1", 2)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // A non-administrator: 403 on both routes, and Proxmox is never asked —
    // the check runs before any Proxmox call.
    let (status, body) = server.get(Some(&member_token)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = server
        .put(Some(&member_token), TestServer::edit("0 1 * * 1", 2))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(server.source.recorded().is_empty());

    // An administrator gets through.
    let (status, _) = server.get(Some(&admin_token)).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_first_view_shows_the_defaults() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = server.user(true).await;

    // No job is stored: the view shows the defaults — weekly, keep two.
    let (status, body) = server.get(Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["schedule"], json!(DEFAULT_SCHEDULE));
    assert_eq!(body["retention"], json!(2));
    assert_eq!(body["enabled"], json!(true));
    assert_eq!(body["pve_job_id"], Value::Null);
    assert_eq!(body["is_default"], json!(true));
    // The view is the stored state; Proxmox is not asked on a view.
    assert!(server.source.recorded().is_empty());
    assert!(server.stored_rows().await.is_empty());
}

#[tokio::test]
async fn an_edit_applies_once_and_keeps_a_single_job() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = server.user(true).await;

    // The first edit: one read, one update; Proxmox keeps a single job with
    // the new values, and the desired state is stored.
    let (status, body) = server
        .put(Some(&token), TestServer::edit("30 2 * * 0", 3))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["schedule"], json!("30 2 * * 0"));
    assert_eq!(body["retention"], json!(3));
    assert_eq!(body["pve_job_id"], json!("nephos-weekly"));
    assert_eq!(body["is_default"], json!(false));
    assert_eq!(server.source.recorded(), ["read", "update"]);
    let jobs = server.source.jobs();
    assert_eq!(jobs.len(), 1, "an edit must not duplicate the job");
    assert_eq!(jobs[0].schedule.as_deref(), Some("30 2 * * 0"));
    assert_eq!(jobs[0].retention.as_deref(), Some("3"));
    let rows = server.stored_rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0],
        (
            "30 2 * * 0".to_owned(),
            3,
            "backup-nfs".to_owned(),
            true,
            Some("nephos-weekly".to_owned())
        )
    );

    // A second edit replaces, never adds: still one job and one row, with
    // the newest values (safe to run twice, ARC-03).
    let (status, _) = server
        .put(Some(&token), TestServer::edit("0 3 * * 6", 5))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        server.source.recorded(),
        ["read", "update", "read", "update"]
    );
    let jobs = server.source.jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].schedule.as_deref(), Some("0 3 * * 6"));
    assert_eq!(jobs[0].retention.as_deref(), Some("5"));
    let rows = server.stored_rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "0 3 * * 6");
    assert_eq!(rows[0].1, 5);

    // The view now shows the stored job, not the defaults.
    let (status, body) = server.get(Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["schedule"], json!("0 3 * * 6"));
    assert_eq!(body["retention"], json!(5));
    assert_eq!(body["storage"], json!("backup-nfs"));
    assert_eq!(body["pve_job_id"], json!("nephos-weekly"));
    assert_eq!(body["is_default"], json!(false));
}

#[tokio::test]
async fn an_invalid_schedule_is_refused_before_any_call() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = server.user(true).await;

    for schedule in ["every monday", "0 1 * *", "60 1 * * 1", "@weekly", ""] {
        let (status, body) = server
            .put(Some(&token), TestServer::edit(schedule, 2))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{schedule}: {body}");
    }
    // A retention below one is refused too.
    let (status, body) = server
        .put(Some(&token), TestServer::edit("0 1 * * 1", 0))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Nothing reached Proxmox and nothing was stored.
    assert!(server.source.recorded().is_empty());
    assert!(server.stored_rows().await.is_empty());
}

#[tokio::test]
async fn an_edit_is_refused_when_proxmox_has_no_job_yet() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = server.user(true).await;
    server.source.set_outcome(Outcome::NoJob);

    let (status, body) = server
        .put(Some(&token), TestServer::edit("0 1 * * 1", 2))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    // Only the read happened; nothing was written or stored.
    assert_eq!(server.source.recorded(), ["read"]);
    assert!(server.stored_rows().await.is_empty());
}

#[tokio::test]
async fn proxmox_failures_are_sanitized() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (_, token) = server.user(true).await;

    // A failing read is a sanitized 502.
    server.source.set_outcome(Outcome::ReadFails);
    let (status, body) = server
        .put(Some(&token), TestServer::edit("0 1 * * 1", 2))
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(!body.to_string().contains("token-secret-xyz"));

    // A failing update is a sanitized 502 and stores nothing.
    server.source.set_outcome(Outcome::UpdateFails);
    let (status, body) = server
        .put(Some(&token), TestServer::edit("0 1 * * 1", 2))
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(!body.to_string().contains("token-secret-xyz"));
    assert!(server.stored_rows().await.is_empty());

    // An unreachable Proxmox is a 503.
    server.source.set_outcome(Outcome::Unreachable);
    let (status, body) = server
        .put(Some(&token), TestServer::edit("0 1 * * 1", 2))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
}
