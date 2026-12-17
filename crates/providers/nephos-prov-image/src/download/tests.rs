//! Tests for the download (IMG-06): a scripted Proxmox, plus a real database.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use super::{
    Checksum, ChecksumAlgorithm, DownloadRequest, Error, ImageOps, ImportVm, OpsResult,
    download_build,
};
use crate::testutil::{Seed, fresh_db, seed_build, seed_release};
use pve_client::{
    CloneRequest, DownloadUrlRequest, Error as PveError, ProjectImage, ProjectImageTransfer, Upid,
};

pub(crate) fn upid(task: &str) -> Upid {
    Upid::parse(&format!(
        "UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:{task}:10001:nephos@pve!panel:"
    ))
    .expect("valid task id in tests")
}

/// What the fake Proxmox holds and was asked.
#[derive(Default)]
pub(crate) struct State {
    pub volumes: BTreeSet<String>,
    /// VMID -> is a template.
    pub vms: std::collections::BTreeMap<u32, bool>,
    pub downloads: u32,
    pub project_transfer_checks: u32,
    pub online_nodes: Option<Vec<String>>,
    pub creates: u32,
    pub vm_lookups: u32,
    /// VMID -> the create token in its description, until it is tagged.
    pub untagged: std::collections::BTreeMap<u32, uuid::Uuid>,
    /// Stop after the create task, as if the process died before tagging.
    pub fail_finish: bool,
    pub clones: Vec<(u32, u32, Option<String>)>,
    pub fail_download_with: Option<String>,
    pub fail_delete_volume: bool,
    pub hold_project_copy: bool,
    pub hold_template_task: Option<&'static str>,
    pub project_image_directory: Option<PathBuf>,
}

#[derive(Default)]
pub(crate) struct Fake(pub Mutex<State>);

impl Fake {
    pub fn state<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.0.lock().expect("fake state"))
    }
}

#[async_trait::async_trait]
impl ImageOps for Fake {
    async fn online_nodes(&self) -> OpsResult<Vec<String>> {
        Ok(self.state(|s| {
            s.online_nodes
                .clone()
                .unwrap_or_else(|| vec!["node-1".into()])
        }))
    }

    async fn project_image_transfer(
        &self,
        image: &ProjectImage,
        directory: &Path,
    ) -> OpsResult<ProjectImageTransfer> {
        let (copying, present) = self.state(|s| {
            s.project_transfer_checks += 1;
            (s.hold_project_copy, s.volumes.contains(&image.volume_id()))
        });
        Ok(if copying {
            ProjectImageTransfer::Copying
        } else if present && image.verify_file(directory).await? {
            ProjectImageTransfer::Ready
        } else {
            ProjectImageTransfer::Missing
        })
    }

    async fn upload_project_image(
        &self,
        image: &ProjectImage,
        file: tokio::fs::File,
        _timeout: Duration,
    ) -> OpsResult<Upid> {
        use sha2::{Digest, Sha256};
        use tokio::io::AsyncReadExt;
        let mut uploaded = Vec::new();
        file.take(image.size)
            .read_to_end(&mut uploaded)
            .await
            .unwrap();
        assert_eq!(uploaded.len() as u64, image.size);
        assert_eq!(hex::encode(Sha256::digest(&uploaded)), image.checksum.hex());
        if let Some(directory) = self.state(|s| s.project_image_directory.clone()) {
            tokio::fs::write(directory.join(&image.filename), uploaded)
                .await
                .unwrap();
        }
        self.state(|s| {
            s.downloads += 1;
            s.volumes.insert(image.volume_id());
        });
        Ok(upid("imgcopy"))
    }

    async fn download_url(&self, req: &DownloadUrlRequest) -> OpsResult<Option<Upid>> {
        self.state(|s| {
            if s.volumes.contains(&req.volume_id()) {
                return Ok(None);
            }
            s.downloads += 1;
            if s.fail_download_with.is_none() {
                s.volumes.insert(req.volume_id());
            }
            Ok(Some(upid("download")))
        })
    }

    async fn delete_volume(&self, _n: &str, _s: &str, volid: &str) -> OpsResult<Option<Upid>> {
        if self.state(|s| s.fail_delete_volume) {
            return Err(PveError::Config("storage unreachable".into()));
        }
        Ok(self
            .state(|s| s.volumes.remove(volid))
            .then(|| upid("imgdel")))
    }

    async fn create_vm_from_import(&self, spec: &ImportVm) -> OpsResult<Option<Upid>> {
        Ok(self.state(|s| {
            if s.vms.contains_key(&spec.vmid) {
                return None;
            }
            s.creates += 1;
            s.vms.insert(spec.vmid, false);
            s.untagged.insert(spec.vmid, spec.create_token);
            Some(upid("qmcreate"))
        }))
    }

    async fn nephos_vm_exists(&self, vmid: u32) -> OpsResult<bool> {
        tokio::task::yield_now().await;
        Ok(self.state(|s| {
            s.vm_lookups += 1;
            s.vms.contains_key(&vmid) && !s.untagged.contains_key(&vmid)
        }))
    }

