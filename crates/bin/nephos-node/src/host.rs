//! Running host commands (nft, ip, keepalived, systemctl): one trait so tests can fake them.

use std::io::{self, Write as _};
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Command, Stdio};
use std::thread;

pub use crate::gateway::Output;

pub trait Host: Send + Sync {
    /// Runs `program args...` directly, feeding `stdin` if given.
    /// Implementations can report the exit code in [`HostError::Failed`].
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
            "nft" | "ip" | "keepalived" | "systemctl" | "apt-get" | "lxc-info"
        ) {
            return Err(spawn(io::Error::new(
                io::ErrorKind::InvalidInput,
                "host command is not allowlisted",
            )));
        }
        let mut child = Command::new(program)
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(spawn)?;

        let (output, input_result) = if let Some((data, mut pipe)) = stdin.zip(child.stdin.take()) {
            thread::scope(|scope| {
                let writer = thread::Builder::new()
                    .spawn_scoped(scope, move || pipe.write_all(data))
                    .inspect_err(|_| {
                        let _ = child.kill();
                        let _ = child.wait();
                    })?;
                // The standard library drains both output pipes while stdin is fed.
                let output = child.wait_with_output()?;
                let input_result = writer
                    .join()
                    .map_err(|_| io::Error::other("host command stdin writer panicked"))?;
                Ok((output, input_result))
            })
            .map_err(spawn)?
        } else {
            (child.wait_with_output().map_err(spawn)?, Ok(()))
        };

        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if !output.status.success() {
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
        // Some commands, such as `ip -V`, can exit successfully without reading stdin.
        input_result
            .or_else(|error| match error.kind() {
                io::ErrorKind::BrokenPipe => Ok(()),
                _ => Err(error),
            })
            .map_err(spawn)?;
        Ok(Output {
            success: true,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr,
        })
    }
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
pub(crate) use tests::{FakeHost, HostCall};

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct HostCall {
        pub program: String,
        pub args: Vec<String>,
        pub stdin: Option<Vec<u8>>,
    }

    struct Script {
        calls: Vec<HostCall>,
        responses: VecDeque<Result<Output, HostError>>,
    }

    pub(crate) struct FakeHost {
        script: Mutex<Script>,
    }

    impl FakeHost {
        pub(crate) fn new(responses: impl IntoIterator<Item = Result<Output, HostError>>) -> Self {
            Self {
                script: Mutex::new(Script {
                    calls: Vec::new(),
                    responses: responses.into_iter().collect(),
                }),
            }
        }

        pub(crate) fn calls(&self) -> Vec<HostCall> {
            self.script.lock().unwrap().calls.clone()
        }
    }

    impl Host for FakeHost {
        fn run(
            &self,
            program: &str,
            args: &[&str],
            stdin: Option<&[u8]>,
        ) -> Result<Output, HostError> {
            let mut script = self.script.lock().unwrap();
            script.calls.push(HostCall {
                program: program.to_owned(),
                args: args.iter().map(|arg| (*arg).to_owned()).collect(),
                stdin: stdin.map(<[u8]>::to_vec),
            });
            script.responses.pop_front().expect("unexpected host call")
        }
    }

    #[test]
    fn runs_a_program_with_stdin() {
        let input = vec![b'x'; 128 * 1024];
        let output = run_ok(&RealHost, "ip", &["-V"], Some(&input)).unwrap();
        assert!(output.success);
        assert!(output.stdout.contains("iproute2"));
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
        let error = RealHost.run("sh", &["-V"], None).unwrap_err();
        assert!(matches!(error, HostError::Spawn { program, source }
            if program == "sh" && source.kind() == io::ErrorKind::InvalidInput));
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
