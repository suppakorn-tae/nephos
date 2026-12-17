//! Tests for the reconciler: steps, operations, waits, settling.

use super::*;
use crate::operations::Provider;
use crate::queue::{FailOutcome, NewJob};
use nephos_core::condition::{Condition, ConditionStatus, ConditionType};
use nephos_core::operation::StepOutcome;
use nephos_core::resource::Phase;
use nephos_store::{Database, TestDatabase};
use std::time::Duration as StdDuration;
use time::OffsetDateTime;
use uuid::Uuid;

mod basic;
mod delete_children;
mod delete_unregistered;
mod generations;
mod image_import;
mod image_import_wait;
mod operations;
mod settle;
mod spec_writes;
mod typed;
mod typed_fakes;
mod wait_reasons;
mod waits;

/// A migrated test database, or `None` when no test server is reachable.
pub(super) async fn test_db() -> Option<(TestDatabase, Database)> {
    let test = match TestDatabase::new().await {
        Ok(t) => t,
        Err(e) => {
            eprintln!("nephos-engine: no test Postgres: {e}");
            return None;
        }
    };
    match Database::connect(test.url()).await {
        Ok(db) => Some((test, db)),
        Err(e) => {
            eprintln!("nephos-engine: cannot migrate test database: {e}");
            None
        }
    }
}

pub(super) fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// Inserts a `resource_kinds` row and a `resources` row, returning the id.
pub(super) async fn insert_resource(
    pool: &sqlx::PgPool,
    kind: &str,
    generation: i64,
    observed: i64,
    deleting_at: Option<OffsetDateTime>,
) -> Uuid {
    insert_resource_with_spec(pool, kind, generation, observed, deleting_at, None).await
}

/// Inserts a `resource_kinds` row and a `resources` row with optional spec,
/// returning the id.
pub(super) async fn insert_resource_with_spec(
    pool: &sqlx::PgPool,
    kind: &str,
    generation: i64,
    observed: i64,
    deleting_at: Option<OffsetDateTime>,
    spec: Option<serde_json::Value>,
) -> Uuid {
    insert_resource_with_spec_and_status(pool, kind, generation, observed, deleting_at, spec, None)
        .await
}

/// Inserts a `resource_kinds` row and a `resources` row with optional spec
/// and status, returning the id. When absent, the spec and status default
/// to valid typed values for the kind's fake provider (so the typed
/// adapter can deserialize them).
pub(super) async fn insert_resource_with_spec_and_status(
    pool: &sqlx::PgPool,
    kind: &str,
    generation: i64,
    observed: i64,
    deleting_at: Option<OffsetDateTime>,
    spec: Option<serde_json::Value>,
    status: Option<serde_json::Value>,
) -> Uuid {
    sqlx::query(
        "insert into resource_kinds (kind, service, display_name) values ($1, 'test', 'Test') \
         on conflict (kind) do nothing",
    )
    .bind(kind)
    .execute(pool)
    .await
    .expect("insert resource kind");

    let (project,): (Uuid,) =
        sqlx::query_as("insert into projects (name) values ($1) returning id")
            .bind(format!(
                "p{}",
                Uuid::now_v7().simple().to_string()[24..].to_owned()
            ))
            .fetch_one(pool)
            .await
            .expect("insert project");

    let name = format!("r{}", Uuid::now_v7().simple().to_string()[24..].to_owned());
    let spec_json = spec.unwrap_or_else(|| match kind {
        "vpc" => serde_json::json!({ "name": name }),
        "subnet" => serde_json::json!({
            "vpc_id": "00000000-0000-0000-0000-000000000000",
            "snat": true
        }),
        "vm" => serde_json::json!({
            "project_id": "00000000-0000-0000-0000-000000000000",
            "image_build_id": "00000000-0000-0000-0000-000000000000",
            "subnet_id": "00000000-0000-0000-0000-000000000000",
            "vcpu": 1, "memory_mib": 1024, "boot_disk_gib": 20,
            "boot_storage_class_id": "00000000-0000-0000-0000-000000000000",
            "cpu_type": "x86-64-v3", "login_user": "nephos",
            "desired_power": "running"
        }),
        _ => serde_json::json!({}),
    });
    let status_json = status.unwrap_or_else(|| match kind {
        // Valid typed statuses for the fake providers below: every
        // required field present, all progress flags off.
        "vpc" => serde_json::json!({ "ready": false }),
        "subnet" => serde_json::json!({ "ready": false }),
        "vm" => serde_json::json!({ "ready": false }),
        _ => serde_json::json!({}),
    });

    let (id,): (Uuid,) = sqlx::query_as(
        "insert into resources (project_id, kind, name, generation, observed_generation, deleting_at, spec, status)
         values ($1, $2, $3, $4, $5, $6, $7, $8) returning id",
    )
    .bind(project)
    .bind(kind)
    .bind(&name)
    .bind(generation)
    .bind(observed)
    .bind(deleting_at)
    .bind(spec_json)
    .bind(status_json)
    .fetch_one(pool)
    .await
    .expect("insert resource");
    id
}

