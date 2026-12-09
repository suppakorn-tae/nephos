//! Tests for `PveConsole` against a fake Proxmox (the shape of
//! `pve-client`'s own console tests): the right proxy is asked per console
//! kind, the credentials ride along, a non-Nephos VMID is a backend error,
//! and no error text carries the ticket.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures::{SinkExt, StreamExt};
use pve_client::{Config, PveClient};
use serde_json::{Value, json};

use super::{ConsoleBackend, ConsoleKind, PveConsole};

const TAG: &str = "nephos-managed";
const SECRET: &str = "00000000-1111-2222-3333-444444444444";
/// The ticket the fake proxies hand out. The distinctive part
/// (`super-secret`) must never appear in a `BackendError`.
const TICKET: &str = "PVEVNC:super-secret-ticket";
const VNC_PASSWORD: &str = "vnc-pass";

// ---- the fake Proxmox server: canned API answers + an echoing console ----

/// Canned answers per `(method, path)`, wrapped in `{"data": ...}`.
type Answers = HashMap<(String, String), VecDeque<Value>>;

#[derive(Clone, Default)]
struct Shared {
    /// `(method, path, body)` of every API request, in order.
    api_log: Arc<Mutex<Vec<(String, String, String)>>>,
    /// `(path, query, authorization)` of every WebSocket upgrade the fake saw.
    ws_log: Arc<Mutex<Vec<(String, String, String)>>>,
    routes: Arc<Mutex<Answers>>,
    /// When set, the console WebSocket route answers `500` instead of
    /// upgrading: the ticket exists, the socket never opens.
    refuse_console: Arc<AtomicBool>,
}

async fn api_handler(State(s): State<Shared>, method: Method, uri: Uri, body: String) -> Response {
    // Routes are registered without the API prefix, as in `pve-client`'s
    // own tests.
    let path = uri
        .path()
        .strip_prefix("/api2/json")
        .unwrap_or(uri.path())
        .to_owned();
    s.api_log
        .lock()
        .unwrap()
        .push((method.to_string(), path.clone(), body));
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
    if s.refuse_console.load(Ordering::SeqCst) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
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

/// Stands in for the node's console relay: a text banner, then every message
/// echoed back.
async fn echo(mut socket: WebSocket) {
    let _ = socket.send(WsMessage::Text("ready".into())).await;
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
        // The default guard: pool `nephos`, tag `nephos-managed`, VMID floor
        // 10000 — the same shape `connect_pve` builds from the row.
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

    /// A Nephos VM 10001: in the pool, tagged, on `node-1`.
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
    }

    fn refuse_console(&self) {
        self.shared.refuse_console.store(true, Ordering::SeqCst);
    }

    fn api_log(&self) -> Vec<(String, String, String)> {
        self.shared.api_log.lock().unwrap().clone()
    }
}

// ---- the tests ------------------------------------------------------------

#[tokio::test]
async fn serial_uses_termproxy_and_carries_the_user_and_ticket() {
    let f = TestServer::start().await;
    f.nephos_vm();
    f.on(
        "POST",
        "/nodes/node-1/qemu/10001/termproxy",
        json!({"user": "nephos@pve!panel", "ticket": TICKET, "port": 5900}),
    );
    let backend = PveConsole::new(f.client());
    let upstream = backend
        .open(10001, ConsoleKind::Serial)
        .await
        .expect("open");

    assert_eq!(upstream.credentials.user, "nephos@pve!panel");
    assert_eq!(upstream.credentials.ticket, TICKET);
    assert_eq!(upstream.credentials.password, None);

    // `termproxy` was asked, for `serial0` specifically.
    let log = f.api_log();
    let term = log
        .iter()
        .find(|(method, path, _)| method == "POST" && path.ends_with("/termproxy"))
        .expect("a termproxy call");
    assert_eq!(term.2, "serial=serial0");

    // The socket is the node's console: the banner arrives, frames round-trip.
    let mut socket = upstream.socket;
    let banner = socket.next().await.unwrap().unwrap();
    assert_eq!(banner, b"ready");
    socket.send(b"hello".to_vec()).await.unwrap();
    socket.flush().await.unwrap();
    let echoed = socket.next().await.unwrap().unwrap();
    assert_eq!(echoed, b"hello");
}

#[tokio::test]
async fn graphical_uses_vncproxy_and_carries_the_password() {
    let f = TestServer::start().await;
    f.nephos_vm();
    f.on(
        "POST",
        "/nodes/node-1/qemu/10001/vncproxy",
        json!({
            "user": "nephos@pve!panel",
            "ticket": TICKET,
            "password": VNC_PASSWORD,
            "port": 5900
        }),
    );
    let backend = PveConsole::new(f.client());
    let upstream = backend
        .open(10001, ConsoleKind::Graphical)
        .await
        .expect("open");

    assert_eq!(upstream.credentials.user, "nephos@pve!panel");
    assert_eq!(upstream.credentials.ticket, TICKET);
    assert_eq!(upstream.credentials.password.as_deref(), Some(VNC_PASSWORD));

    // `vncproxy` was asked, for a WebSocket upgrade specifically.
    let log = f.api_log();
    let vnc = log
        .iter()
        .find(|(method, path, _)| method == "POST" && path.ends_with("/vncproxy"))
        .expect("a vncproxy call");
    assert_eq!(vnc.2, "websocket=1");
}

#[tokio::test]
async fn a_non_nephos_vm_is_a_backend_error() {
    let f = TestServer::start().await;
    f.nephos_vm();
    // 10002 exists on the node but is nobody's: not in the pool, no tag.
    f.on(
        "GET",
        "/nodes/node-1/qemu/10002/config",
        json!({"name": "vm-10002"}),
    );
    let backend = PveConsole::new(f.client());
    // `Upstream` has no `Debug` (it holds credentials), so no `unwrap_err`.
    let err = match backend.open(10002, ConsoleKind::Serial).await {
        Ok(_) => panic!("a non-Nephos VMID must be refused"),
        Err(err) => err,
    };
    assert!(err.0.contains("not in pool"), "{}", err.0);
    // The guard refused before anything was opened or ticketed.
    let log = f.api_log();
    assert!(
        !log.iter().any(|(_, path, _)| path.contains("10002")),
        "the refused VM was read: {log:?}"
    );
}

#[tokio::test]
async fn backend_error_text_has_no_ticket() {
    let f = TestServer::start().await;
    f.nephos_vm();
    f.on(
        "POST",
        "/nodes/node-1/qemu/10001/termproxy",
        json!({"user": "nephos@pve!panel", "ticket": TICKET, "port": 5900}),
    );
    // The ticket is handed out, but the console socket never opens.
    f.refuse_console();
    let err = match PveConsole::new(f.client())
        .open(10001, ConsoleKind::Serial)
        .await
    {
        Ok(_) => panic!("the console socket never opens; this must fail"),
        Err(err) => err,
    };
    // The error is real (the ticket was issued first)...
    let log = f.api_log();
    assert!(
        log.iter()
            .any(|(method, path, _)| method == "POST" && path.ends_with("/termproxy")),
        "no ticket was ever requested"
    );
    // ...and its text carries neither the ticket nor its parts.
    assert!(!err.0.contains(TICKET), "{}", err.0);
    assert!(!err.0.contains("super-secret"), "{}", err.0);
    assert!(!err.0.contains("PVEVNC"), "{}", err.0);
    assert!(!err.0.contains(SECRET), "{}", err.0);
}
