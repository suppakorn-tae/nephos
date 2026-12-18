//! Exit nodes come from the host inventory, never from fixed names (#1022).

use super::*;
use crate::exit_nodes::{ExitNodes, HostRow};
use nephos_core::provider::Outcome;

fn host(pve_node: &str, exit_priority: Option<i16>, healthy: bool) -> HostRow {
    HostRow {
        pve_node: pve_node.to_owned(),
        exit_priority,
        healthy,
    }
}

fn names(exit: &ExitNodes) -> Vec<&str> {
    exit.nodes.iter().map(String::as_str).collect()
}

#[test]
fn marked_healthy_hosts_are_the_exit_nodes_sorted() {
    let exit = ExitNodes::derive(&[
        host("pve-b", Some(150), true),
        host("pve-a", Some(100), true),
        host("pve-c", None, true),
    ])
    .unwrap();
    assert_eq!(names(&exit), ["pve-a", "pve-b"]);
    assert_eq!(exit.primary.as_deref(), Some("pve-a"));
}

#[test]
fn the_lowest_exit_priority_is_the_primary_and_the_list_stays_sorted() {
    let exit = ExitNodes::derive(&[
        host("node-1", Some(200), true),
        host("node-2", Some(100), true),
    ])
    .unwrap();
    assert_eq!(names(&exit), ["node-1", "node-2"]);
    assert_eq!(exit.primary.as_deref(), Some("node-2"));
}

#[test]
fn equal_priorities_break_the_tie_by_name_in_any_input_order() {
    let a = [host("n2", Some(1), true), host("n1", Some(1), true)];
    let b = [host("n1", Some(1), true), host("n2", Some(1), true)];
    assert_eq!(ExitNodes::derive(&a), ExitNodes::derive(&b));
    assert_eq!(
        ExitNodes::derive(&a).unwrap().primary.as_deref(),
        Some("n1")
    );
}

#[test]
fn an_unhealthy_marked_host_is_left_out_and_does_not_open_the_fallback() {
    let exit = ExitNodes::derive(&[
        host("node-1", Some(100), true),
        host("node-2", Some(150), false),
        host("node-3", None, true),
    ])
    .unwrap();
    assert_eq!(names(&exit), ["node-1"]);
    // Every marked host is down: wait, do not pick the unmarked one.
    assert_eq!(
        ExitNodes::derive(&[host("node-1", Some(100), false), host("node-3", None, true)]),
        None
    );
}

#[test]
fn with_no_marked_host_every_healthy_host_is_an_exit_node() {
    let exit = ExitNodes::derive(&[
        host("pve-contract", None, true),
        host("pve-down", None, false),
    ])
    .unwrap();
    assert_eq!(names(&exit), ["pve-contract"]);
    assert_eq!(exit.primary.as_deref(), Some("pve-contract"));
}

#[test]
fn no_hosts_or_no_healthy_host_gives_nothing() {
    assert_eq!(ExitNodes::derive(&[]), None);
    assert_eq!(ExitNodes::derive(&[host("pve-a", None, false)]), None);
}

#[test]
fn a_node_one_node_two_cluster_keeps_the_old_zone() {
    let exit = ExitNodes::derive(&[
        host("node-2", Some(155), true),
        host("node-1", Some(105), true),
    ])
    .unwrap();
    let spec = crate::sdn::zone_spec("evpn-controller-1", "nxabc123".to_owned(), 1000, exit);
    assert_eq!(spec.controller, "evpn-controller-1");
    assert_eq!(spec.exit_nodes, ["node-1", "node-2"]);
    assert_eq!(spec.exit_node_primary.as_deref(), Some("node-1"));
}

#[test]
fn the_drift_baseline_has_the_configured_controller_and_no_fixed_exit_nodes() {
    let spec = drift_zone_spec("evpn1".to_owned())("nxabc123".to_owned(), 1000);
    assert_eq!(spec.controller, "evpn1");
    assert!(spec.exit_nodes.is_empty() && spec.exit_node_primary.is_none());
}

/// A VPC whose zone ID and VNI are allocated (rows written), ready for the create step.
async fn allocated(pool: &PgPool) -> Resource<VpcSpec, VpcStatus> {
    let mut r = resource();
    insert_vpc_rows(pool, &r, "nxnew001", 1000).await.unwrap();
    r.status.sdn_zone = Some("nxnew001".to_owned());
    r.status.vrf_vni = Some(1000);
    r
}

