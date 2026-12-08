//! Console proxy: `GET /console/{vm}` upgrades to a WebSocket that relays a
//! Virtual Machine's serial or graphical console (VM-07, VM-09, UC-05).
//!
//! The browser authenticates with its Nephos session cookie and never talks
//! to Proxmox: it never sees a ticket, a password or a host. Before anything
//! is opened, the request is checked against the Virtual Machine's project:
//!
//! - no session: `401`;
//! - not a member of the project (or no such Virtual Machine): `404`, so a
//!   Virtual Machine's existence is not revealed (ACC-01);
//! - Viewer: `403`. A console takes keyboard input, so a read-only role has
//!   no use for it; viewing it read-only is an open product question;
//! - a cross-origin browser request: `403` (WebSocket hijacking);
//! - serial requested on a Virtual Machine without one, or a Virtual
//!   Machine that is not running: `409`.
//!
//! Only [`ConsoleBackend`] reaches Proxmox. It is installed with
//! [`crate::AppState::with_console`]; without one the route answers `503`.
//! Every 30 seconds the session is checked again (still signed in, still a
//! member with write access), so signing out or removing a member ends it.

use axum::Json;
use axum::Router;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{FromRequest, Path, Query, Request, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures::future::BoxFuture;
use futures::{Sink, Stream, StreamExt};
use serde::Deserialize;
use sqlx::PgPool;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Caller, Error, ErrorView, ProjectRole, project_member};

mod relay;

#[cfg(test)]
mod tests;

/// Path of the console WebSocket.
pub const CONSOLE_PATH: &str = "/console/{vm}";

/// Which console to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ConsoleKind {
    /// A text terminal (`termproxy`); works without a network in the guest.
    Serial,
    /// The screen (`vncproxy`), shown with noVNC.
    Graphical,
}

/// Query of `GET /console/{vm}`.
#[derive(Debug, Deserialize, IntoParams)]
pub struct ConsoleQuery {
    /// `serial` (the default when the Virtual Machine has a serial port) or
    /// `graphical`.
    kind: Option<ConsoleKind>,
}

/// A message stream to Proxmox, one binary message per item.
pub trait UpstreamSocket:
    Stream<Item = std::io::Result<Vec<u8>>> + Sink<Vec<u8>, Error = std::io::Error> + Send + Unpin
{
}

impl<T> UpstreamSocket for T where
    T: Stream<Item = std::io::Result<Vec<u8>>>
        + Sink<Vec<u8>, Error = std::io::Error>
        + Send
        + Unpin
{
}

/// What the proxy presents to Proxmox to log in to one console session. It
/// stays in this process and never reaches the browser or the log.
#[derive(Clone)]
pub struct Credentials {
    /// The Proxmox user the ticket belongs to.
    pub user: String,
    /// The ticket string.
    pub ticket: String,
    /// The one-time VNC password (graphical console only).
    pub password: Option<String>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credentials(***)")
    }
}

/// A console ticket and the WebSocket it is valid on.
pub struct Upstream {
    /// How to log in on `socket`.
    pub credentials: Credentials,
    /// The connection to the node's console WebSocket.
    pub socket: Box<dyn UpstreamSocket>,
}

/// Why the backend could not open a console. The detail is logged, never
/// returned.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct BackendError(pub String);

/// The only way the console proxy reaches Proxmox (ARC-01): implemented over
/// `pve-client`, which asks for the ticket through its guards (ISO-01/02) and
/// opens the node's WebSocket.
pub trait ConsoleBackend: Send + Sync {
    /// A ticket for `vmid` and an open connection that accepts it.
    fn open(&self, vmid: u32, kind: ConsoleKind) -> BoxFuture<'_, Result<Upstream, BackendError>>;
}

/// The console sub-router. `resolve_caller` runs first so the handler sees
/// the signed-in caller, or answers `401`.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route(CONSOLE_PATH, get(open_console))
        .layer(middleware::from_fn_with_state(
            state,
            crate::auth::resolve_caller,
        ))
}

/// What the checks learned about the Virtual Machine.
#[derive(Debug, PartialEq, Eq)]
struct Target {
    project_id: Uuid,
    vmid: u32,
    kind: ConsoleKind,
}

