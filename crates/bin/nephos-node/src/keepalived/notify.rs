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

use super::policy::EgressPolicy;
use super::render::{MANAGED, STATE_DIR, sh_single_quoted};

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

/// The notify events in the order the conf and the scripts render them: the
/// keepalived keyword and the state word the event's script writes to
/// [`STATE_DIR`]. FAULT withdraws pair policy while retaining the existing
/// subnet policy behavior.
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

pub(super) struct PairNotify<'a> {
    pub state_dir: &'a Path,
    pub targets: &'a [super::pair_policy::Target],
}

/// Every notify script for `instances`, in [`EVENTS`] order per instance.
pub fn scripts(
    instances: &[KeepalivedInstance],
    policy: &EgressPolicy,
    pairs: Option<PairNotify<'_>>,
    runs_egress_policy: impl Fn(&KeepalivedInstance, &str) -> bool,
) -> Vec<NotifyScript> {
    let mut scripts = Vec::new();
    for instance in instances {
        for &(keyword, state) in &EVENTS {
            let commands = match (keyword, runs_egress_policy(instance, state)) {
                ("notify_master", true) => policy.master_commands(),
                ("notify_backup", true) => policy.backup_commands(),
                _ => Vec::new(),
            };
            let pair = pairs.as_ref().filter(|pairs| {
                pairs
                    .targets
                    .iter()
                    .any(|target| target.instance == instance.name)
            });
            let mut body = if let Some(pair) = pair {
                let directory = sh_single_quoted(&pair.state_dir.to_string_lossy());
                let instance = sh_single_quoted(&instance.name);
                format!(
                    "pair_status=0; '{INSTALLED_AGENT}' keepalived-pairs '{directory}' '{instance}' {state} || pair_status=$?"
                )
            } else {
                format!(
                    "printf {state} > {STATE_DIR}/{}",
                    sh_single_quoted(&instance.name)
                )
            };
            for command in commands {
                body.push_str("; ");
                body.push_str(&command);
            }
            if pair.is_some() {
                body.push_str("; exit \"$pair_status\"");
            }
            scripts.push(NotifyScript {
                file_name: file_name(&instance.name, state),
                content: format!("#!/bin/sh\n# {MANAGED}\n{body}\n"),
            });
        }
    }
    scripts
}

#[cfg(test)]
pub fn render_scripts(
    instances: &[KeepalivedInstance],
    policy: &EgressPolicy,
) -> Vec<NotifyScript> {
    scripts(instances, policy, None, |_, _| true)
}

/// The file-name-safe form of an instance name: every byte outside
/// `[A-Za-z0-9._-]` becomes `%XX` (uppercase hex; the percent sign itself is
/// encoded, so the form is injective). An instance name reaches here
/// unvalidated — the proto only requires it non-empty — and the same name is
/// embedded verbatim in the conf, so without this a name could steer the
/// write outside [`SCRIPT_DIR`] (`../`) or put two instances on one file;
/// the encoding keeps every name recoverable and two different names on
/// different files. The lab's `nephos_egress` is unchanged.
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
