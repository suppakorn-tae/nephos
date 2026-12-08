//! VM spec store tests: creating rows, bad specs, pinned hosts and the create form.

use super::*;

#[tokio::test]
async fn real_vm_store_creates_row_and_patches_desired_power() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");

    // Create writes the virtual_machines row (with defaults) and an operation.
    let r = post_json(&server, &base, vm_body(&world), Some(&token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let rid = uuid_of(&r.json(), "resource_id");
    let op = uuid_of(&r.json(), "operation_id");
    let (vmid, power, vcpu): (i32, String, i16) =
        sqlx::query_as("select vmid, desired_power, vcpu from virtual_machines where id = $1")
            .bind(rid)
            .fetch_one(server.pool())
            .await
            .expect("vm row");
    assert!(vmid >= 10_000);
    assert_eq!((power.as_str(), vcpu), ("running", 2));
    let o = get_json(&server, &format!("/api/operations/{op}"), Some(&token)).await;
    assert_eq!(o.json()["action"], "create");

    // PATCH with only desired_power stores it and queues an update.
    let path = format!("{base}/{rid}");
    let r = patch_json(
        &server,
        &path,
        json!({"spec": {"desired_power": "stopped"}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let power: String =
        sqlx::query_scalar("select desired_power from virtual_machines where id = $1")
            .bind(rid)
            .fetch_one(server.pool())
            .await
            .expect("power");
    assert_eq!(power, "stopped");
    let g = get_json(&server, &path, Some(&token)).await;
    assert_eq!(g.json()["spec"]["desired_power"], "stopped");
    assert_eq!(g.json()["spec"]["vcpu"], 2);
    assert_eq!(g.json()["spec"]["cpu_type"], "x86-64-v3");
    assert_eq!(g.json()["generation"], 2);

    // A resize keeps the other fields.
    let r = patch_json(&server, &path, json!({"spec": {"vcpu": 4}}), Some(&token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let g = get_json(&server, &path, Some(&token)).await;
    assert_eq!(g.json()["spec"]["vcpu"], 4);
    assert_eq!(g.json()["spec"]["desired_power"], "stopped");
}

#[tokio::test]
async fn real_vm_store_refuses_bad_specs() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");

    let mut body = vm_body(&world);
    body["spec"]["vcpu"] = json!(64);
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);

    let mut body = vm_body(&world);
    body["spec"]["desired_power"] = json!("sideways");
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);

    let mut body = vm_body(&world);
    body["spec"]["colour"] = json!("red");
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);

    let mut body = vm_body(&world);
    body["spec"]["subnet_id"] = json!(Uuid::now_v7());
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);

    let mut body = vm_body(&world);
    body["spec"].as_object_mut().expect("object").remove("vcpu");
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);

    // Nothing was created.
    let (n,): (i64,) = sqlx::query_as("select count(*) from virtual_machines")
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(n, 0);

    // PATCH errors on an existing VM.
    let r = post_json(&server, &base, vm_body(&world), Some(&token)).await;
    let rid = uuid_of(&r.json(), "resource_id");
    let path = format!("{base}/{rid}");
    for spec in [
        json!({"desired_power": "sideways"}),
        json!({"vcpu": 0}),
        json!({"boot_disk_gib": 10}),
        json!({"subnet_id": Uuid::now_v7()}),
    ] {
        let r = patch_json(&server, &path, json!({ "spec": spec }), Some(&token)).await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{spec}: {}",
            r.text
        );
    }
    let g = get_json(&server, &path, Some(&token)).await;
    assert_eq!(g.json()["generation"], 1);
}

// ---- login keys, password and pinned host on the VM spec (KEY-01..04, VM-08) ----
#[tokio::test]
async fn pinned_host_is_admin_only() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_owner, token) = signed_in(&server, "tae", false).await;
    let (_admin, admin_token) = signed_in(&server, "root", true).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let host: Uuid = sqlx::query_scalar(
        "insert into hosts (name, pve_node, cpu_threads, memory_mib) \
         values ('node-1', 'node-1', 16, 32768) returning id",
    )
    .fetch_one(server.pool())
    .await
    .expect("host");
    let base = format!("/api/projects/{p}/vm");
    let mut body = vm_body(&world);
    body["spec"]["pinned_host_id"] = json!(host);

    let r = post_json(&server, &base, body.clone(), Some(&token)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    let r = post_json(&server, &base, body, Some(&admin_token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
}

// ---- lists for the Create VM form ----

#[tokio::test]
async fn create_form_lists_and_their_access() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_owner, token) = signed_in(&server, "tae", false).await;
    let (_stranger, stranger) = signed_in(&server, "stranger", false).await;
    let (_admin, admin) = signed_in(&server, "root", true).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    sqlx::query("update storage_classes set is_default = true where id = $1")
        .bind(world.class)
        .execute(server.pool())
        .await
        .expect("default class");
    sqlx::query(
        "insert into hosts (name, pve_node, cpu_threads, memory_mib) \
         values ('node-1', 'node-1', 16, 32768)",
    )
    .execute(server.pool())
    .await
    .expect("host");

    // Anonymous callers get 401 everywhere.
    for path in ["/api/shapes", "/api/storage-classes", "/api/hosts"] {
        let r = get_json(&server, path, None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{path}");
    }
    let r = get_json(&server, &format!("/api/projects/{p}/subnets"), None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    // Shapes: any signed-in member reads them.
    let r = get_json(&server, "/api/shapes", Some(&token)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert!(!r.json().as_array().expect("series").is_empty());

    // Storage classes with the default marked.
    let r = get_json(&server, "/api/storage-classes", Some(&token)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json()[0]["name"], "flex");
    assert_eq!(r.json()[0]["is_default"], true);

    // Hosts: administrators only.
    let r = get_json(&server, "/api/hosts", Some(&token)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    let r = get_json(&server, "/api/hosts", Some(&admin)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json()[0]["name"], "node-1");
    assert_eq!(r.json()[0]["maintenance"], false);

    // Subnets: members read them, non-members get 404.
    let r = get_json(&server, &format!("/api/projects/{p}/subnets"), Some(&token)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    assert_eq!(r.json()[0]["id"], json!(world.subnet));
    assert_eq!(r.json()[0]["cidr"], "172.16.5.0/24");
    assert_eq!(r.json()[0]["vpc_name"], "net");
    let r = get_json(
        &server,
        &format!("/api/projects/{p}/subnets"),
        Some(&stranger),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
}

#[tokio::test]
async fn pinned_host_refusal_does_not_reveal_whether_the_host_exists() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_owner, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let mut body = vm_body(&world);
    body["spec"]["pinned_host_id"] = json!(Uuid::now_v7());
    let r = post_json(
        &server,
        &format!("/api/projects/{p}/vm"),
        body,
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
}
