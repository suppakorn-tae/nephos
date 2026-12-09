//! Regression tests from the PR #186 review (issue #204): a power-only
//! patch is never blocked by a removed image or a full quota, unknown spec
//! fields are refused by name, a duplicate name leaks no VMID, and the
//! quota boundaries (exact fit, one more, sum across VMs) hold.

use super::*;

/// Sets the project's quota row directly (the test is the admin here),
/// the same way `quota.rs` does.
async fn set_quota(
    pool: &PgPool,
    project: Uuid,
    max_vcpu: Option<i32>,
    max_memory_mib: Option<i64>,
) {
    sqlx::query(
        "insert into project_quotas (project_id, max_vcpu, max_memory_mib) \
         values ($1, $2, $3) \
         on conflict (project_id) do update \
         set max_vcpu = excluded.max_vcpu, max_memory_mib = excluded.max_memory_mib",
    )
    .bind(project)
    .bind(max_vcpu)
    .bind(max_memory_mib)
    .execute(pool)
    .await
    .expect("set quota");
}

/// Marks an image build removed, the way `VmProvider::validate_spec`
/// detects it (`removed_at is not null`).
async fn remove_image(pool: &PgPool, build: Uuid) {
    sqlx::query("update image_builds set removed_at = now() where id = $1")
        .bind(build)
        .execute(pool)
        .await
        .expect("remove image");
}

/// Creates one VM through the API with the world's body, a name, and
/// optional spec overrides; returns the resource id.
async fn create_vm(
    server: &TestServer,
    token: &str,
    base: &str,
    world: &VmWorld,
    name: &str,
    overrides: Value,
) -> Uuid {
    let mut body = vm_body(world);
    body["name"] = json!(name);
    for (key, value) in overrides.as_object().expect("an object") {
        body["spec"][key.as_str()] = value.clone();
    }
    let r = post_json(server, base, body, Some(token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{name}: {}", r.text);
    uuid_of(&r.json(), "resource_id")
}

/// A power-only patch is not blocked by a later change of the world: the
/// image build is removed and the vCPU quota sits exactly at the current
/// usage, yet `desired_power` still applies (VM-01, PR #186 review).
#[tokio::test]
async fn power_only_patch_works_with_image_removed_and_quota_full() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    let rid = create_vm(&server, &token, &base, &world, "web", json!({})).await;

    // The image is gone from the world's point of view, and the quota
    // (2 vCPU) is exactly what this VM already uses.
    remove_image(server.pool(), world.build).await;
    set_quota(server.pool(), p, Some(2), None).await;

    // A power-only patch skips `validate_spec` and the quota re-check.
    let r = patch_json(
        &server,
        &format!("{base}/{rid}"),
        json!({"spec": {"desired_power": "stopped"}}),
        Some(&token),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.text);
    let power: String =
        sqlx::query_scalar("select desired_power from virtual_machines where id = $1")
            .bind(rid)
            .fetch_one(server.pool())
            .await
            .expect("power");
    assert_eq!(power, "stopped");

    // A real edit is still refused while the image is removed.
    let r = patch_json(
        &server,
        &format!("{base}/{rid}"),
        json!({"spec": {"vcpu": 4}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert!(r.text.contains("the image was removed"), "{}", r.text);
}

/// An unknown field on a patch is refused with 422 and the message names
/// the field, so a typo is never silently ignored.
#[tokio::test]
async fn unknown_field_on_patch_is_refused() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    let rid = create_vm(&server, &token, &base, &world, "web", json!({})).await;

    let r = patch_json(
        &server,
        &format!("{base}/{rid}"),
        json!({"spec": {"bogus": 1}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert!(r.text.contains("bogus"), "{}", r.text);
    // The refusal changed nothing.
    let g = get_json(&server, &format!("{base}/{rid}"), Some(&token)).await;
    assert_eq!(g.json()["generation"], 1);
}

/// A create with a name already taken is refused with 409 and allocates no
/// VMID: the `vmids` count is identical before and after.
#[tokio::test]
async fn duplicate_name_create_is_409_and_leaks_no_vmid() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    create_vm(&server, &token, &base, &world, "web", json!({})).await;

    let (before,): (i64,) = sqlx::query_as("select count(*) from vmids")
        .fetch_one(server.pool())
        .await
        .expect("count");
    let body = vm_body(&world); // name "web" is already taken
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    let (after,): (i64,) = sqlx::query_as("select count(*) from vmids")
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(before, after, "the refusal leaked a VMID");
}

/// The vCPU quota boundary: with `max_vcpu = 4` and one 2-vCPU VM, a create
/// of 2 fits exactly and a create of 1 is refused with 422.
#[tokio::test]
async fn quota_boundary_allows_exact_and_refuses_one_more() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    create_vm(&server, &token, &base, &world, "web", json!({})).await;
    set_quota(server.pool(), p, Some(4), None).await;

    // 2 + 2 = 4: exactly the quota, so it is allowed.
    create_vm(&server, &token, &base, &world, "web-2", json!({"vcpu": 2})).await;
    // 4 + 1 = 5: one more than the quota, refused by name.
    let mut body = vm_body(&world);
    body["name"] = json!("web-3");
    body["spec"]["vcpu"] = json!(1);
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert!(
        r.text
            .contains("the project's vCPU quota would be exceeded"),
        "{}",
        r.text
    );
    let (n,): (i64,) = sqlx::query_as("select count(*) from virtual_machines")
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(n, 2);
}

/// The quota sums the project's VMs (the `group by` aggregation): three
/// 1024-MiB VMs fill `max_memory_mib = 3072` exactly, and a fourth of
/// 256 MiB is refused.
#[tokio::test]
async fn quota_sums_across_several_vms() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    set_quota(server.pool(), p, None, Some(3072)).await;

    for name in ["web-1", "web-2", "web-3"] {
        create_vm(
            &server,
            &token,
            &base,
            &world,
            name,
            json!({"memory_mib": 1024}),
        )
        .await;
    }
    // 3 x 1024 = 3072 exactly; 3072 + 256 exceeds it.
    let mut body = vm_body(&world);
    body["name"] = json!("web-4");
    body["spec"]["memory_mib"] = json!(256);
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert!(
        r.text
            .contains("the project's memory quota would be exceeded"),
        "{}",
        r.text
    );
    let (n,): (i64,) = sqlx::query_as("select count(*) from virtual_machines")
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(n, 3);
}
