//! Reads the VRRP state files the `notify` commands write and turns them into
//! the report's keepalived entries (#276, NET-12/AD-03): one file per
//! instance, named after it, holding `MASTER`, `BACKUP` or `FAULT` (#275).

use std::fs;
use std::path::Path;

use nephos_proto::{KeepalivedState, VrrpState};
use tracing::warn;

/// Reads every `dir/<name>` state file into a [`KeepalivedState`]: the file
/// name is the instance name, the trimmed contents the state. Entries are
/// sorted by instance name, so the same files always report the same order.
///
/// A file that cannot be read or holds an unknown keyword is skipped with a
/// warning: the report is a fact, and a missing fact never fails the report —
/// the instance simply does not appear. The state files carry only the state
/// word, so [`held_addresses`](KeepalivedState::held_addresses) stays empty
/// (the proto documents it empty on a backup).
pub fn read_states(dir: &Path) -> Vec<KeepalivedState> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        // No directory yet means keepalived has written no state; that is not
        // a warning, the same reading a missing file gets in `crate::state`.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            warn!(
                dir = %dir.display(),
                %error,
                "keepalived state directory is unreadable; reporting no instances"
            );
            return Vec::new();
        }
    };
    let mut states = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warn!(
                    dir = %dir.display(),
                    %error,
                    "keepalived state entry is unreadable; skipped"
                );
                continue;
            }
        };
        let path = entry.path();
        let Ok(instance) = entry.file_name().into_string() else {
            warn!(path = %path.display(), "keepalived state file name is not UTF-8; skipped");
            continue;
        };
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                warn!(
                    path = %path.display(),
                    %error,
                    "keepalived state file is unreadable; skipped"
                );
                continue;
            }
        };
        let state = match text.trim() {
            "MASTER" => VrrpState::Master,
            "BACKUP" => VrrpState::Backup,
            "FAULT" => VrrpState::Fault,
            other => {
                warn!(
                    path = %path.display(),
                    state = other,
                    "keepalived state file holds an unknown keyword; skipped"
                );
                continue;
            }
        };
        states.push(KeepalivedState {
            instance,
            state,
            // The state files carry only the state word, not the addresses.
            held_addresses: Vec::new(),
        });
    }
    states.sort_by(|a, b| a.instance.cmp(&b.instance));
    states
}

#[cfg(test)]
mod tests {
    use std::fs;

    use nephos_proto::VrrpState;

    use super::read_states;

    /// One MASTER and one BACKUP file: both are read, with the right instance
    /// names and states; trailing whitespace is trimmed.
    #[test]
    fn reads_master_and_backup() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("vrrp-egress"), "MASTER").unwrap();
        fs::write(dir.path().join("vrrp-other"), "BACKUP\n").unwrap();

        let states = read_states(dir.path());

        assert_eq!(states.len(), 2);
        assert_eq!(states[0].instance, "vrrp-egress");
        assert_eq!(states[0].state, VrrpState::Master);
        assert!(states[0].held_addresses.is_empty());
        assert_eq!(states[1].instance, "vrrp-other");
        assert_eq!(states[1].state, VrrpState::Backup);
        assert!(states[1].held_addresses.is_empty());
    }

    /// An unreadable file (a directory, which cannot be read as text) and one
    /// with an unknown keyword are skipped — with a warning, never a panic;
    /// the valid file is still read.
    #[test]
    fn skips_garbage() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("vrrp-egress"), "MASTER").unwrap();
        fs::write(dir.path().join("vrrp-nonsense"), "WEIRD\n").unwrap();
        fs::create_dir(dir.path().join("vrrp-dir")).unwrap();

        let states = read_states(dir.path());

        assert_eq!(states.len(), 1, "only the valid state file is reported");
        assert_eq!(states[0].instance, "vrrp-egress");
        assert_eq!(states[0].state, VrrpState::Master);
    }
}
