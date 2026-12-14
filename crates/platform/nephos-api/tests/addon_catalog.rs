//! Exercises add-on catalog visibility and writes through the full API router.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use nephos_api::{AppState, auth};
use nephos_store::users::{self, NewUser};
use nephos_store::{Database, TestDatabase, projects};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

const CATALOG: &str = "/api/addons";
const ADMIN: &str = "/api/admin/addons";
const PASSWORD: &str = "correct horse battery";
const NVIDIA: &str =
    include_str!("../../../providers/nephos-prov-addon/manifests/nvidia-cuda.json");

struct Server {
    pool: PgPool,
    app: Router,
    _db: TestDatabase,
}

impl Server {
    async fn start() -> Option<Self> {
        let db = match TestDatabase::new().await {
            Ok(db) => db,
            Err(_) if std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none() => return None,
            Err(error) => panic!("test database: {error}"),
        };
        let database = Database::connect(db.url()).await.expect("run migrations");
        let pool = database.pool().clone();
        Some(Self {
            pool,
            app: nephos_api::router(AppState::new(database)),
            _db: db,
        })
    }

    async fn sign_in(&self, name: &str, admin: bool) -> String {
        let user = users::create(
            &self.pool,
            None,
            &NewUser {
                username: name.into(),
                first_name: "Test".into(),
                last_name: "User".into(),
                email: None,
                is_admin: admin,
                password_hash: Some(auth::hash(PASSWORD).unwrap()),
                must_change: false,
            },
        )
        .await
        .unwrap();
        if !admin {
            projects::create_project(&self.pool, "example-project", None, user.id, None)
                .await
                .unwrap();
        }
        let login = json!({"username": name, "password": PASSWORD}).to_string();
        let response = self
            .send(Method::POST, auth::LOGIN_PATH, None, &login)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    }

    async fn record_scratch_install_success(&self, id: uuid::Uuid) {
        sqlx::query("UPDATE addons SET tested_at = now() WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        cookie: Option<&str>,
        body: &str,
    ) -> axum::response::Response {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        self.app
            .clone()
            .oneshot(request.body(Body::from(body.to_owned())).unwrap())
            .await
            .unwrap()
    }

    async fn json(
        &self,
        method: Method,
        path: &str,
        cookie: Option<&str>,
        body: &str,
        status: StatusCode,
    ) -> Value {
        let response = self.send(method, path, cookie, body).await;
        let actual = response.status();
        let content_type = response.headers().get(header::CONTENT_TYPE).cloned();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        assert_eq!(actual, status, "{}", String::from_utf8_lossy(&bytes));
        assert_eq!(content_type.unwrap(), "application/json");
        serde_json::from_slice(&bytes).unwrap()
    }
}

fn custom() -> Value {
    json!({
        "title": "Example tool",
        "description": "Example description",
        "manifest": {
            "name": "example-tool",
            "category": "tool",
            "version": {"static": {"versions": [{"version": "2.0", "tag": "stable", "preferred": true}]}},
            "scripts": {"ubuntu": {"install": "true"}}
        }
    })
}

#[tokio::test]
async fn member_lists_addons_and_cached_versions_without_refreshing() {
    let Some(server) = Server::start().await else {
        return;
    };
    let member = server.sign_in("reader", false).await;
    let id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO addons (name, display_name, manifest, builtin, enabled, requires_device)
         VALUES ('nvidia-cuda', 'NVIDIA Driver and CUDA', $1, true, true, 'gpu') RETURNING id",
    )
    .bind(NVIDIA)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO addon_versions (addon_id, tag, version, resolved_at)
         VALUES ($1, '99.1.0', '99.1.0', '2000-01-01'), ($1, 'latest', '99.1.0', '2000-01-01')",
    )
    .bind(id)
    .execute(&server.pool)
    .await
    .unwrap();

    server
        .json(Method::GET, CATALOG, None, "", StatusCode::UNAUTHORIZED)
        .await;
    let list = server
        .json(Method::GET, CATALOG, Some(&member), "", StatusCode::OK)
        .await;
    assert_eq!(
        list,
        json!([{
            "id": id, "name": "nvidia-cuda", "title": "NVIDIA Driver and CUDA", "description": "",
            "enabled": true, "builtin": true, "requires": [], "devices": ["gpu"], "default_tag": "latest",
            "versions": [{"tag": "99.1.0", "version": "99.1.0"}, {"tag": "latest", "version": "99.1.0"}]
        }])
    );
}

