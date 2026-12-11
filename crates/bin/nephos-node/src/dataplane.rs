//! The host side of applying a config: render each section and write it only if it changed.

use std::fs;
use std::path::PathBuf;

use nephos_proto::{ConfigSection, DesiredHostConfig};
use thiserror::Error;

use crate::state::{StateError, write_atomic};

/// Every section the agent owns, in the order they are applied.
pub const SECTIONS: [ConfigSection; 5] = [
    ConfigSection::NatRules,
    ConfigSection::VrfRoutes,
    ConfigSection::Keepalived,
    ConfigSection::Gateways,
    ConfigSection::ArpProbes,
];

/// A data-plane step failed; the other sections are still tried.
#[derive(Debug, Error)]
pub enum DataPlaneError {
    /// Reading or writing the section's file failed.
    #[error(transparent)]
    State(#[from] StateError),
    /// A gateway container could not be configured.
    #[error(transparent)]
    Gateway(#[from] crate::gateway::GatewayError),
    /// A host command could not be run or exited unsuccessfully.
    #[error(transparent)]
    Host(#[from] crate::host::HostError),
    /// The section could not be rendered.
    #[error("render {section}: {source}")]
    Render {
        /// Section name.
        section: &'static str,
        /// The serialisation error.
        source: serde_json::Error,
    },
}

/// Short stable name of a section, used in file names and logs.
pub fn section_name(section: ConfigSection) -> &'static str {
    match section {
        ConfigSection::NatRules => "nat_rules",
        ConfigSection::VrfRoutes => "vrf_routes",
        ConfigSection::Keepalived => "keepalived",
        ConfigSection::Gateways => "gateways",
        ConfigSection::ArpProbes => "arp_probes",
        _ => "other",
    }
}

/// The canonical text of one section of `config`: what the host must look like.
pub fn render(
    config: &DesiredHostConfig,
    section: ConfigSection,
) -> Result<String, DataPlaneError> {
    let name = section_name(section);
    let value = match section {
        ConfigSection::NatRules => serde_json::to_string_pretty(&config.nat_rules),
        ConfigSection::VrfRoutes => serde_json::to_string_pretty(&config.vrf_routes),
        ConfigSection::Keepalived => serde_json::to_string_pretty(&config.keepalived_instances),
        ConfigSection::Gateways => serde_json::to_string_pretty(&config.gateways),
        ConfigSection::ArpProbes => serde_json::to_string_pretty(&config.arp_probes),
        _ => Ok(String::new()),
    };
    value.map_err(|source| DataPlaneError::Render {
        section: name,
        source,
    })
}

/// What the host currently has and how to change it. The only place the agent
/// touches the machine; a fake in tests proves "panel down = untouched".
///
/// Both methods receive the whole [`DesiredHostConfig`], not just the section:
/// the keepalived plane renders its notify scripts from the egress sections
/// too (#486), and a plane that ignores the config simply does not read it.
pub trait DataPlane: Send + Sync {
    /// The rendered text currently in place for `section`, if any.
    fn current(
        &self,
        section: ConfigSection,
        config: &DesiredHostConfig,
    ) -> Result<Option<String>, DataPlaneError>;
    /// Puts `rendered` in place for `section`. Must be safe to repeat.
    fn apply(
        &self,
        section: ConfigSection,
        rendered: &str,
        config: &DesiredHostConfig,
    ) -> Result<(), DataPlaneError>;
}

/// Renders each section into a file under the state directory. The commands
/// that turn those files into nftables, `ip route` and keepalived changes land
/// with the data-plane issues; this keeps the apply cycle real and testable
/// without touching the machine.
pub struct FileDataPlane {
    dir: PathBuf,
}

impl FileDataPlane {
    /// Renders into `dir`.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn file(&self, section: ConfigSection) -> PathBuf {
        self.dir.join(format!("{}.json", section_name(section)))
    }
}

impl DataPlane for FileDataPlane {
    fn current(
        &self,
        section: ConfigSection,
        _config: &DesiredHostConfig,
    ) -> Result<Option<String>, DataPlaneError> {
        let path = self.file(section);
        match fs::read_to_string(&path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(StateError::Io { path, source }.into()),
        }
    }

    fn apply(
        &self,
        section: ConfigSection,
        rendered: &str,
        _config: &DesiredHostConfig,
    ) -> Result<(), DataPlaneError> {
        write_atomic(&self.file(section), rendered.as_bytes(), 0o644).map_err(Into::into)
    }
}

/// Helpers shared by the crate's test suites.
#[cfg(test)]
pub(crate) mod testutil {
    use super::*;

    /// A config whose sections are all empty: for tests of planes that ignore
    /// the config or that build their own section fixtures.
    pub fn empty_config() -> DesiredHostConfig {
        DesiredHostConfig {
            protocol_version: nephos_proto::ProtocolVersion::new(1, 0),
            host_id: "01936f8a-0000-7000-8000-000000000007"
                .parse()
                .expect("fixture host id"),
            version: 1,
            nat_rules: Vec::new(),
            vrf_routes: Vec::new(),
            keepalived_instances: Vec::new(),
            gateways: Vec::new(),
            arp_probes: Vec::new(),
            agent_release: None,
        }
    }
}
