//! Golden tests for the egress planes: the VRF route plane (the #486
//! migration — a stale default the older agent installed is removed exactly
//! once, the SDN's BGP steering default is never touched) and the nftables
//! renderer (the reference fixture, byte for byte), against a fake host: no
//! route or rule on the machine is touched.

use nephos_core::ResourceId;
use nephos_proto::{ConfigSection, EgressSnat, NatRule, OneToOneNat, VPC_MTU, VrfEgressRoute};

use super::nft::{GUARDED, render_nft};
use super::plane::EgressPlane;
use super::routes::{RoutePlane, del_from_line, is_agent_owned};
use crate::dataplane::{DataPlane, DataPlaneError, FileDataPlane, testutil::empty_config};
use crate::host::{FakeHost, HostCall, HostError, Output};

/// The reference's proven values (docs/egress-reference.md): the egress
/// router, the shared egress address and the egress device of the lab VRF
/// (table 1001). All are example ranges already committed in that document.
const VIA: &str = "198.51.100.1";
const SRC: &str = "198.51.100.10";
const DEV: &str = "vmbr1.98";

fn route(vrf_id: u32) -> VrfEgressRoute {
    VrfEgressRoute {
        vpc_id: format!("01936f8a-0000-7000-8000-{vrf_id:012}")
            .parse()
            .expect("fixture UUID"),
        vrf_id,
        default_via: VIA.parse().expect("fixture address"),
        source_address: SRC.parse().expect("fixture address"),
        egress_interface: DEV.to_owned(),
        mtu: VPC_MTU,
    }
}

fn stored(routes: &[VrfEgressRoute]) -> String {
    serde_json::to_string_pretty(routes).unwrap()
}