    async fn finish_create(&self, vmid: u32, token: uuid::Uuid) -> OpsResult<()> {
        self.state(|s| {
            if s.fail_finish {
                return Err(PveError::Config("process died before tagging".into()));
            }
            match s.untagged.get(&vmid) {
                Some(t) if *t != token => Err(PveError::Config("token mismatch".into())),
                _ => {
                    s.untagged.remove(&vmid);
                    Ok(())
                }
            }
        })
    }

    async fn make_template(&self, vmid: u32) -> OpsResult<Option<Upid>> {
        Ok(self.state(|s| match s.vms.insert(vmid, true) {
            Some(false) => Some(upid("qmtemplate")),
            _ => None,
        }))
    }

    async fn clone_vm(&self, req: &CloneRequest) -> OpsResult<Option<Upid>> {
        Ok(self.state(|s| {
            if s.vms.contains_key(&req.new_vmid) {
                return None;
            }
            s.vms.insert(req.new_vmid, false);
            s.clones
                .push((req.source_vmid, req.new_vmid, req.target_node.clone()));
            Some(upid("qmclone"))
        }))
    }

    async fn delete_vm(&self, vmid: u32) -> OpsResult<Option<Upid>> {
        Ok(self
            .state(|s| s.vms.remove(&vmid))
            .map(|_| upid("qmdestroy")))
    }

    async fn wait_task(&self, upid: &Upid, _timeout: Duration) -> OpsResult<()> {
        if self.state(|s| {
            s.hold_project_copy && upid.as_str().contains(":imgcopy:")
                || s.hold_template_task
                    .is_some_and(|task| upid.as_str().split(':').nth(5) == Some(task))
        }) {
            return Err(PveError::TaskTimeout {
                upid: upid.to_string(),
                secs: 600,
            });
        }
        let fail = self.state(|s| s.fail_download_with.clone());
        match fail {
            Some(exit_status) if upid.to_string().contains(":download:") => {
                Err(PveError::TaskFailed {
                    upid: upid.to_string(),
                    exit_status,
                })
            }
            _ => Ok(()),
        }
    }
}

fn request(build_id: uuid::Uuid) -> DownloadRequest {
    DownloadRequest {
        build_id,
        node: "node-1".into(),
        storage: "backup-nfs".into(),
        url: "https://203.0.113.10/ubuntu.qcow2".into(),
        filename: "ubuntu-24.04-20261203.qcow2".into(),
        checksum: Checksum::new(ChecksumAlgorithm::Sha256, &"ab".repeat(32)).expect("checksum"),
        timeout: Duration::from_secs(1),
    }
}

#[tokio::test]
async fn download_records_the_volume_and_is_safe_to_repeat() {
    let Some((_t, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let rel = seed_release(pool, "dl-ok").await;
    let build = seed_build(pool, rel, &Seed::default()).await;
    let fake = Fake::default();
    let req = request(build);

    let first = download_build(pool, &fake, &req).await.expect("download");
    let second = download_build(pool, &fake, &req).await.expect("again");
    assert_eq!(first, "backup-nfs:import/ubuntu-24.04-20261203.qcow2");
    assert_eq!(first, second);
    assert_eq!(fake.state(|s| s.downloads), 1, "second run starts nothing");
    let (volid, sum): (String, String) =
        sqlx::query_as("select nas_volid, checksum from image_builds where id = $1")
            .bind(build)
            .fetch_one(pool)
            .await
            .expect("row");
    assert_eq!(volid, first);
    assert_eq!(sum, format!("sha256:{}", "ab".repeat(32)));
}

#[tokio::test]
async fn checksum_mismatch_discards_the_file_and_fails_the_build() {
    let Some((_t, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let rel = seed_release(pool, "dl-bad").await;
    let build = seed_build(pool, rel, &Seed::default()).await;
    let fake = Fake::default();
    fake.state(|s| s.fail_download_with = Some("checksum mismatch".into()));
    let req = request(build);

    for _ in 0..2 {
        let err = download_build(pool, &fake, &req)
            .await
            .expect_err("mismatch");
        assert!(matches!(err, Error::ChecksumMismatch { .. }), "{err}");
    }
    assert!(fake.state(|s| s.volumes.is_empty()), "nothing kept");
    let (label, removed, volid): (String, bool, Option<String>) = sqlx::query_as(
        "select test_result::text, removed_at is not null, nas_volid from image_builds where id = $1",
    )
    .bind(build)
    .fetch_one(pool)
    .await
    .expect("row");
    assert_eq!((label.as_str(), removed, volid), ("failed", true, None));
}

#[tokio::test]
async fn other_task_failures_are_not_a_mismatch_and_keep_the_build() {
    let Some((_t, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let rel = seed_release(pool, "dl-net").await;
    let build = seed_build(pool, rel, &Seed::default()).await;
    let fake = Fake::default();
    fake.state(|s| s.fail_download_with = Some("connection timed out".into()));
    let err = download_build(pool, &fake, &request(build))
        .await
        .expect_err("fails");
    assert!(matches!(err, Error::Pve(_)), "{err}");
    let removed: bool =
        sqlx::query_scalar("select removed_at is not null from image_builds where id = $1")
            .bind(build)
            .fetch_one(pool)
            .await
            .expect("row");
    assert!(!removed, "a network error can be retried");
}
