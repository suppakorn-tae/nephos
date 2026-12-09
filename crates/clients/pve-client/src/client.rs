//! The Proxmox client. Everything that lists or changes a VM goes through the
//! guard (ISO-01/02): the VMID range first, then a fresh read of pool
//! membership and tags, and only then the real request.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use reqwest::header::{AUTHORIZATION, HeaderValue};
use reqwest::{Method, StatusCode, redirect};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tracing::debug;

use crate::config::{Config, TlsTrust, parse_fingerprint, pinned_tls_config};
use crate::error::{Error, GuardViolation, Result};
use crate::guard::{Guard, parse_tags, valid_name, valid_tag};
use crate::task::Upid;
use crate::types::{
    ClusterNode, ClusterStatus, ClusterStatusEntry, NodeInfo, Pool, PowerState, ResourceEntry,
    RrdConsolidation, RrdPoint, RrdTimeframe, TaskStatus, Version, Vm, VmStatus, VmSummary,
};

/// A change to a VM's config. Keys are Proxmox config keys (`cores`, `memory`,
/// `net0`, `ipconfig0`, `description`, `tags`, ...).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VmConfigUpdate {
    set: BTreeMap<String, String>,
    delete: Vec<String>,
}

impl VmConfigUpdate {
    /// An empty update.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set `key` to `value`.
    pub fn set(mut self, key: &str, value: impl ToString) -> Self {
        self.set.insert(key.to_owned(), value.to_string());
        self
    }

    /// Remove `key` from the config.
    pub fn delete(mut self, key: &str) -> Self {
        self.delete.push(key.to_owned());
        self
    }
}

/// A full clone of one Nephos VM or template into a new VMID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneRequest {
    /// The source (must itself pass the guard).
    pub source_vmid: u32,
    /// The new VMID, allocated by the database before this call (ARC-03).
    pub new_vmid: u32,
    /// Name of the new VM.
    pub name: Option<String>,
    /// Node to place the clone on (default: the source's node).
    pub target_node: Option<String>,
    /// Storage for the new disks (default: the source's storage).
    pub storage: Option<String>,
}

/// A typed, guarded client for the Proxmox VE 9 API.
#[derive(Debug, Clone)]
pub struct PveClient {
    http: reqwest::Client,
    /// Base URL, token, TLS trust, guard rules and timings.
    pub(crate) config: Config,
}

impl PveClient {
    /// Build a client. Nothing is sent yet.
    pub fn new(config: Config) -> Result<Self> {
        let mut auth = HeaderValue::from_str(&format!(
            "PVEAPIToken={}={}",
            config.token_id,
            config.token_secret.expose()
        ))
        .map_err(|_| Error::Config("token contains invalid characters".into()))?;
        auth.set_sensitive(true);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(AUTHORIZATION, auth);

        let mut builder = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(config.request_timeout)
            .user_agent("nephos-pve-client")
            // never send the token to another host
            .redirect(redirect::Policy::none())
            // never route the token through a proxy from the environment
            .no_proxy();
        match &config.trust {
            TlsTrust::System => {}
            TlsTrust::CaPem(pem) => {
                let certs = reqwest::Certificate::from_pem_bundle(pem)
                    .map_err(|e| Error::Config(format!("CA certificate: {e}")))?;
                for cert in certs {
                    builder = builder.add_root_certificate(cert);
                }
            }
            TlsTrust::Fingerprint(fp) => {
                builder = builder.use_preconfigured_tls(pinned_tls_config(parse_fingerprint(fp)?)?);
            }
        }
        Ok(Self {
            http: builder.build()?,
            config,
        })
    }

    /// The guard rules in force.
    pub fn guard(&self) -> &Guard {
        &self.config.guard
    }

    // ---- cluster ---------------------------------------------------------

    /// `GET /version`.
    pub async fn version(&self) -> Result<Version> {
        self.get(&["version"], &[]).await
    }

    /// Cluster health from `GET /cluster/status`. The engine's cluster gate
    /// polls this (NFR-06).
    pub async fn cluster_status(&self) -> Result<ClusterStatus> {
        let entries: Vec<ClusterStatusEntry> = self.get(&["cluster", "status"], &[]).await?;
        let cluster = entries.iter().find(|e| e.kind == "cluster");
        Ok(ClusterStatus {
            name: cluster.map(|c| c.name.clone()),
            // a standalone node has no `cluster` entry and is never read-only
            quorate: cluster.is_none_or(|c| c.quorate),
            nodes: entries
                .iter()
                .filter(|e| e.kind == "node")
                .map(|e| ClusterNode {
                    name: e.name.clone(),
                    online: e.online,
                    ip: e.ip.clone(),
                })
                .collect(),
        })
    }

