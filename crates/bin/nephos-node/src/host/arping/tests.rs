//! Replay arping output and syscall traces through the host probe runner.

use std::net::Ipv4Addr;

use nephos_proto::ArpProbeTarget;

use super::*;
use crate::arp_probe::{ProbeError, probe_address};
use crate::host::{FakeHost, HostError, RealHost};

const SETUP: &str = "0.000000000 read(0x4, 0x1234, 0x340) = 0x340\n\
    0.001081967 signalfd4(-1, [INT QUIT TERM], 8, 0) = 4\n\
    0.000114424 timerfd_create(CLOCK_MONOTONIC, 0) = 5\n\
    0.000075081 timerfd_settime(5, 0, {it_interval={tv_sec=2, tv_nsec=0}, it_value={tv_sec=2, tv_nsec=0}}, NULL) = 0\n\
    0.000102734 timerfd_create(CLOCK_MONOTONIC, 0) = 6\n\
    0.000086572 timerfd_settime(6, 0, {it_interval={tv_sec=3, tv_nsec=0}, it_value={tv_sec=3, tv_nsec=0}}, NULL) = 0\n";
const SEND: &str = "0.000097823 sendto(3, \"\"..., 28, 0, {sa_family=AF_PACKET, \
    sll_protocol=htons(ETH_P_ARP), sll_ifindex=if_nametoindex(\"probe0\"), sll_hatype=ARPHRD_ETHER, \
    sll_pkttype=PACKET_HOST, sll_halen=6, sll_addr=[0xff, 0xff, 0xff, 0xff, 0xff, 0xff]}, 20) = 28\n";
const POLL: &str = "0.000156547 poll([...], 4, -1)     = 1 ([...])\n";
const INTERVAL_READ: &str = "1.999425154 read(0x5, 0x1234, 0x8) = 0x8\n";
const SIGNAL_READ: &str = "0.100000000 read(0x4, 0x1234, 0x80) = 0x80\n";
const EXIT_ZERO: &str = "0.000138814 +++ exited with 0 +++\n";
const NO_REPLY: &str = "ARPING 10.10.40.5 from 0.0.0.0 probe0\n\
    Sent 1 probes (1 broadcast(s))\nReceived 0 response(s)\n";
const PROBE_ARGS: &[&str] = &[
    "-D",
    "-c",
    "1",
    "-i",
    "2",
    "-w",
    "3",
    "-I",
    "probe0",
    "--",
    "10.10.40.5",
];

fn report_probe(
    args: &[&str],
    run: impl FnOnce(&[&str]) -> io::Result<Output>,
) -> Result<nephos_proto::ArpProbeResult, ProbeError> {
    let response = RealHost.run_with_arping("arping", args, None, run);
    let target = ArpProbeTarget {
        ip_id: "01936f8a-0000-7000-8000-000000000009".parse().unwrap(),
        address: Ipv4Addr::new(10, 10, 40, 5),
        interface: "probe0".to_owned(),
        interval_seconds: 30,
    };
    let outcome = probe_address(
        &FakeHost::new([response]),
        &target.interface,
        target.address,
    );
    outcome.into_report(&target)
}

fn fake_command(path: &Path, trace: &str, finish: &str) -> Command {
    // Debian 13 can print the same clean summary on normal exit and SIGTERM.
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(format!(
            r#"printf '%s' "$1" > "$2" && printf '%s' "$3" && {finish}"#
        ))
        .arg("fake-arping")
        .arg(trace)
        .arg(path)
        .arg(NO_REPLY);
    command
}

fn report_no_reply_summary(trace: &str) -> Result<nephos_proto::ArpProbeResult, ProbeError> {
    report_probe(PROBE_ARGS, |_| {
        run_traced(COMMAND_TIMEOUT, |path| fake_command(path, trace, "exit 0"))
    })
}

