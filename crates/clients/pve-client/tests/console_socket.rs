//! The console WebSocket (VM-07): the guard refuses a non-Nephos VMID before
//! anything connects, frames round-trip, and the ticket never leaks into
//! `Debug` output or logs.
//!
//! The fake server here answers the API *and* upgrades the `vncwebsocket`
//! path on the same port, because `open_console` derives the WebSocket URL
//! from the client's base URL. (`tests/common` is HTTP-only and shared.)

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures::{SinkExt, StreamExt};
use pve_client::{Config, Error, GuardViolation, PveClient};
use serde_json::{Value, json};

const TAG: &str = "nephos-managed";
const SECRET: &str = "00000000-1111-2222-3333-444444444444";
/// The ticket the fake `vncproxy` hands out. The distinctive part (`super-
/// secret`) must never appear in `Debug` output or a log line.
const TICKET: &str = "PVEVNC:super-secret-ticket";
const WS_PATH: &str = "/api2/json/nodes/node-1/qemu/10001/vncwebsocket";

// ---- the fake Proxmox server: canned API answers + an echoing console ----

/// Canned answers per `(method, path)`, wrapped in `{"data": ...}`.
type Answers = HashMap<(String, String), VecDeque<Value>>;

#[derive(Clone, Default)]
struct Shared {
    /// `(method, path)` of every API request, in order.
    api_log: Arc<Mutex<Vec<(String, String)>>>,
    /// `(path, query, authorization)` of every WebSocket upgrade the fake saw.
    ws_log: Arc<Mutex<Vec<(String, String, String)>>>,
    routes: Arc<Mutex<Answers>>,
}

async fn api_handler(State(s): State<Shared>, method: Method, uri: Uri) -> Response {
    // Routes are registered without the API prefix, as in `tests/common`.
    let path = uri
        .path()
        .strip_prefix("/api2/json")
        .unwrap_or(uri.path())
        .to_owned();
    s.api_log
        .lock()
        .unwrap()
        .push((method.to_string(), path.clone()));
    let mut routes = s.routes.lock().unwrap();
    match routes.get_mut(&(method.to_string(), path.clone())) {
        Some(answers) => {
            // the last answer sticks
            let data = if answers.len() > 1 {
                answers.pop_front().unwrap()
            } else {
                answers.front().cloned().unwrap()
            };
            (StatusCode::OK, axum::Json(json!({"data": data}))).into_response()
        }
        None => (
            StatusCode::NOT_IMPLEMENTED,
            axum::Json(json!({"message": format!("fake has no route for {method} {path}")})),
        )
            .into_response(),
    }
}

async fn ws_handler(
    State(s): State<Shared>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    s.ws_log.lock().unwrap().push((
        uri.path().to_owned(),
        uri.query().unwrap_or_default().to_owned(),
        headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned(),
    ));
    ws.on_upgrade(echo)
}

/// Stands in for the node's console relay: a text banner, a ping (answered
/// inside tungstenite, never surfaced as data), then every message echoed
/// back.
async fn echo(mut socket: WebSocket) {
    let _ = socket.send(WsMessage::Text("ready".into())).await;
    let _ = socket.send(WsMessage::Ping("ping".into())).await;
    while let Some(Ok(msg)) = socket.recv().await {
        let reply = match msg {
            WsMessage::Binary(data) => WsMessage::Binary(data),
            WsMessage::Text(text) => WsMessage::Text(text),
            WsMessage::Close(frame) => {
                let _ = socket.send(WsMessage::Close(frame)).await;
                break;
            }
            // Pong and anything else: nothing to echo.
            _ => continue,
        };
        if socket.send(reply).await.is_err() {
            break;
        }
    }
}

struct TestServer {
    url: String,
    shared: Shared,
}

