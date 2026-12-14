//! Wire representation and bounds for pending cloud-init vendor snippets.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{ADDON_SNIPPETS_VERSION, DesiredHostConfig, ProtocolError, Result};

/// Maximum number of snippets in a single desired config.
pub const ADDON_SNIPPET_MAX_COUNT: usize = 8;
/// Maximum UTF-8 byte length per snippet.
pub const ADDON_SNIPPET_MAX_BYTES: usize = 128 * 1024;
/// Maximum combined UTF-8 byte length per config.
pub const ADDON_SNIPPET_TOTAL_BYTES: usize = 256 * 1024;

/// A vendor snippet to stage on the host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddonSnippet {
    /// Storage ID and filename in flat `storage:file` form.
    pub volid: String,
    /// Cloud-init vendor data.
    pub content: String,
    /// SHA-256 of the UTF-8 content, in hexadecimal.
    pub checksum: String,
}

impl AddonSnippet {
    /// Split a flat volume ID into a storage ID and a single safe filename.
    pub fn volume_parts(volid: &str) -> Result<(&str, &str)> {
        fn component(value: &str, max: usize) -> bool {
            value.len() <= max
                && value
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        }

        volid
            .split_once(':')
            .filter(|(storage, file)| component(storage, 64) && component(file, 255))
            .ok_or(ProtocolError::Inconsistent(
                "addon_snippets volid must be storage:file with no path separators",
            ))
    }

    /// Validate bounds and syntax. The host verifies the content digest on apply.
    pub fn validate(&self) -> Result<()> {
        Self::volume_parts(&self.volid)?;
        if self.content.len() > ADDON_SNIPPET_MAX_BYTES {
            return Err(ProtocolError::Inconsistent(
                "addon_snippets content exceeds 128 KiB",
            ));
        }
        if self.checksum.len() != 64 || !self.checksum.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ProtocolError::Inconsistent(
                "addon_snippets checksum must be a hexadecimal SHA-256 digest",
            ));
        }
        Ok(())
    }
}

impl DesiredHostConfig {
    pub(super) fn validate_addon_snippets(&self) -> Result<()> {
        if self.addon_snippets.is_empty() {
            return Ok(());
        }
        if ADDON_SNIPPETS_VERSION.is_newer_than(self.protocol_version) {
            return Err(ProtocolError::Inconsistent(
                "addon_snippets requires protocol 1.3 or later",
            ));
        }
        if self.addon_snippets.len() > ADDON_SNIPPET_MAX_COUNT {
            return Err(ProtocolError::Inconsistent(
                "addon_snippets exceeds 8 entries",
            ));
        }
        let mut ids = BTreeSet::new();
        let mut total = 0;
        for snippet in &self.addon_snippets {
            snippet.validate()?;
            if !ids.insert(&snippet.volid) {
                return Err(ProtocolError::Duplicate {
                    what: "add-on snippet volid",
                    value: snippet.volid.clone(),
                });
            }
            total += snippet.content.len();
        }
        if total > ADDON_SNIPPET_TOTAL_BYTES {
            return Err(ProtocolError::Inconsistent(
                "addon_snippets total content exceeds 256 KiB",
            ));
        }
        Ok(())
    }
}
