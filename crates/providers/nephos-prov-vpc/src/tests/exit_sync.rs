//! A ready VPC's zone follows the host inventory: hosts added, removed or
//! re-prioritised change the exit nodes in place, once (#1025).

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

fn zone_with(nodes: &[&str], primary: Option<&str>) -> Zone {
    let mut zone = FakeSdn::new()
        .with_zone("nxabc123", Some(1000))
        .with_exit_nodes("nxabc123", nodes, primary)
        .zone("nxabc123")
        .expect("the zone");
    zone.controller = Some("evpn-controller-1".to_owned());
    zone
}

fn update(hosts: &[HostRow], zone: &Zone) -> Option<(Vec<String>, Option<String>)> {
    ExitNodes::update_for(hosts, zone)
        .filter(|e| e.differs_from(zone))
        .map(|e| (e.nodes, e.primary))
}

fn nodes(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

#[test]
fn a_node_one_node_two_zone_is_left_alone_while_both_hosts_are_healthy() {
    let zone = zone_with(&["node-1", "node-2"], Some("node-1"));
    let hosts = [host("node-2", None, true), host("node-1", None, true)];
    assert_eq!(update(&hosts, &zone), None);
    // the same with both marked, the way the lab is set up
    let hosts = [
        host("node-2", Some(155), true),
        host("node-1", Some(105), true),
    ];
    assert_eq!(update(&hosts, &zone), None);
}

#[test]
fn an_added_healthy_host_joins_the_exit_nodes() {
    let zone = zone_with(&["node-1", "node-2"], Some("node-1"));
    let hosts = [
        host("node-1", None, true),
        host("node-2", None, true),
        host("node-3", None, true),
    ];
    assert_eq!(
        update(&hosts, &zone),
        Some((
            nodes(&["node-1", "node-2", "node-3"]),
            Some("node-1".into())
        ))
    );
}

#[test]
fn a_host_that_is_not_healthy_yet_is_not_added() {
    let zone = zone_with(&["node-1"], Some("node-1"));
    let hosts = [host("node-1", None, true), host("node-2", None, false)];
    assert_eq!(update(&hosts, &zone), None);
}

#[test]
fn a_silent_member_stays_but_a_removed_host_leaves() {
    let zone = zone_with(&["node-1", "node-2"], Some("node-1"));
    // node-2 missed its heartbeats: the zone keeps it
    let hosts = [host("node-1", None, true), host("node-2", None, false)];
    assert_eq!(update(&hosts, &zone), None);
    // node-2 is gone from the inventory: it leaves, the primary stays
    let hosts = [host("node-1", None, true)];
    assert_eq!(
        update(&hosts, &zone),
        Some((nodes(&["node-1"]), Some("node-1".into())))
    );
}

#[test]
fn the_zone_is_left_alone_when_no_candidate_is_healthy() {
    let zone = zone_with(&["node-1", "node-2"], Some("node-1"));
    assert_eq!(update(&[], &zone), None);
    let hosts = [host("node-1", None, false), host("node-2", None, false)];
    assert_eq!(update(&hosts, &zone), None);
    // the only healthy host is not marked while a marked one is down
    let hosts = [host("node-1", Some(100), false), host("node-2", None, true)];
    assert_eq!(update(&hosts, &zone), None);
}

#[test]
fn the_primary_follows_the_lowest_exit_priority() {
    let zone = zone_with(&["node-1", "node-2"], Some("node-1"));
    let hosts = [
        host("node-1", Some(100), true),
        host("node-2", Some(10), true),
    ];
    assert_eq!(
        update(&hosts, &zone),
        Some((nodes(&["node-1", "node-2"]), Some("node-2".into())))
    );
    // marking one host takes the unmarked one out of the exit nodes
    let hosts = [host("node-1", None, true), host("node-2", Some(10), true)];
    assert_eq!(
        update(&hosts, &zone),
        Some((nodes(&["node-2"]), Some("node-2".into())))
    );
}

#[test]
fn the_order_of_the_zone_list_does_not_matter() {
    let zone = zone_with(&["node-2", "node-1"], Some("node-1"));
    let hosts = [host("node-1", None, true), host("node-2", None, true)];
    assert_eq!(update(&hosts, &zone), None);
}

/// A ready VPC with its gateway recorded and its rows in place, whose zone
/// the fake holds with the given exit nodes.
async fn ready_vpc(pool: &PgPool, sdn: &FakeSdn) -> (VpcCtx, Resource<VpcSpec, VpcStatus>) {
    let mut r = resource();
    r.status.sdn_zone = Some("nxabc123".to_owned());
    r.status.vrf_vni = Some(1000);
    r.status.ready = true;
    r.status.gateway_id = Some(uuid::Uuid::now_v7());
    insert_vpc_rows(pool, &r, "nxabc123", 1000)
        .await
        .expect("insert the VPC rows");
    let mut ctx = make_ctx(Box::new(sdn.clone()));
    ctx.pool = Some(pool.clone());
    (ctx, r)
}

fn fake_with_old_zone() -> FakeSdn {
    FakeSdn::new()
        .with_zone("nxabc123", Some(1000))
        .with_exit_nodes("nxabc123", &["node-1", "node-2"], Some("node-1"))
}

fn waits_for_apply(outcome: &Outcome) -> bool {
    matches!(outcome, Outcome::Wait(reason, _) if reason.as_str().starts_with("sdn apply"))
}

#[tokio::test]
async fn adding_a_host_updates_the_exit_nodes_of_an_existing_zone_once() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    insert_host(&pool, "node-1", Some(105), true).await;
    insert_host(&pool, "node-2", Some(155), true).await;
    let sdn = fake_with_old_zone();
    let (ctx, mut r) = ready_vpc(&pool, &sdn).await;

    // the hosts match the zone: nothing to change, the VPC settles
    let outcome = VpcProvider.reconcile(&ctx, &mut r).await;
    assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
    assert!(sdn.updates().is_empty());
    assert_eq!(r.status.apply_ticket, None);

    // a third host is enrolled and healthy
    insert_host(&pool, "node-3", Some(205), true).await;
    let outcome = VpcProvider.reconcile(&ctx, &mut r).await;
    assert!(waits_for_apply(&outcome), "{outcome:?}");
    let updates = sdn.updates();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].id, "nxabc123");
    assert_eq!(updates[0].exit_nodes, ["node-1", "node-2", "node-3"]);
    assert_eq!(updates[0].exit_node_primary.as_deref(), Some("node-1"));
    assert_eq!(updates[0].vrf_vxlan, 1000);
    let ticket = r.status.apply_ticket.expect("an apply ticket is taken");

    // until the applier has run, the VPC waits and sends and asks for nothing more
    for _ in 0..2 {
        let outcome = VpcProvider.reconcile(&ctx, &mut r).await;
        assert!(waits_for_apply(&outcome), "{outcome:?}");
        assert_eq!(sdn.updates().len(), 1);
        assert_eq!(r.status.apply_ticket, Some(ticket));
    }

    // applied: the VPC settles again and a repeat changes nothing (ARC-03)
    sqlx::query("UPDATE sdn_apply SET applied_seq = $1 WHERE id = 1")
        .bind(ticket)
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..2 {
        let outcome = VpcProvider.reconcile(&ctx, &mut r).await;
        assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
        assert_eq!(sdn.updates().len(), 1);
        assert_eq!(r.status.apply_ticket, Some(ticket));
    }
}

