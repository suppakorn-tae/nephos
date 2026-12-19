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
    volume_storage: Option<MockVolumeStorage>,
    firewall: Option<super::firewall::MockFirewall>,
    /// The last `net0` written through a config PUT, so the config GET can
    /// echo back PVE's normalised readback instead of the raw string.
    net0: Option<String>,
}

#[derive(Clone)]
struct MockVolumeStorage {
    disks: Vec<Value>,
    lose_on_destroy: Option<u32>,
}

const CONTENT: &str = "/nodes/node-1/storage/local-lvm/content";

#[derive(Clone)]
pub(crate) struct Req {
    pub(super) method: Method,
    pub(super) path: String,
    pub(super) body: String,
}

impl FakePve {
    pub(super) fn commit_delayed_firewall_rule(&self) {
        self.inner
            .lock()
            .unwrap()
            .firewall
            .as_mut()
            .unwrap()
            .commit_delayed_rule();
    }

    pub(super) fn publish_group_rules(&self, rules: Vec<Value>) {
        self.inner
            .lock()
            .unwrap()
            .firewall
            .as_mut()
            .unwrap()
            .set_group_rules(rules);
    }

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

    pub(super) fn on_seq(&self, method: &str, path: &str, data: Vec<Value>) -> &Self {
        self.inner.lock().unwrap().routes.insert(
            (method.to_owned(), path.to_owned()),
            data.into_iter()
                .map(|data| (200, json!({"data": data})))
                .collect(),
        );
        self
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
            body: body.clone(),
        });
        let mut guard = state.lock().unwrap();
        if let Some(firewall) = &mut guard.firewall
            && let Some(response) = firewall.request(&method, &path, &body, uri.query())
        {
            return response;
        }
        // Model Proxmox: a config write is remembered, so the later config
        // GET can answer with it. Only `net0` is tracked: the tests assert
        // the NIC's normalised readback (see `normalise_net0`).
        if method == Method::PUT && path.ends_with("/config") {
            let form = axum::extract::Query::<HashMap<String, String>>::try_from_uri(
                &format!("/?{body}").parse().unwrap(),
            )
            .unwrap();
            if let Some(net0) = form.0.get("net0") {
                guard.net0 = Some(net0.clone());
            }
        }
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
        let mut key = (method.to_string(), path.clone());
        if let Some(query) = uri.query() {
            let with_query = (method.to_string(), format!("{path}?{query}"));
            if guard.routes.contains_key(&with_query) {
                key = with_query;
            }
        }
        let accepted = guard
            .routes
            .get(&key)
            .and_then(VecDeque::front)
            .is_some_and(|(status, _)| *status == 200);
        // Model Proxmox: once the VM is deleted it is no longer in the pool.
        if accepted && method == Method::DELETE && path.contains("/qemu/") {
            guard.routes.insert(
                ("GET".to_owned(), "/pools/nephos".to_owned()),
                VecDeque::from([(200, json!({"data": {"members": []}}))]),
            );
            if let Some(storage) = &mut guard.volume_storage {
                let vmid = path.rsplit('/').next().and_then(|id| id.parse().ok());
                storage.disks.retain(|disk| {
                    let owner = disk["vmid"].as_u64().map(|id| id as u32);
                    owner != vmid && owner != storage.lose_on_destroy
                });
            }
        }
        if let Some(storage) = &guard.volume_storage
            && method == Method::GET
            && path == CONTENT
        {
            return axum::Json(json!({"data": storage.disks})).into_response();
        }
        if guard.volume_storage.is_some()
            && accepted
            && method == Method::PUT
            && let Some(slot) = body
                .split('&')
                .find_map(|part| part.strip_prefix("delete=scsi"))
            && let Some((_, config)) = guard
                .routes
                .get_mut(&("GET".to_owned(), path.clone()))
                .and_then(VecDeque::front_mut)
            && let Some(config) = config["data"].as_object_mut()
            && let Some(disk) = config.remove(&format!("scsi{slot}"))
        {
            config.insert(format!("unused{slot}"), disk);
        }
        let written_net0 = guard.net0.clone();
        match guard.routes.get_mut(&key) {
            Some(answers) => {
                let (status, mut body) = if answers.len() > 1 {
                    answers.pop_front().unwrap()
                } else {
                    answers.front().cloned().unwrap()
                };
                // Model Proxmox VE 9: every netN update is normalised
                // through `parse_net` + `print_net`, so a written net0
                // reads back in the canonical combined form, never the raw
                // string that was written (#1037).
                if method == Method::GET
                    && path.ends_with("/config")
                    && let Some(net0) = &written_net0
                    && let Some(data) = body.get_mut("data").and_then(Value::as_object_mut)
                {
                    data.insert("net0".into(), json!(normalise_net0(net0)));
                }
                (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response()
            }
            None => (
                StatusCode::NOT_IMPLEMENTED,
                axum::Json(json!({"message": format!("no route for {method} {path}")})),
            )
                .into_response(),
        }
    }

    pub(super) fn firewall(&self, firewall: super::firewall::MockFirewall) {
        self.inner.lock().unwrap().firewall = Some(firewall);
    }

    pub(super) fn volume_storage(&self, disks: Vec<Value>, lose_on_destroy: Option<u32>) {
        self.inner.lock().unwrap().volume_storage = Some(MockVolumeStorage {
            disks,
            lose_on_destroy,
        });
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

/// Proxmox VE 9 normalises every netN config update through `parse_net` +
/// `print_net` (qemu-server `src/PVE/API2/Qemu.pm`): the NIC model is the
/// positional default key, combined with `macaddr` through its keyAlias,
/// and the remaining keys print sorted alphabetically. A written
/// `{model},bridge=<vnet>,macaddr=<mac>` or `{model}=<mac>,bridge=<vnet>`
/// therefore reads back as the canonical `{model}=<mac>,bridge=<vnet>` —
/// the same shape the adoption tests assert from real readback (#1037).
fn normalise_net0(written: &str) -> String {
    let mut fields = written.split(',');
    let first = fields.next().unwrap_or_default();
    // The model key either stands alone (`virtio,...`) or carries the
    // macaddr as its combined keyAlias value (`virtio=<mac>,...`).
    let (model, mut macaddr) = match first.split_once('=') {
        Some((key, value)) => (key.to_owned(), Some(value.to_owned())),
        None => (first.to_owned(), None),
    };
    let mut extras = std::collections::BTreeMap::new();
    for field in fields {
        let (key, value) = field.split_once('=').unwrap_or((field, ""));
        if key == "macaddr" {
            macaddr = Some(value.to_owned());
        } else {
            extras.insert(key, value);
        }
    }
    let mut out = model;
    if let Some(mac) = macaddr {
        out.push('=');
        out.push_str(&mac);
    }
    for (key, value) in extras {
        out.push(',');
        out.push_str(key);
        if !value.is_empty() {
            out.push('=');
            out.push_str(value);
        }
    }
    out
}
