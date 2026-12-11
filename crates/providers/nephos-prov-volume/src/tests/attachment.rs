//! Mock Proxmox config and guest-agent calls through the volume reconcile path.

use axum::http::Method;
use nephos_core::provider::Provider;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::*;
use crate::{Volume, VolumeProvider, tests::setup};

const GUEST_VMID: i32 = 10010;

#[derive(Default)]
pub(crate) struct Guest {
    running: bool,
    lose_attach_reply: bool,
    disk: Option<String>,
    alias_ready: bool,
    lose_alias_status: bool,
    alias_command: Option<String>,
    attaches: usize,
    detaches: usize,
}

impl Guest {
    pub(crate) fn respond(
        &mut self,
        path: &str,
        method: &Method,
        body: &[u8],
    ) -> Option<(u16, Value)> {
        let node = "node-1";
        let member = json!({"type":"qemu", "node":node, "vmid":GUEST_VMID});
        if path.ends_with("/cluster/resources") {
            return Some((200, json!([member])));
        }
        if path.ends_with("/pools/nephos") {
            return Some((200, json!({"members":[member]})));
        }
        if !path.contains("/qemu/10010/") {
            return None;
        }
        let form = std::str::from_utf8(body).unwrap();
        let response = if path.ends_with("/config") && method == Method::GET {
            let mut config = json!({"tags":"nephos-managed","digest":"abcd","scsi1":"local-lvm:vm-10010-disk-0"});
            if let Some(disk) = &self.disk {
                config["scsi2"] = json!(disk);
            }
            config
        } else if path.ends_with("/config") && method == Method::PUT {
            assert!(form.contains("digest=abcd"), "{form}");
            if form.contains("delete=scsi2") {
                self.detaches += 1;
                assert!(self.disk.take().is_some());
            } else {
                self.attaches += 1;
                assert!(self.disk.is_none(), "duplicate attachment");
                self.disk = Some(
                    form.split('&')
                        .find_map(|kv| kv.strip_prefix("scsi2="))
                        .unwrap()
                        .replace("%3A", ":")
                        .replace("%2C", ",")
                        .replace("%3D", "="),
                );
                if std::mem::take(&mut self.lose_attach_reply) {
                    return Some((500, json!({})));
                }
            }
            Value::Null
        } else if path.ends_with("/status/current") {
            json!({"status": if self.running {"running"} else {"stopped"}})
        } else if path.ends_with("/agent/exec") {
            assert!(self.running);
            if let Some(previous) = self.alias_command.replace(form.into()) {
                assert_eq!(form, previous, "alias retry must use the same rule");
            }
            json!({"pid": 123})
        } else if path.ends_with("/agent/exec-status") {
            if self.alias_ready && std::mem::take(&mut self.lose_alias_status) {
                return Some((500, json!({})));
            }
            json!({"exited": self.alias_ready, "exitcode": 0})
        } else {
            panic!("unexpected VM request: {method} {path}");
        };
        Some((200, response))
    }
}

async fn seed_guest(pool: &PgPool, r: &Volume) -> Uuid {
    sqlx::query("insert into vmids (vmid, purpose) values ($1, 'vm')")
        .bind(GUEST_VMID)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query_scalar(
        "with vpc as (
            insert into resources (project_id, kind, name) values ($1, 'vpc', 'net') returning id
         ), net as (
            insert into vpcs (id, vrf_vni, sdn_zone) select id, 1000, 'testnet' from vpc returning id
         ), sub as (
            insert into resources (project_id, kind, name) values ($1, 'subnet', 'sub') returning id
         ), subnet as (
            insert into subnets (id, vpc_id, cidr, vni, vnet_id)
            select sub.id, net.id, '172.16.5.0/24', 1001, 'testsub' from sub, net returning id
         ), release as (
            insert into image_releases (distro, release, display_name)
            values ('debian', '12', 'Debian 12') returning id
         ), build as (
            insert into image_builds (release_id, serial, reason, test_result)
            select id, '1', 'manual', 'full' from release returning id
         ), guest as (
            insert into resources (project_id, kind, name, phase)
            values ($1, 'vm', 'guest', 'ready') returning id
         )
         insert into virtual_machines
            (id, vmid, subnet_id, host_id, image_build_id, boot_storage_class_id,
             vcpu, memory_mib, boot_disk_gib, mac_address, login_user)
         select guest.id, $2, subnet.id, h.id, build.id, $3, 2, 2048, 20, '02:00:00:00:00:01', 'debian'
         from guest, subnet, build, hosts h returning id",
    )
    .bind(r.project_id.as_uuid()).bind(GUEST_VMID).bind(r.spec.storage_class_id)
    .fetch_one(pool).await.unwrap()
}