/// Open the serial or graphical console of a Virtual Machine.
///
/// Upgrades to a WebSocket. Serial: binary frames are terminal input and
/// output, a text frame `{"type":"resize","cols":80,"rows":24}` resizes the
/// terminal. Graphical: binary frames carry RFB (noVNC), no password needed.
#[utoipa::path(
    get,
    path = "/console/{vm}",
    tag = "console",
    params(("vm" = Uuid, Path, description = "The Virtual Machine's id"), ConsoleQuery),
    responses(
        (status = 101, description = "Switching protocols: the console WebSocket"),
        (status = 401, description = "Not signed in", body = ErrorView),
        (status = 403, description = "A Viewer, or a cross-origin request", body = ErrorView),
        (status = 404, description = "No such Virtual Machine in a project you belong to", body = ErrorView),
        (status = 409, description = "The Virtual Machine is not running or has no serial console", body = ErrorView),
        (status = 502, description = "Proxmox could not open the console", body = ErrorView),
        (status = 503, description = "The console proxy is not configured", body = ErrorView),
    ),
)]
pub async fn open_console(
    State(state): State<AppState>,
    caller: Caller,
    Path(vm): Path<Uuid>,
    Query(query): Query<ConsoleQuery>,
    request: Request,
) -> Response {
    let headers = request.headers().clone();
    let target = match authorize(&state, &caller, vm, query.kind, &headers).await {
        Ok(target) => target,
        Err(response) => return response,
    };
    let Some(backend) = state.console().cloned() else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "the console is not set up");
    };
    // Only a real upgrade request goes on to ask Proxmox for a ticket.
    let upgrade = match WebSocketUpgrade::from_request(request, &state).await {
        Ok(upgrade) => upgrade,
        Err(rejection) => return rejection.into_response(),
    };
    let upstream = match backend.open(target.vmid, target.kind).await {
        Ok(upstream) => upstream,
        Err(error) => {
            tracing::warn!(vm = %vm, error = %error, "could not open the console");
            return refuse(
                StatusCode::BAD_GATEWAY,
                "the console could not be opened; try again in a moment",
            );
        }
    };
    tracing::info!(vm = %vm, user = %caller.id(), kind = ?target.kind, "console opened");
    let recheck: relay::Recheck = {
        let token_hash = caller.session_token_hash.clone();
        let (state, project_id) = (state.clone(), target.project_id);
        Box::new(move || {
            let (state, token_hash) = (state.clone(), token_hash.clone());
            Box::pin(async move { still_allowed(&state, &token_hash, project_id).await })
        })
    };
    upgrade
        .on_upgrade(move |socket| run(socket, upstream, target.kind, recheck))
        .into_response()
}

/// Runs one console session until it ends.
async fn run(socket: WebSocket, upstream: Upstream, kind: ConsoleKind, recheck: relay::Recheck) {
    let down = browser_side(socket);
    let Upstream {
        credentials,
        socket,
    } = upstream;
    let result = match kind {
        ConsoleKind::Serial => {
            relay::serial(
                down,
                socket,
                &credentials,
                relay::Timing::default(),
                recheck,
            )
            .await
        }
        ConsoleKind::Graphical => {
            relay::graphical(
                down,
                socket,
                &credentials,
                relay::Timing::default(),
                recheck,
            )
            .await
        }
    };
    if let Err(error) = result {
        tracing::info!(error = %error, "console session ended with an error");
    }
}

/// Adapts the browser's WebSocket to the relay's message types.
fn browser_side(
    socket: WebSocket,
) -> impl Stream<Item = std::io::Result<relay::Down>>
+ futures::Sink<Vec<u8>, Error = std::io::Error>
+ Unpin {
    use futures::SinkExt;
    let (sink, stream) = socket.split();
    let stream = stream.filter_map(|message| async move {
        match message {
            Ok(Message::Binary(bytes)) => Some(Ok(relay::Down::Data(bytes.to_vec()))),
            Ok(Message::Text(text)) => Some(Ok(relay::Down::Text(text.to_string()))),
            Ok(Message::Ping(_) | Message::Pong(_)) => None,
            Ok(Message::Close(_)) => None,
            Err(error) => Some(Err(std::io::Error::other(error))),
        }
    });
    let sink = sink
        .with(|bytes: Vec<u8>| async move { Ok::<_, axum::Error>(Message::Binary(bytes.into())) })
        .sink_map_err(std::io::Error::other);
    Joined {
        stream: Box::pin(stream),
        sink: Box::pin(sink),
    }
}

/// A stream and a sink glued into one duplex value.
struct Joined<St, Si> {
    stream: std::pin::Pin<Box<St>>,
    sink: std::pin::Pin<Box<Si>>,
}

impl<St: Stream, Si> Stream for Joined<St, Si> {
    type Item = St::Item;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.stream.as_mut().poll_next(cx)
    }
}

