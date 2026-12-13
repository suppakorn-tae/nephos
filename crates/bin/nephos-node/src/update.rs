//! Verifies signed agent releases and atomically replaces the running executable.

use std::fs::{self, File, TryLockError};
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use anyhow::{Context as _, bail, ensure};
use minisign_verify::{PublicKey, Signature};
use nephos_proto::AgentRelease;
use semver::Version;
use sha2::{Digest as _, Sha256};

use crate::panel::Panel;

const RELEASE_KEY: &str = include_str!("../../../../deploy/nephos-release.pub");

pub async fn apply(panel: &impl Panel, release: &AgentRelease) -> anyhow::Result<()> {
    let current = Version::parse(env!("CARGO_PKG_VERSION")).context("invalid running version")?;
    apply_release(panel, release, &current, RELEASE_KEY).await
}

async fn apply_release(
    panel: &impl Panel,
    release: &AgentRelease,
    current: &Version,
    key: &str,
) -> anyhow::Result<()> {
    let target = Version::parse(&release.version).context("invalid release version")?;
    if !target.cmp_precedence(current).is_gt() {
        tracing::warn!(%target, %current, "ignoring agent release with no version increase");
        return Ok(());
    }

    let binary = panel
        .fetch_release(&target, &release.sha256)
        .await
        .context("download agent release")?;
    verify(release, &binary, key)?;
    let executable = std::env::current_exe().context("locate running executable")?;
    let running = File::open("/proc/self/exe").context("open running executable")?;
    install(&executable, &running, &binary).context("replace agent executable")?;
    tracing::info!(%target, "agent updated; exiting for systemd restart");
    std::process::exit(0);
}

fn verify(release: &AgentRelease, binary: &[u8], key: &str) -> anyhow::Result<()> {
    ensure!(
        hex::encode(Sha256::digest(binary)) == release.sha256,
        "agent release SHA-256 mismatch"
    );
    let signature =
        Signature::decode(&release.minisig).context("decode agent minisign signature")?;
    ensure!(
        signature.trusted_comment() == format!("nephos-node v{}", release.version),
        "agent minisign signature is for a different release"
    );
    PublicKey::decode(key)
        .context("decode agent release public key")?
        .verify(binary, &signature, false)
        .context("verify agent minisign signature")
}

fn install(executable: &Path, running: &File, binary: &[u8]) -> anyhow::Result<()> {
    // Serialize updates from processes running the same inode, then check that
    // another process did not already replace it at the executable path.
    match running.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => bail!("another agent update is installing"),
        Err(TryLockError::Error(error)) => return Err(error).context("lock running executable"),
    }
    let original = running.metadata()?;
    let installed = executable.symlink_metadata()?;
    ensure!(
        original.dev() == installed.dev() && original.ino() == installed.ino(),
        "running executable is no longer installed at its original path"
    );

    let parent = executable.parent().context("executable has no parent")?;
    let mut temp =
        tempfile::NamedTempFile::new_in(parent).context("stage agent beside executable")?;
    temp.write_all(binary).context("write staged agent")?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(original.mode() & 0o777))?;
    temp.as_file().sync_all().context("sync staged agent")?;
    temp.persist(executable).context("rename staged agent")?;
    Ok(())
}

#[cfg(test)]
#[path = "update_tests.rs"]
mod tests;
