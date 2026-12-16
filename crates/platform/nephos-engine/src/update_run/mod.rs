//! Update run driver: starts a run in `preflight`, checks the cluster, then backs up the database.

pub mod agents;
#[cfg(test)]
mod agents_tests;
mod backup;
pub mod gateways;
#[cfg(test)]
mod gateways_tests;
pub mod panel;
#[cfg(test)]
mod panel_tests;
mod preflight;
#[cfg(test)]
mod tests;

use std::path::PathBuf;

use nephos_store::updates::{UpdateRun, create_run, get_release, get_run, update_run};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, postgres::PgAdvisoryLock};
use time::OffsetDateTime;
use uuid::Uuid;

/// Run state while pre-flight and the backup are in progress or done.
pub const STATE_PREFLIGHT: &str = "preflight";
/// Run state after a failed step. The run is finished and changed nothing.
pub const STATE_FAILED: &str = "failed";

/// Run state while the agents are updated one host at a time.
pub const STATE_AGENTS: &str = "agents";
/// Run state after a host did not report in time. The run is not finished: the
/// admin retries or skips that host.
pub const STATE_STOPPED: &str = "stopped";
/// Run state once every agent is done; the panel hands its update to the updater.
pub const STATE_PANEL: &str = "panel";
/// Run state once the panel runs the target version; the gateways update next.
pub const STATE_GATEWAYS: &str = "gateways";
/// Run state once the gateways step ends. The run is finished.
pub const STATE_DONE: &str = "done";

const LOCK_KEY: &str = "nephos:update-run";
const TICK: std::time::Duration = std::time::Duration::from_secs(15);
/// Step names in the order they run.
const STEPS: [&str; 4] = ["hosts", "disk", "protocol", "backup"];

/// Where a run reads its limits and writes its backup.
#[derive(Debug, Clone)]
pub struct Config {
    /// Panel data directory (`NEPHOS_DATA_DIR`); its free space is checked.
    pub data_dir: PathBuf,
    /// Directory that receives the database backup (`NEPHOS_BACKUP_DIR`).
    pub backup_dir: PathBuf,
    /// Least free space the data directory must have, in bytes.
    pub min_free_bytes: u64,
    /// Version of the running panel build.
    pub current_version: String,
    /// The `pg_dump` program (`NEPHOS_PG_DUMP`).
    pub pg_dump: PathBuf,
    /// PostgreSQL connection URL split into the `PG*` variables for `pg_dump`.
    pub database_url: String,
}

impl Config {
    /// Read the environment; a relative path is refused.
    pub fn from_env(database_url: String) -> Result<Self, Error> {
        let path = |name: &str, default: &str| {
            let value =
                std::env::var_os(name).map_or_else(|| PathBuf::from(default), PathBuf::from);
            if value.is_absolute() {
                Ok(value)
            } else {
                Err(Error::Config(format!("{name} must be absolute")))
            }
        };
        Ok(Self {
            data_dir: path("NEPHOS_DATA_DIR", "/var/lib/nephos")?,
            backup_dir: path("NEPHOS_BACKUP_DIR", "/backups")?,
            min_free_bytes: preflight::DEFAULT_MIN_FREE_BYTES,
            current_version: env!("CARGO_PKG_VERSION").to_owned(),
            pg_dump: path("NEPHOS_PG_DUMP", "/usr/bin/pg_dump")?,
            database_url,
        })
    }
}

/// Drive the unfinished run every 15 seconds: the agents step, the panel step,
/// then the gateways step. Errors are logged and retried.
pub async fn run(pool: PgPool, database_url: String) {
    let config = Config::from_env(database_url)
        .inspect_err(|error| tracing::error!(%error, "update run: the panel step is off"))
        .ok();
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let now = OffsetDateTime::now_utc();
        if let Err(error) = agents::tick(&pool, now).await {
            tracing::warn!(%error, "update run agents tick failed");
        }
        if let Some(config) = &config {
            let updater = panel::Updater::from_env().await;
            if let Err(error) = panel::tick(&pool, config, &updater, now).await {
                tracing::warn!(%error, "update run panel tick failed");
            }
        }
        if let Err(error) = gateways::tick(&pool, now).await {
            tracing::warn!(%error, "update run gateways tick failed");
        }
    }
}