impl TestServer {
    async fn start() -> Self {
        let shared = Shared::default();
        let app = Router::new()
            .route(
                "/api2/json/nodes/{node}/qemu/{vmid}/vncwebsocket",
                get(ws_handler),
            )
            .fallback(api_handler)
            .with_state(shared.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        TestServer { url, shared }
    }

    fn client(&self) -> PveClient {
        PveClient::new(Config::new(&self.url, "nephos@pve!panel", SECRET).unwrap()).unwrap()
    }

    /// Answer `method path` with `data`, wrapped like Proxmox does.
    fn on(&self, method: &str, path: &str, data: Value) -> &Self {
        self.shared
            .routes
            .lock()
            .unwrap()
            .insert((method.into(), path.into()), VecDeque::from([data]));
        self
    }

    /// A Nephos VM 10001: in the pool, tagged, with a `vncproxy` ticket.
    fn nephos_vm(&self) -> &Self {
        self.on(
            "GET",
            "/pools/nephos",
            json!({"members": [
                {"id": "qemu/10001", "type": "qemu", "vmid": 10001, "node": "node-1"}
            ]}),
        )
        .on(
            "GET",
            "/nodes/node-1/qemu/10001/config",
            json!({"name": "vm-10001", "cores": 2, "tags": TAG}),
        )
        .on(
            "POST",
            "/nodes/node-1/qemu/10001/vncproxy",
            json!({"user": "nephos@pve!panel", "ticket": TICKET, "port": 5900}),
        )
    }

    fn api_log(&self) -> Vec<(String, String)> {
        self.shared.api_log.lock().unwrap().clone()
    }

    fn ws_log(&self) -> Vec<(String, String, String)> {
        self.shared.ws_log.lock().unwrap().clone()
    }
}

// ---- the tests ------------------------------------------------------------

#[tokio::test]
async fn non_nephos_vmid_is_refused_before_any_connect() {
    let f = TestServer::start().await;
    f.nephos_vm();
    // 10002 exists on the node but is nobody's: not in the pool, no tag.
    f.on(
        "GET",
        "/nodes/node-1/qemu/10002/config",
        json!({"name": "vm-10002"}),
    );
    let c = f.client();
    let ticket = c.vnc_ticket(10001).await.unwrap();

    let err = c.open_console(10002, &ticket).await.unwrap_err();
    assert!(matches!(
        err,
        Error::Guard(GuardViolation::NotInPool { vmid: 10002, .. })
    ));
    // The guard refused before anything was opened: no WebSocket upgrade...
    assert!(f.ws_log().is_empty());
    // ...and the refused VM was never even read (the pool read comes first).
    assert!(!f.api_log().iter().any(|(_, path)| path.contains("10002")));
}

#[tokio::test]
async fn frames_round_trip() {
    let f = TestServer::start().await;
    f.nephos_vm();
    let c = f.client();
    let ticket = c.vnc_ticket(10001).await.unwrap();
    let mut socket = c.open_console(10001, &ticket).await.unwrap();

    // The upgrade carried the API token and the ticket in the query.
    let (path, query, auth) = &f.ws_log()[0];
    assert_eq!(path, WS_PATH);
    assert!(query.contains("port=5900"), "{query}");
    assert!(query.contains("vncticket=PVEVNC%3A"), "{query}");
    assert_eq!(
        auth,
        &format!("PVEAPIToken=nephos@pve!panel={SECRET}"),
        "the console socket authenticates like the HTTP calls"
    );

    // The banner is a text frame: passed on as its bytes.
    let banner = socket.next().await.unwrap().unwrap();
    assert_eq!(banner, b"ready");

    // A binary frame round-trips. The ping in between is answered inside
    // tungstenite and never surfaces as data.
    socket.send(b"hello".to_vec()).await.unwrap();
    socket.flush().await.unwrap();
    let echoed = socket.next().await.unwrap().unwrap();
    assert_eq!(echoed, b"hello");
}

#[test]
fn ticket_is_not_in_debug_or_logs() {
    // A dedicated thread: `set_default` is thread-local and must not clash
    // with whatever else runs on a libtest worker thread.
    let (debug, lines) = std::thread::spawn(|| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let f = TestServer::start().await;
            f.nephos_vm();
            let capture = Capture::default();
            let _guard = tracing::subscriber::set_default(capture.clone());
            tracing::debug!("probe {n}", n = 42);
            let c = f.client();
            let ticket = c.vnc_ticket(10001).await.unwrap();
            let mut socket = c.open_console(10001, &ticket).await.unwrap();
            let debug = format!("{socket:?}");
            let frame = socket.next().await.unwrap().unwrap();
            assert_eq!(frame, b"ready");
            drop(socket);
            drop(_guard);
            eprintln!("PROBE CAPTURED: {:?}", capture.lines());
            (debug, capture.lines())
        })
    })
    .join()
    .unwrap();

    assert_eq!(debug, "ConsoleSocket(..)");
    assert!(!debug.contains("super-secret"));
    // The capture must have seen something, or it proves nothing.
    assert!(!lines.is_empty(), "no log lines were captured");
    for line in &lines {
        assert!(
            !line.contains("super-secret"),
            "the ticket leaked into a log line: {line}"
        );
    }
}

// ---- a tiny capture layer (the issue allows one; no extra dependency) -----

/// Records every tracing event so a test can prove no log line carries the
/// ticket.
#[derive(Clone, Default)]
struct Capture {
    lines: Arc<Mutex<Vec<String>>>,
}

impl Capture {
    fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }
}

impl tracing::Subscriber for Capture {
    fn register_callsite(
        &self,
        _: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::always()
    }

    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut line = String::new();
        event.record(&mut RecordInto(&mut line));
        if !line.is_empty() {
            self.lines.lock().unwrap().push(line);
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

/// Appends every recorded field value to one line per event.
struct RecordInto<'a>(&'a mut String);

impl tracing::field::Visit for RecordInto<'_> {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        use std::fmt::Write;
        let _ = write!(self.0, "{}={value} ", field.name());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        let _ = write!(self.0, "{}={value:?} ", field.name());
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        use std::fmt::Write;
        let _ = write!(self.0, "{}={value} ", field.name());
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        use std::fmt::Write;
        let _ = write!(self.0, "{}={value} ", field.name());
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        use std::fmt::Write;
        let _ = write!(self.0, "{}={value} ", field.name());
    }
}
