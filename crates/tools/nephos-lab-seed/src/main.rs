//! CI lab tool: registers the nested-Proxmox node for the `e2e-lab` workflow.
//!
//! Writes the one `proxmox_connections` row (with its encrypted token secret),
//! the one `hosts` row, the node's `host_storages` rows, and the lab's storage
//! class linking them — the rows the nephos API needs before it will see a
//! Proxmox connection, import a project image, and place a boot disk. The
//! sign-in smoke runs against a booted nested node instead of logging "no
//! Proxmox connection yet", the image import resolves its target storage from
//! `host_storages` (the import's `eligible_node` returns "no eligible host has
//! the shared image storage" without them), and the create-Virtual-Machine flow
//! needs a storage class (STO-09): the form requires one, and placement only
//! considers storages whose class matches the request. Every step is idempotent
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

/// The nested node's capacity. `ci/pve/lib.sh` gives the node `PVE_CPUS`/
/// `PVE_MEM` (defaults 4 / 6144), but `e2e-lab.yml` boots the nested PVE with
/// `PVE_MEM=10240` so the default VM shape (n1.medium: 4 vCPU / 8192 MiB,
/// VM-02) fits on the node with room for PVE's own services; these constants
/// must match the workflow's boot step.
const HOST_CPU_THREADS: i16 = 4;
const HOST_MEMORY_MIB: i64 = 10_240;

/// The node's explicit placement memory ceiling (MiB): `HOST_MEMORY_MIB` minus
/// 1 GiB of headroom for PVE's own services. Without it, placement falls back
/// to `memory_mib - 4096` (`DEFAULT_MEMORY_HEADROOM_MIB`) = 6144 MiB — below
/// the 8192 MiB the default shape requests — and every VM placement fails.
/// The column is an admin-editable capacity cap (CAP-02), so re-seeding
/// preserves an existing value and only fills a null one.
const HOST_MEMORY_LIMIT_MIB: i32 = 9_216;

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

/// The lab's storage class (STO-09). The create-Virtual-Machine form refuses
/// to submit without one class and preselects the default; `nephos-sched`
/// placement only considers storages whose `storage_class_id` matches the
/// request, so the seeder defines this class and links the node's fixtures
/// storage to it. The name satisfies the table's check constraint.
const STORAGE_CLASS_NAME: &str = "fast";

/// The description the create-Virtual-Machine form shows under the class name.
const STORAGE_CLASS_DESCRIPTION: &str = "Nested-PVE fixtures storage for e2e-lab boot disks";

/// The capacity recorded for the fixtures storage. `ci/pve/lib.sh` gives the
/// nested node a `PVE_DISK_SIZE` (default 32G) virtual disk and the
/// `nephos-fixtures` dir storage lives on it; the seeder runs before the image
/// import and nothing observes the storage in the lab, so `used_bytes` stays 0
/// and the form's default 20 GiB boot disk passes the 80 % refuse threshold
/// against this total.
const STORAGE_TOTAL_BYTES: i64 = 32 * 1_073_741_824;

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
/// the lab's storage class linked to them, then the one `proxmox_connections`
/// row and its token secret. Idempotent (ARC-03).
pub(crate) async fn seed(pool: &PgPool, secrets: &SecretStore, input: &SeedInput) -> Result<()> {
    seed_host(pool, input).await?;
    seed_host_storage(pool, input).await?;
    seed_storage_class(pool, input).await?;
    seed_connection(pool, secrets, input).await?;
    Ok(())
}

/// Upserts the one `hosts` row. `name` and `pve_node` are both the nested node
/// name. `ON CONFLICT (name)` is safe here because `hosts.name` is a regular
/// unique constraint (unlike the `proxmox_connections` expression index). The
/// memory ceiling keeps an existing value (an admin edit wins) and fills a null
/// one, so re-seeding never clobbers it.
async fn seed_host(pool: &PgPool, input: &SeedInput) -> Result<()> {
    sqlx::query(
        "insert into hosts (name, pve_node, cpu_threads, memory_mib, memory_limit_mib) \
         values ($1, $2, $3, $4, $5) \
         on conflict (name) do update \
         set pve_node = excluded.pve_node, \
             cpu_threads = excluded.cpu_threads, \
             memory_mib = excluded.memory_mib, \
             memory_limit_mib = coalesce(hosts.memory_limit_mib, excluded.memory_limit_mib)",
    )
    .bind(&input.node)
    .bind(&input.node)
    .bind(HOST_CPU_THREADS)
    .bind(HOST_MEMORY_MIB)
    .bind(HOST_MEMORY_LIMIT_MIB)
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

/// Defines the lab's storage class and links the node's fixtures storage to it.
///
/// The create-Virtual-Machine form blocks submission until a class exists
/// (STO-09), and `nephos-sched` placement only considers storages whose
/// `storage_class_id` matches the request — an unclassified storage (or one
/// never observed) is invisible to it. The seeder owns both rows in the lab:
/// the class is inserted once, idempotent on its name, and marked default so
/// the form preselects it; the fixtures storage is linked to it and given a
/// capacity that fits the form's default boot disk. The capacity columns use
/// `coalesce`, so a real observation would never be overwritten.
async fn seed_storage_class(pool: &PgPool, input: &SeedInput) -> Result<()> {
    sqlx::query(
        "insert into storage_classes (name, description, is_default) \
         values ($1, $2, true) \
         on conflict (name) do nothing",
    )
    .bind(STORAGE_CLASS_NAME)
    .bind(STORAGE_CLASS_DESCRIPTION)
    .execute(pool)
    .await
    .context("upsert the storage class row")?;
    let class_id: Uuid = sqlx::query_scalar("select id from storage_classes where name = $1")
        .bind(STORAGE_CLASS_NAME)
        .fetch_one(pool)
        .await
        .context("read the seeded storage class id")?;
    let host_id: Uuid = sqlx::query_scalar("select id from hosts where pve_node = $1")
        .bind(&input.node)
        .fetch_one(pool)
        .await
        .context("read the seeded hosts row id")?;
    sqlx::query(
        "update host_storages \
           set storage_class_id = $2, \
               total_bytes = coalesce(total_bytes, $3), \
               used_bytes = coalesce(used_bytes, 0), \
               observed_at = coalesce(observed_at, now()) \
         where host_id = $1 and pve_storage = $4",
    )
    .bind(host_id)
    .bind(class_id)
    .bind(STORAGE_TOTAL_BYTES)
    .bind(&input.import_storage)
    .execute(pool)
    .await
    .context("link the host storage to the class")?;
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
