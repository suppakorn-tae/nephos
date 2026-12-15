//! Database side of installing add-ons on a running VM: the per-VM lease, the
//! planned rows, and the status transitions on `vm_addons`.

use nephos_core::addon::Scripts;
use sqlx::pool::PoolConnection;
use sqlx::types::Json;
use sqlx::{PgPool, Postgres};
use uuid::Uuid;

use super::Error;

/// Exclusive right to install on one VM. It is a session advisory lock on a
/// dedicated connection, so it also disappears with a crashed process. If the
/// holder is dropped without [`Lease::release`], the connection is closed
/// instead of going back to the pool with the lock still held.
pub(super) struct Lease {
    conn: Option<PoolConnection<Postgres>>,
    key: String,
}

impl Lease {
    /// `None` when another run holds the lease.
    pub(super) async fn acquire(pool: &PgPool, vm_id: Uuid) -> Result<Option<Self>, Error> {
        let mut conn = pool.acquire().await?;
        let key = format!("nephos:vm-addon-install:{vm_id}");
        let held: bool = sqlx::query_scalar("select pg_try_advisory_lock(hashtextextended($1, 0))")
            .bind(&key)
            .fetch_one(&mut *conn)
            .await?;
        Ok(held.then_some(Self {
            conn: Some(conn),
            key,
        }))
    }

    pub(super) async fn release(mut self) -> Result<(), Error> {
        if let Some(mut conn) = self.conn.take() {
            let released: bool =
                sqlx::query_scalar("select pg_advisory_unlock(hashtextextended($1, 0))")
                    .bind(&self.key)
                    .fetch_one(&mut *conn)
                    .await?;
            if !released {
                drop(conn.detach());
            }
        }
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            drop(conn.detach());
        }
    }
}

/// What the installer needs to know about the VM.
pub(super) async fn vm_is_running(pool: &PgPool, vm_id: Uuid) -> Result<Option<bool>, Error> {
    Ok(
        sqlx::query_scalar("select power_state = 'running' from virtual_machines where id = $1")
            .bind(vm_id)
            .fetch_optional(pool)
            .await?,
    )
}

/// One planned add-on of a VM, in install order.
#[derive(sqlx::FromRow)]
pub(super) struct Row {
    pub(super) addon_id: Uuid,
    pub(super) name: String,
    pub(super) manifest: String,
    pub(super) version: String,
    pub(super) status: String,
    pub(super) scripts: Json<Scripts>,
    pub(super) run_as: String,
    /// `cloud_init` (planned at create) or `agent`.
    pub(super) delivery: String,
    /// Agent PID and stage of a command that did not finish last time.
    pub(super) agent_pid: Option<i64>,
    pub(super) agent_stage: Option<String>,
}

pub(super) async fn load_plan(pool: &PgPool, vm_id: Uuid) -> Result<Vec<Row>, Error> {
    // Same account rule as the create-time snippet: only the nodejs, python and
    // rust built-ins run as the login user; every other add-on runs as root.
    Ok(sqlx::query_as(
        "select v.addon_id, a.name, a.manifest, v.version, v.status::text as status,
                v.install_scripts as scripts,
                case when a.builtin and a.name in ('nodejs', 'python', 'rust')
                     then coalesce(m.addon_install_login_user, m.login_user)
                     else 'root' end as run_as,
                v.delivery, v.agent_pid, v.agent_stage
         from vm_addons v
         join addons a on a.id = v.addon_id
         join virtual_machines m on m.id = v.vm_id
         where v.vm_id = $1 and v.install_order is not null
         order by v.install_order",
    )
    .bind(vm_id)
    .fetch_all(pool)
    .await?)
}

/// `pending | failed | installing -> installing`. Clears the last failure.
pub(super) async fn mark_running(pool: &PgPool, vm_id: Uuid, addon_id: Uuid) -> Result<(), Error> {
    let done = sqlx::query(
        "update vm_addons
         set status = 'installing', started_at = now(), finished_at = null,
             error = null, exit_code = null,
             agent_pid = null, agent_stage = null
         where vm_id = $1 and addon_id = $2 and status <> 'installed'",
    )
    .bind(vm_id)
    .bind(addon_id)
    .execute(pool)
    .await?;
    (done.rows_affected() == 1)
        .then_some(())
        .ok_or(Error::StatusChanged(addon_id))
}

pub(super) async fn mark_installed(
    pool: &PgPool,
    vm_id: Uuid,
    addon_id: Uuid,
) -> Result<(), Error> {
    sqlx::query(
        "update vm_addons set status = 'installed', finished_at = now(),
             agent_pid = null, agent_stage = null
         where vm_id = $1 and addon_id = $2 and status = 'installing'",
    )
    .bind(vm_id)
    .bind(addon_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub(super) async fn mark_failed(
    pool: &PgPool,
    vm_id: Uuid,
    addon_id: Uuid,
    exit_code: Option<i32>,
    error: &str,
    resume: Option<(i64, &str)>,
) -> Result<(), Error> {
    sqlx::query(
        "update vm_addons
         set status = 'failed', finished_at = now(), exit_code = $3, error = $4,
             agent_pid = $5, agent_stage = $6
         where vm_id = $1 and addon_id = $2 and status = 'installing'",
    )
    .bind(vm_id)
    .bind(addon_id)
    .bind(exit_code)
    .bind(error)
    .bind(resume.map(|(pid, _)| pid))
    .bind(resume.map(|(_, stage)| stage))
    .execute(pool)
    .await?;
    Ok(())
}
