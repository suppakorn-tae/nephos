//! PATCH re-check tests (issue #203): the locked row decides shrink and
//! immutables, the serde CPU spelling is refused, and sizes have upper bounds.

use super::*;

#[tokio::test]
async fn shrink_is_refused_even_if_validate_saw_an_older_row() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    let r = post_json(&server, &base, vm_body(&world), Some(&token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let rid = uuid_of(&r.json(), "resource_id");
    // The disk grows behind `validate`'s back; a PATCH that shrinks to the
    // size `validate` saw must still be refused on the locked row.
    sqlx::query("update virtual_machines set boot_disk_gib = 40 where id = $1")
        .bind(rid)
        .execute(server.pool())
        .await
        .expect("grow the disk");
    let store = VmSpecStore::new(server.pool().clone());
    let mut tx = server.pool().begin().await.expect("begin");
    let err = store
        .update(&mut tx, rid, &json!({"boot_disk_gib": 20}))
        .await
        .expect_err("the shrink is refused");
    match err {
        SpecError::Invalid { reason, .. } => {
            assert_eq!(reason, "the boot disk cannot shrink");
        }
        other => panic!("expected an invalid spec, got {other:?}"),
    }
    drop(tx); // rolls back
}

#[tokio::test]
async fn serde_cpu_spelling_is_refused() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    let mut body = vm_body(&world);
    body["spec"]["cpu_type"] = json!("x86-64--v3");
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert!(
        r.text.contains("`cpu_type` must be `x86-64-v3` or `host`"),
        "{}",
        r.text
    );
}

#[tokio::test]
async fn real_cpu_spelling_is_accepted() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    let mut body = vm_body(&world);
    body["spec"]["cpu_type"] = json!("x86-64-v3");
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert!(r.status.is_success(), "{}", r.text);
    let rid = uuid_of(&r.json(), "resource_id");
    let g = get_json(&server, &format!("{base}/{rid}"), Some(&token)).await;
    assert_eq!(g.json()["spec"]["cpu_type"], "x86-64-v3");
}

#[tokio::test]
async fn uppercase_uuid_for_an_immutable_field_is_not_a_change() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    let r = post_json(&server, &base, vm_body(&world), Some(&token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let rid = uuid_of(&r.json(), "resource_id");
    // The same subnet id in upper case: an id compares as a UUID value.
    let r = patch_json(
        &server,
        &format!("{base}/{rid}"),
        json!({"spec": {"subnet_id": world.subnet.to_string().to_uppercase()}}),
        Some(&token),
    )
    .await;
    assert!(r.status.is_success(), "{}", r.text);
}

#[tokio::test]
async fn different_subnet_is_refused() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    let r = post_json(&server, &base, vm_body(&world), Some(&token)).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let rid = uuid_of(&r.json(), "resource_id");
    let r = patch_json(
        &server,
        &format!("{base}/{rid}"),
        json!({"spec": {"subnet_id": Uuid::now_v7()}}),
        Some(&token),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert!(
        r.text.contains("subnet_id"),
        "the refusal must name the field: {}",
        r.text
    );
}

#[tokio::test]
async fn memory_over_1_tib_is_refused() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    let mut body = vm_body(&world);
    body["spec"]["memory_mib"] = json!(1_048_577); // 1 TiB + 1 MiB
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert!(
        r.text.contains("memory must be between 256 MiB and 1 TiB"),
        "{}",
        r.text
    );
}

#[tokio::test]
async fn disk_over_64_tib_is_refused() {
    let Some(server) = TestServer::start_real().await else {
        return;
    };
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    let mut body = vm_body(&world);
    body["spec"]["boot_disk_gib"] = json!(65_537); // 64 TiB + 1 GiB
    let r = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    assert!(
        r.text
            .contains("the boot disk must be between 1 GiB and 64 TiB"),
        "{}",
        r.text
    );
}

#[tokio::test]
async fn backup_schedule_defaults_off_and_can_be_set_changed_or_cleared() {
    let server = TestServer::start_real()
        .await
        .expect("backup schedule API needs Postgres");
    let (_u, token) = signed_in(&server, "tae", false).await;
    let p = project(&server, &token).await;
    let world = seed_vm_world(server.pool(), p).await;
    let base = format!("/api/projects/{p}/vm");
    let created = post_json(&server, &base, vm_body(&world), Some(&token)).await;
    assert_eq!(created.status, StatusCode::ACCEPTED, "{}", created.text);
    let rid = uuid_of(&created.json(), "resource_id");
    let path = format!("{base}/{rid}");
    let view = get_json(&server, &path, Some(&token)).await;
    assert_eq!(view.status, StatusCode::OK);
    assert_eq!(
        view.json()["spec"].get("backup_schedule"),
        Some(&Value::Null)
    );

    for schedule in [
        json!({"time": "01:30", "keep": 2, "weekday": null}),
        json!({"time": "23:59", "keep": 4, "weekday": "sun"}),
        Value::Null,
    ] {
        let patch = json!({"spec": {"backup_schedule": schedule}});
        let response = patch_json(&server, &path, patch, Some(&token)).await;
        assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
        let view = get_json(&server, &path, Some(&token)).await;
        assert_eq!(view.json()["spec"]["backup_schedule"], schedule);
    }

    for schedule in [
        json!({"time": "24:00", "keep": 2}),
        json!({"time": "01:00", "keep": 0}),
        json!({"time": "01:00", "keep": 2, "weekday": "daily"}),
    ] {
        let patch = json!({"spec": {"backup_schedule": schedule}});
        let response = patch_json(&server, &path, patch, Some(&token)).await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            response.text
        );
    }
}
