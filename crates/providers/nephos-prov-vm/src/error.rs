//! Errors of the VM provider.

use thiserror::Error;

/// `std::result::Result` with this crate's error.
pub type Result<T> = std::result::Result<T, Error>;

/// An error while moving a VM toward its spec.
#[derive(Debug, Error)]
pub enum Error {
    /// An attachment did not resolve to a live group in the VM's project.
    #[error("a VM security group is unavailable in this project")]
    SecurityGroupUnavailable,
    /// The cluster group provider has not published the desired group yet.
    #[error("waiting for a VM security group in Proxmox")]
    SecurityGroupNotProvisioned,
    /// The managed VM references changed while the firewall was being applied.
    #[error("the VM security group references changed during reconciliation")]
    SecurityGroupRulesChanged,
    /// A create is awaiting confirmation from the VM's firewall rule list.
    #[error("waiting for Proxmox to confirm a VM security group reference")]
    SecurityGroupCreatePending,
    /// Install-only vendor data could not be attached safely.
    #[error("cannot configure Tailscale cloud-init: {0}")]
    TailscaleCloudInit(&'static str),
    /// The guest already has a different custom cloud-init configuration.
    #[error("cannot attach add-ons: the image already has custom cloud-init data")]
    AddonCloudInitConflict,
    /// The ordered scripts could not be rendered as cloud-init.
    #[error("cannot render add-on cloud-init: {0}")]
    AddonCloudInit(#[from] serde_json::Error),
    /// Rendered vendor data exceeds the agent protocol's limits.
    #[error("cannot stage add-on cloud-init: {0}")]
    AddonSnippet(#[source] nephos_proto::ProtocolError),
    /// The node that owns the guest has no known host agent.
    #[error("cannot stage add-on cloud-init: Proxmox node {0} is not a registered host")]
    AddonSnippetHost(String),
    /// A database query failed.
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    /// The Proxmox client (or its guard) refused or failed a call.
    #[error("proxmox: {0}")]
    Pve(#[from] pve_client::Error),
    /// An IPAM allocation failed (for example the subnet is out of addresses).
    #[error("allocation: {0}")]
    Ipam(#[from] nephos_ipam::Error),
    /// The host inventory read failed.
    #[error("host inventory: {0}")]
    Store(#[from] nephos_store::Error),
    /// No host has room for the VM (VM-06).
    #[error("placement: {0}")]
    Placement(#[from] nephos_sched::PlacementError),
    /// The `virtual_machines` row of the resource is missing.
    #[error("no virtual machine row for resource {0}")]
    RowMissing(uuid::Uuid),
    /// No template of the image build is on the selected host or the NAS.
    #[error("no template for the selected image on the host or the NAS")]
    NoTemplate,
    /// The boot disk would have to shrink below the template disk.
    #[error("the boot disk cannot be smaller than the template disk ({0} GiB)")]
    DiskTooSmall(u64),
    /// No `proxmox_connections` row to build the client from.
    #[error("no Proxmox connection configured")]
    NoProxmoxConnection,
    /// The Proxmox token secret could not be read or decrypted.
    #[error("secret: {0}")]
    Secret(String),
    /// A column of the subtype row holds a value the provider does not know.
    #[error("column `{column}` holds unknown value `{value}`")]
    BadRowValue {
        /// Which column.
        column: &'static str,
        /// The unexpected value.
        value: String,
    },
    /// The subnet the VM sits on is gone.
    #[error("subnet {subnet} is gone")]
    SubnetGone {
        /// The subnet.
        subnet: uuid::Uuid,
    },
    /// The image build the VM is cloned from is gone.
    #[error("image build {build} is gone")]
    BuildGone {
        /// The build.
        build: uuid::Uuid,
    },
    /// A VM that passed the guard vanished from Proxmox (architecture:
    /// known object, gone — an error, never a silent recreation).
    #[error("VM {vmid} is missing in Proxmox")]
    VmGone {
        /// The VMID.
        vmid: u32,
    },
    /// The address was released by a failed step and could not be re-read.
    #[error("VM {vmid} has no reserved address")]
    IpMissing {
        /// The VMID.
        vmid: u32,
    },
    /// A started VM is stopped again before it became ready (VM-06).
    #[error("the VM stopped during boot")]
    StoppedDuringBoot,
    /// The guest did not answer within the ready window (VM-04/06).
    #[error("the guest did not become ready in time")]
    GuestTimeout,
    /// The volume provider could not verify or detach an attached disk.
    #[error(transparent)]
    Volume(#[from] nephos_prov_volume::Error),
    /// Proxmox still has work in flight for the guest.
    #[error("waiting for Proxmox tasks on VM {0} before deleting")]
    ActiveDeleteTask(u32),
    /// The guest is absent from the pool but its VMID is still occupied.
    #[error("VM {0} is outside the Nephos pool; cannot confirm destruction")]
    UnconfirmedDestroy(u32),
    /// A device lookup or registration failed.
    #[error("device: {0}")]
    Device(#[from] nephos_store::devices::DeviceError),
    /// The guest agent is not answering yet; retry after a pause.
    #[error("guest agent not answering: {0}")]
    AgentNotReady(String),
    /// A device pins its VM to the device's host: the VM is not on that host,
    /// so it cannot run until it is moved (or the device is detached).
    #[error(
        "VM {vmid} is pinned to host {host} by an attached device; move the VM to that host or detach the device first"
    )]
    DevicePinsHost {
        /// The VM.
        vmid: u32,
        /// The host the attached device lives on.
        host: uuid::Uuid,
    },
    /// The Virtual Machine is still running and could not be stopped for a
    /// roll back (STO-05): a running VM is never rolled back.
    #[error("VM {vmid} is still running; it could not be stopped for the roll back")]
    VmNotStopped {
        /// The VMID.
        vmid: u32,
    },
    /// A snapshot restore cannot safely use the snapshot or its destination.
    #[error("{0}")]
    SnapshotRestore(&'static str),
    /// The restore reservation still needs to be cleaned up.
    #[error("snapshot restore cleanup: {0}")]
    SnapshotRestoreCleanup(#[source] Box<Error>),
    /// A `vzdump` backup finished, but Proxmox lists no backup file for the
    /// Virtual Machine on the storage (STO-07).
    #[error("VM {vmid} has no backup file in Proxmox after the backup task")]
    BackupMissing {
        /// The VMID.
        vmid: u32,
    },
    /// The rebuild's checkpoints do not match what Proxmox shows, so it
    /// cannot go on without risking the wrong disk.
    #[error("the rebuild cannot continue: {0}")]
    RebuildState(&'static str),
    /// The VM has snapshots, which keep the old OS disk alive: a rebuild
    /// would swap the disk and then fail to free it.
    #[error("delete the VM's snapshots before a rebuild")]
    RebuildSnapshots,
}
