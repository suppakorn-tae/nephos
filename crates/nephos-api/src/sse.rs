//! `GET /api/events`: the live Server-Sent Events stream (UX-06, AD-04).
//!
//! Every change writes an outbox event in its own transaction (see
//! `nephos_store::events`); one process-wide listener fans them out here.
//! Each stream sends only events for projects the viewer can see.
//!
//! # The visibility seam
//!
//! Authentication (#15) and authorisation (#17) do not exist yet, so this
//! module does not decide who may see what. Whatever sits in front of the
//! route must put a [`Visibility`] into the request extensions. A request
//! without one is refused with `401`: the stream fails closed. Swapping in the
//! real answer later is one line in the auth layer; nothing here changes.

use std::collections::{HashSet, VecDeque};
use std::convert::Infallible;

use axum::Extension;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures::Stream;
use nephos_store::events::{self, Delivery, Event, Subscription};
use serde::Deserialize;
use uuid::Uuid;

use crate::AppState;

/// Path of the event stream.
pub const EVENTS_PATH: &str = "/api/events";

/// How many missed events a reconnecting stream replays at most.
const REPLAY_LIMIT: i64 = 500;

/// Which events a viewer may receive. Built by the authorisation layer from
/// the viewer's project memberships and role.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Visibility {
    projects: HashSet<Uuid>,
    platform: bool,
}

impl Visibility {
    /// A viewer who can see exactly these projects (no platform events).
    pub fn projects(projects: impl IntoIterator<Item = Uuid>) -> Self {
        Self {
            projects: projects.into_iter().collect(),
            platform: false,
        }
    }

    /// Also lets the viewer see platform-wide events (those without a
    /// project), e.g. an administrator.
    pub fn with_platform_events(mut self) -> Self {
        self.platform = true;
        self
    }

    /// Whether an event of `project` (`None` = platform-wide) may be seen.
    pub fn allows(&self, project: Option<Uuid>) -> bool {
        match project {
            Some(id) => self.projects.contains(&id),
            None => self.platform,
        }
    }
}

/// Query of `GET /api/events`.
#[derive(Debug, Deserialize)]
pub struct EventsQuery {
    /// Only events of this project (must be one the viewer can see).
    project: Option<Uuid>,
}

