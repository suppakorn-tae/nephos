//! Router tests for listing and clearing quarantined VMIDs, with a real database per case.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use nephos_store::users::{self, NewUser};
use nephos_store::{Database, TestDatabase};
use pve_client::VmidAbsence;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

use super::{CLEAR_PATH, LIST_PATH, VmidAbsenceProof};
use crate::AppState;
use crate::auth::{LOGIN_PATH, hash};

const PASSWORD: &str = "correct horse battery";
const VMID: i32 = 10_050;

/// What the fake Proxmox proof answers, and how often it was asked.
#[derive(Clone)]
enum Answer {
    Proven,
    Guest,
    Task,
    Unreachable,
}

struct FakeProof {
    answer: Answer,
    asked: Mutex<Vec<u32>>,
}

#[async_trait::async_trait]
impl VmidAbsenceProof for FakeProof {
    async fn prove_absent(&self, vmid: u32) -> pve_client::Result<VmidAbsence> {
        self.asked.lock().unwrap().push(vmid);
        match self.answer {
            Answer::Proven => Ok(VmidAbsence::Proven),
            Answer::Guest => Ok(VmidAbsence::GuestFound),
            Answer::Task => Ok(VmidAbsence::TaskActive {
                node: "node-2".to_owned(),
            }),
            Answer::Unreachable => Err(pve_client::Error::Decode(
                "could not read the qemu list of node `node-2`".to_owned(),
            )),
        }
    }
}

struct Server {
    app: Router,
    pool: PgPool,
    proof: Arc<FakeProof>,
    _database: TestDatabase,
}