    /// `GET /nodes`.
    pub async fn nodes(&self) -> Result<Vec<NodeInfo>> {
        self.get(&["nodes"], &[]).await
    }

    // ---- pool and listing ------------------------------------------------

    /// The Nephos pool and its VM members, read fresh.
    pub async fn pool(&self) -> Result<Pool> {
        self.pool_members("qemu").await
    }

    /// The Nephos pool filtered to one member kind (`qemu`, `lxc`, `storage`).
    pub(crate) async fn pool_members(&self, kind: &str) -> Result<Pool> {
        self.get(
            &["pools", self.config.guard.pool()],
            &[("type", kind.to_owned())],
        )
        .await
    }

    /// All Nephos VMs: in the pool, tagged, VMID in range. Everything else on
    /// the cluster is filtered out and never returned (ISO-01).
    pub async fn list_vms(&self) -> Result<Vec<VmSummary>> {
        let entries: Vec<ResourceEntry> = self
            .get(&["cluster", "resources"], &[("type", "vm".into())])
            .await?;
        Ok(entries
            .into_iter()
            .filter(|e| e.kind == "qemu")
            .filter_map(|e| {
                let vm = e.vm;
                let (vmid, node) = (vm.vmid?, vm.node?);
                self.config
                    .guard
                    .owns(vmid, vm.pool.as_deref(), vm.tags.as_deref().unwrap_or(""))
                    .then_some(VmSummary {
                        vmid,
                        node,
                        name: vm.name,
                        status: vm.status,
                        pool: vm.pool,
                        tags: vm.tags,
                    })
            })
            .collect())
    }

    // ---- guarded VM calls --------------------------------------------------

    /// Read one VM through the guard. `Ok(None)`: no such VM in the Nephos pool,
    /// which is what a retried delete wants to see. A VM that is in the pool but
    /// lacks the tag is an error, not `None`.
    pub async fn find_vm(&self, vmid: u32) -> Result<Option<Vm>> {
        Ok(self.find_guest(GuestKind::Vm, vmid).await?.map(Vm::from))
    }

    /// Read one guest (VM or container) through the guard: the VMID range first,
    /// then a fresh pool read for node and membership, then a fresh config read
    /// for the tag. Every VM and container call goes through here or
    /// [`Self::require_guest`] (ISO-01/02), so no caller can skip a check.
    ///
    /// `Ok(None)` means "not a member of the Nephos pool", which is what a
    /// retried delete wants to see. A member without the tag is an error.
    pub(crate) async fn find_guest(&self, kind: GuestKind, vmid: u32) -> Result<Option<Guest>> {
        self.config.guard.check_vmid(vmid)?;
        let Some(node) = self.pool_member_node(kind, vmid).await? else {
            return Ok(None);
        };
        let config: BTreeMap<String, Value> = self
            .get(
                &["nodes", &node, kind.api(), &vmid.to_string(), "config"],
                &[],
            )
            .await?;
        let tags = match config.get("tags") {
            Some(Value::String(t)) => t.clone(),
            _ => String::new(),
        };
        self.config.guard.check_tag(vmid, &tags)?;
        Ok(Some(Guest {
            vmid,
            node,
            tags,
            config,
        }))
    }

    /// The node of a guest of `kind` that is a member of the Nephos pool,
    /// from a fresh pool read, whatever its tags. The one pool lookup: the
    /// guard ([`Self::find_guest`]) and the create recovery both use it. It
    /// reads only; callers that change something must also pass the tag check
    /// (or, for the create recovery, its own stricter checks).
    pub(crate) async fn pool_member_node(
        &self,
        kind: GuestKind,
        vmid: u32,
    ) -> Result<Option<String>> {
        let pool = self.pool_members(kind.api()).await?;
        let Some(member) = pool
            .members
            .iter()
            .find(|m| m.kind == kind.api() && m.vmid == Some(vmid))
        else {
            return Ok(None);
        };
        member
            .node
            .clone()
            .filter(|n| valid_name(n))
            .map(Some)
            .ok_or_else(|| Error::Decode(format!("pool member {vmid} has no valid node")))
    }

    pub(crate) async fn require_guest(&self, kind: GuestKind, vmid: u32) -> Result<Guest> {
        self.find_guest(kind, vmid).await?.ok_or_else(|| {
            GuardViolation::NotInPool {
                vmid,
                pool: self.config.guard.pool().to_owned(),
            }
            .into()
        })
    }

