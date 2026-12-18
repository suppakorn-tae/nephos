//! SDN against the fake server: ownership by ID prefix, validated values, and
//! every step run twice gives the same result and a refusal sends nothing.

mod common;

use std::collections::BTreeMap;

use common::{Fake, Req};
use pve_client::{Error, GuardViolation, SubnetSpec, SubnetUpdate, VnetSpec, ZoneSpec, ZoneUpdate};
use serde_json::{Value, json};

fn form(r: &Req) -> BTreeMap<String, String> {
    url::form_urlencoded::parse(r.body.as_bytes())
        .into_owned()
        .collect()
}

fn zone() -> ZoneSpec {
    ZoneSpec {
        id: "nxvpc1".into(),
        controller: "evpn1".into(),
        vrf_vxlan: 4001,
        exit_nodes: vec!["node-1".into(), "node-2".into()],
        exit_node_primary: Some("node-1".into()),
        nodes: vec![],
    }
}

fn zone_json(id: &str, kind: &str, vrf: u32) -> Value {
    json!({"zone": id, "type": kind, "vrf-vxlan": vrf, "controller": "evpn1", "exitnodes": "node-1,node-2"})
}

fn vnet() -> VnetSpec {
    VnetSpec {
        id: "nxvnet1".into(),
        zone: "nxvpc1".into(),
        vni: 100_001,
        alias: Some("web tier".into()),
    }
}

fn vnet_json(id: &str, zone: &str, tag: u32) -> Value {
    json!({"vnet": id, "zone": zone, "tag": tag})
}

fn subnet() -> SubnetSpec {
    SubnetSpec {
        vnet: "nxvnet1".into(),
        cidr: "172.16.1.0/24".into(),
        gateway: "172.16.1.1".parse().unwrap(),
        snat: false,
    }
}

fn not_owned(e: Error) {
    assert!(
        matches!(e, Error::Guard(GuardViolation::NotOwned { .. })),
        "{e:?}"
    );
}

#[tokio::test]
async fn zone_is_created_once() {
    let f = Fake::start().await;
    f.on_seq(
        "GET",
        "/cluster/sdn/zones",
        vec![json!([]), json!([zone_json("nxvpc1", "evpn", 4001)])],
    )
    .on("POST", "/cluster/sdn/zones", Value::Null);
    let c = f.client();
    assert!(c.ensure_zone(&zone()).await.unwrap());
    assert!(!c.ensure_zone(&zone()).await.unwrap());
    let posts = f.mutations();
    assert_eq!(posts.len(), 1);
    let b = form(&posts[0]);
    assert_eq!(b["type"], "evpn");
    assert_eq!(b["zone"], "nxvpc1");
    assert_eq!(b["controller"], "evpn1");
    assert_eq!(b["vrf-vxlan"], "4001");
    assert_eq!(b["exitnodes"], "node-1,node-2");
    assert_eq!(b["exitnodes-primary"], "node-1");
    assert!(!b.contains_key("nodes"));
}

