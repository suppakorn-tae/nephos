//! Retry and adoption tests for Cloudflare tunnel creation.

use super::*;
use std::sync::Mutex;

#[derive(Default)]
struct Fake {
    state: Mutex<(Option<String>, usize, bool)>,
}

#[async_trait::async_trait]
impl TunnelClient for Fake {
    async fn find(&self, _: &str, name: &str) -> Result<Option<String>, ()> {
        let state = self.state.lock().unwrap();
        Ok(state
            .0
            .as_ref()
            .filter(|stored| stored.as_str() == name)
            .map(|_| "id".into()))
    }
    async fn create(&self, _: &str, name: &str) -> Result<String, ()> {
        let mut state = self.state.lock().unwrap();
        state.0 = Some(name.into());
        state.1 += 1;
        if state.2 {
            state.2 = false;
            return Err(());
        }
        Ok("id".into())
    }
}

#[tokio::test]
async fn creates_once_and_reuses_existing() {
    let fake = Fake::default();
    let vpc = Uuid::now_v7();
    assert_eq!(find_or_create(&fake, "account", vpc).await.unwrap(), "id");
    assert_eq!(find_or_create(&fake, "account", vpc).await.unwrap(), "id");
    assert_eq!(fake.state.lock().unwrap().1, 1);
}

#[tokio::test]
async fn lost_create_reply_is_adopted_on_retry() {
    let fake = Fake::default();
    fake.state.lock().unwrap().2 = true;
    let vpc = Uuid::now_v7();
    assert!(find_or_create(&fake, "account", vpc).await.is_err());
    assert_eq!(find_or_create(&fake, "account", vpc).await.unwrap(), "id");
    assert_eq!(fake.state.lock().unwrap().1, 1);
}

#[tokio::test]
async fn stores_the_fetched_token_encrypted_and_skips_without_connection() {
    assert_tunnel_stored(true).await;
}

#[tokio::test]
async fn creates_missing_tunnel_and_stores_its_token() {
    assert_tunnel_stored(false).await;
}

