//! Gateway provider tests with per-test PostgreSQL databases and scripted Proxmox calls.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use nephos_core::ids::{ProjectId, ResourceId};
use nephos_core::kinds::Kind;
use nephos_core::provider::{Outcome, Provider};
use nephos_core::resource::Resource;
use nephos_engine::operations::{Registry, adapter::TypedProvider};
use nephos_engine::queue::{NewJob, Queue};
use nephos_engine::reconcile::{ReconcileOutcome, Reconciler};
use nephos_ipam::DEFAULT_VMID_MIN;
use nephos_store::{Database, TestDatabase};
use pve_client::{Lxc, LxcCreate, LxcNet, TaskStatus, Upid, VmStatus, VmidOccupancy};
use sqlx::types::Json;
use time::OffsetDateTime;

use super::*;

mod create;
mod deletion;
mod follow;
mod lifecycle;
mod power;
mod rebuild;
mod sizing;
mod stale;
mod template;

const VOLID: &str = "local:vztmpl/debian-13-standard_13.1-2_amd64.tar.zst";
/// A newer appliance than [`VOLID`].
const NEWER_VOLID: &str = "local:vztmpl/debian-13-standard_13.2-1_amd64.tar.zst";

/// Capacity counts one core per gateway; it must match what we create.
#[test]
fn gateway_cores_match_the_store() {
    assert_eq!(i64::from(CORES), nephos_store::gateways::GATEWAY_VCPU);
}