#[tokio::test]
async fn zone_is_deleted_once() {
    let f = Fake::start().await;
    f.on_seq(
        "GET",
        "/cluster/sdn/zones",
        vec![json!([zone_json("nxvpc1", "evpn", 4001)]), json!([])],
    )
    .on("DELETE", "/cluster/sdn/zones/nxvpc1", Value::Null);
    let c = f.client();
    assert!(c.delete_zone("nxvpc1").await.unwrap());
    assert!(!c.delete_zone("nxvpc1").await.unwrap());
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn foreign_ids_are_refused_without_any_request() {
    let f = Fake::start().await;
    let c = f.client();
    for id in ["vmbr0", "zone1", "NXvpc1", "nx", "", "n", "xnxvpc1"] {
        not_owned(c.delete_zone(id).await.unwrap_err());
        not_owned(c.delete_vnet(id).await.unwrap_err());
        not_owned(c.list_subnets(id).await.unwrap_err());
        not_owned(c.delete_subnet(id, "172.16.1.0/24").await.unwrap_err());
        not_owned(
            c.update_subnet(id, "172.16.1.0/24", true)
                .await
                .unwrap_err(),
        );
        let mut z = zone();
        z.id = id.into();
        not_owned(c.ensure_zone(&z).await.unwrap_err());
        let mut v = vnet();
        v.id = id.into();
        not_owned(c.ensure_vnet(&v).await.unwrap_err());
        let mut v = vnet();
        v.zone = id.into();
        not_owned(c.ensure_vnet(&v).await.unwrap_err());
        let mut s = subnet();
        s.vnet = id.into();
        not_owned(c.ensure_subnet(&s).await.unwrap_err());
    }
    assert!(f.requests().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn invalid_values_are_refused_without_any_request() {
    let f = Fake::start().await;
    let c = f.client();
    let zones: [fn(&mut ZoneSpec); 11] = [
        |z| z.id = "nxvpc1234".into(),
        |z| z.id = "nx-1".into(),
        |z| z.id = "nx1&delete=x".into(),
        |z| z.controller = "evpn1,other".into(),
        |z| z.controller = "a/b".into(),
        |z| z.vrf_vxlan = 0,
        |z| z.vrf_vxlan = 16_777_216,
        |z| z.exit_nodes = vec!["node-1,node-9".into()],
        |z| z.exit_nodes = vec!["node-1".into(), "node-1".into()],
        |z| z.exit_node_primary = Some("node-3".into()),
        |z| z.nodes = vec!["a b".into()],
    ];
    for f in zones {
        let mut z = zone();
        f(&mut z);
        assert!(
            matches!(
                c.ensure_zone(&z).await,
                Err(Error::Config(_) | Error::Guard(_))
            ),
            "{z:?}"
        );
    }
    for (vni, alias) in [
        (0, None),
        (16_777_216, None),
        (5, Some("a\nb")),
        (5, Some("")),
    ] {
        let mut v = vnet();
        v.vni = vni;
        v.alias = alias.map(Into::into);
        assert!(matches!(c.ensure_vnet(&v).await, Err(Error::Config(_))));
    }
    for (cidr, gw) in [
        ("172.16.1.1/24", "172.16.1.2"),
        ("172.16.1.0/24", "172.16.2.1"),
        ("172.16.1.0/24", "172.16.1.0"),
        ("172.16.1.0/24", "172.16.1.255"),
        ("172.16.1.0/31", "172.16.1.1"),
        ("172.16.1.0", "172.16.1.1"),
        ("172.16.1.0/24,10.0.0.0/8", "172.16.1.1"),
    ] {
        let mut s = subnet();
        s.cidr = cidr.into();
        s.gateway = gw.parse().unwrap();
        assert!(matches!(c.ensure_subnet(&s).await, Err(Error::Config(_))));
    }
    assert!(f.requests().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn zones_nephos_did_not_create_are_never_changed() {
    let f = Fake::start().await;
    // right name, wrong type
    f.on(
        "GET",
        "/cluster/sdn/zones",
        json!([
            zone_json("nxvpc1", "vxlan", 4001),
            zone_json("nxvpc2", "evpn", 4002)
        ]),
    );
    let c = f.client();
    not_owned(c.delete_zone("nxvpc1").await.unwrap_err());
    let mut z = zone();
    z.id = "nxvpc1".into();
    not_owned(c.ensure_zone(&z).await.unwrap_err());
    // an owned zone with another VRF VXLAN ID is a conflict, not a no-op
    z.id = "nxvpc2".into();
    assert!(matches!(c.ensure_zone(&z).await, Err(Error::Config(_))));
    // so is a VRF VXLAN ID that belongs to someone else's zone
    z.id = "nxvpc3".into();
    assert!(matches!(c.ensure_zone(&z).await, Err(Error::Config(_))));
    assert!(f.mutations().is_empty(), "{:?}", f.mutations());
}

#[tokio::test]
async fn listings_drop_foreign_objects() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/sdn/zones",
        json!([
            zone_json("nxvpc1", "evpn", 4001),
            zone_json("home", "evpn", 10),
            zone_json("NXvpc2", "evpn", 11)
        ]),
    )
    .on(
        "GET",
        "/cluster/sdn/vnets",
        json!([
            vnet_json("nxvnet1", "nxvpc1", 5),
            vnet_json("vmbr9", "home", 6)
        ]),
    );
    let c = f.client();
    let ids: Vec<String> = c
        .list_zones()
        .await
        .unwrap()
        .into_iter()
        .map(|z| z.id)
        .collect();
    assert_eq!(ids, ["nxvpc1"]);
    let v = c.list_vnets().await.unwrap();
    assert_eq!(v.len(), 1);
    assert_eq!((v[0].id.as_str(), v[0].vni), ("nxvnet1", Some(5)));
}

#[tokio::test]
async fn running_zone_listing_is_owned_and_omissions_use_exact_path_privileges() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/sdn/zones?running=1",
        json!([
            zone_json("nxvpc1", "evpn", 4001),
            zone_json("foreign", "evpn", 4002),
        ]),
    )
    .on(
        "GET",
        "/access/permissions?path=%2Fsdn%2Fzones%2Fnxabsent",
        json!({"/sdn/zones/nxabsent": {"SDN.Audit": 0}}),
    )
    .on(
        "GET",
        "/access/permissions?path=%2Fsdn%2Fzones%2Fnxhidden",
        json!({"/sdn/zones/nxhidden": {"SDN.Use": 1}, "/sdn/zones": {"SDN.Audit": 1}}),
    )
    .on(
        "GET",
        "/access/permissions?path=%2Fsdn%2Fzones%2Fnxalloc",
        json!({"/sdn/zones/nxalloc": {"SDN.Allocate": true}}),
    );
    let c = f.client();
    let zones = c.list_running_zones().await.unwrap();
    assert_eq!(zones.len(), 1);
    assert_eq!(zones[0].id, "nxvpc1");
    assert!(c.can_list_zone("nxabsent").await.unwrap());
    assert!(!c.can_list_zone("nxhidden").await.unwrap());
    assert!(c.can_list_zone("nxalloc").await.unwrap());
    not_owned(c.can_list_zone("foreign").await.unwrap_err());
    assert_eq!(f.requests().len(), 4);
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn vnet_is_created_once_in_an_owned_zone() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/sdn/zones",
        json!([zone_json("nxvpc1", "evpn", 4001)]),
    )
    .on_seq(
        "GET",
        "/cluster/sdn/vnets",
        vec![json!([]), json!([vnet_json("nxvnet1", "nxvpc1", 100_001)])],
    )
    .on("POST", "/cluster/sdn/vnets", Value::Null);
    let c = f.client();
    assert!(c.ensure_vnet(&vnet()).await.unwrap());
    assert!(!c.ensure_vnet(&vnet()).await.unwrap());
    let posts = f.mutations();
    assert_eq!(posts.len(), 1);
    let b = form(&posts[0]);
    assert_eq!(b["vnet"], "nxvnet1");
    assert_eq!(b["zone"], "nxvpc1");
    assert_eq!(b["tag"], "100001");
    assert_eq!(b["alias"], "web tier");
}

