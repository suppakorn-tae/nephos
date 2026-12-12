//! Tests for the backup routes: a member backs a Virtual Machine up now
//! (one task, one stored row), the list merges stored and found backups
//! without duplicates, a restore makes one new Virtual Machine at a fresh
//! VMID; non-members and unknown Virtual Machines get 404 without Proxmox
//! being asked, viewers cannot write, and provider failures are sanitized
//! with no half state. They go through the real router, a fresh database
//! and a fake backup provider, and return early when no test PostgreSQL is
//! reachable.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use nephos_store::{
    Database, TestDatabase,
    users::{self, NewSession, NewUser},
};
use pve_client::GuardViolation;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::*;

/// What the fake provider answers with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Outcome {
    /// Proxmox finishes the operation.
    #[default]
    Ok,
    /// The isolation guard refused: the Virtual Machine left the Nephos pool.
    GuardViolation,
    /// Proxmox could not be reached at all (a transport failure).
    Unreachable,
    /// The Proxmox task did not finish in time.
    Timeout,
    /// Proxmox answered 500 with internals that must not leak.
    ProxmoxError,
}

/// Makes project names unique within the process (each test gets its own
/// database, but one test may create several projects).
static PROJECT_SEQ: AtomicU64 = AtomicU64::new(0);

/// A fake backup provider: records every call and answers with the canned
/// outcome, an injected failure, or canned Proxmox files.
#[derive(Default)]
struct FakeBackups {
    calls: Mutex<Vec<String>>,
    outcome: Mutex<Outcome>,
    /// The backup files the fake's Proxmox list finds.
    found: Mutex<Vec<pve_client::BackupEntry>>,
    /// How many backups this provider's `back_up_now` created.
    seq: Mutex<u64>,
}

impl FakeBackups {
    fn recorded(&self) -> Vec<String> {
        self.calls.lock().expect("calls").clone()
    }

    fn set_outcome(&self, outcome: Outcome) {
        *self.outcome.lock().expect("outcome") = outcome;
    }

    fn set_found(&self, found: Vec<pve_client::BackupEntry>) {
        *self.found.lock().expect("found") = found;
    }

    fn record(&self, call: String) {
        self.calls.lock().expect("calls").push(call);
    }

    fn outcome(&self) -> Outcome {
        // The outcome is copied out before any await: the future must be
        // `Send`, and a `MutexGuard` is not.
        *self.outcome.lock().expect("outcome")
    }

    /// The injected failure for the current outcome, `None` when Proxmox
    /// answers.
    async fn failure(&self, vmid: u32) -> Option<nephos_prov_vm::Error> {
        match self.outcome() {
            Outcome::Ok => None,
            Outcome::GuardViolation => Some(nephos_prov_vm::Error::Pve(pve_client::Error::Guard(
                GuardViolation::NotInPool {
                    vmid,
                    pool: "nephos".to_owned(),
                },
            ))),
            Outcome::Timeout => Some(nephos_prov_vm::Error::Pve(pve_client::Error::TaskTimeout {
                upid: "UPID:node-1:0000000A:0000000B:6750A1B3:vzdump:10201:nephos@pve!panel:"
                    .to_owned(),
                secs: 120,
            })),
            Outcome::ProxmoxError => Some(nephos_prov_vm::Error::Pve(pve_client::Error::Api {
                status: 500,
                message: "internal detail: token-secret-xyz".to_owned(),
            })),
            Outcome::Unreachable => {
                let config =
                    pve_client::Config::new("http://127.0.0.1:1", "nephos@pve!test", "test-secret")
                        .expect("config");
                let client = pve_client::PveClient::new(config).expect("client");
                Some(
                    client
                        .list_backups("node-1", "nas-backup")
                        .await
                        .expect_err("dead port")
                        .into(),
                )
            }
        }
    }
}

#[async_trait::async_trait]
impl nephos_prov_vm::VmBackups for FakeBackups {
    async fn back_up_now(
        &self,
        vmid: u32,
        spec: &nephos_prov_vm::BackupNowSpec,
    ) -> nephos_prov_vm::Result<pve_client::BackupEntry> {
        self.record(format!("back_up {vmid} {}", spec.storage));
        if let Some(error) = self.failure(vmid).await {
            return Err(error);
        }
        let seq = {
            let mut seq = self.seq.lock().expect("seq");
            *seq += 1;
            *seq
        };
        Ok(pve_client::BackupEntry {
            volid: format!("nas-backup:backup/vzdump-qemu-{vmid}-2026_01_01-01000{seq}.vma.zst"),
            vmid,
            size: Some(1_000 + seq),
            format: Some("zst".to_owned()),
        })
    }

