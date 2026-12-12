//! Resize validation tests (issue #748): growth that fits on the host
//! passes, growth that does not fit is refused with the reason (CAP-04),
//! and a CPU or memory shrink sets `needs_restart` (VM-05).

use super::*;

/// Seeds a host. Its vCPU capacity is `cpu_threads * 1.50` (the default
/// overcommit ratio) and its memory limit is `memory_mib - 4096` (the
/// default headroom); one 64 MiB per-VM overhead counts per placed VM.
async fn seed_host(pool: &PgPool, name: &str, cpu_threads: i16, memory_mib: i64) -> Uuid {
    sqlx::query_scalar(
        "insert into hosts (name, pve_node, cpu_threads, memory_mib) \
         values ($1, $1, $2, $3) returning id",
    )
    .bind(name)
    .bind(cpu_threads)
    .bind(memory_mib)
    .fetch_one(pool)
    .await
    .expect("insert host")
}

/// Records the VM as placed on `host` (the placement step normally does
/// this; the room check only applies to a VM that has a host).
async fn place_vm(pool: &PgPool, vm: Uuid, host: Uuid) {
    sqlx::query("update virtual_machines set host_id = $2 where id = $1")
        .bind(vm)
        .bind(host)
        .execute(pool)
        .await
        .expect("place vm");
}

