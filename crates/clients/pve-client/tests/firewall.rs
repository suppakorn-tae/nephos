//! Firewall against the fake server: ownership by name prefix and rule marker,
//! the VM guard on VM-level calls, validated values, retry safety.

mod common;

use std::collections::BTreeMap;

use common::{Fake, Req};
use pve_client::{
    Error, GuardViolation, IpSetEntrySpec, LogLevel, OwnershipEvidence, Policy, RuleAction,
    RuleKind, RuleSpec, VmFirewallOptions, VnetFirewallOptions,
};
use serde_json::{Value, json};
use uuid::Uuid;

const TAG: Option<&str> = Some("nephos-managed");

fn form(r: &Req) -> BTreeMap<String, String> {
    url::form_urlencoded::parse(r.body.as_bytes())
        .into_owned()
        .collect()
}

fn ssh() -> RuleSpec {
    let mut r = RuleSpec::new("r1", RuleKind::In, RuleAction::Accept);
    r.note = Some("ssh".into());
    r.proto = Some("tcp".into());
    r.dport = Some("22".into());
    r.source = Some("10.0.0.0/8".into());
    r
}

fn listed(pos: u32, spec_comment: &str, extra: Value) -> Value {
    let mut v = json!({"pos": pos, "type": "in", "action": "ACCEPT", "enable": 1,
        "comment": spec_comment, "proto": "tcp", "dport": "22", "source": "10.0.0.0/8",
        "ipversion": 4, "digest": "d1"});
    for (k, x) in extra.as_object().cloned().unwrap_or_default() {
        v[k] = x;
    }
    v
}