#[tokio::test]
async fn vnet_conflicts_and_missing_zone_send_nothing() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/sdn/zones",
        json!([zone_json("nxvpc1", "evpn", 4001)]),
    )
    .on(
        "GET",
        "/cluster/sdn/vnets",
        json!([
            vnet_json("nxother", "nxvpc1", 100_001),
            vnet_json("nxvnet2", "nxvpc1", 7)
        ]),
    );
    let c = f.client();
    // the VNI belongs to another VNet
    assert!(matches!(
        c.ensure_vnet(&vnet()).await,
        Err(Error::Config(_))
    ));
    // the VNet exists with another VNI
    let mut v = vnet();
    v.id = "nxvnet2".into();
    assert!(matches!(c.ensure_vnet(&v).await, Err(Error::Config(_))));
    // the zone does not exist
    let mut v = vnet();
    v.zone = "nxgone".into();
    assert!(matches!(c.ensure_vnet(&v).await, Err(Error::Config(_))));
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn vnet_delete_is_refused_when_it_sits_in_a_foreign_zone() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/sdn/vnets",
        json!([vnet_json("nxvnet1", "home", 100_001)]),
    );
    let c = f.client();
    not_owned(c.delete_vnet("nxvnet1").await.unwrap_err());
    // nothing hangs off it either
    not_owned(c.ensure_subnet(&subnet()).await.unwrap_err());
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn vnet_is_deleted_once() {
    let f = Fake::start().await;
    f.on_seq(
        "GET",
        "/cluster/sdn/vnets",
        vec![json!([vnet_json("nxvnet1", "nxvpc1", 5)]), json!([])],
    )
    .on("DELETE", "/cluster/sdn/vnets/nxvnet1", Value::Null);
    let c = f.client();
    assert!(c.delete_vnet("nxvnet1").await.unwrap());
    assert!(!c.delete_vnet("nxvnet1").await.unwrap());
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn subnet_is_created_and_deleted_once() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/sdn/vnets",
        json!([vnet_json("nxvnet1", "nxvpc1", 5)]),
    )
    .on_seq(
        "GET",
        "/cluster/sdn/vnets/nxvnet1/subnets",
        vec![
            json!([]),
            json!([{"id": "nxvpc1-172.16.1.0-24", "cidr": "172.16.1.0/24", "gateway": "172.16.1.1"}]),
            json!([{"id": "nxvpc1-172.16.1.0-24", "network": "172.16.1.0", "mask": 24}]),
            json!([]),
        ],
    )
    .on("POST", "/cluster/sdn/vnets/nxvnet1/subnets", Value::Null)
    .on(
        "DELETE",
        "/cluster/sdn/vnets/nxvnet1/subnets/nxvpc1-172.16.1.0-24",
        Value::Null,
    );
    let c = f.client();
    assert!(c.ensure_subnet(&subnet()).await.unwrap());
    assert!(!c.ensure_subnet(&subnet()).await.unwrap());
    let b = form(&f.mutations()[0]);
    assert_eq!(b["type"], "subnet");
    assert_eq!(b["subnet"], "172.16.1.0/24");
    assert_eq!(b["gateway"], "172.16.1.1");
    assert_eq!(b["snat"], "0");

    // listing by network + mask works too, and a second delete is a no-op
    assert!(c.delete_subnet("nxvnet1", "172.16.1.0/24").await.unwrap());
    assert!(!c.delete_subnet("nxvnet1", "172.16.1.0/24").await.unwrap());
    assert_eq!(f.mutations().len(), 2);
}