/// Creates one VM through the API and returns its resource id.
async fn create_vm(
    server: &TestServer,
    token: &str,
    base: &str,
    world: &VmWorld,
    name: &str,
) -> Uuid {
    let mut body = vm_body(world);
    body["name"] = json!(name);
    let r = post_json(server, base, body, Some(token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    uuid_of(&r.json(), "resource_id")
}

/// The `needs_restart` flag of a VM.
async fn needs_restart(pool: &PgPool, vm: Uuid) -> bool {
    sqlx::query_scalar("select needs_restart from virtual_machines where id = $1")
        .bind(vm)
        .fetch_one(pool)
        .await
        .expect("read needs_restart")
}

#[tokio::test]
async fn growth_that_fits_on_the_host_passes() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    // 16 threads * 1.50 = 24 vCPUs of capacity; 65536 - 4096 = 61440 MiB
    // of memory limit: room for the growth below with margin.
    let host = seed_host(server.pool(), "node-1", 16, 65_536).await;
    let base = format!("/api/projects/{p}/vm");
    let vm = create_vm(&server, &token, &base, &world, "web-1").await;
    place_vm(server.pool(), vm, host).await;

    // 2 -> 8 vCPUs and 2048 -> 8192 MiB: both deltas fit on the host.
    let r = patch_json(
        &server,
        &format!("{base}/{vm}"),
        json!({"spec": {"vcpu": 8, "memory_mib": 8192}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    assert!(r.json()["operation_id"].as_str().is_some());
    let (vcpu, memory_mib, restart): (i16, i32, bool) = sqlx::query_as(
        "select vcpu, memory_mib, needs_restart from virtual_machines where id = $1",
    )
    .bind(vm)
    .fetch_one(server.pool())
    .await
    .expect("read vm");
    assert_eq!((vcpu, memory_mib), (8, 8192));
    assert!(!restart, "a growth must not set needs_restart");
}

#[tokio::test]
async fn growth_up_to_the_last_free_vcpu_passes() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    // 4 threads * 1.50 = 6 vCPUs; the VM holds 2, so exactly 4 more fit.
    let host = seed_host(server.pool(), "node-1", 4, 65_536).await;
    let base = format!("/api/projects/{p}/vm");
    let vm = create_vm(&server, &token, &base, &world, "web-1").await;
    place_vm(server.pool(), vm, host).await;
    let path = format!("{base}/{vm}");

    // The boundary: 2 -> 6 grows by exactly the 4 free vCPUs and passes.
    let r = patch_json(&server, &path, json!({"spec": {"vcpu": 6}}), Some(&token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);

    // One vCPU past the boundary: 6 -> 7 needs 1, the host has 0 free.
    let r = patch_json(&server, &path, json!({"spec": {"vcpu": 7}}), Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert!(
        r.text.contains("the host has no room for the vCPU growth"),
        "{}",
        r.text
    );
    let (vcpu,): (i16,) = sqlx::query_as("select vcpu from virtual_machines where id = $1")
        .bind(vm)
        .fetch_one(server.pool())
        .await
        .expect("read vm");
    assert_eq!(vcpu, 6, "the refused growth must not be stored");
}

#[tokio::test]
async fn growth_beyond_the_hosts_vcpu_room_is_refused_with_the_reason() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    // 4 threads * 1.50 = 6 vCPUs of capacity; the VM already holds 2, so
    // 4 more fit — not the 6 the 2 -> 8 growth asks for.
    let host = seed_host(server.pool(), "node-1", 4, 65_536).await;
    let base = format!("/api/projects/{p}/vm");
    let vm = create_vm(&server, &token, &base, &world, "web-1").await;
    place_vm(server.pool(), vm, host).await;

    let r = patch_json(
        &server,
        &format!("{base}/{vm}"),
        json!({"spec": {"vcpu": 8}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert!(
        r.text.contains("the host has no room for the vCPU growth"),
        "{}",
        r.text
    );
    assert!(
        r.text
            .contains("pick a smaller size, stop Virtual Machines on the host, or ask an admin"),
        "the refusal must say what to do: {}",
        r.text
    );
    let (vcpu, restart): (i16, bool) =
        sqlx::query_as("select vcpu, needs_restart from virtual_machines where id = $1")
            .bind(vm)
            .fetch_one(server.pool())
            .await
            .expect("read vm");
    assert_eq!(vcpu, 2, "the refused growth must not be stored");
    assert!(!restart);
}

#[tokio::test]
async fn growth_beyond_the_hosts_memory_is_refused_with_the_reason() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    // 8192 - 4096 = 4096 MiB of memory limit; the VM holds 2048 (+ its
    // 64 MiB overhead), so 1984 MiB are free — not the 4096 the growth asks.
    let host = seed_host(server.pool(), "node-1", 16, 8_192).await;
    let base = format!("/api/projects/{p}/vm");
    let vm = create_vm(&server, &token, &base, &world, "web-1").await;
    place_vm(server.pool(), vm, host).await;

    let r = patch_json(
        &server,
        &format!("{base}/{vm}"),
        json!({"spec": {"memory_mib": 6144}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert!(
        r.text
            .contains("the host has no room for the memory growth"),
        "{}",
        r.text
    );
    let (memory_mib, restart): (i32, bool) =
        sqlx::query_as("select memory_mib, needs_restart from virtual_machines where id = $1")
            .bind(vm)
            .fetch_one(server.pool())
            .await
            .expect("read vm");
    assert_eq!(memory_mib, 2048, "the refused growth must not be stored");
    assert!(!restart);
}

#[tokio::test]
async fn a_shrink_sets_needs_restart_and_says_so_before_applying() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let host = seed_host(server.pool(), "node-1", 16, 65_536).await;
    let base = format!("/api/projects/{p}/vm");
    let vm = create_vm(&server, &token, &base, &world, "web-1").await;
    place_vm(server.pool(), vm, host).await;
    let path = format!("{base}/{vm}");
    assert!(!needs_restart(server.pool(), vm).await);

    // A CPU shrink is accepted (hotplug grows, a shrink needs a restart)
    // and the flag is set with the spec — before the provider applies it.
    let r = patch_json(&server, &path, json!({"spec": {"vcpu": 1}}), Some(&token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    assert!(needs_restart(server.pool(), vm).await);
    let (vcpu,): (i16,) = sqlx::query_as("select vcpu from virtual_machines where id = $1")
        .bind(vm)
        .fetch_one(server.pool())
        .await
        .expect("read vm");
    assert_eq!(vcpu, 1);

    // A memory shrink keeps the flag set.
    let r = patch_json(
        &server,
        &path,
        json!({"spec": {"memory_mib": 1024}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    assert!(needs_restart(server.pool(), vm).await);

    // A later edit that is not a shrink does not clear the restart the
    // shrink still needs.
    let r = patch_json(
        &server,
        &path,
        json!({"spec": {"desired_power": "stopped"}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    assert!(needs_restart(server.pool(), vm).await);
}

#[tokio::test]
async fn growth_of_an_unplaced_vm_is_left_to_placement() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    // No host: the VM is not placed, so there is no host room to check —
    // the placement step runs the CAP-04 check through the scheduler.
    let vm = create_vm(&server, &token, &base, &world, "web-1").await;

    let r = patch_json(
        &server,
        &format!("{base}/{vm}"),
        json!({"spec": {"vcpu": 8, "memory_mib": 8192}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    assert!(!needs_restart(server.pool(), vm).await);
}
