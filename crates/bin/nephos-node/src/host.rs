//! Allowlisted host command execution and the trait used to fake it in tests.

use std::io::{self, Read, Write as _};
use std::net::Ipv4Addr;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::process::{Child, Command, Output as ProcessOutput, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub use crate::gateway::Output;

use crate::arp_probe::{ARPING_ARGS, valid_interface};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(25);

pub trait Host: Send + Sync {
    /// Runs `program args...` directly, feeding `stdin` if given.
    /// Nonzero exits are [`HostError::Failed`], except arping's DAD status 1,
    /// which returns the output with `success: false` for probe classification.
    fn run(&self, program: &str, args: &[&str], stdin: Option<&[u8]>) -> Result<Output, HostError>;
}

pub struct RealHost;

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("{program}: {source}")]
    Spawn { program: String, source: io::Error },
    #[error("{program} exited {code}: {stderr}")]
    Failed {
        program: String,
        code: i32,
        stderr: String,
    },
}

impl Host for RealHost {
    fn run(&self, program: &str, args: &[&str], stdin: Option<&[u8]>) -> Result<Output, HostError> {
        let spawn = |source| HostError::Spawn {
            program: program.to_owned(),
            source,
        };
        if !matches!(
            program,
            "nft"
                | "ip"
                | "keepalived"
                | "systemctl"
                | "sysctl"
                | "apt-get"
                | "curl"
                | "lxc-info"
                | "getent"
                | "useradd"
                | "arping"
        ) {
            return Err(spawn(io::Error::new(
                io::ErrorKind::InvalidInput,
                "host command is not allowlisted",
            )));
        }
        if program == "arping"
            && (stdin.is_some()
                || !matches!(args.strip_prefix(ARPING_ARGS), Some([interface, "--", address])
                    if valid_interface(interface) && address.parse::<Ipv4Addr>().is_ok()))
        {
            return Err(spawn(io::Error::new(
                io::ErrorKind::InvalidInput,
                "arping requires the fixed DAD probe arguments and no stdin",
            )));
        }
        let mut command = host_command(program);
        command.args(args);
        let (output, input_result) = run_command(command, stdin, COMMAND_TIMEOUT).map_err(spawn)?;

        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if !(output.status.success() || program == "arping" && output.status.code() == Some(1)) {
            // Use the conventional 128 + signal code if the child was killed by a signal.
            let code = output
                .status
                .code()
                .unwrap_or_else(|| output.status.signal().map_or(1, |signal| 128 + signal));
            return Err(HostError::Failed {
                program: program.to_owned(),
                code,
                stderr,
            });
        }
        input_result.map_err(spawn)?;
        Ok(Output {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr,
        })
    }
}

fn host_command(program: &str) -> Command {
    if program != "arping" {
        return Command::new(program);
    }

    // iputils consumes SIGINT, SIGQUIT and SIGTERM through signalfd and can
    // then emit a normal DAD status and summary. Trace reads of that descriptor
    // to stderr, which the probe classifier requires to be empty.
    let mut command = Command::new("/usr/bin/strace");
    command
        .args([
            "--kill-on-exit",
            "-qq",
            "--signal=none",
            "--trace=read",
            "--trace-path=anon_inode:[signalfd]",
            "--",
            "/usr/bin/arping",
        ])
        .env("LC_ALL", "C");
    command
}

fn run_command(
    mut command: Command,
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<(ProcessOutput, io::Result<()>)> {
    let input = if let Some(data) = stdin.filter(|data| !data.is_empty()) {
        let (parent, child) = command_stream()?;
        command.stdin(child);
        Some((parent, data))
    } else {
        command.stdin(Stdio::null());
        None
    };
    let (stdout, child_stdout) = command_stream()?;
    let (stderr, child_stderr) = command_stream()?;
    let mut child = command
        .process_group(0)
        .stdout(child_stdout)
        .stderr(child_stderr)
        .spawn()?;
    // The command still owns the configured child descriptors after spawn.
    drop(command);
    collect_output(&mut child, input, stdout, stderr, Instant::now() + timeout)
        .inspect_err(|_| terminate_command_group(&mut child))
}

fn command_stream() -> io::Result<(UnixStream, Stdio)> {
    let (parent, child) = UnixStream::pair()?;
    parent.set_nonblocking(true)?;
    Ok((parent, Stdio::from(OwnedFd::from(child))))
}

fn collect_output(
    child: &mut Child,
    mut input: Option<(UnixStream, &[u8])>,
    stdout: UnixStream,
    stderr: UnixStream,
    deadline: Instant,
) -> io::Result<(ProcessOutput, io::Result<()>)> {
    let mut output_pipe = Some(stdout);
    let mut error_pipe = Some(stderr);
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut buffer = [0; 16 * 1024];
    let mut input_result = Ok(());
    loop {
        let output_ready = read_pipe(&mut output_pipe, &mut stdout, &mut buffer)?;
        let error_ready = read_pipe(&mut error_pipe, &mut stderr, &mut buffer)?;
        let input_ready = match write_input(&mut input) {
            Ok(progress) => progress,
            Err(error) => {
                input = None;
                input_result = Err(error);
                true
            }
        };
        // Reap only after the streams close. Until then the group may have
        // active descendants, and an unreaped leader keeps its PID reserved.
        if output_pipe.is_none()
            && error_pipe.is_none()
            && input.is_none()
            && let Some(status) = child.try_wait()?
        {
            return Ok((
                ProcessOutput {
                    status,
                    stdout,
                    stderr,
                },
                input_result,
            ));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "host command timed out",
            ));
        }
        if !output_ready && !error_ready && !input_ready {
            thread::sleep(remaining.min(POLL_INTERVAL));
        }
    }
}

