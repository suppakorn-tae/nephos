//! Tests for cloud-init and the start power step.

use super::*;

// ---- cloud-init ------------------------------------------------------

#[tokio::test]
async fn cloud_init_sends_login_keys_and_password_hash() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let vmid = 10001u32;
    let (id, _) = seed_vm(pool).await;
    for (fp, key) in [
        ("SHA256:a", "ssh-ed25519 AAAA test@nephos"),
        ("SHA256:b", "ssh-rsa BBBB other@nephos"),
    ] {
        sqlx::query(
            "insert into vm_ssh_keys (vm_id, fingerprint, public_key, source) \
             values ($1, $2, $3, 'uploaded')",
        )
        .bind(id)
        .bind(fp)
        .bind(key)
        .execute(pool)
        .await
        .expect("insert key");
    }
    sqlx::query(
        "update virtual_machines set password_hash = $2, password_login = true where id = $1",
    )
    .bind(id)
    .bind("$6$salt$hashvalue")
    .execute(pool)
    .await
    .expect("set hash");
    pool_member(&f, vmid);
    vm_config(&f, vmid);
    f.on(
        "PUT",
        &format!("/nodes/{NODE}/qemu/{vmid}/config"),
        Value::Null,
    );
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let vm = ctx.pve.find_vm(vmid).await.expect("find").expect("vm");
    let mut row = row::load(pool, id).await.expect("load").expect("row");
    let mut r = stopped_resource(id);

    let outcome = VmProvider
        .step_cloud_init(&ctx, &mut r, &mut row, &vm, now())
        .await
        .expect("cloud-init");
    assert!(matches!(outcome, Outcome::Progress(step) if step.name == "cloud-init"));

    let puts: Vec<Req> = f
        .mutations()
        .into_iter()
        .filter(|q| q.method == Method::PUT)
        .collect();
    assert_eq!(puts.len(), 1, "one config write");
    let body = &puts[0].body;
    assert!(body.contains("ciuser=ubuntu"), "{body}");
    assert!(
        body.contains("sshkeys=ssh-ed25519%2520AAAA%2520test%2540nephos%250Assh-rsa%2520BBBB"),
        "both keys, one per line, URL-encoded: {body}"
    );
    assert!(
        body.contains("cipassword=%246%24salt%24hashvalue"),
        "{body}"
    );
}

// ---- start -----------------------------------------------------------

#[tokio::test]
async fn start_is_idempotent() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let pve = client_for(addr);
    let vmid = 10001u32;
    let (id, _) = seed_vm(pool).await;
    let ctx = VmCtx::new(pool.clone(), pve.clone());

    // VM is stopped; Proxmox reports stopped.
    pool_member(&f, vmid);
    vm_config(&f, vmid);
    // start_vm returns a task; waiting on it ends OK.
    f.on(
        "POST",
        &format!("/nodes/{NODE}/qemu/{vmid}/status/start"),
        json!(UPID),
    );
    task_ok(&f);
    // The fake flips status/current to running once the start POST lands.

    let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
    let mut r = stopped_resource(id);
    r.status.vmid = vmid;
    r.status.power_state = VmPowerState::Stopped;

    let now = now();
    let outcome = VmProvider
        .step_start_lifecycle(&ctx, &mut r, &mut row, now)
        .await
        .expect("start");
    assert!(matches!(outcome, Outcome::Progress(step) if step.name == "start"));
    assert_eq!(r.status.power_state, VmPowerState::Running);
    assert_eq!(row.status.power_state, VmPowerState::Running);

    // Second call: already running → skipped, no new start request.
    let before = r.status.power_state;
    let outcome = VmProvider
        .step_start_lifecycle(&ctx, &mut r, &mut row, now)
        .await
        .expect("start again");
    assert!(
        matches!(outcome, Outcome::Progress(step) if step.name == "start" && step.outcome == StepOutcome::Skipped)
    );
    assert_eq!(r.status.power_state, before);
    // Only one start mutation was ever sent.
    assert_eq!(f.mutation_count(), 1);
}

#[tokio::test]
async fn desired_power_running_starts_stopped_vm() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let pve = client_for(addr);
    let vmid = 10001u32;
    let (id, _) = seed_vm(pool).await;
    let ctx = VmCtx::new(pool.clone(), pve.clone());

    pool_member(&f, vmid);
    vm_config(&f, vmid);
    f.on(
        "POST",
        &format!("/nodes/{NODE}/qemu/{vmid}/status/start"),
        json!(UPID),
    );
    task_ok(&f);
    vm_status_running(&f, vmid);

    let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
    row.status.power_state = VmPowerState::Stopped;
    let mut r = stopped_resource(id);
    r.status.vmid = vmid;
    r.status.power_state = VmPowerState::Stopped;
    r.spec.desired_power = DesiredPower::Running;

    let now = now();
    let o = VmProvider
        .step_power(&ctx, &mut r, &mut row, now)
        .await
        .expect("power running→start");
    assert!(matches!(o, Outcome::Progress(step) if step.name == "start"));
    assert_eq!(r.status.power_state, VmPowerState::Running);
}

