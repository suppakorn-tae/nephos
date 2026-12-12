//! Tests for the uncovered-volumes warning (STO-08): a project's block
//! volumes that are not attached to a Virtual Machine are listed as
//! uncovered, attached ones are not; the list is the requesting project's
//! own, a non-member gets the same 404 as the other backup routes, and the
//! route is read-only — it answers without a backup source, so Proxmox is
//! never asked. They go through the real router and a fresh database, and
//! return early when no test PostgreSQL is reachable.

use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use nephos_store::{
    Database, TestDatabase,
    users::{self, NewSession, NewUser},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::*;

/// Makes project names unique within the process (each test gets its own
/// database, but one test may create several projects).
static PROJECT_SEQ: AtomicU64 = AtomicU64::new(0);
/// Makes storage class names unique within the process.
static CLASS_SEQ: AtomicU64 = AtomicU64::new(0);
/// Makes the test Virtual Machines' VMIDs and MACs unique within the
/// process (each test's VMIDs stay within 100..999999999).
static VM_SEQ: AtomicU64 = AtomicU64::new(0);

struct TestServer {
    state: AppState,
    _database: TestDatabase,
}

impl TestServer {
    async fn start() -> Option<Self> {
        let database = TestDatabase::new().await.ok()?;
        let db = Database::connect(database.url()).await.ok()?;
        // No backup source is installed on purpose: the warning is a
        // database read, so it must answer without ever reaching Proxmox.
        let state = AppState::new(db);
        Some(Self {
            state,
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
    async fn user(&self, username: &str) -> (Uuid, String) {
        let user = users::create(
            self.pool(),
            None,
            &NewUser {
                username: username.to_owned(),
                first_name: "Test".to_owned(),
                last_name: "Person".to_owned(),
                email: None,
                is_admin: false,
                password_hash: None,
                must_change: false,
            },
        )
        .await
        .expect("user");
        let token = format!("uncovered-{username}-session");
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

    /// A storage class for the volumes to sit in.
    async fn storage_class(&self) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query("insert into storage_classes (id, name) values ($1, $2)")
            .bind(id)
            .bind(format!(
                "class-{}",
                CLASS_SEQ.fetch_add(1, Ordering::Relaxed)
            ))
            .execute(self.pool())
            .await
            .expect("storage class");
        id
    }

    /// A Virtual Machine row (with its VMID allocated, as the real create
    /// does); its other references are not the point here.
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

    /// The next unique VMID for a test Virtual Machine.
    fn next_vmid() -> i32 {
        10_300 + VM_SEQ.fetch_add(1, Ordering::Relaxed) as i32
    }

    /// A block volume resource of the project. `attach` sets the observed
    /// attachment — `Some((vm, slot))` attaches the volume to that Virtual
    /// Machine (it is then inside its disks, so a `vzdump` covers it),
    /// `None` leaves it unattached (no backup covers it).
    async fn volume(
        &self,
        project: Uuid,
        name: &str,
        class: Uuid,
        size_gib: i32,
        attach: Option<(Uuid, i16)>,
        desired_vm: Option<Uuid>,
    ) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "insert into resources (id, project_id, kind, name) values ($1, $2, 'volume', $3)",
        )
        .bind(id)
        .bind(project)
        .bind(name)
        .execute(self.pool())
        .await
        .expect("resource");
        let (vm_id, scsi_slot): (Option<Uuid>, Option<i16>) = attach
            .map(|(vm, slot)| (Some(vm), Some(slot)))
            .unwrap_or((None, None));
        sqlx::query(
            "insert into volumes (id, size_gib, storage_class_id, serial, vm_id, scsi_slot, \
             desired_vm_id) \
             values ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(id)
        .bind(size_gib)
        .bind(class)
        .bind(format!("nephos-vol-{id}"))
        .bind(vm_id)
        .bind(scsi_slot)
        .bind(desired_vm)
        .execute(self.pool())
        .await
        .expect("volume");
        id
    }

    /// Marks a resource's deletion as requested (its volumes then stop
    /// being warned about).
    async fn mark_deleting(&self, resource: Uuid) {
        sqlx::query("update resources set deleting_at = now() where id = $1")
            .bind(resource)
            .execute(self.pool())
            .await
            .expect("deleting");
    }

    async fn get(&self, path: &str, token: Option<&str>) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(Method::GET).uri(path);
        if let Some(token) = token {
            builder = builder.header(header::COOKIE, format!("__Host-nephos={token}"));
        }
        let request = builder.body(Body::empty()).expect("request");
        let response = self.app().oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, body)
    }

    fn uncovered_path(project: Uuid) -> String {
        format!("/api/projects/{project}/backups/uncovered-volumes")
    }
}

#[tokio::test]
async fn unattached_volumes_are_listed_attached_ones_are_not() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member").await;
    let project = server.project(&[(member, "member")]).await;
    let class = server.storage_class().await;
    let vm = server.vm(project, TestServer::next_vmid()).await;

    // Two unattached volumes and one attached to the Virtual Machine.
    let loose_one = server
        .volume(project, "data-disk-1", class, 10, None, None)
        .await;
    let loose_two = server
        .volume(project, "data-disk-2", class, 20, None, None)
        .await;
    let attached = server
        .volume(project, "data-disk-3", class, 30, Some((vm, 1)), None)
        .await;

    let (status, body) = server
        .get(&TestServer::uncovered_path(project), Some(&token))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let volumes = body.as_array().expect("array");
    // Exactly the two unattached volumes: the attached one is inside the
    // Virtual Machine's disks, so vzdump covers it.
    assert_eq!(volumes.len(), 2, "{body}");
    let ids: Vec<&str> = volumes
        .iter()
        .map(|v| v["id"].as_str().expect("id"))
        .collect();
    assert!(ids.contains(&loose_one.to_string().as_str()), "{body}");
    assert!(ids.contains(&loose_two.to_string().as_str()), "{body}");
    assert!(
        !ids.contains(&attached.to_string().as_str()),
        "the attached volume is covered by its Virtual Machine's backups: {body}"
    );
    // The view carries what the warning needs to say.
    let first = volumes
        .iter()
        .find(|v| v["id"] == json!(loose_one))
        .expect("loose one");
    assert_eq!(first["name"], json!("data-disk-1"));
    assert_eq!(first["size_gib"], json!(10));

    // A project without volumes answers an empty list.
    let empty = server.project(&[(member, "member")]).await;
    let (status, body) = server
        .get(&TestServer::uncovered_path(empty), Some(&token))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().expect("array").len(), 0, "{body}");
}

