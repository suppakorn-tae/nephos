//! VRF egress routes (NET-04, NET-13): the agent installs no default route in
//! a VPC's VRF table — the MASTER's egress follows the VIP through the
//! keepalived notify scripts' policy route (#486), and the BACKUP rides the
//! SDN's BGP steering. What remains is the migration path: a default an older
//! agent installed is removed once, and only that one — a BGP route is never
//! touched.

use nephos_proto::{ConfigSection, DesiredHostConfig, VrfEgressRoute};
use tracing::warn;

use crate::dataplane::{DataPlane, DataPlaneError};
use crate::host::{Host, RealHost, run_ok};

/// Whether one `ip route show` line is a default route an older agent
/// installed: it starts with `default`, carries the exact token shape the old
/// `route replace` wrote — `via`, `dev`, `src` and `mtu` — and is not a BGP
/// route. The SDN's steering default (`proto bgp`), which the BACKUP rides,
/// must survive every reconciliation (#486): it never carries the agent's
/// `src`+`mtu` shape, and the agent's old line never carries `proto bgp`.
pub fn is_agent_owned(line: &str) -> bool {
    let words: Vec<&str> = line.split_whitespace().collect();
    words.first() == Some(&"default")
        && ["via", "dev", "src", "mtu"]
            .iter()
            .all(|key| follows(&words, key, None))
        && !follows(&words, "proto", Some("bgp"))
}

/// The `ip -batch` line that removes the default route one `ip route show`
/// line describes: the selector carries the line's own `via`, `dev`, `src` and
/// `mtu`, so only that exact route is deleted. The BGP steering default shares
/// the `default` prefix and the table but has a different gateway and device,
/// so it can never match this selector (#486). `None` when the line is not in
/// the shape [`is_agent_owned`] accepted.
pub fn del_from_line(line: &str, vrf_id: u32) -> Option<String> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let value = |key: &str| {
        words
            .windows(2)
            .find(|pair| pair[0] == key)
            .map(|pair| pair[1])
    };
    let (Some(via), Some(dev), Some(src), Some(mtu)) =
        (value("via"), value("dev"), value("src"), value("mtu"))
    else {
        return None;
    };
    Some(format!(
        "route del default via {via} dev {dev} src {src} mtu {mtu} table {vrf_id}\n"
    ))
}

/// Whether one token is followed by the given value; `None` asks only that the
/// token be followed by anything. A pair match, not a substring match: `via
/// 10.0.0.1` must not match `10.0.0.10`.
fn follows(words: &[&str], key: &str, value: Option<&str>) -> bool {
    words
        .windows(2)
        .any(|pair| pair[0] == key && value.is_none_or(|value| pair[1] == value))
}

/// Applies the `VrfRoutes` section to the host and stores the rendered text
/// — the same wrapper shape as [`GatewayPlane`](crate::gateway::GatewayPlane),
/// for one section.
pub struct RoutePlane<D, H = RealHost> {
    inner: D,
    host: H,
}

impl<D> RoutePlane<D, RealHost> {
    /// Wraps `inner`; host commands run on the real machine.
    pub fn new(inner: D) -> Self {
        Self {
            inner,
            host: RealHost,
        }
    }
}

#[cfg(test)]
impl<D: DataPlane, H: Host> RoutePlane<D, H> {
    /// Wraps `inner` with a specific host, so tests can fake `ip`.
    pub fn with_host(inner: D, host: H) -> Self {
        Self { inner, host }
    }

    /// The wrapped host, so tests can assert the commands that ran.
    pub fn host(&self) -> &H {
        &self.host
    }
}

