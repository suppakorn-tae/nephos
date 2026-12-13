//! Exercise ARP classification and report conversion with a scripted host.

use std::io;

use crate::host::{FakeHost, HostCall, RealHost};

use super::*;

const INTERFACE: &str = "vmbr0.40";
const ADDRESS: Ipv4Addr = Ipv4Addr::new(10, 10, 40, 5);
const NO_REPLY: &str = "ARPING 10.10.40.5 from 0.0.0.0 vmbr0.40\n\
    Sent 1 probes (1 broadcast(s))\nReceived 0 response(s)\n";
const REPLY: &str = "ARPING 10.10.40.5 from 0.0.0.0 vmbr0.40\n\
    Unicast reply from 10.10.40.5 [02:00:00:00:00:AB]  0.512ms\n\
    Sent 1 probes (1 broadcast(s))\nReceived 1 response(s)\n";

fn target() -> ArpProbeTarget {
    ArpProbeTarget {
        ip_id: "01936f8a-0000-7000-8000-000000000009".parse().unwrap(),
        address: ADDRESS,
        interface: INTERFACE.to_owned(),
        interval_seconds: 30,
    }
}

#[test]
fn reply_reports_conflict_with_the_sender_mac() {
    let host = FakeHost::arping(false, REPLY, "");
    let outcome = probe_address(&host, INTERFACE, ADDRESS);
    assert!(matches!(&outcome, ProbeOutcome::Replied { mac }
        if mac.as_deref() == Some("02:00:00:00:00:ab")));
    assert_eq!(
        outcome.into_report(&target()).unwrap(),
        ArpProbeResult {
            ip_id: target().ip_id,
            address: ADDRESS,
            interface: INTERFACE.to_owned(),
            conflict: true,
            answered_by: Some("02:00:00:00:00:ab".to_owned()),
        }
    );
    assert_eq!(
        host.calls(),
        [HostCall {
            program: "arping".to_owned(),
            args: [
                "-D",
                "-c",
                "1",
                "-i",
                "2",
                "-w",
                "3",
                "-I",
                INTERFACE,
                "--",
                "10.10.40.5"
            ]
            .map(str::to_owned)
            .to_vec(),
            stdin: None,
        }]
    );
}

#[test]
fn reply_without_a_parseable_mac_still_reports_conflict() {
    let host = FakeHost::arping(false, &REPLY.replace("02:00:00:00:00:AB", "unknown"), "");
    let outcome = probe_address(&host, INTERFACE, ADDRESS);
    assert!(matches!(outcome, ProbeOutcome::Replied { mac: None }));
    let result = outcome.into_report(&target()).unwrap();
    assert!(result.conflict);
    assert_eq!(result.answered_by, None);
}

#[test]
fn matching_reply_with_no_successful_send_still_reports_conflict() {
    let stdout = REPLY.replace("Unicast reply", "Broadcast request").replace(
        "Sent 1 probes (1 broadcast(s))",
        "Sent 0 probes (0 broadcast(s))",
    );
    let host = FakeHost::arping(false, &stdout, "");
    let result = probe_address(&host, INTERFACE, ADDRESS)
        .into_report(&target())
        .unwrap();
    assert!(result.conflict);
}

#[test]
fn completed_probe_without_a_reply_reports_no_conflict() {
    let host = FakeHost::arping(true, NO_REPLY, "");
    let outcome = probe_address(&host, INTERFACE, ADDRESS);
    assert!(matches!(outcome, ProbeOutcome::NoReply));
    assert_eq!(
        outcome.into_report(&target()).unwrap(),
        ArpProbeResult {
            ip_id: target().ip_id,
            address: ADDRESS,
            interface: INTERFACE.to_owned(),
            conflict: false,
            answered_by: None,
        }
    );
}

