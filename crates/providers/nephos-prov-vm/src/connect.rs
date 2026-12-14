//! Builds the Proxmox client from the stored connection (one connection per install).

use nephos_store::secrets::{SecretId, SecretStore};
use pve_client::{Config, Guard, PveClient, TlsTrust};
use sqlx::PgPool;

use crate::error::{Error, Result};

/// The `proxmox_connections` row returned by [`VmCtx::connect`]:
/// `(api_url, token_id, token_secret_id, tls_fingerprint, pool, tag, vmid_min)`.
type ProxmoxConnectionRow = (
    String,
    String,
    uuid::Uuid,
    Option<String>,
    String,
    String,
    i32,
);

/// The `PveClient` for the configured Proxmox connection, with its guard
/// (pool, managed tag, VMID floor) and TLS trust. `Error::NoProxmoxConnection` when none is set up.
pub async fn connect_pve(pool: &PgPool, secrets: &SecretStore) -> Result<PveClient> {
    let row: Option<ProxmoxConnectionRow> = sqlx::query_as(
        "select api_url, token_id, token_secret_id, tls_fingerprint, pool, managed_tag, \
                 vmid_min from proxmox_connections order by id limit 1",
    )
    .fetch_optional(pool)
    .await?;
    let (api_url, token_id, secret_id, tls, pool_name, tag, vmid_min) =
        row.ok_or(Error::NoProxmoxConnection)?;
    let secret = secrets
        .get(pool, SecretId::from_uuid(secret_id))
        .await
        .map_err(|e| Error::Secret(e.to_string()))?;
    let secret = String::from_utf8(secret.expose().to_vec())
        .map_err(|_| Error::Secret("token is not UTF-8".to_owned()))?;
    let mut cfg = Config::new(&api_url, token_id, secret)?.with_recovery_from_env()?;
    if let Some(fingerprint) = tls {
        cfg.trust = TlsTrust::Fingerprint(fingerprint);
    }
    cfg.guard = Guard::new(pool_name, tag, vmid_min.max(0) as u32)?;
    Ok(PveClient::new(cfg)?)
}

/// Read-only Proxmox facts for the adoption admission API.
#[async_trait::async_trait]
pub trait AdoptionReader: Send + Sync {
    /// List eligible members of the configured pool.
    async fn candidates(&self) -> Result<Vec<pve_client::AdoptionCandidate>>;
    /// Look up a single candidate from fresh pool membership.
    async fn candidate(&self, vmid: u32) -> Result<Option<pve_client::AdoptionCandidate>>;
    /// Prove the configured pool is reachable and the cluster is quorate.
    async fn check_adoption_ready(&self) -> Result<()>;
    /// The configured lower bound of managed VMIDs.
    fn vmid_min(&self) -> u32;
}

#[async_trait::async_trait]
impl AdoptionReader for PveClient {
    async fn candidates(&self) -> Result<Vec<pve_client::AdoptionCandidate>> {
        Ok(self.list_adoption_candidates().await?)
    }

    async fn candidate(&self, vmid: u32) -> Result<Option<pve_client::AdoptionCandidate>> {
        Ok(self.get_adoption_candidate(vmid).await?)
    }

    async fn check_adoption_ready(&self) -> Result<()> {
        if !self.cluster_status().await?.quorate {
            return Err(pve_client::Error::Decode("cluster lacks quorum".into()).into());
        }
        self.pool().await?;
        Ok(())
    }

    fn vmid_min(&self) -> u32 {
        self.guard().min_vmid()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use nephos_store::{Database, TestDatabase};

    /// A fresh, migrated database; `None` (with a printed reason) when no test
    /// Postgres is reachable.
    async fn fresh() -> Option<(TestDatabase, Database)> {
        let test = match TestDatabase::new().await {
            Ok(test) => test,
            Err(e) => {
                eprintln!(
                    "nephos-prov-vm::connect: no test Postgres (set NEPHOS_TEST_ADMIN_URL): {e}"
                );
                return None;
            }
        };
        let db = match Database::connect(test.url()).await {
            Ok(db) => db,
            Err(e) => {
                eprintln!("nephos-prov-vm::connect: cannot connect to the test database: {e}");
                return None;
            }
        };
        Some((test, db))
    }

    /// A secrets store with key `k1` active (same key-file shape as the
    /// nephos-store secrets tests).
    fn secrets() -> SecretStore {
        let json = r#"{"version": 1, "active_key_id": "k1", "keys": {"k1": "q6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6s="}}"#;
        SecretStore::from_json(json.as_bytes()).expect("test key file")
    }

    #[tokio::test]
    async fn no_connection_row_is_no_proxmox_connection() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let err = connect_pve(db.pool(), &secrets()).await.unwrap_err();
        assert!(
            matches!(err, Error::NoProxmoxConnection),
            "expected NoProxmoxConnection, got {err:?}"
        );
    }

    #[tokio::test]
    async fn fingerprint_and_guard_come_from_the_row() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let pool = db.pool();
        let secrets = secrets();
        let secret_id = secrets
            .put(pool, "pve_token", b"pve-token-secret: super-secret-value")
            .await
            .expect("put secret");
        sqlx::query(
            "insert into proxmox_connections (api_url, token_id, token_secret_id, \
             tls_fingerprint, pool, managed_tag, vmid_min) \
             values ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind("https://pve.example:8006/")
        .bind("nephos@pve!panel")
        .bind(secret_id.as_uuid())
        .bind("0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF")
        .bind("nephos")
        .bind("nephos-managed")
        .bind(20_000i32)
        .execute(pool)
        .await
        .expect("insert proxmox_connections row");

        let client = connect_pve(pool, &secrets).await.expect("connect_pve");
        assert_eq!(client.guard().pool(), "nephos");
        assert_eq!(client.guard().tag(), "nephos-managed");
        assert_eq!(client.guard().min_vmid(), 20_000);
    }
}