#[tokio::test]
async fn a_requested_but_unobserved_attachment_is_still_uncovered() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member").await;
    let project = server.project(&[(member, "member")]).await;
    let class = server.storage_class().await;
    let vm = server.vm(project, TestServer::next_vmid()).await;

    // The attachment is requested (desired_vm_id) but not observed yet
    // (vm_id is null): until it lands, no vzdump covers the volume.
    let pending = server
        .volume(project, "data-disk-1", class, 10, None, Some(vm))
        .await;

    let (status, body) = server
        .get(&TestServer::uncovered_path(project), Some(&token))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let volumes = body.as_array().expect("array");
    assert_eq!(volumes.len(), 1, "{body}");
    assert_eq!(volumes[0]["id"], json!(pending.to_string()));
}

#[tokio::test]
async fn a_volumes_being_deleted_is_not_warned_about() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member").await;
    let project = server.project(&[(member, "member")]).await;
    let class = server.storage_class().await;
    let going = server
        .volume(project, "data-disk-1", class, 10, None, None)
        .await;
    let staying = server
        .volume(project, "data-disk-2", class, 10, None, None)
        .await;
    server.mark_deleting(going).await;

    let (status, body) = server
        .get(&TestServer::uncovered_path(project), Some(&token))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let volumes = body.as_array().expect("array");
    assert_eq!(volumes.len(), 1, "{body}");
    assert_eq!(volumes[0]["id"], json!(staying.to_string()));
}

#[tokio::test]
async fn the_warning_shows_only_the_requesting_projects_volumes() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, token) = server.user("member").await;
    let project = server.project(&[(member, "member")]).await;
    let other = server.project(&[]).await;
    let class = server.storage_class().await;
    let mine = server
        .volume(project, "data-disk-1", class, 10, None, None)
        .await;
    // Another project's unattached volume: never in this list.
    let theirs = server
        .volume(other, "data-disk-9", class, 10, None, None)
        .await;

    let (status, body) = server
        .get(&TestServer::uncovered_path(project), Some(&token))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let volumes = body.as_array().expect("array");
    assert_eq!(volumes.len(), 1, "{body}");
    assert_eq!(volumes[0]["id"], json!(mine.to_string()));
    assert!(
        !body.to_string().contains(theirs.to_string().as_str()),
        "another project's volume leaks: {body}"
    );
}

#[tokio::test]
async fn a_non_member_gets_404_before_anything() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, _token) = server.user("member").await;
    let (_outsider, outsider_token) = server.user("outsider").await;
    let project = server.project(&[(member, "member")]).await;
    let class = server.storage_class().await;
    server
        .volume(project, "data-disk-1", class, 10, None, None)
        .await;

    // A signed-in non-member: the same 404 the other backup routes use.
    let (status, body) = server
        .get(&TestServer::uncovered_path(project), Some(&outsider_token))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // Not signed in at all.
    let (status, _) = server.get(&TestServer::uncovered_path(project), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // A member of one project asking for another project's warning.
    let other = server.project(&[]).await;
    let (status, _) = server
        .get(&TestServer::uncovered_path(other), Some(&outsider_token))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn viewers_can_read_the_warning_without_a_backup_source() {
    let Some(server) = TestServer::start().await else {
        return;
    };
    let (member, _member_token) = server.user("member").await;
    let (viewer, viewer_token) = server.user("viewer").await;
    let project = server
        .project(&[(member, "member"), (viewer, "viewer")])
        .await;
    let class = server.storage_class().await;
    server
        .volume(project, "data-disk-1", class, 10, None, None)
        .await;

    // The warning is read-only: no backup source is installed on this
    // server (a route that reached Proxmox would answer 503), yet the list
    // answers for a viewer too.
    let (status, body) = server
        .get(&TestServer::uncovered_path(project), Some(&viewer_token))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().expect("array").len(), 1, "{body}");
}
