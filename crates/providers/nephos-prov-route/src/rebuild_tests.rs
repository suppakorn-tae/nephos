//! Exercises the public ingress repair path with stored routes and a loopback Cloudflare fixture.

use std::sync::{Arc, Mutex};

use axum::{Json, Router, routing::get};
use nephos_store::{Database, TestDatabase, vpc_tunnel};
use serde_json::{Value, json};

use super::*;

#[tokio::test]
async fn rebuild_vpc_uses_only_its_stored_routes_and_skips_equal_ingress() {
    let test = match TestDatabase::new().await {
        Ok(test) => test,
        Err(error) if std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none() => {
            eprintln!("no test Postgres (set NEPHOS_TEST_ADMIN_URL): {error}");
            return;
        }
        Err(error) => panic!("configured test Postgres unavailable: {error}"),
    };
    let db = Database::connect(test.url()).await.unwrap();
    let pool = db.pool();
    let secrets = SecretStore::from_json(br#"{"version":1,"active_key_id":"test","keys":{"test":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#).unwrap();
    let connection =
        cloudflare::create_connection(pool, &secrets, "test", "account", "fixture-token")
            .await
            .unwrap();
    cloudflare::sync_zones(
        pool,
        connection.id,
        &[("zone".into(), "example.com".into())],
    )
    .await
    .unwrap();
    seed_vpcs(pool).await;
    let vpc: Uuid = sqlx::query_scalar("select id from vpcs where sdn_zone = 'vpc1'")
        .fetch_one(pool)
        .await
        .unwrap();
    vpc_tunnel::set_vpc_tunnel(pool, &secrets, vpc, connection.id, "owned", b"connector")
        .await
        .unwrap();
    insert_route(pool, 10002, "foreign.example.com").await;

    let name = vpc_tunnel::tunnel_name(vpc);
    let replies = Arc::new(Mutex::new((json!([]), Vec::<Value>::new())));
    let read = replies.clone();
    let write = replies.clone();
    let app = Router::new()
        .route(
            "/accounts/account/cfd_tunnel",
            get(move || async move {
                Json(json!({"success": true, "result": [{"id": "owned", "name": name}]}))
            }),
        )
        .route(
            "/accounts/account/cfd_tunnel/owned/configurations",
            get(move || async move {
                let live = &read.lock().unwrap().0;
                Json(json!({"success": true, "result": {"config": {"ingress": live}}}))
            })
            .put(move |Json(body): Json<Value>| async move {
                let mut state = write.lock().unwrap();
                state.0 = body["config"]["ingress"].clone();
                state.1.push(body);
                Json(json!({"success": true, "result": {}}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let ctx = RouteCtx {
        pool: pool.clone(),
        secrets,
        test_base_url: Some(base),
    };

    let catch_all = json!({"service": "http_status:404"});
    let a = json!({"hostname": "a.example.com", "service": "http://10.10.40.10:8080"});
    let z = json!({"hostname": "z.example.com", "service": "http://10.10.40.10:8080"});
    for (index, (hostname, ingress)) in [
        (None, json!([catch_all])),
        (Some("z.example.com"), json!([z, catch_all])),
        (Some("a.example.com"), json!([a, z, catch_all])),
    ]
    .into_iter()
    .enumerate()
    {
        if let Some(hostname) = hostname {
            insert_route(pool, 10001, hostname).await;
        }
        assert!(rebuild_vpc(&ctx, vpc).await.unwrap());
        assert!(rebuild_vpc(&ctx, vpc).await.unwrap());
        let state = replies.lock().unwrap();
        assert_eq!(
            state.1.len(),
            index + 1,
            "one PUT for drift and none for equality"
        );
        assert_eq!(state.1[index], json!({"config": {"ingress": ingress}}));
    }
    server.abort();
}

async fn seed_vpcs(pool: &PgPool) {
    sqlx::raw_sql(include_str!("rebuild_fixture.sql"))
        .execute(pool)
        .await
        .unwrap();
}

async fn insert_route(pool: &PgPool, vmid: i32, hostname: &str) {
    let result = sqlx::query(
        "with route as (
           insert into resources (project_id, kind, name, parent_id)
           select r.project_id, 'route', split_part($2, '.', 1), r.id
           from resources r join virtual_machines v on v.id = r.id where v.vmid = $1
           returning id, parent_id
         )
         insert into public_routes (id, endpoint_id, zone_id, hostname)
         select route.id, e.id, z.id, $2
         from route join endpoints e on e.resource_id = route.parent_id
         cross join cloudflare_zones z",
    )
    .bind(vmid)
    .bind(hostname)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(result.rows_affected(), 1, "fixture must store {hostname}");
}
