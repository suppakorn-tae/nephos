//! Periodic sync of VM backup jobs and retention of Nephos-marked archives.

use std::{future::Future, time::Duration};

use sqlx::PgPool;
use uuid::Uuid;

use crate::gate::ClusterGate;

/// Run schedule sync every minute, independently of backup execution in Proxmox.
pub async fn run_backup_schedules<E, F, Fut>(pool: PgPool, gate: ClusterGate, sync: F)
where
    E: std::fmt::Display,
    F: Fn(Uuid) -> Fut,
    Fut: Future<Output = Result<(), E>>,
{
    let mut ticker = tokio::time::interval(Duration::from_secs(60));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let ids = sqlx::query_scalar::<_, Uuid>(
            "select id from virtual_machines where backup_schedule_managed order by id",
        )
        .fetch_all(&pool)
        .await;
        match ids {
            Ok(ids) => {
                for id in ids {
                    if gate.is_read_only() {
                        break;
                    }
                    if let Err(error) = sync(id).await {
                        tracing::warn!(%id, %error, "VM backup schedule sync failed");
                    }
                }
            }
            Err(error) => tracing::warn!(%error, "could not load VM backup schedules"),
        }
    }
}