async fn assert_tunnel_stored(already_exists: bool) {
    use crate::tests::{FakeSdn, insert_vpc_rows, make_ctx, resource, setup_db};
    use axum::{Json, Router, routing::get};
    use nephos_store::{cloudflare, secrets::SecretStore, vpc_tunnel};
    use serde_json::{Value, json};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let Some((_db, pool)) = setup_db().await else {
        return;
    };
    let r = resource();
    insert_vpc_rows(&pool, &r, "nxabc123", 1000).await.unwrap();
    let secrets = SecretStore::from_json(br#"{"version":1,"active_key_id":"test","keys":{"test":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#).unwrap();
    let mut ctx = make_ctx(Box::new(FakeSdn::new()));
    ctx.pool = Some(pool.clone());
    ctx.secrets = Some(secrets.clone());
    assert_eq!(
        ensure(&ctx, &r, None).await.unwrap(),
        "skipped: no Cloudflare connection available"
    );
    let connection = cloudflare::create_connection(&pool, &secrets, "test", "account", "api-token")
        .await
        .unwrap();
    cloudflare::sync_zones(
        &pool,
        connection.id,
        &[("zone".into(), "example.com".into())],
    )
    .await
    .unwrap();
    let zone = cloudflare::list_zones(&pool).await.unwrap().remove(0);
    cloudflare::set_default_zone(&pool, zone.id).await.unwrap();
    let name = vpc_tunnel::tunnel_name(r.id.as_uuid());
    let requests = Arc::new(AtomicUsize::new(0));
    let lookup = requests.clone();
    let create = requests.clone();
    let fetch = requests.clone();
    let expected_name = name.clone();
    let app = Router::new()
        .route(
            "/accounts/account/cfd_tunnel",
            get(move || async move {
                assert_eq!(lookup.fetch_add(1, Ordering::Relaxed), 0);
                let result = if already_exists {
                    json!([{"id": "tunnel-id", "name": name}])
                } else {
                    json!([])
                };
                Json(json!({"success": true, "result": result}))
            })
            .post(move |Json(body): Json<Value>| async move {
                assert!(!already_exists);
                assert_eq!(create.fetch_add(1, Ordering::Relaxed), 1);
                assert_eq!(
                    body,
                    json!({"name": expected_name, "config_src": "cloudflare"})
                );
                Json(json!({"success": true, "result": {"id": "tunnel-id", "name": expected_name}}))
            }),
        )
        .route(
            "/accounts/account/cfd_tunnel/tunnel-id/token",
            get(move || async move {
                assert_eq!(
                    fetch.fetch_add(1, Ordering::Relaxed),
                    if already_exists { 1 } else { 2 }
                );
                Json(json!({"success": true, "result": "connector-secret"}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = CfClient::with_base_url(&base, "api-token").unwrap();
    assert_eq!(ensure(&ctx, &r, Some(&client)).await.unwrap(), "ready");
    assert_eq!(
        requests.load(Ordering::Relaxed),
        if already_exists { 2 } else { 3 }
    );
    let stored = vpc_tunnel::vpc_tunnel(&pool, &secrets, r.id.as_uuid())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.connection_id, connection.id);
    assert_eq!(stored.tunnel_id, "tunnel-id");
    assert_eq!(stored.token.expose(), b"connector-secret");
    assert!(!format!("{stored:?}").contains("connector-secret"));
    let ciphertext: Vec<u8> = sqlx::query_scalar("select s.ciphertext from secrets s join vpcs v on s.id = v.cf_tunnel_token_id where v.id = $1").bind(r.id.as_uuid()).fetch_one(&pool).await.unwrap();
    assert!(
        !ciphertext
            .windows(b"connector-secret".len())
            .any(|w| w == b"connector-secret")
    );
    server.abort();
}

#[tokio::test]
async fn delete_succeeds_when_vpc_row_was_never_created() {
    use crate::tests::{FakeSdn, make_ctx, resource, setup_db};

    let Some((_db, pool)) = setup_db().await else {
        return;
    };
    let mut ctx = make_ctx(Box::new(FakeSdn::new()));
    ctx.pool = Some(pool);

    delete(&ctx, &resource()).await.unwrap();
}

#[tokio::test]
async fn delete_retries_after_partial_progress_and_preserves_foreign_records() {
    use crate::tests::{FakeSdn, insert_vpc_rows, make_ctx, resource, setup_db};
    use axum::{
        Json, Router,
        extract::Path,
        http::StatusCode,
        routing::{delete, get},
    };
    use nephos_store::{cloudflare, secrets::SecretStore, vpc_tunnel};
    use serde_json::json;
    use std::sync::Arc;

    let Some((_db, pool)) = setup_db().await else {
        return;
    };
    let r = resource();
    insert_vpc_rows(&pool, &r, "nxabc123", 1000).await.unwrap();
    let secrets = SecretStore::from_json(br#"{"version":1,"active_key_id":"test","keys":{"test":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#).unwrap();
    let mut ctx = make_ctx(Box::new(FakeSdn::new()));
    ctx.pool = Some(pool.clone());
    ctx.secrets = Some(secrets.clone());
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let list = events.clone();
    let record = events.clone();
    let connections = events.clone();
    let tunnel_delete = events.clone();
    let app = Router::new()
        .route("/zones/zone/dns_records", get(move || { let list = list.clone(); async move {
            let mut events = list.lock().unwrap();
            events.push("list".into());
            let deleted = events.iter().any(|e| e == "record");
            let mut records = vec![json!({"id":"foreign", "name":"other.example.com", "content":"other.cfargotunnel.com", "proxied":true, "comment":"nephos"}), json!({"id":"unowned", "name":"unowned.example.com", "content":"tunnel-id.cfargotunnel.com", "proxied":true})];
            if !deleted { records.push(json!({"id":"owned", "name":"app.example.com", "content":"tunnel-id.cfargotunnel.com", "proxied":true, "comment":"nephos"})); }
            Json(json!({"success":true,"result":records,"result_info":{"total_pages":1}}))
        }}))
        .route("/zones/zone/dns_records/{id}", delete(move |Path(id): Path<String>| { let record = record.clone(); async move {
            assert_eq!(id, "owned"); record.lock().unwrap().push("record".into()); Json(json!({"success":true,"result":{}}))
        }}))
        .route("/accounts/account/cfd_tunnel/tunnel-id/connections", delete(move || { let connections = connections.clone(); async move {
            let mut events = connections.lock().unwrap(); events.push("connections".into());
            if events.iter().filter(|e| *e == "connections").count() == 1 { (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"success":false}))) } else { (StatusCode::NOT_FOUND, Json(json!({"success":false}))) }
        }}))
        .route("/accounts/account/cfd_tunnel/tunnel-id", delete(move || { let tunnel_delete = tunnel_delete.clone(); async move {
            tunnel_delete.lock().unwrap().push("tunnel".into()); (StatusCode::NOT_FOUND, Json(json!({"success":false})))
        }}));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = CfClient::with_base_url(
        &format!("http://{}/", listener.local_addr().unwrap()),
        "api-token",
    )
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    delete_with_client(&ctx, &r, Some(&client)).await.unwrap();
    assert!(events.lock().unwrap().is_empty());
    let connection = cloudflare::create_connection(&pool, &secrets, "test", "account", "api-token")
        .await
        .unwrap();
    cloudflare::sync_zones(
        &pool,
        connection.id,
        &[("zone".into(), "example.com".into())],
    )
    .await
    .unwrap();
    let zone = cloudflare::list_zones(&pool).await.unwrap().remove(0);
    cloudflare::set_default_zone(&pool, zone.id).await.unwrap();
    vpc_tunnel::set_vpc_tunnel(
        &pool,
        &secrets,
        r.id.as_uuid(),
        connection.id,
        "tunnel-id",
        b"token",
    )
    .await
    .unwrap();
    assert!(delete_with_client(&ctx, &r, Some(&client)).await.is_err());
    assert!(
        vpc_tunnel::vpc_tunnel(&pool, &secrets, r.id.as_uuid())
            .await
            .unwrap()
            .is_some()
    );
    delete_with_client(&ctx, &r, Some(&client)).await.unwrap();
    assert!(
        vpc_tunnel::vpc_tunnel(&pool, &secrets, r.id.as_uuid())
            .await
            .unwrap()
            .is_none()
    );
    delete_with_client(&ctx, &r, Some(&client)).await.unwrap();
    assert_eq!(
        *events.lock().unwrap(),
        [
            "list",
            "record",
            "connections",
            "list",
            "connections",
            "tunnel"
        ]
    );
    server.abort();
}