#[test]
fn host_errors_never_produce_a_report() {
    for error in [
        HostError::Spawn {
            program: "arping".to_owned(),
            source: io::Error::from(io::ErrorKind::NotFound),
        },
        HostError::Spawn {
            program: "arping".to_owned(),
            source: io::Error::from(io::ErrorKind::TimedOut),
        },
        HostError::Failed {
            program: "arping".to_owned(),
            code: 2,
            stderr: "socket: Operation not permitted".to_owned(),
        },
        HostError::Failed {
            program: "arping".to_owned(),
            code: 143,
            stderr: String::new(),
        },
    ] {
        let host = FakeHost::new([Err(error)]);
        let outcome = probe_address(&host, INTERFACE, ADDRESS);
        assert!(matches!(
            &outcome,
            ProbeOutcome::Error {
                kind: ProbeError::Host(_)
            }
        ));
        assert!(matches!(
            outcome.into_report(&target()),
            Err(ProbeError::Host(_))
        ));
    }
}

#[test]
fn inconclusive_tool_output_never_produces_a_report() {
    for host in [
        FakeHost::arping(true, "Interface \"lo\" is not ARPable\n", ""),
        FakeHost::arping(
            true,
            "Sent 0 probes (0 broadcast(s))\nReceived 0 response(s)\n",
            "",
        ),
        FakeHost::arping(true, NO_REPLY, "recvfrom: Network is down\n"),
        FakeHost::arping(false, "", "timerfd_create failed\n"),
        FakeHost::arping(false, NO_REPLY, ""),
        FakeHost::arping(true, REPLY, ""),
    ] {
        let outcome = probe_address(&host, INTERFACE, ADDRESS);
        assert!(matches!(
            outcome.into_report(&target()),
            Err(ProbeError::Inconclusive { .. })
        ));
    }
}

#[test]
fn mutated_probe_transcripts_fail_closed() {
    for (case, status, stdout) in [
        ("truncated summary", true, NO_REPLY.trim_end().to_owned()),
        (
            "malformed send summary",
            true,
            NO_REPLY.replace("(1 broadcast(s))", "(send failed)"),
        ),
        (
            "truncated reply breakdown",
            false,
            REPLY.replace("response(s)", "response(s) (1 request(s)"),
        ),
        (
            "conflicting response summaries",
            true,
            format!("{NO_REPLY}Received 1 response(s)\n"),
        ),
        (
            "nonzero response count on a successful exit",
            true,
            NO_REPLY.replace("Received 0", "Received 1"),
        ),
        (
            "wrong probe target",
            true,
            NO_REPLY.replace("10.10.40.5", "10.10.40.6"),
        ),
        (
            "wrong reply sender",
            false,
            REPLY.replace("from 10.10.40.5", "from 10.10.40.6"),
        ),
    ] {
        let host = FakeHost::arping(status, &stdout, "");
        let outcome = probe_address(&host, INTERFACE, ADDRESS);
        assert!(
            matches!(
                outcome.into_report(&target()),
                Err(ProbeError::Inconclusive { .. })
            ),
            "accepted {case}"
        );
    }
}

#[test]
fn invalid_interfaces_are_rejected_without_running_the_tool() {
    let host = FakeHost::new([]);
    for interface in ["", "-q", "vmbr0.40 eth0", "vmbr0.1234567890", "..", "a\0b"] {
        assert!(matches!(
            probe_address(&host, interface, ADDRESS),
            ProbeOutcome::Error {
                kind: ProbeError::InvalidInterface
            }
        ));
    }
    assert!(host.calls().is_empty());
}

#[test]
fn rejects_non_probe_arping_invocations_before_spawn() {
    let args = [
        "-D",
        "-c",
        "1",
        "-i",
        "2",
        "-w",
        "3",
        "-I",
        "vmbr0.40",
        "--",
        "10.10.40.5",
    ];
    let mut extra = args.to_vec();
    extra.push("-U");
    let mut wrong_mode = args;
    wrong_mode[0] = "-U";
    let mut wrong_interface = args;
    wrong_interface[8] = "-V";
    let mut wrong_target = args;
    wrong_target[10] = "example.com";
    for (args, stdin) in [
        (&["-V"][..], None),
        (&extra[..], None),
        (&wrong_mode[..], None),
        (&wrong_interface[..], None),
        (&wrong_target[..], None),
        (&args[..], Some(&b""[..])),
    ] {
        let error = RealHost.run("arping", args, stdin).unwrap_err();
        assert!(matches!(error, HostError::Spawn { program, source }
            if program == "arping" && source.kind() == io::ErrorKind::InvalidInput));
    }
}