impl<D: DataPlane, H: Host> DataPlane for RoutePlane<D, H> {
    /// The stored text, but `None` while a default route the agent installed
    /// still sits in any stored route's VRF table: the machine is not in the
    /// state the section asks for — the agent installs no defaults now — so
    /// the cycle applies again and removes it. A BGP route does not count: it
    /// is not the agent's to remove (#486).
    fn current(
        &self,
        section: ConfigSection,
        config: &DesiredHostConfig,
    ) -> Result<Option<String>, DataPlaneError> {
        let stored = self.inner.current(section, config)?;
        if section != ConfigSection::VrfRoutes {
            return Ok(stored);
        }
        let Some(text) = stored else {
            return Ok(None);
        };
        for route in parse(&text)? {
            if self.agent_owned_default(&route).is_some() {
                return Ok(None);
            }
        }
        Ok(Some(text))
    }

    fn apply(
        &self,
        section: ConfigSection,
        rendered: &str,
        config: &DesiredHostConfig,
    ) -> Result<(), DataPlaneError> {
        if section == ConfigSection::VrfRoutes {
            // The batch is built from what is live, not from what the config
            // wants: the wanted routes install nothing (#486), and the
            // previous routes only say which tables to look in.
            let previous = match self.inner.current(section, config)? {
                Some(text) => parse(&text)?,
                None => Vec::new(),
            };
            let batch = self.stale_agent_defaults(&previous);
            if !batch.is_empty() {
                run_ok(
                    &self.host,
                    "ip",
                    &["-force", "-batch", "-"],
                    Some(batch.as_bytes()),
                )?;
            }
        }
        self.inner.apply(section, rendered, config)
    }
}

impl<D: DataPlane, H: Host> RoutePlane<D, H> {
    /// The `ip -batch` lines removing the agent-owned default routes still
    /// live in the previous routes' VRF tables (#486's migration): one line
    /// per table, built from the live route's own tokens, sorted by `vrf_id`,
    /// so the same state always renders the same batch. A table whose check
    /// cannot run contributes nothing: a table the kernel no longer knows has
    /// no route left to delete, and if `ip` itself is broken the apply reports
    /// it on the next cycle.
    fn stale_agent_defaults(&self, previous: &[VrfEgressRoute]) -> String {
        let mut out = String::new();
        let mut sorted: Vec<&VrfEgressRoute> = previous.iter().collect();
        sorted.sort_by_key(|route| route.vrf_id);
        let mut seen = std::collections::BTreeSet::new();
        for route in sorted {
            if !seen.insert(route.vrf_id) {
                continue;
            }
            if let Some(del) = self
                .agent_owned_default(route)
                .as_deref()
                .and_then(|line| del_from_line(line, route.vrf_id))
            {
                out.push_str(&del);
            }
        }
        out
    }

    /// The agent-owned default line in `route`'s VRF table, if any:
    /// `ip route show table <vrf_id> default` printing a line
    /// [`is_agent_owned`] accepts. A check that cannot run — the command
    /// failed, or the kernel no longer knows the table (it exits 2 with
    /// "FIB table does not exist" once the VRF is gone) — means there is
    /// nothing for the agent to remove: the VRF's routes went with it.
    fn agent_owned_default(&self, route: &VrfEgressRoute) -> Option<String> {
        let table = route.vrf_id.to_string();
        match run_ok(
            &self.host,
            "ip",
            &["route", "show", "table", table.as_str(), "default"],
            None,
        ) {
            Ok(out) => out
                .stdout
                .lines()
                .find(|line| is_agent_owned(line))
                .map(str::to_owned),
            Err(error) => {
                warn!(vrf_id = route.vrf_id, %error, "cannot show the VRF table's default route");
                None
            }
        }
    }
}

/// Parses a stored or rendered `vrf_routes` section.
/// [`DataPlaneError::Render`] is the only variant that carries a
/// `serde_json::Error`; here it means the section text could not be read back
/// into routes.
fn parse(text: &str) -> Result<Vec<VrfEgressRoute>, DataPlaneError> {
    serde_json::from_str(text).map_err(|source| DataPlaneError::Render {
        section: "vrf_routes",
        source,
    })
}
