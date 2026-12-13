//! The egress notify scripts, written as real files (#496): keepalived 2.3.3
//! under `enable_script_security` runs a notify script from a regular,
//! root-owned file only — its path check walks every component of the script
//! path and inhibits anything that is not one, which is what the inline
//! `/bin/sh -c '…'` form tripped on in lab run 48477563441 (`/bin` is a
//! symlink on Debian, so the check never accepted `/bin/sh` as a script
//! file). Each (instance, event) pair therefore gets a root:root 0755 regular
//! file with a `#!/bin/sh` shebang under [`SCRIPT_DIR`], and the conf's
//! `notify` lines reference it by full path with the per-line `root` user.
//! Each hook records the election state and reconciles the policies owned by
//! that instance.

use nephos_proto::KeepalivedInstance;
use std::path::Path;

use super::render::{MANAGED, sh_single_quoted};

/// Where the plane writes the notify scripts and the conf's `notify` lines
/// reference them: the lab reference's proven directory — `ci/lab/egress.sh`
/// writes `nephos-egress-{master,backup}.sh` there, root:root 0755 with
/// shebangs, and they pass every check. The names are instance-scoped
/// (`<slug>-<state>.sh`) so several instances on one host never share a
/// script, and the slug encoding can never let an instance name steer the
/// write outside this directory.
pub const SCRIPT_DIR: &str = "/usr/local/sbin";
// The root-owned installation used by deploy/nephos-node.service and agent updates.
const INSTALLED_AGENT: &str = "/usr/local/bin/nephos-node";

/// The keepalived keyword and state argument for each supported event.
pub(crate) const EVENTS: [(&str, &str); 3] = [
    ("notify_master", "MASTER"),
    ("notify_backup", "BACKUP"),
    ("notify_fault", "FAULT"),
];

/// One rendered notify script: its file name inside [`SCRIPT_DIR`] and its
/// full contents.
#[derive(Debug, PartialEq, Eq)]
pub struct NotifyScript {
    /// `<instance-slug>-<state>.sh`, e.g. `nephos_egress-master.sh`.
    pub file_name: String,
    /// The `#!/bin/sh` shebang, the managed-by header, then the body.
    pub content: String,
}

/// The full path one instance's `<state>` script has in the conf's `notify`
/// line and on disk.
pub fn script_path(instance_name: &str, state: &str) -> String {
    format!("{SCRIPT_DIR}/{}", file_name(instance_name, state))
}

/// The file name (inside [`SCRIPT_DIR`]) one instance's `<state>` script gets.
pub fn file_name(instance_name: &str, state: &str) -> String {
    format!("{}-{}.sh", slug(instance_name), state.to_ascii_lowercase())
}

pub(super) fn valid_instance_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

/// Every notify script for `instances`, in [`EVENTS`] order per instance.
/// The agent reads accepted policy under its runtime lock when the hook runs.
pub fn scripts(instances: &[KeepalivedInstance], state_dir: &Path) -> Vec<NotifyScript> {
    let directory = sh_single_quoted(&state_dir.to_string_lossy());
    let mut scripts = Vec::new();
    for instance in instances {
        let name = sh_single_quoted(&instance.name);
        for (_, state) in EVENTS {
            scripts.push(NotifyScript {
                file_name: file_name(&instance.name, state),
                content: format!(
                    "#!/bin/sh\n# {MANAGED}\nexec '{INSTALLED_AGENT}' keepalived-pairs '{directory}' '{name}' {state}\n"
                ),
            });
        }
    }
    scripts
}

/// The file-name-safe form of an instance name: every byte outside
/// `[A-Za-z0-9._-]` becomes `%XX` (uppercase hex; the percent sign itself is
/// encoded, so the form is injective). The encoding keeps this path helper
/// safe even when called independently of the plane's name validation.
fn slug(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}
