//! Fake Proxmox HTTP server used by the VM lifecycle tests.

use super::*;

/// A minimal fake Proxmox server answering (method, path) routes, like the
/// pve-client `common::Fake` but self-contained for this crate's tests.
#[derive(Clone, Default)]
pub(crate) struct FakePve {
    pub(super) inner: Arc<Mutex<FakePveInner>>,
}

#[derive(Clone, Default)]
pub(crate) struct FakePveInner {
    pub(super) log: Vec<Req>,
    routes: HashMap<(String, String), VecDeque<(u16, Value)>>,
    /// A guest that ignores ACPI: `status/shutdown` does not flip the power state.
    hold_shutdown: bool,
}

#[derive(Clone)]
pub(crate) struct Req {
    pub(super) method: Method,
    pub(super) path: String,
    pub(super) body: String,
}

impl FakePve {
    pub(super) async fn start() -> (Self, SocketAddr) {
        let inner = Arc::new(Mutex::new(FakePveInner::default()));
        let app = Router::new()
            .fallback(Self::handler)
            .with_state(inner.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (Self { inner }, addr)
    }

    pub(super) fn on(&self, method: &str, path: &str, data: Value) -> &Self {
        self.on_status(method, path, 200, json!({ "data": data }))
    }

    pub(super) fn on_status(&self, method: &str, path: &str, status: u16, body: Value) -> &Self {
        self.inner.lock().unwrap().routes.insert(
            (method.to_owned(), path.to_owned()),
            VecDeque::from([(status, body)]),
        );
        self
    }

    pub(super) async fn handler(
        State(state): State<Arc<Mutex<FakePveInner>>>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        let _ = headers;
        let body = String::from_utf8_lossy(&body).into_owned();
        let path = uri
            .path()
            .strip_prefix("/api2/json")
            .unwrap_or(uri.path())
            .to_owned();
        state.lock().unwrap().log.push(Req {
            method: method.clone(),
            path: path.clone(),
            body,
        });
        let mut guard = state.lock().unwrap();
        // Model Proxmox: a power POST flips what `status/current` reports.
        if method == Method::POST
            && let Some(base) = path
                .strip_suffix("/status/start")
                .or(path.strip_suffix("/status/reboot"))
        {
            let body =
                json!({"data": {"status": "running", "qmpstatus": "running", "uptime": 100u64}});
            let cur = format!("{base}/status/current");
            guard
                .routes
                .insert(("GET".to_owned(), cur), VecDeque::from([(200, body)]));
        } else if method == Method::POST
            && let Some(base) = path.strip_suffix("/status/stop").or(path
                .strip_suffix("/status/shutdown")
                .filter(|_| {
                    // Only an accepted request powers the guest off.
                    let accepted = guard
                        .routes
                        .get(&("POST".to_owned(), path.clone()))
                        .and_then(|a| a.front())
                        .is_some_and(|(st, _)| *st == 200);
                    accepted && !guard.hold_shutdown
                }))
        {
            let body =
                json!({"data": {"status": "stopped", "qmpstatus": "stopped", "uptime": null}});
            let cur = format!("{base}/status/current");
            guard
                .routes
                .insert(("GET".to_owned(), cur), VecDeque::from([(200, body)]));
        }
        // Model Proxmox: once the VM is deleted it is no longer in the pool.
        if method == Method::DELETE && path.contains("/qemu/") {
            guard.routes.insert(
                ("GET".to_owned(), "/pools/nephos".to_owned()),
                VecDeque::from([(200, json!({"data": {"members": []}}))]),
            );
        }
        let key = (method.to_string(), path.clone());
        match guard.routes.get_mut(&key) {
            Some(answers) => {
                let (status, body) = if answers.len() > 1 {
                    answers.pop_front().unwrap()
                } else {
                    answers.front().cloned().unwrap()
                };
                (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response()
            }
            None => (
                StatusCode::NOT_IMPLEMENTED,
                axum::Json(json!({"message": format!("no route for {method} {path}")})),
            )
                .into_response(),
        }
    }

    pub(super) fn hold_shutdown(&self) -> &Self {
        self.inner.lock().unwrap().hold_shutdown = true;
        self
    }

    pub(super) fn mutation_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap()
            .log
            .iter()
            .filter(|r| r.method != Method::GET)
            .count()
    }

    pub(super) fn mutations(&self) -> Vec<Req> {
        self.inner
            .lock()
            .unwrap()
            .log
            .iter()
            .filter(|r| r.method != Method::GET)
            .cloned()
            .collect()
    }
}
