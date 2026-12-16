//! Gateways step: rebuild each VPC gateway on the newest gateway template, one
//! VPC at a time, and finish the run (UPD-07, UPD-04).
//!
//! `steps.gateways` is `{"state": "running"|"passed"|"stopped"|"skipped",
//! "detail", "vpcs": [...]}`. Each entry of `vpcs` is `{id, vpc_id, name, from,
//! to, state: "pending"|"rebuilding"|"passed"|"failed"|"timed_out"|"skipped",
//! requested, started_at}`. `rebuilding` is written in the same transaction
//! as the rebuild request, so a crash cannot request a gateway twice.

use nephos_store::updates::{UpdateRun, get_run, update_run};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

use super::{
    Error, STATE_DONE, STATE_GATEWAYS, STATE_STOPPED, agents::locked, agents::unfinished, write,
};

const GATEWAY_TIMEOUT: time::Duration = time::Duration::minutes(15);

/// Ask for one more rebuild of a gateway, in the caller's transaction: its
/// `spec.rebuild` goes up, the generation bumps and the reconcile is queued,
/// as for any spec change. Returns the new `rebuild` value. A gateway that is
/// gone or deleting is [`Error::Missing`].
pub async fn request_gateway_rebuild(
    conn: &mut PgConnection,
    gateway_id: Uuid,
) -> Result<u64, Error> {
    let (rebuild, operation) =
        nephos_store::gateway_rebuild::request_rebuild(conn, gateway_id, None)
            .await?
            .ok_or(Error::Missing(gateway_id))?;
    crate::reconcile::request_reconcile(conn, gateway_id, operation).await?;
    Ok(rebuild)
}

/// One idempotent step for the unfinished run in state `gateways`. Returns the
/// run as written, or `None` when nothing changed. Takes the same advisory
/// lock as the agents and panel steps.
pub async fn tick(pool: &PgPool, now: OffsetDateTime) -> Result<Option<UpdateRun>, Error> {
    locked(pool, async {
        let Some(run) = unfinished(pool).await? else {
            return Ok(None);
        };
        if run.state != STATE_GATEWAYS {
            return Ok(None);
        }
        match run.steps["gateways"]["state"].as_str() {
            None => enter(pool, run, now).await.map(Some),
            Some("running") => advance(pool, run, now).await,
            _ => Ok(None),
        }
    })
    .await
}

/// Request the failed gateway again and resume the run.
pub async fn retry_gateway(pool: &PgPool, run_id: Uuid) -> Result<UpdateRun, Error> {
    locked(pool, async {
        let run = get_run(pool, run_id).await?.ok_or(Error::Missing(run_id))?;
        let wrong = || Error::WrongState {
            id: run.id,
            state: run.state.clone(),
        };
        if run.state != STATE_STOPPED
            || run.finished_at.is_some()
            || run.steps["gateways"]["state"] != "stopped"
        {
            return Err(wrong());
        }
        let mut steps = run.steps.clone();
        let index = vpcs_mut(&mut steps)
            .and_then(|vpcs| {
                vpcs.iter()
                    .position(|v| matches!(v["state"].as_str(), Some("failed" | "timed_out")))
            })
            .ok_or_else(wrong)?;
        steps["gateways"]["state"] = json!("running");
        if let Some(map) = steps.as_object_mut() {
            map.remove("error");
        }
        request(pool, run.id, steps, index, OffsetDateTime::now_utc()).await
    })
    .await
}