#[derive(Debug)]
enum Call {
    Ensure(&'static str, bool),
    /// The newest appliance is [`NEWER_VOLID`], already downloaded.
    EnsureNewer(&'static str),
    EnsureError(&'static str, u16, &'static str),
    EnsureDuringDelete(PgPool, uuid::Uuid),
    Poll(&'static str, Option<&'static str>),
    PollError(&'static str, u16, &'static str),
    /// `find_lxc`: the node the container is on.
    Find(Option<&'static str>),
    FindVmid(u32, Option<&'static str>),
    FindVmidError(u32, u16),
    Occupancy(u32, VmidOccupancy),
    OccupancyError(u32),
    /// `find_lxc` while a delete commits the gateway's marker.
    FindDuringDelete(PgPool, uuid::Uuid, Option<&'static str>),
    /// `lxc_status` after the container went away: the guard refuses it.
    Gone,
    StateError(u16),
    /// `lxc_status`: power status and lock.
    State(&'static str, Option<&'static str>),
    /// `create_lxc` on this node; starts a `vzcreate` task.
    Create(&'static str),
    CreateRefused,
    CreatePreflightUnavailable,
    CreateAlreadyExists(&'static str),
    CreateResponseLost,
    CreateCrashBeforePost,
    /// `start_lxc`, `stop_lxc`, `delete_lxc`: whether a task starts.
    Start(bool),
    Stop(bool),
    /// A start or stop preflight finds the container on this other node: the
    /// pinned client refuses before any POST.
    PowerMoved(&'static str),
    StopPreflightError(u16),
    Destroy(bool),
    DestroyVmid(u32),
    DestroyVmidOn(u32, &'static str),
    DestroyError(u16, &'static str),
    DestroyUnreadable,
    DestroyPreflightUnavailable,
    DestroyRefused,
    /// A container task wait: task type and exit status (`None`: running).
    Task(&'static str, Option<&'static str>),
    TaskOn(&'static str, &'static str, Option<&'static str>),
    /// A container task wait that fails with an API error.
    TaskError(&'static str, u16, &'static str),
    /// `set_lxc_nets`: whether Proxmox changed a leg. The legs are recorded.
    SetNets(bool),
}

struct FakePve {
    calls: Mutex<VecDeque<Call>>,
    created: Mutex<Vec<LxcCreate>>,
    /// The legs of every `set_lxc_nets` call.
    nets: Mutex<Vec<Vec<LxcNet>>>,
    /// Every pinned power request that passed the node check: action, VMID, node.
    power: Mutex<Vec<(&'static str, u32, String)>>,
}

impl FakePve {
    fn next_call(&self) -> Call {
        self.calls
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected Proxmox call")
    }

    fn push(&self, calls: impl IntoIterator<Item = Call>) {
        self.calls.lock().unwrap().extend(calls);
    }

    fn assert_finished(&self) {
        assert!(
            self.calls.lock().unwrap().is_empty(),
            "missing Proxmox calls"
        );
    }

    fn created(&self) -> Vec<LxcCreate> {
        self.created.lock().unwrap().clone()
    }

    fn set_nets(&self) -> Vec<Vec<LxcNet>> {
        self.nets.lock().unwrap().clone()
    }
}

fn task_error(task: &Upid, status: u16, message: &str) -> pve_client::Error {
    if status == 400 && message.contains(r#""upid":"no such task""#) {
        return pve_client::Error::TaskMissing {
            upid: task.to_string(),
        };
    }
    pve_client::Error::Api {
        status,
        message: message.into(),
    }
}

fn task_end(task: &Upid, exit: Option<&str>) -> pve_client::Result<()> {
    match exit {
        None => Err(pve_client::Error::TaskTimeout {
            upid: task.to_string(),
            secs: 0,
        }),
        Some(exit) if exit == "OK" || exit.starts_with("WARNINGS") => Ok(()),
        Some(exit) => Err(pve_client::Error::TaskFailed {
            upid: task.to_string(),
            exit_status: exit.into(),
        }),
    }
}

#[async_trait]
impl GatewayPve for FakePve {
    async fn ensure_appliance(
        &self,
        node: &str,
        storage: &str,
        prefix: &str,
    ) -> pve_client::Result<(String, Option<Upid>)> {
        assert_eq!((storage, prefix), ("local", "debian-13-standard"));
        match self.next_call() {
            Call::Ensure(expected_node, download) => {
                assert_eq!(node, expected_node);
                Ok((VOLID.into(), download.then(|| upid(node))))
            }
            Call::EnsureNewer(expected_node) => {
                assert_eq!(node, expected_node);
                Ok((NEWER_VOLID.into(), None))
            }
            Call::EnsureError(expected_node, status, message) => {
                assert_eq!(node, expected_node);
                Err(pve_client::Error::Api {
                    status,
                    message: message.into(),
                })
            }
            Call::EnsureDuringDelete(pool, id) => {
                sqlx::query("update resources set deleting_at = now() where id = $1")
                    .bind(id)
                    .execute(&pool)
                    .await
                    .unwrap();
                Ok((VOLID.into(), None))
            }
            call => panic!("unexpected ensure, expected {call:?}"),
        }
    }

    async fn wait_task(&self, task: &Upid, _timeout: Duration) -> pve_client::Result<()> {
        match self.next_call() {
            Call::Poll(node, exit) => {
                assert_eq!(*task, upid(node));
                task_end(task, exit)
            }
            Call::PollError(node, status, message) => {
                assert_eq!(*task, upid(node));
                Err(task_error(task, status, message))
            }
            Call::Task(kind, exit) => {
                assert_eq!(*task, ct_upid(kind));
                task_end(task, exit)
            }
            Call::TaskOn(node, kind, exit) => {
                assert_eq!(*task, ct_upid_on(node, kind));
                task_end(task, exit)
            }
            Call::TaskError(kind, status, message) => {
                assert_eq!(*task, ct_upid(kind));
                Err(task_error(task, status, message))
            }
            call => panic!("unexpected task wait, expected {call:?}"),
        }
    }

    async fn task_status(&self, task: &Upid) -> pve_client::Result<TaskStatus> {
        let exit = match self.next_call() {
            Call::Task("vzdestroy", exit) => {
                assert_eq!(task.as_str().split(':').nth(5), Some("vzdestroy"));
                exit
            }
            Call::TaskOn(node, "vzdestroy", exit) => {
                assert_eq!(task.node(), node);
                assert_eq!(task.as_str().split(':').nth(5), Some("vzdestroy"));
                exit
            }
            Call::TaskError("vzdestroy", status, message) => {
                assert_eq!(task.as_str().split(':').nth(5), Some("vzdestroy"));
                return Err(task_error(task, status, message));
            }
            call => panic!("unexpected destroy task status, expected {call:?}"),
        };
        Ok(TaskStatus {
            status: if exit.is_some() { "stopped" } else { "running" }.into(),
            exitstatus: exit.map(str::to_owned),
        })
    }

    async fn vmid_occupancy(&self, vmid: u32) -> pve_client::Result<VmidOccupancy> {
        match self.next_call() {
            Call::Occupancy(expected, occupancy) => {
                assert_eq!(vmid, expected);
                Ok(occupancy)
            }
            Call::OccupancyError(expected) => {
                assert_eq!(vmid, expected);
                Err(pve_client::Error::Decode("cluster lacks quorum".into()))
            }
            call => panic!("unexpected VMID occupancy check, expected {call:?}"),
        }
    }

    async fn find_lxc(&self, vmid: u32) -> pve_client::Result<Option<Lxc>> {
        let node = match self.next_call() {
            Call::Find(node) => node,
            Call::FindVmid(expected, node) => {
                assert_eq!(vmid, expected);
                node
            }
            Call::FindVmidError(expected, status) => {
                assert_eq!(vmid, expected);
                return Err(pve_client::Error::Api {
                    status,
                    message: "node unavailable".into(),
                });
            }
            Call::FindDuringDelete(pool, id, node) => {
                sqlx::query("update resources set deleting_at = now() where id = $1")
                    .bind(id)
                    .execute(&pool)
                    .await
                    .unwrap();
                node
            }
            call => panic!("unexpected find_lxc, expected {call:?}"),
        };
        Ok(node.map(|node| Lxc {
            vmid,
            node: node.into(),
            tags: "nephos;gateway".into(),
        }))
    }

    async fn lxc_status(&self, vmid: u32) -> pve_client::Result<VmStatus> {
        match self.next_call() {
            // The container went away after `find_lxc` saw it.
            Call::Gone => Err(pve_client::GuardViolation::NotInPool {
                vmid,
                pool: "nephos".into(),
            }
            .into()),
            Call::StateError(status) => Err(pve_client::Error::Api {
                status,
                message: "container config disappeared".into(),
            }),
            Call::State(status, lock) => Ok(VmStatus {
                status: status.into(),
                qmpstatus: None,
                lock: lock.map(str::to_owned),
                name: None,
                uptime: None,
            }),
            call => panic!("unexpected lxc_status, expected {call:?}"),
        }
    }

    async fn prepare_lxc_create<'a>(
        &'a self,
        req: &'a LxcCreate,
        _fresh: bool,
    ) -> pve_client::Result<Option<pve_client::PreparedLxcTask<'a>>> {
        let mut calls = self.calls.lock().unwrap();
        match calls.front() {
            Some(Call::CreateAlreadyExists(node)) => {
                assert_eq!(req.node, *node);
                calls.pop_front();
                return Ok(None);
            }
            Some(Call::CreateRefused) => {
                calls.pop_front();
                return Err(pve_client::GuardViolation::MissingTag {
                    vmid: req.vmid,
                    tag: "nephos".into(),
                }
                .into());
            }
            Some(Call::CreatePreflightUnavailable) => {
                calls.pop_front();
                return Err(pve_client::Error::Api {
                    status: 503,
                    message: "pool lookup unavailable".into(),
                });
            }
            _ => {}
        }
        Ok(Some(Box::pin(async move {
            match self.next_call() {
                Call::Create(node) => {
                    assert_eq!(req.node, node);
                    self.created.lock().unwrap().push(req.clone());
                    Ok(ct_upid("vzcreate"))
                }
                Call::CreateCrashBeforePost => panic!("worker stopped before sending create"),
                Call::CreateResponseLost => {
                    self.created.lock().unwrap().push(req.clone());
                    Err(pve_client::Error::Api {
                        status: 504,
                        message: "create response timed out".into(),
                    })
                }
                call => panic!("unexpected create POST, expected {call:?}"),
            }
        })))
    }

    async fn prepare_lxc_start_on(
        &self,
        vmid: u32,
        node: &str,
    ) -> pve_client::Result<Option<pve_client::PreparedLxcTask<'_>>> {
        let mut calls = self.calls.lock().unwrap();
        if let Some(Call::PowerMoved(found)) = calls.front() {
            let error = power::wrong_node(vmid, node, found);
            calls.pop_front();
            return Err(error);
        }
        drop(calls);
        self.note_power("start", vmid, node);
        Ok(Some(Box::pin(async move {
            match self.next_call() {
                Call::Start(true) => Ok(ct_upid("vzstart")),
                call => panic!("unexpected start_lxc, expected {call:?}"),
            }
        })))
    }

    async fn prepare_lxc_stop_on(
        &self,
        vmid: u32,
        node: &str,
    ) -> pve_client::Result<Option<pve_client::PreparedLxcTask<'_>>> {
        let call = self.next_call();
        if matches!(call, Call::Stop(_)) {
            self.note_power("stop", vmid, node);
        }
        match call {
            Call::Stop(true) => Ok(Some(Box::pin(async { Ok(ct_upid("vzstop")) }))),
            Call::Stop(false) => Ok(None),
            Call::PowerMoved(found) => Err(power::wrong_node(vmid, node, found)),
            Call::StopPreflightError(status) => Err(pve_client::Error::Api {
                status,
                message: "stop status read failed".into(),
            }),
            call => panic!("unexpected stop_lxc, expected {call:?}"),
        }
    }

    async fn prepare_lxc_delete(
        &self,
        vmid: u32,
    ) -> pve_client::Result<Option<pve_client::PreparedLxcTask<'_>>> {
        let mut calls = self.calls.lock().unwrap();
        match calls.front() {
            Some(Call::Destroy(false)) => {
                calls.pop_front();
                return Ok(None);
            }
            Some(Call::DestroyPreflightUnavailable) => {
                calls.pop_front();
                return Err(pve_client::Error::Api {
                    status: 503,
                    message: "pool lookup unavailable".into(),
                });
            }
            Some(Call::DestroyRefused) => {
                calls.pop_front();
                return Err(pve_client::GuardViolation::MissingTag {
                    vmid,
                    tag: "nephos".into(),
                }
                .into());
            }
            _ => {}
        }
        Ok(Some(Box::pin(async move {
            match self.next_call() {
                Call::Destroy(true) => Ok(destroy_upid("node-1", vmid)),
                Call::DestroyVmid(expected) => {
                    assert_eq!(vmid, expected);
                    Ok(destroy_upid("node-1", vmid))
                }
                Call::DestroyVmidOn(expected, node) => {
                    assert_eq!(vmid, expected);
                    Ok(destroy_upid(node, vmid))
                }
                Call::DestroyError(status, message) => Err(pve_client::Error::Api {
                    status,
                    message: message.into(),
                }),
                Call::DestroyUnreadable => Err(pve_client::Error::Decode("missing UPID".into())),
                call => panic!("unexpected delete_lxc, expected {call:?}"),
            }
        })))
    }

    async fn prepare_lxc_nets(
        &self,
        _vmid: u32,
        nets: &[LxcNet],
    ) -> pve_client::Result<Option<pve_client::PreparedLxcNets<'_>>> {
        match self.next_call() {
            Call::SetNets(changed) => {
                self.nets.lock().unwrap().push(nets.to_vec());
                if changed {
                    Ok(Some(Box::pin(async { Ok(()) })))
                } else {
                    Ok(None)
                }
            }
            call => panic!("unexpected set_lxc_nets, expected {call:?}"),
        }
    }
}

/// What a reconcile that left the gateway running returns.
fn watching() -> Outcome {
    Outcome::Wait("watching".into(), Duration::from_secs(300))
}

fn upid(node: &str) -> Upid {
    Upid::parse(&format!("UPID:{node}:1:2:3:download:debian:nephos@pve:")).unwrap()
}

/// A container task; the fake does not track which node runs it.
fn ct_upid(kind: &str) -> Upid {
    ct_upid_on("node-1", kind)
}

fn ct_upid_on(node: &str, kind: &str) -> Upid {
    Upid::parse(&format!("UPID:{node}:1:2:3:{kind}:100:nephos@pve:")).unwrap()
}

fn destroy_upid(node: &str, vmid: u32) -> Upid {
    Upid::parse(&format!("UPID:{node}:1:2:3:vzdestroy:{vmid}:nephos@pve:")).unwrap()
}

struct Fixture {
    pool: PgPool,
    pve: Arc<FakePve>,
    id: uuid::Uuid,
    _test: TestDatabase,
}

impl Fixture {
    async fn new(calls: impl IntoIterator<Item = Call>) -> Option<Self> {
        let test = match TestDatabase::new().await {
            Ok(test) => test,
            Err(error) if std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none() => {
                eprintln!("nephos-prov-gateway: no test Postgres: {error}");
                return None;
            }
            Err(error) => panic!("connect to configured test Postgres: {error}"),
        };
        let pool = Database::connect(test.url())
            .await
            .expect("migrate")
            .pool()
            .clone();
        let id = sqlx::query_scalar(
            "with project as (insert into projects (name) values ('proj') returning id),
             parent as (
                 insert into resources (project_id, kind, name)
                 select id, 'vpc', 'vpc-1' from project returning id, project_id
             ), vpc as (
                 insert into vpcs (id, vrf_vni, sdn_zone)
                 select id, 6000, 'testvpc' from parent
             ), child as (
                 insert into resources (project_id, parent_id, kind, name)
                 select project_id, id, 'gateway', 'gateway-1' from parent returning id, parent_id
             )
             insert into vpc_gateways (id, vpc_id)
             select id, parent_id from child returning id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        Queue::new(&pool)
            .enqueue(&NewJob::new("reconcile", format!("reconcile:{id}")).for_resource(id))
            .await
            .unwrap();
        Some(Self {
            pool,
            pve: Arc::new(FakePve {
                calls: Mutex::new(calls.into_iter().collect()),
                created: Mutex::new(Vec::new()),
                nets: Mutex::new(Vec::new()),
                power: Mutex::new(Vec::new()),
            }),
            id,
            _test: test,
        })
    }

    fn ctx(&self) -> GatewayCtx {
        GatewayCtx {
            pool: self.pool.clone(),
            pve: self.pve.clone(),
            test_now: None,
        }
    }

    async fn run(&self) -> ReconcileOutcome {
        sqlx::query("update jobs set run_after = now()")
            .execute(&self.pool)
            .await
            .unwrap();
        let mut registry = Registry::new();
        registry.register(Box::new(TypedProvider::new(GatewayProvider, self.ctx())));
        Reconciler::new(self.pool.clone(), Queue::new(&self.pool), registry)
            .run_once()
            .await
            .unwrap()
            .expect("reconcile job")
    }

    async fn status(&self) -> GatewayStatus {
        let status: Json<GatewayStatus> =
            sqlx::query_scalar("select status from resources where id = $1")
                .bind(self.id)
                .fetch_one(&self.pool)
                .await
                .unwrap();
        status.0
    }

    async fn placement(&self) -> Option<(Option<i32>, Option<uuid::Uuid>)> {
        sqlx::query_as("select ct_vmid, host_id from vpc_gateways where id = $1")
            .bind(self.id)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }

    async fn seed_active_vmid(&self) {
        sqlx::query(
            "with reservation as (
                insert into vmids (vmid, purpose) values ($1, 'gateway') returning vmid
             )
             update vpc_gateways set ct_vmid = (select vmid from reservation) where id = $2",
        )
        .bind(DEFAULT_VMID_MIN)
        .bind(self.id)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// A healthy host with a default storage class on `local-lvm`.
    async fn host(&self, node: &str) -> uuid::Uuid {
        let host = sqlx::query_scalar(
            "insert into hosts (name, pve_node, cpu_threads, memory_mib, agent_cert_fingerprint, agent_seen_at)
             values ($1, $1, 16, 32768, $1, now()) returning id",
        )
        .bind(node)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        sqlx::query(
            "with class as (
                 insert into storage_classes (name, is_default) values ('standard', true)
                 on conflict (name) do update set is_default = true returning id
             )
             insert into host_storages (host_id, pve_storage, storage_class_id)
             select $1, 'local-lvm', id from class",
        )
        .bind(host)
        .execute(&self.pool)
        .await
        .unwrap();
        host
    }

    async fn put_in_maintenance(&self, host: uuid::Uuid) {
        sqlx::query("update hosts set maintenance = true where id = $1")
            .bind(host)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn set_host_alive(&self, host: uuid::Uuid, alive: bool) {
        sqlx::query("update hosts set agent_seen_at = case when $2 then now() end where id = $1")
            .bind(host)
            .bind(alive)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn resource(&self) -> Resource<GatewaySpec, GatewayStatus> {
        let (project, parent): (uuid::Uuid, uuid::Uuid) =
            sqlx::query_as("select project_id, parent_id from resources where id = $1")
                .bind(self.id)
                .fetch_one(&self.pool)
                .await
                .unwrap();
        Resource::new(
            ResourceId::from_uuid(self.id),
            ProjectId::from_uuid(project),
            Kind::Gateway,
            "gateway-1",
            Some(ResourceId::from_uuid(parent)),
            GatewaySpec::default(),
            self.status().await,
            None,
            OffsetDateTime::now_utc(),
        )
        .unwrap()
    }
}

#[tokio::test]
async fn allocates_one_vmid_and_keeps_it_on_retry() {
    let Some(f) = Fixture::new([Call::CreateResponseLost]).await else {
        return;
    };
    sqlx::query(
        "with token as (
             insert into secrets (purpose, key_id, nonce, ciphertext)
             values ('pve_token', 'test', decode(repeat('00', 24), 'hex'), ''::bytea) returning id
         )
         insert into proxmox_connections (api_url, token_id, token_secret_id, vmid_min)
         select 'https://example.com:8006/', 'nephos@pve!panel', id, 20000 from token",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let host = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    sqlx::query("update vpc_gateways set host_id = $1 where id = $2")
        .bind(host)
        .bind(f.id)
        .execute(&f.pool)
        .await
        .unwrap();
    f.put_in_maintenance(host).await;
    let (ctx, mut first, mut second) =
        (f.ctx(), GatewayStatus::default(), GatewayStatus::default());
    let build = |vmid| LxcCreate::new("node-1", vmid, VOLID);
    let deadline = std::time::Instant::now();
    let outcomes = tokio::join!(
        creation::submit(&ctx, f.id, host, &mut first, 512, build, deadline),
        creation::submit(&ctx, f.id, host, &mut second, 512, build, deadline),
    );
    assert!(matches!(
        outcomes,
        (Err(Outcome::Wait(..)), Err(Outcome::Wait(..)))
    ));
    assert_eq!(
        [first.ct_vmid, second.ct_vmid]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>(),
        [20_000]
    );
    assert_eq!(f.status().await.pending_create_vmids, Some(vec![20_000]));
    assert_eq!(f.placement().await, Some((Some(20_000), Some(host))));
    let vmids: Vec<(i32, String)> = sqlx::query_as("select vmid, purpose::text from vmids")
        .fetch_all(&f.pool)
        .await
        .unwrap();
    assert_eq!(vmids, [(20_000, "gateway".into())]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn deletes_a_gateway_waiting_for_a_healthy_host() {
    let Some(f) = Fixture::new([]).await else {
        return;
    };
    let host = f.host("node-1").await;
    f.put_in_maintenance(host).await;
    let mut resource = f.resource().await;
    assert_eq!(
        GatewayProvider.reconcile(&f.ctx(), &mut resource).await,
        Outcome::Wait(
            "no host has 128 MiB free for a gateway".into(),
            Duration::from_secs(30)
        )
    );
    assert_eq!(f.placement().await, Some((None, None)));
    assert_eq!(resource.status.node, None);
    assert_eq!(resource.status.ct_vmid, None);
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut resource).await,
        Outcome::Done
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn moves_to_another_host_when_its_host_goes_unhealthy() {
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", true),
        Call::Ensure("node-2", false),
        Call::Ensure("node-1", false),
    ])
    .await
    else {
        return;
    };
    let host1 = f.host("node-1").await;
    let host2 = f.host("node-2").await;
    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    let initial = f.status().await;
    assert_eq!(initial.node.as_deref(), Some("node-1"));
    assert_eq!(initial.template_task, Some(upid("node-1").to_string()));
    f.set_host_alive(host1, false).await;

    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    assert_eq!(f.placement().await, Some((None, Some(host2))));
    let moved = f.status().await;
    assert_eq!(moved.node.as_deref(), Some("node-2"));
    assert_eq!(moved.template_task, None);
    assert_eq!(stale::stored_pair(&f).await, (None, None));
    assert_eq!(moved.template.as_deref(), Some(VOLID));

    // A worker committed a move but stopped before writing the typed status.
    f.set_host_alive(host1, true).await;
    f.set_host_alive(host2, false).await;
    sqlx::query("update vpc_gateways set host_id = $2 where id = $1")
        .bind(f.id)
        .bind(host1)
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    assert_eq!(f.status().await.node.as_deref(), Some("node-1"));
    f.pve.assert_finished();
}
