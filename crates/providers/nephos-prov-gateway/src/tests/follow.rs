//! A built gateway follows its VPC and is rebuilt when lost (NET-11, ARC-03).

use super::create::create_and_start;
use super::*;

/// The calls of a reconcile that finds a running container.
fn running(sync: bool) -> Vec<Call> {
    vec![
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::SetNets(sync),
        Call::Find(Some("node-1")),
    ]
}

/// A gateway built on node-1 with one subnet, `vneta`.
pub(super) async fn built(
    more: impl IntoIterator<Item = Call>,
) -> Option<(Fixture, uuid::Uuid, Resource<GatewaySpec, GatewayStatus>)> {
    let mut calls = create_and_start("node-1");
    calls.extend(more);
    let f = Fixture::new(calls).await?;
    let host = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    let mut r = f.resource().await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert!(r.status.created);
    Some((f, host, r))
}

fn bridges(legs: &[LxcNet]) -> Vec<&str> {
    legs.iter().map(|leg| leg.bridge.as_str()).collect()
}

/// Rejects the bump in Postgres after Proxmox has accepted the new legs.
async fn fail_config_bump(f: &Fixture, r: &mut Resource<GatewaySpec, GatewayStatus>) {
    sqlx::query("alter table hosts add constraint test_config_bump check (config_version < 2)")
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(matches!(
        f.reconcile(r).await,
        Outcome::Failed(error) if error.reason == "could not update the gateway allocation"
    ));
    assert!(bump_pending(f).await);
    sqlx::query("alter table hosts drop constraint test_config_bump")
        .execute(&f.pool)
        .await
        .unwrap();
}

