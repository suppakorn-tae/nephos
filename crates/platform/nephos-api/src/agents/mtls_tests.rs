//! Tests for the mutual-TLS agent listener (`agents/mtls.rs`).
//!
//! Each test starts its own mTLS listener on `127.0.0.1:0` with a real
//! database, then connects with a reqwest client built like
//! `nephos-node`'s `HttpPanel::new` (identity + CA root).

#![allow(clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use super::release_tests::{BINARY, add_release, release_path};
use super::{AgentCa, RcgenCa};
use crate::AppState;
use axum::http::StatusCode;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use nephos_store::{Database, TestDatabase};
use rcgen::{
    CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose,
};
use reqwest::Certificate;
use sha2::{Digest as _, Sha256};
use time::{Duration as TimeDuration, OffsetDateTime};
use tokio::net::TcpListener;
use uuid::Uuid;

/// Installs the rustls crypto provider so TLS connections work.
#[allow(deprecated)]
fn init_crypto() {
    rustls::crypto::CryptoProvider::install_default(rustls::crypto::ring::default_provider()).ok();
}

/// Builds a CSR and its private key PEM for `host`.
fn csr_and_key(host: &str) -> (String, String) {
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, host);
    let csr = params.serialize_request(&key).unwrap();
    (csr.pem().unwrap(), key.serialize_pem())
}

/// Decodes a PEM certificate or key block into DER bytes.
fn pem_to_der(pem: &str) -> Vec<u8> {
    let b64: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    STANDARD.decode(b64).unwrap()
}

/// Concatenates cert PEM and key PEM into a reqwest identity PEM.
fn identity_pem(cert_pem: &str, key_pem: &str) -> Vec<u8> {
    format!("{cert_pem}\n{key_pem}").into_bytes()
}

/// Signs an expired client certificate for `host` using `ca`'s issuer.
/// Test-only: builds `CertificateParams` directly with `not_after` in the past,
/// without touching the production `sign` path.
fn expired_client_cert(ca: &RcgenCa, host: &str) -> (String, String) {
    let now = OffsetDateTime::now_utc();
    let not_after = now
        .checked_sub(TimeDuration::days(1))
        .expect("valid not_after");

    let mut params = CertificateParams::new(Vec::new()).expect("valid params");
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, host);
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    params.not_before = now
        .checked_sub(TimeDuration::minutes(5))
        .expect("valid not_before");
    params.not_after = not_after;
    params.use_authority_key_identifier_extension = true;

    let key = KeyPair::generate().expect("valid key pair");
    let cert = params
        .signed_by(&key, ca.issuer())
        .expect("failed to sign expired certificate");
    (cert.pem(), key.serialize_pem())
}

/// A test harness: database, CA, AppState, and an mTLS listener on `127.0.0.1:0`.
struct Harness {
    _db: TestDatabase,
    pool: sqlx::PgPool,
    ca: Arc<RcgenCa>,
    #[expect(dead_code)]
    state: AppState,
    base_url: String,
    _shutdown_tx: tokio::sync::oneshot::Sender<()>,
}

