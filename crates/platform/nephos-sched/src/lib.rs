//! Placement: host + storage selection, CPU overcommit ratio, capacity checks.
//!
//! [`place`] is a pure function (no I/O): the caller loads [`Candidate`]s
//! from the database (`nephos_store::hosts`), asks for a [`Placement`] and
//! gets either a host and a storage, or one [`Reason`] per host that was
//! turned down, so the user can see why and what to do (CAP-04).
//!
//! Rules (VM-10, CAP-01..04, CAP-07, STO-09, AD-13):
//! - a host in maintenance takes no new VMs, pinned or not;
//! - one VM never gets more vCPUs than the host's thread limit (CAP-03);
//! - vCPUs in use plus the new ones stay within `thread limit * ratio`
//!   (CAP-01);
//! - memory in use plus the new memory stays within the memory limit, no
//!   overcommit (CAP-02);
//! - a storage of the requested class must stay at or below the refuse
//!   threshold (default 80 %) once the new disk is on it (CAP-07);
//! - placement refuses a VM that would pass a cluster-wide total (CPU
//!   threads, memory and disk; unset = no limit) (CAP-10);
//! - among the hosts that fit, the one with the most free memory wins; ties
//!   go to the lower host ID, so the result is deterministic.

use uuid::Uuid;

/// Default CPU overcommit ratio of a host (CAP-01).
pub const DEFAULT_CPU_OVERCOMMIT_RATIO: f64 = 1.5;
/// Default refuse threshold: new disks are refused above this use (CAP-07), in percent.
pub const DEFAULT_REFUSE_PERCENT: u8 = 80;
/// Default warn threshold: admins are warned above this use (CAP-07), in percent.
pub const DEFAULT_WARN_PERCENT: u8 = 85;

/// The two storage thresholds (both are settings, CAP-07), in percent used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Thresholds {
    /// New disks are refused when the storage would pass this.
    pub refuse_percent: u8,
    /// Admins are warned when the storage is above this.
    pub warn_percent: u8,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            refuse_percent: DEFAULT_REFUSE_PERCENT,
            warn_percent: DEFAULT_WARN_PERCENT,
        }
    }
}

/// Cluster-wide totals Nephos may use; every field `None` = no limit (CAP-10).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub struct ClusterLimits {
    pub cpu_threads: Option<i32>,
    pub memory_mib: Option<i64>,
    pub disk_bytes: Option<i64>,
}

/// State of a storage against the thresholds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageLevel {
    /// At or below the refuse threshold.
    Ok,
    /// Above the refuse threshold: no new disks (also when never observed).
    Refusing,
    /// Above the warn threshold: no new disks and admins are warned.
    Warning,
}

/// A Proxmox storage on a host, with its class and observed use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageCandidate {
    /// `host_storages.id`.
    pub id: Uuid,
    /// Its class; `None` = not used by Nephos.
    pub class_id: Option<Uuid>,
    /// Size; `None` = never observed.
    pub total_bytes: Option<i64>,
    /// Bytes used; `None` = never observed.
    pub used_bytes: Option<i64>,
    /// `host_storages.disk_limit_gib`; `None` = no limit (CAP-09).
    pub disk_limit_gib: Option<i32>,
}

/// A host and what is already placed on it.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    /// `hosts.id`.
    pub id: Uuid,
    /// Hardware threads.
    pub cpu_threads: u32,
    /// Threads Nephos may use on the host (CAP-08).
    pub cpu_thread_limit: u32,
    /// vCPU overcommit ratio (CAP-01).
    pub cpu_overcommit_ratio: f64,
    /// Physical memory, MiB.
    pub memory_mib: i64,
    /// Memory Nephos may use on the host, MiB (CAP-02).
    pub memory_limit_mib: i64,
    /// Not accepting new VMs.
    pub maintenance: bool,
    /// Sum of vCPUs of VMs already on the host.
    pub used_vcpu: i64,
    /// Sum of memory of VMs already on the host, MiB.
    pub used_memory_mib: i64,
    /// The host's storages.
    pub storages: Vec<StorageCandidate>,
}

impl Candidate {
    /// vCPU capacity: `thread limit * ratio`, rounded down (CAP-01, CAP-08).
    pub fn vcpu_capacity(&self) -> i64 {
        (f64::from(self.cpu_thread_limit) * self.cpu_overcommit_ratio + 1e-9).floor() as i64
    }

    /// Memory still free for new VMs, MiB (may be negative when over).
    pub fn free_memory_mib(&self) -> i64 {
        self.memory_limit_mib - self.used_memory_mib
    }
}

