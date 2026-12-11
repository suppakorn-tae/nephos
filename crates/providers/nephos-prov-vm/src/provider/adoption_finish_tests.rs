//! Exercise adoption cutover, cleanup and crash replay with mock Proxmox and Postgres.

use serde_json::{Value, json};
use sqlx::PgPool;

use super::adoption_prepare_tests::{COPY, COPY_CONFIG, GENID, TASK, fixture, proxmox};
use super::*;

const SOURCE_STOP: &str = "/nodes/node-1/qemu/9001/status/stop";
const SOURCE_DELETE: &str = "/nodes/node-1/qemu/9001";
const COPY_DELETE: &str = "/nodes/node-1/qemu/10001";
const STOP: &str = "UPID:node-1:1:2:3:qmstop:9001:nephos@pve!panel:";
const RETIRE: &str = "UPID:node-1:1:2:4:qmdestroy:9001:nephos@pve!panel:";
const REMOVE: &str = "UPID:node-1:1:2:5:qmdestroy:10001:nephos@pve!panel:";

fn task(upid: &str) -> String {
    format!("/nodes/node-1/tasks/{upid}/status")
}

fn success() -> Value {
    json!({"status": "stopped", "exitstatus": "OK"})
}

async fn prepared(pool: &PgPool, id: Uuid, decision: &str) {
    sqlx::query(
        "update virtual_machines set private_ip = '10.10.40.3', pve_task_upid = $2
         where id = (select vm_id from adoptions where id = $1)",
    )
    .bind(id)
    .bind(TASK)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "update adoptions set status = 'awaiting_confirm', decision = $2,
                              copy_smbios_uuid = $3, copy_vmgenid = $4 where id = $1",
    )
    .bind(id)
    .bind(decision)
    .bind(COPY)
    .bind(GENID)
    .execute(pool)
    .await
    .unwrap();
}

