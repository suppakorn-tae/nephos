//! Cluster gate: pauses mutating jobs while Proxmox has no quorum (NFR-06, R-03).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use pve_client::PveClient;

/// Why a job waits while the cluster is read-only.
pub const READ_ONLY_REASON: &str = "cluster is read-only";

/// How long a paused job waits before it looks at the gate again.
pub const RECHECK_AFTER: Duration = Duration::from_secs(10);

/// How often the gate asks Proxmox for the cluster status.
pub const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// The quorum could not be read.
#[derive(Debug, thiserror::Error)]
#[error("cannot read the cluster status: {0}")]
pub struct SourceError(pub String);

/// Where the gate reads quorum from.
#[async_trait]
pub trait QuorumSource: Send + Sync {
    /// Whether the cluster currently has quorum.
    async fn quorate(&self) -> Result<bool, SourceError>;
}

#[async_trait]
impl QuorumSource for PveClient {
    async fn quorate(&self) -> Result<bool, SourceError> {
        self.cluster_status()
            .await
            .map(|status| status.quorate)
            .map_err(|e| SourceError(e.to_string()))
    }
}

/// Shared flag that says whether the cluster is read-only.
///
/// Clones share one state. It starts open: a fresh engine does not block work
/// before the first poll.
#[derive(Debug, Clone, Default)]
pub struct ClusterGate {
    read_only: Arc<AtomicBool>,
}

impl ClusterGate {
    /// A gate that lets work through until a poll says otherwise.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether mutating jobs must wait.
    pub fn is_read_only(&self) -> bool {
        self.read_only.load(Ordering::Relaxed)
    }

    /// Records the latest quorum reading.
    pub fn set_quorate(&self, quorate: bool) {
        let was = self.read_only.swap(!quorate, Ordering::Relaxed);
        match (was, quorate) {
            (false, false) => tracing::warn!("cluster lost quorum; mutating jobs are paused"),
            (true, true) => tracing::info!("cluster has quorum again; jobs resume"),
            _ => {}
        }
    }

    /// Reads quorum once. When Proxmox cannot be read the last state stays:
    /// an unreachable API is not the same as a lost quorum, and the jobs
    /// already back off on their own.
    pub async fn poll_once(&self, source: &dyn QuorumSource) {
        match source.quorate().await {
            Ok(quorate) => self.set_quorate(quorate),
            Err(error) => tracing::warn!(%error, "cluster gate could not read quorum"),
        }
    }

    /// Polls `source` every `interval` until the task is dropped.
    pub async fn run(&self, source: Arc<dyn QuorumSource>, interval: Duration) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            self.poll_once(source.as_ref()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct Fake(Mutex<Result<bool, String>>);

    impl Fake {
        fn set(&self, v: Result<bool, String>) {
            *self.0.lock().expect("lock") = v;
        }
    }

    #[async_trait]
    impl QuorumSource for Fake {
        async fn quorate(&self) -> Result<bool, SourceError> {
            self.0.lock().expect("lock").clone().map_err(SourceError)
        }
    }

    #[tokio::test]
    async fn pauses_on_quorum_loss_and_resumes_on_its_own() {
        let gate = ClusterGate::new();
        let source = Fake(Mutex::new(Ok(true)));
        gate.poll_once(&source).await;
        assert!(!gate.is_read_only());

        source.set(Ok(false));
        gate.poll_once(&source).await;
        assert!(gate.is_read_only());
        gate.poll_once(&source).await;
        assert!(gate.is_read_only(), "polling twice changes nothing");

        source.set(Ok(true));
        gate.poll_once(&source).await;
        assert!(!gate.is_read_only());
    }

    #[tokio::test]
    async fn an_unreadable_cluster_keeps_the_last_state() {
        let gate = ClusterGate::new();
        let source = Fake(Mutex::new(Ok(false)));
        gate.poll_once(&source).await;
        source.set(Err("timeout".into()));
        gate.poll_once(&source).await;
        assert!(gate.is_read_only());
    }

    #[tokio::test]
    async fn clones_share_state() {
        let gate = ClusterGate::new();
        let other = gate.clone();
        gate.set_quorate(false);
        assert!(other.is_read_only());
    }
}
