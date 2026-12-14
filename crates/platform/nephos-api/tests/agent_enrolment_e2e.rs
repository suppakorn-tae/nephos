//! Verifies enrolment, mutual-TLS config pull, and report persistence on loopback.

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use nephos_api::AppState;
use nephos_api::agents::{
    self, CONFIG_PATH, ENROL_PATH, REPORT_PATH, RcgenCa, mtls::serve_agent_tls,
};
use nephos_core::ResourceId;
use nephos_proto::{
    AgentReport, ApplyOutcome, DesiredHostConfig, EnrolmentRequest, EnrolmentResponse,
    PROTOCOL_VERSION, ProtocolVersion,
};
use nephos_store::{Database, TestDatabase};
use sha2::{Digest as _, Sha256};
use tokio::{net::TcpListener, sync::oneshot};
use tower::ServiceExt as _;
use uuid::Uuid;

const HOSTNAME: &str = "node-1";
const TOKEN: &str = "test-enrolment-token";
const PANEL_URL: &str = "https://panel.example.com:8443";

#[tokio::test]
async fn token_enrol_pull_report() {
    // AppState reads its agent URL from the environment. Set it only in a
    // child of this dedicated test binary to avoid mutating process state.
    if std::env::var("NEPHOS_AGENT_URL").as_deref() != Ok(PANEL_URL) {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "token_enrol_pull_report", "--nocapture"])
            .env("NEPHOS_AGENT_URL", PANEL_URL)
            .status()
            .unwrap();
        assert!(status.success(), "enrolment scenario exited with {status}");
        return;
    }

    let test_db = match TestDatabase::new().await {
        Ok(db) => db,
        Err(error) => {
            eprintln!("skipping agent enrolment scenario without PostgreSQL: {error}");
            return;
        }
    };
    let database = Database::connect(test_db.url()).await.unwrap();
    let pool = database.pool().clone();
    let host_id: Uuid = sqlx::query_scalar(
        "insert into hosts (name, pve_node, cpu_threads, memory_mib, config_version)
         values ($1, $1, 8, 8192, 4) returning id",
    )
    .bind(HOSTNAME)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into agent_enrolment_tokens (token_hash, expires_at)
         values ($1, now() + interval '15 minutes')",
    )
    .bind(Sha256::digest(TOKEN).to_vec())
    .execute(&pool)
    .await
    .unwrap();

    // Use the same ring provider as the listener's existing mTLS tests.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    rustls::crypto::CryptoProvider::install_default(provider).unwrap();
    let ca = Arc::new(RcgenCa::generate().unwrap());
    let state = AppState::new(database).with_agent_ca(ca.clone());
    let app = agents::router(state.clone()).with_state(state);
    let key = rcgen::KeyPair::generate().unwrap();
    let csr = rcgen::CertificateParams::new(vec![HOSTNAME.to_owned()])
        .unwrap()
        .serialize_request(&key)
        .unwrap();
    let enrolment = EnrolmentRequest {
        protocol_version: PROTOCOL_VERSION,
        token: TOKEN.to_owned(),
        hostname: HOSTNAME.to_owned(),
        pve_node: HOSTNAME.to_owned(),
        agent_version: env!("CARGO_PKG_VERSION").to_owned(),
        certificate_signing_request_pem: csr.pem().unwrap(),
    };
    let response = app
        .clone()
        .oneshot(
            Request::post(ENROL_PATH)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&enrolment).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    let identity: EnrolmentResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(identity.host_id, Some(ResourceId::from_uuid(host_id)));
    assert_eq!(identity.panel_url, PANEL_URL);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap();
    let mut panel = reqwest::Url::parse(&identity.panel_url).unwrap();
    panel.set_host(Some("localhost")).unwrap();
    panel.set_port(Some(local.port())).unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(serve_agent_tls(listener, app, ca, "localhost", async {
        let _ = shutdown_rx.await;
    }));

    let client_builder = || {
        reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .resolve("localhost", local)
            // reqwest 0.12's equivalent of trusting only the enrolled CA.
            .tls_built_in_root_certs(false)
            .add_root_certificate(
                reqwest::Certificate::from_pem(identity.ca_certificate_pem.as_bytes()).unwrap(),
            )
            .timeout(Duration::from_secs(10))
    };
    let pem = format!(
        "{}\n{}",
        identity.client_certificate_pem,
        key.serialize_pem()
    );
    let client = client_builder()
        .identity(reqwest::Identity::from_pem(pem.as_bytes()).unwrap())
        .build()
        .unwrap();
    let config_url = panel.join(CONFIG_PATH).unwrap();
    let response = client.get(config_url.clone()).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let config: DesiredHostConfig = response.json().await.unwrap();
    assert_eq!(config.host_id.as_uuid(), host_id);
    assert_eq!(config.version, 4);
    assert_eq!(config.protocol_version, ProtocolVersion::new(1, 0));
    assert!(config.vpc_firewalls.is_none());

    // Enrolment and pull also record a heartbeat. Clear it to prove that the
    // report independently writes one.
    sqlx::query("update hosts set agent_seen_at = null where id = $1")
        .bind(host_id)
        .execute(&pool)
        .await
        .unwrap();
    let report = AgentReport {
        protocol_version: PROTOCOL_VERSION,
        host_id: config.host_id,
        agent_version: env!("CARGO_PKG_VERSION").to_owned(),
        applied_version: config.version,
        outcome: ApplyOutcome::Applied,
        refused_version: None,
        messages: Vec::new(),
        keepalived: Vec::new(),
        arp_probes: Vec::new(),
        applied_addon_snippets: Vec::new(),
        gateways: Vec::new(),
    };
    let response = client
        .post(panel.join(REPORT_PATH).unwrap())
        .json(&report)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (applied, seen): (i64, bool) = sqlx::query_as(
        "select applied_version, agent_seen_at is not null from hosts where id = $1",
    )
    .bind(host_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(u64::try_from(applied).unwrap(), config.version);
    assert!(seen, "report must record a heartbeat");

    let error = client_builder()
        .build()
        .unwrap()
        .get(config_url)
        .send()
        .await
        .expect_err("a client without an identity must fail before HTTP");
    assert!(
        !error.is_timeout(),
        "expected immediate TLS rejection: {error}"
    );

    shutdown_tx.send(()).unwrap();
    server.await.unwrap().unwrap();
}