    pub(crate) async fn require_vm(&self, vmid: u32) -> Result<Vm> {
        Ok(self.require_guest(GuestKind::Vm, vmid).await?.into())
    }

    /// Power state and lock of a Nephos VM.
    pub async fn vm_status(&self, vmid: u32) -> Result<VmStatus> {
        let vm = self.require_vm(vmid).await?;
        self.status_of(&vm).await
    }

    /// RRD statistics of a Nephos VM (MON-01): CPU, memory, disk and network
    /// samples for one time frame. Points Proxmox has no value for are `None`.
    pub async fn vm_rrddata(
        &self,
        vmid: u32,
        timeframe: RrdTimeframe,
        cf: Option<RrdConsolidation>,
    ) -> Result<Vec<RrdPoint>> {
        let vm = self.require_vm(vmid).await?;
        let mut query = vec![("timeframe", timeframe.as_str().to_owned())];
        if let Some(cf) = cf {
            query.push(("cf", cf.as_str().to_owned()));
        }
        self.get(
            &["nodes", &vm.node, "qemu", &vm.vmid.to_string(), "rrddata"],
            &query,
        )
        .await
    }

    async fn status_of(&self, vm: &Vm) -> Result<VmStatus> {
        self.guest_status(GuestKind::Vm, &vm.node, vm.vmid).await
    }

    /// `GET .../{kind}/{vmid}/status/current`, after the caller went through the
    /// guard.
    pub(crate) async fn guest_status(
        &self,
        kind: GuestKind,
        node: &str,
        vmid: u32,
    ) -> Result<VmStatus> {
        self.get(
            &[
                "nodes",
                node,
                kind.api(),
                &vmid.to_string(),
                "status",
                "current",
            ],
            &[],
        )
        .await
    }

    /// Full-clone a Nephos VM or template into `new_vmid`, in the Nephos pool.
    /// The clone inherits the source's tags. Returns the task to wait on, or
    /// `None` when `new_vmid` already exists as a Nephos VM (retry-safe).
    pub async fn clone_vm(&self, req: &CloneRequest) -> Result<Option<Upid>> {
        self.config.guard.check_vmid(req.new_vmid)?;
        let source = self.require_vm(req.source_vmid).await?;
        if self.find_vm(req.new_vmid).await?.is_some() {
            return Ok(None);
        }
        let mut form = vec![
            ("newid", req.new_vmid.to_string()),
            ("full", "1".into()),
            ("pool", self.config.guard.pool().to_owned()),
        ];
        if let Some(name) = &req.name {
            form.push(("name", name.clone()));
        }
        for (key, value) in [("target", &req.target_node), ("storage", &req.storage)] {
            if let Some(v) = value {
                if !valid_name(v) {
                    return Err(Error::Config(format!("invalid {key} `{v}`")));
                }
                form.push((key, v.clone()));
            }
        }
        let upid = self
            .send(
                Method::POST,
                &[
                    "nodes",
                    &source.node,
                    "qemu",
                    &source.vmid.to_string(),
                    "clone",
                ],
                &[],
                &form,
            )
            .await?;
        Ok(Some(upid_from(&upid)?))
    }

    /// Change a VM's config. Refused when it would remove the Nephos tag.
    /// Setting the same values twice gives the same result.
    pub async fn set_vm_config(&self, vmid: u32, update: &VmConfigUpdate) -> Result<()> {
        let vm = self.require_vm(vmid).await?;
        let tag_removal = || GuardViolation::TagRemoval {
            vmid,
            tag: self.config.guard.tag().to_owned(),
        };
        if update.delete.iter().any(|k| k == "tags") {
            return Err(tag_removal().into());
        }
        if let Some(tags) = update.set.get("tags")
            && !self.config.guard.has_tag(tags)
        {
            return Err(tag_removal().into());
        }
        for key in update.set.keys().chain(&update.delete) {
            if !valid_config_key(key) {
                return Err(Error::Config(format!("invalid config key `{key}`")));
            }
        }
        self.put_config(&vm, update).await
    }

    /// Add a tag to a Nephos VM (for example `nephos-uid-<uuid>`). Returns
    /// `false` when it was already there.
    pub async fn add_vm_tag(&self, vmid: u32, tag: &str) -> Result<bool> {
        if !valid_tag(tag) {
            return Err(Error::Config(format!("invalid tag `{tag}`")));
        }
        let vm = self.require_vm(vmid).await?;
        if parse_tags(&vm.tags).any(|t| t == tag) {
            return Ok(false);
        }
        let tags = parse_tags(&vm.tags)
            .chain([tag])
            .collect::<Vec<_>>()
            .join(";");
        self.put_config(&vm, &VmConfigUpdate::new().set("tags", tags))
            .await?;
        Ok(true)
    }

