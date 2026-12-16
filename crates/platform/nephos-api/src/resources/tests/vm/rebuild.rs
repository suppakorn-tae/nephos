//! Tests of `POST /api/projects/{id}/vm/{vm}/rebuild` and the rebuild fields of the VM
//! detail view (IMG-12): admission, the error cases and the latest-build rule.

use super::*;

/// A server with one Virtual Machine named `web` on the seeded build, whose
/// template is ready (so a rebuild from it qualifies).
struct Fixture {
    server: TestServer,
    token: String,
    project: Uuid,
    vm: Uuid,
    release: Uuid,
    build: Uuid,
}

impl Fixture {
    async fn start() -> Option<Self> {
        let server = TestServer::start_real().await?;
        let (_, token) = signed_in(&server, "tae", false).await;
        let project = project(&server, &token).await;
        let world = seed_vm_world(server.pool(), project).await;
        let created = post_json(
            &server,
            &format!("/api/projects/{project}/vm"),
            vm_body(&world),
            Some(&token),
        )
        .await;
        assert_eq!(created.status, StatusCode::ACCEPTED, "{}", created.text);
        let release: Uuid = sqlx::query_scalar("select release_id from image_builds where id = $1")
            .bind(world.build)
            .fetch_one(server.pool())
            .await
            .unwrap();
        let fixture = Self {
            vm: uuid_of(&created.json(), "resource_id"),
            server,
            token,
            project,
            release,
            build: world.build,
        };
        fixture.make_ready(world.build, 10).await;
        Some(fixture)
    }

    /// Gives a build a ready template, pulled `days_ago` days ago.
    async fn make_ready(&self, build: Uuid, days_ago: i32) {
        sqlx::query(
            "update image_builds set template_created_at = now(), nas_volid = 'nas:vztmpl/' || id, \
             pulled_at = now() - make_interval(days => $2) where id = $1",
        )
        .bind(build)
        .bind(days_ago)
        .execute(self.server.pool())
        .await
        .unwrap();
    }

    /// A build of `release`; `ready` builds also get a template.
    async fn add_build(
        &self,
        release: Uuid,
        serial: &str,
        result: &str,
        days_ago: i32,
        ready: bool,
    ) -> Uuid {
        let build: Uuid = sqlx::query_scalar(
            "insert into image_builds (release_id, serial, reason, test_result) \
             values ($1, $2, 'manual', $3::test_result) returning id",
        )
        .bind(release)
        .bind(serial)
        .bind(result)
        .fetch_one(self.server.pool())
        .await
        .unwrap();
        if ready {
            self.make_ready(build, days_ago).await;
        }
        build
    }

    async fn rebuild(&self, name: &str) -> TestResponse {
        self.rebuild_as(&self.token, self.project, self.vm, name)
            .await
    }

    async fn rebuild_as(&self, token: &str, project: Uuid, vm: Uuid, name: &str) -> TestResponse {
        post_json(
            &self.server,
            &format!("/api/projects/{project}/vm/{vm}/rebuild"),
            json!({ "confirm_name": name }),
            Some(token),
        )
        .await
    }

    async fn detail(&self) -> Value {
        let r = get_json(
            &self.server,
            &format!("/api/projects/{}/vm/{}", self.project, self.vm),
            Some(&self.token),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text);
        r.json()
    }

