//! The event outbox and the live event bus (UX-06, AD-04).
//!
//! [`publish`] inserts a row into `event_outbox` and calls `pg_notify` in one
//! statement. Run it in the same transaction as the change: the row and the
//! notification are then delivered if and only if the change commits. The
//! notification carries only the row ID (NOTIFY payloads are limited to
//! 8000 bytes); [`EventBus`] holds one `LISTEN` connection for the whole
//! process, loads the row and fans it out to every subscribed stream. The
//! table doubles as a short replay window for `Last-Event-ID`
//! ([`fetch_after`]); [`trim_older_than`] deletes rows past it.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::postgres::PgListener;
use sqlx::{PgExecutor, PgPool};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::{OnceCell, broadcast};
use uuid::Uuid;

use crate::Result;

/// The Postgres `LISTEN/NOTIFY` channel events are announced on.
pub const CHANNEL: &str = "nephos_events";

/// Events a slow subscriber may fall behind by before it is told to resync.
const BUS_CAPACITY: usize = 1024;

/// What an event is about (`event_outbox.topic`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Topic {
    /// A resource's desired or observed state changed.
    Resource,
    /// An operation was created or changed status.
    Operation,
    /// An operation step started or finished.
    Step,
}

impl Topic {
    /// The value stored in `event_outbox.topic`.
    pub fn as_str(self) -> &'static str {
        match self {
            Topic::Resource => "resource",
            Topic::Operation => "operation",
            Topic::Step => "step",
        }
    }
}

/// An event to publish.
#[derive(Clone, Debug)]
pub struct NewEvent {
    /// The project it belongs to. `None` is a platform-wide event, shown only
    /// to viewers allowed to see those.
    pub project_id: Option<Uuid>,
    /// What it is about.
    pub topic: Topic,
    /// What changed, as JSON (IDs and the new state; the browser refetches
    /// details).
    pub payload: Value,
}

/// A stored event.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Event {
    /// Outbox row ID. Used as the SSE event ID.
    pub id: i64,
    /// The project it belongs to.
    pub project_id: Option<Uuid>,
    /// `resource`, `operation` or `step`.
    pub topic: String,
    /// What changed.
    pub payload: Value,
    /// When it was written (UTC).
    pub created_at: OffsetDateTime,
}

impl Event {
    /// The event as the JSON the stream sends (times in RFC 3339, UTC).
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "project_id": self.project_id,
            "topic": self.topic,
            "payload": self.payload,
            "created_at": self.created_at.format(&Rfc3339).unwrap_or_default(),
        })
    }
}

/// Writes the event to the outbox and announces it, in one statement. Returns
/// the event ID. `NOTIFY` is delivered when the surrounding transaction
/// commits, never if it rolls back.
pub async fn publish<'e>(db: impl PgExecutor<'e>, event: &NewEvent) -> Result<i64> {
    let (id, _): (i64, String) = sqlx::query_as(
        "WITH e AS (INSERT INTO event_outbox (project_id, topic, payload) \
                    VALUES ($1, $2, $3) RETURNING id) \
         SELECT id, pg_notify($4, id::text)::text FROM e",
    )
    .bind(event.project_id)
    .bind(event.topic.as_str())
    .bind(&event.payload)
    .bind(CHANNEL)
    .fetch_one(db)
    .await?;
    Ok(id)
}

/// One event by ID, if it is still in the outbox.
pub async fn fetch<'e>(db: impl PgExecutor<'e>, id: i64) -> Result<Option<Event>> {
    Ok(sqlx::query_as(
        "SELECT id, project_id, topic, payload, created_at FROM event_outbox WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(db)
    .await?)
}

/// Events with an ID above `after_id`, oldest first, at most `limit`. Used to
/// replay what a reconnecting stream missed (`Last-Event-ID`).
pub async fn fetch_after<'e>(
    db: impl PgExecutor<'e>,
    after_id: i64,
    limit: i64,
) -> Result<Vec<Event>> {
    Ok(sqlx::query_as(
        "SELECT id, project_id, topic, payload, created_at FROM event_outbox \
         WHERE id > $1 ORDER BY id LIMIT $2",
    )
    .bind(after_id)
    .bind(limit)
    .fetch_all(db)
    .await?)
}

