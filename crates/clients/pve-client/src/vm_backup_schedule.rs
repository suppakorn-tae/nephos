//! Guarded Proxmox jobs and archive retention for one Virtual Machine.

use std::collections::HashSet;

use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;
use uuid::Uuid;

use crate::client::{PveClient, upid_from};
use crate::error::{Error, Result};
use crate::guard::{parse_tags, valid_name};
use crate::types::{Vm, flexible_bool};

const JOBS: &[&str] = &["cluster", "backup"];

#[derive(Deserialize)]
struct Job {
    id: String,
    comment: Option<String>,
    vmid: Option<String>,
    pool: Option<String>,
    node: Option<String>,
    exclude: Option<String>,
    storage: Option<String>,
    schedule: Option<String>,
    #[serde(default, deserialize_with = "flexible_bool")]
    all: bool,
    #[serde(default, deserialize_with = "flexible_bool")]
    enabled: bool,
    #[serde(rename = "notes-template")]
    notes: Option<String>,
    #[serde(rename = "prune-backups")]
    prune: Option<Value>,
}

#[derive(Deserialize)]
struct Archive {
    volid: String,
    ctime: Option<u64>,
    #[serde(flatten)]
    meta: ArchiveMeta,
}

#[derive(Deserialize)]
struct ArchiveMeta {
    notes: Option<String>,
    #[serde(default, deserialize_with = "flexible_bool")]
    protected: bool,
}

impl PveClient {
    /// Set the single-VM job and prune marked archives on its backup storage.
    pub async fn sync_vm_backup_schedule(
        &self,
        id: Uuid,
        vmid: u32,
        schedule: &str,
        keep: usize,
    ) -> Result<()> {
        if keep == 0 {
            return Err(Error::Config("backup retention must be positive".into()));
        }
        let vm = self.require_vm(vmid).await?;
        require_identity(&vm, id)?;
        let jobs: Vec<Job> = self.get(JOBS, &[]).await?;
        let storage = jobs
            .iter()
            .find(|job| job.pool.as_deref() == Some(self.config.guard.pool()))
            .and_then(|job| job.storage.clone())
            .filter(|name| valid_name(name))
            .ok_or_else(|| Error::Config("set a backup storage on the Nephos pool job".into()))?;
        let marker = format!("nephos-vm-{id}");
        let existing = owned_job(jobs, &marker, vmid)?;
        let form = [
            ("comment", marker.clone()),
            ("vmid", vmid.to_string()),
            ("storage", storage.clone()),
            ("schedule", schedule.to_owned()),
            ("enabled", "1".into()),
            ("notes-template", marker.clone()),
            ("prune-backups", "keep-all=1".into()),
        ];
        match existing {
            None => {
                let mut create = form.to_vec();
                create.push(("id", marker.clone()));
                self.send(Method::POST, JOBS, &[], &create).await?;
            }
            Some(job)
                if !job.enabled
                    || job.storage.as_deref() != Some(&storage)
                    || job.schedule.as_deref() != Some(schedule)
                    || job.notes.as_deref() != Some(&marker)
                    || !keeps_all(job.prune.as_ref()) =>
            {
                self.send(Method::PUT, &["cluster", "backup", &marker], &[], &form)
                    .await?;
            }
            Some(_) => {}
        }
        self.prune_vm_archives(&vm, &storage, &marker, keep).await
    }

    /// Remove a job only when its ID, comment and single VMID match.
    /// Cleanup is safe after the guest has disappeared: it never acts on the guest.
    pub async fn remove_vm_backup_schedule(&self, id: Uuid, vmid: u32) -> Result<()> {
        self.config.guard.check_vmid(vmid)?;
        let marker = format!("nephos-vm-{id}");
        let jobs = self.get(JOBS, &[]).await?;
        if owned_job(jobs, &marker, vmid)?.is_some() {
            self.send(Method::DELETE, &["cluster", "backup", &marker], &[], &[])
                .await?;
        }
        Ok(())
    }

