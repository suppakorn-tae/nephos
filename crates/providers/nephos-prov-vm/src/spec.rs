//! The VM's typed spec and status (the `virtual_machines` subtype table,
//! DB-01), as the provider moves them toward each other.
//!
//! The subtype row is the source of truth between calls: the API writes the
//! spec columns, the provider writes the status columns, and [`Provider::reconcile`]
//! re-reads the row on every call so a retry after a crash sees the same
//! values (ARC-03).

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::error::Error;
use nephos_core::ids::ProjectId;

/// The CPU model of a VM (VM-11).
#[allow(non_camel_case_types)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum CpuType {
    /// Portable baseline that includes AVX2, AES-NI and FMA; the default.
    X86_64_V3,
    /// Pass the real host CPU through (e.g. AVX-512); keeps the VM on hosts
    /// with the same CPU.
    Host,
}

impl CpuType {
    /// The value Proxmox expects in the `cpu` config key.
    pub fn as_pve(self) -> &'static str {
        match self {
            Self::X86_64_V3 => "x86-64-v3",
            Self::Host => "host",
        }
    }

    /// Parses the database value; unknown values are an error.
    pub fn parse(value: &str) -> Result<Self, Error> {
        match value {
            "x86-64-v3" => Ok(Self::X86_64_V3),
            "host" => Ok(Self::Host),
            other => Err(Error::BadRowValue {
                column: "cpu_type",
                value: other.to_owned(),
            }),
        }
    }
}

/// Power state of a VM, mirroring the `vm_power_state` enum.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum VmPowerState {
    /// Saved; the VM does not exist in Proxmox yet.
    #[default]
    Provisioning,
    /// The start step ran; the guest is coming up.
    Booting,
    /// Proxmox reports `running`.
    Running,
    /// Proxmox reports `stopped`.
    Stopped,
    /// A live resize is in flight (VM-05).
    Resizing,
    /// A step failed (VM-06).
    Error,
}

impl VmPowerState {
    /// The value of the `virtual_machines.power_state` column.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provisioning => "provisioning",
            Self::Booting => "booting",
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Resizing => "resizing",
            Self::Error => "error",
        }
    }

    /// Parses the database value; unknown values are an error.
    pub fn parse(value: &str) -> Result<Self, Error> {
        match value {
            "provisioning" => Ok(Self::Provisioning),
            "booting" => Ok(Self::Booting),
            "running" => Ok(Self::Running),
            "stopped" => Ok(Self::Stopped),
            "resizing" => Ok(Self::Resizing),
            "error" => Ok(Self::Error),
            _ => Err(Error::BadRowValue {
                column: "power_state",
                value: value.to_owned(),
            }),
        }
    }
}

/// The power state the user wants the VM to be in. The API writes it and the
/// provider's reconcile brings the observed `power_state` in line with it,
/// so start/stop/restart run as idempotent reconcile operations (VM-07,
/// ARC-03).
#[derive(
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Debug,
    Default,
    Serialize,
    Deserialize,
    ToSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum DesiredPower {
    /// The VM should be running (start it if it is not).
    #[default]
    Running,
    /// The VM should be stopped (stop it if it is running).
    Stopped,
    /// The VM should be restarted (stop it, then start it again).
    Restarting,
}

impl DesiredPower {
    /// The value stored in the `virtual_machines.desired_power` column.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Restarting => "restarting",
        }
    }

    /// Parses the stored text; unknown values are rejected.
    pub fn parse(value: &str) -> Result<Self, Error> {
        match value {
            "running" => Ok(Self::Running),
            "stopped" => Ok(Self::Stopped),
            "restarting" => Ok(Self::Restarting),
            other => Err(Error::BadRowValue {
                column: "desired_power",
                value: other.to_owned(),
            }),
        }
    }
}

