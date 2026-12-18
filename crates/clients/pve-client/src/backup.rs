//! Backup jobs for the Nephos pool and per-VM vzdump (STO-06, STO-07).
//!
//! Proxmox runs the backups (vzdump); Nephos only drives them:
//! * `backup_job` / `update_backup_job` read and update the single Proxmox
//!   backup job that targets the `nephos` pool (weekly, two kept by default).
//! * `vzdump_now` starts a backup right now for one guarded Nephos VM.
//! * `list_backups` lists the backups of Nephos-range VMs on a storage.
//! * `restore_backup` restores a backup into a fresh VMID from the Nephos range.
//!
//! Every VM-level call passes the ISO-01/02 guard first (VMID range, then pool
//! and tag from a fresh read), so a non-Nephos VM is refused before anything is
//! written. Job edits only ever touch jobs whose pool is `nephos`.

use serde::Deserialize;

use crate::client::{PveClient, upid_from};
use crate::error::{Error, Result};
use crate::guard::valid_name;
use crate::storage::StorageVolume;
use crate::task::Upid;
use crate::types::flexible_bool;
use reqwest::Method;

/// A Proxmox vzdump backup job (`GET /cluster/backup`).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct BackupJob {
    /// Job id.
    pub id: String,
    /// Pool the job targets — must be the Nephos pool.
    pub pool: Option<String>,
    /// Backup storage, e.g. `backup-nfs`.
    pub storage: Option<String>,
    /// Cron schedule, e.g. `0 1 * * 1` (weekly).
    pub schedule: Option<String>,
    /// Retention policy, as Proxmox serialises it (e.g. a keep-last count).
    pub retention: Option<String>,
    /// Whether the job is enabled.
    #[serde(default, deserialize_with = "flexible_bool")]
    pub enabled: bool,
    /// Job description/comment.
    pub comment: Option<String>,
}

/// One backup file on a storage, filtered to Nephos-range VMs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupEntry {
    /// Volume ID, e.g. `backup-nfs:backup/vzdump-qemu-10001-....vma.zst`.
    pub volid: String,
    /// VMID the backup belongs to, parsed from the volume ID.
    pub vmid: u32,
    /// Size in bytes.
    pub size: Option<u64>,
    /// `vma.zst`, `vma.lzo`, ...
    pub format: Option<String>,
}

/// `POST .../qemu/{vmid}/vzdump` parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VzdumpNowRequest {
    /// Storage to write the backup to.
    pub storage: String,
    /// Backup mode: `snapshot`, `suspend` or `stop`. Defaults to Proxmox's
    /// default when `None`.
    pub mode: Option<String>,
}

/// `POST .../qemu/{vmid}/restore` parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreRequest {
    /// Storage the backup file is on.
    pub storage: String,
    /// Backup file within that storage, e.g. `backup/vzdump-qemu-10001-....vma.zst`.
    pub file: String,
    /// I/O bandwidth limit in KiB/s.
    pub bwlimit: Option<u32>,
    /// Target disk format: `raw` or `qcow2`.
    pub format: Option<String>,
    /// Shut the VM down before restoring (only relevant when it already exists).
    pub ifdown: bool,
}

impl PveClient {
    /// The single Proxmox backup job that targets the Nephos pool, if any.
    ///
    /// Read-only: only the `GET /cluster/backup` listing is sent, and only jobs
    /// whose `pool` is the Nephos pool are ever returned.
    pub async fn backup_job(&self) -> Result<Option<BackupJob>> {
        let jobs: Vec<BackupJob> = self.get(&["cluster", "backup"], &[]).await?;
        let pool = self.config.guard.pool();
        Ok(jobs
            .into_iter()
            .find(|job| job.pool.as_deref() == Some(pool)))
    }

    /// Update the Nephos pool backup job.
    ///
    /// Refused unless `job.pool` is the Nephos pool — job edits only ever touch
    /// the pool job, so a job targeting another pool is rejected before any
    /// request is sent. Idempotent: Proxmox replaces the job with the same
    /// values.
    pub async fn update_backup_job(&self, job: &BackupJob) -> Result<()> {
        if job.pool.as_deref() != Some(self.config.guard.pool()) {
            return Err(Error::Config(format!(
                "refused to update backup job `{}`: it targets pool {:?}, not the Nephos pool `{}`",
                job.id,
                job.pool.as_deref().unwrap_or("<none>"),
                self.config.guard.pool()
            )));
        }
        let mut form: Vec<(&str, String)> = Vec::new();
        if let Some(pool) = &job.pool {
            form.push(("pool", pool.clone()));
        }
        if let Some(storage) = &job.storage {
            form.push(("storage", storage.clone()));
        }
        if let Some(schedule) = &job.schedule {
            form.push(("schedule", schedule.clone()));
        }
        if let Some(retention) = &job.retention {
            form.push(("retention", retention.clone()));
        }
        form.push(("enabled", if job.enabled { "1" } else { "0" }.to_owned()));
        if let Some(comment) = &job.comment {
            form.push(("comment", comment.clone()));
        }
        self.send(Method::PUT, &["cluster", "backup", &job.id], &[], &form)
            .await?;
        Ok(())
    }

