//! Running a command through the guest agent and waiting for it (VM-07, ADD-08).

mod common;

use std::time::Duration;

use common::Fake;
use pve_client::{AgentExec, AgentRunError, AgentRunOptions, Error, GuardViolation};
use serde_json::json;

const TAG: Option<&str> = Some("nephos-managed");
const EXEC: &str = "/nodes/node-1/qemu/10001/agent/exec";
const STATUS: &str = "/nodes/node-1/qemu/10001/agent/exec-status";

fn fast() -> AgentRunOptions {
    AgentRunOptions {
        timeout: Duration::from_secs(5),
        poll_interval: Duration::from_millis(2),
        max_polls: 100,
    }
}

async fn ready() -> Fake {
    let f = Fake::start().await;
    f.vm(10_001, TAG, true).pool(&[10_001]);
    f
}

fn script() -> AgentExec {
    AgentExec::new(["/bin/sh", "-c", "echo hi"])
}

fn polls(f: &Fake) -> usize {
    f.requests().iter().filter(|r| r.path == STATUS).count()
}

#[tokio::test]
async fn success_returns_the_output() {
    let f = ready().await;
    f.on("POST", EXEC, json!({"pid": 7}));
    f.on(
        "GET",
        STATUS,
        json!({"exited": 1, "exitcode": 0, "out-data": "hi\n", "err-data": ""}),
    );
    let outcome = f
        .client()
        .agent_run(10_001, &script(), &fast())
        .await
        .unwrap();
    assert!(outcome.success());
    assert_eq!((outcome.pid, outcome.exit_code), (7, Some(0)));
    assert_eq!(outcome.stdout, "hi\n");
    let body = &f.mutations()[0].body;
    assert!(body.contains("command=%2Fbin%2Fsh"), "{body}");
    assert_eq!(f.requests().last().unwrap().query, "pid=7");
}

#[tokio::test]
async fn a_non_zero_exit_is_an_outcome_not_an_error() {
    let f = ready().await;
    f.on("POST", EXEC, json!({"pid": 7}));
    f.on(
        "GET",
        STATUS,
        json!({"exited": 1, "exitcode": 3, "err-data": "boom\n", "err-truncated": 1}),
    );
    let outcome = f
        .client()
        .agent_run(10_001, &script(), &fast())
        .await
        .unwrap();
    assert!(!outcome.success());
    assert_eq!(outcome.exit_code, Some(3));
    assert_eq!(outcome.stderr, "boom\n");
    assert!(outcome.stderr_truncated && !outcome.stdout_truncated);

    f.on("GET", STATUS, json!({"exited": 1, "signal": 9}));
    let killed = f
        .client()
        .agent_run(10_001, &script(), &fast())
        .await
        .unwrap();
    assert!(!killed.success());
    assert_eq!((killed.exit_code, killed.signal), (None, Some(9)));
}

#[tokio::test]
async fn exited_on_the_second_poll_is_waited_for() {
    let f = ready().await;
    f.on("POST", EXEC, json!({"pid": 7}));
    f.on_seq(
        "GET",
        STATUS,
        vec![
            json!({"exited": 0}),
            json!({"exited": 1, "exitcode": 0, "out-data": "done"}),
        ],
    );
    let outcome = f
        .client()
        .agent_run(10_001, &script(), &fast())
        .await
        .unwrap();
    assert_eq!(outcome.stdout, "done");
    assert_eq!(polls(&f), 2);
    // the command was started once
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn a_command_that_outlives_the_deadline_times_out_with_its_pid() {
    let f = ready().await;
    f.on("POST", EXEC, json!({"pid": 7}));
    f.on("GET", STATUS, json!({"exited": 0}));
    let options = AgentRunOptions {
        timeout: Duration::from_millis(40),
        poll_interval: Duration::from_millis(5),
        max_polls: 100_000,
    };
    let error = f
        .client()
        .agent_run(10_001, &script(), &options)
        .await
        .unwrap_err();
    assert!(
        matches!(error, AgentRunError::Timeout { pid: 7, .. }),
        "{error:?}"
    );
    // the same PID can be waited on again without a second exec
    f.on("GET", STATUS, json!({"exited": 1, "exitcode": 0}));
    let outcome = f.client().agent_wait(10_001, 7, &fast()).await.unwrap();
    assert!(outcome.success());
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn a_command_that_uses_up_the_poll_budget_never_exits() {
    let f = ready().await;
    f.on("POST", EXEC, json!({"pid": 7}));
    f.on("GET", STATUS, json!({"exited": 0}));
    let options = AgentRunOptions {
        max_polls: 3,
        ..fast()
    };
    let error = f
        .client()
        .agent_run(10_001, &script(), &options)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            AgentRunError::NeverExits {
                pid: 7,
                polls: 3,
                ..
            }
        ),
        "{error:?}"
    );
    assert_eq!(polls(&f), 3);
}

#[tokio::test]
async fn a_missing_agent_is_its_own_error() {
    let f = ready().await;
    for message in [
        "No QEMU guest agent configured",
        "QEMU guest agent is not running",
        "VM 10001 qmp command 'guest-exec' failed - got timeout",
    ] {
        f.on_status("POST", EXEC, 500, json!({"message": message}));
        let error = f
            .client()
            .agent_run(10_001, &script(), &fast())
            .await
            .unwrap_err();
        assert!(
            matches!(error, AgentRunError::Unavailable { pid: None, .. }),
            "{message}: {error:?}"
        );
    }
    assert_eq!(polls(&f), 0);

    // the agent going away after the command started keeps the PID
    f.on("POST", EXEC, json!({"pid": 9}));
    f.on_status(
        "GET",
        STATUS,
        500,
        json!({"message": "QEMU guest agent is not running"}),
    );
    let error = f
        .client()
        .agent_run(10_001, &script(), &fast())
        .await
        .unwrap_err();
    assert!(
        matches!(error, AgentRunError::Unavailable { pid: Some(9), .. }),
        "{error:?}"
    );

    // an unrelated Proxmox error stays a plain client error
    f.on_status("POST", EXEC, 500, json!({"message": "something else"}));
    let error = f
        .client()
        .agent_run(10_001, &script(), &fast())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        AgentRunError::Pve(Error::Api { status: 500, .. })
    ));
}

#[tokio::test]
async fn guest_commands_are_refused_for_guests_nephos_does_not_own() {
    let f = ready().await;
    f.vm(10_002, Some("web"), true);
    f.on(
        "POST",
        "/nodes/node-1/qemu/10002/agent/exec",
        json!({"pid": 1}),
    );
    let client = f.client();
    // wrong tag
    f.pool(&[10_001, 10_002]);
    let error = client
        .agent_run(10_002, &script(), &fast())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        AgentRunError::Pve(Error::Guard(GuardViolation::MissingTag { .. }))
    ));
    // below the Nephos range
    let error = client.agent_run(100, &script(), &fast()).await.unwrap_err();
    assert!(matches!(
        error,
        AgentRunError::Pve(Error::Guard(GuardViolation::VmidOutOfRange { .. }))
    ));
    // not in the pool
    f.vm(10_003, TAG, true);
    let error = client.agent_wait(10_003, 5, &fast()).await.unwrap_err();
    assert!(matches!(
        error,
        AgentRunError::Pve(Error::Guard(GuardViolation::NotInPool { .. }))
    ));
    // an empty command never reaches Proxmox either
    let empty = AgentExec::new(Vec::<String>::new());
    let error = client.agent_run(10_001, &empty, &fast()).await.unwrap_err();
    assert!(matches!(error, AgentRunError::Pve(Error::Config(_))));
    assert!(f.mutations().is_empty());
}
