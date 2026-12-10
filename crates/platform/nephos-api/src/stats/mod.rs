//! Admin reporting for Virtual Machine provisioning and estimates for live creates.

use std::fmt::Write;

use axum::extract::{Query, State, rejection::QueryRejection};
use axum::http::header;
use axum::middleware;
use axum::response::IntoResponse;
use axum::{Json, Router, routing::get};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView};

const STATS_PATH: &str = "/api/admin/provisioning/stats";
const CSV_PATH: &str = "/api/admin/provisioning/stats.csv";
const MAX_DAYS: i32 = 30;

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct StatsQuery {
    /// Rolling window in days.
    #[param(default = 30, minimum = 1, maximum = 30)]
    days: Option<i32>,
}

#[derive(Debug, Serialize, FromRow, ToSchema)]
pub(crate) struct ProvisioningStat {
    image_build_id: Option<Uuid>,
    image: Option<String>,
    host_id: Option<Uuid>,
    host: Option<String>,
    step: String,
    runs: i64,
    median_seconds: f64,
    p95_seconds: f64,
}

pub(crate) fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(STATS_PATH, get(provisioning_stats))
        .route(CSV_PATH, get(provisioning_stats_csv))
        .route_layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

async fn load_stats(
    state: &AppState,
    caller: &Caller,
    query: Result<Query<StatsQuery>, QueryRejection>,
) -> Result<Vec<ProvisioningStat>, Error> {
    caller.require_admin()?;
    let days = query
        .map_err(|_| Error::BadRequest("days must be an integer from 1 to 30"))?
        .days
        .unwrap_or(MAX_DAYS);
    if !(1..=MAX_DAYS).contains(&days) {
        return Err(Error::BadRequest("days must be an integer from 1 to 30"));
    }
    Ok(sqlx::query_as(
        "with per_run as (
             select coalesce(o.image_build_id, v.image_build_id) as image_build_id,
                    coalesce(o.host_id, v.host_id) as host_id, s.name as step,
                    sum(extract(epoch from s.finished_at - s.started_at))::float8 as seconds
               from operations o
               join operation_steps s on s.operation_id = o.id
               left join virtual_machines v on v.id = o.resource_id
              where o.resource_kind = 'vm' and o.action = 'create' and o.status = 'succeeded'
                and o.finished_at between now() - $1::int * interval '24 hours' and now()
                and s.outcome = 'ok' and s.finished_at is not null
              group by o.id, coalesce(o.image_build_id, v.image_build_id),
                       coalesce(o.host_id, v.host_id), s.name
         ), stats as (
             select image_build_id, host_id, step, count(*) as runs,
                    percentile_cont(0.5) within group (order by seconds) as median_seconds,
                    percentile_cont(0.95) within group (order by seconds) as p95_seconds
               from per_run
              group by image_build_id, host_id, step
         )
         select stats.*, r.display_name || ' (' || b.serial || ')' as image, h.name as host
           from stats
           left join image_builds b on b.id = stats.image_build_id
           left join image_releases r on r.id = b.release_id
           left join hosts h on h.id = stats.host_id
          order by image, host, step, image_build_id, host_id",
    )
    .bind(days)
    .fetch_all(state.db().pool())
    .await?)
}

#[utoipa::path(
    get, path = "/api/admin/provisioning/stats", tag = "admin",
    params(StatsQuery),
    responses(
        (status = 200, description = "Provisioning timings by image build, host and step", body = [ProvisioningStat]),
        (status = 400, description = "Invalid days", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Administrators only", body = ErrorView),
    )
)]
pub(crate) async fn provisioning_stats(
    State(state): State<AppState>,
    caller: Caller,
    query: Result<Query<StatsQuery>, QueryRejection>,
) -> Result<Json<Vec<ProvisioningStat>>, Error> {
    Ok(Json(load_stats(&state, &caller, query).await?))
}

#[utoipa::path(
    get, path = "/api/admin/provisioning/stats.csv", tag = "admin",
    params(StatsQuery),
    responses(
        (status = 200, description = "Provisioning timings as a downloadable CSV", body = String,
         content_type = "text/csv", headers(("Content-Disposition" = String))),
        (status = 400, description = "Invalid days", body = ErrorView),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "Administrators only", body = ErrorView),
    )
)]
pub(crate) async fn provisioning_stats_csv(
    State(state): State<AppState>,
    caller: Caller,
    query: Result<Query<StatsQuery>, QueryRejection>,
) -> Result<impl IntoResponse, Error> {
    let stats = load_stats(&state, &caller, query).await?;
    let mut csv = String::from("image,host,step,runs,median_seconds,p95_seconds\r\n");
    for row in stats {
        let image = csv_cell(row.image.as_deref().unwrap_or("Unknown"));
        let host = csv_cell(row.host.as_deref().unwrap_or("Unknown"));
        let step = csv_cell(&row.step);
        let _ = write!(
            csv,
            "{image},{host},{step},{},{},{}\r\n",
            row.runs, row.median_seconds, row.p95_seconds
        );
    }
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"provisioning-stats.csv\"",
            ),
        ],
        csv,
    ))
}

fn csv_cell(value: &str) -> String {
    // Quote CSV delimiters and keep spreadsheet formulas as text.
    let prefix = if value.starts_with(['\t', '\r', '\n'])
        || value.trim_start().starts_with(['=', '+', '-', '@'])
    {
        "'"
    } else {
        ""
    };
    format!("\"{prefix}{}\"", value.replace('"', "\"\""))
}

/// Typical wall-clock duration for the same image release and exact add-on versions.
pub(crate) async fn typical_seconds(
    pool: &PgPool,
    vm_id: Uuid,
) -> Result<Option<f64>, sqlx::Error> {
    sqlx::query_scalar(
        "with target as (
             select b.release_id,
                    coalesce((select jsonb_object_agg(a.addon_id, a.version)
                                from vm_addons a where a.vm_id = v.id), '{}'::jsonb) as addons
               from virtual_machines v join image_builds b on b.id = v.image_build_id
              where v.id = $1
         ), recent as (
             select extract(epoch from o.finished_at - o.created_at)::float8 as seconds
               from target t join image_builds b on b.release_id = t.release_id
               join operations o on o.image_build_id = b.id
              where o.resource_kind = 'vm' and o.action = 'create' and o.status = 'succeeded'
                and o.finished_at >= o.created_at
                and exists (select 1 from operation_steps s
                             where s.operation_id = o.id and s.outcome = 'ok')
                and t.addons = coalesce((select jsonb_object_agg(a.addon_id, a.version)
                                           from operation_addons a where a.operation_id = o.id),
                                        '{}'::jsonb)
              order by o.finished_at desc, o.id desc limit 20
         )
         select case when count(*) >= 5 then percentile_cont(0.5) within group (order by seconds) end
           from recent",
    )
    .bind(vm_id)
    .fetch_one(pool)
    .await
}

#[cfg(test)]
mod tests;