#[test]
fn mutated_probe_execution_fails_closed() {
    let trace = format!("{SETUP}{INTERVAL_READ}{EXIT_ZERO}");
    let timed_out = report_probe(PROBE_ARGS, |_| {
        run_traced(Duration::from_millis(100), |path| {
            fake_command(path, &trace, "exec /bin/sleep 30")
        })
    });
    assert!(
        matches!(timed_out, Err(ProbeError::Host(HostError::Spawn { source, .. }))
        if source.kind() == io::ErrorKind::TimedOut)
    );

    let directory = tempfile::tempdir().unwrap();
    let missing_program = report_probe(PROBE_ARGS, |_| {
        run_traced(COMMAND_TIMEOUT, |_| {
            Command::new(directory.path().join("missing"))
        })
    });
    assert!(
        matches!(missing_program, Err(ProbeError::Host(HostError::Spawn { source, .. }))
        if source.kind() == io::ErrorKind::NotFound)
    );

    let failed = report_probe(PROBE_ARGS, |_| {
        run_traced(COMMAND_TIMEOUT, |path| fake_command(path, &trace, "exit 2"))
    });
    assert!(matches!(
        failed,
        Err(ProbeError::Host(HostError::Failed { code: 2, .. }))
    ));

    let mut args = PROBE_ARGS.to_vec();
    args[2] = "2";
    let rejected = report_probe(&args, |_| panic!("ran tampered arping arguments"));
    assert!(
        matches!(rejected, Err(ProbeError::Host(HostError::Spawn { source, .. }))
        if source.kind() == io::ErrorKind::InvalidInput)
    );
}

#[test]
fn arping_uses_numeric_descriptors_when_procfs_cannot_resolve_them() {
    let complete = format!("{SETUP}{SEND}{POLL}{INTERVAL_READ}{EXIT_ZERO}");
    assert!(!report_no_reply_summary(&complete).unwrap().conflict);

    for interval_read in ["", INTERVAL_READ] {
        let interrupted = format!("{SETUP}{SIGNAL_READ}{interval_read}{EXIT_ZERO}");
        let error = report_no_reply_summary(&interrupted).unwrap_err();
        assert!(
            matches!(error, ProbeError::Host(HostError::Spawn { source, .. })
            if source.kind() == io::ErrorKind::Interrupted)
        );
    }
}

#[test]
fn delayed_send_to_occupied_peer_cannot_report_no_conflict() {
    // Trace captured with Debian 13 arping on isolated veth peers. The peer
    // answered in about 100 ms without injection. Delaying AF_PACKET sendto
    // by 2150 ms let the two-second interval expire before the packet went out.
    // Remove strace's injection annotation to match the production trace.
    let trace = format!(
        "{SETUP}{SEND}2.150256739 poll([...], 4, -1)     = 1 ([...])\n\
         0.000105153 read(0x5, 0x1234, 0x8) = 0x8\n{EXIT_ZERO}"
    );
    let error = report_no_reply_summary(&trace).unwrap_err();
    assert!(
        matches!(error, ProbeError::Host(HostError::Spawn { source, .. })
            if source.kind() == io::ErrorKind::InvalidData)
    );
}

#[test]
fn arping_requires_trace_evidence_before_reporting_no_conflict() {
    for trace in [
        String::new(),
        format!("{INTERVAL_READ}{EXIT_ZERO}"), // Signalfd creation unavailable.
        format!("{SETUP}{SEND}{POLL}{INTERVAL_READ}"), // Truncated trace.
        format!("{SETUP}{SEND}{INTERVAL_READ}{EXIT_ZERO}"), // No post-send poll.
        format!("{SETUP}{POLL}{INTERVAL_READ}{EXIT_ZERO}"), // No successful send.
        format!("{SETUP}{SEND}{POLL}{EXIT_ZERO}"),
        format!("{SETUP}{EXIT_ZERO}"),
        format!("{SETUP}{SEND}{POLL}1.999425154 read(0x6, 0x1234, 0x8) = 0x8\n{EXIT_ZERO}"),
    ] {
        let error = report_no_reply_summary(&trace).unwrap_err();
        assert!(
            matches!(error, ProbeError::Host(HostError::Spawn { source, .. })
            if source.kind() == io::ErrorKind::InvalidData)
        );
    }
}

#[test]
fn arping_accepts_a_reply_before_the_interval_elapses() {
    let trace = format!("{SETUP}0.100000000 +++ exited with 1 +++\n");
    assert!(verify_completion(&trace, 1).is_ok());
}
