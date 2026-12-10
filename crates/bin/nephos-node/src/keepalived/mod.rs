//! Keepalived: the VRRP instances that move the shared egress address between
//! exit nodes (NET-12). The conf is rendered, checked with `keepalived
//! --config-test`, moved into place and reloaded; the `notify` commands write
//! each instance's VRRP state to files the report reads and — per #486 —
//! install or tear down the egress policy route, so egress follows the VIP.

#[cfg(test)]
mod tests;

mod policy;
mod render;
pub mod state;

use std::fs;
use std::path::PathBuf;

use nephos_proto::{ConfigSection, DesiredHostConfig, KeepalivedInstance};
use tracing::info;

use crate::dataplane::{DataPlane, DataPlaneError};
use crate::host::{Host, HostError, RealHost, run_ok};
use crate::state::{StateError, write_atomic};

pub use render::{CONF_PATH, STATE_DIR, render_conf};

/// The user keepalived runs its notify scripts as once
/// `enable_script_security` is on (#484): keepalived refuses the whole conf
/// when the user is missing, and the Debian 13 `keepalived` package creates
/// no user, so the agent ensures one exists before `--config-test`.
const SCRIPT_USER: &str = "keepalived_script";

pub struct KeepalivedPlane<D, H = RealHost> {
    inner: D,
    host: H,
    /// Where the rendered conf lives; [`CONF_PATH`] on a real host.
    conf_path: PathBuf,
    /// Where the `notify` commands write the state; [`STATE_DIR`] on a real
    /// host. Created on apply, so a notify write cannot fail on a missing
    /// directory (the unit has no `RuntimeDirectory`). The conf's `notify`
    /// lines always name [`STATE_DIR`] — `render_conf` is pure and never sees
    /// these paths — so a test that points this at a temp dir still asserts
    /// the real path in the golden text.
    state_dir: PathBuf,
}

impl<D> KeepalivedPlane<D, RealHost> {
    /// Wraps `inner`, writing [`CONF_PATH`] and keeping state under
    /// [`STATE_DIR`] on the real machine.
    pub fn new(inner: D) -> Self {
        Self {
            inner,
            host: RealHost,
            conf_path: PathBuf::from(CONF_PATH),
            state_dir: PathBuf::from(STATE_DIR),
        }
    }
}

#[cfg(test)]
impl<D: DataPlane, H: Host> KeepalivedPlane<D, H> {
    /// Wraps `inner` with a chosen host runner and paths, so tests can fake
    /// the host commands and point both paths at a temp dir.
    pub fn with_host(
        inner: D,
        host: H,
        conf_path: impl Into<PathBuf>,
        state_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            inner,
            host,
            conf_path: conf_path.into(),
            state_dir: state_dir.into(),
        }
    }

    /// The wrapped host, so tests can assert the commands that ran.
    pub fn host(&self) -> &H {
        &self.host
    }
}

impl<D: DataPlane, H: Host> DataPlane for KeepalivedPlane<D, H> {
    /// The stored text, but `None` when the conf at [`CONF_PATH`] differs from
    /// `render_conf(stored, policy derived from config)` (or is missing): the
    /// machine is not in the state the section asks for, so the cycle applies
    /// again. The policy comes from the config, not from the stored text
    /// (#486): a change in the egress sections re-renders the conf even when
    /// the instances themselves are unchanged.
    fn current(
        &self,
        section: ConfigSection,
        config: &DesiredHostConfig,
    ) -> Result<Option<String>, DataPlaneError> {
        let stored = self.inner.current(section, config)?;
        if section != ConfigSection::Keepalived {
            return Ok(stored);
        }
        let Some(text) = stored else {
            return Ok(None);
        };
        let wanted = render_conf(&parse(&text)?, &policy::derive(config));
        Ok(match fs::read_to_string(&self.conf_path) {
            Ok(live) if live == wanted => Some(text),
            _ => None,
        })
    }

    fn apply(
        &self,
        section: ConfigSection,
        rendered: &str,
        config: &DesiredHostConfig,
    ) -> Result<(), DataPlaneError> {
        if section == ConfigSection::Keepalived {
            let instances = parse(rendered)?;
            self.apply_conf(
                &render_conf(&instances, &policy::derive(config)),
                instances.is_empty(),
            )?;
        }
        self.inner.apply(section, rendered, config)
    }
}