    /// Start a `vzdump` backup right now for Nephos VM `vmid`.
    ///
    /// The VM passes the ISO-01/02 guard first: VMID range, then pool and tag
    /// from a fresh read. A non-Nephos VM is refused before any mutating
    /// request is sent.
    pub async fn vzdump_now(&self, vmid: u32, req: &VzdumpNowRequest) -> Result<Upid> {
        let vm = self.require_vm(vmid).await?;
        let mut form = vec![("storage", req.storage.clone())];
        if let Some(mode) = &req.mode {
            form.push(("mode", mode.clone()));
        }
        let upid = self
            .send(
                Method::POST,
                &["nodes", &vm.node, "qemu", &vmid.to_string(), "vzdump"],
                &[],
                &form,
            )
            .await?;
        upid_from(&upid)
    }

    /// List the backups of Nephos-range VMs on `storage` (`content=backup`).
    ///
    /// Only volume IDs naming a VMID at or above the Nephos floor are returned;
    /// everything else on the storage is filtered out (ISO-01).
    pub async fn list_backups(&self, node: &str, storage: &str) -> Result<Vec<BackupEntry>> {
        if !valid_name(node) {
            return Err(Error::Config(format!("invalid node `{node}`")));
        }
        if !valid_name(storage) {
            return Err(Error::Config(format!("invalid storage `{storage}`")));
        }
        let volumes: Vec<StorageVolume> = self
            .get(
                &["nodes", node, "storage", storage, "content"],
                &[("content", "backup".into())],
            )
            .await?;
        let min = self.config.guard.min_vmid();
        Ok(volumes
            .into_iter()
            .filter_map(|volume| {
                let vmid = backup_vmid(&volume.volid)?;
                (vmid >= min).then_some(BackupEntry {
                    volid: volume.volid,
                    vmid,
                    size: volume.size,
                    format: volume.format,
                })
            })
            .collect())
    }

    /// Restore `req` into a fresh VMID `new_vmid` from the Nephos range.
    ///
    /// `new_vmid` passes the range check first, and the restore is refused when
    /// a Nephos VM with that ID already exists — a restore never overwrites an
    /// existing VM.
    pub async fn restore_backup(
        &self,
        node: &str,
        new_vmid: u32,
        req: &RestoreRequest,
    ) -> Result<Upid> {
        self.config.guard.check_vmid(new_vmid)?;
        if self.find_vm(new_vmid).await?.is_some() {
            return Err(Error::Config(format!(
                "VMID {new_vmid} is already a Nephos VM; restore needs a fresh VMID"
            )));
        }
        if !valid_name(node) {
            return Err(Error::Config(format!("invalid node `{node}`")));
        }
        let mut form = vec![
            ("storage", req.storage.clone()),
            ("file", req.file.clone()),
            ("ifdown", if req.ifdown { "1" } else { "0" }.to_owned()),
        ];
        if let Some(bwlimit) = req.bwlimit {
            form.push(("bwlimit", bwlimit.to_string()));
        }
        if let Some(format) = &req.format {
            form.push(("format", format.clone()));
        }
        let upid = self
            .send(
                Method::POST,
                &["nodes", node, "qemu", &new_vmid.to_string(), "restore"],
                &[],
                &form,
            )
            .await?;
        upid_from(&upid)
    }
}

/// Parse the VMID from a backup volume ID like
/// `backup-nfs:backup/vzdump-qemu-10001-2024_01_01-010000.vma.zst` (LXC
/// backups use `vzdump-lxc-` instead of `vzdump-qemu-`).
pub(crate) fn backup_vmid(volid: &str) -> Option<u32> {
    let file = volid.split_once(':')?.1.rsplit('/').next()?;
    let rest = file
        .strip_prefix("vzdump-qemu-")
        .or_else(|| file.strip_prefix("vzdump-lxc-"))?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    (!digits.is_empty())
        .then_some(digits)
        .and_then(|digits| digits.parse().ok())
}