/// Skip the gateways that are not rebuilt yet and finish the run. A gateway
/// already rebuilding keeps rebuilding in the provider, which is harmless.
pub async fn skip_gateways(pool: &PgPool, run_id: Uuid) -> Result<UpdateRun, Error> {
    locked(pool, async {
        let run = get_run(pool, run_id).await?.ok_or(Error::Missing(run_id))?;
        let paused = run.state == STATE_STOPPED && run.steps["gateways"]["state"] == "stopped";
        if run.finished_at.is_some() || !(run.state == STATE_GATEWAYS || paused) {
            return Err(Error::WrongState {
                id: run.id,
                state: run.state,
            });
        }
        let mut steps = run.steps.clone();
        for vpc in vpcs_mut(&mut steps).into_iter().flatten() {
            if matches!(
                vpc["state"].as_str(),
                Some("pending" | "failed" | "timed_out")
            ) {
                vpc["state"] = json!("skipped");
            }
        }
        if !steps["gateways"].is_object() {
            steps["gateways"] = json!({"vpcs": []});
        }
        steps["gateways"]["state"] = json!("skipped");
        steps["gateways"]["detail"] = json!("skipped by an administrator");
        if let Some(map) = steps.as_object_mut() {
            map.remove("error");
        }
        let now = Some(OffsetDateTime::now_utc());
        write(pool, run.id, STATE_DONE, &steps, now).await
    })
    .await
}

/// List the gateways, ordered by VPC name then id. With none, the step passes
/// and the run is done at once.
async fn enter(pool: &PgPool, run: UpdateRun, now: OffsetDateTime) -> Result<UpdateRun, Error> {
    let rows: Vec<(Uuid, Uuid, String, Option<String>)> = sqlx::query_as(
        "SELECT g.id, g.vpc_id, v.name, r.status->>'template'
         FROM resources r
         JOIN vpc_gateways g ON g.id = r.id
         JOIN resources v ON v.id = g.vpc_id
         WHERE r.kind = 'gateway' AND r.deleting_at IS NULL
         ORDER BY v.name, r.id",
    )
    .fetch_all(pool)
    .await?;
    let vpcs: Vec<Value> = rows
        .into_iter()
        .map(|(id, vpc_id, name, from)| {
            json!({"id": id, "vpc_id": vpc_id, "name": name, "from": from, "to": null,
                   "state": "pending", "requested": null})
        })
        .collect();
    let mut steps = run.steps.clone();
    if vpcs.is_empty() {
        steps["gateways"] = json!({"state": "passed", "detail": "no gateways", "vpcs": []});
        return write(pool, run.id, STATE_DONE, &steps, Some(now)).await;
    }
    steps["gateways"] = json!({"state": "running", "vpcs": vpcs,
        "detail": format!("rebuilding {} gateways on the newest template", vpcs.len())});
    write(pool, run.id, STATE_GATEWAYS, &steps, None).await
}

/// A gateway's lifecycle fields and what its provider kept in `status`.
#[derive(sqlx::FromRow)]
struct Reported {
    phase: String,
    error_reason: Option<String>,
    deleting: bool,
    rebuilt: i64,
    template: Option<String>,
}

/// What the provider reports about a gateway being rebuilt.
enum Verdict {
    Waiting,
    Passed(Value),
    Failed(String),
    TimedOut,
    Gone,
}

async fn advance(
    pool: &PgPool,
    run: UpdateRun,
    now: OffsetDateTime,
) -> Result<Option<UpdateRun>, Error> {
    let mut steps = run.steps.clone();
    let (state, finished) = loop {
        let Some(vpcs) = vpcs_mut(&mut steps) else {
            return Ok(None);
        };
        let Some(index) = vpcs.iter().position(|v| v["state"] == "rebuilding") else {
            let Some(next) = vpcs.iter().position(|v| v["state"] == "pending") else {
                steps["gateways"]["state"] = json!("passed");
                steps["gateways"]["detail"] = json!("gateways rebuilt");
                break (STATE_DONE, Some(now));
            };
            return request(pool, run.id, steps, next, now).await.map(Some);
        };
        let entry = &mut vpcs[index];
        match judge(pool, entry, now).await? {
            Verdict::Waiting => return Ok(None),
            Verdict::Passed(to) => {
                entry["state"] = json!("passed");
                entry["to"] = to;
            }
            Verdict::Gone => entry["state"] = json!("skipped"),
            Verdict::Failed(reason) => {
                entry["state"] = json!("failed");
                break (
                    STATE_STOPPED,
                    stop(&mut steps, index, &format!("failed: {reason}")),
                );
            }
            Verdict::TimedOut => {
                entry["state"] = json!("timed_out");
                let reason = "was not ready again within 15 minutes";
                break (STATE_STOPPED, stop(&mut steps, index, reason));
            }
        }
    };
    write(pool, run.id, state, &steps, finished).await.map(Some)
}