#[tokio::test]
async fn apply_returns_the_task_and_can_be_repeated() {
    let f = Fake::start().await;
    f.on("PUT", "/cluster/sdn", json!(common::UPID));
    let c = f.client();
    let a = c.apply_sdn().await.unwrap();
    let b = c.apply_sdn().await.unwrap();
    assert_eq!(a, b);
    assert_eq!(f.mutations().len(), 2);
    assert!(f.mutations().iter().all(|r| r.body.is_empty()));
}

#[tokio::test]
async fn subnet_calls_on_a_vnet_in_a_foreign_zone_are_refused() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/sdn/vnets",
        json!([vnet_json("nxvnet1", "home", 5)]),
    )
    // would match if the code ever got that far
    .on(
        "GET",
        "/cluster/sdn/vnets/nxvnet1/subnets",
        json!([{"id": "home-172.16.1.0-24", "cidr": "172.16.1.0/24"}]),
    )
    .on(
        "DELETE",
        "/cluster/sdn/vnets/nxvnet1/subnets/home-172.16.1.0-24",
        Value::Null,
    );
    let c = f.client();
    not_owned(c.list_subnets("nxvnet1").await.unwrap_err());
    not_owned(
        c.delete_subnet("nxvnet1", "172.16.1.0/24")
            .await
            .unwrap_err(),
    );
    assert!(f.mutations().is_empty(), "{:?}", f.mutations());
    // the subnet list itself was never read
    assert!(f.requests().iter().all(|r| !r.path.ends_with("/subnets")));
}