impl<D: DataPlane, H: Host> KeepalivedPlane<D, H> {
    /// Writes `conf` to a temp file next to the conf path, checks it with
    /// `keepalived --config-test` before it moves into place, then reloads
    /// keepalived — or stops it, when no instances remain.
    fn apply_conf(&self, conf: &str, empty: bool) -> Result<(), DataPlaneError> {
        self.ensure_script_user()?;
        fs::create_dir_all(&self.state_dir).map_err(|source| StateError::Io {
            path: self.state_dir.clone(),
            source,
        })?;
        let tmp = self.tmp_path();
        write_atomic(&tmp, conf.as_bytes(), 0o644)?;
        let tmp_text = tmp.to_string_lossy();
        if let Err(error) = run_ok(
            &self.host,
            "keepalived",
            &["--config-test", "-f", &tmp_text],
            None,
        ) {
            // A conf keepalived rejects never moves into place; the temp file
            // goes with it, so a re-run starts clean.
            let _ = fs::remove_file(&tmp);
            return Err(error.into());
        }
        fs::rename(&tmp, &self.conf_path).map_err(|source| StateError::Io { path: tmp, source })?;
        if empty {
            run_ok(&self.host, "systemctl", &["stop", "keepalived"], None)?;
        } else {
            self.reload_or_start()?;
        }
        info!(conf = %self.conf_path.display(), "keepalived config updated");
        Ok(())
    }

    /// `systemctl reload keepalived`; when that fails because the unit is not
    /// running, `systemctl enable --now keepalived` starts it. A reload that
    /// fails while the unit runs is a real error and propagates.
    ///
    /// systemctl's own text for "the unit is not running" varies between
    /// versions (e.g. "Job type reload is not applicable for unit
    /// keepalived.service."), so the state is asked with `systemctl is-active
    /// --quiet` — the same check the gateway uses for dnsmasq.
    fn reload_or_start(&self) -> Result<(), DataPlaneError> {
        if let Err(error) = run_ok(&self.host, "systemctl", &["reload", "keepalived"], None) {
            if self.active() {
                return Err(error.into());
            }
            run_ok(
                &self.host,
                "systemctl",
                &["enable", "--now", "keepalived"],
                None,
            )?;
        }
        Ok(())
    }

    /// Whether `systemctl is-active --quiet keepalived` exits successfully.
    fn active(&self) -> bool {
        run_ok(
            &self.host,
            "systemctl",
            &["is-active", "--quiet", "keepalived"],
            None,
        )
        .is_ok()
    }

    /// Idempotently ensures [`SCRIPT_USER`] exists before `--config-test`:
    /// with `enable_script_security`, keepalived rejects any conf when the
    /// script user is missing (#484). `getent passwd` exits non-zero when
    /// the user is absent; a spawn failure means the command itself could
    /// not run and propagates. When the user already exists, no `useradd`
    /// runs, so the second apply changes nothing.
    fn ensure_script_user(&self) -> Result<(), DataPlaneError> {
        match run_ok(&self.host, "getent", &["passwd", SCRIPT_USER], None) {
            Ok(_) => return Ok(()),
            Err(HostError::Failed { .. }) => {}
            Err(error) => return Err(error.into()),
        }
        run_ok(
            &self.host,
            "useradd",
            &["--system", "--no-create-home", SCRIPT_USER],
            None,
        )?;
        Ok(())
    }

    /// The temp file for the write-check-move sequence: the conf's name with a
    /// leading dot and a `.tmp` suffix, in the same directory. A dot-file,
    /// which keepalived never reads (only `keepalived.conf` and its includes
    /// are), so a stale temp file cannot duplicate an instance.
    fn tmp_path(&self) -> PathBuf {
        let name = self
            .conf_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("keepalived.conf");
        self.conf_path.with_file_name(format!(".{name}.tmp"))
    }
}

/// Parses a stored or rendered `keepalived` section.
/// [`DataPlaneError::Render`] is the only variant that carries a
/// `serde_json::Error`; here it means the section text could not be read back
/// into instances.
fn parse(text: &str) -> Result<Vec<KeepalivedInstance>, DataPlaneError> {
    serde_json::from_str(text).map_err(|source| DataPlaneError::Render {
        section: "keepalived",
        source,
    })
}