    async fn list_backups(
        &self,
        vmid: u32,
        storage: &str,
    ) -> nephos_prov_vm::Result<Vec<pve_client::BackupEntry>> {
        self.record(format!("list {vmid} {storage}"));
        if let Some(error) = self.failure(vmid).await {
            return Err(error);
        }
        // The real provider lists only this Virtual Machine's files.
        Ok(self
            .found
            .lock()
            .expect("found")
            .iter()
            .filter(|entry| entry.vmid == vmid)
            .cloned()
            .collect())
    }

    async fn restore_backup(
        &self,
        vmid: u32,
        new_vmid: u32,
        spec: &nephos_prov_vm::RestoreBackupSpec,
    ) -> nephos_prov_vm::Result<()> {
        self.record(format!("restore {vmid} -> {new_vmid} {}", spec.file));
        if let Some(error) = self.failure(vmid).await {
            return Err(error);
        }
        Ok(())
    }
}

struct TestServer {
    state: AppState,
    provider: Arc<FakeBackups>,
    _database: TestDatabase,
}

impl TestServer {
    async fn start() -> Option<Self> {
        let database = TestDatabase::new().await.ok()?;
        let db = Database::connect(database.url()).await.ok()?;
        let provider = Arc::new(FakeBackups::default());
        let state = AppState::new(db).with_vm_backups(provider.clone());
        Some(Self {
            state,
            provider,
            _database: database,
        })
    }

    fn app(&self) -> Router {
        crate::router(self.state.clone())
    }

    fn pool(&self) -> &sqlx::PgPool {
        self.state.db().pool()
    }

    /// A signed-in user and their session token.
    async fn user(&self, username: &str, admin: bool) -> (Uuid, String) {
        let user = users::create(
            self.pool(),
            None,
            &NewUser {
                username: username.to_owned(),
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
        let token = format!("backup-{username}-session");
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

    /// A project with the given members; names are unique per database.
    async fn project(&self, members: &[(Uuid, &str)]) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query("insert into projects (id, name) values ($1, $2)")
            .bind(id)
            .bind(format!(
                "demo-{}",
                PROJECT_SEQ.fetch_add(1, Ordering::Relaxed)
            ))
            .execute(self.pool())
            .await
            .expect("project");
        for (user, role) in members {
            sqlx::query(
                "insert into project_members (project_id, user_id, role) \
                 values ($1, $2, $3::project_role)",
            )
            .bind(id)
            .bind(user)
            .bind(role)
            .execute(self.pool())
            .await
            .expect("member");
        }
        id
    }

    /// A Virtual Machine row (with its VMID allocated in IPAM, as the real
    /// create does); its other references are not the point here.
    async fn vm(&self, project: Uuid, vmid: i32) -> Uuid {
        let id = Uuid::now_v7();
        let mut tx = self.pool().begin().await.expect("tx");
        sqlx::query("set local session_replication_role = replica")
            .execute(&mut *tx)
            .await
            .expect("relax");
        sqlx::query("insert into vmids (vmid, purpose) values ($1, 'vm')")
            .bind(vmid)
            .execute(&mut *tx)
            .await
            .expect("vmid");
        sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, 'vm', $3)")
            .bind(id)
            .bind(project)
            .bind(format!("vm-{vmid}"))
            .execute(&mut *tx)
            .await
            .expect("resource");
        sqlx::query(
            "insert into virtual_machines (id, vmid, subnet_id, image_build_id, vcpu, \
             memory_mib, boot_disk_gib, boot_storage_class_id, mac_address, login_user, \
             power_state, serial_console) \
             values ($1, $2, uuidv7(), uuidv7(), 1, 512, 10, uuidv7(), \
             ('02:00:00:00:00:' || lpad(to_hex($2 % 256), 2, '0'))::macaddr, 'ubuntu', \
             'running'::vm_power_state, true)",
        )
        .bind(id)
        .bind(vmid)
        .execute(&mut *tx)
        .await
        .expect("vm");
        tx.commit().await.expect("commit");
        id
    }

    /// A stored `backups` row for a Virtual Machine, as an earlier backup
    /// (or a sync) would have left it.
    async fn stored_backup(&self, vm: Uuid, project: Uuid, vmid: i32, volid: &str) {
        sqlx::query(
            "insert into backups (vm_id, project_id, vmid, volid, size_bytes, started_at) \
             values ($1, $2, $3, $4, $5, now())",
        )
        .bind(vm)
        .bind(project)
        .bind(vmid)
        .bind(volid)
        .bind(100_i64)
        .execute(self.pool())
        .await
        .expect("stored backup");
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            builder = builder.header(header::COOKIE, format!("__Host-nephos={token}"));
        }
        let request = match body {
            Some(body) => builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).expect("body json")))
                .expect("request"),
            None => builder.body(Body::empty()).expect("request"),
        };
        let response = self.app().oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, body)
    }

    async fn get(&self, path: &str, token: Option<&str>) -> (StatusCode, Value) {
        self.send(Method::GET, path, token, None).await
    }

    async fn post(&self, path: &str, token: Option<&str>, body: Value) -> (StatusCode, Value) {
        self.send(Method::POST, path, token, Some(body)).await
    }

    fn list_path(project: Uuid, vm: Uuid) -> String {
        format!("/api/projects/{project}/vm/{vm}/backups?storage=nas-backup")
    }

    fn backups_path(project: Uuid, vm: Uuid) -> String {
        format!("/api/projects/{project}/vm/{vm}/backups")
    }

    fn restore_path(project: Uuid, vm: Uuid) -> String {
        format!("/api/projects/{project}/vm/{vm}/backups/restore")
    }
}