#[tokio::test]
async fn deleting_a_subnet_of_a_missing_vnet_is_a_no_op() {
    let f = Fake::start().await;
    f.on("GET", "/cluster/sdn/vnets", json!([]));
    let c = f.client();
    assert!(!c.delete_subnet("nxvnet1", "172.16.1.0/24").await.unwrap());
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn subnet_snat_is_updated_in_place_once() {
    let f = Fake::start().await;
    let id = "nxvpc1-172.16.1.0-24";
    f.on(
        "GET",
        "/cluster/sdn/vnets",
        json!([vnet_json("nxvnet1", "nxvpc1", 5)]),
    )
    .on_seq(
        "GET",
        "/cluster/sdn/vnets/nxvnet1/subnets",
        vec![
            json!([{"id": id, "cidr": "172.16.1.0/24", "snat": 0}]),
            json!([{"id": id, "cidr": "172.16.1.0/24", "snat": 1}]),
            json!([{"id": id, "cidr": "172.16.1.0/24", "snat": 1}]),
            json!([]),
        ],
    )
    .on(
        "PUT",
        &format!("/cluster/sdn/vnets/nxvnet1/subnets/{id}"),
        Value::Null,
    );
    let c = f.client();
    let cidr = "172.16.1.0/24";
    assert_eq!(
        c.update_subnet("nxvnet1", cidr, true).await.unwrap(),
        SubnetUpdate::Changed
    );
    // the same call again changes nothing and sends nothing
    assert_eq!(
        c.update_subnet("nxvnet1", cidr, true).await.unwrap(),
        SubnetUpdate::Unchanged
    );
    let puts = f.mutations();
    assert_eq!(puts.len(), 1, "{puts:?}");
    assert_eq!(
        form(&puts[0]),
        BTreeMap::from([("snat".into(), "1".into())])
    );
    // switching back is a change again
    assert_eq!(
        c.update_subnet("nxvnet1", cidr, false).await.unwrap(),
        SubnetUpdate::Changed
    );
    assert_eq!(form(&f.mutations()[1])["snat"], "0");
    // a subnet that is gone is reported, not created
    assert_eq!(
        c.update_subnet("nxvnet1", cidr, true).await.unwrap(),
        SubnetUpdate::Missing
    );
    assert_eq!(f.mutations().len(), 2);
}

#[tokio::test]
async fn subnet_update_refuses_a_foreign_zone_and_missing_vnet_is_a_no_op() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/sdn/vnets",
        json!([vnet_json("nxvnet1", "home", 5)]),
    );
    let c = f.client();
    not_owned(
        c.update_subnet("nxvnet1", "172.16.1.0/24", true)
            .await
            .unwrap_err(),
    );
    assert!(
        c.update_subnet("nxvnet1", "172.16.1.1/24", true)
            .await
            .is_err()
    );
    assert!(f.mutations().is_empty());
    let f = Fake::start().await;
    f.on("GET", "/cluster/sdn/vnets", json!([]));
    assert_eq!(
        f.client()
            .update_subnet("nxvnet1", "172.16.1.0/24", true)
            .await
            .unwrap(),
        SubnetUpdate::Missing
    );
}