async fn actual(ctx: &VolumeCtx, volume: Uuid) -> (Option<Uuid>, Option<i16>) {
    sqlx::query_as("select vm_id, scsi_slot from volumes where id = $1")
        .bind(volume)
        .fetch_one(&ctx.pool)
        .await
        .unwrap()
}

async fn step(ctx: &VolumeCtx, r: &mut Volume, name: &str) {
    let outcome = VolumeProvider.reconcile(ctx, r).await;
    assert!(
        matches!(&outcome, Outcome::Progress(step) if step.name == name),
        "{outcome:?}"
    );
}

async fn exercise(running: bool) {
    let (_db, ctx, mut r, mock) = setup().await;
    step(&ctx, &mut r, "place volume").await;
    mock.lock().unwrap().vmid = r.status.placement.as_ref().unwrap().owner_vmid as u32;
    let vm = seed_guest(&ctx.pool, &r).await;
    let volume = r.id.as_uuid();
    sqlx::query("update volumes set desired_vm_id = $2 where id = $1")
        .bind(volume)
        .bind(vm)
        .execute(&ctx.pool)
        .await
        .unwrap();
    mock.lock().unwrap().guest = Some(Guest {
        running,
        lose_attach_reply: true,
        lose_alias_status: running,
        ..Guest::default()
    });

    step(&ctx, &mut r, "create disk").await;
    step(&ctx, &mut r, "reserve data slot").await;
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Wait(..)
    ));
    assert_eq!(actual(&ctx, volume).await, (None, None));
    // Restart with stale in-memory status after the accepted write lost its response.
    r.status = Default::default();
    step(&ctx, &mut r, "attach disk").await;
    assert_eq!(actual(&ctx, volume).await, (Some(vm), Some(2)));

    if !running {
        assert!(matches!(
            VolumeProvider.reconcile(&ctx, &mut r).await,
            Outcome::Wait(..)
        ));
        let mut mock = mock.lock().unwrap();
        let guest = mock.guest.as_mut().unwrap();
        assert!(guest.alias_command.is_none());
        guest.running = true;
    }
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Wait(..)
    ));
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Wait(..)
    ));
    mock.lock().unwrap().guest.as_mut().unwrap().alias_ready = true;
    if running {
        // QGA consumed the final result before the HTTP reply arrived.
        for _ in 0..2 {
            assert!(matches!(
                VolumeProvider.reconcile(&ctx, &mut r).await,
                Outcome::Wait(..)
            ));
        }
    }
    step(&ctx, &mut r, "install disk alias").await;
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Done
    ));

    sqlx::query("update volumes set desired_vm_id = null where id = $1")
        .bind(volume)
        .execute(&ctx.pool)
        .await
        .unwrap();
    step(&ctx, &mut r, "prepare disk detach").await;
    mock.lock().unwrap().guest.as_mut().unwrap().running = running;
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Wait(..)
    ));
    r.status = Default::default();
    step(&ctx, &mut r, "detach disk").await;
    assert_eq!(actual(&ctx, volume).await, (None, None));
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Done
    ));

    let state = mock.lock().unwrap();
    assert!(state.disk);
    assert_eq!(state.deletes, 0);
    let guest = state.guest.as_ref().unwrap();
    assert_eq!((guest.attaches, guest.detaches), (1, 1));
    assert!(
        guest
            .alias_command
            .as_ref()
            .unwrap()
            .contains(&format!("nephos-vol-{volume}"))
    );
}

#[tokio::test]
async fn running_guest_attaches_and_detaches_once_after_a_lost_reply() {
    exercise(true).await;
}

#[tokio::test]
async fn stopped_guest_attaches_then_installs_alias_after_boot() {
    exercise(false).await;
}
