//! A fake Proxmox server: canned answers per (method, path) and a log of every
//! request, so tests can prove that a refused call sent nothing.
#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use pve_client::{Config, PveClient};
use serde_json::{Value, json};

pub const UPID: &str = "UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:qmstart:10001:nephos@pve!panel:";
pub const SECRET: &str = "00000000-1111-2222-3333-444444444444";

#[derive(Debug, Clone)]
pub struct Req {
    pub method: Method,
    pub path: String,
    pub query: String,
    pub body: String,
    pub auth: String,
}

type Answers = VecDeque<(u16, Value)>;

#[derive(Clone, Default)]
struct Shared {
    log: Arc<Mutex<Vec<Req>>>,
    routes: Arc<Mutex<HashMap<(String, String), Answers>>>,
}

pub struct Fake {
    pub url: String,
    shared: Shared,
}

async fn handler(
    State(s): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri
        .path()
        .strip_prefix("/api2/json")
        .unwrap_or(uri.path())
        .to_owned();
    // Proxmox routes on the decoded path (`local:iso/x.iso` arrives as
    // `local%3Aiso%2Fx.iso`). Routes may be registered either way.
    let decoded = percent_decode(&path);
    s.log.lock().unwrap().push(Req {
        method: method.clone(),
        path: path.clone(),
        query: uri.query().unwrap_or_default().to_owned(),
        body: String::from_utf8_lossy(&body).into_owned(),
        auth: headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned(),
    });
    let mut routes = s.routes.lock().unwrap();
    let mut key = (
        method.to_string(),
        format!("{path}?{}", uri.query().unwrap_or_default()),
    );
    if !routes.contains_key(&key) {
        key.1 = path.clone();
    }
    if !routes.contains_key(&key) {
        key.1 = decoded;
    }
    match routes.get_mut(&key) {
        Some(answers) => {
            // the last answer sticks
            let (status, body) = if answers.len() > 1 {
                answers.pop_front().unwrap()
            } else {
                answers.front().cloned().unwrap()
            };
            (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response()
        }
        None => (
            StatusCode::NOT_IMPLEMENTED,
            axum::Json(json!({"message": format!("fake has no route for {method} {path}")})),
        )
            .into_response(),
    }
}

impl Fake {
    pub async fn start() -> Self {
        let shared = Shared::default();
        let app = Router::new().fallback(handler).with_state(shared.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Fake { url, shared }
    }

    pub fn client(&self) -> PveClient {
        let mut cfg = Config::new(&self.url, "nephos@pve!panel", SECRET).unwrap();
        cfg.task_poll_interval = Duration::from_millis(5);
        PveClient::new(cfg).unwrap()
    }

    pub fn recovery_client(&self) -> PveClient {
        let cfg = Config::new(&self.url, "nephos@pve!panel", SECRET)
            .unwrap()
            .with_recovery_token("recovery@pve!cleanup", "recovery-secret")
            .unwrap();
        PveClient::new(cfg).unwrap()
    }

    /// Answer `method path` with `data` wrapped like Proxmox does.
    pub fn on(&self, method: &str, path: &str, data: Value) -> &Self {
        self.on_status(method, path, 200, json!({ "data": data }))
    }

    pub fn on_status(&self, method: &str, path: &str, status: u16, body: Value) -> &Self {
        self.shared.routes.lock().unwrap().insert(
            (method.into(), path.into()),
            VecDeque::from([(status, body)]),
        );
        self
    }

    /// Several answers in order; the last repeats.
    pub fn on_seq(&self, method: &str, path: &str, data: Vec<Value>) -> &Self {
        let answers = data
            .into_iter()
            .map(|d| (200, json!({ "data": d })))
            .collect();
        self.shared
            .routes
            .lock()
            .unwrap()
            .insert((method.into(), path.into()), answers);
        self
    }

    /// Add a VM's config and status answers. Pool membership is set with `pool`.
    pub fn vm(&self, vmid: u32, tags: Option<&str>, running: bool) -> &Self {
        let mut config = json!({"name": format!("vm-{vmid}"), "cores": 2});
        if let Some(t) = tags {
            config["tags"] = json!(t);
        }
        self.on("GET", &format!("/nodes/node-1/qemu/{vmid}/config"), config);
        self.on(
            "GET",
            &format!("/nodes/node-1/qemu/{vmid}/status/current"),
            json!({"status": if running {"running"} else {"stopped"}, "qmpstatus": if running {"running"} else {"stopped"}, "uptime": if running {Some(12345u64)} else {None::<u64>}}),
        );
        self
    }

    /// Add a container's config and status answers. Pool membership is set with
    /// `pool_of`/`pool_mixed`.
    pub fn lxc(&self, vmid: u32, tags: Option<&str>, running: bool) -> &Self {
        let mut config = json!({"hostname": format!("ct-{vmid}"), "cores": 1});
        if let Some(t) = tags {
            config["tags"] = json!(t);
        }
        self.on("GET", &format!("/nodes/node-1/lxc/{vmid}/config"), config);
        self.on(
            "GET",
            &format!("/nodes/node-1/lxc/{vmid}/status/current"),
            json!({"status": if running {"running"} else {"stopped"}}),
        );
        self
    }

    /// Set the Nephos pool's VM members.
    pub fn pool(&self, vmids: &[u32]) -> &Self {
        self.pool_of("qemu", vmids)
    }

    /// Set the pool's members of one kind (`qemu`, `lxc`).
    pub fn pool_of(&self, kind: &str, vmids: &[u32]) -> &Self {
        let members: Vec<(&str, u32)> = vmids.iter().map(|v| (kind, *v)).collect();
        self.pool_mixed(&members)
    }

    /// Set the pool's members as `(kind, vmid)` pairs.
    pub fn pool_mixed(&self, members: &[(&str, u32)]) -> &Self {
        let members: Vec<Value> = members
            .iter()
            .map(|(kind, vmid)| {
                json!({"id": format!("{kind}/{vmid}"), "type": kind, "vmid": vmid, "node": "node-1"})
            })
            .collect();
        self.on("GET", "/pools/nephos", json!({"members": members}))
    }

    pub fn requests(&self) -> Vec<Req> {
        self.shared.log.lock().unwrap().clone()
    }

    /// Everything that is not a read.
    pub fn mutations(&self) -> Vec<Req> {
        self.requests()
            .into_iter()
            .filter(|r| r.method != Method::GET)
            .collect()
    }
}

/// Percent-decode a URL path, as the Proxmox HTTP server does before routing.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(high), Some(low)) = (hex(bytes.get(i + 1)), hex(bytes.get(i + 2)))
        {
            out.push(high << 4 | low);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: Option<&u8>) -> Option<u8> {
    match byte? {
        b'0'..=b'9' => Some(byte? - b'0'),
        b'a'..=b'f' => Some(byte? - b'a' + 10),
        b'A'..=b'F' => Some(byte? - b'A' + 10),
        _ => None,
    }
}