/// What is being placed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// vCPUs wanted.
    pub vcpu: u32,
    /// Memory wanted, MiB.
    pub memory_mib: i64,
    /// Boot disk size, bytes.
    pub disk_bytes: i64,
    /// Storage class wanted (STO-09).
    pub storage_class: Uuid,
    /// "Advanced": the user (or an attached device) chose the host (VM-10).
    pub pinned_host: Option<Uuid>,
}

/// The chosen host and storage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    /// Host to run on.
    pub host_id: Uuid,
    /// `host_storages.id` for the disk.
    pub storage_id: Uuid,
}

/// Why one host was turned down.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Reason {
    /// The admin marked the host as not accepting new VMs.
    #[error("host is in maintenance")]
    Maintenance,
    /// More vCPUs than the host's thread limit (CAP-03, CAP-08).
    #[error("{requested} vCPUs is more than the host's {threads} threads")]
    VcpuAboveThreads {
        /// vCPUs wanted.
        requested: u32,
        /// The host's thread limit; the field keeps the historical name.
        threads: u32,
    },
    /// Not enough vCPU capacity left (CAP-01).
    #[error("not enough vCPU capacity: {free} free, {requested} wanted")]
    VcpuCapacity {
        /// vCPUs wanted.
        requested: u32,
        /// vCPU capacity left.
        free: i64,
    },
    /// Not enough memory left (CAP-02).
    #[error("not enough memory: {free_mib} MiB free, {requested_mib} MiB wanted")]
    Memory {
        /// Memory wanted.
        requested_mib: i64,
        /// Memory left (0 if over).
        free_mib: i64,
    },
    /// The host has no usable storage of the class.
    #[error("no storage of the requested class")]
    NoStorageOfClass,
    /// Every storage of the class would pass the refuse threshold (CAP-07).
    #[error("storage of the class would pass {refuse_percent} % used")]
    StorageFull {
        /// The refuse threshold.
        refuse_percent: u8,
    },
    /// The new disk would push the storage past its `disk_limit_gib` (CAP-09).
    #[error("storage would pass its {disk_limit_gib} GiB disk limit")]
    StorageOverDiskLimit {
        /// The storage's disk limit in GiB.
        disk_limit_gib: i32,
    },
    /// The cluster-wide total would be passed (CAP-10).
    #[error("cluster {kind} limit exceeded: {used} + {requested} > {limit}")]
    ClusterOverLimit {
        kind: &'static str,
        used: i64,
        requested: i64,
        limit: i64,
    },
}

/// Placement failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PlacementError {
    /// The pinned host is not among the candidates.
    #[error("the chosen host does not exist")]
    UnknownHost,
    /// No host fits; one reason per host, in candidate order.
    #[error("no host has room: {}", .0.len())]
    NoCapacity(Vec<(Uuid, Reason)>),
}

/// Is `(used + extra) / total` above `percent` %? Integer maths, no rounding.
fn above(used: i64, extra: i64, total: i64, percent: u8) -> bool {
    (i128::from(used) + i128::from(extra)) * 100 > i128::from(total) * i128::from(percent)
}

/// Where a storage stands against the thresholds right now (for the Hosts
/// page and admin warnings). Never-observed storages count as `Refusing`.
pub fn storage_level(storage: &StorageCandidate, t: Thresholds) -> StorageLevel {
    let (Some(total), Some(used)) = (storage.total_bytes, storage.used_bytes) else {
        return StorageLevel::Refusing;
    };
    if total <= 0 || above(used, 0, total, t.warn_percent) {
        StorageLevel::Warning
    } else if above(used, 0, total, t.refuse_percent) {
        StorageLevel::Refusing
    } else {
        StorageLevel::Ok
    }
}

/// Picks the storage of the class on a host: the one left with the most free
/// bytes after the disk. `Err` carries the reason when none qualifies.
fn pick_storage(host: &Candidate, req: &Request, t: Thresholds) -> Result<Uuid, Reason> {
    let mut of_class = false;
    let mut best: Option<(i64, Uuid)> = None;
    let mut over_limit: Option<i32> = None;
    for s in &host.storages {
        if s.class_id != Some(req.storage_class) {
            continue;
        }
        let (Some(total), Some(used)) = (s.total_bytes, s.used_bytes) else {
            continue; // never observed: cannot be trusted
        };
        if total <= 0 {
            continue;
        }
        of_class = true;
        if above(used, req.disk_bytes, total, t.refuse_percent) {
            continue;
        }
        // The per-storage disk limit (GiB) is a hard cap: NULL = no limit.
        if let Some(limit_gib) = s.disk_limit_gib
            && i128::from(used) + i128::from(req.disk_bytes) > i128::from(limit_gib) * 1_073_741_824
        {
            over_limit = Some(limit_gib);
            continue;
        }
        let free_after = total - used - req.disk_bytes;
        let better = match best {
            None => true,
            Some((f, id)) => free_after > f || (free_after == f && s.id < id),
        };
        if better {
            best = Some((free_after, s.id));
        }
    }
    match best {
        Some((_, id)) => Ok(id),
        None if of_class => match over_limit {
            Some(limit_gib) => Err(Reason::StorageOverDiskLimit {
                disk_limit_gib: limit_gib,
            }),
            None => Err(Reason::StorageFull {
                refuse_percent: t.refuse_percent,
            }),
        },
        None => Err(Reason::NoStorageOfClass),
    }
}

