//! A stateful fake Proxmox for the OS-disk rebuild tests: one VM with an OS
//! disk, a data volume and a cloud-init drive, one template, and storage that
//! moves a replaced disk to `unusedN` and frees a deleted one.

use super::*;
use std::collections::BTreeMap;

pub(super) const VM: u32 = 10001;
pub(super) const TEMPLATE: u32 = 19001;
pub(super) const OLD_DISK: &str = "local-lvm:vm-10001-disk-0";
pub(super) const DATA_DISK: &str = "local-lvm:vm-20001-disk-0";
pub(super) const TEMPLATE_DISK: &str = "local-lvm:base-19001-disk-0";
const GIB: u64 = 1 << 30;
const QMCONFIG: &str = "UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:qmconfig:10001:nephos@pve!panel:";

/// One request the fake saw, with its form body decoded.
#[derive(Clone, Debug)]
pub(super) struct Call {
    pub(super) method: Method,
    pub(super) path: String,
    pub(super) form: Vec<(String, String)>,
}

impl Call {
    pub(super) fn has(&self, key: &str) -> bool {
        self.form.iter().any(|(k, _)| k == key)
    }
    pub(super) fn get(&self, key: &str) -> Option<&str> {
        self.form
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

struct Inner {
    config: BTreeMap<String, Value>,
    template: BTreeMap<String, Value>,
    template_in_pool: bool,
    volumes: BTreeMap<String, u64>,
    power: &'static str,
    lock: Option<String>,
    version: u32,
    next_disk: u32,
    calls: Vec<Call>,
    /// One-shot failures: (method, path suffix, form key that must be present).
    fail: Vec<(Method, String, String)>,
    instance_ids: Vec<String>,
    snapshots: Vec<String>,
}

#[derive(Clone)]
pub(super) struct Pve {
    state: Arc<Mutex<Inner>>,
}

impl Pve {
    /// A VM with the old OS disk, a data volume owned by another VMID and a
    /// cloud-init drive; a template with a `template_gib` GiB disk.
    pub(super) async fn start(power: &'static str, template_gib: u64) -> (Self, SocketAddr) {
        let config: BTreeMap<String, Value> = serde_json::from_value(json!({
            "tags": TAG, "boot": "order=scsi0", "name": "web-1", "ciuser": "ubuntu",
            "scsi0": format!("{OLD_DISK},size=10G"),
            "scsi1": format!("{DATA_DISK},size=5G"),
            "ide2": "local-lvm:vm-10001-cloudinit,media=cdrom",
        }))
        .unwrap();
        let template: BTreeMap<String, Value> = serde_json::from_value(json!({
            "tags": TAG, "template": 1, "boot": "order=scsi0",
            "scsi0": format!("{TEMPLATE_DISK},size={template_gib}G"),
        }))
        .unwrap();
        let volumes = BTreeMap::from([
            (OLD_DISK.to_owned(), 10 * GIB),
            (DATA_DISK.to_owned(), 5 * GIB),
            (TEMPLATE_DISK.to_owned(), template_gib * GIB),
        ]);
        let state = Arc::new(Mutex::new(Inner {
            config,
            template,
            template_in_pool: true,
            volumes,
            power,
            lock: None,
            version: 1,
            next_disk: 1,
            calls: Vec::new(),
            fail: Vec::new(),
            instance_ids: Vec::new(),
            snapshots: Vec::new(),
        }));
        let app = Router::new().fallback(handler).with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (Self { state }, addr)
    }

    pub(super) fn calls(&self) -> Vec<Call> {
        self.state.lock().unwrap().calls.clone()
    }

    /// Everything that changed something.
    pub(super) fn writes(&self) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|c| c.method != Method::GET)
            .collect()
    }

    /// Config writes (`PUT .../config`) that carry `key`.
    pub(super) fn config_writes(&self, key: &str) -> Vec<Call> {
        self.writes()
            .into_iter()
            .filter(|c| c.path.ends_with("/qemu/10001/config") && c.has(key))
            .collect()
    }

    pub(super) fn config(&self) -> BTreeMap<String, Value> {
        self.state.lock().unwrap().config.clone()
    }

    pub(super) fn config_str(&self, key: &str) -> Option<String> {
        self.config()
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    pub(super) fn volumes(&self) -> Vec<String> {
        self.state.lock().unwrap().volumes.keys().cloned().collect()
    }

    pub(super) fn size_gib(&self, volid: &str) -> Option<u64> {
        self.state
            .lock()
            .unwrap()
            .volumes
            .get(volid)
            .map(|b| b / GIB)
    }

    pub(super) fn power(&self) -> &'static str {
        self.state.lock().unwrap().power
    }

