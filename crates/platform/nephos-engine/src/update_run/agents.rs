//! Rolling agent update: one host at a time, driven by `steps.agent_host_id`.
//!
//! `nephos-api` offers the agent release to a host only while that host's ID is
//! in `steps.agent_host_id` of the one unfinished run in state `agents`.

use std::time::Duration;

use nephos_store::updates::{UpdateRun, get_run};
use semver::Version;
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgAdvisoryLock};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

use super::{
    Error, LOCK_KEY, STATE_AGENTS, STATE_PANEL, STATE_PREFLIGHT, STATE_STOPPED, STEPS, write,
};

const TICK: Duration = Duration::from_secs(15);
const HOST_TIMEOUT: time::Duration = time::Duration::minutes(10);

/// Drive the unfinished run every 15 seconds. Errors are logged and retried.
pub async fn run(pool: PgPool) {
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        if let Err(error) = tick(&pool, OffsetDateTime::now_utc()).await {
            tracing::warn!(%error, "update run tick failed");
        }
    }
}

/// One idempotent step for the single unfinished run. Returns the run as
/// written, or `None` when nothing changed (no run, another state, still waiting).
pub async fn tick(pool: &PgPool, now: OffsetDateTime) -> Result<Option<UpdateRun>, Error> {
    locked(pool, async {
        let Some(run) = unfinished(pool).await? else {
            return Ok(None);
        };
        match run.state.as_str() {
            STATE_PREFLIGHT if STEPS.iter().all(|s| run.steps[*s]["state"] == "passed") => {
                start_step(pool, run).await.map(Some)
            }
            STATE_AGENTS => advance(pool, run, now).await,
            _ => Ok(None),
        }
    })
    .await
}

/// Put the timed-out host back to `pending` and resume the run.
pub async fn retry_host(pool: &PgPool, run_id: Uuid) -> Result<UpdateRun, Error> {
    resume(pool, run_id, "pending").await
}

/// Mark the timed-out host `skipped` and resume the run.
pub async fn skip_host(pool: &PgPool, run_id: Uuid) -> Result<UpdateRun, Error> {
    resume(pool, run_id, "skipped").await
}

async fn resume(pool: &PgPool, run_id: Uuid, host_state: &str) -> Result<UpdateRun, Error> {
    locked(pool, async {
        let run = get_run(pool, run_id).await?.ok_or(Error::Missing(run_id))?;
        let wrong = || Error::WrongState {
            id: run.id,
            state: run.state.clone(),
        };
        if run.state != STATE_STOPPED || run.finished_at.is_some() {
            return Err(wrong());
        }
        let mut steps = run.steps.clone();
        let host = hosts_mut(&mut steps)
            .and_then(|hosts| hosts.iter_mut().find(|h| h["state"] == "timed_out"))
            .ok_or_else(wrong)?;
        host["state"] = json!(host_state);
        steps["agents"]["state"] = json!("running");
        if let Some(map) = steps.as_object_mut() {
            map.remove("error");
        }
        write(pool, run.id, STATE_AGENTS, &steps, None).await
    })
    .await
}

async fn start_step(pool: &PgPool, run: UpdateRun) -> Result<UpdateRun, Error> {
    let target = parse(&run.target_version)?;
    let rows: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT id, name, agent_version FROM hosts
         WHERE agent_version IS NOT NULL AND NOT maintenance ORDER BY name, id",
    )
    .fetch_all(pool)
    .await?;
    let hosts: Vec<Value> = rows
        .into_iter()
        .map(|(id, name, from)| {
            let done = reached(&from, &target);
            json!({
                "id": id, "name": name, "from": from,
                "state": if done { "passed" } else { "pending" },
                "to": if done { json!(from) } else { json!(run.target_version) },
            })
        })
        .collect();
    let mut steps = run.steps.clone();
    steps["agents"] = json!({"state": "running", "hosts": hosts,
        "detail": format!("updating agents to {}", run.target_version)});
    write(pool, run.id, STATE_AGENTS, &steps, None).await
}

async fn advance(
    pool: &PgPool,
    run: UpdateRun,
    now: OffsetDateTime,
) -> Result<Option<UpdateRun>, Error> {
    let target = parse(&run.target_version)?;
    let mut steps = run.steps.clone();
    let mut changed = false;
    let state = loop {
        let Some(host) = hosts_mut(&mut steps).and_then(|hosts| {
            hosts
                .iter_mut()
                .find(|h| matches!(h["state"].as_str(), Some("pending" | "updating")))
        }) else {
            steps["agents"]["state"] = json!("passed");
            remove(&mut steps, "agent_host_id");
            break STATE_PANEL;
        };
        let id = host["id"].clone();
        if host["state"] == "pending" {
            host["state"] = json!("updating");
            host["started_at"] = json!(now.format(&Rfc3339).map_err(|_| Error::Missing(run.id))?);
            steps["agent_host_id"] = id;
            changed = true;
            break STATE_AGENTS;
        }
        let reported: Option<String> =
            sqlx::query_scalar("SELECT agent_version FROM hosts WHERE id = $1")
                .bind(id.as_str().and_then(|s| Uuid::parse_str(s).ok()))
                .fetch_optional(pool)
                .await?
                .flatten();
        if let Some(version) = reported.filter(|v| reached(v, &target)) {
            host["state"] = json!("passed");
            host["to"] = json!(version);
            changed = true;
            continue;
        }
        let started = host["started_at"]
            .as_str()
            .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok());
        // An unreadable start time counts as expired: fail closed rather than wait forever.
        if started.is_some_and(|at| now - at <= HOST_TIMEOUT) {
            break STATE_AGENTS;
        }
        host["state"] = json!("timed_out");
        let name = host["name"].as_str().unwrap_or("unknown").to_owned();
        steps["agents"]["state"] = json!("stopped");
        steps["error"] = json!(format!(
            "agents: {name} did not report {} within 10 minutes",
            run.target_version
        ));
        remove(&mut steps, "agent_host_id");
        break STATE_STOPPED;
    };
    if !(changed || state != STATE_AGENTS) {
        return Ok(None);
    }
    write(pool, run.id, state, &steps, None).await.map(Some)
}

fn hosts_mut(steps: &mut Value) -> Option<&mut Vec<Value>> {
    steps["agents"]["hosts"].as_array_mut()
}

fn remove(steps: &mut Value, key: &str) {
    if let Some(map) = steps.as_object_mut() {
        map.remove(key);
    }
}

fn parse(version: &str) -> Result<Version, Error> {
    Version::parse(version).map_err(|_| Error::UnknownRelease(version.to_owned()))
}

/// A host is done when it reports the target or newer; an unreadable version is not done.
fn reached(reported: &str, target: &Version) -> bool {
    Version::parse(reported).is_ok_and(|v| v.cmp_precedence(target).is_ge())
}

/// The one unfinished run; with none or several, nothing is driven.
async fn unfinished(pool: &PgPool) -> Result<Option<UpdateRun>, Error> {
    let mut runs: Vec<UpdateRun> =
        sqlx::query_as("SELECT * FROM update_runs WHERE finished_at IS NULL LIMIT 2")
            .fetch_all(pool)
            .await?;
    Ok(if runs.len() == 1 { runs.pop() } else { None })
}

async fn locked<T>(
    pool: &PgPool,
    work: impl std::future::Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    let lock = PgAdvisoryLock::new(LOCK_KEY);
    let guard = lock.acquire(pool.acquire().await?).await?;
    let result = work.await;
    // Release even on an error, so a failed step never holds the lock.
    guard.release_now().await?;
    result
}
