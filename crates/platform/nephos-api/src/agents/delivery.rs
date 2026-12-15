//! Pulls host-scoped desired snapshots and accepts authenticated agent reports.

use axum::{Json, body::Bytes, extract::State, http::StatusCode};
use nephos_core::ResourceId;
use nephos_proto::{
    ADDON_SNIPPET_MAX_COUNT, ADDON_SNIPPET_TOTAL_BYTES, ADDON_SNIPPETS_VERSION, AddonSnippet,
    AgentReport, ApplyOutcome, DesiredHostConfig, PROTOCOL_VERSION, ProtocolVersion,
    VPC_FIREWALL_VERSION, VrrpState,
};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{AgentError, AgentHost, firewalls, gateways, nat, release};
use crate::AppState;

pub(super) async fn config(
    State(state): State<AppState>,
    AgentHost(host_id, fingerprint): AgentHost,
) -> Result<Json<DesiredHostConfig>, AgentError> {
    let pool = state.db().pool();
    sqlx::query("update hosts set agent_seen_at = now() where id = $1")
        .bind(host_id)
        .execute(pool)
        .await?;
    let mut tx = pool.begin().await?;
    sqlx::query("set transaction isolation level repeatable read read only")
        .execute(&mut *tx)
        .await?;
    let (version, supports_firewall, supports_addons, exit_priority): (
        i64,
        bool,
        bool,
        Option<i16>,
    ) = sqlx::query_as(
        "select config_version, agent_vpc_firewall, agent_addon_snippets, exit_priority
             from hosts where id = $1 and agent_cert_fingerprint = $2",
    )
    .bind(host_id)
    .bind(&fingerprint)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AgentError::Unauthenticated)?;
    let vpc_firewalls = if supports_firewall {
        Some(firewalls::snapshot(&mut tx).await?)
    } else {
        None
    };
    let addon_snippets = if supports_addons {
        addon_snapshot(&mut tx, host_id).await?
    } else {
        Vec::new()
    };
    // The 1:1 NAT sections come from the same snapshot (#734); a row that
    // cannot be published fails the request instead of being dropped.
    let nat_sections = nat::sections(&mut tx, exit_priority).await?;
    tx.commit().await?;

    let config = DesiredHostConfig {
        protocol_version: if supports_addons {
            ADDON_SNIPPETS_VERSION
        } else if supports_firewall {
            VPC_FIREWALL_VERSION
        } else {
            ProtocolVersion::new(1, 0)
        },
        host_id: ResourceId::from_uuid(host_id),
        version: u64::try_from(version).unwrap_or_default(),
        nat_rules: nat_sections.nat_rules,
        vrf_routes: Vec::new(),
        keepalived_instances: nat_sections.keepalived_instances,
        gateways: gateways::gateways_for_host(&state, host_id).await?,
        arp_probes: nat_sections.arp_probes,
        vpc_firewalls,
        addon_snippets,
        agent_release: release::for_host(pool, host_id).await?,
    };
    // A config that does not validate must not reach an agent: it keeps its last
    // good config (#199) and the panel answers `500` instead.
    config
        .validate()
        .map_err(|e| AgentError::Internal(e.to_string()))?;
    Ok(Json(config))
}

pub(super) async fn report(
    State(state): State<AppState>,
    AgentHost(host_id, fingerprint): AgentHost,
    body: Bytes,
) -> Result<StatusCode, AgentError> {
    let report: AgentReport = nephos_proto::decode(&body, PROTOCOL_VERSION)
        .map_err(|rejected| AgentError::BadRequest(rejected.detail))?;
    report
        .check_supported_by(PROTOCOL_VERSION)
        .map_err(|e| AgentError::BadRequest(e.to_string()))?;
    report
        .validate()
        .map_err(|e| AgentError::BadRequest(e.to_string()))?;
    if report.host_id.as_uuid() != host_id {
        return Err(AgentError::WrongHost);
    }
    let agent_version = report.agent_version.trim();
    if agent_version.chars().count() > 64 {
        return Err(AgentError::BadRequest(
            "agent_version is longer than 64 characters".into(),
        ));
    }
    // PostgreSQL text cannot store a NUL character.
    if agent_version.contains('\0') {
        return Err(AgentError::BadRequest(
            "agent_version contains a NUL character".into(),
        ));
    }
    let applied = i64::try_from(report.applied_version)
        .map_err(|_| AgentError::BadRequest("applied_version is out of range".into()))?;
    let vrrp = summarise_vrrp(&report);
    let observed_vrrp = report.outcome != ApplyOutcome::Rejected || vrrp.is_some();
    // Bump the revision when an agent gains support for a section so an
    // earlier report cannot acknowledge the extended snapshot.
    let supports_firewall = !VPC_FIREWALL_VERSION.is_newer_than(report.protocol_version);
    let supports_addons = !ADDON_SNIPPETS_VERSION.is_newer_than(report.protocol_version);
    let updated = sqlx::query(
        "update hosts set applied_version = least($2, config_version), \
         vrrp_state = case when $7 then $3 else vrrp_state end, agent_version = $4, agent_seen_at = now(),
         config_version = config_version + ((not agent_vpc_firewall and $5)
                                          or (not agent_addon_snippets and $8))::int,
         agent_vpc_firewall = $5, agent_addon_snippets = $8
         where id = $1 and agent_cert_fingerprint = $6",
    )
    .bind(host_id)
    .bind(applied)
    .bind(vrrp)
    .bind(agent_version)
    .bind(supports_firewall)
    .bind(fingerprint)
    .bind(observed_vrrp)
    .bind(supports_addons)
    .execute(state.db().pool())
    .await?;
    if updated.rows_affected() == 0 {
        return Err(AgentError::Unauthenticated);
    }
    // A report is a fact, never a publication: the probe results only decide
    // what the next config delivers (#734).
    nat::record_probe_results(state.db().pool(), host_id, &report.arp_probes).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Deliver the oldest pending requests first, staying within both wire bounds.
async fn addon_snapshot(
    conn: &mut PgConnection,
    host_id: Uuid,
) -> Result<Vec<AddonSnippet>, AgentError> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "select volid, content, checksum from vm_addon_snippets
         where host_id = $1 order by vm_id limit $2",
    )
    .bind(host_id)
    .bind(ADDON_SNIPPET_MAX_COUNT as i64)
    .fetch_all(conn)
    .await?;

    let mut remaining = ADDON_SNIPPET_TOTAL_BYTES;
    let mut snippets = Vec::new();
    for (volid, content, checksum) in rows {
        let Some(left) = remaining.checked_sub(content.len()) else {
            break;
        };
        remaining = left;
        snippets.push(AddonSnippet {
            volid,
            content,
            checksum,
        });
    }
    Ok(snippets)
}

/// A master wins, then fault, then backup.
fn summarise_vrrp(report: &AgentReport) -> Option<&'static str> {
    let has = |wanted: VrrpState| report.keepalived.iter().any(|k| k.state == wanted);
    if has(VrrpState::Master) {
        Some("MASTER")
    } else if has(VrrpState::Fault) {
        Some("FAULT")
    } else {
        has(VrrpState::Backup).then_some("BACKUP")
    }
}
