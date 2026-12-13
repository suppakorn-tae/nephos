//! Check for a completed iputils duplicate-address probe before accepting its output.

use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use super::{COMMAND_TIMEOUT, run_command};

const RECEIVE_INTERVAL: Duration = Duration::from_secs(2);
const REPLY_WINDOW: Duration = Duration::from_secs(1);

pub(super) fn run(args: &[&str]) -> io::Result<Output> {
    run_traced(COMMAND_TIMEOUT, |trace| {
        let mut command = Command::new("/usr/bin/strace");
        command
            .args([
                "--kill-on-exit",
                "-q",
                "--trace=?signalfd,signalfd4,timerfd_create,timerfd_settime,sendto,poll,ppoll,read",
                "--relative-timestamps=ns",
                "--raw=read",
                "--string-limit=0",
                "-o",
            ])
            .arg(trace)
            .args(["--", "/usr/bin/arping"])
            .args(args)
            .env("LC_ALL", "C");
        command
    })
}

fn run_traced(timeout: Duration, command: impl FnOnce(&Path) -> Command) -> io::Result<Output> {
    let trace = tempfile::NamedTempFile::new()?;
    let (output, _) = run_command(command(trace.path()), None, timeout)?;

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
    let mut calls = trace
        .lines()
        .map(|line| line.trim_start().split_once(' ').unwrap_or(("", line)));
    if calls.next_back().map(|(_, call)| call) != Some(exit_marker.as_str()) {
        return Err(incomplete());
    }

    // Join syscall results by numeric descriptor. Resolving /proc/PID/fd
    // symlinks can fail after iputils drops capabilities. Raw reads also
    // avoid decoding the tracee's buffers.
    let signal_fd = calls
        .find(|(_, call)| call.starts_with("signalfd4(") || call.starts_with("signalfd("))
        .map(|(_, call)| call)
        .and_then(syscall_result)
        .ok_or_else(incomplete)?;
    // iputils creates the receive interval timer before its overall deadline timer.
    let mut timers = calls
        .clone()
        .filter_map(|(_, call)| call.starts_with("timerfd_create(").then_some(call));
    let interval_fd = timers
        .next()
        .and_then(syscall_result)
        .ok_or_else(incomplete)?;
    let deadline_fd = timers
        .next()
        .and_then(syscall_result)
        .ok_or_else(incomplete)?;
    if timers.next().is_some()
        || signal_fd == interval_fd
        || signal_fd == deadline_fd
        || interval_fd == deadline_fd
    {
        return Err(incomplete());
    }

    if calls
        .clone()
        .filter_map(|(_, call)| traced_read(call))
        .any(|(fd, _)| fd == signal_fd)
    {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "arping consumed a termination signal",
        ));
    }
    // A reply is conclusive immediately.
    if status == 0 && !completed_reply_window(calls, interval_fd) {
        return Err(incomplete());
    }
    Ok(())
}

fn completed_reply_window<'a>(
    mut calls: impl Iterator<Item = (&'a str, &'a str)>,
    interval_fd: u32,
) -> bool {
    let seconds = RECEIVE_INTERVAL.as_secs();
    let arm = format!(
        "timerfd_settime({interval_fd}, 0, {{it_interval={{tv_sec={seconds}, tv_nsec=0}}, \
         it_value={{tv_sec={seconds}, tv_nsec=0}}}}, NULL)"
    );
    if !calls.any(|(_, call)| call.starts_with(&arm) && syscall_result(call) == Some(0)) {
        return false;
    }

    // iputils arms the interval before sending. Measure from syscall entry at
    // arming to syscall entry at the first post-send poll, including time
    // spent in sendto. This bounds how much of the interval could have elapsed.
    let mut elapsed = Duration::ZERO;
    let mut within_budget = calls.by_ref().map_while(|(delta, call)| {
        elapsed = elapsed.checked_add(relative_duration(delta)?)?;
        (elapsed <= RECEIVE_INTERVAL - REPLY_WINDOW).then_some(call)
    });
    let polled_after_send = within_budget.any(|call| {
        call.starts_with("sendto(")
            && call.contains(", {sa_family=AF_PACKET,")
            && syscall_result(call).is_some_and(|bytes| bytes > 0)
    }) && within_budget
        .any(|call| call.starts_with("poll(") || call.starts_with("ppoll("));

    polled_after_send
        && calls.any(|(_, call)| traced_read(call) == Some((interval_fd, Some("0x8"))))
}

fn relative_duration(delta: &str) -> Option<Duration> {
    let (seconds, nanos) = delta.split_once('.')?;
    if nanos.len() != 9 {
        return None;
    }
    Duration::from_secs(seconds.parse().ok()?)
        .checked_add(Duration::from_nanos(nanos.parse().ok()?))
}

fn syscall_result(line: &str) -> Option<u32> {
    line.rsplit_once(" = ")?.1.parse().ok()
}

fn traced_read(line: &str) -> Option<(u32, Option<&str>)> {
    let (fd, rest) = line.strip_prefix("read(")?.split_once(',')?;
    let fd = u32::from_str_radix(fd.strip_prefix("0x")?, 16).ok()?;
    Some((fd, rest.rsplit_once(" = ").map(|(_, result)| result)))
}

#[cfg(test)]
mod tests;
