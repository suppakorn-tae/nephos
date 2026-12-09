//! Loads the panel CA from the database, creating it on first start (AD-03).
//!
//! The CA private key lives encrypted in the `secrets` table; the `agent_ca`
//! row points at it. Two processes starting at once race on the single-row
//! `agent_ca` table: the winner inserts its row, the loser deletes the secret
//! it just stored and reads the winner's row — so there is never an orphan
//! secret and never more than one CA. The key PEM is never logged.

use sqlx::PgPool;
use uuid::Uuid;

use nephos_store::secrets::{SecretId, SecretStore};

use super::{CaError, RcgenCa};

/// The `secrets.purpose` under which the CA private key is stored.
const CA_KEY_PURPOSE: &str = "agent_ca_key";

/// Reads `agent_ca` (decrypting the key with `secrets`), or generates one
/// with [`RcgenCa::generate`], stores the key via
/// [`SecretStore::put`] with purpose `"agent_ca_key"`, inserts the cert in
/// `agent_ca`, and returns it.
///
/// Race-safe: inserts with `ON CONFLICT (id) DO NOTHING`. If 0 rows were
/// inserted, another process won: the secret just stored is deleted and the
/// winner's row is read. The key PEM is never logged.
pub async fn load_or_create(pool: &PgPool, secrets: &SecretStore) -> Result<RcgenCa, CaError> {
    // Try to read an existing CA first.
    if let Some((cert_pem, key_secret_id)) = sqlx::query_as::<_, (String, Uuid)>(
        "SELECT cert_pem, key_secret_id FROM agent_ca WHERE id = 1",
    )
    .fetch_optional(pool)
    .await
    .map_err(|e| CaError(e.to_string()))?
    {
        let plaintext = secrets
            .get(pool, SecretId::from_uuid(key_secret_id))
            .await
            .map_err(|e| CaError(e.to_string()))?;
        let key_pem =
            String::from_utf8(plaintext.expose().to_vec()).map_err(|e| CaError(e.to_string()))?;
        return RcgenCa::from_pem(&cert_pem, &key_pem);
    }

    // No CA yet: generate one, store its key encrypted, insert the cert row.
    let ca = RcgenCa::generate().map_err(|e| CaError(e.0))?;
    let key_pem = ca.key_pem();
    let secret_id = secrets
        .put(pool, CA_KEY_PURPOSE, key_pem.as_bytes())
        .await
        .map_err(|e| CaError(e.to_string()))?;

    // Insert the cert row. If another process won the race, 0 rows are
    // inserted: delete the secret we just stored and read the winner's row.
    let result = sqlx::query(
        "INSERT INTO agent_ca (id, cert_pem, key_secret_id) \
         VALUES (1, $1, $2) \
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(ca.cert_pem())
    .bind(secret_id.as_uuid())
    .execute(pool)
    .await
    .map_err(|e| CaError(e.to_string()))?;

    if result.rows_affected() == 1 {
        return Ok(ca);
    }

    // Lost the race: clean up our secret and read the winner.
    let _ = secrets.delete(pool, secret_id).await;
    let (cert_pem, key_secret_id) = sqlx::query_as::<_, (String, Uuid)>(
        "SELECT cert_pem, key_secret_id FROM agent_ca WHERE id = 1",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| CaError(e.to_string()))?;
    let plaintext = secrets
        .get(pool, SecretId::from_uuid(key_secret_id))
        .await
        .map_err(|e| CaError(e.to_string()))?;
    let key_pem =
        String::from_utf8(plaintext.expose().to_vec()).map_err(|e| CaError(e.to_string()))?;
    RcgenCa::from_pem(&cert_pem, &key_pem)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::extract::Request;
    use axum::http::{Method, StatusCode};
    use axum::middleware::{Next, from_fn};
    use axum::response::Response;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use nephos_store::secrets::SecretStore;
    use nephos_store::{Database, TestDatabase};
    use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair};
    use serde_json::{Value, json};
    use sha2::{Digest as _, Sha256};
    use tower::ServiceExt as _;
    use x509_parser::{certificate::X509Certificate, parse_x509_certificate};

    use super::super::{ClientCertFingerprint, ENROL_PATH};
    use super::{CA_KEY_PURPOSE, load_or_create};
    use crate::AppState;

    /// A store with key `k1` active (32 random bytes).
    fn test_store() -> SecretStore {
        let key = [0xABu8; 32];
        let json = format!(
            r#"{{"version": 1, "active_key_id": "k1", "keys": {{"k1": "{}"}}}}"#,
            STANDARD.encode(key)
        );
        SecretStore::from_json(json.as_bytes()).expect("test key file")
    }

    /// A fresh, migrated database; `None` when no test Postgres is reachable.
    async fn fresh() -> Option<(TestDatabase, Database)> {
        let test = TestDatabase::new().await.ok()?;
        let db = Database::connect(test.url()).await.ok()?;
        Some((test, db))
    }

    /// Reads the raw `(purpose, ciphertext)` of the `agent_ca_key` secret row.
    async fn ca_secret_row(pool: &sqlx::PgPool) -> Option<(String, Vec<u8>)> {
        sqlx::query_as("SELECT purpose, ciphertext FROM secrets WHERE purpose = $1")
            .bind(CA_KEY_PURPOSE)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
    }

    /// Builds a CSR with CN `node-1` and bogus SANs (the issued cert must
    /// ignore them and be bound to `hostname` only).
    fn test_csr() -> String {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, "evil");
        params.subject_alt_names = vec![
            rcgen::SanType::DnsName("evil.example.com".try_into().unwrap()),
            rcgen::SanType::IpAddress("10.0.0.1".parse().unwrap()),
        ];
        let csr = params.serialize_request(&key).unwrap();
        csr.pem().unwrap()
    }

    /// Decodes a PEM certificate to DER bytes.
    fn pem_to_der(pem: &str) -> Vec<u8> {
        let b64: String = pem
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .collect();
        STANDARD.decode(b64.as_bytes()).unwrap()
    }

    /// Parses a PEM certificate.
    fn parse_cert<'a>(der: &'a [u8]) -> X509Certificate<'a> {
        let (_, cert) = parse_x509_certificate(der).unwrap();
        cert
    }

    /// Stands in for the TLS layer: a request with `x-test-fingerprint` has a
    /// "verified" certificate.
    async fn fake_tls(mut request: Request, next: Next) -> Response {
        if let Some(fp) = request.headers().get("x-test-fingerprint") {
            let fp = ClientCertFingerprint(fp.to_str().unwrap_or_default().to_owned());
            request.extensions_mut().insert(fp);
        }
        next.run(request).await
    }

    #[tokio::test]
    async fn first_call_creates_and_second_call_loads_the_same_ca() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let secrets = test_store();

        let ca1 = load_or_create(pool, &secrets)
            .await
            .expect("first load_or_create");
        let ca2 = load_or_create(pool, &secrets)
            .await
            .expect("second load_or_create");

        assert_eq!(ca1.cert_pem(), ca2.cert_pem(), "same CA cert on reload");
    }

    #[tokio::test]
    async fn key_is_stored_encrypted() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let secrets = test_store();

        let _ca = load_or_create(pool, &secrets)
            .await
            .expect("load_or_create");

        let (purpose, ciphertext) = ca_secret_row(pool)
            .await
            .expect("agent_ca_key secret row exists");
        assert_eq!(purpose, CA_KEY_PURPOSE);

        let ciphertext_str = String::from_utf8_lossy(&ciphertext);
        assert!(
            !ciphertext_str.contains("BEGIN PRIVATE KEY"),
            "ciphertext must not contain the plaintext key PEM: {ciphertext_str}"
        );
    }

    #[tokio::test]
    async fn concurrent_first_calls_end_with_one_ca_and_no_orphan_secret() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let secrets = test_store();

        let (ca1, ca2) = tokio::join!(
            load_or_create(pool, &secrets),
            load_or_create(pool, &secrets)
        );
        let ca1 = ca1.expect("first concurrent load_or_create");
        let ca2 = ca2.expect("second concurrent load_or_create");

        assert_eq!(
            ca1.cert_pem(),
            ca2.cert_pem(),
            "both callers see the same CA"
        );

        // Exactly one `agent_ca_key` secret, no orphan.
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM secrets WHERE purpose = $1")
            .bind(CA_KEY_PURPOSE)
            .fetch_one(pool)
            .await
            .expect("count secrets");
        assert_eq!(count, 1, "exactly one agent_ca_key secret, no orphan");
    }

    #[tokio::test]
    async fn enrol_signs_with_the_stored_ca() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let secrets = test_store();

        let ca = load_or_create(pool, &secrets)
            .await
            .expect("load_or_create");
        let expected_cert_pem = ca.cert_pem();

        sqlx::query(
            "insert into hosts (name, pve_node, cpu_threads, memory_mib, config_version) \
             values ($1, $1, 8, 32768, 4)",
        )
        .bind("node-1")
        .execute(pool)
        .await
        .expect("insert host");

        sqlx::query(
            "insert into agent_enrolment_tokens (token_hash, expires_at) \
             values ($1, now() + make_interval(mins => $2))",
        )
        .bind(Sha256::digest("good-token".as_bytes()).to_vec())
        .bind(15)
        .execute(pool)
        .await
        .expect("insert token");

        let mut state = AppState::new(db);
        state.public_url = Some("https://cloud.example.com".into());
        state.agent_url = "https://cloud.example.com:8443".to_string();
        state = state.with_agent_ca(Arc::new(ca));
        let app = crate::router(state).layer(from_fn(fake_tls));

        let csr_pem = test_csr();
        let body = json!({
            "protocol_version": {"major": 1, "minor": 0},
            "token": "good-token",
            "hostname": "node-1",
            "pve_node": "node-1",
            "agent_version": "0.0.0",
            "certificate_signing_request_pem": csr_pem,
        });

        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(ENROL_PATH)
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK, "enrolment succeeds");
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let issued: Value = serde_json::from_slice(&bytes).unwrap();
        let issued_cert_pem: String = issued["client_certificate_pem"]
            .as_str()
            .unwrap()
            .to_owned();
        let ca_cert_pem: String = issued["ca_certificate_pem"].as_str().unwrap().to_owned();
        assert_eq!(
            ca_cert_pem, expected_cert_pem,
            "returned CA cert matches stored cert"
        );

        // The issued cert chains to the stored CA.
        let issued_der = pem_to_der(&issued_cert_pem);
        let issued_cert = parse_cert(&issued_der);
        let ca_der = pem_to_der(&expected_cert_pem);
        let ca_cert = parse_cert(&ca_der);
        assert!(
            issued_cert
                .verify_signature(Some(ca_cert.public_key()))
                .is_ok(),
            "issued cert chains to the stored CA"
        );
    }
}
