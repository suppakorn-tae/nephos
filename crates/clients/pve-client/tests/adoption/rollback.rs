//! Prove rollback rechecks ownership after reading power state.

use super::*;

#[tokio::test]
async fn rollback_refuses_a_copy_replaced_during_the_power_lookup() {
    let f = finish_fake().await;
    let mut replacement = copy_config();
    replacement["smbios1"] = json!(format!("uuid={SOURCE_UUID}"));
    replacement["vmgenid"] = json!(SOURCE_UUID);
    f.vm(10001, None, false)
        .on_seq("GET", COPY_CONFIG, vec![copy_config(), replacement])
        .on(
            "DELETE",
            "/nodes/node-1/qemu/10001",
            json!(DELETE_TASK.replace(":9001:", ":10001:")),
        );

    let result = f
        .client()
        .delete_adoption_copy(
            &clone_request(),
            &pve_client::Upid::parse(CLONE_UPID).unwrap(),
            &copy_identity(),
        )
        .await;
    assert!(matches!(result, Err(Error::Guard(_))), "{result:?}");
    assert!(f.mutations().is_empty(), "{:?}", f.requests());
    let requests = f.requests();
    let copy_reads: Vec<_> = requests
        .iter()
        .filter_map(|r| match r.path.strip_prefix("/nodes/node-1/qemu/10001") {
            Some("/config") if r.query == "current=1" => Some("config"),
            Some("/status/current") => Some("status"),
            _ => None,
        })
        .collect();
    assert_eq!(copy_reads, ["config", "status", "config"]);
}