#[tokio::test]
async fn setting_an_exit_priority_moves_the_primary() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    insert_host(&pool, "node-1", Some(105), true).await;
    insert_host(&pool, "node-2", Some(155), true).await;
    let sdn = fake_with_old_zone();
    let (ctx, mut r) = ready_vpc(&pool, &sdn).await;

    sqlx::query("update hosts set exit_priority = 50 where pve_node = 'node-2'")
        .execute(&pool)
        .await
        .unwrap();
    let outcome = VpcProvider.reconcile(&ctx, &mut r).await;
    assert!(waits_for_apply(&outcome), "{outcome:?}");
    let zone = sdn.zone("nxabc123").unwrap();
    assert_eq!(zone.exit_nodes, ["node-1", "node-2"]);
    assert_eq!(zone.exit_node_primary.as_deref(), Some("node-2"));

    // clearing the mark of the host that was marked before: back to the name order
    sqlx::query("update hosts set exit_priority = null")
        .execute(&pool)
        .await
        .unwrap();
    let ticket = r.status.apply_ticket.unwrap();
    sqlx::query("UPDATE sdn_apply SET applied_seq = $1 WHERE id = 1")
        .bind(ticket)
        .execute(&pool)
        .await
        .unwrap();
    let outcome = VpcProvider.reconcile(&ctx, &mut r).await;
    assert!(waits_for_apply(&outcome), "{outcome:?}");
    let zone = sdn.zone("nxabc123").unwrap();
    assert_eq!(zone.exit_node_primary.as_deref(), Some("node-1"));
}

#[tokio::test]
async fn a_ready_zone_is_not_touched_without_a_healthy_exit_host() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    insert_host(&pool, "node-1", None, false).await;
    insert_host(&pool, "node-9", None, false).await;
    let sdn = fake_with_old_zone();
    let (ctx, mut r) = ready_vpc(&pool, &sdn).await;

    for _ in 0..2 {
        let outcome = VpcProvider.reconcile(&ctx, &mut r).await;
        assert!(matches!(outcome, Outcome::Done), "{outcome:?}");
    }
    assert!(sdn.updates().is_empty());
    assert_eq!(r.status.apply_ticket, None);
    assert_eq!(
        sdn.zone("nxabc123").unwrap().exit_nodes,
        ["node-1", "node-2"]
    );
}

#[tokio::test]
async fn a_node_without_a_host_is_taken_out_of_the_zone() {
    let Some((_test, pool)) = setup_db().await else {
        return;
    };
    insert_host(&pool, "node-1", None, true).await;
    // the zone has an exit node no host backs any more
    let sdn = FakeSdn::new()
        .with_zone("nxabc123", Some(1000))
        .with_exit_nodes("nxabc123", &["node-1", "node-9"], Some("node-1"));
    let (ctx, mut r) = ready_vpc(&pool, &sdn).await;

    let outcome = VpcProvider.reconcile(&ctx, &mut r).await;
    assert!(waits_for_apply(&outcome), "{outcome:?}");
    assert_eq!(sdn.zone("nxabc123").unwrap().exit_nodes, ["node-1"]);
}
