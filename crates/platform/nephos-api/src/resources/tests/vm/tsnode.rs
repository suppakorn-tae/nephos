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
        json!({"node_type":"machine", "vm_id":vm, "device_id":"n-123"}),
        json!({"node_type":"network", "vpc_id":vpc}),
    ];
    let missing = post_json(
        &server,
        &format!("/api/projects/{b}/tsnode"),
        json!({"name":"missing-connection", "spec":specs[0]}),
        Some(&token),
    )
    .await;
    assert_eq!(
        missing.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        missing.text
    );
    assert!(missing.text.contains("no Tailscale connection"));
    sqlx::query("with secret as (insert into secrets (purpose, key_id, nonce, ciphertext) values ('test', 'test', decode(repeat('00',24), 'hex'), decode('00', 'hex')) returning id) insert into tailscale_connections (name, tailnet, oauth_client_id, oauth_secret_id) select 'test', 'example.com', 'client', id from secret").execute(server.pool()).await.unwrap();
    for spec in &specs {
        let response = post_json(
            &server,
            &path,
            json!({"name":"foreign-target", "spec":spec}),
            Some(&token),
        )
        .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            response.text
        );
        assert!(
            response
                .text
                .contains("the target is not available in this project"),
            "{}",
            response.text
        );
    }
    // Move the targets into the project to exercise successful creation.
    sqlx::query("update resources set project_id = $1 where id = any($2)")
        .bind(a)
        .bind(&[vm, vpc][..])
        .execute(server.pool())
        .await
        .unwrap();
    for invalid in [
        json!({"node_type":"machine", "vm_id":vm, "device_id":"", "hostname":"host"}),
        json!({"node_type":"machine", "vm_id":vm, "hostname":" "}),
    ] {
        let response = post_json(&server, &path, json!({"spec":invalid}), Some(&token)).await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            response.text
        );
    }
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

#[tokio::test]
async fn vm_create_queues_a_machine_node_only_on_opt_in() {
    let Some(server) = TestServer::start_with_specs(|pool| {
        KindSpecs::new()
            .with(Arc::new(VmSpecStore::new(pool.clone())))
            .with(Arc::new(TsnodeSpecStore))
    })
    .await
    else {
        return;
    };
    let (_, token) = signed_in(&server, "tae", false).await;
    let project = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), project).await;
    let path = format!("/api/projects/{project}/vm");
    let mut body = vm_body(&world);
    body["spec"]["tailscale"] = json!(true);
    let absent = post_json(&server, &path, body.clone(), Some(&token)).await;
    assert_eq!(
        absent.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        absent.text
    );

    // Reuse the same name to prove the refused write rolled back the VM.
    let default_vm = post_json(&server, &path, vm_body(&world), Some(&token)).await;
    assert_eq!(
        default_vm.status,
        StatusCode::ACCEPTED,
        "{}",
        default_vm.text
    );
    let default_id = uuid_of(&default_vm.json(), "resource_id");
    sqlx::query(
        "with secret as (insert into secrets (purpose, key_id, nonce, ciphertext)
        values ('test', 'test', decode(repeat('00',24), 'hex'), decode('00', 'hex')) returning id)
        insert into tailscale_connections (name, tailnet, oauth_client_id, oauth_secret_id)
        select 'test', 'example.com', 'client', id from secret",
    )
    .execute(server.pool())
    .await
    .unwrap();
    body["name"] = json!("tailscale-vm");
    let opted_in = post_json(&server, &path, body, Some(&token)).await;
    assert_eq!(opted_in.status, StatusCode::ACCEPTED, "{}", opted_in.text);
    let vm = uuid_of(&opted_in.json(), "resource_id");
    let rows: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
        "select t.vm_id, r.parent_id, o.status::text from tailscale_nodes t
         join resources r on r.id = t.id join operations o on o.resource_id = t.id
         join jobs j on j.operation_id = o.id where t.vm_id in ($1, $2)",
    )
    .bind(default_id)
    .bind(vm)
    .fetch_all(server.pool())
    .await
    .unwrap();
    assert_eq!(rows, [(vm, vm, "queued".into())]);
}