pub(super) async fn read_resource(pool: &sqlx::PgPool, id: Uuid) -> EngineResource {
    let reconciler = Reconciler::new(pool.clone(), Queue::new(pool), Registry::new());
    reconciler
        .load_resource(id)
        .await
        .expect("load resource")
        .expect("resource exists")
}

/// Idempotent provider: place → clone → boot → Done. Safe to run twice.
pub(super) struct IdempotentProvider;

#[async_trait::async_trait]
impl Provider for IdempotentProvider {
    fn kind(&self) -> &str {
        "fake"
    }

    async fn reconcile(&self, resource: &mut EngineResource) -> Step {
        if resource.is_current() {
            return Step::Done;
        }
        if resource
            .condition(&ConditionType::Placed)
            .map(|c| c.status != ConditionStatus::True)
            .unwrap_or(true)
        {
            resource.set_condition(Condition::new(
                ConditionType::Placed,
                ConditionStatus::True,
                resource.generation,
                now(),
            ));
            return Step::Progress {
                name: "place",
                outcome: StepOutcome::Ok,
            };
        }
        if resource
            .condition(&ConditionType::Cloned)
            .map(|c| c.status != ConditionStatus::True)
            .unwrap_or(true)
        {
            resource.set_condition(Condition::new(
                ConditionType::Cloned,
                ConditionStatus::True,
                resource.generation,
                now(),
            ));
            return Step::Progress {
                name: "clone",
                outcome: StepOutcome::Skipped,
            };
        }
        resource.mark_observed();
        resource.set_condition(Condition::new(
            ConditionType::Ready,
            ConditionStatus::True,
            resource.generation,
            now(),
        ));
        resource.phase = Phase::Ready;
        Step::Done
    }

    async fn delete(&self, _resource: &mut EngineResource) -> Step {
        Step::Done
    }
}

/// Wait provider: returns Wait once, then Done.
pub(super) struct WaitProvider;

#[async_trait::async_trait]
impl Provider for WaitProvider {
    fn kind(&self) -> &str {
        "fake"
    }

    async fn reconcile(&self, resource: &mut EngineResource) -> Step {
        if resource.is_current() {
            return Step::Done;
        }
        resource.mark_observed();
        resource.phase = Phase::Ready;
        Step::Wait(StdDuration::from_secs(5), None)
    }

    async fn delete(&self, _resource: &mut EngineResource) -> Step {
        Step::Done
    }
}

/// Error provider: always returns Error.
pub(super) struct ErrorProvider;

#[async_trait::async_trait]
impl Provider for ErrorProvider {
    fn kind(&self) -> &str {
        "fake"
    }

    async fn reconcile(&self, resource: &mut EngineResource) -> Step {
        resource.set_error("boom", Some("try again".to_owned()));
        Step::Error("boom".to_owned())
    }

    async fn delete(&self, _resource: &mut EngineResource) -> Step {
        Step::Done
    }
}

pub(super) fn registry_of(provider: impl Provider + 'static) -> Registry {
    let mut registry = Registry::new();
    registry.register(Box::new(provider));
    registry
}

/// Inserts a queued API-style operation for `resource` at `generation`.
pub(super) async fn api_operation(
    pool: &sqlx::PgPool,
    resource: Uuid,
    action: &str,
    generation: i64,
) -> Uuid {
    let (id,): (Uuid,) = sqlx::query_as(
        "insert into operations (project_id, resource_id, resource_kind, resource_name, action, target_generation)
         select project_id, id, kind, name, $2, $3 from resources where id = $1 returning id",
    )
    .bind(resource)
    .bind(action)
    .bind(generation)
    .fetch_one(pool)
    .await
    .expect("insert operation");
    id
}

