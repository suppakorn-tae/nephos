//! VRF egress routes (NET-04, NET-13): the `ip -batch` lines that make a
//! host's VRF default routes exactly what the config wants, and the data
//! plane that runs them on the host.

use std::net::IpAddr;

use nephos_proto::{ConfigSection, VrfEgressRoute};
use tracing::warn;

use crate::dataplane::{DataPlane, DataPlaneError};
use crate::host::{Host, RealHost, run_ok};

/// The `ip -batch` lines that make the routes exactly `wanted`, given
/// `previous` (the last applied list).
///
/// Each wanted route becomes one `route replace` line in the form
/// `docs/egress-reference.md` proves for a VRF's default route: `table
/// <vrf_id>` — the numeric routing table the config carries — `via
/// <default_via>`, `dev <egress_interface>`, `src <source_address>` and `mtu
/// <mtu>` (the VXLAN-adjusted MTU, NET-04). Each previous route whose
/// `vrf_id` is no longer wanted becomes a matching `route del default` line.
///
/// Deletions come first, then replacements, both sorted by `vrf_id`, so the
/// same two lists always render the same batch. The batch runs under `ip
/// -force -batch -`, which continues past a line the kernel rejects — but
/// its exit status still counts the failure, so [`RoutePlane`] checks a
/// removed route is still there before the batch asks for its `del`.
pub fn route_batch(previous: &[VrfEgressRoute], wanted: &[VrfEgressRoute]) -> String {
    let mut out = String::new();
    let mut removed: Vec<&VrfEgressRoute> = previous
        .iter()
        .filter(|route| !wanted.iter().any(|w| w.vrf_id == route.vrf_id))
        .collect();
    removed.sort_by_key(|route| route.vrf_id);
    for route in removed {
        out.push_str(&format!("route del default table {}\n", route.vrf_id));
    }
    let mut kept: Vec<&VrfEgressRoute> = wanted.iter().collect();
    kept.sort_by_key(|route| route.vrf_id);
    for route in kept {
        out.push_str(&format!(
            "route replace default via {} dev {} src {} mtu {} table {}\n",
            route.default_via,
            route.egress_interface,
            route.source_address,
            route.mtu,
            route.vrf_id
        ));
    }
    out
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
    fn current(&self, section: ConfigSection) -> Result<Option<String>, DataPlaneError> {
        let stored = self.inner.current(section)?;
        if section != ConfigSection::VrfRoutes {
            return Ok(stored);
        }
        let Some(text) = stored else {
            return Ok(None);
        };
        for route in parse(&text)? {
            if !self.default_in_place(&route) {
                return Ok(None);
            }
        }
        Ok(Some(text))
    }

    fn apply(&self, section: ConfigSection, rendered: &str) -> Result<(), DataPlaneError> {
        if section == ConfigSection::VrfRoutes {
            let wanted = parse(rendered)?;
            let previous = match self.inner.current(section)? {
                Some(text) => parse(&text)?,
                None => Vec::new(),
            };
            let batch = route_batch(&self.still_present(&previous, &wanted), &wanted);
            run_ok(
                &self.host,
                "ip",
                &["-force", "-batch", "-"],
                Some(batch.as_bytes()),
            )?;
        }
        self.inner.apply(section, rendered)
    }
}

impl<D: DataPlane, H: Host> RoutePlane<D, H> {
    /// The previous routes that still need a `route del`: those whose VRF
    /// table still holds the route the last apply installed.
    ///
    /// `ip -force -batch` continues past a line the kernel rejects, but its
    /// exit status stays non-zero, and a `route del` of an already-gone route
    /// is rejected (the kernel answers `ESRCH`). Checking the table first
    /// keeps the batch to commands that should succeed — without it, every
    /// VPC deletion would fail the apply forever, because PVE deletes the
    /// VRF (and with it the table's routes) before the next config lands. A
    /// route that disappears between this check and the batch costs one
    /// failed cycle and converges on the next. A check that cannot run drops
    /// the del: a table the kernel no longer knows has no route left to
    /// delete, and if `ip` itself is broken the replaces fail and the apply
    /// reports it.
    fn still_present(
        &self,
        previous: &[VrfEgressRoute],
        wanted: &[VrfEgressRoute],
    ) -> Vec<VrfEgressRoute> {
        previous
            .iter()
            .filter(|route| wanted.iter().all(|w| w.vrf_id != route.vrf_id))
            .filter(|route| self.default_in_place(route))
            .cloned()
            .collect()
    }

    /// Whether the host still shows the wanted default route for `route`:
    /// `ip route show table <vrf_id> default` printing a `default` line via
    /// `route.default_via`. A route that cannot be checked — the command
    /// failed, or the kernel no longer knows the table (it exits 2 with
    /// "FIB table does not exist" once the VRF is gone) — counts as not in
    /// place, like a gateway that cannot be inspected: the cycle applies
    /// again, and the apply reports the real error if `ip` itself is broken.
    fn default_in_place(&self, route: &VrfEgressRoute) -> bool {
        self.show_default(route).is_some_and(|stdout| {
            stdout
                .lines()
                .any(|line| shows_via(line, route.default_via))
        })
    }

    /// `ip route show table <vrf_id> default`, or `None` when the command
    /// could not run or the kernel no longer knows the table.
    fn show_default(&self, route: &VrfEgressRoute) -> Option<String> {
        let table = route.vrf_id.to_string();
        match run_ok(
            &self.host,
            "ip",
            &["route", "show", "table", table.as_str(), "default"],
            None,
        ) {
            Ok(out) => Some(out.stdout),
            Err(error) => {
                warn!(vrf_id = route.vrf_id, %error, "cannot show the VRF table's default route");
                None
            }
        }
    }
}

/// Whether one line of `ip route show` output is a `default` route via `via`:
/// the line starts with `default` and the token after `via` is exactly `via`
/// (a substring match would let `via 10.0.0.1` match `10.0.0.10`).
fn shows_via(line: &str, via: IpAddr) -> bool {
    let via = via.to_string();
    let words: Vec<&str> = line.split_whitespace().collect();
    words.first() == Some(&"default")
        && words
            .windows(2)
            .any(|pair| pair[0] == "via" && pair[1] == via.as_str())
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
