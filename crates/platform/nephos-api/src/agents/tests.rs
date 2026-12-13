//! Agent endpoint tests through the real router and a real database.
//!
//! Each test starts its own database and returns early when no test PostgreSQL is reachable.

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::middleware::{Next, from_fn};
use axum::response::Response;
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::{AgentCa, CaError, ClientCertFingerprint, IssuedCertificate};
use crate::AppState;

struct FakeCa;

#[async_trait]
impl AgentCa for FakeCa {
    async fn sign(&self, _csr: &str, hostname: &str) -> Result<IssuedCertificate, CaError> {
        Ok(IssuedCertificate {
            certificate_pem: format!("CERT-FOR-{hostname}"),
            ca_certificate_pem: "CA".into(),
            fingerprint: format!("fp-{hostname}"),
        })
    }
}

/// Stands in for the TLS layer: a request with `x-test-fingerprint` has a "verified" certificate.
async fn fake_tls(mut request: Request, next: Next) -> Response {
    if let Some(fp) = request.headers().get("x-test-fingerprint") {
        let fp = ClientCertFingerprint(fp.to_str().unwrap_or_default().to_owned());
        request.extensions_mut().insert(fp);
    }
    next.run(request).await
}

struct Server {
    app: Router,
    pool: sqlx::PgPool,
    _db: TestDatabase,
}

impl Server {
    async fn start(with_ca: bool, agent_url: Option<&str>) -> Option<Self> {
        let db = TestDatabase::new().await.ok()?;
        let database = Database::connect(db.url()).await.ok()?;
        let pool = database.pool().clone();
        let mut state = AppState::new(database);
        state.public_url = Some("https://cloud.example.com".into());
        state.agent_url = agent_url
            .unwrap_or("https://cloud.example.com:8443")
            .to_string();
        if with_ca {
            state = state.with_agent_ca(Arc::new(FakeCa));
        }
        let app = crate::router(state).layer(from_fn(fake_tls));
        Some(Self { app, pool, _db: db })
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        fingerprint: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(fp) = fingerprint {
            builder = builder.header("x-test-fingerprint", fp);
        }
        let body = match body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&value).unwrap())
            }
            None => Body::empty(),
        };
        let response = self
            .app
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn add_host(&self, name: &str) -> Uuid {
        sqlx::query_scalar(
            "insert into hosts (name, pve_node, cpu_threads, memory_mib, config_version) \
             values ($1, $1, 8, 32768, 4) returning id",
        )
        .bind(name)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn add_token(&self, token: &str, expires_in_minutes: i32) {
        use sha2::{Digest as _, Sha256};
        sqlx::query(
            "insert into agent_enrolment_tokens (token_hash, expires_at) \
             values ($1, now() + make_interval(mins => $2))",
        )
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(expires_in_minutes)
        .execute(&self.pool)
        .await
        .unwrap();
    }
}

fn enrol_body(token: &str, host: &str) -> Value {
    json!({
        "protocol_version": {"major": 1, "minor": 0},
        "token": token,
        "hostname": host,
        "pve_node": host,
        "agent_version": "0.0.0",
        "certificate_signing_request_pem": "CSR"
    })
}

pub(super) fn report_body(host: Uuid, applied: u64, vrrp: Option<&str>) -> Value {
    let keepalived = vrrp.map_or(
        json!([]),
        |state| json!([{"instance": "VI_1", "state": state, "held_addresses": []}]),
    );
    json!({
        "protocol_version": {"major": 1, "minor": 0},
        "host_id": host.to_string(),
        "agent_version": "0.0.0",
        "applied_version": applied,
        "outcome": "applied",
        "refused_version": null,
        "messages": [],
        "keepalived": keepalived,
        "arp_probes": [],
        "gateways": []
    })
}