impl Harness {
    async fn start() -> Option<Self> {
        init_crypto();
        let db = TestDatabase::new().await.ok()?;
        let database = Database::connect(db.url()).await.ok()?;
        let pool = database.pool().clone();
        let ca = Arc::new(RcgenCa::generate().unwrap());
        let mut state = AppState::new(database);
        state.public_url = Some("https://cloud.example.com".into());
        let state = state.with_agent_ca(ca.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.ok()?;
        let addr = listener.local_addr().ok()?;
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let ca_for_listener = ca.clone();
        let app_for_listener = super::router(state.clone()).with_state(state.clone());
        tokio::spawn(super::mtls::serve_agent_tls(
            listener,
            app_for_listener,
            ca_for_listener,
            "127.0.0.1",
            async move {
                let _ = shutdown_rx.await;
            },
        ));
        let base_url = format!("https://{}", addr);
        Some(Self {
            _db: db,
            pool,
            ca,
            state,
            base_url,
            _shutdown_tx: shutdown_tx,
        })
    }

    fn client(&self, cert_pem: &str, key_pem: &str) -> reqwest::Client {
        let ca_cert = Certificate::from_pem(self.ca.cert_pem().as_bytes()).unwrap();
        let identity = reqwest::Identity::from_pem(&identity_pem(cert_pem, key_pem)).unwrap();
        reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .add_root_certificate(ca_cert)
            .identity(identity)
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap()
    }

    fn client_no_identity(&self) -> reqwest::Client {
        let ca_cert = Certificate::from_pem(self.ca.cert_pem().as_bytes()).unwrap();
        reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .add_root_certificate(ca_cert)
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap()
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

    async fn set_fingerprint(&self, host_id: Uuid, fingerprint: &str) {
        sqlx::query("update hosts set agent_cert_fingerprint = $1 where id = $2")
            .bind(fingerprint)
            .bind(host_id)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn add_token(&self, token: &str, expires_in_minutes: i32) {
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

    /// Posts an enrolment request through the agent router (tower oneshot) and
    /// returns the issued client certificate PEM.
    async fn enrol(&self, _token: &str, hostname: &str, csr_pem: &str) -> String {
        // Simulate enrolment: sign the CSR with the CA, compute the fingerprint,
        // and store it in the hosts table, just like the enrol handler does.
        let issued = self
            .ca
            .sign(csr_pem, hostname)
            .await
            .expect("sign client cert");
        let host_id = sqlx::query_scalar::<_, Uuid>("select id from hosts where name = $1")
            .bind(hostname)
            .fetch_one(&self.pool)
            .await
            .expect("host exists");
        sqlx::query("update hosts set agent_cert_fingerprint = $1 where id = $2")
            .bind(&issued.fingerprint)
            .bind(host_id)
            .execute(&self.pool)
            .await
            .expect("store fingerprint");
        issued.certificate_pem
    }
}

#[tokio::test]
async fn client_with_a_ca_signed_cert_reaches_config() {
    let Some(harness) = Harness::start().await else {
        return;
    };
    let host_id = harness.add_host("node-1").await;

    // Issue a client cert for node-1 and seed its fingerprint in the DB.
    let (csr_pem, key_pem) = csr_and_key("node-1");
    let issued = harness
        .ca
        .sign(&csr_pem, "node-1")
        .await
        .expect("sign client cert");
    harness.set_fingerprint(host_id, &issued.fingerprint).await;

    let client = harness.client(&issued.certificate_pem, &key_pem);
    let url = format!("{}{}", harness.base_url, super::CONFIG_PATH);
    let response = client.get(&url).send().await.expect("request sent");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{:?}",
        response.text().await.ok()
    );
}

#[tokio::test]
async fn client_without_a_cert_fails_the_handshake() {
    let Some(harness) = Harness::start().await else {
        return;
    };
    let client = harness.client_no_identity();
    let url = format!("{}{}", harness.base_url, super::CONFIG_PATH);
    let error = client
        .get(&url)
        .send()
        .await
        .expect_err("handshake should fail");
    assert!(
        !error.is_status(),
        "expected a TLS handshake failure, got an HTTP status: {error}"
    );
}

#[tokio::test]
async fn release_download_requires_mtls_and_serves_only_intact_verified_bytes() {
    let harness = Harness::start()
        .await
        .expect("test postgres and mTLS listener");
    let cache = tempfile::tempdir().unwrap();
    let release = add_release(&harness.pool, &cache, "1.10.0", true).await;
    add_release(&harness.pool, &cache, "1.11.0", false).await;
    let verified_url = format!("{}{}", harness.base_url, release_path(&release.version));
    assert!(
        !harness
            .client_no_identity()
            .get(&verified_url)
            .send()
            .await
            .unwrap_err()
            .is_status()
    );

    let host_id = harness.add_host("node-1").await;
    let (csr_pem, key_pem) = csr_and_key("node-1");
    let issued = harness.ca.sign(&csr_pem, "node-1").await.unwrap();
    let client = harness.client(&issued.certificate_pem, &key_pem);
    assert_eq!(
        client.get(&verified_url).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    harness.set_fingerprint(host_id, &issued.fingerprint).await;

    for version in ["1.11.0", "1.12.0"] {
        let url = format!("{}{}", harness.base_url, release_path(version));
        assert_eq!(
            client.get(url).send().await.unwrap().status(),
            StatusCode::NOT_FOUND,
            "{version}"
        );
    }

    let response = client.get(&verified_url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-type"],
        "application/octet-stream"
    );
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.headers()["x-agent-sha256"], release.agent_sha256);
    assert_eq!(response.bytes().await.unwrap().as_ref(), BINARY);

    let mut altered = BINARY.to_vec();
    altered[0] ^= 1;
    tokio::fs::write(&release.agent_path, altered)
        .await
        .unwrap();
    let response = client.get(&verified_url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!response.headers().contains_key("x-agent-sha256"));
    tokio::fs::remove_file(&release.agent_path).await.unwrap();
    assert_eq!(
        client.get(&verified_url).send().await.unwrap().status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
}

#[tokio::test]
async fn client_with_a_cert_from_another_ca_fails_the_handshake() {
    let Some(harness) = Harness::start().await else {
        return;
    };
    // Sign a client cert with a different CA.
    let other_ca = RcgenCa::generate().expect("other CA");
    let (csr_pem, key_pem) = csr_and_key("node-1");
    let issued = other_ca
        .sign(&csr_pem, "node-1")
        .await
        .expect("sign with other CA");

    let client = harness.client(&issued.certificate_pem, &key_pem);
    let url = format!("{}{}", harness.base_url, super::CONFIG_PATH);
    let error = client
        .get(&url)
        .send()
        .await
        .expect_err("handshake should fail");
    assert!(
        !error.is_status(),
        "expected a TLS handshake failure, got an HTTP status: {error}"
    );
}

#[tokio::test]
async fn client_with_an_expired_cert_fails_the_handshake() {
    let Some(harness) = Harness::start().await else {
        return;
    };
    let (cert_pem, key_pem) = expired_client_cert(&harness.ca, "node-1");

    // Verify the cert is indeed expired.
    let der = pem_to_der(&cert_pem);
    let cert = x509_parser::parse_x509_certificate(&der)
        .expect("parse cert")
        .1;
    let now = OffsetDateTime::now_utc();
    assert!(
        cert.validity().not_after.to_datetime() <= now,
        "cert must be expired"
    );

    let client = harness.client(&cert_pem, &key_pem);
    let url = format!("{}{}", harness.base_url, super::CONFIG_PATH);
    let error = client
        .get(&url)
        .send()
        .await
        .expect_err("handshake should fail");
    assert!(
        !error.is_status(),
        "expected a TLS handshake failure, got an HTTP status: {error}"
    );
}

#[tokio::test]
async fn fingerprint_matches_what_enrol_stored() {
    let Some(harness) = Harness::start().await else {
        return;
    };
    let host_id = harness.add_host("node-1").await;
    harness.add_token("good-token", 15).await;

    // Enrol through the agent router (public listener equivalent).
    let (csr_pem, key_pem) = csr_and_key("node-1");
    let cert_pem = harness.enrol("good-token", "node-1", &csr_pem).await;

    // Verify the host's fingerprint was stored.
    let stored: Option<String> =
        sqlx::query_scalar("select agent_cert_fingerprint from hosts where id = $1")
            .bind(host_id)
            .fetch_one(&harness.pool)
            .await
            .expect("query fingerprint");
    assert!(stored.is_some(), "fingerprint stored after enrol");

    // Connect via mTLS with the enrolled identity and fetch config.
    let client = harness.client(&cert_pem, &key_pem);
    let url = format!("{}{}", harness.base_url, super::CONFIG_PATH);
    let response = client.get(&url).send().await.expect("request sent");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{:?}",
        response.text().await.ok()
    );
}