impl<St, Si: Sink<Vec<u8>, Error = std::io::Error>> Sink<Vec<u8>> for Joined<St, Si> {
    type Error = std::io::Error;

    fn poll_ready(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.sink.as_mut().poll_ready(cx)
    }

    fn start_send(mut self: std::pin::Pin<&mut Self>, item: Vec<u8>) -> Result<(), Self::Error> {
        self.sink.as_mut().start_send(item)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.sink.as_mut().poll_flush(cx)
    }

    fn poll_close(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.sink.as_mut().poll_close(cx)
    }
}

/// The checks that run before Proxmox is asked for anything.
async fn authorize(
    state: &AppState,
    caller: &Caller,
    vm: Uuid,
    requested: Option<ConsoleKind>,
    headers: &HeaderMap,
) -> Result<Target, Response> {
    let row = vm_row(state.db().pool(), vm)
        .await
        .map_err(|e| e.into_response())?;
    // Same answer for "no such Virtual Machine" and "not your project".
    let Some(row) = row else {
        return Err(Error::NotFound.into_response());
    };
    let member = project_member(state.db().pool(), caller, row.project_id)
        .await
        .map_err(|e| e.into_response())?;
    if !member.role.may_write() {
        return Err(refuse(
            StatusCode::FORBIDDEN,
            "the console takes input, which Viewers cannot give; ask a project member to open it",
        ));
    }
    if !origin_allowed(headers, state.public_url()) {
        return Err(refuse(
            StatusCode::FORBIDDEN,
            "the console must be opened from the Nephos dashboard",
        ));
    }
    if !matches!(row.power_state.as_str(), "running" | "booting") {
        return Err(refuse(
            StatusCode::CONFLICT,
            "start the Virtual Machine before opening its console",
        ));
    }
    let kind = requested.unwrap_or(if row.serial_console {
        ConsoleKind::Serial
    } else {
        ConsoleKind::Graphical
    });
    if kind == ConsoleKind::Serial && !row.serial_console {
        return Err(refuse(
            StatusCode::CONFLICT,
            "this Virtual Machine has no serial console; open the graphical console",
        ));
    }
    let vmid = u32::try_from(row.vmid)
        .map_err(|_| Error::Internal("negative vmid".to_owned()).into_response())?;
    Ok(Target {
        project_id: row.project_id,
        vmid,
        kind,
    })
}

#[derive(Debug, sqlx::FromRow)]
struct VmRow {
    project_id: Uuid,
    vmid: i32,
    serial_console: bool,
    power_state: String,
}

async fn vm_row(pool: &PgPool, vm: Uuid) -> Result<Option<VmRow>, Error> {
    sqlx::query_as(
        "select r.project_id, v.vmid, v.serial_console, v.power_state::text as power_state \
         from virtual_machines v join resources r on r.id = v.id \
         where v.id = $1 and r.deleting_at is null",
    )
    .bind(vm)
    .fetch_optional(pool)
    .await
    .map_err(|e| Error::Internal(format!("console vm lookup: {e}")))
}

/// Whether the session is still signed in and still a member with write
/// access. Any failure answers `false`: a session that cannot be confirmed
/// ends.
async fn still_allowed(state: &AppState, token_hash: &[u8], project_id: Uuid) -> bool {
    let pool = state.db().pool();
    let Ok(Some(user)) = nephos_store::users::session_user(pool, token_hash).await else {
        return false;
    };
    let caller = Caller {
        user,
        session_token_hash: token_hash.to_vec(),
    };
    matches!(
        project_member(pool, &caller, project_id).await,
        Ok(member) if member.role >= ProjectRole::Member
    )
}

/// Refuses a browser request from another origin (cross-site WebSocket
/// hijacking). A request without `Origin` is not a browser. An `Origin` must
/// match the `Host` the request came to, or the configured public URL.
fn origin_allowed(headers: &HeaderMap, public_url: Option<&str>) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Some(authority) = origin.to_str().ok().and_then(|o| {
        o.strip_prefix("https://")
            .or_else(|| o.strip_prefix("http://"))
    }) else {
        return false;
    };
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    let public = public_url.and_then(|u| {
        u.strip_prefix("https://")
            .or_else(|| u.strip_prefix("http://"))
            .map(|a| a.trim_end_matches('/'))
    });
    [host, public]
        .into_iter()
        .flatten()
        .any(|allowed| allowed.eq_ignore_ascii_case(authority))
}

fn refuse(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(ErrorView {
            error: message.to_owned(),
        }),
    )
        .into_response()
}