fn ok(stdout: &str) -> Output {
    Output {
        success: true,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}

/// The kernel's answer when the VRF is gone and it no longer knows the table:
/// `ip` exits 2 — the route is absent, not an error to retry.
fn table_gone() -> Result<Output, HostError> {
    Err(HostError::Failed {
        program: "ip".to_owned(),
        code: 2,
        stderr: "Error: ipv4: FIB table does not exist.\nDump terminated\n".to_owned(),
    })
}

/// A plane over a temp-dir data plane that already holds `stored`, with
/// `responses` queued for the host commands. The `TempDir` must outlive the
/// plane; the caller keeps it.
fn route_plane(
    stored: &str,
    responses: impl IntoIterator<Item = Result<Output, HostError>>,
) -> (RoutePlane<FileDataPlane, FakeHost>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let inner = FileDataPlane::new(dir.path().to_owned());
    inner
        .apply(ConfigSection::VrfRoutes, stored, &empty_config())
        .unwrap();
    (RoutePlane::with_host(inner, FakeHost::new(responses)), dir)
}

/// The `ip route show table <table> default` check the plane runs.
fn show_call(table: &str) -> HostCall {
    HostCall {
        program: "ip".to_owned(),
        args: ["route", "show", "table", table, "default"]
            .map(String::from)
            .to_vec(),
        stdin: None,
    }
}

/// The exact `route del` that removes a default the older agent installed
/// (#486's migration): the selector carries the live line's own `via`, `dev`,
/// `src` and `mtu`, so only that route matches — and a line that is not in
/// the agent's shape yields no del at all.
#[test]
fn the_agent_old_default_is_recognised_and_removed_exactly() {
    let line = "default via 198.51.100.1 dev vmbr1.98 src 198.51.100.10 mtu 1450 proto boot";
    assert!(is_agent_owned(line));
    assert_eq!(
        del_from_line(line, 1001).as_deref(),
        Some(
            "route del default via 198.51.100.1 dev vmbr1.98 src 198.51.100.10 mtu 1450 table 1001\n"
        )
    );
    assert_eq!(
        del_from_line(
            "default via 198.51.100.1 dev vrfbr1001 proto bgp metric 20 onlink",
            1001
        ),
        None
    );
}

/// The fingerprint that separates the agent's old default from every other
/// default in the table: the `default` prefix plus the exact `via`/`dev`/`src`/
/// `mtu` shape the old `route replace` wrote — and never `proto bgp`, the
/// SDN's steering default that the BACKUP rides (#486).
#[test]
fn the_agent_owned_fingerprint_is_exact() {
    // The older agent's default: `default` + via/dev/src/mtu, any protocol.
    assert!(is_agent_owned(
        "default via 198.51.100.1 dev vmbr1.98 src 198.51.100.10 mtu 1450 proto boot"
    ));
    // The SDN's steering default: `proto bgp` disqualifies it — this is the
    // BACKUP's egress path and must survive every reconciliation (#486).
    assert!(!is_agent_owned(
        "default via 198.51.100.1 dev vrfbr1001 proto bgp metric 20 onlink"
    ));
    // A default missing any of the agent's tokens is not the agent's.
    assert!(!is_agent_owned(
        "default via 198.51.100.1 dev vmbr1.98 proto static"
    ));
    assert!(!is_agent_owned(
        "default via 198.51.100.1 dev vmbr1.98 src 198.51.100.10"
    ));
    // A non-default route never matches.
    assert!(!is_agent_owned(
        "198.51.100.0/24 dev vmbr1.98 proto kernel scope link src 198.51.100.11"
    ));
    // Pair matching, not substring: even behind the agent's full shape,
    // `proto bgp` disqualifies.
    assert!(!is_agent_owned(
        "default via 198.51.100.1 dev vmbr1.98 src 198.51.100.10 mtu 1450 proto bgp"
    ));
}

/// #486's migration: a table that still holds a default the older agent
/// installed gets exactly one `route del` — built from the live line's own
/// tokens, the tables checked in `vrf_id` order — and nothing else. The
/// stored text advances to the new config.
#[test]
fn a_stale_agent_default_is_removed_once() {
    let rendered = stored(&[route(1001), route(1002)]);
    let (plane, dir) = route_plane(
        &rendered,
        [
            // `ip route show table 1001 default`: clean — only the SDN's
            // steering default is there.
            Ok(ok(
                "default via 198.51.100.1 dev vrfbr1001 proto bgp metric 20 onlink\n",
            )),
            // `ip route show table 1002 default`: the older agent's default.
            Ok(ok(
                "default via 198.51.100.1 dev vmbr1.98 src 198.51.100.10 mtu 1450 proto boot\n",
            )),
            // The batch itself.
            Ok(ok("")),
        ],
    );
    plane
        .apply(ConfigSection::VrfRoutes, &rendered, &empty_config())
        .unwrap();

    assert_eq!(
        plane.host().calls(),
        [
            show_call("1001"),
            show_call("1002"),
            HostCall {
                program: "ip".to_owned(),
                args: vec!["-force".to_owned(), "-batch".to_owned(), "-".to_owned()],
                stdin: Some(
                    b"route del default via 198.51.100.1 dev vmbr1.98 src 198.51.100.10 mtu 1450 table 1002\n"
                        .to_vec()
                ),
            },
        ]
    );

    // The stored config advanced to the new one.
    let observer = FileDataPlane::new(dir.path().to_owned());
    assert_eq!(
        observer
            .current(ConfigSection::VrfRoutes, &empty_config())
            .unwrap()
            .as_deref(),
        Some(rendered.as_str())
    );
}

/// The agent installs no default route in the VRF table any more (#486): the
/// MASTER's egress follows the VIP through the keepalived policy route, the
/// BACKUP rides the BGP steering — so a clean config runs only the read-only
/// checks and never a mutating `ip` command.
#[test]
fn a_clean_config_runs_no_mutating_command() {
    let rendered = stored(&[route(1001), route(1002)]);
    let (plane, _dir) = route_plane(&rendered, [Ok(ok("")), Ok(ok(""))]);
    plane
        .apply(ConfigSection::VrfRoutes, &rendered, &empty_config())
        .unwrap();
    assert_eq!(
        plane.host().calls(),
        [show_call("1001"), show_call("1002")],
        "only the read-only checks may run: the agent installs no default route any more"
    );
}

/// `current` returns the stored text while no table holds a default the agent
/// installed: an empty table, the SDN's BGP steering default, or a table the
/// kernel no longer knows all count as in place — only a stale agent default
/// means the section is not yet applied (#486).
#[test]
fn only_a_stale_agent_default_counts_as_not_in_place() {
    let rendered = stored(&[route(1001)]);

    // The table holds the SDN's steering default: in place.
    let (plane, _dir) = route_plane(
        &rendered,
        [Ok(ok(
            "default via 198.51.100.1 dev vrfbr1001 proto bgp metric 20 onlink\n",
        ))],
    );
    assert_eq!(
        plane
            .current(ConfigSection::VrfRoutes, &empty_config())
            .unwrap()
            .as_deref(),
        Some(rendered.as_str())
    );
    assert_eq!(plane.host().calls(), [show_call("1001")]);

    // The table holds the older agent's default: not in place, so the cycle
    // applies again and removes it.
    let (plane, _dir) = route_plane(
        &rendered,
        [Ok(ok(
            "default via 198.51.100.1 dev vmbr1.98 src 198.51.100.10 mtu 1450 proto boot\n",
        ))],
    );
    assert_eq!(
        plane
            .current(ConfigSection::VrfRoutes, &empty_config())
            .unwrap(),
        None
    );

    // An empty table: in place — nothing for the agent to remove.
    let (plane, _dir) = route_plane(&rendered, [Ok(ok(""))]);
    assert_eq!(
        plane
            .current(ConfigSection::VrfRoutes, &empty_config())
            .unwrap()
            .as_deref(),
        Some(rendered.as_str())
    );

    // The kernel no longer knows the table — the VRF is gone and `ip` exits
    // 2: in place, not an error.
    let (plane, _dir) = route_plane(&rendered, [table_gone()]);
    assert_eq!(
        plane
            .current(ConfigSection::VrfRoutes, &empty_config())
            .unwrap()
            .as_deref(),
        Some(rendered.as_str())
    );
}

/// #486's core promise: the SDN's BGP steering default — the BACKUP's egress
/// path — survives every reconciliation. `current` counts it as in place, and
/// `apply` neither deletes nor even plans over it: the only `ip` writes the
/// plane can ever issue are dels of the agent's own old default.
#[test]
fn the_bgp_steering_default_is_never_deleted() {
    let rendered = stored(&[route(1001)]);
    let bgp = "default via 198.51.100.1 dev vrfbr1001 proto bgp metric 20 onlink\n";
    let (plane, _dir) = route_plane(&rendered, [Ok(ok(bgp)), Ok(ok(bgp))]);
    // `current`: the steering default is in place — the stored text stands.
    assert_eq!(
        plane
            .current(ConfigSection::VrfRoutes, &empty_config())
            .unwrap()
            .as_deref(),
        Some(rendered.as_str())
    );
    // `apply`: the table is checked, found free of agent routes, and nothing
    // is written — no batch, no del.
    plane
        .apply(ConfigSection::VrfRoutes, &rendered, &empty_config())
        .unwrap();
    assert_eq!(plane.host().calls(), [show_call("1001"), show_call("1001")]);
}

// ---------------------------------------------------------------------------
// The nftables renderer (`egress/nft.rs`): the text must reproduce
// `docs/egress-reference.md` (step 3, proven on the lab) byte for byte.
// ---------------------------------------------------------------------------

/// The lab's egress rule (`docs/egress-reference.md`, topology table): VPC
/// subnet `172.16.4.0/24` in `vrf_labz`, SNAT to the shared egress address via
/// `vmbr1.98`. The random ids never reach the text — only the render fields do.
fn lab_snat() -> NatRule {
    snat(1001, "172.16.4.0", "vrf_labz", "vmbr1.98", "198.51.100.10")
}

fn snat(
    vrf_id: u32,
    subnet: &str,
    vrf_device: &str,
    egress_interface: &str,
    source_address: &str,
) -> NatRule {
    NatRule::EgressSnat(EgressSnat {
        vpc_id: ResourceId::new(),
        subnet_id: ResourceId::new(),
        subnet: subnet.parse().unwrap(),
        vrf_id,
        vrf_device: vrf_device.to_owned(),
        source_address: source_address.parse().unwrap(),
        egress_interface: egress_interface.to_owned(),
    })
}

fn one_to_one() -> NatRule {
    NatRule::OneToOne(OneToOneNat {
        ip_id: ResourceId::new(),
        vm_id: ResourceId::new(),
        vpc_id: ResourceId::new(),
        public_address: "10.10.40.101".parse().unwrap(),
        private_address: "172.16.7.5".parse().unwrap(),
        vrf_id: 1003,
        public_interface: "vmbr0.40".to_owned(),
    })
}

#[test]
fn empty_rules_render_an_empty_table() {
    // No rules: the table still exists with both chains (base chains without
    // rules are valid nft — same shape as `/etc/nftables.conf`), so applying an
    // empty `nat_rules` clears any previous egress state instead of leaving it.
    assert_eq!(
        render_nft(&[]),
        "destroy table inet nephos
table inet nephos {
    chain guard {
        type filter hook forward priority 0;
    }
    chain post {
        type nat hook postrouting priority 100;
    }
}
"
    );
}

#[test]
fn one_subnet_matches_the_reference() {
    let rendered = render_nft(&[lab_snat()]);
    let fixture = include_str!("fixtures/one_subnet.nft");
    // The file first destroys the table (the spec: "first deletes and re-creates
    // the table"); everything after that line is the reference's step-3 block,
    // copied verbatim into `fixtures/one_subnet.nft`.
    let (destroy, table) = rendered
        .split_once('\n')
        .expect("rendered text without a newline");
    assert_eq!(destroy, "destroy table inet nephos");
    assert_eq!(table, fixture);
    // The guard blocks exactly the five ranges of the reference.
    assert_eq!(
        GUARDED,
        &[
            "10.0.0.0/8",
            "172.16.0.0/12",
            "192.168.0.0/16",
            "100.64.0.0/10",
            "169.254.0.0/16"
        ]
    );
}

#[test]
fn two_vpcs_sorted_and_stable() {
    let first = snat(1001, "172.16.4.0", "vrf_a", "vmbr0.98", "198.51.100.10");
    let second = snat(1002, "172.16.5.0", "vrf_b", "vmbr1.98", "198.51.100.11");
    // Same VRF, smaller subnet: the sort key is (vrf_id, subnet), so this rule
    // renders before `first` even though it is listed after it.
    let third = snat(1001, "172.16.3.0", "vrf_a", "vmbr0.98", "198.51.100.10");
    let rules = vec![second, first.clone(), third.clone()];

    // Sorted by (vrf_id, subnet): 1001/172.16.3.0, 1001/172.16.4.0, 1002/172.16.5.0.
    let text = render_nft(&rules);
    let positions = ["172.16.3.0", "172.16.4.0", "172.16.5.0"]
        .map(|subnet| text.find(subnet).expect("subnet missing from the text"));
    assert!(
        positions.windows(2).all(|w| w[0] < w[1]),
        "{positions:?} in {text}"
    );

    // The same rules in any other input order render the same text.
    let mut reversed = rules.clone();
    reversed.reverse();
    assert_eq!(text, render_nft(&reversed));
    let mut rotated = rules.clone();
    rotated.rotate_left(1);
    assert_eq!(text, render_nft(&rotated));
}

#[test]
fn one_to_one_rules_are_ignored() {
    // Alone, a OneToOne rule renders nothing but the empty table (phase 2, #58).
    assert_eq!(render_nft(&[one_to_one()]), render_nft(&[]));
    // Mixed in, it leaves the egress rendering untouched — in either position.
    let egress = lab_snat();
    let alone = render_nft(std::slice::from_ref(&egress));
    assert_eq!(render_nft(&[one_to_one(), egress.clone()]), alone);
    assert_eq!(render_nft(&[egress, one_to_one()]), alone);
}

// ---------------------------------------------------------------------------
// The egress NAT plane (`egress/plane.rs`): check → load → store against a
// fake host — no nftables is touched.
// ---------------------------------------------------------------------------

/// A plane over a temp-dir data plane holding `stored` (when given), with
/// `responses` queued for the host commands. The `TempDir` must outlive the
/// plane; the caller keeps it.
fn nat_plane(
    stored: Option<&str>,
    responses: impl IntoIterator<Item = Result<Output, HostError>>,
) -> (EgressPlane<FileDataPlane, FakeHost>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let inner = FileDataPlane::new(dir.path().to_owned());
    if let Some(text) = stored {
        inner
            .apply(ConfigSection::NatRules, text, &empty_config())
            .unwrap();
    }
    (EgressPlane::with_host(inner, FakeHost::new(responses)), dir)
}

/// One `nft` call as the fake host records it: the text travels on stdin,
/// never in the command line.
fn nft_call(args: &[&str], stdin: Option<&str>) -> HostCall {
    HostCall {
        program: "nft".to_owned(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        stdin: stdin.map(|text| text.as_bytes().to_vec()),
    }
}

/// `nft list table inet nephos` — the liveness check `current` runs.
fn list_table_call() -> HostCall {
    nft_call(&["list", "table", "inet", "nephos"], None)
}

/// `sysctl -w net.ipv4.ip_forward=1` — the forwarding prerequisite the plane
/// runs before the rules load (#445).
fn forwarding_call() -> HostCall {
    HostCall {
        program: "sysctl".to_owned(),
        args: ["-w", "net.ipv4.ip_forward=1"].map(String::from).to_vec(),
        stdin: None,
    }
}

/// The exact output `sysctl -w` prints on success (real format: `key = value`).
fn forwarding_on() -> Result<Output, HostError> {
    Ok(ok("net.ipv4.ip_forward = 1\n"))
}

/// The apply ensures IPv4 forwarding first — the reference's step 1, needed
/// because Debian guests ship with it off (#445) — then runs the check, the
/// load, and only then stores, so `current` matches the host.
#[test]
fn apply_checks_then_loads_then_stores() {
    let rules = vec![lab_snat()];
    let text = render_nft(&rules);
    let rendered = serde_json::to_string_pretty(&rules).unwrap();
    let (plane, dir) = nat_plane(None, [forwarding_on(), Ok(ok("")), Ok(ok(""))]);
    plane
        .apply(ConfigSection::NatRules, &rendered, &empty_config())
        .unwrap();

    assert_eq!(
        plane.host().calls(),
        [
            forwarding_call(),
            nft_call(&["-c", "-f", "-"], Some(&text)),
            nft_call(&["-f", "-"], Some(&text)),
        ]
    );
    // The store happened last, with the section text as rendered.
    let observer = FileDataPlane::new(dir.path().to_owned());
    assert_eq!(
        observer
            .current(ConfigSection::NatRules, &empty_config())
            .unwrap()
            .as_deref(),
        Some(rendered.as_str())
    );
}

/// The forwarding prerequisite gates the load: with `nat_rules` present
/// `sysctl -w net.ipv4.ip_forward=1` runs first (the sequence above asserts
/// it); when `sysctl` itself fails, the apply reports it, no `nft` command
/// runs, and nothing is stored — the host keeps the previous ruleset.
#[test]
fn a_failing_forwarding_step_loads_nothing() {
    let rules = vec![lab_snat()];
    let rendered = serde_json::to_string_pretty(&rules).unwrap();
    let failed = Err(HostError::Failed {
        program: "sysctl".to_owned(),
        code: 1,
        stderr: "sysctl: cannot stat /proc/sys/net/ipv4/ip_forward: Permission denied\n".to_owned(),
    });
    let (plane, dir) = nat_plane(None, [failed]);
    let error = plane
        .apply(ConfigSection::NatRules, &rendered, &empty_config())
        .unwrap_err();
    assert!(matches!(
        error,
        DataPlaneError::Host(HostError::Failed { .. })
    ));
    assert_eq!(plane.host().calls(), [forwarding_call()]);
    let observer = FileDataPlane::new(dir.path().to_owned());
    assert_eq!(
        observer
            .current(ConfigSection::NatRules, &empty_config())
            .unwrap(),
        None
    );
}

/// No rules: no egress to forward for, so no `sysctl` runs — the empty table
/// still loads and clears any previous egress state.
#[test]
fn empty_rules_do_not_touch_forwarding() {
    let empty = render_nft(&[]);
    let (plane, _dir) = nat_plane(None, [Ok(ok("")), Ok(ok(""))]);
    plane
        .apply(ConfigSection::NatRules, "[]", &empty_config())
        .unwrap();
    assert_eq!(
        plane.host().calls(),
        [
            nft_call(&["-c", "-f", "-"], Some(&empty)),
            nft_call(&["-f", "-"], Some(&empty)),
        ],
        "no sysctl may run for empty nat_rules"
    );
}

/// A failing check loads nothing and stores nothing; a failing load likewise
/// stores nothing. The error reaches the cycle, and the host keeps running
/// the previous ruleset.
#[test]
fn a_failing_check_loads_nothing_and_stores_nothing() {
    let rules = vec![lab_snat()];
    let text = render_nft(&rules);
    let rendered = serde_json::to_string_pretty(&rules).unwrap();
    let failed = || -> Result<Output, HostError> {
        Err(HostError::Failed {
            program: "nft".to_owned(),
            code: 1,
            stderr: "syntax error, expected ...".to_owned(),
        })
    };

    // The check fails: no load ran, nothing was stored.
    let (plane, dir) = nat_plane(None, [forwarding_on(), failed()]);
    let error = plane
        .apply(ConfigSection::NatRules, &rendered, &empty_config())
        .unwrap_err();
    assert!(matches!(
        error,
        DataPlaneError::Host(HostError::Failed { .. })
    ));
    assert_eq!(
        plane.host().calls(),
        [forwarding_call(), nft_call(&["-c", "-f", "-"], Some(&text))]
    );
    let observer = FileDataPlane::new(dir.path().to_owned());
    assert_eq!(
        observer
            .current(ConfigSection::NatRules, &empty_config())
            .unwrap(),
        None
    );

    // The check passes but the load fails: same promise — nothing stored.
    let (plane, dir) = nat_plane(None, [forwarding_on(), Ok(ok("")), failed()]);
    let error = plane
        .apply(ConfigSection::NatRules, &rendered, &empty_config())
        .unwrap_err();
    assert!(matches!(
        error,
        DataPlaneError::Host(HostError::Failed { .. })
    ));
    assert_eq!(
        plane.host().calls(),
        [
            forwarding_call(),
            nft_call(&["-c", "-f", "-"], Some(&text)),
            nft_call(&["-f", "-"], Some(&text)),
        ]
    );
    let observer = FileDataPlane::new(dir.path().to_owned());
    assert_eq!(
        observer
            .current(ConfigSection::NatRules, &empty_config())
            .unwrap(),
        None
    );
}

/// `current` returns the stored text only while `nft list table inet nephos`
/// succeeds. A table wiped by a reboot — the list command fails — counts as
/// not in place, so the next cycle re-applies; with nothing stored, no host
/// command runs at all.
#[test]
fn missing_table_counts_as_not_in_place() {
    let rules = vec![lab_snat()];
    let rendered = serde_json::to_string_pretty(&rules).unwrap();

    // The table is there: the stored text stands, after the liveness check.
    let (plane, _dir) = nat_plane(Some(&rendered), [Ok(ok("table inet nephos {\n}\n"))]);
    assert_eq!(
        plane
            .current(ConfigSection::NatRules, &empty_config())
            .unwrap()
            .as_deref(),
        Some(rendered.as_str())
    );
    assert_eq!(plane.host().calls(), [list_table_call()]);

    // A reboot wiped the in-kernel table: the list fails ⇒ `Ok(None)`.
    let gone = Err(HostError::Failed {
        program: "nft".to_owned(),
        code: 1,
        stderr: "Could not open file ...: No such file or directory\n".to_owned(),
    });
    let (plane, _dir) = nat_plane(Some(&rendered), [gone]);
    assert_eq!(
        plane
            .current(ConfigSection::NatRules, &empty_config())
            .unwrap(),
        None
    );
    assert_eq!(plane.host().calls(), [list_table_call()]);

    // Nothing stored: no host command runs.
    let (plane, _dir) = nat_plane(None, []);
    assert_eq!(
        plane
            .current(ConfigSection::NatRules, &empty_config())
            .unwrap(),
        None
    );
    assert_eq!(plane.host().calls(), []);
}

/// Every section that is not `nat_rules` reaches `inner` untouched — no `nft`
/// command runs and the stored text round-trips, exactly like `GatewayPlane`.
#[test]
fn other_sections_pass_through() {
    let (plane, dir) = nat_plane(None, []);
    let routes = stored(&[route(1001)]);
    plane
        .apply(ConfigSection::VrfRoutes, &routes, &empty_config())
        .unwrap();
    assert_eq!(plane.host().calls(), []);
    assert_eq!(
        plane
            .current(ConfigSection::VrfRoutes, &empty_config())
            .unwrap()
            .as_deref(),
        Some(routes.as_str())
    );
    // The store went to `inner`, not to the plane.
    let observer = FileDataPlane::new(dir.path().to_owned());
    assert_eq!(
        observer
            .current(ConfigSection::VrfRoutes, &empty_config())
            .unwrap()
            .as_deref(),
        Some(routes.as_str())
    );
}