/// Whether the gateway still owes its host a config bump.
async fn bump_pending(f: &Fixture) -> bool {
    sqlx::query_scalar("select config_bump_pending from vpc_gateways where id = $1")
        .bind(f.id)
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn adding_a_subnet_adds_a_leg_and_bumps_the_host() {
    let Some((f, host, mut r)) = built(running(true)).await else {
        return;
    };
    assert_eq!(f.config_version(host).await, 1);
    f.subnet("10.10.41.0/24", "vnetb", false).await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    let sent = f.pve.set_nets();
    assert_eq!(sent.len(), 1);
    assert_eq!(bridges(&sent[0]), ["vneta", "vnetb"]);
    assert_eq!(sent[0][1].ip.as_deref(), Some("10.10.41.2/24"));
    assert_eq!(sent[0][1].gateway, None);
    assert_eq!(f.config_version(host).await, 2);
    assert_eq!(f.pve.created().len(), 1);
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_failed_bump_after_a_leg_change_bumps_on_the_next_run() {
    let Some((f, host, mut r)) =
        built(running(true).into_iter().take(3).chain(running(false))).await
    else {
        return;
    };
    f.subnet("10.10.41.0/24", "vnetb", false).await;
    fail_config_bump(&f, &mut r).await;
    assert_eq!(f.config_version(host).await, 1);

    assert_eq!(f.reconcile(&mut r).await, watching());
    assert!(!bump_pending(&f).await);
    assert_eq!(f.config_version(host).await, 2);
    let sent = f.pve.set_nets();
    assert_eq!(sent.len(), 2);
    assert_eq!(bridges(&sent[0]), ["vneta", "vnetb"]);
    assert_eq!(sent[0], sent[1]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn removing_a_subnet_removes_its_leg() {
    let Some(f) = Fixture::new(create_and_start("node-1").into_iter().chain(running(true))).await
    else {
        return;
    };
    let host = f.host_with_storage("node-1").await;
    f.subnet("10.10.40.0/24", "vneta", false).await;
    f.subnet("10.10.41.0/24", "vnetb", false).await;
    let mut r = f.resource().await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    sqlx::query("update resources set deleting_at = now() where name = 'vnetb'")
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(f.reconcile(&mut r).await, watching());
    let sent = f.pve.set_nets();
    assert_eq!(sent.len(), 1);
    assert_eq!(bridges(&sent[0]), ["vneta"]);
    assert_eq!(sent[0][0].gateway.as_deref(), Some("10.10.40.1"));
    assert_eq!(f.config_version(host).await, 2);
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_bump_marked_before_a_lost_leg_change_is_made_on_the_next_run() {
    // The worker died after Proxmox accepted the legs: the next SetNets is a no-op.
    let Some((f, host, mut r)) = built(running(false)).await else {
        return;
    };
    sqlx::query("update vpc_gateways set config_bump_pending = true where id = $1")
        .bind(f.id)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(f.config_version(host).await, 2);
    assert!(!bump_pending(&f).await);
    f.pve.assert_finished();
}

#[tokio::test]
async fn removing_the_last_subnet_stops_the_container_until_a_subnet_returns() {
    let calls = [
        Call::Find(Some("node-2")),
        Call::Find(Some("node-1")),
        Call::State("running", Some("backup")),
    ]
    .into_iter()
    .chain(running(true).into_iter().take(3))
    .chain(running(false).into_iter().take(3))
    .chain([Call::Stop(true), Call::Task("vzstop", Some("OK"))])
    .chain([
        Call::Find(Some("node-1")),
        Call::State("stopped", None),
        Call::SetNets(false),
        Call::Find(Some("node-1")),
        Call::State("stopped", None),
        Call::Find(Some("node-1")),
        Call::Start(true),
        Call::Task("vzstart", Some("OK")),
        Call::SetNets(true),
        Call::Find(Some("node-1")),
    ]);
    let Some((f, host, mut r)) = built(calls).await else {
        return;
    };
    sqlx::query("update resources set deleting_at = now() where name = 'vneta'")
        .execute(&f.pool)
        .await
        .unwrap();
    let wait = Outcome::Wait(
        "gateway waits for its first subnet".into(),
        Duration::from_secs(10),
    );
    // Leave a container on the wrong node or a locked container alone.
    assert_eq!(f.reconcile(&mut r).await, wait);
    assert_eq!(f.reconcile(&mut r).await, wait);
    assert!(f.pve.set_nets().is_empty());

    // A failed bump leaves the container running and the bump pending.
    fail_config_bump(&f, &mut r).await;
    assert_eq!(f.config_version(host).await, 1);
    // The retry bumps, then stops the container so the removals apply.
    assert_eq!(f.reconcile(&mut r).await, wait);
    assert_eq!(f.config_version(host).await, 2);
    assert!(!bump_pending(&f).await);
    // A stopped container stays stopped, with no more bumps.
    assert_eq!(f.reconcile(&mut r).await, wait);
    assert_eq!(f.config_version(host).await, 2);

    // A subnet returns: the container starts and gets its leg.
    sqlx::query("update resources set deleting_at = null where name = 'vneta'")
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(f.config_version(host).await, 3);
    let sent = f.pve.set_nets();
    assert_eq!(sent.len(), 4);
    assert!(sent[..3].iter().all(Vec::is_empty));
    assert_eq!(bridges(&sent[3]), ["vneta"]);
    f.pve.assert_finished();
}

#[tokio::test]
async fn unchanged_subnets_send_no_update() {
    let Some((f, host, mut r)) = built(running(false)).await else {
        return;
    };
    assert_eq!(f.reconcile(&mut r).await, watching());
    // Proxmox reported no change: the legs were the created ones and the
    // host config was not bumped again.
    let sent = f.pve.set_nets();
    assert_eq!(sent.len(), 1);
    assert_eq!(bridges(&sent[0]), ["vneta"]);
    assert_eq!(sent[0], f.pve.created()[0].nets);
    assert_eq!(f.config_version(host).await, 1);
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_pool_only_miss_rebuilds_with_a_fresh_vmid_and_retires_the_old_one() {
    let old = DEFAULT_VMID_MIN as u32;
    let Some((f, host, mut r)) = built([
        Call::FindVmid(old, None),
        Call::Create("node-1"),
        Call::Task("vzcreate", Some("OK")),
        Call::FindVmid(old, None),
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::Find(Some("node-1")),
        Call::FindVmid(old, None),
        Call::Occupancy(old, VmidOccupancy::Occupied),
        Call::FindVmid(old + 1, Some("node-1")),
        Call::State("running", None),
        Call::SetNets(false),
        Call::FindVmid(old + 1, Some("node-1")),
    ])
    .await
    else {
        return;
    };
    assert_eq!(f.config_version(host).await, 1);
    assert!(matches!(f.reconcile(&mut r).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("R6'' ")));
    assert_eq!(f.pve.created().len(), 1);
    assert_eq!(super::stale::stored_pair(&f).await.0, Some(old as i32));
    // The container was created with its legs: no leg update.
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(f.pve.created().len(), 2);
    assert_eq!(f.pve.created()[1].vmid, old + 1);
    assert!(f.pve.set_nets().is_empty());
    assert!(r.status.created);
    // The agent is told about the new container.
    assert_eq!(f.config_version(host).await, 2);
    let mut ctx = f.ctx();
    ctx.test_now = Some(f.status().await.unproven_since[&old].0 + crate::quarantine::INTENT_SETTLE);
    assert_eq!(GatewayProvider.reconcile(&ctx, &mut r).await, watching());
    // Pool membership is absent, but the config still owns the VMID.
    assert_eq!(super::stale::stored_pair(&f).await.0, Some(old as i32));
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_placed_gateway_stays_when_its_host_enters_maintenance() {
    let Some((f, host, mut r)) = built(running(false)).await else {
        return;
    };
    let placement = f.placement().await;
    f.host_with_storage("node-2").await;
    f.put_in_maintenance(host).await;

    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(f.placement().await, placement);
    assert_eq!(r.status.node.as_deref(), Some("node-1"));
    assert!(r.status.created);
    assert_eq!(f.pve.created().len(), 1);
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_new_gateway_skips_a_host_in_maintenance() {
    let Some(f) = Fixture::new(create_and_start("node-2")).await else {
        return;
    };
    let first = f.host_with_storage("node-1").await;
    let second = f.host_with_storage("node-2").await;
    f.put_in_maintenance(first).await;
    f.subnet("10.10.40.0/24", "vneta", false).await;

    let mut r = f.resource().await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(
        f.placement().await,
        Some((Some(DEFAULT_VMID_MIN), Some(second)))
    );
    assert_eq!(r.status.node.as_deref(), Some("node-2"));
    f.pve.assert_finished();
}

#[tokio::test]
async fn gateway_placement_and_vm_dhcp_allocation_finish_on_the_same_host() {
    let Some((f, host, mut r)) = built(running(false)).await else {
        return;
    };
    let vm: uuid::Uuid = sqlx::query_scalar(
        "with subnet as (
             select s.id, r.project_id from subnets s join resources r on r.id = s.id
         ), resource as (
             insert into resources (project_id, kind, name)
             select project_id, 'vm', 'test-vm' from subnet returning id
         ), release as (
             insert into image_releases (distro, release, display_name)
             values ('ubuntu', '24.04', 'Ubuntu') returning id
         ), build as (
             insert into image_builds (release_id, serial, reason)
             select id, '1', 'new_release' from release returning id
         ), vmid as (
             insert into vmids (vmid, purpose) values ($2, 'vm') returning vmid
         )
         insert into virtual_machines (id, vmid, subnet_id, host_id, image_build_id,
             vcpu, memory_mib, boot_disk_gib, boot_storage_class_id, mac_address, login_user)
         select resource.id, vmid.vmid, subnet.id, $1, build.id, 2, 1024, 10, sc.id,
             'aa:bb:cc:dd:ee:ff', 'ubuntu'
         from resource, vmid, subnet, build, storage_classes sc where sc.is_default
         returning id",
    )
    .bind(host)
    .bind(DEFAULT_VMID_MIN + 1)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let mut dhcp = f.pool.begin().await.unwrap();
    // Pause the DHCP transaction after locking the host and before sharing
    // the gateway row, as in nephos-prov-vm's allocate_and_bump.
    sqlx::query("select id from hosts where id = $1 for no key update")
        .bind(host)
        .execute(&mut *dhcp)
        .await
        .unwrap();

    let reconcile = f.reconcile(&mut r);
    tokio::pin!(reconcile);
    let timeout = Duration::from_secs(5);
    let wait_for_lock = async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "select exists (select 1 from pg_locks
                 where not granted and pg_backend_pid() = any(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *dhcp)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        outcome = &mut reconcile => panic!("gateway placement bypassed the host lock: {outcome:?}"),
        blocked = tokio::time::timeout(timeout, wait_for_lock) => blocked.expect("placement waits for DHCP's host lock"),
    }
    let finish_dhcp = async {
        sqlx::query("select host_id from vpc_gateways where id = $1 for share")
            .bind(f.id)
            .execute(&mut *dhcp)
            .await
            .unwrap();
        let address = nephos_ipam::allocate_vm_address_in(&mut dhcp, vm)
            .await
            .unwrap();
        nephos_store::gateways::bump_host_config(&mut *dhcp, host)
            .await
            .unwrap();
        dhcp.commit().await.unwrap();
        address
    };
    let (outcome, address) =
        tokio::time::timeout(timeout, async { tokio::join!(reconcile, finish_dhcp) })
            .await
            .expect("placement and DHCP both finish");
    assert_eq!(address, std::net::Ipv4Addr::new(10, 10, 40, 3));
    assert_eq!(outcome, watching());
    assert_eq!(
        f.placement().await,
        Some((Some(DEFAULT_VMID_MIN), Some(host)))
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn an_unhealthy_host_moves_the_gateway_without_touching_the_old_node() {
    let Some((f, host1, mut r)) = built([
        Call::Ensure("node-2", false),
        Call::Create("node-2"),
        Call::Task("vzcreate", Some("OK")),
        // Left on the old node: no stop, no delete.
        Call::FindVmid(DEFAULT_VMID_MIN as u32, Some("node-1")),
        Call::State("stopped", None),
        Call::Find(Some("node-2")),
        Call::State("running", None),
        Call::Find(Some("node-2")),
    ])
    .await
    else {
        return;
    };
    let host2 = f.host_with_storage("node-2").await;
    f.set_host_alive(host1, false).await;
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(r.status.node.as_deref(), Some("node-2"));
    assert_eq!(r.status.ct_vmid, Some(DEFAULT_VMID_MIN as u32 + 1));
    assert_eq!(f.pve.created().len(), 2);
    assert_eq!(f.placement().await.map(|p| p.1), Some(Some(host2)));
    assert_eq!(f.config_version(host2).await, 1);
    assert_eq!(f.config_version(host1).await, 1);
    assert_eq!(
        super::stale::stored_pair(&f).await,
        (Some(DEFAULT_VMID_MIN), Some("node-1".into()))
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_delete_refusal_keeps_the_leftover_reserved() {
    let Some((f, _, mut r)) = built([
        Call::Find(Some("node-2")),
        Call::State("stopped", None),
        Call::DestroyError(403, "permission denied"),
    ])
    .await
    else {
        return;
    };
    f.host("node-2").await;
    assert!(matches!(
        f.reconcile(&mut r).await,
        Outcome::Wait(reason, _) if reason.as_str().starts_with("R7 ")
    ));
    assert_eq!(
        f.status().await.removals[&(DEFAULT_VMID_MIN as u32)],
        crate::teardown::DestroyAttempt::Submitting
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_transient_error_removing_the_leftover_waits() {
    let Some((f, _, mut r)) = built([
        Call::Find(Some("node-2")),
        Call::State("stopped", None),
        Call::DestroyError(503, "node unavailable"),
    ])
    .await
    else {
        return;
    };
    f.host("node-2").await;
    assert_eq!(
        f.reconcile(&mut r).await,
        Outcome::Wait(
            "R7 waiting to confirm gateway delete submission".into(),
            Duration::from_secs(30),
        )
    );
    f.pve.assert_finished();
}

#[tokio::test]
async fn a_leftover_on_a_node_without_a_host_row_is_removed() {
    let Some((f, _, mut r)) = built([
        Call::Find(Some("node-2")),
        Call::State("running", None),
        Call::Stop(true),
        Call::Task("vzstop", Some("OK")),
        Call::Destroy(true),
        Call::Task("vzdestroy", Some("OK")),
        Call::Occupancy(DEFAULT_VMID_MIN as u32, VmidOccupancy::Free),
        Call::Find(None),
        Call::Create("node-1"),
        Call::Task("vzcreate", Some("OK")),
        Call::Find(Some("node-1")),
        Call::State("running", None),
        Call::Find(Some("node-1")),
    ])
    .await
    else {
        return;
    };
    assert_eq!(f.reconcile(&mut r).await, watching());
    assert_eq!(f.pve.created().len(), 2);
    f.pve.assert_finished();
}
