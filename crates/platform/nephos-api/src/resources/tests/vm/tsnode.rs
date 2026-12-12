//! Generic route coverage for Tailscale node resource validation.

use super::*;
use crate::resources::TsnodeSpecStore;

#[tokio::test]
async fn tsnode_targets_connections_and_duplicates() {
    let Some(server) = TestServer::start_with(|_| Arc::new(TsnodeSpecStore)).await else {
        return;
    };
    let (_, token) = signed_in(&server, "tae", false).await;
    let a = project(&server, &token).await;
    let b = uuid_of(
        &post_json(
            &server,
            "/api/projects",
            json!({"name":"beta"}),
            Some(&token),
        )
        .await
        .json(),
        "id",
    );
    let world = seed_vm_world(server.pool(), b).await;
    let vpc: Uuid = sqlx::query_scalar("select vpc_id from subnets where id = $1")
        .bind(world.subnet)
        .fetch_one(server.pool())
        .await
        .unwrap();
    let vm = vpc::bare_resource(server.pool(), b, "vm", "guest").await;
    sqlx::query("insert into vmids (vmid, purpose) values (10000, 'vm')")
        .execute(server.pool())
        .await
        .unwrap();
    sqlx::query("insert into virtual_machines (id, vmid, subnet_id, image_build_id, vcpu, memory_mib, boot_disk_gib, boot_storage_class_id, mac_address, login_user) values ($1, 10000, $2, $3, 2, 2048, 20, $4, '02:00:00:00:00:01', 'debian')")
        .bind(vm).bind(world.subnet).bind(world.build).bind(world.class).execute(server.pool()).await.unwrap();
    let path = format!("/api/projects/{a}/tsnode");
    let specs = [
        json!({"node_type":"machine", "vm_id":vm}),
        json!({"node_type":"network", "vpc_id":vpc}),
    ];
    for spec in &specs {
        let response = post_json(&server, &path, json!({"spec":spec}), Some(&token)).await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            response.text
        );
    }
    // Move the targets into the project to isolate the missing-connection check.
    sqlx::query("update resources set project_id = $1 where id = any($2)")
        .bind(a)
        .bind(&[vm, vpc][..])
        .execute(server.pool())
        .await
        .unwrap();
    let missing = post_json(&server, &path, json!({"spec":specs[0]}), Some(&token)).await;
    assert_eq!(
        missing.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        missing.text
    );
    assert!(missing.text.contains("no Tailscale connection"));
    sqlx::query("with secret as (insert into secrets (purpose, key_id, nonce, ciphertext) values ('test', 'test', decode(repeat('00',24), 'hex'), '\\x00') returning id) insert into tailscale_connections (name, tailnet, oauth_client_id, oauth_secret_id) select 'test', 'example.com', 'client', id from secret").execute(server.pool()).await.unwrap();
    for (index, spec) in specs.iter().enumerate() {
        let first = post_json(
            &server,
            &path,
            json!({"name":format!("node-{index}"), "spec":spec}),
            Some(&token),
        )
        .await;
        assert_eq!(first.status, StatusCode::ACCEPTED, "{}", first.text);
        let id = uuid_of(&first.json(), "resource_id");
        let detail = get_json(&server, &format!("{path}/{id}"), Some(&token)).await;
        assert_eq!(detail.json()["spec"], *spec);
        let duplicate = post_json(
            &server,
            &path,
            json!({"name":format!("duplicate-{index}"), "spec":spec}),
            Some(&token),
        )
        .await;
        assert_eq!(duplicate.status, StatusCode::CONFLICT, "{}", duplicate.text);
    }
}
