//! Covers VM attachment validation and transactional association updates.

use super::*;
use crate::resources::tests::delete_json;

async fn setup() -> Option<(TestServer, String, Uuid)> {
    let server = TestServer::start_with_specs(|pool| {
        KindSpecs::new()
            .with(Arc::new(VmSpecStore::new(pool.clone())))
            .with(Arc::new(crate::resources::SecgroupSpecStore))
    })
    .await;
    assert!(server.is_some() || std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
    let server = server?;
    let (_, token) = signed_in(&server, "group-owner", false).await;
    let own = project(&server, &token).await;
    Some((server, token, own))
}

async fn group(server: &TestServer, token: &str, project: Uuid, name: &str) -> Uuid {
    let response = post_json(
        server,
        &format!("/api/projects/{project}/secgroup"),
        json!({"name": name, "spec": {"rules": []}}),
        Some(token),
    )
    .await;
    assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
    uuid_of(&response.json(), "resource_id")
}

#[tokio::test]
async fn group_attachments_round_trip_and_sync_positions() {
    let Some((server, token, project)) = setup().await else {
        return;
    };
    let a = group(&server, &token, project, "a").await;
    let b = group(&server, &token, project, "b").await;
    let c = group(&server, &token, project, "c").await;
    let world = seed_vm_world(server.pool(), project).await;
    let base = format!("/api/projects/{project}/vm");
    let mut body = vm_body(&world);
    body["spec"]["security_group_ids"] = json!([a, b]);
    let response = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
    let vm = uuid_of(&response.json(), "resource_id");
    let path = format!("{base}/{vm}");
    let group_path = format!("/api/projects/{project}/secgroup/{a}");
    let refused = delete_json(&server, &group_path, Some(&token)).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.text);

    for (patch, expected) in [
        (None, vec![a, b]),
        (Some(json!({"security_group_ids": [c, a]})), vec![c, a]),
        (Some(json!({"desired_power": "stopped"})), vec![c, a]),
        (Some(json!({"security_group_ids": []})), vec![]),
    ] {
        if let Some(patch) = patch {
            let response = patch_json(&server, &path, json!({"spec": patch}), Some(&token)).await;
            assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
        }
        let detail = get_json(&server, &path, Some(&token)).await.json();
        assert_eq!(detail["spec"]["security_group_ids"], json!(expected));
        let pairs: Vec<(Uuid, i16)> = sqlx::query_as(
            "select security_group_id, position from vm_security_groups where vm_id = $1 order by position",
        )
        .bind(vm)
        .fetch_all(server.pool())
        .await
        .unwrap();
        assert_eq!(pairs, expected.into_iter().zip(0..).collect::<Vec<_>>());
    }

    let accepted = delete_json(&server, &group_path, Some(&token)).await;
    assert_eq!(accepted.status, StatusCode::ACCEPTED, "{}", accepted.text);
}

#[tokio::test]
async fn group_delete_conflicts_while_a_live_reference_is_being_removed() {
    let Some((server, token, project)) = setup().await else {
        return;
    };
    let a = group(&server, &token, project, "a").await;
    let world = seed_vm_world(server.pool(), project).await;
    let base = format!("/api/projects/{project}/vm");
    let mut body = vm_body(&world);
    body["spec"]["security_group_ids"] = json!([a]);
    let response = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
    let vm = uuid_of(&response.json(), "resource_id");
    let path = format!("{base}/{vm}");
    let group_path = format!("/api/projects/{project}/secgroup/{a}");
    // Detach the association; the worker still has to remove its live rule.
    let response = patch_json(
        &server,
        &path,
        json!({"spec": {"security_group_ids": []}}),
        Some(&token),
    )
    .await;
    assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
    // The tracked removal keeps the documented 409 until the live rule is gone.
    sqlx::query(
        "insert into resource_conditions (resource_id, type, status, reason, observed_generation)
         values ($1, 'FirewallRuleDeletePending', 'unknown', $2, 1)",
    )
    .bind(vm)
    .bind(format!("vm-sg-{a}"))
    .execute(server.pool())
    .await
    .unwrap();
    let refused = delete_json(&server, &group_path, Some(&token)).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.text);
    // Once the live reference is removed, the delete proceeds.
    sqlx::query(
        "delete from resource_conditions where resource_id = $1 and type = 'FirewallRuleDeletePending'",
    )
    .bind(vm)
    .execute(server.pool())
    .await
    .unwrap();
    let accepted = delete_json(&server, &group_path, Some(&token)).await;
    assert_eq!(accepted.status, StatusCode::ACCEPTED, "{}", accepted.text);
}

#[tokio::test]
async fn group_attachments_reject_foreign_missing_and_duplicate_ids() {
    let Some((server, token, own)) = setup().await else {
        return;
    };
    let (_, other_token) = signed_in(&server, "other-owner", false).await;
    let other = post_json(
        &server,
        "/api/projects",
        json!({"name": "beta"}),
        Some(&other_token),
    )
    .await;
    let other = uuid_of(&other.json(), "id");
    let foreign = group(&server, &other_token, other, "foreign").await;
    let local = group(&server, &token, own, "local").await;
    let world = seed_vm_world(server.pool(), own).await;
    let base = format!("/api/projects/{own}/vm");

    for (ids, status) in [
        (vec![foreign], StatusCode::FORBIDDEN),
        (vec![world.subnet], StatusCode::FORBIDDEN),
        (vec![Uuid::now_v7()], StatusCode::FORBIDDEN),
        (vec![local, local], StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let mut body = vm_body(&world);
        body["spec"]["security_group_ids"] = json!(ids);
        let response = post_json(&server, &base, body, Some(&token)).await;
        assert_eq!(response.status, status, "{}", response.text);
    }

    let mut body = vm_body(&world);
    body["spec"]["security_group_ids"] = json!([local]);
    let response = post_json(&server, &base, body, Some(&token)).await;
    assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.text);
    let vm = uuid_of(&response.json(), "resource_id");
    let path = format!("{base}/{vm}");
    let patch = json!({"security_group_ids": [foreign]});
    let response = patch_json(&server, &path, json!({"spec": patch}), Some(&token)).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN, "{}", response.text);

    // Bypass preflight to prove the store checks again on its write connection.
    let mut tx = server.pool().begin().await.unwrap();
    let store = VmSpecStore::new(server.pool().clone());
    assert!(matches!(
        store.update(&mut tx, vm, &patch).await,
        Err(SpecError::Forbidden)
    ));
    tx.rollback().await.unwrap();
    let detail = get_json(&server, &path, Some(&token)).await.json();
    assert_eq!(detail["spec"]["security_group_ids"], json!([local]));
}
