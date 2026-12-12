//! Check for a completed iputils duplicate-address probe before accepting its output.

use std::fs;
use std::io;
use std::process::{Command, Output};

use super::{COMMAND_TIMEOUT, run_command};

pub(super) fn run(args: &[&str]) -> io::Result<Output> {
    let trace = tempfile::NamedTempFile::new()?;
    let mut command = Command::new("/usr/bin/strace");
    command
        .args([
            "--kill-on-exit",
            "-q",
            "--trace=?signalfd,signalfd4,timerfd_create,read",
            "--raw=read",
            "-o",
        ])
        .arg(trace.path())
        .args(["--", "/usr/bin/arping"])
        .args(args)
        .env("LC_ALL", "C");
    let (output, _) = run_command(command, None, COMMAND_TIMEOUT)?;

    // Stderr and other exit codes already rule out a conclusive DAD result.
    if let Some(status @ (0 | 1)) = output.status.code()
        && output.stderr.is_empty()
    {
        verify_completion(&fs::read_to_string(trace.path())?, status)?;
    }

    Ok(output)
}

fn verify_completion(trace: &str, status: i32) -> io::Result<()> {
    let incomplete = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "arping did not provide evidence of a completed probe",
        )
    };
    let exit_marker = format!("+++ exited with {status} +++");
    if trace.lines().last() != Some(exit_marker.as_str()) {
        return Err(incomplete());
    }

    // Join syscall results by numeric descriptor. Resolving /proc/PID/fd
    // symlinks can fail after iputils drops capabilities. Raw reads also
    // avoid decoding the tracee's buffers.
    let mut calls = trace.lines();
    let signal_fd = calls
        .find(|line| line.starts_with("signalfd4(") || line.starts_with("signalfd("))
        .and_then(returned_fd)
        .ok_or_else(incomplete)?;
    // iputils creates the receive interval timer before its overall deadline timer.
    let mut timers = calls
        .clone()
        .filter(|line| line.starts_with("timerfd_create("));
    let interval_fd = timers.next().and_then(returned_fd).ok_or_else(incomplete)?;
    let deadline_fd = timers.next().and_then(returned_fd).ok_or_else(incomplete)?;
    if timers.next().is_some()
        || signal_fd == interval_fd
        || signal_fd == deadline_fd
        || interval_fd == deadline_fd
    {
        return Err(incomplete());
    }

    let mut interval_elapsed = false;
    for line in calls {
        let Some((fd, result)) = traced_read(line) else {
            continue;
        };
        if fd == signal_fd {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "arping consumed a termination signal",
            ));
        }
        interval_elapsed |= fd == interval_fd && result == Some("0x8");
    }
    // A reply is conclusive immediately. For the fixed one-packet probe,
    // iputils finishes normally after reading the interval timer.
    if status == 0 && !interval_elapsed {
        return Err(incomplete());
    }
    Ok(())
}

fn returned_fd(line: &str) -> Option<u32> {
    line.rsplit_once(" = ")?.1.parse().ok()
}

fn traced_read(line: &str) -> Option<(u32, Option<&str>)> {
    let (fd, rest) = line.strip_prefix("read(")?.split_once(',')?;
    let fd = u32::from_str_radix(fd.strip_prefix("0x")?, 16).ok()?;
    Some((fd, rest.rsplit_once(" = ").map(|(_, result)| result)))
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use nephos_proto::ArpProbeTarget;

    use super::*;
    use crate::arp_probe::{ProbeError, probe_address};
    use crate::host::{FakeHost, HostError, Output};

    const SETUP: &str = "read(0x4, 0x1234, 0x340) = 0x340\n\
        signalfd4(-1, 0x1234, 8, 0) = 4\n\
        timerfd_create(CLOCK_MONOTONIC, 0) = 5\n\
        timerfd_create(CLOCK_MONOTONIC, 0) = 6\n";
    const INTERVAL_READ: &str = "read(0x5, 0x1234, 0x8) = 0x8\n";
    const SIGNAL_READ: &str = "read(0x4, 0x1234, 0x80) = 0x80\n";
    const EXIT_ZERO: &str = "+++ exited with 0 +++\n";

    fn report_no_reply_summary(trace: &str) -> Result<nephos_proto::ArpProbeResult, ProbeError> {
        // Debian 13 prints this same summary whether the timer fired or SIGTERM
        // ended the probe after sending. No diagnostic appears on stderr.
        let response = verify_completion(trace, 0)
            .map(|()| Output {
                success: true,
                stdout: "Sent 1 probes (1 broadcast(s))\nReceived 0 response(s)\n".to_owned(),
                stderr: String::new(),
            })
            .map_err(|source| HostError::Spawn {
                program: "arping".to_owned(),
                source,
            });
        let target = ArpProbeTarget {
            ip_id: "01936f8a-0000-7000-8000-000000000009".parse().unwrap(),
            address: Ipv4Addr::new(192, 0, 2, 5),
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

    #[test]
    fn arping_uses_numeric_descriptors_when_procfs_cannot_resolve_them() {
        let complete = format!("{SETUP}{INTERVAL_READ}{EXIT_ZERO}");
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
    fn arping_requires_trace_evidence_before_reporting_no_conflict() {
        for trace in [
            String::new(),
            format!("{INTERVAL_READ}{EXIT_ZERO}"), // Signalfd creation unavailable.
            format!("{SETUP}{INTERVAL_READ}"),     // Truncated trace.
            format!("{SETUP}{EXIT_ZERO}"),
            format!("{SETUP}read(0x6, 0x1234, 0x8) = 0x8\n{EXIT_ZERO}"),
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
        let trace = format!("{SETUP}+++ exited with 1 +++\n");
        assert!(verify_completion(&trace, 1).is_ok());
    }
}