/// Pause the step at entry `index`; the run stays unfinished.
fn stop(steps: &mut Value, index: usize, reason: &str) -> Option<OffsetDateTime> {
    let name = steps["gateways"]["vpcs"][index]["name"]
        .as_str()
        .unwrap_or("unknown");
    steps["error"] = json!(format!("gateways: {name} {reason}"));
    steps["gateways"]["state"] = json!("stopped");
    None
}

async fn judge(pool: &PgPool, entry: &Value, now: OffsetDateTime) -> Result<Verdict, Error> {
    let id = entry["id"].as_str().and_then(|s| Uuid::parse_str(s).ok());
    let row: Option<Reported> = sqlx::query_as(
        "SELECT phase::text AS phase, error_reason,
                deleting_at IS NOT NULL AS deleting,
                coalesce((status->>'rebuilt')::bigint, 0) AS rebuilt,
                status->>'template' AS template
         FROM resources WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some(Reported {
        phase,
        error_reason,
        deleting,
        rebuilt,
        template,
    }) = row
    else {
        return Ok(Verdict::Gone);
    };
    if deleting {
        return Ok(Verdict::Gone);
    }
    let requested = entry["requested"].as_i64().unwrap_or(i64::MAX);
    // The request sets the phase `updating` and bumps the generation, and a run
    // that loaded an older generation keeps that phase (`update_resource`), so
    // `ready` with `rebuilt >= requested` can only come from a reconcile that
    // loaded the request. Gateways never mark the generation observed: the
    // reconciler would then skip them (NET-11 re-checks, subnet legs).
    if rebuilt >= requested && phase == "ready" {
        return Ok(Verdict::Passed(json!(template)));
    }
    if phase == "error" {
        let reason = error_reason.unwrap_or_else(|| "no reason given".to_owned());
        return Ok(Verdict::Failed(reason));
    }
    let started = entry["started_at"]
        .as_str()
        .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok());
    // An unreadable start time counts as expired: fail closed rather than wait forever.
    if started.is_some_and(|at| now - at <= GATEWAY_TIMEOUT) {
        return Ok(Verdict::Waiting);
    }
    Ok(Verdict::TimedOut)
}

/// Request the rebuild of entry `index` and write `rebuilding` with the
/// request's number in one transaction. Nothing is requested when the run
/// was finished meanwhile; the run is returned as stored. A gateway that is
/// gone is skipped instead.
async fn request(
    pool: &PgPool,
    run_id: Uuid,
    mut steps: Value,
    index: usize,
    now: OffsetDateTime,
) -> Result<UpdateRun, Error> {
    let started = now.format(&Rfc3339).map_err(|_| Error::Missing(run_id))?;
    let entry = &mut steps["gateways"]["vpcs"][index];
    let gateway = entry["id"].as_str().and_then(|s| Uuid::parse_str(s).ok());
    let mut tx = pool.begin().await?;
    match request_gateway_rebuild(&mut tx, gateway.unwrap_or_default()).await {
        Ok(requested) => {
            entry["state"] = json!("rebuilding");
            entry["requested"] = json!(requested);
            entry["started_at"] = json!(started);
        }
        Err(Error::Missing(_)) => entry["state"] = json!("skipped"),
        Err(error) => return Err(error),
    }
    match update_run(&mut *tx, run_id, STATE_GATEWAYS, &steps, None).await? {
        Some(run) => {
            tx.commit().await?;
            Ok(run)
        }
        None => {
            // Finished meanwhile (stopped by an administrator): request nothing.
            tx.rollback().await?;
            get_run(pool, run_id).await?.ok_or(Error::Missing(run_id))
        }
    }
}

fn vpcs_mut(steps: &mut Value) -> Option<&mut Vec<Value>> {
    steps["gateways"]["vpcs"].as_array_mut()
}
