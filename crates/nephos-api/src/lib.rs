//! Axum HTTP API, auth, sessions, roles, OpenAPI (utoipa), SSE, console proxy.
//!
//! This crate owns the HTTP surface: the routes, the state they share and the
//! OpenAPI document the dashboard's client is generated from. `nephos serve`
//! mounts [`router`]; `nephos openapi` prints [`openapi`].

pub mod config;
pub mod health;
pub mod sse;

use axum::Router;
use axum::routing::get;
use nephos_store::Database;
use nephos_store::events::EventBus;
use utoipa::OpenApi;

pub use config::{Config, ConfigError, Role};

/// State shared by every route.
///
/// It is cheap to clone (the database pool is shared) and grows as more
/// handles land (the job engine, the Proxmox client). Routes take only the
/// handles they need.
#[derive(Clone)]
pub struct AppState {
    db: Database,
    events: EventBus,
}

impl AppState {
    /// Wraps the database (PostgreSQL is the queue and the source of truth,
    /// AD-04) in state the router can share.
    pub fn new(db: Database) -> Self {
        let events = EventBus::new(db.pool().clone());
        Self { db, events }
    }

    /// The database handle.
    pub fn db(&self) -> &Database {
        &self.db
    }

    /// The live event bus behind `GET /api/events` (UX-06).
    pub fn events(&self) -> &EventBus {
        &self.events
    }
}

/// Builds the API router.
///
/// `GET /healthz` answers without touching the state; `GET /readyz` checks
/// the database. Later issues add their routes here.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route(health::HEALTHZ_PATH, get(health::healthz))
        .route(health::READYZ_PATH, get(health::readyz))
        .route(sse::EVENTS_PATH, get(sse::events))
        .with_state(state)
}

/// The OpenAPI 3.1 document for the public API.
///
/// Later issues add their handlers to `paths(...)`; the schema components
/// they use are collected automatically.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "Nephos API",
        version = env!("CARGO_PKG_VERSION"),
        description = "The public API the Nephos dashboard and CLI are built on.",
        license(
            name = "PolyForm Shield License 1.0.0",
            url = "https://polyformproject.org/licenses/shield/1.0.0"
        )
    ),
    paths(health::healthz, health::readyz),
    components(schemas(health::Ready))
)]
pub struct ApiDoc;

/// The generated OpenAPI document, ready to serialize.
///
/// ```no_run
/// let json = nephos_api::openapi().to_pretty_json().expect("serialize");
/// println!("{json}");
/// ```
pub fn openapi() -> utoipa::openapi::OpenApi {
    ApiDoc::openapi()
}