    /// The VM is started behind the rebuild's back (a user, a Proxmox HA
    /// restart). Not logged as a call.
    pub(super) fn start_vm(&self) {
        self.state.lock().unwrap().power = "running";
    }

    pub(super) fn instance_ids(&self) -> Vec<String> {
        self.state.lock().unwrap().instance_ids.clone()
    }

    pub(super) fn set_lock(&self, lock: Option<&str>) {
        self.state.lock().unwrap().lock = lock.map(str::to_owned);
    }

    /// Make the next write that carries `key` to a path ending in `suffix`
    /// fail with a 400.
    pub(super) fn fail_once(&self, method: Method, suffix: &str, key: &str) {
        self.state
            .lock()
            .unwrap()
            .fail
            .push((method, suffix.to_owned(), key.to_owned()));
    }

    /// The VM has a snapshot.
    pub(super) fn add_snapshot(&self, name: &str) {
        self.state.lock().unwrap().snapshots.push(name.to_owned());
    }

    /// The template is gone from Proxmox.
    pub(super) fn remove_template(&self) {
        self.state.lock().unwrap().template_in_pool = false;
    }

    /// What a crash right after the import leaves: the new disk is the boot
    /// disk and the old one is an `unusedN` entry. Not logged as a call.
    pub(super) fn crash_after_import(&self) {
        let mut st = self.state.lock().unwrap();
        let form = vec![
            ("digest".to_owned(), digest(&st)),
            (
                "scsi0".to_owned(),
                format!("local-lvm:0,import-from={TEMPLATE_DISK}"),
            ),
        ];
        put_config(&mut st, &form);
    }

    /// Add an unrelated volume as an `unusedN` entry of the VM.
    pub(super) fn add_unused(&self, key: &str, volid: &str) {
        let mut st = self.state.lock().unwrap();
        st.volumes.insert(volid.to_owned(), GIB);
        st.config.insert(key.to_owned(), json!(volid));
        st.version += 1;
    }

    /// The old disk is already gone: entry and volume.
    pub(super) fn forget_old_disk(&self) {
        let mut st = self.state.lock().unwrap();
        st.volumes.remove(OLD_DISK);
        st.config
            .retain(|_, v| v.as_str().and_then(|s| s.split(',').next()) != Some(OLD_DISK));
        st.version += 1;
    }
}