async fn state(pool: &PgPool, id: Uuid) -> (String, Option<String>, Option<String>) {
    sqlx::query_as(
        "select a.status::text, a.finalize_state, r.phase::text
         from adoptions a left join resources r on r.id = a.vm_id where a.id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn advance(ctx: &VmCtx, id: Uuid) {
    assert!(matches!(
        VmProvider::finish_adoption(ctx, id).await.unwrap(),
        Outcome::Wait(..)
    ));
}

#[tokio::test]
async fn confirm_finalizes_then_replays_stop_and_delete_before_publishing() {
    let Some((_test, db, id, vm)) = fixture().await else {
        return;
    };
    let (pve, mut copy) = proxmox(id).await;
    let ctx = VmCtx::new(db.pool().clone(), pve.client());
    prepared(&ctx.pool, id, "confirm").await;
    copy["name"] = json!("new-guest");
    pve.pool(&[9001, 10001])
        .on("GET", &task(TASK), success())
        .on("GET", &format!("{COPY_CONFIG}?current=1"), copy.clone());

    advance(&ctx, id).await;
    assert_eq!(
        state(&ctx.pool, id).await,
        (
            "awaiting_confirm".into(),
            Some("done".into()),
            Some("pending".into())
        )
    );
    let writes = pve.mutations();
    assert_eq!(writes.len(), 1);
    assert_eq!(
        (writes[0].method.as_str(), writes[0].path.as_str()),
        ("PUT", COPY_CONFIG)
    );
    assert!(writes[0].body.contains("description=&"));
    assert!(writes[0].body.contains("nephos-managed"));

    // Finalization removed the marker. A separate call can only advance retirement.
    copy.as_object_mut().unwrap().remove("description");
    copy["tags"] = json!("existing;nephos-managed");
    pve.on("GET", &format!("{COPY_CONFIG}?current=1"), copy)
        .on("POST", SOURCE_STOP, json!(STOP))
        .on("DELETE", SOURCE_DELETE, json!(RETIRE))
        .on("GET", &task(STOP), json!({"status":"running"}))
        .on("GET", &task(RETIRE), json!({"status":"running"}));
    advance(&ctx, id).await;
    advance(&ctx, id).await;
    assert_eq!(pve.mutations().len(), 2);

    pve.vm(9001, None, false).on("GET", &task(STOP), success());
    advance(&ctx, id).await;
    advance(&ctx, id).await;
    assert_eq!(state(&ctx.pool, id).await.2.as_deref(), Some("pending"));

    // Successful source delete is sufficient even after the old stop task expires.
    pve.pool(&[10001])
        .on_status("GET", &task(STOP), 404, json!({}))
        .on("GET", &task(RETIRE), success());
    for _ in 0..2 {
        assert_eq!(
            VmProvider::finish_adoption(&ctx, id).await.unwrap(),
            Outcome::Done
        );
    }
    assert_eq!(
        state(&ctx.pool, id).await,
        (
            "confirmed".into(),
            Some("done".into()),
            Some("ready".into())
        )
    );
    let published: (bool, bool) = sqlx::query_as(
        "select a.confirmed_at is not null, v.pve_task_upid is null
         from adoptions a join virtual_machines v on a.vm_id = v.id where v.id = $1",
    )
    .bind(vm)
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(published, (true, true));
    let paths: Vec<_> = pve
        .mutations()
        .into_iter()
        .map(|r| (r.method, r.path))
        .collect();
    assert_eq!(
        paths,
        [
            ("PUT".parse().unwrap(), COPY_CONFIG.into()),
            ("POST".parse().unwrap(), SOURCE_STOP.into()),
            ("DELETE".parse().unwrap(), SOURCE_DELETE.into())
        ]
    );
}

#[tokio::test]
async fn rollback_deletes_only_the_verified_copy_and_releases_after_task_success() {
    let Some((_test, db, id, vm)) = fixture().await else {
        return;
    };
    let (pve, copy) = proxmox(id).await;
    let ctx = VmCtx::new(db.pool().clone(), pve.client());
    prepared(&ctx.pool, id, "rollback").await;
    let host: Uuid = sqlx::query_scalar(
        "insert into hosts (name, pve_node, cpu_threads, memory_mib)
         values ('node-1', 'node-1', 4, 8192) returning id",
    )
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    sqlx::query(
        "with gateway as (
           insert into resources (project_id, kind, name)
           select project_id, 'gateway', 'gateway-1' from adoptions where id = $1
           returning id, project_id
         )
         insert into vpc_gateways (id, vpc_id, host_id)
         select g.id, r.id, $2 from gateway g join resources r using (project_id)
         where r.kind = 'vpc'",
    )
    .bind(id)
    .bind(host)
    .execute(&ctx.pool)
    .await
    .unwrap();
    pve.pool(&[9001, 10001])
        .on("GET", &task(TASK), success())
        .on("GET", &format!("{COPY_CONFIG}?current=1"), copy)
        .on("DELETE", COPY_DELETE, json!(REMOVE))
        .on("GET", &task(REMOVE), json!({"status":"running"}));

    advance(&ctx, id).await;
    advance(&ctx, id).await;
    assert_eq!(state(&ctx.pool, id).await.2.as_deref(), Some("pending"));

    pve.pool(&[9001]).on("GET", &task(REMOVE), success());
    for _ in 0..2 {
        assert_eq!(
            VmProvider::finish_adoption(&ctx, id).await.unwrap(),
            Outcome::Done
        );
    }
    assert_eq!(
        state(&ctx.pool, id).await,
        ("rolled_back".into(), None, None)
    );
    let (resource, vmid, address, version): (bool, bool, bool, i64) = sqlx::query_as(
        "select exists(select 1 from resources where id = $1),
                exists(select 1 from vmids where vmid = 10001),
                exists(select 1 from virtual_machines where private_ip = '10.10.40.3'),
                config_version from hosts where id = $2",
    )
    .bind(vm)
    .bind(host)
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    assert_eq!((resource, vmid, address, version), (false, false, false, 1));
    let writes = pve.mutations();
    assert_eq!(writes.len(), 1);
    assert_eq!(
        (writes[0].method.as_str(), writes[0].path.as_str()),
        ("DELETE", COPY_DELETE)
    );
    assert_eq!(writes[0].query, "purge=1&destroy-unreferenced-disks=1");
    assert!(
        pve.requests()
            .iter()
            .all(|r| !r.path.starts_with(SOURCE_DELETE))
    );
}

#[tokio::test]
async fn rollback_refuses_replacement_and_missing_marker_without_sending_a_write() {
    let Some((_test, db, id, _)) = fixture().await else {
        return;
    };
    let (pve, copy) = proxmox(id).await;
    let ctx = VmCtx::new(db.pool().clone(), pve.client());
    prepared(&ctx.pool, id, "rollback").await;
    pve.pool(&[9001, 10001]).on("GET", &task(TASK), success());
    let mut replacement = copy.clone();
    replacement["vmgenid"] = json!(COPY);
    let mut unmarked = copy;
    unmarked.as_object_mut().unwrap().remove("description");
    for config in [replacement, unmarked] {
        pve.on("GET", &format!("{COPY_CONFIG}?current=1"), config);
        assert!(matches!(
            VmProvider::finish_adoption(&ctx, id).await,
            Err(Error::Pve(pve_client::Error::Guard(_)))
        ));
    }
    assert!(pve.mutations().is_empty());
    assert_eq!(state(&ctx.pool, id).await.0, "awaiting_confirm");
}

#[tokio::test]
async fn rollback_before_clone_releases_and_in_flight_clone_waits_for_proof() {
    let Some((_test, db, id, vm)) = fixture().await else {
        return;
    };
    let (pve, _) = proxmox(id).await;
    let ctx = VmCtx::new(db.pool().clone(), pve.client());
    sqlx::query("update adoptions set decision = 'rollback' where id = $1")
        .bind(id)
        .execute(&ctx.pool)
        .await
        .unwrap();
    sqlx::query("update virtual_machines set pve_task_upid = $2 where id = $1")
        .bind(vm)
        .bind(TASK)
        .execute(&ctx.pool)
        .await
        .unwrap();
    pve.on("GET", &task(TASK), json!({"status":"running"}));
    advance(&ctx, id).await;
    pve.on("GET", &task(TASK), success());
    assert!(VmProvider::finish_adoption(&ctx, id).await.is_err());
    assert_eq!(state(&ctx.pool, id).await.0, "copying");

    // Simulate the admission state in which a clone was never submitted.
    sqlx::query("update virtual_machines set pve_task_upid = null where id = $1")
        .bind(vm)
        .execute(&ctx.pool)
        .await
        .unwrap();
    assert_eq!(
        VmProvider::finish_adoption(&ctx, id).await.unwrap(),
        Outcome::Done
    );
    assert_eq!(state(&ctx.pool, id).await.0, "rolled_back");
    assert!(pve.mutations().is_empty());
}

#[tokio::test]
async fn lost_finalize_response_never_reissues_finalize_or_touches_source() {
    let Some((_test, db, id, _)) = fixture().await else {
        return;
    };
    let (pve, mut copy) = proxmox(id).await;
    let ctx = VmCtx::new(db.pool().clone(), pve.client());
    prepared(&ctx.pool, id, "confirm").await;
    copy["name"] = json!("new-guest");
    pve.pool(&[9001, 10001])
        .on("GET", &task(TASK), success())
        .on("GET", &format!("{COPY_CONFIG}?current=1"), copy)
        .on_status("PUT", COPY_CONFIG, 502, json!({}));
    for _ in 0..2 {
        assert!(VmProvider::finish_adoption(&ctx, id).await.is_err());
    }
    assert_eq!(state(&ctx.pool, id).await.1.as_deref(), Some("submitting"));
    assert_eq!(pve.mutations().len(), 1);
    assert!(
        pve.requests()
            .iter()
            .all(|r| !r.path.starts_with(SOURCE_DELETE))
    );
}

#[tokio::test]
async fn ambiguous_delete_checkpoints_prevent_both_delete_replays() {
    for (decision, path) in [("confirm", SOURCE_DELETE), ("rollback", COPY_DELETE)] {
        let Some((_test, db, id, _)) = fixture().await else {
            return;
        };
        let (pve, mut copy) = proxmox(id).await;
        let ctx = VmCtx::new(db.pool().clone(), pve.client());
        prepared(&ctx.pool, id, decision).await;
        if decision == "confirm" {
            copy.as_object_mut().unwrap().remove("description");
            copy["tags"] = json!("nephos-managed");
            sqlx::query(
                "update adoptions set finalize_state = 'done', source_stop_task_upid = 'already-stopped'
                 where id = $1",
            ).bind(id).execute(&ctx.pool).await.unwrap();
            pve.vm(9001, None, false);
        }
        pve.pool(&[9001, 10001])
            .on("GET", &task(TASK), success())
            .on("GET", &format!("{COPY_CONFIG}?current=1"), copy)
            .on_status("DELETE", path, 502, json!({}));
        for _ in 0..2 {
            assert!(VmProvider::finish_adoption(&ctx, id).await.is_err());
        }
        let writes = pve.mutations();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].path, path);
        assert_eq!(state(&ctx.pool, id).await.2.as_deref(), Some("pending"));
    }
}
