//! A zone's exit nodes and primary change in place on a nested Proxmox
//! (#1025): staged by `update_zone`, live after the apply, and repeating the
//! call changes nothing.

use pve_client::{PveClient, ZoneSpec, ZoneUpdate};

use super::{WAIT, client, env};

async fn apply(c: &PveClient) {
    let upid = c.apply_sdn().await.unwrap();
    c.wait_task(&upid, WAIT).await.unwrap();
}

async fn exit_of(c: &PveClient, id: &str) -> (Vec<String>, Option<String>) {
    let zone = c
        .list_running_zones()
        .await
        .unwrap()
        .into_iter()
        .find(|z| z.id == id)
        .expect("the zone is applied");
    (zone.exit_nodes, zone.exit_node_primary)
}

pub async fn run() {
    let c = client();
    let node = env("PVE_CONTRACT_NODE");
    let mut zone = ZoneSpec {
        id: "nxctzup".into(),
        controller: env("PVE_CONTRACT_SDN_CONTROLLER"),
        vrf_vxlan: 4_900_011,
        exit_nodes: vec![],
        exit_node_primary: None,
        nodes: vec![],
    };
    // start clean, so a previous failed run does not matter
    c.delete_zone(&zone.id).await.unwrap();
    apply(&c).await;

    assert!(c.ensure_zone(&zone).await.unwrap());
    apply(&c).await;
    // a zone that does not exist is reported, never created
    let mut absent = zone.clone();
    absent.id = "nxctnone".into();
    absent.exit_nodes = vec![node.clone()];
    assert_eq!(c.update_zone(&absent).await.unwrap(), ZoneUpdate::Missing);

    zone.exit_nodes = vec![node.clone()];
    zone.exit_node_primary = Some(node.clone());
    assert_eq!(c.update_zone(&zone).await.unwrap(), ZoneUpdate::Changed);
    assert_eq!(c.update_zone(&zone).await.unwrap(), ZoneUpdate::Unchanged);
    apply(&c).await;
    assert_eq!(
        exit_of(&c, &zone.id).await,
        (vec![node.clone()], Some(node.clone()))
    );

    // the primary can be dropped again while the exit node stays
    zone.exit_node_primary = None;
    assert_eq!(c.update_zone(&zone).await.unwrap(), ZoneUpdate::Changed);
    apply(&c).await;
    assert_eq!(exit_of(&c, &zone.id).await, (vec![node], None));
    assert_eq!(c.update_zone(&zone).await.unwrap(), ZoneUpdate::Unchanged);

    assert!(c.delete_zone(&zone.id).await.unwrap());
    apply(&c).await;
}
