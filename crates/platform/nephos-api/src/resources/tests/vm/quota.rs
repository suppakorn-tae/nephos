//! Quota re-check tests (issue #202): concurrent creates and resizes cannot
//! overshoot `project_quotas`, a refused create leaves no VMID behind, and a
//! shrinking edit is never blocked by a quota the project already exceeds.

use super::*;

/// Sets the project's quota row directly (the test is the admin here).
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

#[tokio::test]
async fn concurrent_creates_cannot_exceed_the_vcpu_quota() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    // Exactly one 4-vCPU VM fits.
    set_quota(server.pool(), p, Some(4), None).await;
    let base = format!("/api/projects/{p}/vm");
    let mut body = vm_body(&world);
    body["name"] = json!("web-1");
    body["spec"]["vcpu"] = json!(4);
    let mut other = body.clone();
    other["name"] = json!("web-2");

    // Both may pass `validate` (it runs before the transaction); only the
    // quota lock inside `insert` can keep the second one out.
    let (a, b) = tokio::join!(
        post_json(&server, &base, body, Some(&token)),
        post_json(&server, &base, other, Some(&token)),
    );
    let accepted = [a.status.is_success(), b.status.is_success()]
        .iter()
        .filter(|ok| **ok)
        .count();
    assert_eq!(
        accepted, 1,
        "a: {} {}\nb: {} {}",
        a.status, a.text, b.status, b.text
    );
    let refused = if a.status.is_success() { &b } else { &a };
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    // The refusal must be the quota check, not a database error.
    assert!(
        refused
            .text
            .contains("the project's vCPU quota would be exceeded"),
        "{}",
        refused.text
    );
    let (n,): (i64,) = sqlx::query_as("select count(*) from virtual_machines")
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(n, 1);
}

#[tokio::test]
async fn concurrent_resizes_cannot_exceed_the_memory_quota() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    let id1 = create_vm(&server, &token, &base, &world, "web-1").await;
    let id2 = create_vm(&server, &token, &base, &world, "web-2").await;
    // Two VMs at 2048 MiB; the quota fits exactly one grow to 4096:
    // 2048 + 4096 = 6144, but not two: 4096 + 4096 = 8192.
    set_quota(server.pool(), p, None, Some(6144)).await;

    let path1 = format!("{base}/{id1}");
    let path2 = format!("{base}/{id2}");
    let (a, b) = tokio::join!(
        patch_json(
            &server,
            &path1,
            json!({"spec": {"memory_mib": 4096}}),
            Some(&token)
        ),
        patch_json(
            &server,
            &path2,
            json!({"spec": {"memory_mib": 4096}}),
            Some(&token)
        ),
    );
    let accepted = [a.status.is_success(), b.status.is_success()]
        .iter()
        .filter(|ok| **ok)
        .count();
    assert_eq!(
        accepted, 1,
        "a: {} {}\nb: {} {}",
        a.status, a.text, b.status, b.text
    );
    let refused = if a.status.is_success() { &b } else { &a };
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    // The refusal must be the quota check, not a database error.
    assert!(
        refused
            .text
            .contains("the project's memory quota would be exceeded"),
        "{}",
        refused.text
    );
    let grown: (i64,) =
        sqlx::query_as("select count(*) from virtual_machines where memory_mib = 4096")
            .fetch_one(server.pool())
            .await
            .expect("count");
    assert_eq!(grown.0, 1);
}

#[tokio::test]
async fn a_refused_create_leaves_no_vmid() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    // No quota row yet, so `validate` would pass.
    let store = VmSpecStore::new(server.pool().clone());
    let (before,): (i64,) = sqlx::query_as("select count(*) from vmids")
        .fetch_one(server.pool())
        .await
        .expect("count");
    // Lower the quota to 0 just before the call: `enforce` refuses inside the
    // transaction, after the VMID was allocated on it.
    set_quota(server.pool(), p, Some(0), None).await;
    let id = Uuid::now_v7();
    let mut tx = server.pool().begin().await.expect("begin");
    sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, 'vm', 'web')")
        .bind(id)
        .bind(p)
        .execute(&mut *tx)
        .await
        .expect("resource row");
    let err = store
        .insert(&mut tx, id, &vm_body(&world)["spec"])
        .await
        .expect_err("the quota refuses");
    // The refusal must be the quota check with its exact reason, not a
    // database error that would pass this test for the wrong reason.
    assert_eq!(
        err.to_string(),
        "the project's vCPU quota would be exceeded",
        "expected the quota refusal, got {err:?}"
    );
    drop(tx); // rolls back: the allocated VMID goes with it
    let (after,): (i64,) = sqlx::query_as("select count(*) from vmids")
        .fetch_one(server.pool())
        .await
        .expect("count");
    assert_eq!(before, after);
}

#[tokio::test]
async fn shrinking_a_vm_is_allowed_over_quota() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    let id = create_vm(&server, &token, &base, &world, "web").await;
    // The quota is already exceeded: 1024 MiB max, the VM has 2048.
    set_quota(server.pool(), p, None, Some(1024)).await;

    // Shrinking is never blocked by a quota the project already exceeds.
    let r = patch_json(
        &server,
        &format!("{base}/{id}"),
        json!({"spec": {"memory_mib": 1024}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let memory: (i32,) = sqlx::query_as("select memory_mib from virtual_machines where id = $1")
        .bind(id)
        .fetch_one(server.pool())
        .await
        .expect("memory");
    assert_eq!(memory.0, 1024);
}