    async fn prune_vm_archives(
        &self,
        vm: &Vm,
        storage: &str,
        marker: &str,
        keep: usize,
    ) -> Result<()> {
        let path = ["nodes", &vm.node, "storage", storage, "content"];
        let archives: Vec<Archive> = self
            .get(
                &path,
                &[("content", "backup".into()), ("vmid", vm.vmid.to_string())],
            )
            .await?;
        let mut owned = Vec::new();
        for archive in archives {
            if archive.meta.notes.as_deref() != Some(marker)
                || !is_vm_archive(&archive.volid, storage, vm.vmid)
            {
                continue;
            }
            // The listing truncates notes at the first line. Establish ownership
            // before counting a backup toward retention.
            let detail = [
                "nodes",
                &vm.node,
                "storage",
                storage,
                "content",
                &archive.volid,
            ];
            let current: ArchiveMeta = self.get(&detail, &[]).await?;
            if current.notes.as_deref() != Some(marker) {
                continue;
            }
            let Some(ctime) = archive.ctime else {
                // Without a complete ordering, retention could delete a newer backup.
                return Ok(());
            };
            owned.push((
                ctime,
                archive.volid,
                archive.meta.protected || current.protected,
            ));
        }
        let mut seen = HashSet::new();
        if !owned.iter().all(|(_, volid, _)| seen.insert(volid)) {
            // Duplicate listing entries do not prove how many archives exist.
            return Ok(());
        }
        owned.sort_unstable();
        let excess = owned.len().saturating_sub(keep);
        for (_, volid, protected) in owned.into_iter().take(excess) {
            if protected {
                continue;
            }
            let path = ["nodes", &vm.node, "storage", storage, "content", &volid];
            let current: ArchiveMeta = self.get(&path, &[]).await?;
            if current.notes.as_deref() != Some(marker) || current.protected {
                continue;
            }
            let upid = self.send(Method::DELETE, &path, &[], &[]).await?;
            self.wait_task(&upid_from(&upid)?, Duration::from_secs(30))
                .await?;
        }
        Ok(())
    }
}

fn owned_job(jobs: Vec<Job>, marker: &str, vmid: u32) -> Result<Option<Job>> {
    let mut matching = jobs.into_iter().filter(|job| job.id == marker);
    let Some(job) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some()
        || job.comment.as_deref() != Some(marker)
        || job.vmid.as_deref() != Some(&vmid.to_string())
        || job.all
        || job.pool.is_some()
        || job.node.is_some()
        || job.exclude.is_some()
    {
        return Err(Error::Config(format!(
            "backup job {marker} does not match the Nephos job for VMID {vmid}"
        )));
    }
    Ok(Some(job))
}

fn require_identity(vm: &Vm, id: Uuid) -> Result<()> {
    let marker = format!("nephos-uid-{id}");
    if !parse_tags(&vm.tags).any(|tag| tag == marker) {
        return Err(Error::Config(format!(
            "VMID {} lacks the Nephos identity for {id}",
            vm.vmid
        )));
    }
    Ok(())
}

fn keeps_all(prune: Option<&Value>) -> bool {
    use serde_json::json;
    matches!(prune, Some(Value::String(s)) if s == "keep-all=1")
        || prune.is_some_and(|p| p == &json!({"keep-all": 1}) || p == &json!({"keep-all": true}))
}

fn is_vm_archive(volid: &str, storage: &str, vmid: u32) -> bool {
    let Some((store, path)) = volid.split_once(':') else {
        return false;
    };
    if store != storage {
        return false;
    }
    // File storage and PBS have different volume ID formats.
    if let Some(file) = path.strip_prefix(&format!("backup/vzdump-qemu-{vmid}-")) {
        !file.is_empty() && !file.contains('/') && crate::storage::valid_volume_id(volid)
    } else if let Some(stamp) = path.strip_prefix(&format!("backup/vm/{vmid}/")) {
        stamp.len() == 20
            && stamp.ends_with('Z')
            && stamp
                .bytes()
                .all(|c| c.is_ascii_digit() || b"-:TZ".contains(&c))
    } else {
        false
    }
}
