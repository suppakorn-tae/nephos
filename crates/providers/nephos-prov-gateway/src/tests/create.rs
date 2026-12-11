//! Container create, start, host config and delete tests (NET-11, ARC-03).

use nephos_core::provider::UserError;

use super::*;

impl Fixture {
    /// Adds a subnet resource to the gateway's VPC.
    pub(super) async fn subnet(&self, cidr: &str, vnet: &str, deleting: bool) {
        sqlx::query(
            "with vpc as (select parent_id as id, project_id from resources where id = $1),
             res as (
                 insert into resources (project_id, parent_id, kind, name, deleting_at)
                 select project_id, id, 'subnet', $3, case when $4 then now() end from vpc
                 returning id, parent_id
             )
             insert into subnets (id, vpc_id, cidr, vni, vnet_id)
             select id, parent_id, $2::cidr,
                    (select coalesce(max(vni), 7000) + 1 from subnets), $3
             from res",
        )
        .bind(self.id)
        .bind(cidr)
        .bind(vnet)
        .bind(deleting)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// A healthy host with a default storage class on `local-lvm`.
    pub(super) async fn host_with_storage(&self, node: &str) -> uuid::Uuid {
        self.host(node).await
    }

    pub(super) async fn config_version(&self, host: uuid::Uuid) -> i64 {
        sqlx::query_scalar("select config_version from hosts where id = $1")
            .bind(host)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    pub(super) async fn reconcile(&self, r: &mut Resource<GatewaySpec, GatewayStatus>) -> Outcome {
        GatewayProvider.reconcile(&self.ctx(), r).await
    }
}

/// The calls of a first reconcile that creates and starts the container.
pub(super) fn create_and_start(node: &'static str) -> Vec<Call> {
    vec![
        Call::Ensure(node, false),
        Call::Create(node),
        Call::Task("vzcreate", Some("OK")),
        Call::Find(Some(node)),
        Call::State("stopped", None),
        Call::Find(Some(node)),
        Call::Start(true),
        Call::Task("vzstart", Some("OK")),
        Call::Find(Some(node)),
    ]
}

/// Creates the container on node-1 with two live subnets and one deleting.
async fn create_with_two_subnets() -> Option<LxcCreate> {
    let f = Fixture::new(create_and_start("node-1")).await?;
    f.host_with_storage("node-1").await;
    f.subnet("10.10.41.0/24", "vnetb", false).await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    f.subnet("10.10.42.0/24", "vnetc", true).await;
    let mut r = f.resource().await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    f.pve.assert_finished();
    let created = f.pve.created();
    assert_eq!(created.len(), 1);
    created.into_iter().next()
}

#[tokio::test]
async fn deletes_a_gateway_waiting_for_its_first_subnet() {
    let Some(f) = Fixture::new([Call::Ensure("node-1", false)]).await else {
        return;
    };
    let host = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", true).await;
    let mut r = f.resource().await;
    for _ in 0..2 {
        assert_eq!(
            f.reconcile(&mut r).await,
            Outcome::Wait(
                "gateway waits for its first subnet".into(),
                Duration::from_secs(10)
            )
        );
    }
    assert_eq!(r.status.template.as_deref(), Some(VOLID));
    assert_eq!(r.status.ct_vmid, None);
    assert_eq!(f.placement().await, Some((None, Some(host))));
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut r).await,
        Outcome::Done
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn creates_one_leg_per_subnet_at_dot_two_with_mtu_1450() {
    let Some(req) = create_with_two_subnets().await else {
        return;
    };
    assert_eq!(req.node, "node-1");
    assert_eq!(req.vmid, DEFAULT_VMID_MIN as u32);
    assert_eq!(req.ostemplate, VOLID);
    assert_eq!(req.hostname.as_deref(), Some("gw-testvpc"));
    assert_eq!((req.cores, req.memory_mib), (Some(CORES), Some(128)));
    assert_eq!(req.storage.as_deref(), Some("local-lvm"));
    assert_eq!(req.rootfs_gib, Some(ROOTFS_GIB));
    assert_eq!(req.tags, ["gateway"]);
    let legs: Vec<_> = req
        .nets
        .iter()
        .map(|n| (n.bridge.as_str(), n.ip.as_deref(), n.mtu, n.firewall))
        .collect();
    assert_eq!(
        legs,
        [
            ("vneta", Some("10.10.40.2/24"), Some(1450), true),
            ("vnetb", Some("10.10.41.2/24"), Some(1450), true),
        ]
    );
}

#[tokio::test]
async fn only_the_first_leg_has_a_default_gateway() {
    let Some(req) = create_with_two_subnets().await else {
        return;
    };
    let gateways: Vec<_> = req.nets.iter().map(|n| n.gateway.as_deref()).collect();
    assert_eq!(gateways, [Some("10.10.40.1"), None]);
}

#[tokio::test]
async fn a_retry_after_create_does_not_create_twice() {
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", false),
        Call::Create("node-1"),
        Call::Task("vzcreate", None),
        // Retry: the checkpointed create ends; the container is there.
        Call::Task("vzcreate", Some("OK")),
        Call::Find(Some("node-1")),
        Call::State("stopped", None),
        Call::Find(Some("node-1")),
        Call::Start(true),
        Call::Task("vzstart", Some("OK")),
        Call::SetNets(false),
        Call::Find(Some("node-1")),
        // A retry that lost its checkpoint waits for Proxmox's lock.
        Call::Find(Some("node-1")),
        Call::State("stopped", Some("create")),
    ])
    .await
    else {
        return;
    };
    f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
    assert_eq!(r.status.task, Some(ct_upid("vzcreate").to_string()));
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(r.status.task, None);
    assert_eq!(
        f.reconcile(&mut r).await,
        Outcome::Wait(
            "gateway container is locked (create)".into(),
            Duration::from_secs(5)
        )
    );
    assert_eq!(f.pve.created().len(), 1);
    f.pve.assert_finished();
}

