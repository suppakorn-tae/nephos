//! The create flow converges against a PVE-normalising fake (#1037): PVE 9
//! prints every netN update through `parse_net` + `print_net`, so a written
//! net0 reads back in the canonical `virtio=<mac>,bridge=<vnet>` form. The
//! requested string must equal that readback, or `configure_diff` re-sends
//! net0 on every pass — the #792 lab loop. The create flow must therefore
//! write net0 at most once and still reach its terminal state.

use nephos_core::condition::{Condition, ConditionStatus, ConditionType};
use nephos_core::provider::Provider;

use super::*;

#[tokio::test]
async fn create_writes_net0_once_and_converges_against_a_normalising_pve() {
    let Some((_test, db)) = test_db().await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let pool = db.pool();
    let (id, vmid) = seed_vm(pool).await;
    let (f, addr) = FakePve::start().await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    pool_member(&f, vmid);
    vm_config(&f, vmid); // the stopped status/current; the config route is replaced below
    // The cloned VM at spec values, except the NIC: no net0 yet, so the
    // configure step's only diff is the net0 write (the MockFirewall
    // pattern the security-group tests use).
    let row = row::load(pool, id).await.unwrap().unwrap();
    f.on(
        "GET",
        &format!("/nodes/{NODE}/qemu/{vmid}/config"),
        json!({
            "name": row.name, "cores": row.spec.vcpu, "memory": row.spec.memory_mib,
            "cpu": row.spec.cpu_type.as_pve(), "hotplug": 1,
            "tags": format!("{TAG};nephos-uid-{id}"),
            "description": format!("nephos-uid-{id}"),
        }),
    );
    f.on("GET", "/nodes/node-1/storage/local-lvm/content", json!([]));
    f.on(
        "PUT",
        &format!("/nodes/{NODE}/qemu/{vmid}/config"),
        Value::Null,
    );
    f.on(
        "GET",
        &format!("/nodes/{NODE}/qemu/{vmid}/firewall/rules"),
        json!([]),
    );
    f.on(
        "POST",
        &format!("/nodes/{NODE}/qemu/{vmid}/status/start"),
        json!(UPID),
    );
    task_ok(&f);
    f.on(
        "POST",
        &format!("/nodes/{NODE}/qemu/{vmid}/agent/ping"),
        json!(null),
    );
    f.on(
        "GET",
        &format!("/nodes/{NODE}/qemu/{vmid}/agent/network-get-interfaces"),
        json!({"result": [{"name": "eth0", "ip-addresses": [
            {"ip-address": "172.16.5.2", "ip-address-type": "ipv4", "prefix": 24}
        ]}]}),
    );

    // The clone is done; the create flow runs configure, cloud-init, start
    // and ready against the fake, which answers every config GET with the
    // PVE-normalised net0 it last saw written.
    let mut resource = stopped_resource(id);
    resource.set_condition(Condition::new(
        ConditionType::Cloned,
        ConditionStatus::True,
        resource.generation,
        now(),
    ));

    // Drive the reconcile loop the way the engine does: again, and again,
    // until the VM reaches a terminal state.
    let mut outcome = None;
    for _ in 0..8 {
        outcome = Some(VmProvider.reconcile(&ctx, &mut resource).await);
        if !matches!(outcome, Some(Outcome::Progress(_))) {
            break;
        }
    }
    let outcome = outcome.expect("the loop ran at least once");
    assert!(
        matches!(outcome, Outcome::Done),
        "the create flow did not converge: {outcome:?}"
    );
    let writes = f
        .mutations()
        .into_iter()
        .filter(|req| {
            req.method == Method::PUT
                && req.path.ends_with("/config")
                && req.body.split('&').any(|part| part.starts_with("net0="))
        })
        .count();
    assert_eq!(writes, 1, "net0 is written once, never re-sent");
}