#[tokio::test]
async fn admin_adds_edits_disables_and_reenables_a_custom_addon() {
    let Some(server) = Server::start().await else {
        return;
    };
    let member = server.sign_in("reader", false).await;
    let admin = server.sign_in("writer", true).await;
    let request = custom().to_string();
    server
        .json(
            Method::POST,
            ADMIN,
            Some(&member),
            &request,
            StatusCode::FORBIDDEN,
        )
        .await;
    let mut pre_enabled = custom();
    pre_enabled["enabled"] = json!(true);
    server
        .json(
            Method::POST,
            ADMIN,
            Some(&admin),
            &pre_enabled.to_string(),
            StatusCode::BAD_REQUEST,
        )
        .await;
    let created = server
        .json(
            Method::POST,
            ADMIN,
            Some(&admin),
            &request,
            StatusCode::CREATED,
        )
        .await;
    assert_eq!(created["enabled"], false);
    assert_eq!(created["manifest"], custom()["manifest"]);
    assert_eq!(
        created["versions"],
        json!([{"tag":"2.0","version":"2.0"},{"tag":"stable","version":"2.0"}])
    );
    server
        .json(
            Method::POST,
            ADMIN,
            Some(&admin),
            &request,
            StatusCode::CONFLICT,
        )
        .await;

    let id: uuid::Uuid = serde_json::from_value(created["id"].clone()).unwrap();
    let path = format!("{ADMIN}/{id}");
    let enable = r#"{"enabled":true}"#;
    let scratch_required =
        json!({"error": "the current manifest must pass a scratch install before enabling"});
    assert_eq!(
        server
            .json(
                Method::PATCH,
                &path,
                Some(&admin),
                enable,
                StatusCode::BAD_REQUEST
            )
            .await,
        scratch_required
    );
    server.record_scratch_install_success(id).await;

    let mut replacement = custom()["manifest"].clone();
    replacement["version"]["static"]["versions"][0]["version"] = json!("3.0");
    let mut edit = json!({"title": "Updated tool", "description": "Changed", "enabled": true, "manifest": replacement});
    server
        .json(
            Method::PATCH,
            &path,
            Some(&member),
            &edit.to_string(),
            StatusCode::FORBIDDEN,
        )
        .await;
    assert_eq!(
        server
            .json(
                Method::PATCH,
                &path,
                Some(&admin),
                &edit.to_string(),
                StatusCode::BAD_REQUEST
            )
            .await,
        scratch_required
    );
    let after_rejection = server
        .json(Method::GET, CATALOG, Some(&admin), "", StatusCode::OK)
        .await;
    assert_eq!(after_rejection, json!([created]));

    edit.as_object_mut().unwrap().remove("enabled");
    let edited = server
        .json(
            Method::PATCH,
            &path,
            Some(&admin),
            &edit.to_string(),
            StatusCode::OK,
        )
        .await;
    assert_eq!(edited["enabled"], false);
    assert_eq!(edited["title"], "Updated tool");
    assert_eq!(edited["description"], "Changed");
    assert_eq!(
        edited["versions"],
        json!([{"tag":"3.0","version":"3.0"},{"tag":"stable","version":"3.0"}])
    );
    assert_eq!(
        server
            .json(
                Method::PATCH,
                &path,
                Some(&admin),
                enable,
                StatusCode::BAD_REQUEST
            )
            .await,
        scratch_required
    );
    server.record_scratch_install_success(id).await;
    let enabled = server
        .json(Method::PATCH, &path, Some(&admin), enable, StatusCode::OK)
        .await;
    assert_eq!(enabled["enabled"], true);
    let visible = server
        .json(Method::GET, CATALOG, Some(&member), "", StatusCode::OK)
        .await;
    assert_eq!(visible[0]["id"], created["id"]);

    replacement["requires"] = json!([{"addon": "missing-tool"}]);
    let rejected = json!({"title": "Rolled back", "manifest": replacement}).to_string();
    server
        .json(
            Method::PATCH,
            &path,
            Some(&admin),
            &rejected,
            StatusCode::BAD_REQUEST,
        )
        .await;
    let after_rejection = server
        .json(Method::GET, CATALOG, Some(&member), "", StatusCode::OK)
        .await;
    assert_eq!(after_rejection, visible);

    server
        .json(
            Method::PATCH,
            &path,
            Some(&admin),
            r#"{"enabled":false}"#,
            StatusCode::OK,
        )
        .await;
    let hidden = server
        .json(Method::GET, CATALOG, Some(&member), "", StatusCode::OK)
        .await;
    assert_eq!(hidden, json!([]));
    let admin_list = server
        .json(Method::GET, CATALOG, Some(&admin), "", StatusCode::OK)
        .await;
    assert_eq!(admin_list[0]["enabled"], false);
    assert_eq!(admin_list[0]["title"], "Updated tool");
    let reenabled = server
        .json(Method::PATCH, &path, Some(&admin), enable, StatusCode::OK)
        .await;
    assert_eq!(reenabled["enabled"], true);
}

#[tokio::test]
async fn invalid_addon_id_returns_json_after_authorization() {
    let Some(server) = Server::start().await else {
        return;
    };
    let path = format!("{ADMIN}/%FF");
    let member = server.sign_in("reader", false).await;
    let admin = server.sign_in("writer", true).await;
    for (cookie, status, error) in [
        (None, StatusCode::UNAUTHORIZED, "sign in to use this API"),
        (
            Some(member.as_str()),
            StatusCode::FORBIDDEN,
            "only an administrator can do this",
        ),
        (
            Some(admin.as_str()),
            StatusCode::BAD_REQUEST,
            "invalid add-on id",
        ),
    ] {
        assert_eq!(
            server
                .json(Method::PATCH, &path, cookie, "{}", status)
                .await,
            json!({"error": error})
        );
    }
}

#[tokio::test]
async fn malformed_unknown_and_untrusted_manifests_are_rejected() {
    let Some(server) = Server::start().await else {
        return;
    };
    let admin = server.sign_in("writer", true).await;
    let mut unknown = custom();
    unknown["manifest"]["version"] = json!({"unknown": {}});
    let mut parser = custom();
    parser["manifest"]["version"] =
        json!({"upstream": {"url": "https://example.com/versions", "parser": "custom"}});
    let mut untrusted = custom();
    untrusted["manifest"]["version"] = json!({"upstream": {"url": "https://example.com/versions"}});
    let mut invalid = custom();
    invalid["manifest"]["scripts"] = json!({});
    for body in [
        "{".into(),
        unknown.to_string(),
        parser.to_string(),
        untrusted.to_string(),
        invalid.to_string(),
    ] {
        let response = server
            .json(
                Method::POST,
                ADMIN,
                Some(&admin),
                &body,
                StatusCode::BAD_REQUEST,
            )
            .await;
        assert!(response["error"].as_str().is_some());
    }
    let list = server
        .json(Method::GET, CATALOG, Some(&admin), "", StatusCode::OK)
        .await;
    assert_eq!(list, json!([]));
}