#[tokio::test]
async fn starts_a_stopped_container() {
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", false),
        Call::Find(Some("node-1")),
        Call::State("stopped", None),
        Call::Find(Some("node-1")),
        Call::Start(true),
        Call::Task("vzstart", Some("OK")),
        Call::SetNets(false),
        Call::Find(Some("node-1")),
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::Find(Some("node-1")),
    ])
    .await
    else {
        return;
    };
    f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    f.seed_active_vmid().await;
    let mut r = f.resource().await;
    for _ in 0..2 {
        assert_eq!(f.reconcile(&mut r).await, watching());
        assert_eq!(r.status.task, None);
    }
    assert!(f.pve.created().is_empty());
    f.pve.assert_finished();
}

#[tokio::test]
async fn bumps_the_host_config_once_per_generation() {
    let running = || {
        [
            Call::Find(Some("node-1")),
            Call::State("running", None),
            Call::SetNets(false),
            Call::Find(Some("node-1")),
        ]
    };
    let mut calls = vec![Call::Ensure("node-1", false)];
    for _ in 0..3 {
        calls.extend(running());
    }
    let Some(f) = Fixture::new(calls).await else {
        return;
    };
    let host = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    f.seed_active_vmid().await;
    let mut r = f.resource().await;
    for _ in 0..2 {
        assert_eq!(f.reconcile(&mut r).await, watching());
        assert_eq!(f.config_version(host).await, 1);
        assert_eq!(r.status.config_bumped_generation, Some(r.generation));
    }
    r.bump_generation();
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(f.config_version(host).await, 2);
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_leftover_on_another_node_is_removed_before_create() {
    let Some(f) = Fixture::new([
        Call::Ensure("node-2", false),
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::Stop(true),
        Call::Task("vzstop", Some("OK")),
        Call::Destroy(true),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(DEFAULT_VMID_MIN as u32, VmidOccupancy::Free),
        Call::Find(None),
        Call::Create("node-2"),
        Call::Task("vzcreate", Some("OK")),
        Call::Find(Some("node-2")),
        Call::State("stopped", None),
        Call::Find(Some("node-2")),
        Call::Start(true),
        Call::Task("vzstart", Some("OK")),
        Call::Find(Some("node-2")),
    ])
    .await
    else {
        return;
    };
    // The old node's host is healthy (but sorts after node-2), so its
    // container is removed.
    let old = f.host("node-1").await;
    sqlx::query("update hosts set name = 'zz-node-1' where id = $1")
        .bind(old)
        .execute(&f.pool)
        .await
        .unwrap();
    f.host_with_storage("node-2").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    f.seed_active_vmid().await;
    let mut r = f.resource().await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(r.status.node.as_deref(), Some("node-2"));
    assert_eq!(f.pve.created().len(), 1);
    f.pve.assert_finished();
}

#[tokio::test]
async fn no_default_storage_fails_with_a_hint() {
    let Some(f) = Fixture::new([Call::Ensure("node-1", false)]).await else {
        return;
    };
    let host = f.host("node-1").await;
    // The fixture maps a default storage; drop it and pre-place the gateway
    // so placement keeps this host and the create step hits the missing storage.
    sqlx::query("delete from host_storages where host_id = $1")
        .bind(host)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update vpc_gateways set host_id = $1")
        .bind(host)
        .execute(&f.pool)
        .await
        .unwrap();
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    assert_eq!(
        f.reconcile(&mut r).await,
        Outcome::Failed(UserError::new(
            "no default storage class on host node-1",
            Some("set a default storage class".into()),
        ))
    );
    assert_eq!(f.placement().await, Some((None, Some(host))));
    f.pve.assert_finished();
}

#[tokio::test]
async fn delete_stops_then_removes_the_container_and_bumps_the_host() {
    let mut calls = create_and_start("node-1");
    calls.extend([
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::Stop(true),
        Call::Task("vzstop", None),
        // Retry: resume the stop wait, then delete.
        Call::Task("vzstop", Some("OK")),
        Call::Find(Some("node-1")),
        Call::State("stopped", None),
        Call::Destroy(true),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(DEFAULT_VMID_MIN as u32, VmidOccupancy::Free),
        Call::Find(None),
    ]);
    let Some(f) = Fixture::new(calls).await else {
        return;
    };
    let host = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(f.config_version(host).await, 1);

    // Delete runs under the gateway's own job: its lease does not block it.
    lease(&f, true, false).await;
    assert!(matches!(
        GatewayProvider.delete(&f.ctx(), &mut r).await,
        Outcome::Wait(..)
    ));
    assert_eq!(r.status.task, Some(ct_upid("vzstop").to_string()));
    sqlx::query("update resources set status = $2 where id = $1")
        .bind(f.id)
        .bind(Json(&r.status))
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        f.placement().await,
        Some((Some(DEFAULT_VMID_MIN), Some(host)))
    );
    assert_eq!(f.config_version(host).await, 1);
    // A stale reconcile must not start the container again.
    let mut stale = f.resource().await;
    assert!(matches!(f.reconcile(&mut stale).await, Outcome::Wait(..)));

    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut r).await,
        Outcome::Done
    );
    assert_eq!(r.status.task, None);
    assert_eq!(r.status.ct_vmid, None);
    assert_eq!(f.placement().await, Some((None, Some(host))));
    assert_eq!(f.config_version(host).await, 2);
    f.pve.assert_finished();
}

