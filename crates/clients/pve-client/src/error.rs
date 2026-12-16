//! Errors for the Proxmox client.

use thiserror::Error;

/// Why the guard layer refused a call. Refusals happen before any mutating
/// request reaches Proxmox (ISO-01/02).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GuardViolation {
    /// The VMID is below the Nephos range.
    #[error("VMID {vmid} is below the Nephos range (>= {min})")]
    VmidOutOfRange {
        /// The refused VMID.
        vmid: u32,
        /// First VMID Nephos may touch.
        min: u32,
    },
    /// The guest is not in the Nephos pool (or does not exist).
    #[error("guest {vmid} is not in pool `{pool}`")]
    NotInPool {
        /// The refused VMID.
        vmid: u32,
        /// The Nephos pool.
        pool: String,
    },
    /// The guest does not carry the Nephos tag.
    #[error("guest {vmid} does not carry tag `{tag}`")]
    MissingTag {
        /// The refused VMID.
        vmid: u32,
        /// The tag that is required.
        tag: String,
    },
    /// A config change would remove the Nephos tag from a VM.
    #[error("config change would remove tag `{tag}` from VM {vmid}")]
    TagRemoval {
        /// The VM being changed.
        vmid: u32,
        /// The tag that must stay.
        tag: String,
    },
    /// Finishing an interrupted create was refused: the VM is not provably the
    /// one Nephos was creating, so nothing was changed.
    #[error("refused to finish the create of VM {vmid}: {why}")]
    CreateRecoveryRefused {
        /// The VMID the recovery was asked about.
        vmid: u32,
        /// The check that failed.
        why: String,
    },
    /// An SDN or firewall object is not a Nephos object (wrong ID prefix, or an
    /// existing object that is not what Nephos creates).
    #[error("{kind} `{id}` is not a Nephos object: {why}")]
    NotOwned {
        /// What kind of object (`zone`, `vnet`, `security group`, ...).
        kind: &'static str,
        /// The refused ID.
        id: String,
        /// The rule it broke.
        why: String,
    },
}

/// An error from the Proxmox client.
#[derive(Debug, Error)]
pub enum Error {
    /// The client configuration is invalid.
    #[error("invalid configuration: {0}")]
    Config(String),
    /// The request could not be sent or the connection failed.
    #[error("transport: {0}")]
    Transport(#[from] reqwest::Error),
    /// The console WebSocket could not be opened, or failed while open.
    #[error("console WebSocket: {0}")]
    Console(String),
    /// Proxmox answered with an error status.
    #[error("proxmox returned {status}: {message}")]
    Api {
        /// HTTP status code.
        status: u16,
        /// Message from Proxmox.
        message: String,
    },
    /// The response was not what the API documents.
    #[error("unexpected response: {0}")]
    Decode(String),
    /// The isolation guard refused the call; nothing was sent.
    #[error("refused by isolation guard: {0}")]
    Guard(#[from] GuardViolation),
    /// The guarded lookup for LXC deletion failed before the DELETE request.
    #[error("LXC delete preflight: {0}")]
    LxcDeletePreflight(#[source] Box<Error>),
    /// The guarded container is on a different node than the caller expected.
    #[error("container {vmid} is on node `{found}`, expected `{expected}`")]
    WrongNode {
        /// The container ID.
        vmid: u32,
        /// The node the caller expected.
        expected: String,
        /// The node returned by the guarded lookup.
        found: String,
    },
    /// Saving an image requires the source VM to be stopped.
    #[error("VM {vmid} must be stopped before saving it as an image")]
    ImageSourceNotStopped {
        /// The source VMID.
        vmid: u32,
    },
    /// The VM must be stopped for this change and is not. Nothing was changed.
    #[error("VM {vmid} must be stopped for this change")]
    NotStopped {
        /// The VM.
        vmid: u32,
    },
    /// The VM is locked (a task such as its create is still running on it).
    /// Nothing was changed; try again later.
    #[error("VM {vmid} is locked (`{lock}`); try again later")]
    Locked {
        /// The VM.
        vmid: u32,
        /// The lock Proxmox reports (`create`, `backup`, ...).
        lock: String,
    },
    /// The optional recovery credential was not configured.
    #[error("RecoveryUnavailable: configure the Proxmox recovery token for {node} VMID {vmid}")]
    RecoveryUnavailable {
        /// Node hosting the stranded guest or disk.
        node: String,
        /// Retained VMID reservation.
        vmid: u32,
    },
    /// Recovery requires a Proxmox operator to intervene.
    #[error("RecoveryBlocked: {node} VMID {vmid}: {reason}")]
    RecoveryBlocked {
        /// Node hosting the stranded guest.
        node: String,
        /// Retained VMID reservation.
        vmid: u32,
        /// Reason automatic recovery was refused.
        reason: &'static str,
    },
    /// A stale lock on a stranded guest can only be cleared as `root@pam`.
    #[error(
        "OperatorLockRequired: {node} VMID {vmid} has a stale `{lock}` lock; as root@pam run `qm unlock {vmid}` on {node}, then verify the guest and disks are gone"
    )]
    OperatorLockRequired {
        /// Node hosting the locked guest.
        node: String,
        /// Retained VMID reservation.
        vmid: u32,
        /// The lock Proxmox reports.
        lock: String,
    },
    /// A stranded guest is outside the Nephos pool, so the scoped token
    /// cannot destroy it; an operator must remove it.
    #[error(
        "OperatorActionRequired: {node} VMID {vmid} is outside pool `{pool}`; an operator must remove the stranded guest"
    )]
    OperatorActionRequired {
        /// Node hosting the stranded guest.
        node: String,
        /// Retained VMID reservation.
        vmid: u32,
        /// The pool the guest should be in.
        pool: String,
    },
    /// A guarded write was paused because the cluster has lost quorum.
    #[error("the cluster is read-only")]
    ReadOnly,
    /// A guarded write was paused because quorum could not be verified.
    #[error("could not verify quorum: {0}")]
    QuorumUnavailable(#[source] Box<Error>),
    /// A string is not a valid task ID (UPID).
    #[error("invalid task ID: {0}")]
    InvalidUpid(String),
    /// Proxmox no longer has a record of this task.
    #[error("task {upid} has no record")]
    TaskMissing {
        /// The task.
        upid: String,
    },
    /// A Proxmox task finished with an error.
    #[error("task {upid} failed: {exit_status}")]
    TaskFailed {
        /// The task.
        upid: String,
        /// Exit status reported by Proxmox.
        exit_status: String,
    },
    /// A task did not finish in time. It may still be running: wait on the
    /// same UPID again instead of starting a new one.
    #[error("task {upid} still running after {secs} s")]
    TaskTimeout {
        /// The task.
        upid: String,
        /// How long we waited.
        secs: u64,
    },
}

impl Error {
    /// True when Proxmox answered 404.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Error::Api { status: 404, .. })
    }
}

/// `Result` with the client error attached.
pub type Result<T> = std::result::Result<T, Error>;