/// Checks one host; `Ok` carries its free memory and chosen storage.
fn check(host: &Candidate, req: &Request, t: Thresholds) -> Result<(i64, Uuid), Reason> {
    if host.maintenance {
        return Err(Reason::Maintenance);
    }
    if req.vcpu > host.cpu_thread_limit {
        return Err(Reason::VcpuAboveThreads {
            requested: req.vcpu,
            threads: host.cpu_thread_limit,
        });
    }
    let free_vcpu = host.vcpu_capacity() - host.used_vcpu;
    if i64::from(req.vcpu) > free_vcpu {
        return Err(Reason::VcpuCapacity {
            requested: req.vcpu,
            free: free_vcpu.max(0),
        });
    }
    let free_mem = host.free_memory_mib();
    if req.memory_mib > free_mem {
        return Err(Reason::Memory {
            requested_mib: req.memory_mib,
            free_mib: free_mem.max(0),
        });
    }
    let storage = pick_storage(host, req, t)?;
    Ok((free_mem, storage))
}

/// Chooses a host and a storage for `req` (VM-10, AD-13). Pure.
pub fn place(
    hosts: &[Candidate],
    req: &Request,
    thresholds: Thresholds,
    cluster_limits: ClusterLimits,
) -> Result<Placement, PlacementError> {
    // CAP-10: cluster-wide totals are hard caps; unset (= None) means no
    // limit and exactly at the limit still passes.
    let (mut used_vcpu, mut used_mem, mut used_disk) = (0, 0, 0);
    for host in hosts {
        used_vcpu += host.used_vcpu;
        used_mem += host.used_memory_mib;
        used_disk += host
            .storages
            .iter()
            .map(|s| s.used_bytes.unwrap_or(0))
            .sum::<i64>();
    }
    for (limit, requested, used, kind) in [
        (
            cluster_limits.cpu_threads.map(i64::from),
            i64::from(req.vcpu),
            used_vcpu,
            "cpu threads",
        ),
        (
            cluster_limits.memory_mib,
            req.memory_mib,
            used_mem,
            "memory",
        ),
        (cluster_limits.disk_bytes, req.disk_bytes, used_disk, "disk"),
    ] {
        let Some(limit) = limit else {
            continue;
        };
        if i128::from(used) + i128::from(requested) > i128::from(limit) {
            let reason = Reason::ClusterOverLimit {
                kind,
                used,
                requested,
                limit,
            };
            return Err(PlacementError::NoCapacity(
                hosts.iter().map(|h| (h.id, reason.clone())).collect(),
            ));
        }
    }
    if let Some(pinned) = req.pinned_host {
        let host = hosts
            .iter()
            .find(|h| h.id == pinned)
            .ok_or(PlacementError::UnknownHost)?;
        return match check(host, req, thresholds) {
            Ok((_, storage_id)) => Ok(Placement {
                host_id: host.id,
                storage_id,
            }),
            Err(reason) => Err(PlacementError::NoCapacity(vec![(host.id, reason)])),
        };
    }
    let mut best: Option<(i64, Uuid, Uuid)> = None; // (free memory, host, storage)
    let mut refused = Vec::new();
    for host in hosts {
        match check(host, req, thresholds) {
            Ok((free, storage)) => {
                let better = match best {
                    None => true,
                    Some((f, id, _)) => free > f || (free == f && host.id < id),
                };
                if better {
                    best = Some((free, host.id, storage));
                }
            }
            Err(reason) => refused.push((host.id, reason)),
        }
    }
    match best {
        Some((_, host_id, storage_id)) => Ok(Placement {
            host_id,
            storage_id,
        }),
        None => Err(PlacementError::NoCapacity(refused)),
    }
}

#[cfg(test)]
mod tests;