fn violation(e: Error) -> GuardViolation {
    match e {
        Error::Guard(v) => v,
        other => panic!("expected a guard refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn foreign_group_and_ipset_names_are_refused_without_any_request() {
    let f = Fake::start().await;
    let c = f.client();
    let entry = IpSetEntrySpec {
        cidr: "10.0.0.1".into(),
        nomatch: false,
        comment: None,
    };
    for name in [
        "web",
        "management",
        "NGweb",
        "ng",
        "",
        "ng/../x",
        "ng web",
        "ng-a,b",
    ] {
        assert!(c.ensure_security_group(name, None).await.is_err(), "{name}");
        assert!(c.delete_security_group(name).await.is_err(), "{name}");
        assert!(c.group_rules(name).await.is_err(), "{name}");
        assert!(c.ensure_group_rule(name, &ssh()).await.is_err(), "{name}");
        assert!(c.delete_group_rule(name, "r1").await.is_err(), "{name}");
        assert!(c.ensure_ipset(name, None).await.is_err(), "{name}");
        assert!(c.delete_ipset(name).await.is_err(), "{name}");
        assert!(c.ipset_entries(name).await.is_err(), "{name}");
        assert!(c.ensure_ipset_entry(name, &entry).await.is_err(), "{name}");
        assert!(
            c.delete_ipset_entry(name, "10.0.0.1").await.is_err(),
            "{name}"
        );
    }
    assert!(f.requests().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn security_group_is_created_and_deleted_once() {
    let f = Fake::start().await;
    f.on_seq(
        "GET",
        "/cluster/firewall/groups",
        vec![
            json!([{"group": "management"}]),
            json!([{"group": "management"}, {"group": "ngweb", "comment": "web"}]),
            json!([{"group": "management"}, {"group": "ngweb"}]),
            json!([{"group": "management"}, {"group": "ngweb"}]),
            json!([{"group": "management"}]),
        ],
    )
    .on("POST", "/cluster/firewall/groups", Value::Null)
    .on_seq(
        "GET",
        "/cluster/firewall/groups/ngweb",
        vec![json!([listed(0, "nephos:r1 ssh", json!({}))]), json!([])],
    )
    .on("DELETE", "/cluster/firewall/groups/ngweb/0", Value::Null)
    .on("DELETE", "/cluster/firewall/groups/ngweb", Value::Null);
    let c = f.client();
    assert!(c.ensure_security_group("ngweb", Some("web")).await.unwrap());
    assert!(!c.ensure_security_group("ngweb", Some("web")).await.unwrap());
    // the foreign group is not listed
    let g = c.list_security_groups().await.unwrap();
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].group, "ngweb");
    // deleting flushes its rules first, then the group; a repeat does nothing
    assert!(c.delete_security_group("ngweb").await.unwrap());
    assert!(!c.delete_security_group("ngweb").await.unwrap());
    let m: Vec<(String, String)> = f
        .mutations()
        .into_iter()
        .map(|r| (r.method.to_string(), r.path))
        .collect();
    assert_eq!(
        m,
        [
            ("POST".into(), "/cluster/firewall/groups".into()),
            ("DELETE".into(), "/cluster/firewall/groups/ngweb/0".into()),
            ("DELETE".into(), "/cluster/firewall/groups/ngweb".into()),
        ]
    );
}

#[tokio::test]
async fn group_rule_is_created_updated_and_deleted_by_marker() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/firewall/groups",
        json!([{"group": "ngweb"}]),
    )
    .on_seq(
        "GET",
        "/cluster/firewall/groups/ngweb",
        vec![
            // 1: empty -> create
            json!([]),
            // 2: same -> no-op
            json!([listed(0, "nephos:r1 ssh", json!({}))]),
            // 3: differs (port, extra source field gone) -> update in place
            json!([
                {"pos": 0, "type": "out", "action": "DROP", "comment": "someone else"},
                listed(1, "nephos:r1 ssh", json!({"dport": "2222", "sport": "1024", "log": "nolog"}))
            ]),
            // delete: found at 1, then gone
            json!([
                {"pos": 0, "type": "out", "action": "DROP", "comment": "nephos:r10"},
                listed(1, "nephos:r1", json!({}))
            ]),
            json!([{"pos": 0, "type": "out", "action": "DROP", "comment": "nephos:r10"}]),
            json!([{"pos": 0, "type": "out", "action": "DROP", "comment": "nephos:r10"}]),
        ],
    )
    .on("POST", "/cluster/firewall/groups/ngweb", Value::Null)
    .on("PUT", "/cluster/firewall/groups/ngweb/1", Value::Null)
    .on("DELETE", "/cluster/firewall/groups/ngweb/1", Value::Null);
    let c = f.client();
    assert!(c.ensure_group_rule("ngweb", &ssh()).await.unwrap());
    assert!(!c.ensure_group_rule("ngweb", &ssh()).await.unwrap());
    assert!(c.ensure_group_rule("ngweb", &ssh()).await.unwrap());
    assert!(c.delete_group_rule("ngweb", "r1").await.unwrap());
    assert!(!c.delete_group_rule("ngweb", "r1").await.unwrap());

    let m = f.mutations();
    assert_eq!(m.len(), 3, "{m:?}");
    let b = form(&m[0]);
    assert_eq!(b["type"], "in");
    assert_eq!(b["action"], "ACCEPT");
    assert_eq!(b["comment"], "nephos:r1 ssh");
    assert_eq!(b["enable"], "1");
    assert_eq!(b["proto"], "tcp");
    assert_eq!(b["dport"], "22");
    assert_eq!(b["source"], "10.0.0.0/8");
    // update: only what differs, the dropped field is deleted, digest guards it
    let b = form(&m[1]);
    assert_eq!(b["dport"], "22");
    assert_eq!(b["delete"], "sport");
    assert_eq!(b["digest"], "d1");
    assert!(!b.contains_key("action"));
    // delete: with the digest, only the rule with the exact marker (not r10)
    assert_eq!(m[2].query, "digest=d1");
}

