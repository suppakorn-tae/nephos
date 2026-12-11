//! Observe and reconcile independent block disks on guarded, same-host guests.

use nephos_core::provider::Outcome;
use pve_client::{AgentExec, PowerState, VolumeOwner};
use serde::{Deserialize, Serialize};
use sqlx::{Acquire, PgConnection, types::Json};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{Error, Result, VolumeCtx, VolumeStatus, progress, retry_write, wait};

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(default)]
pub(super) struct State {
    pub(super) pending: Option<Slot>,
    alias: Alias,
    detaching: bool,
}

impl State {
    pub(super) fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
pub(super) struct Slot {
    pub(super) vm_id: Uuid,
    pub(super) scsi_slot: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
enum Alias {
    #[default]
    Needed,
    Running(u64),
    Ready,
}

#[derive(sqlx::FromRow)]
pub(super) struct VolumeRow {
    pub(super) id: Uuid,
    pub(super) status: Json<VolumeStatus>,
    pub(super) deleting: bool,
    pub(super) error_reason: Option<String>,
    pub(super) size_gib: i32,
    pub(super) storage_class_id: Uuid,
    pub(super) storage_id: Option<Uuid>,
    project_id: Uuid,
    desired_vm_id: Option<Uuid>,
    pub(super) vm_id: Option<Uuid>,
    pub(super) scsi_slot: Option<i16>,
}

impl VolumeRow {
    pub(super) async fn lock(tx: &mut PgConnection, id: Uuid) -> Result<Option<Self>> {
        Ok(sqlx::query_as(
            "select v.id, r.status, r.deleting_at is not null as deleting,
                    r.error_reason, v.size_gib, v.storage_class_id, v.storage_id,
                    r.project_id, v.desired_vm_id, v.vm_id, v.scsi_slot
             from resources r join volumes v on v.id = r.id
             where r.id = $1 for no key update of r, v",
        )
        .bind(id)
        .fetch_optional(tx)
        .await?)
    }
}

#[derive(sqlx::FromRow)]
pub(super) struct Target {
    pub(super) vmid: i32,
    same_host: bool,
    pub(super) deleting: bool,
}

pub(super) async fn target(
    tx: &mut PgConnection,
    row: &VolumeRow,
    vm_id: Uuid,
) -> Result<Option<Target>> {
    // VM deletion locks the VM before loading volumes. NOWAIT lets that
    // transaction proceed when it already holds the VM and needs this volume.
    let mut lock = tx.begin().await?;
    let vm = sqlx::query_as::<_, Target>(
        "select vm.vmid, coalesce(vm.host_id = s.host_id, false) as same_host,
                r.deleting_at is not null as deleting
         from virtual_machines vm join resources r on r.id = vm.id
         left join host_storages s on s.id = $3
         where vm.id = $1 and r.project_id = $2
         for no key update of vm, r nowait",
    )
    .bind(vm_id)
    .bind(row.project_id)
    .bind(row.storage_id)
    .fetch_optional(&mut *lock)
    .await;
    match vm {
        Err(err) if err.as_database_error().and_then(|e| e.code()).as_deref() == Some("55P03") => {
            lock.rollback().await?;
            Ok(None)
        }
        result => {
            let vm = result?
                .filter(|vm| vm.same_host)
                .ok_or(Error::AttachmentTarget(vm_id))?;
            lock.commit().await?;
            Ok(Some(vm))
        }
    }
}

pub(super) async fn reconcile(
    ctx: &VolumeCtx,
    tx: &mut PgConnection,
    row: &VolumeRow,
    state: &mut State,
    owner: &VolumeOwner,
    deleting: bool,
) -> Result<Option<Outcome>> {
    let id = row.id;
    let actual = row.vm_id.zip(row.scsi_slot).map(|(vm_id, scsi_slot)| Slot {
        vm_id,
        scsi_slot: scsi_slot as u8,
    });
    let desired = row.desired_vm_id.filter(|_| !deleting);
    let slot = actual.or(state.pending);
    let Some(vm_id) = slot.map(|slot| slot.vm_id).or(desired) else {
        return Ok(None);
    };
    // Validate a new destination before unplugging a disk from its old guest.
    if let Some(desired) = desired.filter(|desired| !state.detaching && *desired != vm_id) {
        match target(tx, row, desired).await? {
            Some(vm) if !vm.deleting => {}
            _ => return Ok(Some(wait("waiting for the destination Virtual Machine"))),
        }
    }
    let Some(vm) = target(tx, row, vm_id).await? else {
        return Ok(Some(wait("waiting for the Virtual Machine lock")));
    };
    if vm.deleting {
        return Ok(Some(wait(
            "waiting for Virtual Machine deletion to clear the attachment",
        )));
    }
    let vmid = u32::try_from(vm.vmid).map_err(|_| Error::Attachment(vm_id))?;
    let serial = short_serial(id);
    let outcome = match slot {
        Some(slot) if state.detaching => {
            match ctx
                .pve
                .detach_volume_disk(owner, vmid, slot.scsi_slot)
                .await
            {
                Ok(true) => wait("confirming the volume was unplugged"),
                Ok(false) => {
                    set_actual(tx, id, None).await?;
                    *state = State::default();
                    progress(3, "detach disk")
                }
                Err(err) => retry_write(err)?,
            }
        }
        Some(_) if desired != Some(vm_id) => {
            // Keep completing the same detach after a crash or a new PATCH.
            state.detaching = true;
            progress(2, "prepare disk detach")
        }
        Some(slot) if actual.is_none() => {
            // A failed response or transaction can leave the exact reserved
            // disk in the slot. The guard observes it without reattaching.
            match ctx
                .pve
                .attach_volume_disk(owner, vmid, slot.scsi_slot, &serial)
                .await
            {
                Ok(true) => wait("confirming the volume was plugged in"),
                Ok(false) => {
                    set_actual(tx, id, Some(slot)).await?;
                    state.pending = None;
                    progress(5, "attach disk")
                }
                Err(err) => retry_write(err)?,
            }
        }
        Some(_) => match apply_alias(ctx, state, id, vmid, &serial).await {
            Ok(outcome) => return Ok(outcome),
            Err(err) => retry_write(err)?,
        },
        None => {
            let vm = match ctx.pve.find_vm(vmid).await {
                Ok(Some(vm))
                    if row
                        .status
                        .0
                        .placement
                        .as_ref()
                        .is_some_and(|place| vm.node == place.node) =>
                {
                    vm
                }
                Ok(_) => return Err(Error::AttachmentTarget(vm_id)),
                Err(err) => return retry_write(err).map(Some),
            };
            let used: Vec<i16> = sqlx::query_scalar(
                "select scsi_slot from volumes where vm_id = $1
                 union
                 select (status #>> '{attachment,pending,scsi_slot}')::smallint
                 from resources where kind = 'volume'
                 and status #>> '{attachment,pending,vm_id}' = $1::uuid::text",
            )
            .bind(vm_id)
            .fetch_all(&mut *tx)
            .await?;
            let scsi_slot = (1..=30)
                .find(|n| {
                    !used.contains(&i16::from(*n)) && !vm.config.contains_key(&format!("scsi{n}"))
                })
                .ok_or(Error::NoDataSlot)?;
            state.pending = Some(Slot { vm_id, scsi_slot });
            progress(4, "reserve data slot")
        }
    };
    Ok(Some(outcome))
}

async fn set_actual(tx: &mut PgConnection, id: Uuid, slot: Option<Slot>) -> Result<()> {
    sqlx::query("update volumes set vm_id = $2, scsi_slot = $3 where id = $1")
        .bind(id)
        .bind(slot.map(|slot| slot.vm_id))
        .bind(slot.map(|slot| i16::from(slot.scsi_slot)))
        .execute(tx)
        .await?;
    Ok(())
}

fn short_serial(id: Uuid) -> String {
    // The trailing bits include the random portion of a UUIDv7. Proxmox
    // limits the serial to 20 bytes and checks for collisions at attach.
    id.simple().to_string().split_off(12)
}

async fn apply_alias(
    ctx: &VolumeCtx,
    state: &mut State,
    id: Uuid,
    vmid: u32,
    serial: &str,
) -> pve_client::Result<Option<Outcome>> {
    use nephos_core::provider::UserError;
    match state.alias {
        Alias::Needed => {
            if ctx.pve.vm_status(vmid).await?.power() != PowerState::Running {
                return Ok(Some(Outcome::Wait(
                    "waiting for the Virtual Machine to start and install the disk alias".into(),
                    std::time::Duration::from_secs(30),
                )));
            }
            let alias = format!("nephos-vol-{id}");
            // Only the provider-generated hexadecimal serial and UUID alias
            // enter the guest command, via its positional arguments.
            let exec = AgentExec::new(["sh", "-ec", INSTALL_ALIAS, "sh", serial, &alias]);
            state.alias = Alias::Running(ctx.pve.agent_exec(vmid, &exec).await?);
            Ok(Some(wait("waiting for the guest disk alias")))
        }
        Alias::Running(pid) => {
            let result = match ctx.pve.agent_exec_status(vmid, pid).await {
                // QEMU discards the result after a successful poll. A lost
                // reply or guest reboot can leave an unobservable PID. The
                // install is idempotent, so run it again to verify the alias.
                Err(pve_client::Error::Api {
                    status: 500..=599, ..
                }) => {
                    state.alias = Alias::Needed;
                    return Ok(Some(wait("retrying the guest disk alias")));
                }
                result => result?,
            };
            if !result.exited {
                return Ok(Some(wait("waiting for the guest disk alias")));
            }
            if result.exitcode != Some(0) || result.signal.is_some() {
                state.alias = Alias::Needed;
                return Ok(Some(Outcome::Failed(UserError::new(
                    "the guest could not install the volume by-id alias",
                    None,
                ))));
            }
            state.alias = Alias::Ready;
            Ok(Some(progress(6, "install disk alias")))
        }
        Alias::Ready => Ok(None),
    }
}

// The rule is persistent across guest reboots. Reinstalling it after a lost
// guest-agent reply produces the same file and the same link.
const INSTALL_ALIAS: &str = r#"
rule_dir=/etc/udev/rules.d
mkdir -p "$rule_dir"
rule=$(mktemp "$rule_dir/.nephos-volume.XXXXXX")
trap 'rm -f "$rule"' EXIT
printf 'SUBSYSTEM=="block", ENV{DEVTYPE}=="disk", ENV{ID_SCSI_SERIAL}=="%s", SYMLINK+="disk/by-id/%s"\n' "$1" "$2" > "$rule"
printf 'SUBSYSTEM=="block", ENV{DEVTYPE}=="disk", ENV{ID_SCSI_SERIAL}!="?*", ENV{ID_SERIAL_SHORT}=="%s", SYMLINK+="disk/by-id/%s"\n' "$1" "$2" >> "$rule"
chmod 0644 "$rule"
mv -f "$rule" "$rule_dir/99-nephos-volume-$1.rules"
udevadm control --reload-rules
udevadm trigger --action=change --subsystem-match=block --settle \
    --property-match="ID_SCSI_SERIAL=$1" --property-match="ID_SERIAL_SHORT=$1"
test -b "/dev/disk/by-id/$2"
udevadm info --query=property --name="/dev/disk/by-id/$2" |
    grep -Fx -e "ID_SCSI_SERIAL=$1" -e "ID_SERIAL_SHORT=$1"
"#;

#[cfg(test)]
#[path = "tests/attachment.rs"]
pub(crate) mod tests;
