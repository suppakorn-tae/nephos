//! Scripted host command fixture and call log.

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

    /// Script iputils DAD status 0 (no reply) or 1 (possible reply).
    pub(crate) fn arping(no_reply_status: bool, stdout: &str, stderr: &str) -> Self {
        Self::new([Ok(Output {
            success: no_reply_status,
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
        })])
    }
}

impl Host for FakeHost {
    fn run(&self, program: &str, args: &[&str], stdin: Option<&[u8]>) -> Result<Output, HostError> {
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
fn arping_is_traced_for_signals_consumed_before_exit() {
    let command = host_command("arping");
    assert_eq!(command.get_program(), "/usr/bin/strace");
    assert!(command.get_args().eq([
        "--kill-on-exit",
        "-qq",
        "--signal=none",
        "--trace=read",
        "--trace-path=anon_inode:[signalfd]",
        "--",
        "/usr/bin/arping",
    ]));
}
