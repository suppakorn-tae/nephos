//! The database-side checks of the console route: the Virtual Machine row
//! and the still-signed-in recheck (VM-07, VM-09).

use axum::extract::{FromRequestParts, Path, Query, Request};
use axum::response::{IntoResponse, Response};
use sqlx::PgPool;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Credential, Error, ProjectRole, project_member};

use super::ConsoleQuery;
use super::relay::Recheck;

/// Parses the route parameters after the handler checks for a browser session.
pub(super) async fn parse_console_request(
    request: Request,
    state: &AppState,
) -> Result<(Uuid, ConsoleQuery, Request), Response> {
    let (mut parts, body) = request.into_parts();
    let Path(vm) = Path::<Uuid>::from_request_parts(&mut parts, state)
        .await
        .map_err(IntoResponse::into_response)?;
    let Query(query) = Query::<ConsoleQuery>::from_request_parts(&mut parts, state)
        .await
        .map_err(IntoResponse::into_response)?;
    Ok((vm, query, Request::from_parts(parts, body)))
}

pub(super) fn session_recheck(state: AppState, token_hash: Vec<u8>, project_id: Uuid) -> Recheck {
    Box::new(move || {
        let (state, token_hash) = (state.clone(), token_hash.clone());
        Box::pin(async move { still_allowed(&state, &token_hash, project_id).await })
    })
}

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
async fn still_allowed(state: &AppState, token_hash: &[u8], project_id: Uuid) -> bool {
    let pool = state.db().pool();
    let Ok(Some(user)) = nephos_store::users::session_user(pool, token_hash).await else {
        return false;
    };
    let caller = Caller {
        user,
        credential: Credential::Session {
            token_hash: token_hash.to_vec(),
        },
    };
    matches!(
        project_member(pool, &caller, project_id).await,
        Ok(member) if member.role >= ProjectRole::Member
    )
}