    /// `(rebuild_build_id, image_build_id, generation, operations, audit rows)`.
    async fn state(&self) -> (Option<Uuid>, Option<Uuid>, i64, i64, i64) {
        sqlx::query_as(
            "select v.rebuild_build_id, v.image_build_id, r.generation, \
             (select count(*) from operations where resource_id = r.id and action = 'rebuild'), \
             (select count(*) from audit_log where target_id = r.id and action = 'vm.rebuild') \
             from virtual_machines v join resources r on r.id = v.id where v.id = $1",
        )
        .bind(self.vm)
        .fetch_one(self.server.pool())
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn a_rebuild_is_accepted_and_recorded_in_one_step() {
    let Some(f) = Fixture::start().await else {
        return;
    };
    let newer = f.add_build(f.release, "20261203", "full", 1, true).await;
    let (_, _, generation_before, _, _) = f.state().await;
    let r = f.rebuild("web").await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let operation = uuid_of(&r.json(), "operation_id");
    assert_eq!(uuid_of(&r.json(), "resource_id"), f.vm);
    let (pending, pinned, generation, operations, audits) = f.state().await;
    assert_eq!((pending, pinned), (Some(newer), Some(newer)));
    assert_eq!(
        (generation, operations, audits),
        (generation_before + 1, 1, 1)
    );
    let (requested, phase): (bool, String) = sqlx::query_as(
        "select v.rebuild_requested_at is not null, r.phase::text \
         from virtual_machines v join resources r on r.id = v.id where v.id = $1",
    )
    .bind(f.vm)
    .fetch_one(f.server.pool())
    .await
    .unwrap();
    assert!(requested);
    assert_eq!(phase, "updating");
    let (action, target, op_build): (String, i64, Option<Uuid>) = sqlx::query_as(
        "select action, target_generation, image_build_id from operations where id = $1",
    )
    .bind(operation)
    .fetch_one(f.server.pool())
    .await
    .unwrap();
    assert_eq!(
        (action.as_str(), target, op_build),
        ("rebuild", generation, Some(newer))
    );
    let queued: bool = sqlx::query_scalar(
        "select exists (select 1 from jobs where resource_id = $1 and operation_id = $2)",
    )
    .bind(f.vm)
    .bind(operation)
    .fetch_one(f.server.pool())
    .await
    .unwrap();
    assert!(queued, "a reconcile job is queued with the operation");
    let (action, detail, target_kind, actor): (String, Value, String, String) = sqlx::query_as(
        "select action, detail, target_kind, actor_name from audit_log where target_id = $1",
    )
    .bind(f.vm)
    .fetch_one(f.server.pool())
    .await
    .unwrap();
    assert_eq!(
        (action.as_str(), target_kind.as_str(), actor.as_str()),
        ("vm.rebuild", "virtual_machine", "tae")
    );
    assert_eq!(detail["from_build_id"], f.build.to_string());
    assert_eq!(detail["to_build_id"], newer.to_string());
    // The provider reads the request from the row.
    let row = nephos_prov_vm::row::load(f.server.pool(), f.vm)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.rebuild.build_id, Some(newer));
    assert!(row.rebuild.requested_at.is_some());
    assert_eq!((row.rebuild.old_volid, row.rebuild.step), (None, None));
}

#[tokio::test]
async fn the_build_the_vm_already_runs_may_be_reinstalled() {
    let Some(f) = Fixture::start().await else {
        return;
    };
    let r = f.rebuild("web").await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    let (pending, pinned, ..) = f.state().await;
    assert_eq!((pending, pinned), (Some(f.build), Some(f.build)));
}

#[tokio::test]
async fn a_wrong_name_is_refused_and_changes_nothing() {
    let Some(f) = Fixture::start().await else {
        return;
    };
    let before = f.state().await;
    for name in ["", "Web", "web ", "other"] {
        let r = f.rebuild(name).await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{name}: {}",
            r.text
        );
    }
    assert_eq!(f.state().await, before);
}

#[tokio::test]
async fn an_adopted_vm_cannot_be_rebuilt() {
    let Some(f) = Fixture::start().await else {
        return;
    };
    sqlx::query("update virtual_machines set image_build_id = null where id = $1")
        .bind(f.vm)
        .execute(f.server.pool())
        .await
        .unwrap();
    let r = f.rebuild("web").await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text);
    let detail = f.detail().await;
    assert!(detail["rebuild"].is_null());
    assert_eq!(detail["rebuild_pending"], false);
}

#[tokio::test]
async fn a_second_request_while_one_is_pending_is_refused() {
    let Some(f) = Fixture::start().await else {
        return;
    };
    assert_eq!(f.rebuild("web").await.status, StatusCode::ACCEPTED);
    let after_first = f.state().await;
    let r = f.rebuild("web").await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    assert_eq!(f.state().await, after_first);
}

