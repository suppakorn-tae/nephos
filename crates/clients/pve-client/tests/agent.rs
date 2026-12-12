//! QEMU guest agent (MON-03, VM-07): ping, exec, and the read-only info calls.

mod common;

use common::Fake;
use pve_client::{AgentExec, Error, GuardViolation, Secret};
use serde_json::json;

const TAG: Option<&str> = Some("nephos-managed");

async fn ready() -> Fake {
    let f = Fake::start().await;
    f.vm(10_001, TAG, true).pool(&[10_001]);
    f
}

#[tokio::test]
async fn ping_goes_through_the_guard() {
    let f = ready().await;
    f.on(
        "POST",
        "/nodes/node-1/qemu/10001/agent/ping",
        json!({"result": null}),
    );
    f.client().agent_ping(10_001).await.unwrap();
    assert_eq!(f.mutations().len(), 1);

    let err = f.client().agent_ping(100).await.unwrap_err();
    assert!(matches!(
        err,
        Error::Guard(GuardViolation::VmidOutOfRange { .. })
    ));
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn ping_on_a_vm_without_the_tag_is_refused() {
    let f = Fake::start().await;
    f.vm(10_001, Some("web"), true).pool(&[10_001]);
    let err = f.client().agent_ping(10_001).await.unwrap_err();
    assert!(matches!(
        err,
        Error::Guard(GuardViolation::MissingTag { .. })
    ));
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn exec_sends_the_argument_array_and_returns_the_pid() {
    let f = ready().await;
    f.on(
        "POST",
        "/nodes/node-1/qemu/10001/agent/exec",
        json!({"pid": 42}),
    );
    let exec = AgentExec::new(["cat", "/etc/hostname"]).input("data");
    let pid = f.client().agent_exec(10_001, &exec).await.unwrap();
    assert_eq!(pid, 42);
    let body = &f.mutations()[0].body;
    assert!(body.contains("command=cat"), "{body}");
    assert!(body.contains("command=%2Fetc%2Fhostname"), "{body}");
    assert!(body.contains("input-data=data"), "{body}");

    // an empty command never reaches Proxmox
    assert!(matches!(
        f.client()
            .agent_exec(10_001, &AgentExec::new(Vec::<String>::new()))
            .await,
        Err(Error::Config(_))
    ));
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn exec_status_parses_the_result() {
    let f = ready().await;
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/agent/exec-status",
        json!({"exited": 1, "exitcode": 0, "out-data": "linux\n", "err-truncated": 0}),
    );
    let status = f.client().agent_exec_status(10_001, 42).await.unwrap();
    assert!(status.exited);
    assert_eq!(status.exitcode, Some(0));
    assert_eq!(status.out_data.as_deref(), Some("linux\n"));
    assert_eq!(f.requests().last().unwrap().query, "pid=42");
}

#[tokio::test]
async fn network_filesystems_and_os_come_from_the_agent() {
    let f = ready().await;
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/agent/network-get-interfaces",
        json!({"result": [{
            "name": "eth0",
            "hardware-address": "aa:bb:cc:dd:ee:ff",
            "ip-addresses": [
                {"ip-address": "10.10.40.5", "ip-address-type": "ipv4", "prefix": 24}
            ]
        }]}),
    );
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/agent/get-fsinfo",
        json!({"result": [{"name": "/dev/sda2", "mountpoint": "/", "type": "ext4",
                            "total-bytes": 1000, "used-bytes": 250}]}),
    );
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/agent/get-osinfo",
        json!({"result": {"id": "ubuntu", "pretty-name": "Ubuntu 24.04.1 LTS"}}),
    );
    let c = f.client();
    let interfaces = c.agent_interfaces(10_001).await.unwrap();
    assert_eq!(interfaces[0].ip_addresses[0].prefix, Some(24));
    let filesystems = c.agent_filesystems(10_001).await.unwrap();
    assert_eq!(filesystems[0].mountpoint, "/");
    assert_eq!(filesystems[0].used_bytes, Some(250));
    let os = c.agent_os_info(10_001).await.unwrap();
    assert_eq!(os.id.as_deref(), Some("ubuntu"));
    assert_eq!(os.pretty_name.as_deref(), Some("Ubuntu 24.04.1 LTS"));
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn set_user_password_is_sent_but_never_debug_printed() {
    let f = ready().await;
    f.on(
        "POST",
        "/nodes/node-1/qemu/10001/agent/set-user-password",
        json!({"result": null}),
    );
    let password = Secret::new("correct horse battery");
    assert!(!format!("{password:?}").contains("correct"));
    f.client()
        .agent_set_user_password(10_001, "nephos", &password)
        .await
        .unwrap();
    let body = &f.mutations()[0].body;
    assert!(body.contains("username=nephos"), "{body}");
    assert!(body.contains("password=correct+horse+battery"), "{body}");
    assert!(body.contains("crypted=0"), "{body}");

    assert!(matches!(
        f.client()
            .agent_set_user_password(10_001, "nephos", &Secret::new("tiny"))
            .await,
        Err(Error::Config(_))
    ));
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn rejected_stdin_is_redacted_from_exec_errors_and_debug() {
    let f = ready().await;
    let key = "tskey-auth-example";
    f.on_status(
        "POST",
        "/nodes/node-1/qemu/10001/agent/exec",
        400,
        json!({"message": key, "errors":{"input-data": key}}),
    );
    let exec = AgentExec::new(["cat"]).input(key);
    let error = f.client().agent_exec(10_001, &exec).await.unwrap_err();
    assert!(matches!(error, Error::Api { status: 400, .. }));
    assert!(!format!("{exec:?} {error:?} {error}").contains(key));
}