fn entry(vmid: u32, volid: &str) -> pve_client::BackupEntry {
    pve_client::BackupEntry {
        volid: volid.to_owned(),
        vmid,
        size: Some(200),
        format: Some("zst".to_owned()),
    }
}

#[tokio::test]
async fn back_up_now_queues_one_task_and_stores_one_row() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_201).await;

    let (status, body) = server
        .post(
            &TestServer::backups_path(project, vm),
            Some(&token),
            json!({"storage": "nas-backup", "mode": "snapshot"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["vm"], json!(vm.to_string()));
    assert_eq!(body["vmid"], json!(10201));
    assert_eq!(body["stored"], json!(true));
    let backup_id = body["id"].as_str().expect("id").to_owned();

    // Exactly one Proxmox task and one provider call.
    assert_eq!(server.provider.recorded(), vec!["back_up 10201 nas-backup"]);

    // Exactly one `backups` row, tied to this project and Virtual Machine,
    // with no backup job (a back up now is not a job run).
    let row: (String, Uuid, i32, Option<Uuid>, bool) = sqlx::query_as(
        "select volid, project_id, vmid, backup_job_id, (finished_at is not null) \
         from backups where vm_id = $1",
    )
    .bind(vm)
    .fetch_one(server.pool())
    .await
    .expect("row");
    assert_eq!(row.1, project);
    assert_eq!(row.2, 10201);
    assert_eq!(row.3, None);
    assert!(row.4, "the backup finished: finished_at is set");
    assert_eq!(body["volid"], json!(row.0));

    // The row is readable through the list as well.
    let (status, body) = server
        .get(&TestServer::list_path(project, vm), Some(&token))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let backups = body.as_array().expect("array");
    assert_eq!(backups.len(), 1);
    assert_eq!(backups[0]["id"], json!(backup_id));
}

#[tokio::test]
async fn list_merges_stored_and_found_backups_without_duplicates() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_202).await;

    // Two stored rows: one Proxmox still lists, one it no longer holds.
    let shared = "nas-backup:backup/vzdump-qemu-10202-shared.vma.zst";
    let stored_only = "nas-backup:backup/vzdump-qemu-10202-stored-only.vma.zst";
    server.stored_backup(vm, project, 10_202, shared).await;
    server.stored_backup(vm, project, 10_202, stored_only).await;
    // Proxmox holds the shared file and one it has never seen stored.
    let found_only = "nas-backup:backup/vzdump-qemu-10202-found-only.vma.zst";
    server.provider.set_found(vec![
        entry(10_202, shared),
        entry(10_202, found_only),
        // Another Virtual Machine's file: the provider never returns it.
        entry(10_203, "nas-backup:backup/vzdump-qemu-10203-x.vma.zst"),
    ]);

    let (status, body) = server
        .get(&TestServer::list_path(project, vm), Some(&token))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let backups = body.as_array().expect("array");
    // One record per backup: shared once (not twice), stored-only once,
    // found-only once.
    assert_eq!(backups.len(), 3, "{body}");
    let volids: Vec<&str> = backups
        .iter()
        .map(|b| b["volid"].as_str().expect("volid"))
        .collect();
    let unique: Vec<&&str> = volids.iter().collect();
    let mut deduped = unique.clone();
    deduped.sort();
    deduped.dedup();
    assert_eq!(
        deduped.len(),
        volids.len(),
        "no duplicate volids: {volids:?}"
    );
    assert!(volids.contains(&shared));
    assert!(volids.contains(&stored_only));
    assert!(volids.contains(&found_only));

    // The stored records carry their row id; the found-only one does not.
    let shared_record = backups
        .iter()
        .find(|b| b["volid"] == json!(shared))
        .expect("shared record");
    assert_eq!(shared_record["stored"], json!(true));
    assert!(shared_record["id"].as_str().is_some());
    let found_record = backups
        .iter()
        .find(|b| b["volid"] == json!(found_only))
        .expect("found record");
    assert_eq!(found_record["stored"], json!(false));
    assert!(found_record["id"].is_null());
}