/// Runs the create steps until the zone is staged or the provider stops.
async fn run_to_zone(ctx: &VpcCtx, r: &mut Resource<VpcSpec, VpcStatus>) -> Outcome {
    for _ in 0..4 {
        match VpcProvider.reconcile(ctx, r).await {
            Outcome::Progress(step) if step.name == "create-zone" => {
                return Outcome::Progress(step);
            }
            Outcome::Progress(_) => {}
            other => return other,
        }
    }
    panic!("the zone was not staged");
}

#[tokio::test]
async fn the_zone_is_created_with_exit_nodes_from_the_hosts_and_the_configured_controller() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    insert_host(&pool, "pve-b", Some(150), true).await;
    insert_host(&pool, "pve-a", Some(100), true).await;
    insert_host(&pool, "pve-unmarked", None, true).await;
    let sdn = FakeSdn::new();
    let mut ctx = make_ctx(Box::new(sdn.clone()));
    ctx.pool = Some(pool.clone());
    ctx.evpn_controller = "evpn1".to_owned();
    let mut r = allocated(&pool).await;

    let outcome = run_to_zone(&ctx, &mut r).await;
    assert!(matches!(outcome, Outcome::Progress(_)), "{outcome:?}");

    let zones = sdn.list_zones().await.unwrap();
    assert_eq!(zones.len(), 1);
    assert_eq!(zones[0].exit_nodes, ["pve-a", "pve-b"]);
    assert_eq!(zones[0].exit_node_primary.as_deref(), Some("pve-a"));
    assert_eq!(zones[0].controller.as_deref(), Some("evpn1"));
}

#[tokio::test]
async fn a_single_unmarked_host_is_the_exit_node() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    insert_host(&pool, "pve-contract", None, true).await;
    let sdn = FakeSdn::new();
    let mut ctx = make_ctx(Box::new(sdn.clone()));
    ctx.pool = Some(pool.clone());
    let mut r = allocated(&pool).await;

    run_to_zone(&ctx, &mut r).await;
    let zones = sdn.list_zones().await.unwrap();
    assert_eq!(zones[0].exit_nodes, ["pve-contract"]);
    assert_eq!(zones[0].exit_node_primary.as_deref(), Some("pve-contract"));
    assert_eq!(zones[0].controller.as_deref(), Some("evpn-controller-1"));
}

#[tokio::test]
async fn no_hosts_waits_with_a_reason_and_creates_no_zone() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    insert_host(&pool, "pve-down", Some(100), false).await;
    let sdn = FakeSdn::new();
    let mut ctx = make_ctx(Box::new(sdn.clone()));
    ctx.pool = Some(pool.clone());
    let mut r = allocated(&pool).await;

    for _ in 0..2 {
        // Retrying changes nothing: still a Wait, still no zone (ARC-03).
        let outcome = run_to_zone(&ctx, &mut r).await;
        let Outcome::Wait(reason, _) = outcome else {
            panic!("expected Wait, got {outcome:?}");
        };
        assert!(
            reason.as_str().contains("no healthy exit node"),
            "{reason:?}"
        );
        assert!(sdn.list_zones().await.unwrap().is_empty());
    }

    // The host's agent comes up: the same resource now gets its zone.
    sqlx::query(
        "update hosts set agent_cert_fingerprint = 'fp', agent_seen_at = statement_timestamp()",
    )
    .execute(&pool)
    .await
    .unwrap();
    let outcome = run_to_zone(&ctx, &mut r).await;
    assert!(matches!(outcome, Outcome::Progress(_)), "{outcome:?}");
    assert_eq!(sdn.list_zones().await.unwrap()[0].exit_nodes, ["pve-down"]);
}

#[tokio::test]
async fn an_existing_zone_is_adopted_even_when_no_host_is_healthy() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    let sdn = FakeSdn::new().with_zone("nxadopt", Some(1000));
    let mut ctx = make_ctx(Box::new(sdn.clone()));
    ctx.pool = Some(pool.clone());
    let mut r = resource();
    insert_vpc_rows(&pool, &r, "nxadopt", 1000).await.unwrap();
    r.status.sdn_zone = Some("nxadopt".to_owned());
    r.status.vrf_vni = Some(1000);

    let outcome = VpcProvider.reconcile(&ctx, &mut r).await;
    assert!(
        matches!(&outcome, Outcome::Wait(reason, _) if reason.as_str() == "sdn apply"),
        "{outcome:?}"
    );
    assert!(sdn.created.lock().unwrap().is_empty());
}

#[test]
fn no_node_name_is_hardcoded_in_the_provider_sources() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "rs") {
            let text = std::fs::read_to_string(&path).unwrap();
            // Only the part above the test modules is product code.
            let text = text.split("#[cfg(test)]").next().unwrap();
            for name in ["node-1", "node-2"] {
                assert!(!text.contains(name), "{name} is hardcoded in {path:?}");
            }
        }
    }
}