/// A run could not be started or recorded. A failed pre-flight step is not an
/// error: it ends the run in [`STATE_FAILED`] and the returned run says why.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("update configuration: {0}")]
    Config(String),
    #[error("release {0} is unknown or not verified")]
    UnknownRelease(String),
    #[error("update run {0} is already in progress")]
    InProgress(Uuid),
    #[error("update run {0} disappeared")]
    Missing(Uuid),
    #[error("update run {id} is in state {state}, which does not allow this")]
    WrongState { id: Uuid, state: String },
    #[error("update store: {0}")]
    Store(#[from] nephos_store::Error),
    #[error("update database: {0}")]
    Database(#[from] sqlx::Error),
}

/// Start a run for a verified release and drive it through pre-flight and the
/// backup. Only one unfinished run may exist. Returns the run as stored: still
/// in `preflight` with every step passed, or `failed` with the reason in
/// `steps.error`. Nothing is changed on a failure. If an administrator stops the
/// run meanwhile, the work ends and the stopped run is returned, not an error.
pub async fn start(
    pool: &PgPool,
    config: &Config,
    target_version: &str,
    started_by: Uuid,
) -> Result<UpdateRun, Error> {
    let run = create(pool, target_version, started_by).await?;
    let mut steps = initial_steps();
    let mut last = run;
    for name in STEPS {
        let outcome = match name {
            "hosts" => preflight::hosts(pool).await,
            "disk" => preflight::disk(config),
            "protocol" => preflight::protocol(config, target_version),
            _ => backup::take(config, last.id).await,
        };
        match outcome {
            Ok(done) => set_step(&mut steps, name, "passed", done),
            Err(reason) => {
                steps["error"] = json!(format!("{name}: {}", reason.detail));
                set_step(&mut steps, name, "failed", reason);
                let now = Some(OffsetDateTime::now_utc());
                return write(pool, last.id, STATE_FAILED, &steps, now).await;
            }
        }
        last = write(pool, last.id, STATE_PREFLIGHT, &steps, None).await?;
        if last.finished_at.is_some() {
            // Stopped while this step ran: keep the stopped run, do no more work.
            return Ok(last);
        }
    }
    Ok(last)
}

/// Finish an unfinished run at an administrator's request: no host is offered
/// the agent release any more and the run ends in [`STATE_STOPPED`]. A run that
/// is already finished is refused with [`Error::WrongState`].
pub async fn stop(pool: &PgPool, id: Uuid) -> Result<UpdateRun, Error> {
    agents::locked(pool, async {
        let run = nephos_store::updates::get_run(pool, id)
            .await?
            .ok_or(Error::Missing(id))?;
        if run.finished_at.is_some() {
            return Err(Error::WrongState {
                id,
                state: run.state,
            });
        }
        let mut steps = run.steps;
        if let Some(map) = steps.as_object_mut() {
            map.remove("agent_host_id");
            map.insert("error".to_owned(), json!("stopped by an administrator"));
        }
        let now = Some(OffsetDateTime::now_utc());
        write(pool, id, STATE_STOPPED, &steps, now).await
    })
    .await
}

/// What a step reports: a message and optional extra fields.
#[derive(Debug, Clone)]
pub(crate) struct Detail {
    pub detail: String,
    pub extra: Map<String, Value>,
}

impl Detail {
    pub(crate) fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
            extra: Map::new(),
        }
    }

    pub(crate) fn with(mut self, key: &str, value: Value) -> Self {
        self.extra.insert(key.to_owned(), value);
        self
    }
}

async fn create(pool: &PgPool, target: &str, started_by: Uuid) -> Result<UpdateRun, Error> {
    let lock = PgAdvisoryLock::new(LOCK_KEY);
    let mut guard = lock.acquire(pool.acquire().await?).await?;
    let created = async {
        let verified = get_release(&mut *guard, target)
            .await?
            .is_some_and(|release| release.verified_at.is_some());
        if !verified {
            return Err(Error::UnknownRelease(target.to_owned()));
        }
        let open: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM update_runs WHERE finished_at IS NULL LIMIT 1")
                .fetch_optional(&mut *guard)
                .await?;
        if let Some(id) = open {
            return Err(Error::InProgress(id));
        }
        Ok(create_run(pool, target, started_by, STATE_PREFLIGHT, &initial_steps()).await?)
    }
    .await;
    // Release even on an error, so a refused start never holds the lock.
    guard.release_now().await?;
    created
}

fn initial_steps() -> Value {
    let mut steps = Map::new();
    for name in STEPS {
        steps.insert(name.to_owned(), json!({"state": "pending"}));
    }
    Value::Object(steps)
}

fn set_step(steps: &mut Value, name: &str, state: &str, detail: Detail) {
    let mut step = detail.extra;
    step.insert("state".to_owned(), json!(state));
    step.insert("detail".to_owned(), json!(detail.detail));
    steps[name] = Value::Object(step);
}

async fn write(
    pool: &PgPool,
    id: Uuid,
    state: &str,
    steps: &Value,
    finished_at: Option<OffsetDateTime>,
) -> Result<UpdateRun, Error> {
    match update_run(pool, id, state, steps, finished_at).await? {
        Some(run) => Ok(run),
        // No row changed: the run is gone, or already finished (stopped by an
        // administrator), and a finished run is never changed. Return it as stored.
        None => get_run(pool, id).await?.ok_or(Error::Missing(id)),
    }
}