fn decode(text: &str) -> String {
    let bytes = text.replace('+', " ").into_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = bytes.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(std::str::from_utf8(hex).unwrap_or(""), 16)
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn ok(data: Value) -> Response {
    axum::Json(json!({ "data": data })).into_response()
}

fn refuse(status: u16, message: &str) -> Response {
    (
        StatusCode::from_u16(status).unwrap(),
        axum::Json(json!({ "message": message })),
    )
        .into_response()
}

fn digest(st: &Inner) -> String {
    format!("digest-{}", st.version)
}

fn put_config(st: &mut Inner, form: &[(String, String)]) -> Response {
    if form.iter().find(|(k, _)| k == "digest").map(|(_, v)| v) != Some(&digest(st)) {
        return refuse(400, "digest mismatch");
    }
    for (key, value) in form.iter().filter(|(k, _)| k != "digest") {
        if key == "delete" {
            for gone in value.split(',') {
                let removed = st.config.remove(gone);
                // Removing an unused entry frees the volume this VM owns.
                if let Some(volid) = removed.as_ref().and_then(Value::as_str)
                    && gone.starts_with("unused")
                    && volid.contains("vm-10001-disk")
                {
                    st.volumes.remove(volid.split(',').next().unwrap_or(volid));
                }
            }
        } else if key == "scsi0"
            && let Some(source) = value.split("import-from=").nth(1)
        {
            let Some(size) = st.volumes.get(source).copied() else {
                return refuse(400, "no such source volume");
            };
            let fresh = format!("local-lvm:vm-10001-disk-{}", st.next_disk);
            st.next_disk += 1;
            st.volumes.insert(fresh.clone(), size);
            if let Some(old) = st.config.get("scsi0").cloned() {
                let slot = (0..).find(|n| !st.config.contains_key(&format!("unused{n}")));
                st.config
                    .insert(format!("unused{}", slot.unwrap_or(0)), old);
            }
            st.config.insert(
                "scsi0".into(),
                json!(format!("{fresh},size={}G", size / GIB)),
            );
        } else {
            st.config.insert(key.clone(), json!(value));
        }
    }
    st.version += 1;
    ok(json!(QMCONFIG))
}

async fn handler(
    State(state): State<Arc<Mutex<Inner>>>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let mut st = state.lock().unwrap();
    let path = uri
        .path()
        .strip_prefix("/api2/json")
        .unwrap_or(uri.path())
        .to_owned();
    let form: Vec<(String, String)> = String::from_utf8_lossy(&body)
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (decode(k), decode(v)))
        .collect();
    st.calls.push(Call {
        method: method.clone(),
        path: path.clone(),
        form: form.clone(),
    });
    if let Some(at) = st.fail.iter().position(|(m, suffix, key)| {
        *m == method && path.ends_with(suffix) && form.iter().any(|(k, _)| k == key)
    }) {
        st.fail.remove(at);
        return refuse(400, "storage error");
    }
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    match (method.as_str(), parts.as_slice()) {
        ("GET", ["pools", _]) => {
            let mut members =
                vec![json!({"id": "qemu/10001", "type": "qemu", "vmid": VM, "node": NODE})];
            if st.template_in_pool {
                members.push(
                    json!({"id": "qemu/19001", "type": "qemu", "vmid": TEMPLATE, "node": NODE}),
                );
            }
            ok(json!({ "members": members }))
        }
        ("GET", ["nodes", _, "qemu", id, "config"]) => {
            if *id == TEMPLATE.to_string() {
                return ok(json!(st.template));
            }
            let mut config = st.config.clone();
            config.insert("digest".into(), json!(digest(&st)));
            if let Some(lock) = &st.lock {
                config.insert("lock".into(), json!(lock));
            }
            ok(json!(config))
        }
        ("GET", ["nodes", _, "qemu", id, "status", "current"]) => {
            let running = *id == VM.to_string() && st.power == "running";
            let mut status = json!({"status": if running {"running"} else {"stopped"},
                                    "qmpstatus": if running {"running"} else {"stopped"}});
            if *id == VM.to_string()
                && let Some(lock) = &st.lock
            {
                status["lock"] = json!(lock);
            }
            ok(status)
        }
        ("POST", ["nodes", _, "qemu", _, "status", action]) => {
            st.power = if *action == "start" {
                "running"
            } else {
                "stopped"
            };
            ok(json!(format!(
                "UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:qm{action}:10001:nephos@pve!panel:"
            )))
        }
        ("PUT", ["nodes", _, "qemu", _, "config"]) => put_config(&mut st, &form),
        ("PUT", ["nodes", _, "qemu", _, "resize"]) => {
            let get = |k: &str| form.iter().find(|(f, _)| f == k).map(|(_, v)| v.clone());
            if get("digest") != Some(digest(&st)) {
                return refuse(400, "digest mismatch");
            }
            let (Some(key), Some(size)) = (get("disk"), get("size")) else {
                return refuse(400, "disk and size are required");
            };
            let gib: u64 = size.trim_end_matches('G').parse().unwrap_or(0);
            let Some(volid) = st
                .config
                .get(&key)
                .and_then(Value::as_str)
                .and_then(|v| v.split(',').next())
                .map(str::to_owned)
            else {
                return refuse(400, "no such disk");
            };
            if gib * GIB < st.volumes.get(&volid).copied().unwrap_or(0) {
                return refuse(400, "shrinking disks is not supported");
            }
            st.volumes.insert(volid.clone(), gib * GIB);
            st.config.insert(key, json!(format!("{volid},size={gib}G")));
            st.version += 1;
            ok(Value::Null)
        }
        ("PUT", ["nodes", _, "qemu", _, "cloudinit"]) => {
            // The drive is rebuilt: its instance-id is new every time.
            let id = format!("instance-{}", st.instance_ids.len() + 1);
            st.instance_ids.push(id);
            ok(Value::Null)
        }
        ("GET", ["nodes", _, "qemu", _, "snapshot"]) => {
            let mut list = st.snapshots.clone();
            list.push("current".to_owned());
            ok(json!(
                list.iter().map(|n| json!({"name": n})).collect::<Vec<_>>()
            ))
        }
        ("GET", ["nodes", _, "tasks"]) => ok(json!([])),
        ("GET", ["nodes", _, "tasks", _, "status"]) => {
            ok(json!({"status": "stopped", "exitstatus": "OK"}))
        }
        ("GET", ["nodes", _, "storage", _, "content"]) => ok(json!(
            st.volumes
                .iter()
                .map(|(volid, size)| {
                    let owner = volid
                        .split("-disk")
                        .next()
                        .and_then(|n| n.rsplit('-').next());
                    json!({"volid": volid, "size": size, "format": "raw", "content": "images",
                           "vmid": owner.and_then(|n| n.parse::<u32>().ok())})
                })
                .collect::<Vec<_>>()
        )),
        _ => (
            StatusCode::NOT_IMPLEMENTED,
            axum::Json(json!({"message": format!("no route for {method} {path}")})),
        )
            .into_response(),
    }
}
