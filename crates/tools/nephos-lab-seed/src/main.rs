//! CI lab tool: registers the nested-Proxmox node for the `e2e-lab` workflow.
//!
//! Writes the one `proxmox_connections` row (with its encrypted token secret),
//! the one `hosts` row, and the node's `host_storages` rows the nephos API
//! needs before it will see a Proxmox connection and import a project image.
//! The sign-in smoke runs against a booted nested node instead of logging "no
//! Proxmox connection yet", and the image import resolves its target storage
//! from `host_storages` (the import's `eligible_node` returns "no eligible host
//! has the shared image storage" without them). Every step is idempotent
//! (ARC-03): running it twice leaves exactly one row in each table and rotates
//! the token secret in place, because `ci/pve/provision.sh` mints a fresh API
//! token on every run.
//!
//! The inputs come from the environment, which the workflow sets from
//! `ci/pve/provision.sh`: `NEPHOS_DATABASE_URL`, `NEPHOS_MASTER_KEY_FILE`,
//! `PVE_CONTRACT_URL`, `PVE_CONTRACT_TOKEN_ID`, `PVE_CONTRACT_TOKEN_SECRET`,
//! `PVE_CONTRACT_FINGERPRINT`, `PVE_CONTRACT_NODE`, and optionally
//! `PVE_CONTRACT_VMID_MIN` and `PVE_CONTRACT_IMPORT_STORAGE`. No credential is
//! ever committed.

use anyhow::{Context, Result};
use nephos_store::Database;
use nephos_store::secrets::{SecretId, SecretStore};
use sqlx::PgPool;
use uuid::Uuid;

/// The pool and managed tag every Nephos install uses (ISO-01/02). These match
/// the `proxmox_connections` column defaults; they are set explicitly so the
/// seeded row is self-documenting.
const POOL: &str = "nephos";
const MANAGED_TAG: &str = "nephos-managed";

/// The nested node's capacity, matching the workflow's `PVE_CPUS`/`PVE_MEM`
/// (`ci/pve/lib.sh` defaults). The sign-in smoke schedules nothing, so these
/// only need to satisfy the `hosts` check constraints (both > 0).
const HOST_CPU_THREADS: i16 = 4;
const HOST_MEMORY_MIB: i64 = 6144;

/// The `purpose` (and therefore the AEAD associated data) of the token secret
/// row; `nephos_prov_vm::connect_pve` reads the secret back under this purpose.
const TOKEN_PURPOSE: &str = "pve_token";

/// The VMID floor when `PVE_CONTRACT_VMID_MIN` is not set: the column default.
/// See the PR for the collision finding against the contract template (VMID
/// 10000). The e2e-lab workflow sets `PVE_CONTRACT_VMID_MIN=19000` so this is
/// only a fallback; the lab's image test-boot allocates VMs (#974).
const DEFAULT_VMID_MIN: i32 = 10_000;

/// The image import storage the nested PVE provisions: `ci/pve/provision.sh`
/// writes `PVE_CONTRACT_IMPORT_STORAGE=nephos-fixtures` and
/// `ci/pve/provision-remote.sh` creates that `dir` storage with `import,images`
/// content. The image import resolves its target node from a `host_storages`
/// row for this storage (`eligible_node` answers "no eligible host has the
/// shared image storage" without one), so the seeder records it for the node.
const DEFAULT_IMPORT_STORAGE: &str = "nephos-fixtures";

/// Everything [`seed`] needs, read from the environment once at start-up.
pub(crate) struct SeedInput {
    pub(crate) api_url: String,
    pub(crate) token_id: String,
    pub(crate) token_secret: String,
    pub(crate) tls_fingerprint: Option<String>,
    pub(crate) node: String,
    pub(crate) vmid_min: i32,
    pub(crate) import_storage: String,
}

