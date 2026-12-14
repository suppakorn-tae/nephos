//! Covers VM attachment validation and transactional association updates.

use super::*;
use crate::resources::tests::delete_json;

async fn setup() -> Option<(TestServer, String, Uuid)> {
    let server = TestServer::start_with_state(|state| {
        let pool = state.db().pool().clone();
        state
            .with_kind_specs(
                KindSpecs::new()
                    .with(Arc::new(VmSpecStore::new(pool)))
                    .with(Arc::new(crate::resources::SecgroupSpecStore)),
            )
            // A clean live-reference scan: the delete route fails closed
            // without a scanner, so these tests install one.
            .with_secgroup_refs(Arc::new(FakeSecGroupRefs(Vec::new())))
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

/// Reports the seeded Virtual Machines as live-referencing the group.
struct FakeSecGroupRefs(Vec<u32>);

#[async_trait::async_trait]
impl crate::secgroup_refs::SecGroupRefs for FakeSecGroupRefs {
    async fn live_references(&self, vmids: &[u32], _group: &str) -> pve_client::Result<Vec<u32>> {
        Ok(vmids
            .iter()
            .copied()
            .filter(|vmid| self.0.contains(vmid))
            .collect())
    }
}

/// The live-reference scan cannot run (the Proxmox read fails).
struct FailingSecGroupRefs;

#[async_trait::async_trait]
impl crate::secgroup_refs::SecGroupRefs for FailingSecGroupRefs {
    async fn live_references(&self, _vmids: &[u32], _group: &str) -> pve_client::Result<Vec<u32>> {
        Err(pve_client::Error::Decode(
            "the reference scan cannot run".into(),
        ))
    }
}

#[tokio::test]
async fn group_delete_conflicts_while_another_project_holds_a_live_reference() {
    let server = TestServer::start_with_state(|state| {
        let pool = state.db().pool().clone();
        state
            .with_kind_specs(
                KindSpecs::new()
                    .with(Arc::new(VmSpecStore::new(pool)))
                    .with(Arc::new(crate::resources::SecgroupSpecStore)),
            )
            .with_secgroup_refs(Arc::new(FakeSecGroupRefs(vec![10000])))
    })
    .await;
    assert!(server.is_some() || std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
    let Some(server) = server else {
        return;
    };
    let (_, token) = signed_in(&server, "group-owner", false).await;
    let own = project(&server, &token).await;
    let a = group(&server, &token, own, "a").await;
    // A managed Virtual Machine in ANOTHER project carries a live
    // operator-created reference: no association, no removal checkpoint.
    let (_, other_token) = signed_in(&server, "other-owner", false).await;
    let response = post_json(
        &server,
        "/api/projects",
        json!({"name": "beta"}),
        Some(&other_token),
    )
    .await;
    let other = uuid_of(&response.json(), "id");
    let world = seed_vm_world(server.pool(), other).await;
    let vm: Uuid = sqlx::query_scalar(
        "insert into resources (project_id, kind, name) values ($1, 'vm', 'guest') returning id",
    )
    .bind(other)
    .fetch_one(server.pool())
    .await
    .unwrap();
    sqlx::query("insert into vmids (vmid, purpose) values (10000, 'vm')")
        .execute(server.pool())
        .await
        .unwrap();
    sqlx::query(
        "insert into virtual_machines (id, vmid, subnet_id, image_build_id, vcpu, memory_mib, boot_disk_gib, boot_storage_class_id, mac_address, login_user) \
         values ($1, 10000, $2, $3, 2, 2048, 20, $4, '02:00:00:00:00:01', 'debian')",
    )
    .bind(vm)
    .bind(world.subnet)
    .bind(world.build)
    .bind(world.class)
    .execute(server.pool())
    .await
    .unwrap();
    let group_path = format!("/api/projects/{own}/secgroup/{a}");
    // The live reference in the other project keeps the documented 409 ...
    let refused = delete_json(&server, &group_path, Some(&token)).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.text);
    // ... and the deletion is not recorded.
    let recorded: bool =
        sqlx::query_scalar("select deleting_at is not null from resources where id = $1")
            .bind(a)
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert!(!recorded);
    // Once the live reference is gone, the delete proceeds.
    sqlx::query("delete from virtual_machines where vmid = 10000")
        .execute(server.pool())
        .await
        .unwrap();
    let accepted = delete_json(&server, &group_path, Some(&token)).await;
    assert_eq!(accepted.status, StatusCode::ACCEPTED, "{}", accepted.text);
}

#[tokio::test]
async fn group_delete_fails_closed_when_the_reference_scan_cannot_run() {
    // No scanner installed: with no Proxmox connection the route cannot
    // positively establish that nothing references the group, so it refuses
    // with the documented 409 and records no deletion.
    let server = TestServer::start_with_state(|state| {
        let pool = state.db().pool().clone();
        state.with_kind_specs(
            KindSpecs::new()
                .with(Arc::new(VmSpecStore::new(pool)))
                .with(Arc::new(crate::resources::SecgroupSpecStore)),
        )
    })
    .await;
    assert!(server.is_some() || std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
    let Some(server) = server else {
        return;
    };
    let (_, token) = signed_in(&server, "group-owner", false).await;
    let own = project(&server, &token).await;
    let a = group(&server, &token, own, "a").await;
    let group_path = format!("/api/projects/{own}/secgroup/{a}");
    let refused = delete_json(&server, &group_path, Some(&token)).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.text);
    // The deletion is not recorded.
    let recorded: bool =
        sqlx::query_scalar("select deleting_at is not null from resources where id = $1")
            .bind(a)
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert!(!recorded);

    // A scan that errors refuses the same way: an unrunnable scan cannot
    // establish that nothing references the group.
    let server = TestServer::start_with_state(|state| {
        let pool = state.db().pool().clone();
        state
            .with_kind_specs(
                KindSpecs::new()
                    .with(Arc::new(VmSpecStore::new(pool)))
                    .with(Arc::new(crate::resources::SecgroupSpecStore)),
            )
            .with_secgroup_refs(Arc::new(FailingSecGroupRefs))
    })
    .await;
    let Some(server) = server else {
        return;
    };
    let (_, token) = signed_in(&server, "group-owner", false).await;
    let own = project(&server, &token).await;
    let a = group(&server, &token, own, "a").await;
    let group_path = format!("/api/projects/{own}/secgroup/{a}");
    let refused = delete_json(&server, &group_path, Some(&token)).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.text);
    let recorded: bool =
        sqlx::query_scalar("select deleting_at is not null from resources where id = $1")
            .bind(a)
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert!(!recorded);
}

#[tokio::test]
async fn group_delete_fails_closed_when_the_proxmox_name_is_missing() {
    let Some((server, token, project)) = setup().await else {
        return;
    };
    let id = group(&server, &token, project, "a").await;
    // The Proxmox name is NOT NULL on the subtype, so leave only the resource row.
    let removed = sqlx::query("delete from security_groups where id = $1")
        .bind(id)
        .execute(server.pool())
        .await
        .unwrap();
    assert_eq!(removed.rows_affected(), 1);

    let group_path = format!("/api/projects/{project}/secgroup/{id}");
    let refused = delete_json(&server, &group_path, Some(&token)).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.text);

    let (deleting_at_is_null, delete_operations): (bool, i64) = sqlx::query_as(
        "select deleting_at is null,
                (select count(*) from operations where resource_id = $1 and action = 'delete')
         from resources where id = $1",
    )
    .bind(id)
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert!(deleting_at_is_null);
    assert_eq!(delete_operations, 0);
}