#[tokio::test]
async fn delete_in_deleting_project_removes_container_and_releases_vmid() {
    let mut calls = create_and_start("node-1");
    calls.extend([
        Call::Find(Some("node-1")),
        Call::State("stopped", None),
        Call::Destroy(true),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(DEFAULT_VMID_MIN as u32, VmidOccupancy::Free),
        Call::Find(None),
    ]);
    let Some(f) = Fixture::new(calls).await else {
        return;
    };
    let host = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(r.project_id.as_uuid())
        .execute(&f.pool)
        .await
        .unwrap();

    // The project's finalize job waits for this delete, so it must not wait
    // for the project: it removes the container and frees the VMID itself.
    lease(&f, true, false).await;
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut r).await,
        Outcome::Done
    );
    assert_eq!(r.status.ct_vmid, None);
    assert_eq!(f.placement().await, Some((None, Some(host))));
    let vmids: i64 = sqlx::query_scalar("select count(*) from vmids")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(vmids, 0);
    // Twice is the same: no Proxmox call, nothing reserved again.
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut r).await,
        Outcome::Done
    );
    assert_eq!(f.placement().await, Some((None, Some(host))));
    f.pve.assert_finished();

    // A stale reconcile in the deleting project still reserves nothing.
    let mut stale = f.resource().await;
    assert!(matches!(f.reconcile(&mut stale).await, Outcome::Wait(..)));
    assert_eq!(f.placement().await, Some((None, Some(host))));
}