impl SeedInput {
    /// Reads the inputs from the environment; a missing or empty required value
    /// is an error naming the variable.
    fn from_env() -> Result<Self> {
        Ok(Self {
            api_url: required_env("PVE_CONTRACT_URL")?,
            token_id: required_env("PVE_CONTRACT_TOKEN_ID")?,
            token_secret: required_env("PVE_CONTRACT_TOKEN_SECRET")?,
            tls_fingerprint: optional_env("PVE_CONTRACT_FINGERPRINT"),
            node: required_env("PVE_CONTRACT_NODE")?,
            vmid_min: optional_i32_env("PVE_CONTRACT_VMID_MIN", DEFAULT_VMID_MIN)?,
            import_storage: optional_env("PVE_CONTRACT_IMPORT_STORAGE")
                .unwrap_or_else(|| DEFAULT_IMPORT_STORAGE.to_owned()),
        })
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let database_url = required_env("NEPHOS_DATABASE_URL")?;
    let input = SeedInput::from_env()?;
    let secrets =
        SecretStore::from_env().context("load the master keys from NEPHOS_MASTER_KEY_FILE")?;
    let db = Database::connect(&database_url)
        .await
        .context("connect to PostgreSQL and apply the embedded migrations")?;
    seed(db.pool(), &secrets, &input).await?;
    println!(
        "seeded nested-Proxmox node '{}' (pool {POOL}, managed tag {MANAGED_TAG}, vmid_min {})",
        input.node, input.vmid_min
    );
    Ok(())
}

/// Registers the node: upserts the one `hosts` row, its `host_storages` row(s),
/// then the one `proxmox_connections` row and its token secret. Idempotent
/// (ARC-03).
pub(crate) async fn seed(pool: &PgPool, secrets: &SecretStore, input: &SeedInput) -> Result<()> {
    seed_host(pool, input).await?;
    seed_host_storage(pool, input).await?;
    seed_connection(pool, secrets, input).await?;
    Ok(())
}

/// Upserts the one `hosts` row. `name` and `pve_node` are both the nested node
/// name. `ON CONFLICT (name)` is safe here because `hosts.name` is a regular
/// unique constraint (unlike the `proxmox_connections` expression index).
async fn seed_host(pool: &PgPool, input: &SeedInput) -> Result<()> {
    sqlx::query(
        "insert into hosts (name, pve_node, cpu_threads, memory_mib) \
         values ($1, $2, $3, $4) \
         on conflict (name) do update \
         set pve_node = excluded.pve_node, \
             cpu_threads = excluded.cpu_threads, \
             memory_mib = excluded.memory_mib",
    )
    .bind(&input.node)
    .bind(&input.node)
    .bind(HOST_CPU_THREADS)
    .bind(HOST_MEMORY_MIB)
    .execute(pool)
    .await
    .context("upsert the hosts row")?;
    Ok(())
}

/// Records the node's image import storage in `host_storages`.
///
/// The image import resolves its target node by joining `hosts` to
/// `host_storages` on the configured storage (`eligible_node` in
/// `nephos-prov-image`); without a row for the import storage it answers "no
/// eligible host has the shared image storage" and the build never imports.
/// `total_bytes`/`used_bytes` are left null (the import does not read them), and
/// the row is idempotent on the `(host_id, pve_storage)` unique constraint.
async fn seed_host_storage(pool: &PgPool, input: &SeedInput) -> Result<()> {
    let host_id: Uuid = sqlx::query_scalar("select id from hosts where pve_node = $1")
        .bind(&input.node)
        .fetch_one(pool)
        .await
        .context("read the seeded hosts row id")?;
    sqlx::query(
        "insert into host_storages (host_id, pve_storage) \
         values ($1, $2) \
         on conflict (host_id, pve_storage) do nothing",
    )
    .bind(host_id)
    .bind(&input.import_storage)
    .execute(pool)
    .await
    .context("upsert the host_storages row")?;
    Ok(())
}

/// Writes the one `proxmox_connections` row and its token secret.
///
/// The table's single-row constraint is an expression unique index (`((true))`),
/// which `ON CONFLICT` cannot target, so the row is selected (locked) and
/// written explicitly:
///
/// - absent: encrypt and insert a new secret with [`SecretStore::put_in_tx`],
///   atomic with the connection row in one transaction;
/// - present: rotate the existing secret in place with [`SecretStore::replace`]
///   (the same row, a fresh nonce) and refresh the row's other columns.
///   Provision mints a fresh token each run, so the stored value must be
///   updated, never duplicated.
async fn seed_connection(pool: &PgPool, secrets: &SecretStore, input: &SeedInput) -> Result<()> {
    let mut tx = pool
        .begin()
        .await
        .context("begin the seeding transaction")?;
    let existing: Option<(Uuid, Uuid)> = sqlx::query_as(
        "select id, token_secret_id from proxmox_connections order by id limit 1 for update",
    )
    .fetch_optional(&mut *tx)
    .await
    .context("read the existing proxmox_connections row")?;

    match existing {
        Some((connection_id, secret_uuid)) => {
            // `replace` runs its own short transaction over the `secrets` table;
            // it does not touch the `proxmox_connections` row locked above.
            secrets
                .replace(
                    pool,
                    SecretId::from_uuid(secret_uuid),
                    input.token_secret.as_bytes(),
                )
                .await
                .context("rotate the stored token secret")?;
            sqlx::query(
                "update proxmox_connections \
                 set api_url = $2, token_id = $3, tls_fingerprint = $4, pool = $5, \
                     managed_tag = $6, vmid_min = $7, updated_at = now() \
                 where id = $1",
            )
            .bind(connection_id)
            .bind(&input.api_url)
            .bind(&input.token_id)
            .bind(input.tls_fingerprint.as_deref())
            .bind(POOL)
            .bind(MANAGED_TAG)
            .bind(input.vmid_min)
            .execute(&mut *tx)
            .await
            .context("update the proxmox_connections row")?;
        }
        None => {
            let secret_id = secrets
                .put_in_tx(&mut tx, TOKEN_PURPOSE, input.token_secret.as_bytes())
                .await
                .context("store the token secret")?;
            sqlx::query(
                "insert into proxmox_connections \
                 (api_url, token_id, token_secret_id, tls_fingerprint, pool, managed_tag, vmid_min) \
                 values ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(&input.api_url)
            .bind(&input.token_id)
            .bind(secret_id.as_uuid())
            .bind(input.tls_fingerprint.as_deref())
            .bind(POOL)
            .bind(MANAGED_TAG)
            .bind(input.vmid_min)
            .execute(&mut *tx)
            .await
            .context("insert the proxmox_connections row")?;
        }
    }
    tx.commit()
        .await
        .context("commit the seeding transaction")?;
    Ok(())
}

/// Reads a required, non-empty environment variable.
fn required_env(name: &str) -> Result<String> {
    optional_env(name)
        .with_context(|| format!("{name} is not set (the e2e-lab workflow supplies it)"))
}

/// Reads an optional environment variable: `None` when unset or empty.
fn optional_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// Reads an optional integer environment variable, falling back to `default`.
fn optional_i32_env(name: &str, default: i32) -> Result<i32> {
    let Some(value) = optional_env(name) else {
        return Ok(default);
    };
    value
        .parse()
        .with_context(|| format!("{name} is not an integer"))
}

#[cfg(test)]
mod tests;
