//! Typed answers from the Proxmox API (only the fields Nephos uses).

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer};
use serde_json::Value;

/// Proxmox sends booleans as `0`/`1`, `true`/`false` or strings.
pub(crate) fn flexible_bool<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Bool(b) => b,
        Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
        Value::String(s) => matches!(s.as_str(), "1" | "true"),
        _ => false,
    })
}

/// `GET /version`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Version {
    /// e.g. `9.0.3`.
    pub version: String,
    /// e.g. `9.0`.
    #[serde(default)]
    pub release: String,
}

/// One entry of `GET /cluster/status`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ClusterStatusEntry {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, deserialize_with = "flexible_bool")]
    pub quorate: bool,
    #[serde(default, deserialize_with = "flexible_bool")]
    pub online: bool,
    #[serde(default)]
    pub ip: Option<String>,
}

/// A cluster member from `/cluster/status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterNode {
    /// Node name.
    pub name: String,
    /// Whether the cluster sees it online.
    pub online: bool,
    /// Its cluster address.
    pub ip: Option<String>,
}

/// Cluster health. Not quorate means Proxmox is read-only (NFR-06).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterStatus {
    /// Cluster name, when clustered.
    pub name: Option<String>,
    /// Whether the cluster has quorum. A standalone node counts as quorate.
    pub quorate: bool,
    /// Member nodes.
    pub nodes: Vec<ClusterNode>,
}

/// One entry of `GET /nodes`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct NodeInfo {
    /// Node name.
    pub node: String,
    /// `online`, `offline` or `unknown`.
    pub status: String,
    /// CPU cores.
    #[serde(default)]
    pub maxcpu: Option<u32>,
    /// Memory in bytes.
    #[serde(default)]
    pub maxmem: Option<u64>,
    /// Memory in use, bytes.
    #[serde(default)]
    pub mem: Option<u64>,
    /// CPU load, 0.0 to 1.0.
    #[serde(default)]
    pub cpu: Option<f64>,
}

/// A member of a pool.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct PoolMember {
    /// `qemu`, `lxc` or `storage`.
    #[serde(rename = "type")]
    pub kind: String,
    /// VMID, for VMs and containers.
    #[serde(default)]
    pub vmid: Option<u32>,
    /// Node the member lives on.
    #[serde(default)]
    pub node: Option<String>,
}

/// `GET /pools/{poolid}`.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct Pool {
    /// Pool comment.
    #[serde(default)]
    pub comment: Option<String>,
    /// Members.
    #[serde(default)]
    pub members: Vec<PoolMember>,
}

/// A VM from `GET /cluster/resources?type=vm`, already filtered by the guard.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct VmSummary {
    /// VMID (always in the Nephos range).
    pub vmid: u32,
    /// Node it runs on.
    pub node: String,
    /// Name, if set.
    #[serde(default)]
    pub name: Option<String>,
    /// `running`, `stopped`, ...
    #[serde(default)]
    pub status: Option<String>,
    /// Pool (always the Nephos pool).
    #[serde(default)]
    pub pool: Option<String>,
    /// Tags, `;` separated.
    #[serde(default)]
    pub tags: Option<String>,
}

/// Raw `cluster/resources` entry.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ResourceEntry {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(flatten)]
    pub vm: PartialVm,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PartialVm {
    #[serde(default)]
    pub vmid: Option<u32>,
    #[serde(default)]
    pub node: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub pool: Option<String>,
    #[serde(default)]
    pub tags: Option<String>,
}

/// A VM that passed the guard, with its config as read just now.
#[derive(Debug, Clone, PartialEq)]
pub struct Vm {
    /// VMID.
    pub vmid: u32,
    /// Node it lives on.
    pub node: String,
    /// Tag list as stored by Proxmox (`a;b`).
    pub tags: String,
    /// Raw config keys and values (`cores`, `net0`, `description`, ...).
    pub config: BTreeMap<String, Value>,
}

impl Vm {
    /// A config value as text (numbers are formatted).
    pub fn config_str(&self, key: &str) -> Option<String> {
        match self.config.get(key)? {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    }
}

/// Power state of a VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerState {
    /// Running.
    Running,
    /// Stopped.
    Stopped,
    /// Anything else (paused, suspended, ...).
    Other,
}

/// `GET .../status/current`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct VmStatus {
    /// Raw `status` (`running` or `stopped`).
    pub status: String,
    /// QMP state (`running`, `paused`, ...), when known.
    #[serde(default)]
    pub qmpstatus: Option<String>,
    /// Active lock (`clone`, `backup`, ...). A locked VM means: wait (NFR-06).
    #[serde(default)]
    pub lock: Option<String>,
    /// VM name.
    #[serde(default)]
    pub name: Option<String>,
    /// Uptime in seconds of the running QEMU process (not the guest OS); absent
    /// while the VM is stopped.
    #[serde(default)]
    pub uptime: Option<u64>,
}

impl VmStatus {
    /// The power state.
    pub fn power(&self) -> PowerState {
        match (self.status.as_str(), self.qmpstatus.as_deref()) {
            ("running", None | Some("running")) => PowerState::Running,
            ("stopped", _) => PowerState::Stopped,
            _ => PowerState::Other,
        }
    }
}

/// `GET .../tasks/{upid}/status`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct TaskStatus {
    /// `running` or `stopped`.
    pub status: String,
    /// `OK`, `WARNINGS: n` or an error text once stopped.
    #[serde(default)]
    pub exitstatus: Option<String>,
}

/// How far back `rrddata` goes (MON-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RrdTimeframe {
    /// The last hour.
    Hour,
    /// The last day.
    Day,
    /// The last week.
    Week,
    /// The last month.
    Month,
    /// The last year.
    Year,
}

impl RrdTimeframe {
    /// The value Proxmox expects.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hour => "hour",
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Year => "year",
        }
    }
}

/// RRD consolidation function: average over the bucket, or its maximum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RrdConsolidation {
    /// Average (Proxmox's default).
    Average,
    /// Maximum.
    Max,
}

impl RrdConsolidation {
    /// The value Proxmox expects.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Average => "AVERAGE",
            Self::Max => "MAX",
        }
    }
}

/// One sample of `GET .../rrddata` (MON-01). Values Proxmox does not report for
/// this sample are `None`; chart code skips those points.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct RrdPoint {
    /// Sample time, Unix seconds (UTC).
    pub time: i64,
    /// CPU in use, 0.0 to 1.0.
    #[serde(default)]
    pub cpu: Option<f64>,
    /// Memory in use, bytes.
    #[serde(default)]
    pub mem: Option<f64>,
    /// Memory assigned, bytes.
    #[serde(default)]
    pub maxmem: Option<f64>,
    /// Disk in use, bytes.
    #[serde(default)]
    pub disk: Option<f64>,
    /// Disk assigned, bytes.
    #[serde(default)]
    pub maxdisk: Option<f64>,
    /// Network in, bytes/s over the bucket.
    #[serde(default)]
    pub netin: Option<f64>,
    /// Network out, bytes/s over the bucket.
    #[serde(default)]
    pub netout: Option<f64>,
    /// Disk read, bytes/s over the bucket.
    #[serde(default)]
    pub diskread: Option<f64>,
    /// Disk write, bytes/s over the bucket.
    #[serde(default)]
    pub diskwrite: Option<f64>,
    /// Guest uptime, seconds.
    #[serde(default)]
    pub uptime: Option<f64>,
}
