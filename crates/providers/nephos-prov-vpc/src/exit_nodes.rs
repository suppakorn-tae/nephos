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
    /// - When no host is marked at all (nothing can set the mark yet, and a
    ///   single-node lab has none), every healthy host is an exit node.
    ///
    /// The primary is the host with the lowest `exit_priority` (the VRRP
    /// master at steady state, `255 - exit_priority`); ties and unmarked hosts
    /// fall back to the node name, so the choice is the same on every call.
    pub(crate) fn derive(hosts: &[HostRow]) -> Option<Self> {
        let any_marked = hosts.iter().any(|h| h.exit_priority.is_some());
        let mut chosen: Vec<&HostRow> = hosts
            .iter()
            .filter(|h| h.healthy && (!any_marked || h.exit_priority.is_some()))
            .collect();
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

/// Reads the host inventory and derives the exit nodes from it.
pub(crate) async fn load(pool: &PgPool) -> Result<Option<ExitNodes>, sqlx::Error> {
    let hosts: Vec<HostRow> = sqlx::query_as(
        "select pve_node, exit_priority,
                coalesce(agent_cert_fingerprint is not null
                         and agent_seen_at > statement_timestamp() - make_interval(secs => $1),
                         false) as healthy
         from hosts order by pve_node",
    )
    .bind(HEALTHY_WITHIN.as_secs_f64())
    .fetch_all(pool)
    .await?;
    Ok(ExitNodes::derive(&hosts))
}