/// Marks the gateway's own reconcile job, and optionally its VPC's job, as
/// leased by a running worker.
async fn lease(f: &Fixture, gateway: bool, vpc: bool) {
    sqlx::query(
        "update jobs set lease_owner = case when $2 then 'worker-gw' end,
                lease_expires_at = case when $2 then now() + interval '1 minute' end
         where resource_id = $1",
    )
    .bind(f.id)
    .bind(gateway)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into jobs (job_type, dedupe_key, resource_id, lease_owner, lease_expires_at)
         select 'reconcile', 'reconcile:' || parent_id, parent_id, 'worker-vpc',
                now() + interval '1 minute'
         from resources where id = $1 and $2
         on conflict (dedupe_key) do nothing",
    )
    .bind(f.id)
    .bind(vpc)
    .execute(&f.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn recursive_delete_waits_for_a_running_gateway_reconcile() {
    let mut calls = create_and_start("node-1");
    calls.extend([
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::Stop(true),
        Call::Task("vzstop", Some("OK")),
        Call::Destroy(true),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(DEFAULT_VMID_MIN as u32, VmidOccupancy::Free),
        Call::Find(None),
    ]);
    let Some(f) = Fixture::new(calls).await else {
        return;
    };
    let host = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    assert_eq!(f.reconcile(&mut r).await, watching());

    // The VPC's delete recurses into the gateway while another worker still
    // runs the gateway's reconcile: no Proxmox call, nothing released.
    lease(&f, true, true).await;
    for _ in 0..2 {
        assert_eq!(
            GatewayProvider.delete(&f.ctx(), &mut r).await,
            Outcome::Wait(
                "R1/R3 gateway reconcile still running".into(),
                Duration::from_secs(5)
            )
        );
        assert_eq!(
            f.placement().await,
            Some((Some(DEFAULT_VMID_MIN), Some(host)))
        );
    }

    lease(&f, false, true).await;
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut r).await,
        Outcome::Done
    );
    assert_eq!(f.placement().await, Some((None, Some(host))));
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_delete_during_create_or_start_stops_the_reconcile() {
    // Create: the marker lands after placement, before create.
    let Some(f) = Fixture::new([]).await else {
        return;
    };
    f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    f.pve.push([Call::EnsureDuringDelete(f.pool.clone(), f.id)]);
    let deleting = Outcome::Wait(
        "gateway deletion is in progress".into(),
        Duration::from_secs(5),
    );
    let mut r = f.resource().await;
    assert_eq!(f.reconcile(&mut r).await, deleting);
    assert!(f.pve.created().is_empty());
    assert_eq!(f.placement().await.unwrap().0, None);
    f.pve.assert_finished();

    // Start: the marker lands before a stopped container is started.
    let f = Fixture::new([Call::Ensure("node-1", false)]).await.unwrap();
    f.seed_active_vmid().await;
    f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    f.pve.push([
        Call::FindDuringDelete(f.pool.clone(), f.id, Some("node-1")),
        Call::State("stopped", None),
    ]);
    let mut r = f.resource().await;
    assert_eq!(f.reconcile(&mut r).await, deleting);
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_container_gone_after_find_waits() {
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", false),
        Call::Find(Some("node-1")),
        Call::Gone,
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::Find(Some("node-1")),
    ])
    .await
    else {
        return;
    };
    f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    f.seed_active_vmid().await;
    let mut r = f.resource().await;
    assert!(matches!(f.reconcile(&mut r).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("R3' ")));
    assert_eq!(f.reconcile(&mut r).await, watching());
    f.pve.assert_finished();
}

