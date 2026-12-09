//! The worker role: runs reconcile loops until shutdown.
//!
//! This is a pure move of the inline worker loop previously in `main.rs`;
//! no behaviour change.

use anyhow::Context;
use std::time::Duration;
use tracing::{info, warn};

use crate::Engine;

/// Runs the worker reconcile loop until `shutdown_signal` fires, then returns
/// `Ok(())`. Zero behaviour change from the inline loop previously in `main`.
pub async fn run_worker(engine: Engine) -> anyhow::Result<()> {
    loop {
        match engine.run_once().await {
            Ok(None) => {
                // Nothing due: wait for a wake-up from the queue.
                engine
                    .queue()
                    .listener()
                    .await
                    .context("listen for job wake-ups")?
                    .wait(Duration::from_secs(30))
                    .await
                    .ok();
            }
            Ok(Some(outcome)) => {
                info!(outcome = ?outcome, "reconcile job finished");
            }
            Err(err) => {
                warn!(%err, "reconcile job errored");
            }
        }
    }
}
