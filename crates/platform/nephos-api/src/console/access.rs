//! The database-side checks of the console route: the Virtual Machine row
//! and the still-signed-in recheck (VM-07, VM-09).

use sqlx::PgPool;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ProjectRole, project_member};

/// What [`vm_row`] reads: the Virtual Machine joined with its resource.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct VmRow {
    pub(crate) project_id: Uuid,
    pub(crate) vmid: i32,
    pub(crate) serial_console: bool,
    pub(crate) power_state: String,
}

pub(crate) async fn vm_row(pool: &PgPool, vm: Uuid) -> Result<Option<VmRow>, Error> {
    sqlx::query_as(
        "select r.project_id, v.vmid, v.serial_console, v.power_state::text as power_state \
         from virtual_machines v join resources r on r.id = v.id \
         where v.id = $1 and r.deleting_at is null",
    )
    .bind(vm)
    .fetch_optional(pool)
    .await
    .map_err(|e| Error::Internal(format!("console vm lookup: {e}")))
}

/// Whether the session is still signed in and still a member with write
/// access. Any failure answers `false`: a session that cannot be confirmed
/// ends.
pub(crate) async fn still_allowed(state: &AppState, token_hash: &[u8], project_id: Uuid) -> bool {
    let pool = state.db().pool();
    let Ok(Some(user)) = nephos_store::users::session_user(pool, token_hash).await else {
        return false;
    };
    let caller = Caller {
        user,
        session_token_hash: token_hash.to_vec(),
    };
    matches!(
        project_member(pool, &caller, project_id).await,
        Ok(member) if member.role >= ProjectRole::Member
    )
}
