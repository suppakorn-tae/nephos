//! Test fixtures: a running Virtual Machine with a planned set of add-ons, and
//! a scripted guest that records every command it is asked to run.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use nephos_core::addon::Scripts;
use sqlx::PgPool;
use sqlx::types::Json;
use tokio::sync::Notify;
use uuid::Uuid;

use super::super::{Guest, GuestError, GuestOutput};

/// One planned add-on: name, version, requirements, scripts.
pub(super) struct Planned {
    pub name: &'static str,
    pub version: &'static str,
    pub requires: &'static [&'static str],
    pub verify: bool,
}

pub(super) fn planned(name: &'static str, requires: &'static [&'static str]) -> Planned {
    Planned {
        name,
        version: "1.2.3",
        requires,
        verify: true,
    }
}

pub(super) fn install_script(name: &str) -> String {
    format!("install-{name}")
}

pub(super) fn verify_script(name: &str) -> String {
    format!("verify-{name}")
}

/// Seeds one VM and its plan; returns the VM and the add-on IDs in plan order.
pub(super) async fn seed(pool: &PgPool, power: &str, plan: &[Planned]) -> (Uuid, Vec<Uuid>) {
    let vm = seed_vm(pool, power).await;
    let mut ids = Vec::new();
    for (index, item) in plan.iter().enumerate() {
        let requires: Vec<_> = item
            .requires
            .iter()
            .map(|addon| serde_json::json!({ "addon": addon }))
            .collect();
        let scripts = Scripts {
            install: install_script(item.name),
            verify: item.verify.then(|| verify_script(item.name)),
        };
        let manifest = serde_json::json!({
            "name": item.name, "category": "tool",
            "version": {"static": {"versions": [
                {"version": item.version, "tag": "stable", "preferred": true}]}},
            "scripts": {"ubuntu": scripts}, "requires": requires,
        });
        let id: Uuid = sqlx::query_scalar(
            "insert into addons (name, display_name, manifest, enabled)
             values ($1, $1, $2, true) returning id",
        )
        .bind(item.name)
        .bind(manifest.to_string())
        .fetch_one(pool)
        .await
        .expect("insert add-on");
        sqlx::query(
            "insert into vm_addons (vm_id, addon_id, version, tag, install_order, install_scripts, delivery)
             values ($1, $2, $3, 'stable', $4, $5, 'agent')",
        )
        .bind(vm)
        .bind(id)
        .bind(item.version)
        .bind(i32::try_from(index).expect("small plan") + 1)
        .bind(Json(&scripts))
        .execute(pool)
        .await
        .expect("insert vm add-on");
        ids.push(id);
    }
    (vm, ids)
}

pub(super) async fn seed_vm(pool: &PgPool, power: &str) -> Uuid {
    let ex = |sql: &'static str| async move {
        sqlx::query(sql).execute(pool).await.expect(sql);
    };
    let project: Uuid = sqlx::query_scalar("insert into projects (name) values ('p') returning id")
        .fetch_one(pool)
        .await
        .expect("project");
    ex("insert into resource_kinds (kind, service, display_name) values ('vm', 'compute', 'Virtual Machine') on conflict do nothing").await;
    ex("insert into resource_kinds (kind, service, display_name) values ('vpc', 'network', 'VPC') on conflict do nothing").await;
    ex("insert into resource_kinds (kind, service, display_name) values ('subnet', 'network', 'Subnet') on conflict do nothing").await;
    let (vpc, subnet, host, class, storage, release, build, vm) = (
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
        Uuid::now_v7(),
    );
    for (id, kind, name) in [
        (vpc, "vpc", "vpc-1"),
        (subnet, "subnet", "subnet-1"),
        (vm, "vm", "web-1"),
    ] {
        sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, $3, $4)")
            .bind(id)
            .bind(project)
            .bind(kind)
            .bind(name)
            .execute(pool)
            .await
            .expect("resource");
    }
    let statements: [(&str, Vec<Uuid>); 6] = [
        (
            "insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', 1, 'zone1')",
            vec![vpc],
        ),
        (
            "insert into subnets (id, kind, vpc_id, cidr, vni, vnet_id) values ($1, 'subnet', $2, '172.16.5.0/24', 101, 'nxsub1')",
            vec![subnet, vpc],
        ),
        (
            "insert into hosts (id, name, pve_node, cpu_threads, memory_mib) values ($1, 'node-1', 'node-1', 16, 32768)",
            vec![host],
        ),
        (
            "insert into storage_classes (id, name) values ($1, 'fast')",
            vec![class],
        ),
        (
            "insert into host_storages (id, host_id, pve_storage, storage_class_id) values ($1, $2, 'local-lvm', $3)",
            vec![storage, host, class],
        ),
        (
            "insert into image_releases (id, distro, release, codename, display_name, offered) values ($1, 'ubuntu', '24.04', 'noble', 'Ubuntu 24.04', true)",
            vec![release],
        ),
    ];
    for (sql, ids) in statements {
        let mut query = sqlx::query(sql);
        for id in ids {
            query = query.bind(id);
        }
        query.execute(pool).await.expect(sql);
    }
    ex("insert into vmids (vmid, purpose) values (9001, 'template') on conflict do nothing").await;
    ex("insert into vmids (vmid, purpose) values (10001, 'vm') on conflict do nothing").await;
    sqlx::query("insert into image_builds (id, release_id, serial, reason, test_result, nas_volid, template_vmid) values ($1, $2, '1', 'manual', 'full', 'nas:import/u.qcow2', 9001)")
        .bind(build)
        .bind(release)
        .execute(pool)
        .await
        .expect("image build");
    sqlx::query(
        "insert into virtual_machines (id, kind, vmid, subnet_id, host_id, image_build_id, boot_storage_class_id, boot_storage_id, vcpu, memory_mib, boot_disk_gib, cpu_type, mac_address, private_ip, login_user, power_state, desired_power)
         values ($1, 'vm', 10001, $2, $3, $4, $5, $6, 2, 4096, 20, 'x86-64-v3', '02:00:00:00:00:01'::macaddr, '172.16.5.2', 'ubuntu', $7::vm_power_state, 'running')",
    )
    .bind(vm)
    .bind(subnet)
    .bind(host)
    .bind(build)
    .bind(class)
    .bind(storage)
    .bind(power)
    .execute(pool)
    .await
    .expect("virtual machine");
    vm
}

