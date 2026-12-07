//! Wake-ups: `LISTEN`/`NOTIFY` on the queue channel (AD-04).
//!
//! A worker does not poll the table on a short timer: it `LISTEN`s once and
//! waits for [`Queue`](super::Queue) to notify after an enqueue, a requeue or
//! a reap. [`Listener::wait`] still takes a timeout, so a missed notification
//! (the listener was reconnecting) costs one timeout, not a stuck worker.

use std::time::Duration;

use sqlx::PgPool;
use sqlx::postgres::PgListener;

use super::{Error, Result};

/// Why a wait ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    /// A notification arrived: check the queue for work.
    Notified,
    /// The timeout passed without a notification: poll the queue anyway.
    Timeout,
}

/// A dedicated connection listening on one queue channel.
#[derive(Debug)]
pub struct Listener {
    listener: PgListener,
    channel: String,
}

impl Listener {
    /// Subscribes to `channel` on a connection of its own.
    ///
    /// The subscription is in place when this returns, so a notification sent
    /// after it is not lost.
    pub async fn connect(pool: &PgPool, channel: &str) -> Result<Self> {
        let mut listener = PgListener::connect_with(pool).await?;
        listener.listen(channel).await?;
        Ok(Self {
            listener,
            channel: channel.to_owned(),
        })
    }

    /// The channel this listener watches.
    pub fn channel(&self) -> &str {
        &self.channel
    }

    /// Waits for the next notification, or for `timeout`.
    pub async fn wait(&mut self, timeout: Duration) -> Result<Wake> {
        match tokio::time::timeout(timeout, self.listener.recv()).await {
            Ok(Ok(_notification)) => Ok(Wake::Notified),
            Ok(Err(error)) => Err(Error::Sql(error)),
            Err(_elapsed) => Ok(Wake::Timeout),
        }
    }
}