#[tokio::test]
async fn rule_values_cannot_smuggle_parameters() {
    let f = Fake::start().await;
    let c = f.client();
    let bad: [fn(&mut RuleSpec); 8] = [
        |r| r.id = "r1&delete=x".into(),
        |r| r.note = Some("a\nb".into()),
        |r| r.dport = Some("22&delete=1".into()),
        |r| r.source = Some("10.0.0.1,0.0.0.0/0&x=1".into()),
        |r| r.dest = Some("+management".into()),
        |r| r.macro_name = Some("SSH&x".into()),
        |r| r.proto = Some("tcp&x=1".into()),
        |r| r.iface = Some("net0".into()),
    ];
    for f in bad {
        let mut r = ssh();
        f(&mut r);
        assert!(
            matches!(
                c.ensure_group_rule("ngweb", &r).await,
                Err(Error::Config(_) | Error::Guard(_))
            ),
            "{r:?}"
        );
    }
    assert!(f.requests().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn ipset_and_entries_are_created_and_deleted_once() {
    let f = Fake::start().await;
    f.on_seq(
        "GET",
        "/cluster/firewall/ipset",
        vec![json!([]), json!([{"name": "nx-office"}, {"name": "home"}])],
    )
    .on("POST", "/cluster/firewall/ipset", Value::Null)
    .on_seq(
        "GET",
        "/cluster/firewall/ipset/nx-office",
        vec![
            json!([]),
            json!([{"cidr": "10.0.0.0/24", "nomatch": 0}]),
            json!([{"cidr": "10.0.0.0/24", "nomatch": 0}]),
            json!([]),
        ],
    )
    .on("POST", "/cluster/firewall/ipset/nx-office", Value::Null)
    .on(
        "DELETE",
        "/cluster/firewall/ipset/nx-office/10.0.0.0%2F24",
        Value::Null,
    );
    let c = f.client();
    assert!(c.ensure_ipset("nx-office", None).await.unwrap());
    let entry = IpSetEntrySpec {
        cidr: "10.0.0.0/24".into(),
        nomatch: false,
        comment: Some("office".into()),
    };
    assert!(c.ensure_ipset_entry("nx-office", &entry).await.unwrap());
    assert!(!c.ensure_ipset_entry("nx-office", &entry).await.unwrap());
    assert!(
        c.delete_ipset_entry("nx-office", "10.0.0.0/24")
            .await
            .unwrap()
    );
    assert!(
        !c.delete_ipset_entry("nx-office", "10.0.0.0/24")
            .await
            .unwrap()
    );
    assert_eq!(f.mutations().len(), 3);
    assert_eq!(form(&f.mutations()[1])["cidr"], "10.0.0.0/24");
    // the foreign set is invisible
    assert_eq!(c.list_ipsets().await.unwrap().len(), 1);
}

#[tokio::test]
async fn bad_ipset_entries_are_refused() {
    let f = Fake::start().await;
    let c = f.client();
    for cidr in [
        "10.0.0.0/33",
        "10.0.0.1,10.0.0.2",
        "a",
        "10.0.0.1&nomatch=1",
        "",
    ] {
        let e = IpSetEntrySpec {
            cidr: cidr.into(),
            nomatch: false,
            comment: None,
        };
        assert!(
            c.ensure_ipset_entry("nx-office", &e).await.is_err(),
            "{cidr}"
        );
    }
    assert!(f.requests().is_empty());
}

async fn vm_world() -> Fake {
    let f = Fake::start().await;
    f.vm(10001, TAG, true)
        .vm(10002, Some("web"), true)
        .vm(100, TAG, true)
        .pool(&[10001, 10002, 100]);
    f
}

#[tokio::test]
async fn vm_firewall_calls_go_through_the_vm_guard() {
    let f = vm_world().await;
    let c = f.client();
    let opts = VmFirewallOptions {
        enable: Some(true),
        ..Default::default()
    };

    // below the range: refused before any request
    for r in [
        c.vm_firewall_rules(100).await.map(drop),
        c.ensure_vm_firewall_rule(100, &ssh()).await.map(drop),
        c.delete_vm_firewall_rule(100, "r1").await.map(drop),
        c.set_vm_firewall_options(100, &opts).await.map(drop),
        c.vm_firewall_options(9_999).await.map(drop),
    ] {
        assert!(matches!(
            violation(r.unwrap_err()),
            GuardViolation::VmidOutOfRange { .. }
        ));
    }
    assert!(f.requests().is_empty(), "{:?}", f.requests());

    // in the pool without the tag: reads at most, never a mutation
    for r in [
        c.vm_firewall_rules(10002).await.map(drop),
        c.ensure_vm_firewall_rule(10002, &ssh()).await.map(drop),
        c.delete_vm_firewall_rule(10002, "r1").await.map(drop),
        c.set_vm_firewall_options(10002, &opts).await.map(drop),
    ] {
        assert!(matches!(
            violation(r.unwrap_err()),
            GuardViolation::MissingTag { vmid: 10002, .. }
        ));
    }
    // not in the pool: same, and a delete is a no-op
    assert!(c.ensure_vm_firewall_rule(10003, &ssh()).await.is_err());
    assert!(!c.delete_vm_firewall_rule(10003, "r1").await.unwrap());
    assert!(f.mutations().is_empty(), "{:?}", f.mutations());
}

#[tokio::test]
async fn deferred_firewall_post_rechecks_vm_ownership() {
    let f = vm_world().await;
    f.on("GET", "/nodes/node-1/qemu/10001/firewall/rules", json!([]));
    let c = f.client();
    let create = c
        .prepare_vm_firewall_rule(10001, &ssh())
        .await
        .unwrap()
        .unwrap();
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/config",
        json!({"tags": "operator"}),
    );

    assert!(matches!(
        violation(create.await.unwrap_err()),
        GuardViolation::MissingTag { vmid: 10001, .. }
    ));
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn vm_rules_reference_only_nephos_groups() {
    let f = vm_world().await;
    let c = f.client();
    for g in ["management", "ngweb,x", "ng"] {
        let r = RuleSpec::new("g1", RuleKind::Group, RuleAction::Group(g.into()));
        assert!(c.ensure_vm_firewall_rule(10001, &r).await.is_err(), "{g}");
    }
    // a group rule can not carry match fields, and forward is a VNet thing
    let mut r = RuleSpec::new("g1", RuleKind::Group, RuleAction::Group("ngweb".into()));
    r.source = Some("0.0.0.0/0".into());
    assert!(c.ensure_vm_firewall_rule(10001, &r).await.is_err());
    let r = RuleSpec::new("f1", RuleKind::Forward, RuleAction::Accept);
    assert!(c.ensure_vm_firewall_rule(10001, &r).await.is_err());
    assert!(f.requests().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn vm_rule_is_ensured_on_the_vms_node_once() {
    let f = vm_world().await;
    f.on_seq(
        "GET",
        "/nodes/node-1/qemu/10001/firewall/rules",
        vec![json!([]), json!([listed(0, "nephos:r1 ssh", json!({}))])],
    )
    .on(
        "POST",
        "/nodes/node-1/qemu/10001/firewall/rules",
        Value::Null,
    );
    let c = f.client();
    let mut r = ssh();
    r.iface = Some("net0".into());
    r.pos = Some(0);
    assert!(c.ensure_vm_firewall_rule(10001, &r).await.unwrap());
    // the retry matches the listing (no iface), so nothing is sent
    assert!(!c.ensure_vm_firewall_rule(10001, &ssh()).await.unwrap());
    let m = f.mutations();
    assert_eq!(m.len(), 1);
    let b = form(&m[0]);
    assert_eq!(b["iface"], "net0");
    assert_eq!(b["pos"], "0");
    assert_eq!(b["comment"], "nephos:r1 ssh");
}

#[tokio::test]
async fn vm_options_are_written_only_when_they_differ() {
    let f = vm_world().await;
    f.on_seq(
        "GET",
        "/nodes/node-1/qemu/10001/firewall/options",
        vec![
            json!({"enable": 0, "policy_in": "ACCEPT", "digest": "o1"}),
            json!({"enable": 1, "policy_in": "DROP", "digest": "o2"}),
        ],
    )
    .on(
        "PUT",
        "/nodes/node-1/qemu/10001/firewall/options",
        Value::Null,
    );
    let c = f.client();
    let opts = VmFirewallOptions {
        enable: Some(true),
        policy_in: Some(Policy::Drop),
        log_level_in: Some(LogLevel::Nolog),
        ..Default::default()
    };
    assert!(c.set_vm_firewall_options(10001, &opts).await.unwrap());
    assert!(
        !c.set_vm_firewall_options(10001, &same_options())
            .await
            .unwrap()
    );
    let m = f.mutations();
    assert_eq!(m.len(), 1);
    let b = form(&m[0]);
    assert_eq!(b["enable"], "1");
    assert_eq!(b["policy_in"], "DROP");
    assert_eq!(b["log_level_in"], "nolog");
    assert_eq!(b["digest"], "o1");
}

fn same_options() -> VmFirewallOptions {
    VmFirewallOptions {
        enable: Some(true),
        policy_in: Some(Policy::Drop),
        ..Default::default()
    }
}

#[tokio::test]
async fn cluster_firewall_switch_touches_only_enable() {
    let f = Fake::start().await;
    f.on_seq(
        "GET",
        "/cluster/firewall/options",
        vec![
            json!({"enable": 0, "policy_in": "DROP", "digest": "c1"}),
            json!({"enable": 1, "policy_in": "DROP", "digest": "c2"}),
        ],
    )
    .on("PUT", "/cluster/firewall/options", Value::Null);
    let c = f.client();
    assert!(c.enable_cluster_firewall().await.unwrap());
    assert!(!c.enable_cluster_firewall().await.unwrap());
    let m = f.mutations();
    assert_eq!(m.len(), 1);
    let b = form(&m[0]);
    assert_eq!(b.keys().collect::<Vec<_>>(), ["digest", "enable"]);
    // it can only ever switch the firewall on
    assert_eq!(b["enable"], "1");
    let o = c.cluster_firewall_options().await.unwrap();
    assert!(o.enable);
    assert_eq!(o.policy_in.as_deref(), Some("DROP"));
}

#[tokio::test]
async fn vnet_firewall_is_limited_to_owned_vnets_in_owned_zones() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/sdn/vnets",
        json!([
            {"vnet": "nxvnet1", "zone": "nxvpc1", "tag": 5},
            {"vnet": "nxvnet2", "zone": "home", "tag": 6}
        ]),
    );
    let c = f.client();
    let fwd = RuleSpec::new("f1", RuleKind::Forward, RuleAction::Drop);
    let opts = VnetFirewallOptions {
        enable: Some(true),
        policy_forward: Some(Policy::Drop),
        ..Default::default()
    };
    // foreign ID: nothing is sent at all
    assert!(
        violation(
            c.ensure_vnet_firewall_rule("vmbr0", &fwd)
                .await
                .unwrap_err()
        )
        .to_string()
        .contains("not a Nephos")
    );
    assert!(c.set_vnet_firewall_options("vmbr0", &opts).await.is_err());
    // owned name in a foreign zone
    assert!(c.ensure_vnet_firewall_rule("nxvnet2", &fwd).await.is_err());
    assert!(c.set_vnet_firewall_options("nxvnet2", &opts).await.is_err());
    // an `in` rule is not a VNet rule
    let r = RuleSpec::new("r", RuleKind::In, RuleAction::Drop);
    assert!(c.ensure_vnet_firewall_rule("nxvnet1", &r).await.is_err());
    assert!(f.mutations().is_empty(), "{:?}", f.mutations());

    f.on_seq(
        "GET",
        "/cluster/sdn/vnets/nxvnet1/firewall/rules",
        vec![
            json!([]),
            json!([{"pos": 0, "type": "forward", "action": "DROP", "enable": 1, "comment": "nephos:f1", "digest": "v1"}]),
            json!([{"pos": 0, "type": "forward", "action": "DROP", "enable": 1, "comment": "nephos:f1", "digest": "v1"}]),
            json!([]),
        ],
    )
    .on("POST", "/cluster/sdn/vnets/nxvnet1/firewall/rules", Value::Null)
    .on(
        "DELETE",
        "/cluster/sdn/vnets/nxvnet1/firewall/rules/0",
        Value::Null,
    );
    assert!(c.ensure_vnet_firewall_rule("nxvnet1", &fwd).await.unwrap());
    assert!(!c.ensure_vnet_firewall_rule("nxvnet1", &fwd).await.unwrap());
    assert!(c.delete_vnet_firewall_rule("nxvnet1", "f1").await.unwrap());
    assert!(!c.delete_vnet_firewall_rule("nxvnet1", "f1").await.unwrap());
}

#[tokio::test]
async fn deleting_an_ipset_removes_entries_nephos_cannot_parse() {
    let f = Fake::start().await;
    f.on_seq(
        "GET",
        "/cluster/firewall/ipset",
        vec![json!([{"name": "nx-office"}]), json!([])],
    )
    .on(
        "GET",
        "/cluster/firewall/ipset/nx-office",
        json!([
            {"cidr": "10.0.0.0/24"},
            {"cidr": "fe80::/10"},
            {"cidr": "dc/alias1"},
            {"cidr": "10.0.0.1&x=1"}
        ]),
    )
    .on(
        "DELETE",
        "/cluster/firewall/ipset/nx-office/10.0.0.0%2F24",
        Value::Null,
    )
    .on(
        "DELETE",
        "/cluster/firewall/ipset/nx-office/fe80::%2F10",
        Value::Null,
    )
    .on(
        "DELETE",
        "/cluster/firewall/ipset/nx-office/dc%2Falias1",
        Value::Null,
    )
    .on(
        "DELETE",
        "/cluster/firewall/ipset/nx-office/10.0.0.1&x=1",
        Value::Null,
    )
    .on("DELETE", "/cluster/firewall/ipset/nx-office", Value::Null);
    let c = f.client();
    assert!(c.delete_ipset("nx-office").await.unwrap());
    let paths: Vec<String> = f.mutations().into_iter().map(|r| r.path).collect();
    assert_eq!(
        paths,
        [
            "/cluster/firewall/ipset/nx-office/10.0.0.0%2F24",
            "/cluster/firewall/ipset/nx-office/fe80::%2F10",
            "/cluster/firewall/ipset/nx-office/dc%2Falias1",
            "/cluster/firewall/ipset/nx-office/10.0.0.1&x=1",
            "/cluster/firewall/ipset/nx-office",
        ]
    );
    // a second run finds nothing
    assert!(!c.delete_ipset("nx-office").await.unwrap());
    assert_eq!(f.mutations().len(), 5);
}

#[tokio::test]
async fn an_unaddressable_ipset_entry_stops_the_delete_without_deleting_the_set() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/firewall/ipset",
        json!([{"name": "nx-office"}]),
    )
    .on(
        "GET",
        "/cluster/firewall/ipset/nx-office",
        json!([{"cidr": ".."}]),
    );
    assert!(f.client().delete_ipset("nx-office").await.is_err());
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn legacy_group_backfill_requires_independent_evidence() {
    let id = Uuid::now_v7();
    let name = format!("ng{:016x}", id.as_u128() as u64);
    let marker = format!("nephos-uid-{id}");
    let evidence = OwnershipEvidence::new(id, &name);
    assert!(evidence.is_some(), "the allocated name carries evidence");
    assert!(
        OwnershipEvidence::new(id, "ng0000000000000000").is_none(),
        "a name no row derives carries no evidence"
    );
    let listed_group = json!([{"group": name, "digest": "d1"}]);

    // A group at the exact allocated name with foreign content is refused and
    // left untouched: its rule carries no Nephos ID. Allocation evidence does
    // not override the rule shape.
    let f = Fake::start().await;
    f.on("GET", "/cluster/firewall/groups", listed_group.clone())
        .on(
            "GET",
            &format!("/cluster/firewall/groups/{name}"),
            json!([listed(0, "operator rule", json!({}))]),
        )
        .on("POST", "/cluster/firewall/groups", Value::Null);
    let err = violation(
        f.client()
            .verify_security_group_owner(&name, id, evidence)
            .await
            .unwrap_err(),
    );
    assert!(matches!(err, GuardViolation::NotOwned { .. }));
    assert!(f.mutations().is_empty());

    // A rule carrying another resource's marker is refused too.
    let f = Fake::start().await;
    f.on("GET", "/cluster/firewall/groups", listed_group.clone())
        .on(
            "GET",
            &format!("/cluster/firewall/groups/{name}"),
            json!([listed(
                0,
                &format!("nephos:sg-in-0 copied from nephos-uid-{}", Uuid::now_v7()),
                json!({})
            )]),
        )
        .on("POST", "/cluster/firewall/groups", Value::Null);
    let err = violation(
        f.client()
            .verify_security_group_owner(&name, id, evidence)
            .await
            .unwrap_err(),
    );
    assert!(matches!(err, GuardViolation::NotOwned { .. }));
    assert!(f.mutations().is_empty());

    // An empty, unmarked group at the exact allocated name carries no rule
    // evidence: without the caller's allocation evidence an operator's empty
    // group looks identical, so claiming or stamping it is refused and nothing
    // is written.
    let f = Fake::start().await;
    f.on("GET", "/cluster/firewall/groups", listed_group.clone())
        .on(
            "GET",
            &format!("/cluster/firewall/groups/{name}"),
            json!([]),
        )
        .on("POST", "/cluster/firewall/groups", Value::Null);
    let err = violation(
        f.client()
            .verify_security_group_owner(&name, id, None)
            .await
            .unwrap_err(),
    );
    assert!(matches!(err, GuardViolation::NotOwned { .. }));
    let err = violation(
        f.client()
            .owns_security_group(&name, id, None)
            .await
            .unwrap_err(),
    );
    assert!(matches!(err, GuardViolation::NotOwned { .. }));
    assert!(f.mutations().is_empty());

    // The same empty group is claimed when the caller supplies the allocation
    // evidence of the live row that derives this name: the durable row proves
    // the group is ours, so the marker is backfilled.
    let f = Fake::start().await;
    f.on("GET", "/cluster/firewall/groups", listed_group.clone())
        .on(
            "GET",
            &format!("/cluster/firewall/groups/{name}"),
            json!([]),
        )
        .on("POST", "/cluster/firewall/groups", Value::Null);
    assert!(
        f.client()
            .owns_security_group(&name, id, evidence)
            .await
            .unwrap()
    );
    assert!(
        f.client()
            .verify_security_group_owner(&name, id, evidence)
            .await
            .unwrap()
    );
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 1);
    let stamped = form(&mutations[0]);
    assert_eq!(stamped["group"], name);
    assert_eq!(stamped["rename"], name);
    assert_eq!(stamped["comment"], marker);
    assert_eq!(stamped["digest"], "d1");

    // A legacy group with provider-shaped rules receives the marker without
    // any caller evidence: the rule shape is independent evidence.
    let f = Fake::start().await;
    f.on("GET", "/cluster/firewall/groups", listed_group)
        .on(
            "GET",
            &format!("/cluster/firewall/groups/{name}"),
            json!([
                listed(0, "nephos:sg-in-0", json!({})),
                listed(1, "nephos:sg-out-1", json!({"type": "out"})),
            ]),
        )
        .on("POST", "/cluster/firewall/groups", Value::Null);
    assert!(
        f.client()
            .verify_security_group_owner(&name, id, None)
            .await
            .unwrap()
    );
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 1);
    let published = form(&mutations[0]);
    assert_eq!(published["group"], name);
    assert_eq!(published["rename"], name);
    assert_eq!(published["comment"], marker);
    assert_eq!(published["digest"], "d1");
}