/// `GET /api/events`: a Server-Sent Events stream.
///
/// Each event has `id` (the outbox ID), `event` (`resource`, `operation` or
/// `step`) and a JSON `data` body. A client that reconnects with
/// `Last-Event-ID` first receives what it missed. A `resync` event means the
/// client fell behind and must refetch what it shows.
#[utoipa::path(
    get,
    path = "/api/events",
    tag = "events",
    params(
        ("project" = Option<String>, Query, format = Uuid,
            description = "Only events of this project; it must be one the viewer can see."),
        ("Last-Event-ID" = Option<i64>, Header,
            description = "The ID of the last event the client received; a reconnecting client first receives what it missed.")
    ),
    responses(
        (status = 200, description = "A Server-Sent Events stream: `id` is the outbox ID, `event` is `resource`, `operation`, `step` or `resync`, and `data` is a JSON body",
            content_type = "text/event-stream", body = String),
        (status = 401, description = "The request carries no sign-in"),
        (status = 403, description = "The viewer cannot see the requested project"),
        (status = 503, description = "The event bus or the database is not reachable")
    )
)]
pub async fn events(
    State(state): State<AppState>,
    visibility: Option<Extension<Visibility>>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(Extension(visibility)) = visibility else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let Some(project) = query.project
        && !visibility.allows(Some(project))
    {
        return StatusCode::FORBIDDEN.into_response();
    }

    // Subscribe before reading the replay so nothing falls in the gap; the
    // replayed IDs are skipped when they arrive live too.
    let Ok(subscription) = state.events().subscribe().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let replay = match last_event_id(&headers) {
        Some(after) => match events::fetch_after(state.db().pool(), after, REPLAY_LIMIT).await {
            Ok(missed) => missed,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        },
        None => Vec::new(),
    };

    let stream = event_stream(subscription, replay, visibility, query.project);
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

fn last_event_id(headers: &HeaderMap) -> Option<i64> {
    headers
        .get("last-event-id")?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

struct StreamState {
    subscription: Subscription,
    replay: VecDeque<Event>,
    replayed: HashSet<i64>,
    visibility: Visibility,
    project: Option<Uuid>,
}

impl StreamState {
    fn wanted(&self, event: &Event) -> bool {
        self.visibility.allows(event.project_id)
            && self.project.is_none_or(|p| event.project_id == Some(p))
    }
}

fn event_stream(
    subscription: Subscription,
    replay: Vec<Event>,
    visibility: Visibility,
    project: Option<Uuid>,
) -> impl Stream<Item = Result<SseEvent, Infallible>> {
    let state = StreamState {
        subscription,
        replayed: replay.iter().map(|e| e.id).collect(),
        replay: replay.into(),
        visibility,
        project,
    };
    futures::stream::unfold(state, |mut st| async move {
        loop {
            let event = if let Some(event) = st.replay.pop_front() {
                event
            } else {
                match st.subscription.recv().await? {
                    Delivery::Event(event) => {
                        if st.replayed.remove(&event.id) {
                            continue;
                        }
                        (*event).clone()
                    }
                    Delivery::Resync => {
                        return Some((Ok(SseEvent::default().event("resync").data("{}")), st));
                    }
                }
            };
            if !st.wanted(&event) {
                continue;
            }
            if let Ok(frame) = SseEvent::default()
                .id(event.id.to_string())
                .event(event.topic.clone())
                .json_data(event.to_json())
            {
                return Some((Ok(frame), st));
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::Request;
    use futures::StreamExt;
    use nephos_store::events::{NewEvent, Topic, publish};
    use nephos_store::{Database, TestDatabase};
    use tower::ServiceExt;

    use super::*;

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

    async fn emit(db: &Database, project: Option<Uuid>, what: &str) {
        publish(
            db.pool(),
            &NewEvent {
                project_id: project,
                topic: Topic::Resource,
                payload: serde_json::json!({ "what": what }),
            },
        )
        .await
        .expect("publish");
    }

    /// Opens the stream as `visibility` and returns its body chunks.
    async fn open(
        state: &AppState,
        visibility: Option<Visibility>,
        uri: &str,
        last_event_id: Option<&str>,
    ) -> (StatusCode, impl Stream<Item = String> + use<>) {
        let mut app = crate::router(state.clone());
        if let Some(v) = visibility {
            app = app.layer(Extension(v));
        }
        let mut req = Request::builder().uri(uri);
        if let Some(id) = last_event_id {
            req = req.header("last-event-id", id);
        }
        let res = app
            .oneshot(req.body(Body::empty()).expect("request"))
            .await
            .expect("response");
        let status = res.status();
        let chunks = res
            .into_body()
            .into_data_stream()
            .map(|c| String::from_utf8_lossy(&c.expect("chunk")).into_owned());
        (status, chunks)
    }

    /// Reads chunks until `n` data frames arrived or `wait` passed.
    async fn data_frames(
        stream: &mut (impl Stream<Item = String> + Unpin),
        n: usize,
        wait: Duration,
    ) -> Vec<String> {
        let mut seen = Vec::new();
        let _ = tokio::time::timeout(wait, async {
            while let Some(chunk) = stream.next().await {
                seen.extend(
                    chunk
                        .lines()
                        .filter_map(|l| l.strip_prefix("data:"))
                        .map(|d| d.trim().to_owned()),
                );
                if seen.len() >= n {
                    break;
                }
            }
        })
        .await;
        seen
    }

    #[test]
    fn visibility_is_closed_by_default() {
        let p = Uuid::now_v7();
        assert!(!Visibility::default().allows(Some(p)));
        assert!(!Visibility::default().allows(None));
        let v = Visibility::projects([p]);
        assert!(v.allows(Some(p)));
        assert!(!v.allows(Some(Uuid::now_v7())));
        assert!(!v.allows(None), "platform events need an explicit grant");
        assert!(v.with_platform_events().allows(None));
    }

    #[tokio::test]
    async fn refuses_a_request_without_visibility() {
        let Ok(test) = TestDatabase::new().await else {
            eprintln!("no test Postgres");
            return;
        };
        let db = Database::connect(test.url()).await.expect("connect");
        let state = AppState::new(db.clone());
        let (status, _) = open(&state, None, EVENTS_PATH, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn refuses_a_project_the_viewer_cannot_see() {
        let Ok(test) = TestDatabase::new().await else {
            eprintln!("no test Postgres");
            return;
        };
        let db = Database::connect(test.url()).await.expect("connect");
        let state = AppState::new(db.clone());
        let mine = project(&db).await;
        let other = project(&db).await;
        let uri = format!("{EVENTS_PATH}?project={other}");
        let (status, _) = open(&state, Some(Visibility::projects([mine])), &uri, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_user_never_receives_events_of_projects_they_cannot_see() {
        let Ok(test) = TestDatabase::new().await else {
            eprintln!("no test Postgres");
            return;
        };
        let db = Database::connect(test.url()).await.expect("connect");
        let state = AppState::new(db.clone());
        let mine = project(&db).await;
        let other = project(&db).await;

        let (status, mut stream) = open(
            &state,
            Some(Visibility::projects([mine])),
            EVENTS_PATH,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        emit(&db, Some(other), "secret-other").await;
        emit(&db, None, "secret-platform").await;
        emit(&db, Some(mine), "visible").await;

        let frames = data_frames(&mut stream, 1, Duration::from_secs(2)).await;
        assert_eq!(frames.len(), 1, "only the visible event: {frames:?}");
        assert!(frames[0].contains("visible"));
        // Nothing else, even after waiting.
        let more = data_frames(&mut stream, 1, Duration::from_millis(300)).await;
        assert!(more.is_empty(), "leaked: {more:?}");
    }

    #[tokio::test]
    async fn two_browsers_see_the_same_change_within_a_second() {
        let Ok(test) = TestDatabase::new().await else {
            eprintln!("no test Postgres");
            return;
        };
        let db = Database::connect(test.url()).await.expect("connect");
        let state = AppState::new(db.clone());
        let p = project(&db).await;
        let (_, mut a) = open(&state, Some(Visibility::projects([p])), EVENTS_PATH, None).await;
        let (_, mut b) = open(&state, Some(Visibility::projects([p])), EVENTS_PATH, None).await;

        emit(&db, Some(p), "vm-running").await;

        for stream in [&mut a, &mut b] {
            let frames = data_frames(stream, 1, Duration::from_secs(1)).await;
            assert_eq!(frames.len(), 1);
            assert!(frames[0].contains("vm-running"));
        }
    }

    #[tokio::test]
    async fn project_filter_and_replay_after_last_event_id() {
        let Ok(test) = TestDatabase::new().await else {
            eprintln!("no test Postgres");
            return;
        };
        let db = Database::connect(test.url()).await.expect("connect");
        let state = AppState::new(db.clone());
        let a = project(&db).await;
        let b = project(&db).await;
        let viewer = Visibility::projects([a, b]);

        emit(&db, Some(a), "old").await;
        let first: (i64,) = sqlx::query_as("SELECT max(id) FROM event_outbox")
            .fetch_one(db.pool())
            .await
            .expect("id");
        emit(&db, Some(b), "missed-b").await;
        emit(&db, Some(a), "missed-a").await;

        // Reconnect after `old`, only project `a`: replays only `missed-a`.
        let uri = format!("{EVENTS_PATH}?project={a}");
        let (_, mut stream) = open(&state, Some(viewer), &uri, Some(&first.0.to_string())).await;
        let frames = data_frames(&mut stream, 1, Duration::from_secs(2)).await;
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert!(frames[0].contains("missed-a"));

        emit(&db, Some(b), "live-b").await;
        emit(&db, Some(a), "live-a").await;
        let frames = data_frames(&mut stream, 1, Duration::from_secs(2)).await;
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert!(frames[0].contains("live-a"));
    }
}
