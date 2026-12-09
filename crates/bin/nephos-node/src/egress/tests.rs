//! Golden tests for the VRF egress route plane: the exact batch text and the
//! exact `ip` commands, against a fake host (no route is touched).

use nephos_proto::{ConfigSection, VPC_MTU, VrfEgressRoute};

use super::routes::{RoutePlane, route_batch};
use crate::dataplane::{DataPlane, FileDataPlane};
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
    inner.apply(ConfigSection::VrfRoutes, stored).unwrap();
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

/// The reference proves one default route per VRF out of the egress device;
/// this is the batch line it becomes.
#[test]
fn one_route_matches_the_reference() {
    assert_eq!(
        route_batch(&[], &[route(1001)]),
        "route replace default via 198.51.100.1 dev vmbr1.98 src 198.51.100.10 mtu 1450 table 1001\n"
    );
}

/// A VPC that left the config gets its `route del` — after the plane checked
/// the table still holds the route, so the del cannot fail the batch.
#[test]
fn removed_vpc_gets_deleted() {
    let kept = route(1001);
    let removed = route(1002);

    // The pure contract: a previous route whose vrf_id is not wanted renders
    // its `route del` before the replacements.
    let batch = "route del default table 1002\nroute replace default via 198.51.100.1 dev vmbr1.98 src 198.51.100.10 mtu 1450 table 1001\n";
    assert_eq!(
        route_batch(
            &[kept.clone(), removed.clone()],
            std::slice::from_ref(&kept),
        ),
        batch
    );

    // Through the plane: the table still holds the removed route, so the del
    // is kept, and the batch is the golden text above.
    let both = stored(&[kept.clone(), removed]);
    let one = stored(&[kept]);
    let (plane, dir) = route_plane(
        &both,
        [
            // `ip route show table 1002 default`: the route is still there.
            Ok(ok("default via 198.51.100.1 dev vmbr1.98 proto static\n")),
            // The batch itself.
            Ok(ok("")),
        ],
    );
    plane.apply(ConfigSection::VrfRoutes, &one).unwrap();

    assert_eq!(
        plane.host().calls(),
        [
            show_call("1002"),
            HostCall {
                program: "ip".to_owned(),
                args: vec!["-force".to_owned(), "-batch".to_owned(), "-".to_owned()],
                stdin: Some(batch.as_bytes().to_vec()),
            },
        ]
    );

    // The stored config advanced to the new one.
    let observer = FileDataPlane::new(dir.path().to_owned());
    assert_eq!(
        observer
            .current(ConfigSection::VrfRoutes)
            .unwrap()
            .as_deref(),
        Some(one.as_str())
    );
}

/// Unchanged routes render `replace` only — never a `del` — and the batch is
/// sorted by vrf_id whatever order the lists came in.
#[test]
fn unchanged_routes_render_replace_only() {
    let a = route(1001);
    let b = route(1002);

    // The pure contract: same lists in, same batch out, sorted by vrf_id,
    // with no `del` at all.
    let expected = "route replace default via 198.51.100.1 dev vmbr1.98 src 198.51.100.10 mtu 1450 table 1001\nroute replace default via 198.51.100.1 dev vmbr1.98 src 198.51.100.10 mtu 1450 table 1002\n";
    assert_eq!(
        route_batch(&[a.clone(), b.clone()], &[a.clone(), b.clone()]),
        expected
    );
    assert_eq!(route_batch(&[b.clone(), a.clone()], &[b, a]), expected);

    // Through the plane: an unchanged config runs exactly one batch — the
    // replaces — with no liveness checks and no dels.
    let rendered = stored(&[route(1001), route(1002)]);
    let (plane, _dir) = route_plane(&rendered, [Ok(ok(""))]);
    plane.apply(ConfigSection::VrfRoutes, &rendered).unwrap();
    assert_eq!(
        plane.host().calls(),
        [HostCall {
            program: "ip".to_owned(),
            args: vec!["-force".to_owned(), "-batch".to_owned(), "-".to_owned()],
            stdin: Some(expected.as_bytes().to_vec()),
        }]
    );
}

/// `current` returns the stored text only while the host shows the wanted
/// default route; a missing route — or a table the kernel no longer knows —
/// counts as not in place, so the cycle applies again.
#[test]
fn missing_route_counts_as_not_in_place() {
    let rendered = stored(&[route(1001)]);

    // The table shows the route: the stored text stands.
    let (plane, _dir) = route_plane(
        &rendered,
        [Ok(ok(
            "default via 198.51.100.1 dev vmbr1.98 proto static src 198.51.100.10 mtu 1450\n",
        ))],
    );
    assert_eq!(
        plane.current(ConfigSection::VrfRoutes).unwrap().as_deref(),
        Some(rendered.as_str())
    );

    // The table shows no default: missing, not in place.
    let (plane, _dir) = route_plane(&rendered, [Ok(ok(""))]);
    assert_eq!(plane.current(ConfigSection::VrfRoutes).unwrap(), None);
    assert_eq!(plane.host().calls(), [show_call("1001")]);

    // The kernel no longer knows the table — the VRF is gone and `ip` exits
    // 2: also missing, not an error.
    let (plane, _dir) = route_plane(&rendered, [table_gone()]);
    assert_eq!(plane.current(ConfigSection::VrfRoutes).unwrap(), None);
}
