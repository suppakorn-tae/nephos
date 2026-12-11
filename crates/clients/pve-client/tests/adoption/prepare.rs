//! The preparation guard checks the current copy and scopes writes to it.

use super::*;
use pve_client::{AdoptionNetwork, Upid};

const NETWORK: AdoptionNetwork<'static> = AdoptionNetwork {
    name: "new-guest",
    vnet: "vnet1",
    mac: "02:00:00:00:00:AB",
};

async fn fake() -> (Fake, serde_json::Value) {
    let f = finish_fake().await;
    f.pool(&[9001, 10001]).vm(10001, None, false).on(
        "GET",
        "/nodes/node-1/qemu/9001/config?current=1",
        json!({
            "smbios1": format!("uuid={SOURCE_UUID}"), "digest": DIGEST,
            "net0": "virtio=02:00:00:00:00:01,bridge=old,tag=42,firewall=1",
            "net1": "e1000=02:00:00:00:00:02,bridge=other,trunks=43;44",
            "scsi0": "local:vm-9001-disk-0,size=4G",
            "ide2": "local:9001/vm-9001-cloudinit.qcow2,media=cdrom",
        }),
    );
    let mut config = copy_config();
    config["scsi0"] = json!("local:vm-10001-disk-0,size=4G");
    config["ide2"] = json!("local:10001/vm-10001-cloudinit.qcow2,media=cdrom");
    config["net0"] = json!("virtio=02:00:00:00:00:03,bridge=old,tag=42,firewall=1");
    config["net1"] = json!("e1000=02:00:00:00:00:04,bridge=other,trunks=43;44");
    config["ipconfig0"] = json!("ip=10.10.40.100/24");
    config["ipconfig1"] = json!("ip=10.10.40.101/24");
    f.on("GET", COPY_CONFIG, config.clone());
    (f, config)
}

#[tokio::test]
async fn configure_rewires_copy_with_digest_and_replays_without_another_write() {
    let (f, mut config) = fake().await;
    let client = f.client();
    let req = clone_request();
    let upid = Upid::parse(CLONE_UPID).unwrap();
    assert!(
        client
            .configure_adoption_copy(&req, &upid, &copy_identity(), &NETWORK)
            .await
            .unwrap()
    );
    let writes = f.mutations();
    let [write] = writes.as_slice() else {
        panic!("{writes:?}")
    };
    assert_eq!(write.method, "PUT");
    assert_eq!(write.path, "/nodes/node-1/qemu/10001/config");
    let form: std::collections::BTreeMap<_, _> = url::form_urlencoded::parse(write.body.as_bytes())
        .into_owned()
        .collect();
    assert_eq!(
        form,
        [
            ("delete".into(), "ipconfig1".into()),
            ("digest".into(), DIGEST.into()),
            ("ipconfig0".into(), "ip=dhcp".into()),
            ("name".into(), NETWORK.name.into()),
            (
                "net0".into(),
                "virtio=02:00:00:00:00:AB,bridge=vnet1,firewall=1,link_down=1".into()
            ),
            ("net1".into(), "e1000=02:00:00:00:00:04,link_down=1".into()),
        ]
        .into()
    );
    for key in ["name", "net0", "net1", "ipconfig0"] {
        config[key] = json!(form[key]);
    }
    config.as_object_mut().unwrap().remove("ipconfig1");
    f.on("GET", COPY_CONFIG, config.clone());
    assert!(
        client
            .configure_adoption_copy(&req, &upid, &copy_identity(), &NETWORK)
            .await
            .unwrap()
    );
    config["description"] = json!("");
    config["tags"] = json!("other;nephos-managed");
    f.on("GET", COPY_CONFIG, config);
    assert!(
        !client
            .configure_adoption_copy(&req, &upid, &copy_identity(), &NETWORK)
            .await
            .unwrap()
    );
    assert_eq!(f.mutations().len(), 1);
    assert!(
        f.requests()
            .iter()
            .filter(|r| r.method == "GET" && r.path.ends_with("/config"))
            .all(|r| r.query == "current=1")
    );
}

#[tokio::test]
async fn configure_refusals_send_no_write() {
    for case in [
        "uuid",
        "genid",
        "marker",
        "pool",
        "duplicate",
        "range",
        "config_read",
        "status_read",
        "running",
        "lock",
        "disk",
        "nic",
        "shared_disk",
        "digest",
        "task",
        "finalized_drift",
    ] {
        let (f, mut config) = fake().await;
        let mut req = clone_request();
        let mut upid = CLONE_UPID;
        match case {
            "uuid" => config["smbios1"] = json!(format!("uuid={SOURCE_UUID}")),
            "genid" => config["vmgenid"] = json!(SOURCE_UUID),
            "marker" => config["description"] = json!(format!("{MARKER}-other")),
            "pool" => {
                f.pool(&[9001]);
            }
            "duplicate" => {
                f.pool(&[9001, 10001, 10001]);
            }
            "range" => req.new_vmid = 9999,
            "config_read" => {}
            "status_read" => {
                f.on_status(
                    "GET",
                    "/nodes/node-1/qemu/10001/status/current",
                    500,
                    json!({}),
                );
            }
            "running" => {
                f.vm(10001, None, true);
            }
            "lock" => config["lock"] = json!("backup"),
            "disk" => config["scsi0"] = json!("local:vm-10001-disk-0,size=1G"),
            "nic" => config["net0"] = json!("e1000=02:00:00:00:00:03,bridge=old"),
            "shared_disk" => config["scsi0"] = json!("local:vm-9001-disk-0,size=4G"),
            "digest" => config["digest"] = json!("invalid"),
            "task" => upid = common::UPID,
            "finalized_drift" => {
                config["description"] = json!("");
                config["tags"] = json!("nephos-managed");
            }
            _ => unreachable!(),
        }
        if case == "config_read" {
            f.on_status("GET", COPY_CONFIG, 500, json!({}));
        } else {
            f.on("GET", COPY_CONFIG, config);
        }
        assert!(
            f.client()
                .configure_adoption_copy(
                    &req,
                    &Upid::parse(upid).unwrap(),
                    &copy_identity(),
                    &NETWORK
                )
                .await
                .is_err(),
            "{case}"
        );
        assert!(f.mutations().is_empty(), "{case}: {:?}", f.requests());
    }
}