#[tokio::test]
async fn restore_makes_one_new_vm_at_a_fresh_vmid() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_203).await;
    // Another Virtual Machine of the project: the fresh VMID must not be it.
    let other = server.vm(project, 10_204).await;
    let volid = "nas-backup:backup/vzdump-qemu-10203-2026_01_01-010000.vma.zst";
    server.stored_backup(vm, project, 10_203, volid).await;

    let (status, body) = server
        .post(
            &TestServer::restore_path(project, vm),
            Some(&token),
            json!({"volid": volid}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["vm"], json!(vm.to_string()));
    assert_eq!(body["volid"], json!(volid));
    let new_vmid = body["new_vmid"].as_u64().expect("new_vmid");
    assert_ne!(new_vmid, 10_203, "the restore needs a fresh VMID");
    assert_ne!(new_vmid, 10_204, "the restore needs a fresh VMID");

    // Exactly one restore call, at the fresh VMID, of this backup.
    let recorded = server.provider.recorded();
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(
        recorded[0],
        format!("restore 10203 -> {new_vmid} backup/vzdump-qemu-10203-2026_01_01-010000.vma.zst")
    );

    // The fresh VMID is allocated in IPAM (purpose `vm`), so it is not handed
    // out again while the restore owns it.
    let purpose: Option<String> =
        sqlx::query_scalar("select purpose::text from vmids where vmid = $1")
            .bind(new_vmid as i32)
            .fetch_optional(server.pool())
            .await
            .expect("vmid row");
    assert_eq!(purpose.as_deref(), Some("vm"));

    // The original is untouched: same VMID, no new Virtual Machine row, no
    // new backup row.
    let vmid: i32 = sqlx::query_scalar("select vmid from virtual_machines where id = $1")
        .bind(vm)
        .fetch_one(server.pool())
        .await
        .expect("vm row");
    assert_eq!(vmid, 10_203);
    let _ = other;
    let vms: i64 = sqlx::query_scalar("select count(*) from virtual_machines")
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(
        vms, 2,
        "no new virtual_machines row: the restore is a Proxmox VM"
    );
    let rows: i64 = sqlx::query_scalar("select count(*) from backups where vm_id = $1")
        .bind(vm)
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn a_non_member_gets_404_and_proxmox_is_not_asked() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let (_outsider, outsider_token) = server.user("outsider", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_205).await;

    let (status, _) = server
        .post(
            &TestServer::backups_path(project, vm),
            Some(&outsider_token),
            json!({"storage": "nas-backup"}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = server
        .get(&TestServer::list_path(project, vm), Some(&outsider_token))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = server
        .post(
            &TestServer::restore_path(project, vm),
            Some(&outsider_token),
            json!({"volid": "nas-backup:backup/vzdump-qemu-10205-x.vma.zst"}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A member of one project asking for another project's Virtual Machine
    // gets the same 404.
    let other = server.project(&[(member, "member")]).await;
    let (status, _) = server
        .get(&TestServer::list_path(other, vm), Some(&token))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Zero provider calls on any 404 (ACC-01).
    assert!(server.provider.recorded().is_empty());
}

#[tokio::test]
async fn viewers_can_list_but_not_back_up_or_restore() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, member_token) = server.user("member", false).await;
    let (viewer, viewer_token) = server.user("viewer", false).await;
    let project = server
        .project(&[(member, "member"), (viewer, "viewer")])
        .await;
    let vm = server.vm(project, 10_206).await;

    // A viewer may read the list.
    let (status, _) = server
        .get(&TestServer::list_path(project, vm), Some(&viewer_token))
        .await;
    assert_eq!(status, StatusCode::OK);
    // A viewer may not write.
    let (status, _) = server
        .post(
            &TestServer::backups_path(project, vm),
            Some(&viewer_token),
            json!({"storage": "nas-backup"}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = server
        .post(
            &TestServer::restore_path(project, vm),
            Some(&viewer_token),
            json!({"volid": "nas-backup:backup/vzdump-qemu-10206-x.vma.zst"}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Only the viewer's list reached the provider.
    assert_eq!(server.provider.recorded(), vec!["list 10206 nas-backup"]);
    let _ = member_token;
}

#[tokio::test]
async fn an_invalid_storage_or_volid_is_refused_before_proxmox() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_207).await;

    // A missing storage query on the list.
    let (status, _) = server
        .get(
            &format!("/api/projects/{project}/vm/{vm}/backups"),
            Some(&token),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // An invalid storage on the back up now.
    let (status, _) = server
        .post(
            &TestServer::backups_path(project, vm),
            Some(&token),
            json!({"storage": "bad storage!"}),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // An invalid mode.
    let (status, _) = server
        .post(
            &TestServer::backups_path(project, vm),
            Some(&token),
            json!({"storage": "nas-backup", "mode": "teleport"}),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // A backup of another Virtual Machine, and a malformed volid.
    for volid in [
        "nas-backup:backup/vzdump-qemu-99999-x.vma.zst",
        "not-a-volid",
    ] {
        let (status, _) = server
            .post(
                &TestServer::restore_path(project, vm),
                Some(&token),
                json!({"volid": volid}),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{volid}");
    }
    // Zero provider calls: every refusal happened before Proxmox.
    assert!(server.provider.recorded().is_empty());
}

#[tokio::test]
async fn a_proxmox_failure_is_sanitized_and_leaves_no_half_state() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_208).await;
    server.provider.set_outcome(Outcome::ProxmoxError);

    // The failed back up now is a sanitized 502 with no row behind it.
    let (status, body) = server
        .post(
            &TestServer::backups_path(project, vm),
            Some(&token),
            json!({"storage": "nas-backup"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(!body.to_string().contains("token-secret-xyz"), "{body}");
    let rows: i64 = sqlx::query_scalar("select count(*) from backups where vm_id = $1")
        .bind(vm)
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(rows, 0, "a failed backup records nothing");

    // The failed restore is a sanitized 502 too.
    let (status, body) = server
        .post(
            &TestServer::restore_path(project, vm),
            Some(&token),
            json!({"volid": "nas-backup:backup/vzdump-qemu-10208-x.vma.zst"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(!body.to_string().contains("token-secret-xyz"), "{body}");

    // With Proxmox working again, the back up now is clean (a retry).
    server.provider.set_outcome(Outcome::Ok);
    let (status, _) = server
        .post(
            &TestServer::backups_path(project, vm),
            Some(&token),
            json!({"storage": "nas-backup"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn guard_refusals_are_404_unreachable_is_503_and_timeout_is_504() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member", false).await;
    let project = server.project(&[(member, "member")]).await;
    let vm = server.vm(project, 10_209).await;
    let path = TestServer::backups_path(project, vm);

    // The guard refused: the Virtual Machine left the Nephos pool (ISO-01/02).
    server.provider.set_outcome(Outcome::GuardViolation);
    let (status, _) = server
        .post(&path, Some(&token), json!({"storage": "nas-backup"}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Proxmox could not be reached at all.
    server.provider.set_outcome(Outcome::Unreachable);
    let (status, _) = server
        .post(&path, Some(&token), json!({"storage": "nas-backup"}))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    // The task is still running on Proxmox.
    server.provider.set_outcome(Outcome::Timeout);
    let (status, body) = server
        .post(&path, Some(&token), json!({"storage": "nas-backup"}))
        .await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
    // The timed-out backup left no row behind.
    let rows: i64 = sqlx::query_scalar("select count(*) from backups where vm_id = $1")
        .bind(vm)
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(rows, 0);
}
