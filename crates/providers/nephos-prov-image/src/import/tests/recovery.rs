//! Retrying an interrupted project test clone with a separate recovery token.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use pve_client::Config;
use serde_json::json;

use super::*;

const MARKER: &str = "nephos-create-token=0190e0a0-0000-7000-8000-000000000001";
const UPID: &str = "UPID:node-1:00000001:00000001:00000001:qmdestroy:10002:recovery@pve!cleanup:";

#[tokio::test]
async fn an_interrupted_clone_releases_its_vmid_only_after_recovery() {
    for (configured, locked, released) in [
        (true, false, true),
        (false, false, false),
        (true, true, false),
    ] {
        let Some((_test, db)) = fresh_db().await else {
            return;
        };
        let pool = db.pool();
        let id = seed_project_build(pool, Some("nas:import/image.qcow2")).await;
        sqlx::query("insert into vmids (vmid, purpose) values (10001, 'template'), (10002, 'vm')")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "update image_builds set template_vmid = 10001, import_test_vmid = 10002,
                import_test_started_at = now() - interval '3 minutes', checksum = $2 where id = $1",
        )
        .bind(id)
        .bind(format!("sha256:{}", "ab".repeat(32)))
        .execute(pool)
        .await
        .unwrap();

        let removed = Arc::new(AtomicBool::new(false));
        let reaped = removed.clone();
        let name = crate::testboot::test_vm_name(id, 10002);
        let app = Router::new()
            .route(
                "/api2/json/pools/nephos",
                get(async || {
                    Json(json!({"data":{"members":[
                        {"type":"qemu","vmid":10001,"node":"node-1"}
                    ]}}))
                }),
            )
            .route(
                "/api2/json/nodes/node-1/qemu/10001/config",
                get(async || Json(json!({"data":{"tags":pve_client::DEFAULT_TAG,"description":MARKER}}))),
            )
            .route(
                "/api2/json/nodes/node-1/tasks",
                get(async || Json(json!({"data":[]}))),
            )
            .route(
                "/api2/json/cluster/status",
                get(async || Json(json!({"data":[{"type":"cluster","quorate":1}]}))),
            )
            .route(
                "/api2/json/cluster/nextid",
                get(async || {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(
                            json!({"data":null,"message":"Parameter verification failed.",
                    "errors":{"vmid":"VM 10002 already exists"}}),
                        ),
                    )
                }),
            )
            .route(
                "/api2/json/cluster/resources",
                get(async || Json(json!({"data":[{"type":"qemu","vmid":10002,"node":"node-1"}]}))),
            )
            .route(
                "/api2/json/nodes/node-1/qemu/10002/config",
                get(async move || {
                    let mut config = json!({"name":name,"description":MARKER,"tags":pve_client::DEFAULT_TAG,
                    "scsi0":"nas:10002/vm-10002-disk-0.qcow2"});
                    if locked {
                        config["lock"] = json!("clone");
                    }
                    Json(json!({"data":config}))
                }),
            )
            .route(
                "/api2/json/nodes/node-1/qemu/10002",
                axum::routing::delete(async move |headers: HeaderMap| {
                    assert_eq!(
                        headers["authorization"],
                        "PVEAPIToken=recovery@pve!cleanup=recovery-secret"
                    );
                    assert!(!reaped.swap(true, Ordering::SeqCst), "duplicate destroy");
                    Json(json!({"data":UPID}))
                }),
            )
            .route(
                &format!("/api2/json/nodes/node-1/tasks/{UPID}/status"),
                get(async || Json(json!({"data":{"status":"stopped","exitstatus":"OK"}}))),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config =
            Config::new(&format!("http://{addr}"), "nephos@pve!panel", "test-token").unwrap();
        let config = if configured {
            config
                .with_recovery_token("recovery@pve!cleanup", "recovery-secret")
                .unwrap()
        } else {
            config
        };
        let worker = ImportWorker::configured(PveClient::new(config).unwrap()).unwrap();
        worker.run(pool, id).await.unwrap();
        worker.run(pool, id).await.unwrap();

        let (label, checkpoint, reserved): (String, Option<i32>, bool) = sqlx::query_as(
            "select test_result::text, import_test_vmid,
                exists(select 1 from vmids where vmid = 10002)
             from image_builds where id = $1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(label, "failed");
        assert_eq!(checkpoint, (!released).then_some(10002));
        assert_eq!(reserved, !released);
        assert_eq!(removed.load(Ordering::SeqCst), released);
        server.abort();
    }
}