async fn add_version_reporter(server: &Server) -> Uuid {
    let host = server.add_host("node-1").await;
    sqlx::query("update hosts set agent_cert_fingerprint = 'fp-node-1' where id = $1")
        .bind(host)
        .execute(&server.pool)
        .await
        .unwrap();
    host
}

#[tokio::test]
async fn report_stores_the_agent_version() {
    let Some(server) = Server::start(true, None).await else {
        return;
    };
    let host = add_version_reporter(&server).await;
    let max_length_version = "é".repeat(64);
    for (version, expected) in [
        ("0.3.1", "0.3.1"),
        ("  0.3.2\n", "0.3.2"),
        (max_length_version.as_str(), max_length_version.as_str()),
    ] {
        let mut report = report_body(host, 4, None);
        report["agent_version"] = json!(version);
        let (status, body) = server
            .call(
                Method::POST,
                super::REPORT_PATH,
                Some("fp-node-1"),
                Some(report),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let stored: Option<String> =
            sqlx::query_scalar("select agent_version from hosts where id = $1")
                .bind(host)
                .fetch_one(&server.pool)
                .await
                .unwrap();
        assert_eq!(stored.as_deref(), Some(expected));
    }
}

#[tokio::test]
async fn report_refuses_an_agent_version_over_64_chars() {
    assert_report_version_rejected(
        &"v".repeat(65),
        "agent_version is longer than 64 characters",
    )
    .await;
}

#[tokio::test]
async fn report_refuses_an_agent_version_with_a_nul_character() {
    assert_report_version_rejected("0.3.\0.2", "agent_version contains a NUL character").await;
}

async fn assert_report_version_rejected(agent_version: &str, detail: &str) {
    let Some(server) = Server::start(true, None).await else {
        return;
    };
    let host = add_version_reporter(&server).await;
    sqlx::query(
        "update hosts set agent_version = '0.3.1', agent_seen_at = '2000-01-01 00:00:00+00'
         where id = $1",
    )
    .bind(host)
    .execute(&server.pool)
    .await
    .unwrap();
    let mut report = report_body(host, 4, Some("MASTER"));
    report["agent_version"] = json!(agent_version);
    let (status, body) = server
        .call(
            Method::POST,
            super::REPORT_PATH,
            Some("fp-node-1"),
            Some(report),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["detail"], detail);
    let stored: (Option<String>, i64, Option<String>, bool) = sqlx::query_as(
        "select agent_version, applied_version, vrrp_state,
                agent_seen_at = '2000-01-01 00:00:00+00'::timestamptz
         from hosts where id = $1",
    )
    .bind(host)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(stored, (Some("0.3.1".into()), 0, None, true));
}

#[tokio::test]
async fn enrolment_redeems_the_token_once_and_stores_the_fingerprint() {
    let Some(server) = Server::start(true, None).await else {
        return;
    };
    let host = server.add_host("node-1").await;
    server.add_token("good-token", 15).await;

    let (status, body) = server
        .call(
            Method::POST,
            super::ENROL_PATH,
            None,
            Some(enrol_body("good-token", "node-1")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["client_certificate_pem"], "CERT-FOR-node-1");
    assert_eq!(body["panel_url"], "https://cloud.example.com:8443");
    assert_eq!(body["host_id"], host.to_string());

    let fingerprint: Option<String> =
        sqlx::query_scalar("select agent_cert_fingerprint from hosts where id = $1")
            .bind(host)
            .fetch_one(&server.pool)
            .await
            .unwrap();
    assert_eq!(fingerprint.as_deref(), Some("fp-node-1"));

    // The same token cannot be replayed.
    let (status, _) = server
        .call(
            Method::POST,
            super::ENROL_PATH,
            None,
            Some(enrol_body("good-token", "node-1")),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn enrolment_refuses_expired_unknown_and_unregistered() {
    let Some(server) = Server::start(true, None).await else {
        return;
    };
    server.add_host("node-1").await;
    server.add_token("old", -1).await;
    server.add_token("ok", 15).await;

    let (status, _) = server
        .call(
            Method::POST,
            super::ENROL_PATH,
            None,
            Some(enrol_body("old", "node-1")),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = server
        .call(
            Method::POST,
            super::ENROL_PATH,
            None,
            Some(enrol_body("nope", "node-1")),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // An unregistered host does not burn the token.
    let (status, _) = server
        .call(
            Method::POST,
            super::ENROL_PATH,
            None,
            Some(enrol_body("ok", "node-9")),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = server
        .call(
            Method::POST,
            super::ENROL_PATH,
            None,
            Some(enrol_body("ok", "node-1")),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn enrolment_without_a_ca_is_unavailable_and_keeps_the_token() {
    let Some(server) = Server::start(false, None).await else {
        return;
    };
    server.add_host("node-1").await;
    server.add_token("t", 15).await;
    let (status, _) = server
        .call(
            Method::POST,
            super::ENROL_PATH,
            None,
            Some(enrol_body("t", "node-1")),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let used: i64 =
        sqlx::query_scalar("select count(*) from agent_enrolment_tokens where used_at is not null")
            .fetch_one(&server.pool)
            .await
            .unwrap();
    assert_eq!(used, 0);
}

#[tokio::test]
async fn config_and_report_need_a_verified_certificate() {
    let Some(server) = Server::start(true, None).await else {
        return;
    };
    let host = server.add_host("node-1").await;
    for fp in [None, Some("unknown")] {
        let (status, _) = server.call(Method::GET, super::CONFIG_PATH, fp, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = server
            .call(
                Method::POST,
                super::REPORT_PATH,
                fp,
                Some(report_body(host, 1, None)),
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}

#[tokio::test]
async fn pull_then_report_records_the_applied_version() {
    let Some(server) = Server::start(true, None).await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let host = server.add_host("node-1").await;
    server.add_token("t", 15).await;
    server
        .call(
            Method::POST,
            super::ENROL_PATH,
            None,
            Some(enrol_body("t", "node-1")),
        )
        .await;
    let fp = Some("fp-node-1");

    let (status, config) = server.call(Method::GET, super::CONFIG_PATH, fp, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(config["version"], 4);
    assert_eq!(config["host_id"], host.to_string());
    assert_eq!(config["nat_rules"], json!([]));

    let (status, _) = server
        .call(
            Method::POST,
            super::REPORT_PATH,
            fp,
            Some(report_body(host, 4, Some("MASTER"))),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (applied, vrrp, seen): (i64, Option<String>, bool) = sqlx::query_as(
        "select applied_version, vrrp_state, agent_seen_at is not null from hosts where id = $1",
    )
    .bind(host)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!((applied, vrrp.as_deref(), seen), (4, Some("MASTER"), true));

    // A live report with no instances clears the previous MASTER. Its
    // applied version is still clamped to the version issued by the panel.
    let (status, _) = server
        .call(
            Method::POST,
            super::REPORT_PATH,
            fp,
            Some(report_body(host, 99, None)),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let host_state: (i64, Option<String>) =
        sqlx::query_as("select applied_version, vrrp_state from hosts where id = $1")
            .bind(host)
            .fetch_one(&server.pool)
            .await
            .unwrap();
    assert_eq!(host_state, (4, None));

    // A report for another host is refused.
    let other = Uuid::now_v7();
    let (status, _) = server
        .call(
            Method::POST,
            super::REPORT_PATH,
            fp,
            Some(report_body(other, 1, None)),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn rejected_snapshot_preserves_master_until_vrrp_is_observed() {
    let Some(server) = Server::start(false, None).await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let host = server.add_host("example-node").await;
    sqlx::query("update hosts set agent_cert_fingerprint = 'fixture-fp' where id = $1")
        .bind(host)
        .execute(&server.pool)
        .await
        .unwrap();

    for (state, rejected, expected) in [
        (Some("MASTER"), false, Some("MASTER")),
        (None, true, Some("MASTER")),
        (Some("future-state"), true, Some("MASTER")),
        (Some("BACKUP"), true, Some("BACKUP")),
        (None, false, None),
    ] {
        let mut report = report_body(host, 3, state);
        if rejected {
            report["outcome"] = json!("rejected");
            report["refused_version"] = json!(4);
        }
        let (status, body) = server
            .call(
                Method::POST,
                super::REPORT_PATH,
                Some("fixture-fp"),
                Some(report),
            )
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let actual: Option<String> =
            sqlx::query_scalar("select vrrp_state from hosts where id = $1")
                .bind(host)
                .fetch_one(&server.pool)
                .await
                .unwrap();
        assert_eq!(actual.as_deref(), expected);
    }
}

#[tokio::test]
async fn enrol_uses_agent_url_override() {
    let Some(server) = Server::start(true, Some("https://agents.internal:9443")).await else {
        return;
    };
    server.add_host("node-1").await;
    server.add_token("good-token", 15).await;

    let (status, body) = server
        .call(
            Method::POST,
            super::ENROL_PATH,
            None,
            Some(enrol_body("good-token", "node-1")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["panel_url"], "https://agents.internal:9443");
}

#[tokio::test]
async fn enrolment_without_an_agent_url_is_unavailable() {
    let Some(server) = Server::start(true, Some("")).await else {
        return;
    };
    server.add_host("node-1").await;
    server.add_token("t", 15).await;
    let (status, _) = server
        .call(
            Method::POST,
            super::ENROL_PATH,
            None,
            Some(enrol_body("t", "node-1")),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn firewall_delivery_tracks_rules_and_placement_on_every_forwarder() {
    use nephos_store::vpc_firewall::{Action, Protocol, Rule, replace_both};

    let Some(server) = Server::start(false, None).await else {
        assert!(std::env::var_os("NEPHOS_TEST_ADMIN_URL").is_none());
        return;
    };
    let pool = &server.pool;
    let mut hosts = Vec::new();
    for node in ["node-1", "node-2", "node-3", "node-4"] {
        let host = server.add_host(node).await;
        sqlx::query("update hosts set agent_cert_fingerprint = $2 where id = $1")
            .bind(host)
            .bind(node)
            .execute(pool)
            .await
            .unwrap();
        hosts.push((node, host));
    }
    let pull = |node| {
        let server = &server;
        async move {
            let (status, body) = server
                .call(Method::GET, super::CONFIG_PATH, Some(node), None)
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body
        }
    };
    let apply = |node, host, version| {
        let mut report = report_body(host, version, None);
        report["protocol_version"]["minor"] = 1.into();
        let server = &server;
        async move {
            let (status, _) = server
                .call(Method::POST, super::REPORT_PATH, Some(node), Some(report))
                .await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        }
    };
    let (project, vpc): (Uuid, Uuid) = sqlx::query_as(
        "with p as (insert into projects (name) values ('test') returning id),
         r as (insert into resources (project_id, kind, name)
               select id, 'vpc', 'firewall-vpc' from p returning id, project_id),
         v as (insert into vpcs (id, vrf_vni, sdn_zone) select id, 5000, 'labz' from r)
         select project_id, id from r",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    for (node, host) in hosts[..3].iter().copied() {
        assert!(pull(node).await.get("vpc_firewalls").is_none());
        apply(node, host, 4).await;
        let empty = pull(node).await;
        assert_eq!(empty["protocol_version"], json!({"major":1,"minor":1}));
        assert_eq!(empty["version"], 5);
        assert_eq!(empty["vpc_firewalls"], json!([]));
    }
    sqlx::query(
        "with r as (
            insert into resources (project_id, kind, name)
            values ($1, 'subnet', 'second'), ($1, 'subnet', 'first') returning id, name
         )
         insert into subnets (id, vpc_id, cidr, vni, vnet_id)
         select id, $2, case name when 'first' then '172.16.4.0/24'::cidr
                                else '172.16.5.0/24'::cidr end,
                case name when 'first' then 5001 else 5002 end, name from r",
    )
    .bind(project)
    .bind(vpc)
    .execute(pool)
    .await
    .unwrap();
    let defaults = pull("node-1").await;
    assert_eq!(
        defaults["vpc_firewalls"],
        json!([{
            "vpc_id": vpc,
            "subnets": ["172.16.4.0", "172.16.5.0"],
            "interfaces": ["first", "second", "vrf_labz"],
            "inbound": [],
            "outbound": []
        }])
    );

    let accept = Rule {
        action: Action::Accept,
        protocol: Protocol::Tcp,
        peer_cidr: Some("198.51.100.1/32".parse().unwrap()),
        port_range: Some((22, 22)),
        comment: Some("panel only".into()),
    };
    let drop = Rule {
        action: Action::Drop,
        protocol: Protocol::Icmp,
        peer_cidr: None,
        port_range: None,
        comment: None,
    };
    let reject = Rule {
        action: Action::Reject,
        protocol: Protocol::Udp,
        peer_cidr: Some("192.0.2.0/24".parse().unwrap()),
        port_range: Some((53, 54)),
        comment: None,
    };
    let inbound = [accept, drop];
    let outbound = [reject];
    let replace = |inbound, outbound| async move {
        let mut tx = pool.begin().await.unwrap();
        replace_both(&mut tx, vpc, inbound, outbound).await.unwrap();
        tx.commit().await.unwrap();
    };
    replace(&inbound, &outbound).await;
    let initial = pull("node-1").await;
    let initial_version = initial["version"].as_u64().unwrap();
    assert_eq!(initial_version, defaults["version"].as_u64().unwrap() + 1);
    assert_eq!(
        initial["vpc_firewalls"][0]["inbound"],
        json!([
            {"action": "accept", "protocol": "tcp", "peer_cidr":"198.51.100.1/32", "port_range":[22,22]},
            {"action": "drop", "protocol": "icmp", "peer_cidr":null, "port_range":null}
        ])
    );
    assert_eq!(
        initial["vpc_firewalls"][0]["outbound"],
        json!([{"action": "reject", "protocol": "udp", "peer_cidr":"192.0.2.0/24", "port_range":[53,54]}])
    );
    for (node, host) in hosts[..3].iter().copied() {
        let config = pull(node).await;
        assert_eq!(config["vpc_firewalls"], initial["vpc_firewalls"]);
        assert_eq!(config["version"], initial_version);
        apply(node, host, initial_version).await;
    }
    assert!(pull("node-4").await.get("vpc_firewalls").is_none());

    replace(&inbound, &outbound).await;
    let mut edited = inbound.clone();
    edited[0].comment = Some("edited metadata".into());
    replace(&edited, &outbound).await;
    assert_eq!(pull("node-1").await, initial);

    replace(&edited[1..], &outbound).await;
    for (node, host) in hosts[..3].iter().copied() {
        let config = pull(node).await;
        assert_eq!(config["version"], initial_version + 1);
        assert_eq!(
            config["vpc_firewalls"][0]["inbound"],
            json!([initial["vpc_firewalls"][0]["inbound"][1]])
        );
        let applied: i64 = sqlx::query_scalar("select applied_version from hosts where id = $1")
            .bind(host)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(u64::try_from(applied).unwrap(), initial_version);
    }

    sqlx::query("delete from subnets where vpc_id = $1")
        .bind(vpc)
        .execute(pool)
        .await
        .unwrap();
    for (node, _) in &hosts[..3] {
        let config = pull(node).await;
        assert!(config["version"].as_u64().unwrap() > initial_version + 1);
        assert_eq!(config["vpc_firewalls"], json!([]));
    }
}
