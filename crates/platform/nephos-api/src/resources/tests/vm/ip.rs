//! Generic pseudo-public IP routes against actual pools and Virtual Machines.

use nephos_engine::{operations::Registry, queue::Queue, reconcile::Reconciler};

use super::*;
use crate::resources::IpSpecStore;

async fn setup() -> Option<(TestServer, String, Uuid, Uuid)> {
    let server = TestServer::start_with_specs(|pool| {
        KindSpecs::new()
            .with(Arc::new(IpSpecStore))
            .with(Arc::new(VmSpecStore::new(pool.clone())))
    })
    .await?;
    let (_, token) = signed_in(&server, "ip-owner", false).await;
    let project = project(&server, &token).await;
    let pool_id = ip_pool(server.pool(), "lan", "10.10.40.0/24").await;
    Some((server, token, project, pool_id))
}

async fn ip_pool(pool: &PgPool, name: &str, cidr: &str) -> Uuid {
    sqlx::query_scalar(
        "insert into ip_pools (name, subnet, range_start, range_end, gateway)
         values ($1, $2::cidr, '10.10.40.100', '10.10.40.100', '10.10.40.1') returning id",
    )
    .bind(name)
    .bind(cidr)
    .fetch_one(pool)
    .await
    .expect("IP pool")
}

async fn create_vm(server: &TestServer, token: &str, project: Uuid) -> Uuid {
    let world = seed_vm_world(server.pool(), project).await;
    let response = post_json(
        server,
        &format!("/api/projects/{project}/vm"),
        vm_body(&world),
        Some(token),
    )
    .await;
    assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
    uuid_of(&response.json(), "resource_id")
}

#[tokio::test]
async fn ip_allocate_attach_detach_and_release() {
    let Some((server, token, project, pool_id)) = setup().await else {
        return;
    };
    let vm_id = create_vm(&server, &token, project).await;
    let collection = format!("/api/projects/{project}/ip");
    let body = json!({"spec":{"pool_id":pool_id}});
    let owned = post_json(
        &server,
        &collection,
        json!({"parent_id":vm_id, "spec":{"pool_id":pool_id}}),
        Some(&token),
    )
    .await;
    assert_eq!(
        owned.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        owned.text
    );
    let created = post_json(&server, &collection, body.clone(), Some(&token)).await;
    assert_eq!(created.status, StatusCode::ACCEPTED, "{}", created.text);
    let ip = uuid_of(&created.json(), "resource_id");
    let path = format!("{collection}/{ip}");
    for (attachment, patch) in [
        (Value::Null, false),
        (json!(vm_id), true),
        (Value::Null, true),
    ] {
        if patch {
            let response = patch_json(
                &server,
                &path,
                json!({"spec":{"vm_id":attachment}}),
                Some(&token),
            )
            .await;
            assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
        }
        let detail = get_json(&server, &path, Some(&token)).await;
        assert_eq!(
            detail.json()["spec"],
            json!({"pool_id":pool_id,"address":"10.10.40.100","vm_id":attachment})
        );
    }
    let busy = post_json(&server, &collection, body.clone(), Some(&token)).await;
    assert_eq!(busy.status, StatusCode::CONFLICT, "{}", busy.text);

    let deleted = delete_json(&server, &path, Some(&token)).await;
    assert_eq!(deleted.status, StatusCode::ACCEPTED, "{}", deleted.text);
    let operation = uuid_of(&deleted.json(), "operation_id");
    let pending = post_json(&server, &collection, body.clone(), Some(&token)).await;
    assert_eq!(pending.status, StatusCode::CONFLICT, "{}", pending.text);
    let db = server.pool();
    let worker = Reconciler::new(db.clone(), Queue::new(db), Registry::new());
    worker
        .reconcile_operation(ip, Some(operation))
        .await
        .expect("finish deleting IP");
    assert_eq!(
        get_json(&server, &path, Some(&token)).await.status,
        StatusCode::NOT_FOUND
    );
    let reused = post_json(&server, &collection, body, Some(&token)).await;
    assert_eq!(reused.status, StatusCode::ACCEPTED, "{}", reused.text);
}

#[tokio::test]
async fn ip_quota_counts_unattached_reservations_under_concurrent_create() {
    let Some((server, token, project, pool_id)) = setup().await else {
        return;
    };
    sqlx::query("update ip_pools set range_end = '10.10.40.101' where id = $1")
        .bind(pool_id)
        .execute(server.pool())
        .await
        .expect("enlarge pool");
    sqlx::query("insert into project_quotas (project_id, max_pseudo_public_ips) values ($1, 1)")
        .bind(project)
        .execute(server.pool())
        .await
        .expect("quota");
    let path = format!("/api/projects/{project}/ip");
    let body = json!({"spec":{"pool_id":pool_id}});
    let (a, b) = tokio::join!(
        post_json(&server, &path, body.clone(), Some(&token)),
        post_json(&server, &path, body, Some(&token)),
    );
    let (accepted, refused) = if a.status == StatusCode::ACCEPTED {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(accepted.status, StatusCode::ACCEPTED, "{}", accepted.text);
    assert_eq!(
        refused.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        refused.text
    );
    assert!(
        refused.text.contains("quota would be exceeded"),
        "{}",
        refused.text
    );
}

#[tokio::test]
async fn ip_refuses_other_projects_vm_and_address_held_in_another_pool() {
    let Some((server, token, project, pool_id)) = setup().await else {
        return;
    };
    let (_, other_token) = signed_in(&server, "other-owner", false).await;
    let other = post_json(
        &server,
        "/api/projects",
        json!({"name":"beta"}),
        Some(&other_token),
    )
    .await;
    assert_eq!(other.status, StatusCode::CREATED, "{}", other.text);
    let other = uuid_of(&other.json(), "id");
    let foreign_vm = create_vm(&server, &other_token, other).await;
    let path = format!("/api/projects/{project}/ip");
    let created = post_json(
        &server,
        &path,
        json!({"spec":{"pool_id":pool_id}}),
        Some(&token),
    )
    .await;
    assert_eq!(created.status, StatusCode::ACCEPTED, "{}", created.text);
    let id = uuid_of(&created.json(), "resource_id");
    let path = format!("{path}/{id}");
    let refused = patch_json(
        &server,
        &path,
        json!({"spec":{"vm_id":foreign_vm}}),
        Some(&token),
    )
    .await;
    assert_eq!(
        refused.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        refused.text
    );
    let detail = get_json(&server, &path, Some(&token)).await;
    assert_eq!(detail.json()["spec"]["vm_id"], Value::Null);

    let overlap = ip_pool(server.pool(), "overlap", "10.10.40.0/25").await;
    let refused = post_json(
        &server,
        &format!("/api/projects/{other}/ip"),
        json!({"spec":{"pool_id":overlap}}),
        Some(&other_token),
    )
    .await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.text);
}
