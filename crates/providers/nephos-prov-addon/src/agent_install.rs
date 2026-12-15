//! Installs the planned add-ons of a running Virtual Machine through the QEMU
//! guest agent (ADD-08): dependency order, the versions pinned in `vm_addons`,
//! and a status per add-on (`pending -> installing -> installed | failed`).
//!
//! `installing` is the stored form of "running": the `addon_status` enum
//! already has it. One lease per VM keeps runs from overlapping, so a row left
//! `installing` by a crashed run is stale and the next run starts it again.
//! A failed add-on rolls nothing back and its dependents are not started. A
//! command that did not finish (timeout, lost agent) stops the whole run,
//! because it may still be running in the guest; its agent PID is stored, so
//! the retry waits on that command instead of starting it again.
//!
//! Add-ons planned at VM create (`delivery = 'cloud_init'`) were installed by
//! cloud-init at first boot. They are only verified here, never installed again.

mod guest;
mod store;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::time::Duration;

use nephos_core::addon::{Manifest, ManifestError};
use pve_client::PveClient;
use tracing::{info, warn};
use uuid::Uuid;

pub use guest::{Guest, GuestError, GuestOutput, PveGuest};
use sqlx::PgPool;
use store::{Lease, Row};

/// Job type and dedupe-key prefix for installing add-ons on a running VM.
pub const JOB_TYPE: &str = "vm_addon_install";

/// Dedupe key for one VM's add-on install job.
pub fn job_key(vm_id: Uuid) -> String {
    format!("{JOB_TYPE}:{vm_id}")
}

/// Runs `install_on_running_vm` for one VM, resolving its vmid from the
/// database and running commands through the guarded Proxmox client.
pub struct InstallWorker {
    pool: PgPool,
    pve: PveClient,
}

impl InstallWorker {
    pub fn new(pool: PgPool, pve: PveClient) -> Self {
        Self { pool, pve }
    }

    pub async fn run(&self, vm_id: Uuid) -> Result<Report, Error> {
        let vmid: Option<i32> =
            sqlx::query_scalar("select vmid from virtual_machines where id = $1")
                .bind(vm_id)
                .fetch_optional(&self.pool)
                .await?;
        let vmid = u32::try_from(vmid.ok_or(Error::UnknownVm(vm_id))?)
            .map_err(|_| Error::UnknownVm(vm_id))?;
        let guest = PveGuest::new(&self.pve, vmid);
        install_on_running_vm(&self.pool, &guest, vm_id, &Options::default()).await
    }
}

/// Longest stored stderr tail, in bytes.
const TAIL_BYTES: usize = 2000;

/// Limits for one run.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// How long one install or verify script may run.
    pub script_timeout: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            script_timeout: Duration::from_secs(30 * 60),
        }
    }
}

/// What happened to one planned add-on in a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Installed and verified in this run.
    Installed,
    /// Already `installed`; not run again.
    AlreadyInstalled,
    /// The install or verify script failed. The status row has the details.
    Failed {
        exit_code: Option<i32>,
        error: String,
    },
    /// Not started because this add-on is not installed.
    Blocked { dependency: String },
    /// Not started because an earlier command did not finish.
    NotRun,
}

/// One add-on of the plan with its outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddonReport {
    pub addon_id: Uuid,
    pub name: String,
    pub version: String,
    pub outcome: Outcome,
}

/// The result of one run, in install order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Report {
    pub addons: Vec<AddonReport>,
    /// Why the run stopped early, when it did.
    pub aborted: Option<String>,
}

impl Report {
    /// The add-ons whose scripts failed.
    pub fn failed(&self) -> impl Iterator<Item = &AddonReport> {
        self.addons
            .iter()
            .filter(|a| matches!(a.outcome, Outcome::Failed { .. }))
    }