fn read_pipe(
    pipe: &mut Option<UnixStream>,
    output: &mut Vec<u8>,
    buffer: &mut [u8],
) -> io::Result<bool> {
    let Some(stream) = pipe else {
        return Ok(false);
    };
    match stream.read(buffer) {
        Ok(0) => {
            *pipe = None;
            Ok(true)
        }
        Ok(count) => {
            output.extend_from_slice(&buffer[..count]);
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(true),
        Err(error) => Err(error),
    }
}

fn write_input(input: &mut Option<(UnixStream, &[u8])>) -> io::Result<bool> {
    let Some((stream, data)) = input else {
        return Ok(false);
    };
    match stream.write(data) {
        Ok(0) => Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "host command stdin",
        )),
        Ok(count) => {
            *data = &data[count..];
            if data.is_empty() {
                *input = None;
            }
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(true),
        Err(error) => Err(error),
    }
}

fn terminate_command_group(child: &mut Child) {
    // Child::kill targets only one PID. Signal the private group by its
    // unreaped leader's PID to stop descendants that inherited command I/O.
    let group = format!("-{}", child.id());
    let signalled = Command::new("/bin/kill")
        .args(["-KILL", "--", &group])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !signalled.is_ok_and(|status| status.success()) {
        let _ = child.kill();
    }
    let _ = child.wait();
}

/// Runs a command and rejects unsuccessful output. A bare unsuccessful [`Output`]
/// carries no exit code, so it maps to the conventional generic failure code 1.
pub fn run_ok(
    host: &dyn Host,
    program: &str,
    args: &[&str],
    stdin: Option<&[u8]>,
) -> Result<Output, HostError> {
    let output = host.run(program, args, stdin)?;
    if output.success {
        Ok(output)
    } else {
        Err(HostError::Failed {
            program: program.to_owned(),
            code: 1,
            stderr: output.stderr,
        })
    }
}

#[cfg(test)]
pub(crate) use test_host::{FakeHost, HostCall};

#[cfg(test)]
mod test_host;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_a_program_with_stdin() {
        let output = run_ok(&RealHost, "ip", &["-V"], Some(b"")).unwrap();
        assert!(output.success);
        assert!(output.stdout.contains("iproute2"));
        let comments = b"# nephos test\n".repeat(8192);
        assert!(run_ok(&RealHost, "ip", &["-batch", "-"], Some(&comments)).is_ok());
    }

    #[test]
    fn rejects_incomplete_stdin_even_on_success() {
        let input = vec![b'x'; 2 * 1024 * 1024];
        let error = run_ok(&RealHost, "ip", &["-V"], Some(&input)).unwrap_err();
        assert!(matches!(error, HostError::Spawn { source, .. }
            if source.kind() == io::ErrorKind::BrokenPipe));
    }

    #[test]
    fn times_out_a_child_that_never_reads_stdin() {
        let input = vec![b'x'; 2 * 1024 * 1024];
        let mut command = Command::new("sleep");
        command.arg("60");
        let error = run_command(command, Some(&input), Duration::from_millis(100)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn timeout_stops_a_descendant_after_its_parent_exits() {
        let directory = tempfile::tempdir().unwrap();
        let mut command = Command::new("sh");
        command.current_dir(directory.path());
        command.args(["-c", "touch started; (sleep 1; touch survived) &"]);
        let error = run_command(command, None, Duration::from_millis(200)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(directory.path().join("started").exists());
        thread::sleep(Duration::from_secs(1));
        assert!(!directory.path().join("survived").exists());
    }

    #[test]
    fn drains_stderr_while_feeding_stdin() {
        // Both streams exceed a pipe buffer, and the unknown object cannot change the host.
        let lines = 8192;
        let input = b"nephos-unknown-object\n".repeat(lines);
        let error = run_ok(&RealHost, "ip", &["-force", "-batch", "-"], Some(&input)).unwrap_err();
        assert!(matches!(error, HostError::Failed { stderr, .. }
            if stderr.matches("nephos-unknown-object").count() == lines));
    }

    #[test]
    fn refuses_a_program_not_on_the_list() {
        for program in ["sh", "strace"] {
            let error = RealHost.run(program, &["-V"], None).unwrap_err();
            assert!(
                matches!(error, HostError::Spawn { program: rejected, source }
                if rejected == program && source.kind() == io::ErrorKind::InvalidInput)
            );
        }
    }

    #[test]
    fn non_zero_exit_is_failed_with_stderr() {
        let fake = super::FakeHost::new([Ok(Output {
            success: false,
            stdout: String::new(),
            stderr: "wrong route\n".to_owned(),
        })]);
        let input = b"\xff\0";
        let error = run_ok(&fake, "ip", &["-batch", "-"], Some(input)).unwrap_err();
        assert!(
            matches!(error, HostError::Failed { program, code: 1, stderr }
            if program == "ip" && stderr == "wrong route\n")
        );
        assert_eq!(
            fake.calls(),
            [super::HostCall {
                program: "ip".to_owned(),
                args: vec!["-batch".to_owned(), "-".to_owned()],
                stdin: Some(input.to_vec()),
            }],
        );
    }

    #[test]
    fn preserves_the_real_exit_code_and_stderr() {
        let args = ["-nephos-unknown-option"];
        let expected = Command::new("ip").args(args).output().unwrap();
        assert!(!expected.status.success());
        assert!(!expected.stderr.is_empty());
        let error = run_ok(&RealHost, "ip", &args, None).unwrap_err();
        assert!(matches!(error, HostError::Failed { program, code, stderr }
            if program == "ip" && Some(code) == expected.status.code()
                && stderr.as_bytes() == expected.stderr));
    }
}