    /// Write config keys of `vm`. **Unguarded**: it does not check the VMID,
    /// the pool or the tag. The caller must have passed the guard (or the
    /// create recovery's own checks) and must pass the config it just read, so
    /// the `digest` makes Proxmox refuse the write if the VM changed since.
    pub(crate) async fn put_config(&self, vm: &Vm, update: &VmConfigUpdate) -> Result<()> {
        // `digest` makes Proxmox refuse the write when the config changed since
        // our guard read, so the tag check cannot be raced.
        let digest = match vm.config.get("digest") {
            Some(Value::String(d)) => Some(d.clone()),
            _ => None,
        };
        let mut form: Vec<(&str, String)> = update
            .set
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        if !update.delete.is_empty() {
            form.push(("delete", update.delete.join(",")));
        }
        if form.is_empty() {
            return Ok(());
        }
        if let Some(d) = digest {
            form.push(("digest", d));
        }
        self.send(
            Method::PUT,
            &["nodes", &vm.node, "qemu", &vm.vmid.to_string(), "config"],
            &[],
            &form,
        )
        .await?;
        Ok(())
    }

    /// Start a Nephos VM. `None` when it is already running.
    pub async fn start_vm(&self, vmid: u32) -> Result<Option<Upid>> {
        self.power(vmid, "start", PowerState::Running, &[]).await
    }

    /// Power off a Nephos VM immediately. `None` when it is already stopped.
    /// Sends `overrule-shutdown=1`, so it also ends a guest shutdown task
    /// that is still running.
    pub async fn stop_vm(&self, vmid: u32) -> Result<Option<Upid>> {
        self.power(
            vmid,
            "stop",
            PowerState::Stopped,
            &[("overrule-shutdown", "1".into())],
        )
        .await
    }

    /// Ask a Nephos VM's guest to shut down (ACPI). Proxmox ends the task
    /// itself with an error after `timeout_secs` if the guest is still up.
    /// `None` when it is already stopped.
    pub async fn shutdown_vm(&self, vmid: u32, timeout_secs: u32) -> Result<Option<Upid>> {
        self.power(
            vmid,
            "shutdown",
            PowerState::Stopped,
            &[("timeout", timeout_secs.to_string())],
        )
        .await
    }

    async fn power(
        &self,
        vmid: u32,
        action: &str,
        done_when: PowerState,
        form: &[(&str, String)],
    ) -> Result<Option<Upid>> {
        let vm = self.require_vm(vmid).await?;
        if self.status_of(&vm).await?.power() == done_when {
            return Ok(None);
        }
        let upid = self
            .send(
                Method::POST,
                &[
                    "nodes",
                    &vm.node,
                    "qemu",
                    &vmid.to_string(),
                    "status",
                    action,
                ],
                &[],
                form,
            )
            .await?;
        Ok(Some(upid_from(&upid)?))
    }

    /// Delete a Nephos VM and its disks. `None` when it is already gone.
    pub async fn delete_vm(&self, vmid: u32) -> Result<Option<Upid>> {
        let Some(vm) = self.find_vm(vmid).await? else {
            return Ok(None);
        };
        let upid = self
            .send(
                Method::DELETE,
                &["nodes", &vm.node, "qemu", &vmid.to_string()],
                &[
                    ("purge", "1".into()),
                    ("destroy-unreferenced-disks", "1".into()),
                ],
                &[],
            )
            .await?;
        Ok(Some(upid_from(&upid)?))
    }

    // ---- tasks -------------------------------------------------------------

    /// Current state of a task.
    pub async fn task_status(&self, upid: &Upid) -> Result<TaskStatus> {
        self.get(
            &["nodes", upid.node(), "tasks", upid.as_str(), "status"],
            &[],
        )
        .await
    }

    /// Wait until the task stops. `Ok` for exit status `OK` or `WARNINGS`.
    /// On timeout the task keeps running; wait on the same UPID again.
    pub async fn wait_task(&self, upid: &Upid, timeout: Duration) -> Result<()> {
        let started = Instant::now();
        loop {
            let st = self.task_status(upid).await?;
            if st.status == "stopped" {
                let exit = st.exitstatus.unwrap_or_default();
                return if exit == "OK" || exit.starts_with("WARNINGS") {
                    Ok(())
                } else {
                    Err(Error::TaskFailed {
                        upid: upid.to_string(),
                        exit_status: exit,
                    })
                };
            }
            if started.elapsed() >= timeout {
                return Err(Error::TaskTimeout {
                    upid: upid.to_string(),
                    secs: timeout.as_secs(),
                });
            }
            tokio::time::sleep(self.config.task_poll_interval).await;
        }
    }