    /// True when every add-on is installed.
    pub fn all_installed(&self) -> bool {
        self.addons
            .iter()
            .all(|a| matches!(a.outcome, Outcome::Installed | Outcome::AlreadyInstalled))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("VM {0} does not exist")]
    UnknownVm(Uuid),
    #[error("VM {0} is not running")]
    NotRunning(Uuid),
    #[error("an add-on install is already running on VM {0}")]
    Busy(Uuid),
    #[error("invalid manifest for add-on {0}: {1}")]
    Manifest(Uuid, #[source] ManifestError),
    #[error("add-on {0} changed status during the run")]
    StatusChanged(Uuid),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// Installs every planned add-on of `vm_id` that is not `installed`, in
/// dependency order. Retrying is safe: installed add-ons are skipped, failed
/// and stale `installing` ones run again.
pub async fn install_on_running_vm(
    pool: &PgPool,
    guest: &impl Guest,
    vm_id: Uuid,
    options: &Options,
) -> Result<Report, Error> {
    let lease = Lease::acquire(pool, vm_id)
        .await?
        .ok_or(Error::Busy(vm_id))?;
    let result = run(pool, guest, vm_id, options).await;
    let released = lease.release().await;
    let report = result?;
    released?;
    Ok(report)
}

async fn run(
    pool: &PgPool,
    guest: &impl Guest,
    vm_id: Uuid,
    options: &Options,
) -> Result<Report, Error> {
    match store::vm_is_running(pool, vm_id).await? {
        None => return Err(Error::UnknownVm(vm_id)),
        Some(false) => return Err(Error::NotRunning(vm_id)),
        Some(true) => {}
    }
    let rows = store::load_plan(pool, vm_id).await?;
    let mut requires = Vec::with_capacity(rows.len());
    for row in &rows {
        let manifest = Manifest::from_json(&row.manifest)
            .map_err(|error| Error::Manifest(row.addon_id, error))?;
        requires.push(manifest.requires);
    }

    let mut installed: BTreeSet<&str> = rows
        .iter()
        .filter(|row| row.status == "installed")
        .map(|row| row.name.as_str())
        .collect();
    let mut report = Report::default();
    for (row, requires) in rows.iter().zip(&requires) {
        let outcome = if report.aborted.is_some() {
            Outcome::NotRun
        } else if row.status == "installed" {
            Outcome::AlreadyInstalled
        } else if let Some(missing) = requires
            .iter()
            .find(|r| !installed.contains(r.addon.as_str()))
        {
            Outcome::Blocked {
                dependency: missing.addon.clone(),
            }
        } else {
            let (outcome, abort) = install_one(pool, guest, vm_id, row, options).await?;
            report.aborted = abort;
            outcome
        };
        if matches!(outcome, Outcome::Installed) {
            installed.insert(row.name.as_str());
        }
        report.addons.push(AddonReport {
            addon_id: row.addon_id,
            name: row.name.clone(),
            version: row.version.clone(),
            outcome,
        });
    }
    Ok(report)
}

/// Runs install then verify for one add-on and records the result. The second
/// value is set when the run must stop.
async fn install_one(
    pool: &PgPool,
    guest: &impl Guest,
    vm_id: Uuid,
    row: &Row,
    options: &Options,
) -> Result<(Outcome, Option<String>), Error> {
    store::mark_running(pool, vm_id, row.addon_id).await?;
    info!(%vm_id, addon = %row.name, version = %row.version, "installing add-on");
    // Cloud-init already ran an add-on planned at create. Running its install
    // script again could repeat side effects, so only its verify script runs.
    let cloud_init = row.delivery == "cloud_init";
    let verify = row.scripts.0.verify.as_ref();
    if cloud_init && verify.is_none() {
        let error = "delivered by cloud-init and has no verify script to confirm it".to_owned();
        store::mark_failed(pool, vm_id, row.addon_id, None, &error, None).await?;
        return Ok((
            Outcome::Failed {
                exit_code: None,
                error,
            },
            None,
        ));
    }
    // A saved `verify` stage means install already exited 0 on an earlier run.
    let install = (!cloud_init && row.agent_stage.as_deref() != Some("verify"))
        .then_some(&row.scripts.0.install);
    for (stage, script) in [("install", install), ("verify", verify)] {
        let Some(script) = script else { continue };
        let command = command(&row.run_as, &row.version, script);
        let resume = row
            .agent_pid
            .filter(|_| row.agent_stage.as_deref() == Some(stage))
            .and_then(|pid| u64::try_from(pid).ok());
        let run = guest.run(command, options.script_timeout, resume).await;
        let (exit_code, error, abort, saved) = match run {
            Ok(output) if output.success() => continue,
            Ok(output) => (output.exit_code, describe(stage, &output), None, None),
            Err(error) => {
                let message = format!("{stage}: {error}");
                let saved = error
                    .pid()
                    .and_then(|pid| i64::try_from(pid).ok())
                    .map(|pid| (pid, stage));
                (None, message.clone(), Some(message), saved)
            }
        };
        warn!(%vm_id, addon = %row.name, stage, ?exit_code, "add-on failed");
        store::mark_failed(pool, vm_id, row.addon_id, exit_code, &error, saved).await?;
        return Ok((Outcome::Failed { exit_code, error }, abort));
    }
    store::mark_installed(pool, vm_id, row.addon_id).await?;
    Ok((Outcome::Installed, None))
}

/// The same invocation the create-time snippet uses: the pinned version in the
/// environment, the account the manifest expects, `bash -ec` so the first
/// failing command ends the script. Each part is one argument, so nothing is
/// parsed by a shell on the way in.
fn command(run_as: &str, version: &str, script: &str) -> Vec<String> {
    [
        "runuser",
        "--user",
        run_as,
        "--",
        "env",
        &format!("NEPHOS_ADDON_VERSION={version}"),
        "bash",
        "-ec",
        script,
    ]
    .map(String::from)
    .to_vec()
}

/// `install exited with code 3: <stderr tail>`.
fn describe(stage: &str, output: &GuestOutput) -> String {
    let how = match (output.exit_code, output.signal) {
        (Some(code), _) => format!("{stage} exited with code {code}"),
        (None, Some(signal)) => format!("{stage} was killed by signal {signal}"),
        (None, None) => format!("{stage} ended without an exit code"),
    };
    let tail = tail(&output.stderr);
    if tail.is_empty() {
        format!("{how} (no stderr output)")
    } else {
        format!("{how}: {tail}")
    }
}

/// The last [`TAIL_BYTES`] of `text`, cut at a character boundary.
fn tail(text: &str) -> String {
    let text = text.trim();
    if text.len() <= TAIL_BYTES {
        return text.to_owned();
    }
    let mut start = text.len() - TAIL_BYTES;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("...{}", text[start..].trim_start())
}
