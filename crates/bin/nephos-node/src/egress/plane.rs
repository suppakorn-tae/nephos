//! Egress NAT rules (NET-04, ARC-03): the data plane that ensures IPv4
//! forwarding (`sysctl -w net.ipv4.ip_forward=1`, #445), checks the
//! `nat_rules` section with `nft -c`, loads it with `nft -f` and stores the
//! rendered text — the same wrapper shape as
//! [`GatewayPlane`](crate::gateway::GatewayPlane), for one section.

use nephos_proto::{ConfigSection, DesiredHostConfig, NatRule};
use tracing::warn;

use crate::dataplane::{DataPlane, DataPlaneError};
use crate::egress::nft::{render_nft, zone_bridge_matches};
use crate::host::{Host, RealHost, run_ok};

/// Applies the `nat_rules` section to the host and stores the rendered text
/// — the same wrapper shape as [`GatewayPlane`](crate::gateway::GatewayPlane),
/// for one section.
pub struct EgressPlane<D, H = RealHost> {
    inner: D,
    host: H,
}

impl<D> EgressPlane<D, RealHost> {
    /// Wraps `inner`; host commands run on the real machine.
    pub fn new(inner: D) -> Self {
        Self {
            inner,
            host: RealHost,
        }
    }
}

#[cfg(test)]
impl<D: DataPlane, H: Host> EgressPlane<D, H> {
    /// Wraps `inner` with a specific host, so tests can fake `nft`.
    pub fn with_host(inner: D, host: H) -> Self {
        Self { inner, host }
    }

    /// The wrapped host, so tests can assert the commands that ran.
    pub fn host(&self) -> &H {
        &self.host
    }
}

impl<D: DataPlane, H: Host> DataPlane for EgressPlane<D, H> {
    fn current(
        &self,
        section: ConfigSection,
        config: &DesiredHostConfig,
    ) -> Result<Option<String>, DataPlaneError> {
        let stored = self.inner.current(section, config)?;
        if section != ConfigSection::NatRules {
            return Ok(stored);
        }
        let Some(text) = stored else {
            return Ok(None);
        };
        // The stored text is only what the host *should* look like. A table
        // that is gone — a reboot wiped the in-kernel ruleset — counts as not
        // in place (`Ok(None)`), so the next cycle applies again (ARC-03). A
        // check that cannot run counts the same way: the cycle applies, and
        // the apply reports the real error if `nft` itself is broken.
        // The table is `inet nephos`, the one [`render_nft`] destroys and
        // re-creates; the words are separate argv elements, as `nft` expects.
        match run_ok(
            &self.host,
            "nft",
            &["list", "table", "inet", "nephos"],
            None,
        ) {
            Ok(output) => {
                // Older agents stored OneToOne entries while loading only
                // subnet SNAT. Re-render those snapshots on upgrade.
                let wants_pairs = config
                    .nat_rules
                    .iter()
                    .any(|rule| matches!(rule, NatRule::OneToOne(_)));
                let has_pairs = output
                    .stdout
                    .lines()
                    .any(|line| line.trim() == "chain zone {");
                if wants_pairs != has_pairs {
                    return Ok(None);
                }
                if wants_pairs {
                    let wanted = match render_nft(&config.nat_rules, &self.host) {
                        Ok(wanted) => wanted,
                        Err(error) => {
                            warn!(%error, "cannot verify the 1:1 NAT bridge matches");
                            return Ok(None);
                        }
                    };
                    // The zone and forward guard bridge matches are replaced
                    // together whenever the owning VRF's membership changes.
                    if !zone_bridge_matches(&output.stdout).eq(zone_bridge_matches(&wanted)) {
                        return Ok(None);
                    }
                }
                Ok(Some(text))
            }
            Err(error) => {
                warn!(%error, "cannot list the nephos nftables table; counting it as not in place");
                Ok(None)
            }
        }
    }

    fn apply(
        &self,
        section: ConfigSection,
        rendered: &str,
        config: &DesiredHostConfig,
    ) -> Result<(), DataPlaneError> {
        if section == ConfigSection::NatRules {
            let rules = parse(rendered)?;
            let text = render_nft(&rules, &self.host)?;
            // The node must forward for any egress to work, and Debian guests
            // ship with `net.ipv4.ip_forward` off: the reference's step 1 is
            // `sysctl -w net.ipv4.ip_forward=1` (docs/egress-reference.md), and
            // without it every egress check fails once the rules load (#445).
            // `sysctl -w` is idempotent, so a re-run gives the same result
            // (ARC-03). No rules, no egress, nothing to forward: no command.
            if !rules.is_empty() {
                run_ok(&self.host, "sysctl", &["-w", "net.ipv4.ip_forward=1"], None)?;
            }
            // The `-` argument makes nft read the batch from stdin.
            // Check before load: `nft -c` parses the file without touching
            // the kernel, so a bad ruleset fails here and the host keeps
            // running the previous one.
            run_ok(&self.host, "nft", &["-c", "-f", "-"], Some(text.as_bytes()))?;
            run_ok(&self.host, "nft", &["-f", "-"], Some(text.as_bytes()))?;
        }
        self.inner.apply(section, rendered, config)
    }
}

/// Parses a stored or rendered `nat_rules` section.
/// [`DataPlaneError::Render`] is the only variant that carries a
/// `serde_json::Error`; here it means the section text could not be read back
/// into NAT rules.
fn parse(text: &str) -> Result<Vec<NatRule>, DataPlaneError> {
    serde_json::from_str(text).map_err(|source| DataPlaneError::Render {
        section: "nat_rules",
        source,
    })
}