/// Deletes events older than `age` (the replay window); returns how many.
pub async fn trim_older_than<'e>(db: impl PgExecutor<'e>, age: Duration) -> Result<u64> {
    let done = sqlx::query(
        "DELETE FROM event_outbox WHERE created_at < now() - make_interval(secs => $1)",
    )
    .bind(age.as_secs_f64())
    .execute(db)
    .await?;
    Ok(done.rows_affected())
}

/// One item a subscriber receives.
#[derive(Clone, Debug)]
pub enum Delivery {
    /// A new event.
    Event(Arc<Event>),
    /// The subscriber fell behind and missed events; it must refetch what it
    /// shows.
    Resync,
}

/// The process-wide fan-out of outbox events to live streams.
///
/// Cloning is cheap; clones share one `LISTEN` connection, which is opened on
/// the first [`subscribe`](Self::subscribe).
#[derive(Clone)]
pub struct EventBus {
    inner: Arc<Inner>,
}

struct Inner {
    pool: PgPool,
    tx: broadcast::Sender<Arc<Event>>,
    started: OnceCell<()>,
}

impl EventBus {
    /// A bus that listens through `pool`. Opens no connection yet.
    pub fn new(pool: PgPool) -> Self {
        let (tx, _) = broadcast::channel(BUS_CAPACITY);
        Self {
            inner: Arc::new(Inner {
                pool,
                tx,
                started: OnceCell::new(),
            }),
        }
    }

    /// Starts listening if needed and returns a receiver of every event
    /// committed from now on. When this returns, `LISTEN` is active, so an
    /// event committed afterwards is not missed.
    pub async fn subscribe(&self) -> Result<Subscription> {
        self.inner
            .started
            .get_or_try_init(|| async {
                let mut listener = PgListener::connect_with(&self.inner.pool).await?;
                listener.listen(CHANNEL).await?;
                let last: (i64,) = sqlx::query_as("SELECT coalesce(max(id), 0) FROM event_outbox")
                    .fetch_one(&self.inner.pool)
                    .await?;
                tokio::spawn(run(
                    listener,
                    self.inner.pool.clone(),
                    self.inner.tx.clone(),
                    last.0,
                ));
                Ok::<(), crate::Error>(())
            })
            .await?;
        Ok(Subscription {
            rx: self.inner.tx.subscribe(),
        })
    }
}

/// A live receiver of events.
pub struct Subscription {
    rx: broadcast::Receiver<Arc<Event>>,
}

