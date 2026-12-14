//! The host side of applying a config: render each section and write it only if it changed.

use std::fs;
use std::path::PathBuf;

use nephos_proto::{ConfigSection, DesiredHostConfig};
use thiserror::Error;

use crate::state::{StateError, io, restrict_private_file, write_atomic};

/// Every section the agent owns, in the order they are applied.
pub const SECTIONS: [ConfigSection; 6] = [
    ConfigSection::VpcFirewalls,
    ConfigSection::NatRules,
    ConfigSection::VrfRoutes,
    ConfigSection::Keepalived,
    ConfigSection::Gateways,
    ConfigSection::ArpProbes,
];

/// The usual plan, plus snippet staging when there is work for the host.
pub fn sections(config: &DesiredHostConfig) -> impl Iterator<Item = ConfigSection> {
    SECTIONS
        .into_iter()
        .chain((!config.addon_snippets.is_empty()).then_some(ConfigSection::AddonSnippets))
}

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
    /// A 1:1 NAT pair could not be bound to the host's routing topology.
    #[error(transparent)]
    NatPair(#[from] crate::egress::PairError),
    #[error("invalid keepalived instance or interface name")]
    KeepalivedName,
    /// Invalid VPC firewall input.
    #[error(transparent)]
    FirewallConfig(#[from] nephos_proto::ProtocolError),
    /// nft accepted the VPC firewall transaction but the loaded table differs.
    #[error("VPC firewall table did not match desired state after replace")]
    FirewallReadBack,
    /// Keepalived policy reconciliation continued after independent failures.
    #[error("{0}")]
    KeepalivedPolicy(String),
    /// One or more cloud-init snippets could not be staged.
    #[error("{0}")]
    AddonSnippets(String),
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
        ConfigSection::VpcFirewalls => "vpc_firewalls",
        ConfigSection::AddonSnippets => "addon_snippets",
        ConfigSection::NatRules => "nat_rules",
        ConfigSection::VrfRoutes => "vrf_routes",
        ConfigSection::Keepalived => "keepalived",
        ConfigSection::Gateways => "gateways",
        ConfigSection::ArpProbes => "arp_probes",
        _ => "other",
    }
}

fn file_mode(section: ConfigSection) -> u32 {
    match section {
        ConfigSection::NatRules
        | ConfigSection::VrfRoutes
        | ConfigSection::Keepalived
        | ConfigSection::ArpProbes => 0o644,
        // Gateway snapshots include tunnel credentials. New sections default to private.
        _ => 0o600,
    }
}

/// The canonical text of one section of `config`: what the host must look like.
pub fn render(
    config: &DesiredHostConfig,
    section: ConfigSection,
) -> Result<String, DataPlaneError> {
    if section == ConfigSection::VpcFirewalls {
        return crate::vpc_firewall::render(config);
    }
    let name = section_name(section);
    let value = match section {
        ConfigSection::NatRules => serde_json::to_string_pretty(&config.nat_rules),
        ConfigSection::AddonSnippets => serde_json::to_string_pretty(&config.addon_snippets),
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
    /// Snippets verified on disk for the current request.
    fn applied_addon_snippets(&self, _config: &DesiredHostConfig) -> Vec<String> {
        Vec::new()
    }
}

/// Apply the plan in order, keeping the previous keepalived policy if NAT
/// could not load its new guard. Independent sections still get their turn.
pub fn apply_plan(
    dataplane: &impl DataPlane,
    config: &DesiredHostConfig,
    sections: impl IntoIterator<Item = ConfigSection>,
) -> impl Iterator<Item = (ConfigSection, Result<(), DataPlaneError>)> {
    let mut nat_failed = false;
    sections.into_iter().filter_map(move |section| {
        if section == ConfigSection::Keepalived && nat_failed {
            return None;
        }
        let result =
            render(config, section).and_then(|wanted| dataplane.apply(section, &wanted, config));
        nat_failed |= section == ConfigSection::NatRules && result.is_err();
        Some((section, result))
    })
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

    /// Secure existing snapshots before a cycle can skip rewriting them.
    pub(crate) fn secure_existing(&self) -> Result<(), StateError> {
        match fs::symlink_metadata(&self.dir) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Ok(_) => {
                return Err(io(&self.dir)(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "rendered state is not a directory",
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(io(&self.dir)(error)),
        }
        for section in SECTIONS {
            if file_mode(section) == 0o600 {
                restrict_private_file(&self.file(section))?;
            }
        }
        Ok(())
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
        write_atomic(&self.file(section), rendered.as_bytes(), file_mode(section))?;
        Ok(())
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
            vpc_firewalls: None,
            addon_snippets: Vec::new(),
            agent_release: None,
        }
    }

    /// A config with a tunnel credential in the gateway section.
    pub fn config_with_tunnel() -> DesiredHostConfig {
        let mut config = empty_config();
        config.gateways.push(
            serde_json::from_value(serde_json::json!({
                "gateway_id": "01936f8a-0000-7000-8000-000000000005",
                "vpc_id": "01936f8a-0000-7000-8000-000000000003",
                "ct_vmid": 10500,
                "dns_domain": "example.internal",
                "dhcp_mtu": 1450,
                "reservations": [],
                "tunnel": {"token": "fixture-secret"}
            }))
            .unwrap(),
        );
        config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::StateDir;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn gateway_snapshot_is_private_before_and_after_rename() {
        let dir = tempfile::tempdir().unwrap();
        let plane = FileDataPlane::new(dir.path().to_owned());
        let section = ConfigSection::Gateways;
        let config = testutil::config_with_tunnel();
        let rendered = render(&config, section).unwrap();
        let path = dir.path().join("gateways.json");
        let tmp = dir.path().join("gateways.tmp");
        fs::write(&tmp, &rendered).unwrap();
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644)).unwrap();

        // Block the final rename so the temporary file can be inspected.
        fs::create_dir(&path).unwrap();
        assert!(plane.apply(section, &rendered, &config).is_err());
        assert_eq!(mode(&tmp), 0o600);
        assert!(fs::read_to_string(&tmp).unwrap().contains("fixture-secret"));

        fs::remove_dir(&path).unwrap();
        plane.apply(section, &rendered, &config).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(fs::read_to_string(&path).unwrap(), rendered);
        assert!(!tmp.exists());
    }

    #[test]
    fn startup_tightens_existing_gateway_copies_only() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateDir::new(dir.path());
        let rendered_dir = state.rendered_dir();
        fs::create_dir(&rendered_dir).unwrap();
        let config = testutil::config_with_tunnel();
        let gateway = render(&config, ConfigSection::Gateways).unwrap();
        for (name, contents) in [
            ("gateways.json", gateway.as_str()),
            ("gateways.tmp", gateway.as_str()),
            ("keepalived.json", "[]"),
        ] {
            let path = rendered_dir.join(name);
            fs::write(&path, contents).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }
        state.initialize().unwrap();
        for name in ["gateways.json", "gateways.tmp"] {
            let path = rendered_dir.join(name);
            assert_eq!(mode(&path), 0o600);
            assert_eq!(fs::read_to_string(&path).unwrap(), gateway);
        }
        assert_eq!(mode(&rendered_dir.join("keepalived.json")), 0o644);
    }
}
