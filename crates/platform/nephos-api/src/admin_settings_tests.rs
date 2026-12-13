//! Router tests for admin settings with a fresh PostgreSQL database per case.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use nephos_store::users::{self, NewUser};
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

use super::SETTINGS_PATH;
use crate::AppState;
use crate::auth::{LOGIN_PATH, hash};

const PASSWORD: &str = "correct horse battery";

struct Server {
    app: Router,
    pool: PgPool,
    _database: TestDatabase,
}

impl Server {
    async fn start() -> Option<Self> {
        let db = TestDatabase::new().await.ok()?;
        let database = Database::connect(db.url())
            .await
            .expect("migrated database");
        let pool = database.pool().clone();
        let app = crate::router(AppState::new(database));
        Some(Self {
            app,
            pool,
            _database: db,
        })
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, header::HeaderMap, Value) {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        let body = if let Some(value) = body {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(value.to_string())
        } else {
            Body::empty()
        };
        let resp = self
            .app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let (parts, body) = resp.into_parts();
        let bytes = to_bytes(body, 1 << 20).await.unwrap();
        (
            parts.status,
            parts.headers,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn sign_in(&self, username: &str, is_admin: bool) -> (String, Uuid) {
        let user = users::create(
            &self.pool,
            None,
            &NewUser {
                username: username.to_owned(),
                first_name: "Test".to_owned(),
                last_name: "Admin".to_owned(),
                email: None,
                is_admin,
                password_hash: Some(hash(PASSWORD).unwrap()),
                must_change: false,
            },
        )
        .await
        .unwrap();
        let (status, headers, _) = self
            .request(
                Method::POST,
                LOGIN_PATH,
                None,
                Some(json!({ "username": username, "password": PASSWORD })),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let cookie = headers[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        (cookie.to_owned(), user.id)
    }

    async fn put(&self, cookie: &str, key: &str, value: Value) -> (StatusCode, Value) {
        let (status, _, body) = self
            .request(
                Method::PUT,
                &format!("{SETTINGS_PATH}/{key}"),
                Some(cookie),
                Some(json!({"value": value})),
            )
            .await;
        (status, body)
    }

    async fn list(&self, cookie: &str) -> Value {
        let (status, _, body) = self
            .request(Method::GET, SETTINGS_PATH, Some(cookie), None)
            .await;
        assert_eq!(status, StatusCode::OK);
        body
    }

    async fn stored(&self, key: &str) -> Option<(Value, Option<Uuid>)> {
        sqlx::query_as("select value, updated_by from settings where key = $1")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }
}

fn entry(list: &Value, key: &str) -> Value {
    list.as_array()
        .unwrap()
        .iter()
        .find(|item| item["key"] == key)
        .unwrap()
        .clone()
}

#[tokio::test]
async fn non_admin_gets_403() {
    let Some(server) = Server::start().await else {
        return;
    };
    let (cookie, _) = server.sign_in("reader", false).await;
    let (status, _, _) = server
        .request(Method::GET, SETTINGS_PATH, Some(&cookie), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        server
            .put(&cookie, "network.gateway_swap_mib", json!(0))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert!(server.stored("network.gateway_swap_mib").await.is_none());
}

#[tokio::test]
async fn lists_keys_with_defaults() {
    let Some(server) = Server::start().await else {
        return;
    };
    let (cookie, _) = server.sign_in("admin", true).await;
    nephos_store::set_setting(&server.pool, "internal.hidden", "true")
        .await
        .unwrap();
    let listed = server.list(&cookie).await;
    let expected = [
        ("compute.default_cpu_type", json!("x86-64-v3")),
        ("network.gateway_memory_mib", json!(128)),
        ("network.gateway_cpuunits", json!(50)),
        ("network.gateway_swap_mib", json!(128)),
        ("quota.default", json!({})),
        ("projects.max_per_user", Value::Null),
        ("capacity.vm_memory_overhead_mib", json!(64)),
        ("projects.creation", json!({"mode": "open"})),
        ("image.security_evidence_url", Value::Null),
    ];
    assert_eq!(listed.as_array().unwrap().len(), expected.len());
    for (key, default) in expected {
        let row = entry(&listed, key);
        assert_eq!(row["value"], Value::Null, "{key}");
        assert_eq!(row["default"], default, "{key}");
        assert!(!row["description"].as_str().unwrap().is_empty());
    }
}

#[tokio::test]
async fn put_then_get_round_trips() {
    let Some(server) = Server::start().await else {
        return;
    };
    let (cookie, _) = server.sign_in("first-admin", true).await;
    let (second, updater) = server.sign_in("second-admin", true).await;
    let valid = [
        ("compute.default_cpu_type", json!("host")),
        ("network.gateway_memory_mib", json!(65536)),
        ("network.gateway_cpuunits", json!(10000)),
        ("network.gateway_swap_mib", json!(0)),
        (
            "quota.default",
            json!({"max_vcpu": 0, "max_memory_mib": 4294967296_i64}),
        ),
        ("projects.max_per_user", json!(1)),
        ("capacity.vm_memory_overhead_mib", json!(1024)),
        ("projects.creation", json!({"mode": "admins_only"})),
        (
            "image.security_evidence_url",
            json!("https://example.com/security-builds.json"),
        ),
    ];
    for (key, value) in &valid {
        assert_eq!(
            server.put(&cookie, key, value.clone()).await.0,
            StatusCode::NO_CONTENT,
            "{key}"
        );
        assert_eq!(
            server.put(&second, key, value.clone()).await.0,
            StatusCode::NO_CONTENT,
            "{key}"
        );
        assert_eq!(
            server.stored(key).await,
            Some((value.clone(), Some(updater)))
        );
    }
    let listed = server.list(&second).await;
    for (key, value) in valid {
        assert_eq!(entry(&listed, key)["value"], value, "{key}");
    }
    assert_eq!(
        nephos_store::default_cpu_type(&server.pool).await.unwrap(),
        "host"
    );
    assert!(
        !crate::auth::projects_creation_open(&server.pool)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn admins_only_creation_still_allows_owner_to_patch_project() {
    let Some(server) = Server::start().await else {
        return;
    };
    let (owner, _) = server.sign_in("owner", false).await;
    let (status, _, project) = server
        .request(
            Method::POST,
            "/api/projects",
            Some(&owner),
            Some(json!({"name": "original"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let id = project["id"].as_str().unwrap();

    let (admin, _) = server.sign_in("admin", true).await;
    let (status, body) = server
        .put(&admin, "projects.creation", json!({"mode": "admins_only"}))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let (status, _, updated) = server
        .request(
            Method::PATCH,
            &format!("/api/projects/{id}"),
            Some(&owner),
            Some(json!({"name": "renamed"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["name"], "renamed");

    let (status, _, body) = server
        .request(
            Method::POST,
            "/api/projects",
            Some(&owner),
            Some(json!({"name": "another"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn null_resets_to_default() {
    let Some(server) = Server::start().await else {
        return;
    };
    let (cookie, _) = server.sign_in("admin", true).await;
    let key = "network.gateway_swap_mib";
    assert_eq!(
        server.put(&cookie, key, json!(0)).await.0,
        StatusCode::NO_CONTENT
    );
    for _ in 0..2 {
        assert_eq!(
            server.put(&cookie, key, Value::Null).await.0,
            StatusCode::NO_CONTENT
        );
        assert!(server.stored(key).await.is_none());
    }
    let row = entry(&server.list(&cookie).await, key);
    assert_eq!(row["value"], Value::Null);
    assert_eq!(row["default"], 128);
    assert_eq!(
        nephos_store::gateway_swap_mib(&server.pool).await.unwrap(),
        128
    );
    let key = "image.security_evidence_url";
    assert_eq!(
        server
            .put(&cookie, key, json!("https://example.com/feed"))
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        server.put(&cookie, key, Value::Null).await.0,
        StatusCode::NO_CONTENT
    );
    assert!(server.stored(key).await.is_none());
}

#[tokio::test]
async fn invalid_value_is_400() {
    let Some(server) = Server::start().await else {
        return;
    };
    let (cookie, _) = server.sign_in("admin", true).await;
    for invalid_body in [json!({}), json!([null])] {
        let (status, _, body) = server
            .request(
                Method::PUT,
                &format!("{SETTINGS_PATH}/network.gateway_memory_mib"),
                Some(&cookie),
                Some(invalid_body),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body["error"].as_str().unwrap().contains("value field"));
    }
    for (key, bad, rule) in [
        ("compute.default_cpu_type", json!("invalid"), "CPU type"),
        ("network.gateway_memory_mib", json!(63), "64 through 65536"),
        ("network.gateway_cpuunits", json!(10001), "1 through 10000"),
        ("network.gateway_swap_mib", json!(0.5), "0 through 65536"),
        ("quota.default", json!({"unexpected": 1}), "known fields"),
        (
            "quota.default",
            json!({"max_vcpu": -1}),
            "nonnegative integers",
        ),
        (
            "quota.default",
            json!({"max_vcpu": null}),
            "nonnegative integers",
        ),
        (
            "quota.default",
            json!({"max_vcpu": 2147483648_i64}),
            "storage ranges",
        ),
        ("projects.max_per_user", json!(0), "project limit"),
        (
            "capacity.vm_memory_overhead_mib",
            json!("64"),
            "0 through 1024",
        ),
        (
            "projects.creation",
            json!({"mode": "all"}),
            "open or admins_only",
        ),
        (
            "image.security_evidence_url",
            json!("http://example.com/feed"),
            "HTTPS URL",
        ),
        (
            "image.security_evidence_url",
            json!("https://user@example.com/feed"),
            "without credentials",
        ),
        (
            "image.security_evidence_url",
            json!("https://example.com/feed?token=example-secret"),
            "without credentials",
        ),
    ] {
        let (status, body) = server.put(&cookie, key, bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{key}: {body}");
        assert!(
            body["error"].as_str().unwrap().contains(rule),
            "{key}: {body}"
        );
        assert!(server.stored(key).await.is_none());
    }
}

#[tokio::test]
async fn admin_settings_hide_a_legacy_url_with_query_credentials() {
    let Some(server) = Server::start().await else {
        return;
    };
    let (cookie, _) = server.sign_in("admin", true).await;
    let key = "image.security_evidence_url";
    sqlx::query("insert into settings (key, value) values ($1, $2)")
        .bind(key)
        .bind(json!("https://example.com/feed?token=example-secret"))
        .execute(&server.pool)
        .await
        .unwrap();
    let listed = server.list(&cookie).await;
    assert_eq!(entry(&listed, key)["value"], Value::Null);
    assert!(!listed.to_string().contains("example-secret"));
}

#[tokio::test]
async fn unknown_key_is_404() {
    let Some(server) = Server::start().await else {
        return;
    };
    let (cookie, _) = server.sign_in("admin", true).await;
    assert_eq!(
        server.put(&cookie, "internal.unknown", Value::Null).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn vpc_range_is_not_editable() {
    let Some(server) = Server::start().await else {
        return;
    };
    let (cookie, _) = server.sign_in("admin", true).await;
    let key = "network.vpc_range";
    let original = json!("10.10.0.0/16");
    nephos_store::set_setting(&server.pool, key, &original.to_string())
        .await
        .unwrap();
    assert_eq!(
        server.put(&cookie, key, json!("10.20.0.0/16")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(server.stored(key).await.unwrap().0, original);
    assert!(
        server
            .list(&cookie)
            .await
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["key"] != key)
    );
}