impl Server {
    /// `None` when no test Postgres is configured; the case then passes without running.
    async fn start(answer: Answer) -> Option<Self> {
        let db = TestDatabase::new().await.ok()?;
        let database = Database::connect(db.url())
            .await
            .expect("migrated database");
        let pool = database.pool().clone();
        let proof = Arc::new(FakeProof {
            answer,
            asked: Mutex::new(Vec::new()),
        });
        let state = AppState::new(database).with_vmid_absence_proof(proof.clone());
        Some(Self {
            app: crate::router(state),
            pool,
            proof,
            _database: db,
        })
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, header::HeaderMap, Value) {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        let body = if let Some(value) = body {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(value.to_string())
        } else {
            Body::empty()
        };
        let resp = self
            .app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let (parts, body) = resp.into_parts();
        let bytes = to_bytes(body, 1 << 20).await.unwrap();
        (
            parts.status,
            parts.headers,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn sign_in(&self, username: &str, is_admin: bool) -> String {
        users::create(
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
        let (status, headers, _) = self
            .request(
                Method::POST,
                LOGIN_PATH,
                None,
                Some(json!({ "username": username, "password": PASSWORD })),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        headers[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    }

    /// Reserve `vmid` for a gateway and hold it in quarantine.
    async fn quarantine(&self, vmid: i32, gateway: Uuid, age_minutes: i32) {
        sqlx::query("insert into vmids (vmid, purpose) values ($1, 'gateway')")
            .bind(vmid)
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into quarantined_vmids (vmid, gateway_id, reason, quarantined_at) \
             values ($1, $2, 'VMID fate unknown after INTENT_SETTLE', \
                     now() - make_interval(mins => $3))",
        )
        .bind(vmid)
        .bind(gateway)
        .bind(age_minutes)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn clear(&self, cookie: &str, vmid: i32) -> (StatusCode, Value) {
        let path = CLEAR_PATH.replace("{vmid}", &vmid.to_string());
        let (status, _, body) = self.request(Method::POST, &path, Some(cookie), None).await;
        (status, body)
    }

    async fn counts(&self, vmid: i32) -> (i64, i64) {
        sqlx::query_as(
            "select (select count(*) from quarantined_vmids where vmid = $1), \
                    (select count(*) from vmids where vmid = $1)",
        )
        .bind(vmid)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn audit(&self, action: &str) -> Vec<(String, Option<Uuid>, Value)> {
        sqlx::query_as(
            "select outcome, target_id, detail from audit_log where action = $1 order by id",
        )
        .bind(action)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    fn asked(&self) -> Vec<u32> {
        self.proof.asked.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn lists_rows_oldest_first() {
    let Some(server) = Server::start(Answer::Proven).await else {
        return;
    };
    let cookie = server.sign_in("admin", true).await;
    let (status, _, body) = server
        .request(Method::GET, LIST_PATH, Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!([]));

    let (older, newer) = (Uuid::now_v7(), Uuid::now_v7());
    server.quarantine(VMID, newer, 5).await;
    server.quarantine(VMID + 1, older, 60).await;
    let (status, _, body) = server
        .request(Method::GET, LIST_PATH, Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let rows = body.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["vmid"], VMID + 1);
    assert_eq!(rows[0]["gateway_id"], older.to_string());
    assert_eq!(rows[0]["reason"], "VMID fate unknown after INTENT_SETTLE");
    assert!(rows[0]["quarantined_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(rows[1]["vmid"], VMID);
    assert!(server.asked().is_empty(), "listing never reads Proxmox");
}

#[tokio::test]
async fn clears_both_rows_and_audits_when_absence_is_proven() {
    let Some(server) = Server::start(Answer::Proven).await else {
        return;
    };
    let cookie = server.sign_in("admin", true).await;
    let (gateway, other) = (Uuid::now_v7(), Uuid::now_v7());
    server.quarantine(VMID, gateway, 30).await;
    server.quarantine(VMID + 1, other, 30).await;

    let (status, _) = server.clear(&cookie, VMID).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(server.asked(), vec![VMID as u32]);
    assert_eq!(server.counts(VMID).await, (0, 0));
    assert_eq!(server.counts(VMID + 1).await, (1, 1), "other VMIDs stay");

    let audit = server.audit("gateway.vmid.quarantine_clear").await;
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].0, "ok");
    assert_eq!(audit[0].1, Some(gateway));
    assert_eq!(audit[0].2["vmid"], VMID);

    // Retrying finds nothing to clear and never asks Proxmox again.
    let (status, _) = server.clear(&cookie, VMID).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(server.asked().len(), 1);
}

#[tokio::test]
async fn refuses_with_409_and_keeps_rows_when_not_proven() {
    for (answer, reason) in [
        (Answer::Guest, "a guest on the cluster holds VMID 10050"),
        (Answer::Task, "active on node `node-2`"),
        (Answer::Unreachable, "node `node-2`"),
    ] {
        let Some(server) = Server::start(answer).await else {
            return;
        };
        let cookie = server.sign_in("admin", true).await;
        let gateway = Uuid::now_v7();
        server.quarantine(VMID, gateway, 30).await;

        let (status, body) = server.clear(&cookie, VMID).await;
        assert_eq!(status, StatusCode::CONFLICT, "{reason}");
        let message = body["error"].as_str().unwrap();
        assert!(message.contains("not cleared"), "{message}");
        assert!(message.contains(reason), "{message}");
        assert_eq!(server.counts(VMID).await, (1, 1), "{reason}");

        let audit = server.audit("gateway.vmid.quarantine_clear").await;
        assert_eq!(audit.len(), 1, "{reason}");
        assert_eq!(audit[0].0, "denied");
        assert_eq!(audit[0].1, Some(gateway));
    }
}

#[tokio::test]
async fn refuses_without_a_proxmox_connection() {
    let Ok(db) = TestDatabase::new().await else {
        return;
    };
    let database = Database::connect(db.url()).await.unwrap();
    let pool = database.pool().clone();
    // No fake proof, no stored connection: absence cannot be proven.
    let server = Server {
        app: crate::router(AppState::new(database)),
        pool,
        proof: Arc::new(FakeProof {
            answer: Answer::Proven,
            asked: Mutex::new(Vec::new()),
        }),
        _database: db,
    };
    let cookie = server.sign_in("admin", true).await;
    server.quarantine(VMID, Uuid::now_v7(), 30).await;
    let (status, body) = server.clear(&cookie, VMID).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body["error"].as_str().unwrap().contains("no Proxmox"));
    assert_eq!(server.counts(VMID).await, (1, 1));
}

#[tokio::test]
async fn unknown_vmid_is_404_without_reading_proxmox() {
    let Some(server) = Server::start(Answer::Proven).await else {
        return;
    };
    let cookie = server.sign_in("admin", true).await;
    // Reserved but not quarantined: not this route's to release.
    sqlx::query("insert into vmids (vmid, purpose) values ($1, 'gateway')")
        .bind(VMID)
        .execute(&server.pool)
        .await
        .unwrap();
    for vmid in [VMID, 10_999] {
        let (status, _) = server.clear(&cookie, vmid).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    assert!(server.asked().is_empty());
    assert_eq!(server.counts(VMID).await, (0, 1));
}

#[tokio::test]
async fn non_admin_gets_403_and_nothing_changes() {
    let Some(server) = Server::start(Answer::Proven).await else {
        return;
    };
    let cookie = server.sign_in("reader", false).await;
    server.quarantine(VMID, Uuid::now_v7(), 30).await;

    let (status, _, _) = server
        .request(Method::GET, LIST_PATH, Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = server.clear(&cookie, VMID).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(server.asked().is_empty());
    assert_eq!(server.counts(VMID).await, (1, 1));
}

#[tokio::test]
async fn anonymous_gets_401() {
    let Some(server) = Server::start(Answer::Proven).await else {
        return;
    };
    server.quarantine(VMID, Uuid::now_v7(), 30).await;
    let (status, _, _) = server.request(Method::GET, LIST_PATH, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let path = CLEAR_PATH.replace("{vmid}", &VMID.to_string());
    let (status, _, _) = server.request(Method::POST, &path, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(server.counts(VMID).await, (1, 1));
}

#[tokio::test]
async fn keeps_the_quarantine_when_another_record_still_references_the_vmid() {
    let Some(server) = Server::start(Answer::Proven).await else {
        return;
    };
    let cookie = server.sign_in("admin", true).await;
    server.quarantine(VMID, Uuid::now_v7(), 30).await;
    // Pretend another record (a stale gateway slot) still references the reservation.
    sqlx::query("create table pin_vmid (vmid integer references vmids(vmid) on delete restrict)")
        .execute(&server.pool)
        .await
        .unwrap();
    sqlx::query("insert into pin_vmid values ($1)")
        .bind(VMID)
        .execute(&server.pool)
        .await
        .unwrap();

    let (status, body) = server.clear(&cookie, VMID).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body["error"].as_str().unwrap().contains("references"));
    assert_eq!(
        server.counts(VMID).await,
        (1, 1),
        "the transaction rolled back"
    );
}
