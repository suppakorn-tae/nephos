//! Router tests for administrator IP pool management.

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use nephos_store::users::{self, NewUser};
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::*;

struct Server {
    app: Router,
    db: Database,
    cookie: String,
    _test_db: TestDatabase,
}

impl Server {
    async fn start(is_admin: bool) -> Option<Self> {
        let test_db = match TestDatabase::new().await {
            Ok(db) => db,
            Err(error) => {
                eprintln!("IP pool tests need Postgres (set NEPHOS_TEST_ADMIN_URL): {error}");
                return None;
            }
        };
        let db = Database::connect(test_db.url()).await.unwrap();
        let password = "correct horse battery";
        users::create(
            db.pool(),
            None,
            &NewUser {
                username: "tester".into(),
                first_name: "Test".into(),
                last_name: "Person".into(),
                email: None,
                is_admin,
                password_hash: Some(auth::hash(password).unwrap()),
                must_change: false,
            },
        )
        .await
        .unwrap();
        let app = crate::router(AppState::new(db.clone()));
        let login = app
            .clone()
            .oneshot(
                Request::post(auth::LOGIN_PATH)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({"username": "tester", "password": password}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::OK);
        let cookie = login.headers()[header::SET_COOKIE].to_str().unwrap();
        Some(Self {
            app,
            db,
            cookie: cookie.split(';').next().unwrap().into(),
            _test_db: test_db,
        })
    }

    async fn call(&self, method: Method, path: &str, body: Value, expected: StatusCode) -> Value {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header(header::COOKIE, &self.cookie)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        assert_eq!(status, expected, "{}", String::from_utf8_lossy(&body));
        if expected == StatusCode::NO_CONTENT {
            assert!(body.is_empty());
            return Value::Null;
        }
        serde_json::from_slice(&body).unwrap()
    }
}

fn definition() -> Value {
    json!({"name": "pool", "subnet": "10.10.40.0/24", "range_start": "10.10.40.100",
        "range_end": "10.10.40.110", "gateway": "10.10.40.1"})
}

#[tokio::test]
async fn non_admin_gets_403() {
    let Some(server) = Server::start(false).await else {
        return;
    };
    let item = format!("{POOLS_PATH}/{}", Uuid::now_v7());
    for (method, path) in [
        (Method::GET, POOLS_PATH),
        (Method::POST, POOLS_PATH),
        (Method::PUT, item.as_str()),
        (Method::DELETE, item.as_str()),
    ] {
        server
            .call(method, path, Value::Null, StatusCode::FORBIDDEN)
            .await;
    }
}

#[tokio::test]
async fn create_list_update_delete() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    let mut definition = definition();
    definition["exclusions"] = json!(["10.10.40.101"]);
    definition["vlan_id"] = json!(40);
    let created = server
        .call(
            Method::POST,
            POOLS_PATH,
            definition.clone(),
            StatusCode::CREATED,
        )
        .await;
    let id = created["id"].as_str().unwrap();
    let mut expected = definition.clone();
    expected["id"] = json!(id);
    expected["enabled"] = json!(true);
    expected["used"] = json!(0);
    expected["size"] = json!(10);
    assert_eq!(created, expected);
    server
        .call(
            Method::POST,
            POOLS_PATH,
            definition.clone(),
            StatusCode::CONFLICT,
        )
        .await;
    assert_eq!(
        server
            .call(Method::GET, POOLS_PATH, Value::Null, StatusCode::OK)
            .await,
        json!([created])
    );

    let path = format!("{POOLS_PATH}/{id}");
    let mut replacement = definition;
    replacement["name"] = json!("renamed-pool");
    replacement["enabled"] = json!(false);
    replacement.as_object_mut().unwrap().remove("exclusions");
    expected["name"] = json!("renamed-pool");
    expected["enabled"] = json!(false);
    expected["exclusions"] = json!([]);
    expected["size"] = json!(11);
    for _ in 0..2 {
        assert_eq!(
            server
                .call(Method::PUT, &path, replacement.clone(), StatusCode::OK)
                .await,
            expected
        );
    }
    server
        .call(Method::DELETE, &path, Value::Null, StatusCode::NO_CONTENT)
        .await;
    server
        .call(Method::DELETE, &path, Value::Null, StatusCode::NOT_FOUND)
        .await;
    server
        .call(Method::PUT, &path, replacement, StatusCode::NOT_FOUND)
        .await;
    assert_eq!(
        server
            .call(Method::GET, POOLS_PATH, Value::Null, StatusCode::OK)
            .await,
        json!([])
    );
}

#[tokio::test]
async fn invalid_is_400_with_reason() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    for (gateway, reason) in [
        ("10.10.40.105", "IP pool gateway must be outside the range"),
        ("::1", "gateway must be an IPv4 address"),
    ] {
        let mut invalid = definition();
        invalid["gateway"] = json!(gateway);
        let error = server
            .call(Method::POST, POOLS_PATH, invalid, StatusCode::BAD_REQUEST)
            .await;
        assert_eq!(error, json!({"error": reason}));
    }
}

#[tokio::test]
async fn invalid_vlan_is_400_on_create_and_update() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    let created = server
        .call(Method::POST, POOLS_PATH, definition(), StatusCode::CREATED)
        .await;
    let path = format!("{POOLS_PATH}/{}", created["id"].as_str().unwrap());
    let expected = json!({"error": "IP pool VLAN must be between 1 and 4094"});
    for vlan_id in [0, 4095, 65536] {
        let mut invalid = definition();
        invalid["vlan_id"] = json!(vlan_id);
        assert_eq!(
            server
                .call(
                    Method::POST,
                    POOLS_PATH,
                    invalid.clone(),
                    StatusCode::BAD_REQUEST
                )
                .await,
            expected
        );
        invalid["enabled"] = json!(true);
        assert_eq!(
            server
                .call(Method::PUT, &path, invalid, StatusCode::BAD_REQUEST)
                .await,
            expected
        );
    }
}

#[tokio::test]
async fn delete_used_pool_is_409() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    let created = server
        .call(Method::POST, POOLS_PATH, definition(), StatusCode::CREATED)
        .await;
    let pool_id: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
    let db = server.db.pool();
    let ip_id = sqlx::query_scalar(
        "with project as (insert into projects (name) values ('test') returning id)
         insert into resources (project_id, kind, name) select id, 'ip', 'held-ip' from project returning id",
    ).fetch_one(db).await.unwrap();
    nephos_ipam::allocate_pool_address(db, pool_id, ip_id)
        .await
        .unwrap();

    let path = format!("{POOLS_PATH}/{pool_id}");
    let error = server
        .call(Method::DELETE, &path, Value::Null, StatusCode::CONFLICT)
        .await;
    assert_eq!(error, json!({"error": "pool has addresses in use"}));
    let listed = server
        .call(Method::GET, POOLS_PATH, Value::Null, StatusCode::OK)
        .await;
    assert_eq!(listed[0]["used"], 1);
    assert_eq!(listed[0]["vlan_id"], Value::Null);
}
