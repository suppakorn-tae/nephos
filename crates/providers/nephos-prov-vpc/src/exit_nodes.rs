//! The exit nodes of a VPC's EVPN zone, derived from Nephos's host inventory
//! (NET-04, NET-12, #1022).

use std::time::Duration;

use pve_client::Zone;
use sqlx::PgPool;

/// How long an agent heartbeat counts as healthy; the same bound gateway
/// placement uses.
const HEALTHY_WITHIN: Duration = nephos_store::gateways::HEALTHY_WITHIN;

/// One registered host as the exit-node choice sees it.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub(crate) struct HostRow {
    /// The Proxmox node name (`hosts.pve_node`), what a zone's exit-node list holds.
    pub pve_node: String,
    /// `hosts.exit_priority`; `None` = not marked as an exit node.
    pub exit_priority: Option<i16>,
    /// Enrolled and heard from within [`HEALTHY_WITHIN`].
    pub healthy: bool,
}

/// The exit nodes a zone gets: the sorted node names and the primary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExitNodes {
    /// Proxmox node names, sorted by name.
    pub nodes: Vec<String>,
    /// The preferred exit node; always one of `nodes` when set.
    pub primary: Option<String>,
}

impl ExitNodes {
    /// Picks the exit nodes from the registered hosts, or `None` when no host
    /// qualifies (the caller waits instead of creating a zone without egress).
    ///
    /// - When at least one host is marked as an exit node (`exit_priority`
    ///   set, healthy or not), the exit nodes are the healthy marked hosts.
    /// - When no host is marked at all (a single-node lab has none), every healthy host is an exit node.
    ///
    /// The primary is the host with the lowest `exit_priority` (the VRRP
    /// master at steady state, `255 - exit_priority`); ties and unmarked hosts
    /// fall back to the node name, so the choice is the same on every call.
    pub(crate) fn derive(hosts: &[HostRow]) -> Option<Self> {
        Self::pick(candidates(hosts).filter(|h| h.healthy).collect())
    }

    /// The exit nodes a zone that already exists should have after the hosts
    /// changed, or `None` when it should be left alone: no candidate host is
    /// healthy (never shrink to nothing, never act on a blind inventory).
    ///
    /// The candidates are those of [`Self::derive`]. A healthy candidate is an
    /// exit node, and so is a candidate the zone already has even when its
    /// agent is silent right now: a missed heartbeat must not tear an exit
    /// node out of a live zone (every change is an SDN apply and a network
    /// reload on the hosts). A node leaves only when its host is removed or no
    /// longer marked. The primary follows `exit_priority` as in `derive`.
    pub(crate) fn update_for(hosts: &[HostRow], zone: &Zone) -> Option<Self> {
        if !candidates(hosts).any(|h| h.healthy) {
            return None;
        }
        Self::pick(
            candidates(hosts)
                .filter(|h| h.healthy || zone.exit_nodes.contains(&h.pve_node))
                .collect(),
        )
    }

    /// Whether the zone's list or primary differs from these exit nodes
    /// (the order of the list does not matter).
    pub(crate) fn differs_from(&self, zone: &Zone) -> bool {
        let mut have = zone.exit_nodes.clone();
        have.sort();
        have.dedup();
        have != self.nodes || zone.exit_node_primary != self.primary
    }

    fn pick(mut chosen: Vec<&HostRow>) -> Option<Self> {
        chosen.sort_by(|a, b| (a.exit_priority, &a.pve_node).cmp(&(b.exit_priority, &b.pve_node)));
        chosen.dedup_by(|a, b| a.pve_node == b.pve_node);
        let primary = chosen.first().map(|h| h.pve_node.clone())?;
        let mut nodes: Vec<String> = chosen.iter().map(|h| h.pve_node.clone()).collect();
        nodes.sort();
        Some(Self {
            nodes,
            primary: Some(primary),
        })
    }

    /// The exit nodes an existing zone already has: it is adopted as it is.
    pub(crate) fn observed(zone: &Zone) -> Self {
        Self {
            nodes: zone.exit_nodes.clone(),
            primary: zone
                .exit_node_primary
                .clone()
                .filter(|p| zone.exit_nodes.contains(p)),
        }
    }
}

/// The hosts that may be exit nodes: the marked ones (`exit_priority` set,
/// healthy or not), or every host when none is marked.
fn candidates(hosts: &[HostRow]) -> impl Iterator<Item = &HostRow> {
    let any_marked = hosts.iter().any(|h| h.exit_priority.is_some());
    hosts
        .iter()
        .filter(move |h| !any_marked || h.exit_priority.is_some())
}

/// Reads the host inventory and derives the exit nodes from it.
pub(crate) async fn load(pool: &PgPool) -> Result<Option<ExitNodes>, sqlx::Error> {
    Ok(ExitNodes::derive(&hosts(pool).await?))
}

/// Reads the registered hosts with their health.
pub(crate) async fn hosts(pool: &PgPool) -> Result<Vec<HostRow>, sqlx::Error> {
    sqlx::query_as(
        "select pve_node, exit_priority,
                coalesce(agent_cert_fingerprint is not null
                         and agent_seen_at > statement_timestamp() - make_interval(secs => $1),
                         false) as healthy
         from hosts order by pve_node",
    )
    .bind(HEALTHY_WITHIN.as_secs_f64())
    .fetch_all(pool)
    .await
}
