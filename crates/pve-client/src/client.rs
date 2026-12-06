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
use url::Url;

use crate::config::{Config, TlsTrust, parse_fingerprint, pinned_tls_config};
use crate::error::{Error, GuardViolation, Result};
use crate::guard::{Guard, parse_tags, valid_name, valid_tag};
use crate::task::Upid;
use crate::types::{
    ClusterNode, ClusterStatus, ClusterStatusEntry, NodeInfo, Pool, PowerState, ResourceEntry,
    TaskStatus, Version, Vm, VmStatus, VmSummary,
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
    base: Url,
    guard: Guard,
    poll_interval: Duration,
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
            base: config.base_url,
            guard: config.guard,
            poll_interval: config.task_poll_interval,
        })
    }

    /// The guard rules in force.
    pub fn guard(&self) -> &Guard {
        &self.guard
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
        self.get(&["pools", self.guard.pool()], &[("type", "qemu".into())])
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
                self.guard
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
        self.guard.check_vmid(vmid)?;
        let pool = self.pool().await?;
        let Some(node) = pool
            .members
            .iter()
            .find(|m| m.kind == "qemu" && m.vmid == Some(vmid))
            .map(|m| m.node.clone())
        else {
            return Ok(None);
        };
        let node = node
            .filter(|n| valid_name(n))
            .ok_or_else(|| Error::Decode(format!("pool member {vmid} has no valid node")))?;
        let config: BTreeMap<String, Value> = self
            .get(&["nodes", &node, "qemu", &vmid.to_string(), "config"], &[])
            .await?;
        let tags = match config.get("tags") {
            Some(Value::String(t)) => t.clone(),
            _ => String::new(),
        };
        self.guard.check_tag(vmid, &tags)?;
        Ok(Some(Vm {
            vmid,
            node,
            tags,
            config,
        }))
    }

    pub(crate) async fn require_vm(&self, vmid: u32) -> Result<Vm> {
        self.find_vm(vmid).await?.ok_or_else(|| {
            GuardViolation::NotInPool {
                vmid,
                pool: self.guard.pool().to_owned(),
            }
            .into()
        })
    }

    /// Power state and lock of a Nephos VM.
    pub async fn vm_status(&self, vmid: u32) -> Result<VmStatus> {
        let vm = self.require_vm(vmid).await?;
        self.status_of(&vm).await
    }

    async fn status_of(&self, vm: &Vm) -> Result<VmStatus> {
        self.get(
            &[
                "nodes",
                &vm.node,
                "qemu",
                &vm.vmid.to_string(),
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
        self.guard.check_vmid(req.new_vmid)?;
        let source = self.require_vm(req.source_vmid).await?;
        if self.find_vm(req.new_vmid).await?.is_some() {
            return Ok(None);
        }
        let mut form = vec![
            ("newid", req.new_vmid.to_string()),
            ("full", "1".into()),
            ("pool", self.guard.pool().to_owned()),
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
            tag: self.guard.tag().to_owned(),
        };
        if update.delete.iter().any(|k| k == "tags") {
            return Err(tag_removal().into());
        }
        if let Some(tags) = update.set.get("tags")
            && !self.guard.has_tag(tags)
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

    async fn put_config(&self, vm: &Vm, update: &VmConfigUpdate) -> Result<()> {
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
        self.power(vmid, "start", PowerState::Running).await
    }

    /// Power off a Nephos VM immediately. `None` when it is already stopped.
    pub async fn stop_vm(&self, vmid: u32) -> Result<Option<Upid>> {
        self.power(vmid, "stop", PowerState::Stopped).await
    }

    /// Ask a Nephos VM's guest to shut down. `None` when it is already stopped.
    pub async fn shutdown_vm(&self, vmid: u32) -> Result<Option<Upid>> {
        self.power(vmid, "shutdown", PowerState::Stopped).await
    }

    async fn power(&self, vmid: u32, action: &str, done_when: PowerState) -> Result<Option<Upid>> {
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
                &[],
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
            tokio::time::sleep(self.poll_interval).await;
        }
    }

    // ---- transport (private: nothing outside this module can skip the guard) --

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
        let mut url = self.base.clone();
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

fn upid_from(data: &Value) -> Result<Upid> {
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