#[tokio::test]
async fn create_flow_is_not_short_circuited_by_the_power_steps() {
    use nephos_core::condition::ConditionType;
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let vmid = 10001u32;
    let (id, _) = seed_vm(pool).await;
    pool_member(&f, vmid);
    vm_config(&f, vmid); // stopped
    f.on(
        "POST",
        &format!("/nodes/{NODE}/qemu/{vmid}/status/start"),
        json!(UPID),
    );
    task_ok(&f);
    let mut r = stopped_resource(id);
    let ready = |r: &Resource<VmSpec, VmStatus>| {
        r.condition(&ConditionType::Ready)
            .is_some_and(|c| c.status == nephos_core::condition::ConditionStatus::True)
    };

    // Not ready yet, VM stopped: the create flow's `start` runs (seq 4,
    // power `booting` then recorded by the ready step), not the power step.
    let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
    let status = ctx.pve.vm_status(vmid).await.expect("status");
    let out = VmProvider
        .step_after_configured(&ctx, &mut r, &mut row, now(), &status)
        .await
        .expect("start");
    assert!(matches!(out, Outcome::Progress(s) if s.name == "start" && s.seq == 4));
    assert!(!ready(&r));

    // Running, but the guest agent does not answer: wait, not Ready.
    let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
    let status = ctx.pve.vm_status(vmid).await.expect("status");
    assert_eq!(status.power(), PowerState::Running);
    let out = VmProvider
        .step_after_configured(&ctx, &mut r, &mut row, now(), &status)
        .await
        .expect("ready wait");
    assert!(matches!(out, Outcome::Wait(..)), "waits for the agent");
    assert!(!ready(&r));
    assert_ne!(r.phase, Phase::Ready);

    // The agent reports the reserved address: Ready.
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
    let mut row = row::load(&ctx.pool, id).await.expect("load").expect("row");
    let out = VmProvider
        .step_after_configured(&ctx, &mut r, &mut row, now(), &status)
        .await
        .expect("ready");
    assert!(matches!(out, Outcome::Done), "{out:?}");
    assert!(ready(&r));
    assert_eq!(r.phase, Phase::Ready);

    // Once Ready, the power steps take over (VM is running and wanted so).
    let out = VmProvider
        .step_after_configured(&ctx, &mut r, &mut row, now(), &status)
        .await
        .expect("power");
    assert!(matches!(out, Outcome::Done));
}

#[tokio::test]
async fn delete_retry_never_touches_a_vm_that_reused_the_vmid() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (f, addr) = FakePve::start().await;
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let vmid = 10001u32;
    let (id, _) = seed_vm(pool).await;
    pool_member(&f, vmid);
    vm_config(&f, vmid);
    destroy_task_ok(&f, vmid);
    VmProvider.delete_inner(&ctx, id).await.expect("delete");

    // The VMID is free, so a new VM gets it, in the database and in
    // Proxmox (the fake lists it again).
    sqlx::query("insert into vmids (vmid, purpose) values (10001, 'vm')")
        .execute(pool)
        .await
        .expect("new vm takes the vmid");
    pool_member(&f, vmid);
    vm_config(&f, vmid);
    let before = f.inner.lock().unwrap().log.len();

    VmProvider
        .delete_inner(&ctx, id)
        .await
        .expect("the retried delete is a no-op");
    assert_eq!(
        f.inner.lock().unwrap().log.len(),
        before,
        "no Proxmox request"
    );
    assert_eq!(f.mutation_count(), 1, "only the first delete's call");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from vmids where vmid = 10001")
            .fetch_one(pool)
            .await
            .expect("count"),
        1,
        "the new VM keeps its VMID"
    );
}

#[tokio::test]
async fn opted_in_vm_attaches_the_install_only_vendor_snippet() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, vmid) = seed_vm(pool).await;
    sqlx::query("with secret as (insert into secrets (purpose, key_id, nonce, ciphertext)
         values ('test', 'test', decode(repeat('00',24), 'hex'), decode('00', 'hex')) returning id),
       connection as (insert into tailscale_connections (name, tailnet, oauth_client_id, oauth_secret_id)
         select 'test', 'example.com', 'client', id from secret returning id),
       node as (insert into resources (project_id, kind, name, parent_id)
         select project_id, 'tsnode', 'test-node', id from resources where id = $1 returning id)
       insert into tailscale_nodes (id, connection_id, node_type, vm_id)
       select node.id, connection.id, 'machine', $1 from node cross join connection")
        .bind(id).execute(pool).await.unwrap();
    let (fake, addr) = FakePve::start().await;
    pool_member(&fake, vmid);
    vm_config(&fake, vmid);
    let content = "/nodes/node-1/storage/nephos-snippets/content";
    fake.on("GET", content, json!([]))
        .on("PUT", "/nodes/node-1/qemu/10001/config", Value::Null);
    let ctx = VmCtx::new(pool.clone(), client_for(addr));
    let vm = ctx.pve.find_vm(vmid).await.unwrap().unwrap();
    let mut row = row::load(pool, id).await.unwrap().unwrap();
    let mut resource = stopped_resource(id);
    assert!(matches!(
        VmProvider
            .step_cloud_init(&ctx, &mut resource, &mut row, &vm, now())
            .await,
        Err(crate::Error::TailscaleCloudInit(_))
    ));
    assert!(fake.mutations().is_empty());

    fake.on(
        "GET",
        content,
        json!([{"volid": crate::cloudinit::TAILSCALE_VOLUME}]),
    );
    VmProvider
        .step_cloud_init(&ctx, &mut resource, &mut row, &vm, now())
        .await
        .unwrap();
    let writes = fake.mutations();
    assert_eq!(writes.len(), 1);
    let body = &writes[0].body;
    assert!(body.contains("cicustom=vendor%3Dnephos-snippets%3Asnippets%2Ftailscale-vendor.yaml"));
    assert!(body.contains("ciuser=ubuntu"));
    assert!(!body.contains("tskey-"));
}
