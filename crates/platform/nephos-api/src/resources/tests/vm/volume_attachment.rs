//! Exercise the attachment spec through the generic resource PATCH route.

use super::*;

#[tokio::test]
async fn volume_patch_checks_project_and_host_and_null_only_changes_desired_state() {
    let server = TestServer::start_with_specs(|pool| {
        KindSpecs::new()
            .with(Arc::new(VmSpecStore::new(pool.clone())))
            .with(Arc::new(VolumeSpecStore))
    })
    .await
    .expect("test database");
    let pool = server.pool();
    seed_volume_storage(pool).await;
    let (_, token) = signed_in(&server, "tae", false).await;
    let project = project(&server, &token).await;
    let world = seed_vm_world(pool, project).await;
    let response = post_json(
        &server,
        &format!("/api/projects/{project}/vm"),
        vm_body(&world),
        Some(&token),
    )
    .await;
    assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
    let vm = uuid_of(&response.json(), "resource_id");
    let base = format!("/api/projects/{project}/volume");
    let response = post_json(&server, &base, json!({"spec":{"size_gib":1}}), Some(&token)).await;
    assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
    let volume = uuid_of(&response.json(), "resource_id");
    let path = format!("{base}/{volume}");
    let patch = |vm_id: Value| {
        patch_json(
            &server,
            &path,
            json!({"spec":{"vm_id":vm_id}}),
            Some(&token),
        )
    };

    let foreign: Uuid =
        sqlx::query_scalar("insert into projects (name) values ('foreign') returning id")
            .fetch_one(pool)
            .await
            .unwrap();
    sqlx::query("update resources set project_id = $2 where id = $1")
        .bind(vm)
        .bind(foreign)
        .execute(pool)
        .await
        .unwrap();
    let response = patch(json!(vm)).await;
    assert_eq!(
        response.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        response.text
    );

    sqlx::query("update resources set project_id = $2 where id = $1")
        .bind(vm)
        .bind(project)
        .execute(pool)
        .await
        .unwrap();
    let other_host: Uuid = sqlx::query_scalar(
        "insert into hosts (name, pve_node, cpu_threads, memory_mib)
         values ('node-2', 'node-2', 8, 8192) returning id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query("update virtual_machines set host_id = $2 where id = $1")
        .bind(vm)
        .bind(other_host)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("update volumes set storage_id = (select id from host_storages) where id = $1")
        .bind(volume)
        .execute(pool)
        .await
        .unwrap();
    let response = patch(json!(vm)).await;
    assert_eq!(response.status, StatusCode::CONFLICT, "{}", response.text);
    assert!(response.text.contains("move required"), "{}", response.text);

    sqlx::query(
        "update virtual_machines set host_id = (select host_id from host_storages) where id = $1",
    )
    .bind(vm)
    .execute(pool)
    .await
    .unwrap();
    let response = patch(json!(vm)).await;
    assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
    let detail = get_json(&server, &path, Some(&token)).await.json();
    assert_eq!(detail["spec"]["vm_id"], json!(vm));
    assert_eq!(detail["generation"], 2);

    for (size, expected) in [
        (3, StatusCode::ACCEPTED),
        (2, StatusCode::CONFLICT),
        (3, StatusCode::ACCEPTED),
        (0, StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let response = patch_json(
            &server,
            &path,
            json!({"spec":{"size_gib":size}}),
            Some(&token),
        )
        .await;
        assert_eq!(response.status, expected, "{}", response.text);
    }
    let detail = get_json(&server, &path, Some(&token)).await.json();
    assert_eq!(detail["spec"]["size_gib"], 3);
    assert_eq!(detail["spec"]["vm_id"], json!(vm));

    sqlx::query("update volumes set vm_id = $2, scsi_slot = 1 where id = $1")
        .bind(volume)
        .bind(vm)
        .execute(pool)
        .await
        .unwrap();
    let response = patch(Value::Null).await;
    assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
    let observed: (Option<Uuid>, Option<Uuid>, Option<i16>) =
        sqlx::query_as("select desired_vm_id, vm_id, scsi_slot from volumes where id = $1")
            .bind(volume)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(observed, (None, Some(vm), Some(1)));
}
