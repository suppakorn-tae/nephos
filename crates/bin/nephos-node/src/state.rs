//! The agent's local state directory: enrolment identity and the last applied config.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use nephos_core::ResourceId;
use nephos_proto::{DesiredHostConfig, EnrolmentResponse};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Where the agent keeps its identity and the last config (default `/var/lib/nephos-node`).
#[derive(Clone, Debug)]
pub struct StateDir {
    root: PathBuf,
}

/// What can go wrong reading or writing the state directory.
#[derive(Debug, Error)]
pub enum StateError {
    /// The filesystem refused.
    #[error("state file {path}: {source}")]
    Io {
        /// The file involved.
        path: PathBuf,
        /// The underlying error.
        source: std::io::Error,
    },
    /// A state file exists but is not what this build wrote.
    #[error("state file {path} is corrupt: {source}")]
    Corrupt {
        /// The file involved.
        path: PathBuf,
        /// The parse error.
        source: serde_json::Error,
    },
}

/// What the agent remembers about the panel after enrolment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enrolled {
    /// Base URL of the panel's agent API.
    pub panel_url: String,
    /// The host id from enrolment; `None` for agents enrolled before the panel sent it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<ResourceId>,
}

impl StateDir {
    /// A state directory rooted at `root`; nothing is created until a write.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The directory the data plane renders its section files into.
    pub fn rendered_dir(&self) -> PathBuf {
        self.root.join("rendered")
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// PEM bundle (private key then certificate) used as the mutual-TLS identity.
    pub fn identity_pem_path(&self) -> PathBuf {
        self.path("client-identity.pem")
    }

    /// PEM bundle of the panel CA to trust.
    pub fn ca_pem_path(&self) -> PathBuf {
        self.path("ca.pem")
    }

    /// Whether this host already enrolled.
    pub fn is_enrolled(&self) -> bool {
        self.path("enrolled.json").exists()
    }

    /// Stores the identity from a successful enrolment. The private key file is `0600`.
    pub fn save_enrolment(
        &self,
        response: &EnrolmentResponse,
        private_key_pem: &str,
    ) -> Result<(), StateError> {
        let identity = format!("{private_key_pem}\n{}", response.client_certificate_pem);
        write_atomic(&self.identity_pem_path(), identity.as_bytes(), 0o600)?;
        write_atomic(
            &self.ca_pem_path(),
            response.ca_certificate_pem.as_bytes(),
            0o644,
        )?;
        let enrolled = Enrolled {
            panel_url: response.panel_url.clone(),
            host_id: response.host_id,
        };
        write_json(&self.path("enrolled.json"), &enrolled)
    }

    /// The panel the agent enrolled with, if any.
    pub fn load_enrolled(&self) -> Result<Option<Enrolled>, StateError> {
        read_json(&self.path("enrolled.json"))
    }

    /// The last config this host fully applied.
    pub fn load_last_config(&self) -> Result<Option<DesiredHostConfig>, StateError> {
        read_json(&self.path("last-config.json"))
    }

    /// Remembers `config` as the last fully applied config.
    pub fn save_last_config(&self, config: &DesiredHostConfig) -> Result<(), StateError> {
        let path = self.path("last-config.json");
        let bytes = serde_json::to_vec_pretty(config).map_err(|source| StateError::Corrupt {
            path: path.clone(),
            source,
        })?;
        if fs::read(&path).is_ok_and(|existing| existing == bytes) {
            return Ok(());
        }
        write_atomic(&path, &bytes, 0o644)
    }
}

fn io(path: &Path) -> impl Fn(std::io::Error) -> StateError + '_ {
    move |source| StateError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Writes `bytes` to a temporary file and renames it over `path`, so a crash
/// never leaves a half-written file behind.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<(), StateError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io(parent))?;
    }
    let tmp = path.with_extension("tmp");
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(&tmp)
        .map_err(io(&tmp))?;
    file.write_all(bytes).map_err(io(&tmp))?;
    file.sync_all().map_err(io(&tmp))?;
    fs::rename(&tmp, path).map_err(io(path))
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), StateError> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|source| StateError::Corrupt {
        path: path.to_owned(),
        source,
    })?;
    write_atomic(path, &bytes, 0o644)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, StateError> {
    match fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|source| StateError::Corrupt {
                    path: path.to_owned(),
                    source,
                })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io(path)(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nephos_proto::PROTOCOL_VERSION;
    use std::str::FromStr;

    #[test]
    fn enrolment_is_stored_and_the_key_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateDir::new(dir.path());
        assert!(!state.is_enrolled());
        let host_id = ResourceId::from_str("01936f8a-0000-7000-8000-000000000001").unwrap();
        let response = EnrolmentResponse {
            protocol_version: PROTOCOL_VERSION,
            panel_url: "https://cloud.example.com".into(),
            host_id: Some(host_id),
            client_certificate_pem: "CERT".into(),
            ca_certificate_pem: "CA".into(),
        };
        state.save_enrolment(&response, "KEY").unwrap();
        assert!(state.is_enrolled());
        let enrolled = state.load_enrolled().unwrap().unwrap();
        assert_eq!(enrolled.panel_url, "https://cloud.example.com");
        assert_eq!(enrolled.host_id, Some(host_id));
        let mode = fs::metadata(state.identity_pem_path())
            .unwrap()
            .permissions();
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(mode.mode() & 0o777, 0o600);
    }

    #[test]
    fn a_missing_last_config_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            StateDir::new(dir.path())
                .load_last_config()
                .unwrap()
                .is_none()
        );
    }
}
