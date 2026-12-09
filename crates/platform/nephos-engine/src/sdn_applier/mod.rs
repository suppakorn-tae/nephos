//! The one batched SDN applier (AD-05): Proxmox applies SDN cluster-wide, so
//! providers only stage edits and take a ticket (`nephos_store::sdn_apply`);
//! this applies once for everything requested and records how far it got.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nephos_store::sdn_apply;
use pve_client::PveClient;
use sqlx::PgPool;
use tracing::warn;

/// Debounce: after the last request, wait this long before applying.
pub const DEBOUNCE: Duration = Duration::from_secs(3);
/// Ceiling: apply even while requests keep coming once this has elapsed.
pub const MAX_WAIT: Duration = Duration::from_secs(15);
/// Backoff after a failed apply before another apply is attempted.
pub const RETRY: Duration = Duration::from_secs(10);
/// How often `run` ticks.
pub const TICK: Duration = Duration::from_secs(1);

/// Where an apply task stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskState {
    /// The task is still running on the cluster.
    Running,
    /// The task finished OK.
    Done,
    /// The task failed with `error`.
    Failed(String),
}

/// The two Proxmox calls the applier needs (ARC-01: real impl is PveClient).
#[async_trait]
pub trait ClusterSdn: Send + Sync {
    /// `PUT /cluster/sdn`: apply everything staged. Returns the task UPID.
    async fn apply(&self) -> Result<String, String>;
    /// How the task `upid` stands. An `Err` means we couldn't ask.
    async fn task_state(&self, upid: &str) -> Result<TaskState, String>;
}

#[async_trait]
impl ClusterSdn for PveClient {
    async fn apply(&self) -> Result<String, String> {
        self.apply_sdn()
            .await
            .map(|upid| upid.to_string())
            .map_err(|e| e.to_string())
    }

    async fn task_state(&self, upid: &str) -> Result<TaskState, String> {
        let upid = pve_client::Upid::parse(upid).map_err(|e| e.to_string())?;
        let st = self.task_status(&upid).await.map_err(|e| e.to_string())?;
        if st.status != "stopped" {
            return Ok(TaskState::Running);
        }
        let exit = st.exitstatus.unwrap_or_default();
        Ok(if exit == "OK" || exit.starts_with("WARNINGS") {
            TaskState::Done
        } else {
            TaskState::Failed(exit)
        })
    }
}

/// Where one tick left the apply.
#[derive(Debug, PartialEq, Eq)]
pub enum Tick {
    /// Nothing to do.
    Idle,
    /// Another worker holds the row lock.
    Busy,
    /// An apply for `seq` was started.
    Started { seq: i64 },
    /// The running apply is still running.
    StillRunning,
    /// The running apply finished: `applied_seq` now covers `seq`.
    Applied { seq: i64 },
    /// An apply failed with `error`.
    Failed { error: String },
}

/// Result of one tick: the observed `Tick`, or an infrastructure error.
type TickResult = Result<Tick, Box<dyn std::error::Error + Send + Sync>>;

/// The one batched SDN applier.
///
/// One pass (`tick`) runs in a single transaction holding the `sdn_apply`
/// row lock, so two workers never apply at once.
pub struct SdnApplier {
    pool: PgPool,
    sdn: Arc<dyn ClusterSdn>,
}

impl SdnApplier {
    pub fn new(pool: PgPool, sdn: Arc<dyn ClusterSdn>) -> Self {
        Self { pool, sdn }
    }

    /// One pass, in one transaction holding the row lock.
    pub async fn tick(&self) -> TickResult {
        let mut tx = self.pool.begin().await?;
        let Some(row) = sdn_apply::lock(&mut tx).await? else {
            tx.commit().await?;
            return Ok(Tick::Busy);
        };

        if let Some((seq, upid)) = row.running {
            match self.sdn.task_state(&upid).await {
                Ok(TaskState::Running) | Err(_) => {
                    tx.commit().await?;
                    return Ok(Tick::StillRunning);
                }
                Ok(TaskState::Done) => {
                    sdn_apply::record_done(&mut tx).await?;
                    tx.commit().await?;
                    return Ok(Tick::Applied { seq });
                }
                Ok(TaskState::Failed(error)) => {
                    sdn_apply::record_failed(&mut tx, &error, RETRY).await?;
                    tx.commit().await?;
                    warn!(%error, "SDN apply failed");
                    return Ok(Tick::Failed { error });
                }
            }
        }

        if row.requested_seq > row.applied_seq
            && !row.retry_blocked
            && (row.quiet_for_secs >= DEBOUNCE.as_secs_f64()
                || row.pending_for_secs >= MAX_WAIT.as_secs_f64())
        {
            match self.sdn.apply().await {
                Ok(upid) => {
                    sdn_apply::record_started(&mut tx, row.requested_seq, &upid).await?;
                    tx.commit().await?;
                    return Ok(Tick::Started {
                        seq: row.requested_seq,
                    });
                }
                Err(error) => {
                    sdn_apply::record_failed(&mut tx, &error, RETRY).await?;
                    tx.commit().await?;
                    return Ok(Tick::Failed { error });
                }
            }
        }

        tx.commit().await?;
        Ok(Tick::Idle)
    }

    /// `tick` every `TICK` forever; errors are logged with `warn!` and the
    /// loop goes on.
    pub async fn run(self) {
        let mut ticker = tokio::time::interval(TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if let Err(error) = self.tick().await {
                warn!(%error, "SDN applier tick failed");
            }
        }
    }
}

#[cfg(test)]
mod tests;