/// What the user asked for (the spec columns of `virtual_machines`).
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, ToSchema)]
pub struct VmSpec {
    /// The project that owns the VM; set by the API before `validate` (the
    /// quota check needs it). Not user input.
    pub project_id: ProjectId,
    /// The image build the VM is cloned from (IMG-09/10), or `None` for adoption.
    pub image_build_id: Option<Uuid>,
    /// The subnet the VM's NIC sits on; its VPC follows (VM-01).
    pub subnet_id: Uuid,
    /// The preset that filled the size fields; `None` for fully custom
    /// sizes (VM-02). Sizes stay editable, so this never constrains them.
    pub shape_id: Option<Uuid>,
    /// vCPUs (VM-01, CAP-03: at most 32).
    pub vcpu: u32,
    /// Memory, MiB (VM-01, CAP-02: not overcommitted).
    pub memory_mib: u64,
    /// Boot disk, GiB (VM-01).
    pub boot_disk_gib: u64,
    /// The storage class the boot disk goes on (STO-09).
    pub boot_storage_class_id: Uuid,
    /// CPU model (VM-11).
    pub cpu_type: CpuType,
    /// CPU limit in percent (1 to 100), `None` for unlimited (CAP-06).
    pub cpu_limit: Option<f64>,
    /// CPU weight, 1 to 10000, `None` for the default (CAP-06).
    pub cpu_units: Option<i32>,
    /// The login user; pre-filled with the image's default (KEY-01).
    pub login_user: String,
    /// Password login wanted (KEY-04); the password itself is applied
    /// through the guest agent by the VM lifecycle, never stored.
    pub password_login: bool,
    /// Security updates on first boot, cloud-init `ciupgrade` (IMG-13).
    pub package_upgrade: bool,
    /// A serial console (VM-07).
    pub serial_console: bool,
    /// "Advanced": the user chose the host (VM-10).
    pub pinned_host_id: Option<Uuid>,
    /// The power state the user wants; the provider brings the observed
    /// `power_state` in line with it as an idempotent reconcile operation.
    pub desired_power: DesiredPower,
    /// Optional Proxmox backup schedule. Null disables the per-VM job.
    pub backup_schedule: Option<crate::VmBackupSchedule>,
    /// Same-project security groups, in evaluation order.
    #[serde(default)]
    pub security_group_ids: Vec<Uuid>,
}

/// A requested rebuild of the OS disk from a newer image build (IMG-12): the
/// `rebuild_*` columns of `virtual_machines`. The API sets `build_id` and
/// `requested_at` together; the provider owns the two checkpoints and clears
/// the request when the rebuild is done. Read-only here until the rebuild step
/// exists.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct VmRebuild {
    /// The build to rebuild from; `None` when no rebuild is pending.
    pub build_id: Option<Uuid>,
    /// When the rebuild was requested (UTC); set together with `build_id`.
    pub requested_at: Option<time::OffsetDateTime>,
    /// Checkpoint: the OS-disk volume ID before the swap.
    pub old_volid: Option<String>,
    /// Checkpoint: the last rebuild step done.
    pub step: Option<String>,
}

/// What is true (the status columns of `virtual_machines`).
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize, ToSchema)]
pub struct VmStatus {
    /// The VMID, allocated by the API before the row is written (ISO-01).
    pub vmid: u32,
    /// The host the scheduler chose, `None` until the `place` step.
    pub host_id: Option<Uuid>,
    /// The storage the boot disk landed on, `None` until the `place` step.
    pub boot_storage_id: Option<Uuid>,
    /// The NIC MAC, derived from the resource UUID (`mac_for`).
    pub mac_address: String,
    /// The reserved address of the subnet (NET-03), `None` until `place`.
    pub private_ip: Option<String>,
    /// Where the power is, synced from Proxmox.
    pub power_state: VmPowerState,
    /// A resize shrank below what hotplug allows; a restart is needed (VM-05).
    pub needs_restart: bool,
    /// The UPID of the Proxmox task a step is waiting on (ARC-03 checkpoint).
    pub pve_task_upid: Option<String>,
    /// Guest uptime in seconds, synced from Proxmox RRD data (MON-02).
    pub uptime: Option<f64>,
}
