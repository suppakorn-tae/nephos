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
use pve_client::{TaskStatus, Upid};
use sqlx::types::Json;
use time::OffsetDateTime;

use super::*;

const VOLID: &str = "local:vztmpl/debian-13-standard_13.1-2_amd64.tar.zst";

#[derive(Debug)]
enum Call {
    Ensure(&'static str, bool),
    Poll(&'static str, Option<&'static str>),
    PollUnavailable(&'static str),
}

struct FakePve(Mutex<VecDeque<Call>>);

impl FakePve {
    fn next_call(&self) -> Call {
        self.0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected Proxmox call")
    }

    fn assert_finished(&self) {
        assert!(self.0.lock().unwrap().is_empty(), "missing Proxmox calls");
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
        let Call::Ensure(expected_node, download) = self.next_call() else {
            panic!("unexpected ensure");
        };
        assert_eq!(
            (node, storage, prefix),
            (expected_node, "local", "debian-13-standard")
        );
        Ok((VOLID.into(), download.then(|| upid(node))))
    }

    async fn task_state(&self, task: &Upid) -> pve_client::Result<TaskStatus> {
        match self.next_call() {
            Call::Poll(node, exit) => {
                assert_eq!(*task, upid(node));
                Ok(TaskStatus {
                    status: if exit.is_some() { "stopped" } else { "running" }.into(),
                    exitstatus: exit.map(str::to_owned),
                })
            }
            Call::PollUnavailable(node) => {
                assert_eq!(*task, upid(node));
                Err(pve_client::Error::Api {
                    status: 503,
                    message: "test task status unavailable".into(),
                })
            }
            Call::Ensure(..) => panic!("unexpected task poll"),
        }
    }
}

fn upid(node: &str) -> Upid {
    Upid::parse(&format!("UPID:{node}:1:2:3:download:debian:nephos@pve:")).unwrap()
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
            pve: Arc::new(FakePve(Mutex::new(calls.into_iter().collect()))),
            id,
            _test: test,
        })
    }

    fn ctx(&self) -> GatewayCtx {
        GatewayCtx {
            pool: self.pool.clone(),
            pve: self.pve.clone(),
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

    async fn host(&self, node: &str) -> uuid::Uuid {
        sqlx::query_scalar(
            "insert into hosts (name, pve_node, cpu_threads, memory_mib, agent_cert_fingerprint, agent_seen_at)
             values ($1, $1, 16, 32768, $1, now()) returning id",
        )
        .bind(node)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn put_in_maintenance(&self, host: uuid::Uuid) {
        sqlx::query("update hosts set maintenance = (id = $1)")
            .bind(host)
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
    let Some(f) = Fixture::new([]).await else {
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
    let (mut first, mut second, ctx) = (f.resource().await, f.resource().await, f.ctx());
    let (first_outcome, second_outcome) = tokio::join!(
        GatewayProvider.reconcile(&ctx, &mut first),
        GatewayProvider.reconcile(&ctx, &mut second),
    );
    assert_eq!(first_outcome, second_outcome);
    assert_eq!(first.status.ct_vmid, Some(20_000));
    assert_eq!(second.status.ct_vmid, Some(20_000));
    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    assert_eq!(f.status().await.ct_vmid, Some(20_000));
    assert_eq!(f.placement().await, Some((Some(20_000), None)));
    let vmids: Vec<(i32, String)> = sqlx::query_as("select vmid, purpose::text from vmids")
        .fetch_all(&f.pool)
        .await
        .unwrap();
    assert_eq!(vmids, [(20_000, "gateway".into())]);
}

#[tokio::test]
async fn waits_when_no_host_is_healthy() {
    let Some(f) = Fixture::new([]).await else {
        return;
    };
    let host = f.host("node-1").await;
    f.put_in_maintenance(host).await;
    let mut resource = f.resource().await;
    assert_eq!(
        GatewayProvider.reconcile(&f.ctx(), &mut resource).await,
        Outcome::Wait(
            "no healthy host for the gateway".into(),
            Duration::from_secs(30)
        )
    );
    assert_eq!(f.placement().await, Some((Some(DEFAULT_VMID_MIN), None)));
    assert_eq!(resource.status.node, None);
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
    assert_eq!(initial.task, Some(upid("node-1").to_string()));
    f.put_in_maintenance(host1).await;

    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    assert_eq!(
        f.placement().await,
        Some((initial.ct_vmid.map(|vmid| vmid as i32), Some(host2)))
    );
    let moved = f.status().await;
    assert_eq!(moved.node.as_deref(), Some("node-2"));
    assert_eq!(moved.task, None);
    assert_eq!(moved.template.as_deref(), Some(VOLID));

    // A worker committed a move but stopped before writing the typed status.
    f.put_in_maintenance(host2).await;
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

#[tokio::test]
async fn downloads_the_template_once_and_waits_for_the_task() {
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", true),
        Call::PollUnavailable("node-1"),
        Call::Poll("node-1", None),
        Call::Poll("node-1", Some("WARNINGS: 1")),
        Call::Ensure("node-1", false),
    ])
    .await
    else {
        return;
    };
    f.host("node-1").await;
    for _ in 0..3 {
        assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
        let status = f.status().await;
        assert_eq!(status.task, Some(upid("node-1").to_string()));
        assert_eq!(status.template, None);
    }
    for _ in 0..2 {
        assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
        let status = f.status().await;
        assert_eq!(status.task, None);
        assert_eq!(status.template.as_deref(), Some(VOLID));
    }
    f.pve.assert_finished();

    let failed = Fixture::new([
        Call::Ensure("node-2", true),
        Call::Poll("node-2", Some("checksum mismatch")),
    ])
    .await
    .unwrap();
    failed.host("node-2").await;
    assert!(matches!(
        failed.run().await,
        ReconcileOutcome::Waiting { .. }
    ));
    assert_eq!(
        failed.run().await,
        ReconcileOutcome::Errored {
            reason: "gateway template download failed: checksum mismatch".into(),
        }
    );
    let status = failed.status().await;
    assert_eq!(status.task, None);
    assert_eq!(status.template, None);
    failed.pve.assert_finished();
}

#[tokio::test]
async fn delete_releases_the_vmid() {
    let Some(f) = Fixture::new([]).await else {
        return;
    };
    assert!(matches!(f.run().await, ReconcileOutcome::Waiting { .. }));
    let mut resource = f.resource().await;
    assert_eq!(resource.status.ct_vmid, Some(DEFAULT_VMID_MIN as u32));
    for _ in 0..2 {
        assert_eq!(
            GatewayProvider.delete(&f.ctx(), &mut resource).await,
            Outcome::Done
        );
        assert_eq!(resource.status.ct_vmid, None);
        assert_eq!(f.placement().await, Some((None, None)));
        let count: i64 = sqlx::query_scalar("select count(*) from vmids")
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    sqlx::query("update resources set deleting_at = now() where id = $1")
        .bind(f.id)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(f.run().await, ReconcileOutcome::Deleting);
    assert_eq!(f.placement().await, None);
}