#[tokio::test]
async fn no_qualifying_build_is_a_conflict() {
    let Some(f) = Fixture::start().await else {
        return;
    };
    sqlx::query("update image_builds set template_created_at = null where id = $1")
        .bind(f.build)
        .execute(f.server.pool())
        .await
        .unwrap();
    let before = f.state().await;
    let r = f.rebuild("web").await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    assert_eq!(f.state().await, before);
    assert!(f.detail().await["rebuild"].is_null());
}

#[tokio::test]
async fn a_deleting_vm_or_a_running_restore_is_a_conflict() {
    let Some(f) = Fixture::start().await else {
        return;
    };
    // A snapshot restore from this machine that has not finished cloning.
    let snapshot: Uuid = sqlx::query_scalar(
        "insert into snapshots (vm_id, pve_name) values ($1, 'before') returning id",
    )
    .bind(f.vm)
    .fetch_one(f.server.pool())
    .await
    .unwrap();
    let copy = Uuid::now_v7();
    sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, 'vm', 'copy')")
        .bind(copy)
        .bind(f.project)
        .execute(f.server.pool())
        .await
        .unwrap();
    sqlx::query("insert into vmids (vmid, purpose) values (99999, 'vm')")
        .execute(f.server.pool())
        .await
        .unwrap();
    sqlx::query(
        "insert into virtual_machines (id, vmid, subnet_id, image_build_id, vcpu, memory_mib, \
         boot_disk_gib, boot_storage_class_id, mac_address, login_user, restore_snapshot_id) \
         select $1, 99999, subnet_id, image_build_id, vcpu, memory_mib, boot_disk_gib, \
         boot_storage_class_id, '02:00:00:00:00:99', login_user, $3 \
         from virtual_machines where id = $2",
    )
    .bind(copy)
    .bind(f.vm)
    .bind(snapshot)
    .execute(f.server.pool())
    .await
    .unwrap();
    let r = f.rebuild("web").await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    // The copy itself is not rebuilt while its own clone is pending.
    let own = f.rebuild_as(&f.token, f.project, copy, "copy").await;
    assert_eq!(own.status, StatusCode::CONFLICT, "{}", own.text);
    // Once the clone is done the guard lifts.
    sqlx::query(
        "insert into resource_conditions (resource_id, type, status, observed_generation) \
         values ($1, 'Cloned', 'true', 1)",
    )
    .bind(copy)
    .execute(f.server.pool())
    .await
    .unwrap();
    let own = f.rebuild_as(&f.token, f.project, copy, "copy").await;
    assert_eq!(own.status, StatusCode::ACCEPTED, "{}", own.text);
    sqlx::query("update resources set deleting_at = now() where id = $1")
        .bind(f.vm)
        .execute(f.server.pool())
        .await
        .unwrap();
    let r = f.rebuild("web").await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
}

#[tokio::test]
async fn a_vm_with_snapshots_cannot_be_rebuilt_until_they_are_deleted() {
    let Some(f) = Fixture::start().await else {
        return;
    };
    sqlx::query("insert into snapshots (vm_id, pve_name) values ($1, 'before')")
        .bind(f.vm)
        .execute(f.server.pool())
        .await
        .unwrap();
    let before = f.state().await;
    let r = f.rebuild("web").await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text);
    assert!(
        r.text
            .contains("delete the VM's snapshots before a rebuild"),
        "{}",
        r.text
    );
    assert_eq!(f.state().await, before, "nothing was written");
    sqlx::query("delete from snapshots where vm_id = $1")
        .bind(f.vm)
        .execute(f.server.pool())
        .await
        .unwrap();
    assert_eq!(f.rebuild("web").await.status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn only_project_members_who_may_write_can_rebuild() {
    let Some(f) = Fixture::start().await else {
        return;
    };
    let (viewer, viewer_token) = signed_in(&f.server, "view", false).await;
    add_member(f.server.pool(), f.project, viewer.id, "viewer").await;
    let (member, member_token) = signed_in(&f.server, "mem", false).await;
    add_member(f.server.pool(), f.project, member.id, "member").await;
    let (_, stranger_token) = signed_in(&f.server, "stranger", false).await;
    let before = f.state().await;
    let r = f.rebuild_as(&viewer_token, f.project, f.vm, "web").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    // A non-member learns nothing about the project (ACC-01).
    let r = f.rebuild_as(&stranger_token, f.project, f.vm, "web").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
    let r = f.rebuild_as(&f.token, f.project, f.vm, "web").await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    assert_ne!(f.state().await, before);
    // A member's own request is accepted too (another project's VM is not theirs).
    let other = project_named(&f.server, &member_token, "beta").await;
    let r = f.rebuild_as(&member_token, other, f.vm, "web").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.text);
}