    // ---- transport (crate-private: no caller outside this crate can skip the
    // guard, and the sibling modules use the same request path) --------------

    pub(crate) async fn get<T: DeserializeOwned>(
        &self,
        path: &[&str],
        query: &[(&str, String)],
    ) -> Result<T> {
        let data = self.send(Method::GET, path, query, &[]).await?;
        serde_json::from_value(data).map_err(|e| Error::Decode(e.to_string()))
    }

    pub(crate) async fn send(
        &self,
        method: Method,
        path: &[&str],
        query: &[(&str, String)],
        form: &[(&str, String)],
    ) -> Result<Value> {
        let mut url = self.config.base_url.clone();
        url.path_segments_mut()
            .map_err(|()| Error::Config("base URL cannot carry a path".into()))?
            .pop_if_empty()
            .extend(["api2", "json"])
            .extend(path);
        debug!(%method, path = %url.path(), "proxmox request");
        let mut req = self.http.request(method, url);
        if !query.is_empty() {
            req = req.query(query);
        }
        if !form.is_empty() {
            req = req.form(form);
        }
        let resp = req.send().await?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            return Err(Error::Api {
                status: status.as_u16(),
                message: api_message(status, &body),
            });
        }
        let mut envelope: Value =
            serde_json::from_str(&body).map_err(|e| Error::Decode(e.to_string()))?;
        Ok(envelope
            .get_mut("data")
            .map(Value::take)
            .unwrap_or(Value::Null))
    }

    /// Like [`Self::send`], with form keys built at run time (`net0`, ...).
    pub(crate) async fn send_owned(
        &self,
        method: Method,
        path: &[&str],
        form: &[(String, String)],
    ) -> Result<Value> {
        let form: Vec<(&str, String)> = form.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        self.send(method, path, &[], &form).await
    }

    /// A request with a form body, deserialised into `T`.
    pub(crate) async fn send_form<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &[&str],
        form: &[(&str, String)],
    ) -> Result<T> {
        let data = self.send(method, path, &[], form).await?;
        serde_json::from_value(data).map_err(|e| Error::Decode(e.to_string()))
    }
}

/// Which Proxmox guest kind a guarded call is about. The pool, config and
/// status paths differ only in this segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuestKind {
    /// A virtual machine (`/qemu`).
    Vm,
    /// A container (`/lxc`).
    Lxc,
}

impl GuestKind {
    /// The Proxmox API path segment.
    pub(crate) fn api(self) -> &'static str {
        match self {
            Self::Vm => "qemu",
            Self::Lxc => "lxc",
        }
    }
}

/// A guest that passed the guard, with its config as read just now.
#[derive(Debug, Clone)]
pub(crate) struct Guest {
    pub(crate) vmid: u32,
    pub(crate) node: String,
    pub(crate) tags: String,
    pub(crate) config: BTreeMap<String, Value>,
}

impl From<Guest> for Vm {
    fn from(g: Guest) -> Self {
        Self {
            vmid: g.vmid,
            node: g.node,
            tags: g.tags,
            config: g.config,
        }
    }
}

/// Parameters of `PUT /config` that are not config keys. They must never be
/// settable as keys: `delete` would drop the Nephos tag behind the guard's back.
const CONTROL_PARAMS: &[&str] = &[
    "delete",
    "revert",
    "digest",
    "skiplock",
    "force",
    "background_delay",
    "node",
    "vmid",
    "pool",
    "current",
    "snapshot",
];

/// A plain config key: lower-case letters, digits and `_`, not a control parameter.
fn valid_config_key(key: &str) -> bool {
    key.len() <= 64
        && key.starts_with(|c: char| c.is_ascii_lowercase())
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !CONTROL_PARAMS.contains(&key)
}

pub(crate) fn upid_from(data: &Value) -> Result<Upid> {
    match data.as_str() {
        Some(s) => Upid::parse(s),
        None => Err(Error::Decode("expected a task ID (UPID)".into())),
    }
}

fn api_message(status: StatusCode, body: &str) -> String {
    let from_json = serde_json::from_str::<Value>(body).ok().and_then(|v| {
        let msg = v.get("message")?.as_str()?.to_owned();
        let errors = v.get("errors").map(Value::to_string);
        Some(match errors {
            Some(e) if e != "null" => format!("{msg} {e}"),
            _ => msg,
        })
    });
    from_json.unwrap_or_else(|| status.canonical_reason().unwrap_or("error").to_owned())
}