#[tokio::test]
async fn zone_exit_nodes_are_updated_in_place_and_only_once() {
    let f = Fake::start().await;
    // the zone has node-1 and node-2 (primary node-1); a third node joins and
    // the primary moves
    let mut old = zone_json("nxvpc1", "evpn", 4001);
    old["exitnodes-primary"] = json!("node-1");
    let mut new = old.clone();
    new["exitnodes"] = json!("node-1,node-2,node-3");
    new["exitnodes-primary"] = json!("node-3");
    f.on_seq(
        "GET",
        "/cluster/sdn/zones",
        vec![json!([old]), json!([new])],
    )
    .on("PUT", "/cluster/sdn/zones/nxvpc1", Value::Null);
    let c = f.client();
    let mut spec = zone();
    spec.exit_nodes = vec!["node-3".into(), "node-1".into(), "node-2".into()];
    spec.exit_node_primary = Some("node-3".into());
    assert_eq!(c.update_zone(&spec).await.unwrap(), ZoneUpdate::Changed);
    // the same call again: the zone has it now, nothing more is sent
    assert_eq!(c.update_zone(&spec).await.unwrap(), ZoneUpdate::Unchanged);
    let puts = f.mutations();
    assert_eq!(puts.len(), 1, "{puts:?}");
    assert_eq!(
        form(&puts[0]),
        BTreeMap::from([
            ("exitnodes".into(), "node-3,node-1,node-2".into()),
            ("exitnodes-primary".into(), "node-3".into()),
        ])
    );
}

#[tokio::test]
async fn zone_update_ignores_the_order_and_can_drop_the_primary() {
    let f = Fake::start().await;
    let mut with_primary = zone_json("nxvpc1", "evpn", 4001);
    with_primary["exitnodes-primary"] = json!("node-1");
    f.on("GET", "/cluster/sdn/zones", json!([with_primary])).on(
        "PUT",
        "/cluster/sdn/zones/nxvpc1",
        Value::Null,
    );
    let c = f.client();
    let mut spec = zone();
    spec.exit_nodes = vec!["node-2".into(), "node-1".into()];
    assert_eq!(c.update_zone(&spec).await.unwrap(), ZoneUpdate::Unchanged);
    spec.exit_node_primary = None;
    assert_eq!(c.update_zone(&spec).await.unwrap(), ZoneUpdate::Changed);
    let puts = f.mutations();
    assert_eq!(puts.len(), 1, "{puts:?}");
    assert_eq!(form(&puts[0])["delete"], "exitnodes-primary");
    assert!(!form(&puts[0]).contains_key("exitnodes-primary"));
}

#[tokio::test]
async fn zone_update_of_a_missing_zone_sends_nothing() {
    let f = Fake::start().await;
    f.on("GET", "/cluster/sdn/zones", json!([]));
    assert_eq!(
        f.client().update_zone(&zone()).await.unwrap(),
        ZoneUpdate::Missing
    );
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn zone_update_never_touches_foreign_zones_or_other_settings() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/sdn/zones",
        json!([
            zone_json("nxvpc1", "vxlan", 4001),
            zone_json("nxvpc2", "evpn", 4002),
            zone_json("nxvpc3", "evpn", 4003)
        ]),
    );
    let c = f.client();
    // a foreign ID is refused before anything is asked
    for id in ["vmbr0", "zone1", "NXvpc1", "nx"] {
        let mut z = zone();
        z.id = id.into();
        not_owned(c.update_zone(&z).await.unwrap_err());
    }
    assert!(f.requests().is_empty(), "{:?}", f.requests());
    // a zone of another type
    not_owned(c.update_zone(&zone()).await.unwrap_err());
    // another VRF VXLAN ID or controller is a conflict, not an edit
    let mut z = zone();
    z.id = "nxvpc2".into();
    assert!(matches!(c.update_zone(&z).await, Err(Error::Config(_))));
    z.vrf_vxlan = 4002;
    z.controller = "other".into();
    assert!(matches!(c.update_zone(&z).await, Err(Error::Config(_))));
    // no exit nodes, a primary that is not one of them, a bad name
    let mut z = zone();
    z.id = "nxvpc3".into();
    z.vrf_vxlan = 4003;
    for edit in [
        (|z: &mut ZoneSpec| z.exit_nodes.clear()) as fn(&mut ZoneSpec),
        |z| z.exit_node_primary = Some("node-9".into()),
        |z| z.exit_nodes = vec!["node-1,node-9".into()],
    ] {
        let mut bad = z.clone();
        edit(&mut bad);
        assert!(matches!(c.update_zone(&bad).await, Err(Error::Config(_))));
    }
    assert!(f.mutations().is_empty());
}