/// A second project of the caller, so a VM can be asked for in the wrong one.
async fn project_named(server: &TestServer, token: &str, name: &str) -> Uuid {
    let r = post_json(
        server,
        "/api/projects",
        json!({ "name": name }),
        Some(token),
    )
    .await;
    uuid_of(&r.json(), "id")
}

#[tokio::test]
async fn the_latest_build_is_the_newest_passed_ready_one_of_the_same_release() {
    let Some(f) = Fixture::start().await else {
        return;
    };
    let other_release: Uuid = sqlx::query_scalar(
        "insert into image_releases (distro, release, display_name, offered) \
         values ('debian', '13', 'Debian 13', true) returning id",
    )
    .fetch_one(f.server.pool())
    .await
    .unwrap();
    let basic = f.add_build(f.release, "20260301", "basic", 5, true).await;
    let newest = f.add_build(f.release, "20260401", "full", 3, true).await;
    // Newer builds that must not be used.
    f.add_build(f.release, "20260501", "failed", 2, true).await;
    f.add_build(f.release, "20260502", "pending", 2, true).await;
    f.add_build(f.release, "20260503", "full", 1, false).await;
    f.add_build(other_release, "20260504", "full", 0, true)
        .await;
    let detail = f.detail().await;
    assert_eq!(detail["rebuild"]["build_id"], newest.to_string());
    assert_eq!(detail["rebuild"]["serial"], "20260401");
    assert_ne!(basic, newest);
    let r = f.rebuild("web").await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text);
    assert_eq!(f.state().await.0, Some(newest));
}

#[tokio::test]
async fn the_detail_view_shows_the_target_and_whether_a_rebuild_is_pending() {
    let Some(f) = Fixture::start().await else {
        return;
    };
    let newer = f.add_build(f.release, "20261203", "full", 1, true).await;
    let detail = f.detail().await;
    assert_eq!(detail["rebuild"]["build_id"], newer.to_string());
    assert_eq!(detail["rebuild"]["serial"], "20261203");
    assert_eq!(detail["rebuild_pending"], false);
    assert_eq!(f.rebuild("web").await.status, StatusCode::ACCEPTED);
    let detail = f.detail().await;
    assert_eq!(detail["rebuild_pending"], true);
    assert_eq!(detail["rebuild"]["serial"], "20261203");
    // The provider clears the request when it is done.
    sqlx::query(
        "update virtual_machines set rebuild_build_id = null, rebuild_requested_at = null \
         where id = $1",
    )
    .bind(f.vm)
    .execute(f.server.pool())
    .await
    .unwrap();
    assert_eq!(f.detail().await["rebuild_pending"], false);
}

#[tokio::test]
async fn the_request_columns_are_set_and_cleared_together() {
    let Some(f) = Fixture::start().await else {
        return;
    };
    let lone =
        sqlx::query("update virtual_machines set rebuild_requested_at = now() where id = $1")
            .bind(f.vm)
            .execute(f.server.pool())
            .await;
    assert!(lone.is_err(), "a request time without a build is refused");
    let lone = sqlx::query("update virtual_machines set rebuild_build_id = $2 where id = $1")
        .bind(f.vm)
        .bind(f.build)
        .execute(f.server.pool())
        .await;
    assert!(lone.is_err(), "a build without a request time is refused");
}