#[tokio::test]
async fn fresh_create_retries_after_a_pool_lookup_503() {
    let Some(f) = create_preflight_failure().await else {
        return;
    };
    f.pve.push([Call::Ensure("node-1", false)]);
    if f.placement().await.unwrap().0.is_some() {
        f.pve.push([Call::Find(None)]);
    }
    f.pve.push(create_and_start("node-1").into_iter().skip(1));
    let mut retry = f.resource().await;
    assert_eq!(f.reconcile(&mut retry).await, watching());
    assert_eq!(f.pve.created().len(), 1);
    f.pve.assert_finished();
}

#[tokio::test]
async fn delete_after_a_fresh_create_pool_lookup_503_completes_without_a_reservation() {
    let Some(f) = create_preflight_failure().await else {
        return;
    };
    if f.placement().await.unwrap().0.is_some() {
        f.pve.push([Call::Find(None)]);
    }
    let mut deleting = f.resource().await;
    assert_eq!(
        GatewayProvider.delete(&f.ctx(), &mut deleting).await,
        Outcome::Done
    );
    assert_eq!(f.status().await.pending_create_vmids, None);
    let reservations: i64 = sqlx::query_scalar("select count(*) from vmids")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(reservations, 0);
    f.pve.assert_finished();
}

async fn create_preflight_failure() -> Option<Fixture> {
    let f = Fixture::new([
        Call::Ensure("node-1", false),
        Call::CreatePreflightUnavailable,
    ])
    .await?;
    f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
    assert!(f.pve.created().is_empty());
    Some(f)
}

#[tokio::test]
async fn a_create_preflight_refusal_allows_a_retry_with_a_fresh_vmid() {
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", false),
        Call::Find(None),
        Call::CreateRefused,
        Call::Ensure("node-1", false),
        Call::Find(None),
        Call::Create("node-1"),
        Call::Task("vzcreate", Some("OK")),
        Call::FindVmid(DEFAULT_VMID_MIN as u32, None),
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::Find(Some("node-1")),
    ])
    .await
    else {
        return;
    };
    f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    f.seed_active_vmid().await;
    let mut r = f.resource().await;
    assert!(matches!(f.reconcile(&mut r).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("R3' ")));
    assert!(f.pve.created().is_empty());
    let original_vmid = r.status.ct_vmid.unwrap();

    // The guard now passes, but the legacy reservation still lacks proof.
    let mut retry = f.resource().await;
    assert!(matches!(f.reconcile(&mut retry).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("R6'' ")));
    assert_eq!(
        super::stale::stored_pair(&f).await.0,
        Some(original_vmid as i32)
    );
    assert!(f.pve.created().is_empty());
    assert_eq!(f.reconcile(&mut retry).await, watching());
    assert_eq!(f.pve.created().last().unwrap().vmid, original_vmid + 1);
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_lost_container_task_rechecks_proxmox() {
    let missing_task = r#"Parameter verification failed. {"upid":"no such task"}"#;
    let Some(f) = Fixture::new([
        Call::Ensure("node-1", false),
        Call::Create("node-1"),
        Call::Task("vzcreate", None),
        // Proxmox lost the task log; the container is there and stopped.
        Call::TaskError("vzcreate", 400, missing_task),
        Call::Find(Some("node-1")),
        Call::State("stopped", None),
        Call::Find(Some("node-1")),
        Call::Start(true),
        Call::Task("vzstart", Some("OK")),
        Call::SetNets(false),
        Call::Find(Some("node-1")),
    ])
    .await
    else {
        return;
    };
    f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    assert!(matches!(f.reconcile(&mut r).await, Outcome::Wait(..)));
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(f.pve.created().len(), 1);
    f.pve.assert_finished();
}
