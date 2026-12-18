//! Router tests for marking hosts as EVPN exit nodes (#1025).

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::EXIT_PRIORITY_PATH;
use super::tests::{SESSION, Server};

impl Server {
    async fn exit_priority(
        &self,
        id: Uuid,
        method: Method,
        body: Option<Value>,
        signed_in: bool,
    ) -> (StatusCode, String) {
        let mut request = Request::builder()
            .method(method)
            .uri(EXIT_PRIORITY_PATH.replace("{id}", &id.to_string()))
            .header(header::CONTENT_TYPE, "application/json");
        if signed_in {
            request = request.header(header::COOKIE, format!("__Host-nephos={SESSION}"));
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let response = self
            .app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    async fn set(&self, priority: Value) -> (StatusCode, String) {
        self.exit_priority(
            self.host,
            Method::PUT,
            Some(json!({ "exit_priority": priority })),
            true,
        )
        .await
    }

    async fn clear(&self) -> (StatusCode, String) {
        self.exit_priority(self.host, Method::DELETE, None, true)
            .await
    }

    async fn stored(&self) -> Option<i16> {
        sqlx::query_scalar("select exit_priority from hosts where id = $1")
            .bind(self.host)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn audit(&self) -> Vec<(String, Value, String)> {
        sqlx::query_as(
            "select action, detail, actor_name from audit_log where target_id = $1 order by id",
        )
        .bind(self.host)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    /// A VPC resource; `ready` = its status says so. Returns its id.
    async fn vpc(&self, name: &str, ready: bool) -> Uuid {
        sqlx::query_scalar(
            "with p as (insert into projects (name) values ($1) returning id)
             insert into resources (project_id, kind, name, status)
             select id, 'vpc', $1, $2 from p returning id",
        )
        .bind(name)
        .bind(json!({ "ready": ready }))
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn generation(&self, resource: Uuid) -> i64 {
        sqlx::query_scalar("select generation from resources where id = $1")
            .bind(resource)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn only_an_administrator_changes_the_exit_priority() {
    let Some(server) = Server::start(false).await else {
        return;
    };
    let (status, _) = server.set(json!(100)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = server.clear().await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = server
        .exit_priority(
            server.host,
            Method::PUT,
            Some(json!({"exit_priority": 1})),
            false,
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(server.stored().await, None);
    assert!(server.audit().await.is_empty());
}

#[tokio::test]
async fn an_administrator_sets_and_clears_the_priority_and_it_is_audited() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    let (status, body) = server.set(json!(105)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(server.stored().await, Some(105));
    // a repeat is the same result
    assert_eq!(server.set(json!(105)).await.0, StatusCode::NO_CONTENT);
    assert_eq!(server.set(json!(0)).await.0, StatusCode::NO_CONTENT);
    assert_eq!(server.set(json!(254)).await.0, StatusCode::NO_CONTENT);
    assert_eq!(server.stored().await, Some(254));
    let (status, body) = server.clear().await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(server.stored().await, None);
    assert_eq!(server.clear().await.0, StatusCode::NO_CONTENT);

    let audit = server.audit().await;
    let actions: Vec<&str> = audit.iter().map(|(a, ..)| a.as_str()).collect();
    assert_eq!(
        actions,
        [
            "host.exit_priority.set",
            "host.exit_priority.set",
            "host.exit_priority.set",
            "host.exit_priority.set",
            "host.exit_priority.clear",
            "host.exit_priority.clear",
        ]
    );
    assert_eq!(audit[0].1, json!({"previous": null, "exit_priority": 105}));
    assert_eq!(audit[1].1, json!({"previous": 105, "exit_priority": 105}));
    assert_eq!(audit[4].1, json!({"previous": 254, "exit_priority": null}));
    assert!(audit.iter().all(|(.., actor)| actor == "tester"));
}

#[tokio::test]
async fn a_priority_outside_the_range_is_refused_and_changes_nothing() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    assert_eq!(server.set(json!(100)).await.0, StatusCode::NO_CONTENT);
    for bad in [
        json!(255),
        json!(-1),
        json!(1000),
        json!(70000),
        json!("10"),
        json!(1.5),
    ] {
        let (status, body) = server.set(bad.clone()).await;
        assert!(status == StatusCode::BAD_REQUEST, "{bad}: {status} {body}");
    }
    let (status, _) = server
        .exit_priority(server.host, Method::PUT, Some(json!({})), true)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = server
        .exit_priority(
            server.host,
            Method::PUT,
            Some(json!({"exit_priority": null})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(server.stored().await, Some(100));
    assert_eq!(server.audit().await.len(), 1);
}

#[tokio::test]
async fn an_unknown_host_is_404_and_leaves_no_audit_entry() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    let unknown = Uuid::now_v7();
    let (status, _) = server
        .exit_priority(
            unknown,
            Method::PUT,
            Some(json!({"exit_priority": 5})),
            true,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = server
        .exit_priority(unknown, Method::DELETE, None, true)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let count: i64 = sqlx::query_scalar("select count(*) from audit_log")
        .fetch_one(&server.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn a_change_asks_every_ready_vpc_to_reconcile_once() {
    let Some(server) = Server::start(true).await else {
        return;
    };
    let ready = server.vpc("ready-vpc", true).await;
    let pending = server.vpc("pending-vpc", false).await;
    let start = server.generation(ready).await;

    assert_eq!(server.set(json!(105)).await.0, StatusCode::NO_CONTENT);
    assert_eq!(server.generation(ready).await, start + 1);
    assert_eq!(
        server.generation(pending).await,
        start,
        "a VPC still being created is left alone"
    );
    let operation: (String, i64, Option<String>) = sqlx::query_as(
        "select o.action, o.target_generation, u.username from operations o \
         left join users u on u.id = o.actor_id where o.resource_id = $1",
    )
    .bind(ready)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(
        operation,
        ("update".to_owned(), start + 1, Some("tester".to_owned()))
    );
    let jobs: i64 = sqlx::query_scalar(
        "select count(*) from jobs where job_type = 'reconcile' and resource_id = $1",
    )
    .bind(ready)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(jobs, 1);

    // the same value again changes nothing, so nothing is reconciled
    assert_eq!(server.set(json!(105)).await.0, StatusCode::NO_CONTENT);
    assert_eq!(server.generation(ready).await, start + 1);
    // a new value does, and so does clearing the mark
    assert_eq!(server.set(json!(50)).await.0, StatusCode::NO_CONTENT);
    assert_eq!(server.generation(ready).await, start + 2);
    assert_eq!(server.clear().await.0, StatusCode::NO_CONTENT);
    assert_eq!(server.generation(ready).await, start + 3);
    assert_eq!(server.clear().await.0, StatusCode::NO_CONTENT);
    assert_eq!(server.generation(ready).await, start + 3);
    let jobs: i64 = sqlx::query_scalar(
        "select count(*) from jobs where job_type = 'reconcile' and resource_id = $1",
    )
    .bind(ready)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(jobs, 1, "one job per resource, however many changes");
}