impl Subscription {
    /// The next delivery, or `None` when the bus is gone.
    pub async fn recv(&mut self) -> Option<Delivery> {
        match self.rx.recv().await {
            Ok(event) => Some(Delivery::Event(event)),
            Err(broadcast::error::RecvError::Lagged(_)) => Some(Delivery::Resync),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }
}

/// The listener loop: turns notifications into events on the channel. When the
/// connection drops, sqlx reconnects and `try_recv` returns `None`; the loop
/// then replays what it missed from the outbox.
async fn run(
    mut listener: PgListener,
    pool: PgPool,
    tx: broadcast::Sender<Arc<Event>>,
    mut last: i64,
) {
    loop {
        match listener.try_recv().await {
            Ok(Some(note)) => {
                let Ok(id) = note.payload().parse::<i64>() else {
                    continue;
                };
                // Ignore send errors: no subscribers right now.
                if let Ok(Some(event)) = fetch(&pool, id).await {
                    last = last.max(event.id);
                    let _ = tx.send(Arc::new(event));
                }
            }
            Ok(None) => match fetch_after(&pool, last, 1000).await {
                Ok(missed) => {
                    for event in missed {
                        last = last.max(event.id);
                        let _ = tx.send(Arc::new(event));
                    }
                }
                Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
            },
            Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, TestDatabase};

    fn event(project: Option<Uuid>) -> NewEvent {
        NewEvent {
            project_id: project,
            topic: Topic::Resource,
            payload: json!({"kind": "virtual_machine", "state": "running"}),
        }
    }

    async fn next_event(sub: &mut Subscription) -> Arc<Event> {
        let got = tokio::time::timeout(Duration::from_secs(1), sub.recv())
            .await
            .expect("delivered within 1 s");
        match got {
            Some(Delivery::Event(e)) => e,
            other => panic!("expected an event, got {other:?}"),
        }
    }

    /// A project row, so the outbox FK holds.
    async fn project(db: &Database) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO projects (id, name) VALUES ($1, $2)")
            .bind(id)
            .bind(format!("p{}", &id.simple().to_string()[12..]))
            .execute(db.pool())
            .await
            .expect("project");
        id
    }

    #[tokio::test]
    async fn two_subscribers_see_the_same_event_within_a_second() {
        let Ok(test) = TestDatabase::new().await else {
            eprintln!("no test Postgres");
            return;
        };
        let db = Database::connect(test.url()).await.expect("connect");
        let bus = EventBus::new(db.pool().clone());
        let mut a = bus.subscribe().await.expect("a");
        let mut b = bus.subscribe().await.expect("b");

        let p = project(&db).await;
        let id = publish(db.pool(), &event(Some(p))).await.expect("publish");

        for sub in [&mut a, &mut b] {
            let got = next_event(sub).await;
            assert_eq!(got.id, id);
            assert_eq!(got.project_id, Some(p));
            assert_eq!(got.topic, "resource");
            assert_eq!(got.payload["state"], "running");
        }
    }

    #[tokio::test]
    async fn rolled_back_event_is_never_delivered() {
        let Ok(test) = TestDatabase::new().await else {
            eprintln!("no test Postgres");
            return;
        };
        let db = Database::connect(test.url()).await.expect("connect");
        let bus = EventBus::new(db.pool().clone());
        let mut sub = bus.subscribe().await.expect("sub");

        let mut tx = db.pool().begin().await.expect("begin");
        publish(&mut *tx, &event(None)).await.expect("publish");
        tx.rollback().await.expect("rollback");
        let committed = publish(db.pool(), &event(None)).await.expect("publish");

        // The first thing delivered is the committed event.
        assert_eq!(next_event(&mut sub).await.id, committed);
        assert!(
            fetch_after(db.pool(), 0, 10)
                .await
                .expect("list")
                .iter()
                .all(|e| e.id == committed)
        );
    }

    #[tokio::test]
    async fn replays_after_an_id_and_trims_old_rows() {
        let Ok(test) = TestDatabase::new().await else {
            eprintln!("no test Postgres");
            return;
        };
        let db = Database::connect(test.url()).await.expect("connect");
        let first = publish(db.pool(), &event(None)).await.expect("first");
        let second = publish(db.pool(), &event(None)).await.expect("second");
        let third = publish(db.pool(), &event(None)).await.expect("third");

        let missed = fetch_after(db.pool(), first, 10).await.expect("replay");
        let ids: Vec<i64> = missed.iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![second, third], "oldest first, after the given ID");

        sqlx::query(
            "UPDATE event_outbox SET created_at = now() - interval '2 hours' WHERE id = $1",
        )
        .bind(first)
        .execute(db.pool())
        .await
        .expect("age one row");
        let removed = trim_older_than(db.pool(), Duration::from_secs(3600))
            .await
            .expect("trim");
        assert_eq!(removed, 1);
        assert!(fetch(db.pool(), first).await.expect("fetch").is_none());
        assert!(fetch(db.pool(), second).await.expect("fetch").is_some());
    }
}
