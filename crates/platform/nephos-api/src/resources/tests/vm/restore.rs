//! Admission tests for restoring a snapshot as a new Virtual Machine.

use super::*;

struct Restore {
    server: TestServer,
    token: String,
    project: Uuid,
    vm: Uuid,
    subnet: Uuid,
    snapshot: Uuid,
}

impl Restore {
    async fn start() -> Option<Self> {
        let server = TestServer::start_real().await;
        assert!(server.is_some() || std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        let server = server?;
        let (_, token) = signed_in(&server, "tae", true).await;
        let project = project(&server, &token).await;
        let world = seed_vm_world(server.pool(), project).await;
        let result = post_json(
            &server,
            &format!("/api/projects/{project}/vm"),
            vm_body(&world),
            Some(&token),
        )
        .await;
        assert_eq!(result.status, StatusCode::ACCEPTED, "{}", result.text);
        let vm = uuid_of(&result.json(), "resource_id");
        let host: Uuid = sqlx::query_scalar(
            "insert into hosts (name, pve_node, cpu_threads, memory_mib)
             values ('node-1', 'node-1', 16, 32768) returning id",
        )
        .fetch_one(server.pool())
        .await
        .unwrap();
        sqlx::query(
            "update virtual_machines set host_id = $2, private_ip = '172.16.5.3' where id = $1",
        )
        .bind(vm)
        .bind(host)
        .execute(server.pool())
        .await
        .unwrap();
        let snapshot: Uuid = sqlx::query_scalar(
            "insert into snapshots (vm_id, pve_name) values ($1, 'before-upgrade') returning id",
        )
        .bind(vm)
        .fetch_one(server.pool())
        .await
        .unwrap();
        Some(Self {
            server,
            token,
            project,
            vm,
            subnet: world.subnet,
            snapshot,
        })
    }

    async fn post(&self, project: Uuid, name: &str) -> TestResponse {
        post_json(
            &self.server,
            &format!(
                "/api/projects/{project}/vm/{}/snapshots/{}/restore",
                self.vm, self.snapshot
            ),
            json!({ "name": name }),
            Some(&self.token),
        )
        .await
    }

    async fn counts(&self) -> (i64, i64, i64, i64, i64) {
        sqlx::query_as(
            "select (select count(*) from vmids), (select count(*) from resources),
                    (select count(*) from virtual_machines), (select count(*) from operations),
                    (select count(*) from jobs)",
        )
        .fetch_one(self.server.pool())
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn restore_admission_reserves_one_vmid_address_and_quota_under_concurrency() {
    let Some(f) = Restore::start().await else {
        return;
    };
    sqlx::query("insert into project_quotas (project_id, max_vcpu) values ($1, 4)")
        .bind(f.project)
        .execute(f.server.pool())
        .await
        .unwrap();
    let (vmids, resources, vms, operations, jobs) = f.counts().await;
    let (a, b) = tokio::join!(
        f.post(f.project, "restore-a"),
        f.post(f.project, "restore-b")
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
    assert!(refused.text.contains("vCPU quota"));
    let new_vm = uuid_of(&accepted.json(), "resource_id");
    let operation = uuid_of(&accepted.json(), "operation_id");
    let (distinct_id, distinct_ip, reserved, own_project, valid_snapshot): (
        bool,
        bool,
        bool,
        bool,
        bool,
    ) = sqlx::query_as(
        "select n.vmid <> o.vmid, n.private_ip <> o.private_ip, i.purpose = 'vm',
                    r.project_id = $3 and n.subnet_id = o.subnet_id, n.restore_snapshot_id = $4
             from virtual_machines n join resources r on r.id = n.id
             join vmids i on i.vmid = n.vmid cross join virtual_machines o
             where n.id = $1 and o.id = $2",
    )
    .bind(new_vm)
    .bind(f.vm)
    .bind(f.project)
    .bind(f.snapshot)
    .fetch_one(f.server.pool())
    .await
    .unwrap();
    assert!(distinct_id && distinct_ip && reserved && own_project && valid_snapshot);
    let queued: bool = sqlx::query_scalar(
        "select exists (select 1 from operations where id = $1 and resource_id = $2)",
    )
    .bind(operation)
    .bind(new_vm)
    .fetch_one(f.server.pool())
    .await
    .unwrap();
    assert!(queued);
    // The engine rehydrates the copy from these columns (#1027).
    let (spec, status): (Value, Value) =
        sqlx::query_as("select spec, status from resources where id = $1")
            .bind(new_vm)
            .fetch_one(f.server.pool())
            .await
            .unwrap();
    let spec: nephos_prov_vm::VmSpec = serde_json::from_value(spec).unwrap();
    let status: nephos_prov_vm::VmStatus = serde_json::from_value(status).unwrap();
    assert_eq!(spec.desired_power, nephos_prov_vm::DesiredPower::Stopped);
    assert!(status.private_ip.is_some());
    assert_eq!(
        f.counts().await,
        (vmids + 1, resources + 1, vms + 1, operations + 1, jobs + 1)
    );
    let path = format!(
        "/api/projects/{}/vm/{}/snapshots/{}",
        f.project, f.vm, f.snapshot
    );
    let conflict = delete_json(&f.server, &path, Some(&f.token)).await;
    assert_eq!(conflict.status, StatusCode::CONFLICT, "{}", conflict.text);
}

#[tokio::test]
async fn restore_rejects_foreign_snapshot_and_rolls_back_when_address_allocation_fails() {
    let Some(f) = Restore::start().await else {
        return;
    };
    let other = uuid_of(
        &post_json(
            &f.server,
            "/api/projects",
            json!({"name":"other"}),
            Some(&f.token),
        )
        .await
        .json(),
        "id",
    );
    let before = f.counts().await;
    let refused = f.post(other, "foreign-copy").await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND, "{}", refused.text);
    assert_eq!(f.counts().await, before);

    // Fail after VMID, quota and VM admission, on the private address write.
    sqlx::raw_sql(
        "create function fail_restore_ip() returns trigger language plpgsql as
         $$ begin raise exception 'test address failure'; end $$;
         create trigger fail_restore_ip before update of private_ip on virtual_machines
         for each row execute function fail_restore_ip();",
    )
    .execute(f.server.pool())
    .await
    .unwrap();
    let refused = f.post(f.project, "failed-copy").await;
    assert_eq!(
        refused.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        refused.text
    );
    assert_eq!(f.counts().await, before);
    let ip: String =
        sqlx::query_scalar("select host(private_ip) from virtual_machines where subnet_id = $1")
            .bind(f.subnet)
            .fetch_one(f.server.pool())
            .await
            .unwrap();
    assert_eq!(ip, "172.16.5.3");
}