type Answers = VecDeque<Result<GuestOutput, GuestError>>;

/// A guest that answers from a queue, or from a rule, and records its calls.
#[derive(Default)]
pub(super) struct ScriptedGuest {
    pub calls: Mutex<Vec<Vec<String>>>,
    /// The `resume` PID of each call, in call order.
    pub resumes: Mutex<Vec<Option<u64>>>,
    /// Answers by script text: first match wins; no match is a success.
    pub rules: Mutex<Vec<(String, Answers)>>,
    pub gate: Option<std::sync::Arc<Notify>>,
    pub entered: Notify,
    pub active: AtomicUsize,
    pub max_active: AtomicUsize,
}

impl ScriptedGuest {
    pub fn on(self, script: &str, answers: Vec<Result<GuestOutput, GuestError>>) -> Self {
        self.rules
            .lock()
            .expect("rules")
            .push((script.to_owned(), answers.into()));
        self
    }

    pub fn scripts(&self) -> Vec<String> {
        self.calls
            .lock()
            .expect("calls")
            .iter()
            .map(|call| call.last().cloned().unwrap_or_default())
            .collect()
    }
}

pub(super) fn exit(code: i32, stderr: &str) -> Result<GuestOutput, GuestError> {
    Ok(GuestOutput {
        exit_code: Some(code),
        signal: None,
        stderr: stderr.to_owned(),
    })
}

impl Guest for ScriptedGuest {
    async fn run(
        &self,
        command: Vec<String>,
        _: Duration,
        resume: Option<u64>,
    ) -> Result<GuestOutput, GuestError> {
        let script = command.last().cloned().unwrap_or_default();
        self.resumes.lock().expect("resumes").push(resume);
        self.calls.lock().expect("calls").push(command);
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(now, Ordering::SeqCst);
        self.entered.notify_one();
        if let Some(gate) = &self.gate {
            gate.notified().await;
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        let mut rules = self.rules.lock().expect("rules");
        for (matcher, answers) in rules.iter_mut() {
            if *matcher == script {
                return if answers.len() > 1 {
                    answers.pop_front()
                } else {
                    answers.front().cloned()
                }
                .unwrap_or_else(|| exit(0, ""));
            }
        }
        exit(0, "")
    }
}