/// The API's write: operation plus job in one transaction.
pub(super) async fn api_request(pool: &sqlx::PgPool, resource: Uuid, operation: Uuid) {
    let mut tx = pool.begin().await.expect("begin");
    request_reconcile(&mut tx, resource, operation)
        .await
        .expect("request");
    tx.commit().await.expect("commit");
}

pub(super) async fn op_status(pool: &sqlx::PgPool, id: Uuid) -> (String, Option<String>) {
    sqlx::query_as("select status::text, error_message from operations where id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read operation")
}

pub(super) async fn step_names(pool: &sqlx::PgPool, operation: Uuid) -> Vec<String> {
    let rows: Vec<(String,)> =
        sqlx::query_as("select name from operation_steps where operation_id = $1 order by seq")
            .bind(operation)
            .fetch_all(pool)
            .await
            .expect("read steps");
    rows.into_iter().map(|r| r.0).collect()
}

pub(super) async fn operation_count(pool: &sqlx::PgPool) -> i64 {
    let (n,): (i64,) = sqlx::query_as("select count(*) from operations")
        .fetch_one(pool)
        .await
        .expect("count operations");
    n
}

pub(super) async fn job_count(pool: &sqlx::PgPool) -> i64 {
    let (n,): (i64,) = sqlx::query_as("select count(*) from jobs")
        .fetch_one(pool)
        .await
        .expect("count jobs");
    n
}

pub(super) async fn make_all_due(pool: &sqlx::PgPool) {
    sqlx::query("update jobs set run_after = now() where lease_owner is null")
        .execute(pool)
        .await
        .expect("due");
}

/// Counts provider calls and answers with `step`.
pub(super) struct Scripted {
    calls: std::sync::Arc<std::sync::atomic::AtomicU32>,
    step: Step,
    sleep: StdDuration,
}

#[async_trait::async_trait]
impl Provider for Scripted {
    fn kind(&self) -> &str {
        "fake"
    }
    async fn reconcile(&self, resource: &mut EngineResource) -> Step {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(self.sleep).await;
        if let Step::Error(reason) = &self.step {
            resource.set_error(reason.clone(), None);
        }
        self.step.clone()
    }
    async fn delete(&self, _resource: &mut EngineResource) -> Step {
        self.step.clone()
    }
}

pub(super) fn scripted(step: Step) -> (Scripted, std::sync::Arc<std::sync::atomic::AtomicU32>) {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    (
        Scripted {
            calls: calls.clone(),
            step,
            sleep: StdDuration::ZERO,
        },
        calls,
    )
}

pub(super) async fn adoption_fixture(pool: &sqlx::PgPool) -> (Uuid, Uuid) {
    let vm = insert_resource(pool, "vm", 1, 0, None).await;
    let id = sqlx::query_scalar(
        "with vpc as (
             insert into resources (project_id, kind, name)
             select project_id, 'vpc', 'adoption-vpc' from resources where id = $1 returning id, project_id
         ), v as (
             insert into vpcs (id, vrf_vni, sdn_zone) select id, 1, 'zone1' from vpc returning id
         ), subnet as (
             insert into resources (project_id, kind, name)
             select project_id, 'subnet', 'adoption-subnet' from vpc returning id
         ), s as (
             insert into subnets (id, vpc_id, cidr, vni, vnet_id)
             select subnet.id, v.id, '10.10.40.0/24', 101, 'vnet1' from subnet, v returning id
         ), storage as (
             insert into storage_classes (name) values ('fast') returning id
         ), allocation as (
             insert into vmids (vmid, purpose) values (10001, 'vm') returning vmid
         ), vm as (
             insert into virtual_machines (id, vmid, subnet_id, boot_storage_class_id,
                 vcpu, memory_mib, boot_disk_gib, mac_address, login_user, desired_power)
             select $1, allocation.vmid, s.id, storage.id, 2, 4096, 20, '02:00:00:00:00:0a', 'ubuntu', 'stopped'
             from allocation, s, storage returning id
         )
         insert into adoptions (project_id, source_vmid, source_node, method, vm_id)
         select vpc.project_id, 9001, 'node-1', 'full_clone', vm.id from vm, vpc returning id",
    )
    .bind(vm)
    .fetch_one(pool)
    .await
    .unwrap();
    (vm, id)
}
