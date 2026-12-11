//! A container's network legs: `GET/PUT /nodes/{node}/lxc/{vmid}/config` `netN`.

use std::collections::BTreeMap;
use std::{future::Future, pin::Pin};

use reqwest::Method;
use serde_json::Value;

use super::{Lxc, LxcNet};
use crate::{Error, GuardViolation, PveClient, Result};

const LIVE_DELETE_INDEX_LIMIT: usize = 10;

/// A guarded network update that is sent only when awaited.
pub type PreparedLxcNets<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

impl PveClient {
    /// The container's effective `netN` values, including pending changes, by index.
    pub async fn lxc_nets(&self, vmid: u32) -> Result<BTreeMap<usize, String>> {
        let (_, config) = self.read_lxc_net_config(vmid).await?;
        Ok(net_keys(&config)
            .map(|(index, _, value)| (index, value.to_owned()))
            .collect())
    }

    /// Set changed `netN` values and remove extra legs in one request.
    /// Returns `true` after a successful PUT. Proxmox can queue changes for later.
    pub async fn set_lxc_nets(&self, vmid: u32, nets: &[LxcNet]) -> Result<bool> {
        match self.prepare_lxc_nets(vmid, nets).await? {
            Some(update) => update.await.map(|()| true),
            None => Ok(false),
        }
    }

    /// Read and guard the config before preparing a network update.
    pub async fn prepare_lxc_nets(
        &self,
        vmid: u32,
        nets: &[LxcNet],
    ) -> Result<Option<PreparedLxcNets<'_>>> {
        let (lxc, effective_config) = self.read_lxc_net_config(vmid).await?;
        let current_config = self
            .get_lxc_net_config(&lxc, &[("current", "1".into())])
            .await?;
        let digest = effective_config
            .get("digest")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Decode(format!("container {vmid} config has no digest")))?;
        if current_config.get("digest").and_then(Value::as_str) != Some(digest) {
            return Err(Error::Decode(format!(
                "container {vmid} config changed between reads; retry"
            )));
        }
        let effective = indexed_nets(&effective_config);
        let current = indexed_nets(&current_config);
        let mut form = Vec::new();
        for (index, net) in nets.iter().enumerate() {
            let mut rendered = net.config(index)?;
            let ignore_mac = net.hwaddr.is_none();
            let desired = net_properties(&rendered, ignore_mac);
            let effective_value = effective.get(&index).map(|(_, value)| *value);
            let current_value = current.get(&index).map(|(_, value)| *value);
            let matches = |stored: Option<&str>| {
                stored.is_some_and(|value| net_properties(value, ignore_mac) == desired)
            };
            if matches(current_value) && matches(effective_value) {
                continue;
            }
            // Omitting the existing MAC can make Proxmox recreate the live interface.
            if ignore_mac
                && let Some(mac) = current_value
                    .and_then(stored_mac)
                    .or_else(|| effective_value.and_then(stored_mac))
            {
                rendered = net.clone().mac(mac).config(index)?;
            }
            form.push((format!("net{index}"), rendered));
        }
        let mut delete: BTreeMap<_, _> = effective
            .range(nets.len()..)
            .map(|(&index, &(key, _))| (index, key))
            .collect();
        // A failed live removal may only be visible in the current config.
        // Proxmox queues removals of net10 and higher while the container is running.
        delete.extend(
            current
                .range(nets.len()..)
                .take_while(|(index, _)| **index < LIVE_DELETE_INDEX_LIMIT)
                .map(|(&index, &(key, _))| (index, key)),
        );
        if !delete.is_empty() {
            let keys = delete.into_values().collect::<Vec<_>>().join(",");
            form.push(("delete".into(), keys));
        }
        if form.is_empty() {
            return Ok(None);
        }

        // Tie the PUT to the configuration whose tag and legs we checked.
        form.push(("digest".into(), digest.to_owned()));
        Ok(Some(Box::pin(async move {
            self.send_owned(
                Method::PUT,
                &["nodes", &lxc.node, "lxc", &vmid.to_string(), "config"],
                &form,
            )
            .await
            .map(drop)
        })))
    }

    async fn read_lxc_net_config(&self, vmid: u32) -> Result<(Lxc, BTreeMap<String, Value>)> {
        let lxc = self
            .find_lxc(vmid)
            .await?
            .ok_or_else(|| GuardViolation::NotInPool {
                vmid,
                pool: self.guard().pool().to_owned(),
            })?;
        let config = self.get_lxc_net_config(&lxc, &[]).await?;
        Ok((lxc, config))
    }

    async fn get_lxc_net_config(
        &self,
        lxc: &Lxc,
        query: &[(&str, String)],
    ) -> Result<BTreeMap<String, Value>> {
        let vmid = lxc.vmid;
        let config: BTreeMap<String, Value> = self
            .get(
                &["nodes", &lxc.node, "lxc", &vmid.to_string(), "config"],
                query,
            )
            .await?;
        let tags = config.get("tags").and_then(Value::as_str).unwrap_or("");
        self.guard().check_tag(vmid, tags)?;
        Ok(config)
    }
}

fn indexed_nets(config: &BTreeMap<String, Value>) -> BTreeMap<usize, (&str, &str)> {
    net_keys(config)
        .map(|(index, key, value)| (index, (key, value)))
        .collect()
}

fn stored_mac(value: &str) -> Option<&str> {
    value
        .split(',')
        .find_map(|field| field.strip_prefix("hwaddr="))
}

fn net_keys(config: &BTreeMap<String, Value>) -> impl Iterator<Item = (usize, &str, &str)> {
    config.iter().filter_map(|(key, value)| {
        let suffix = key.strip_prefix("net")?;
        if !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let index = suffix.parse().ok()?;
        Some((index, key.as_str(), value.as_str()?))
    })
}

fn net_properties(config: &str, ignore_mac: bool) -> Vec<&str> {
    // Proxmox can reorder the fields and adds the implicit interface type.
    let mut properties: Vec<_> = config
        .split(',')
        .filter(|part| {
            !part.split_once('=').is_some_and(|(key, value)| {
                (ignore_mac && key == "hwaddr") || (key == "type" && value == "veth")
            })
        })
        .collect();
    properties.sort_unstable();
    properties
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{StatusCode, Uri};
    use serde_json::json;

    use super::*;
    use crate::Config;

    const VMID: u32 = 10_100;
    const DIGEST: &str = "1234567890123456789012345678901234567890";
    const CONFIG_PATH: &str = "/api2/json/nodes/node-1/lxc/10100/config";
    const UPDATED_NET: &str = "name=eth0,bridge=vmbr1,hwaddr=BC:24:11:00:00:01";
    type Requests = Arc<Mutex<Vec<(Method, Bytes)>>>;

    async fn fake_pve(mut effective: Value, current: Option<Value>) -> (PveClient, Requests) {
        let mut current = current.unwrap_or_else(|| effective.clone());
        for config in [&mut effective, &mut current] {
            config["tags"] = json!("nephos-managed");
            if config["digest"].is_null() {
                config["digest"] = json!(DIGEST);
            }
        }
        let requests = Requests::default();
        let pool = json!({"members": [{"type": "lxc", "vmid": VMID, "node": "node-1"}]});
        let app = Router::new()
            .fallback(
                move |State(log): State<Requests>, method: Method, uri: Uri, body: Bytes| {
                    log.lock().unwrap().push((method.clone(), body));
                    let reply = match (method, uri.path(), uri.query()) {
                        (Method::GET, "/api2/json/pools/nephos", Some("type=lxc")) => {
                            Some(pool.clone())
                        }
                        (Method::GET, CONFIG_PATH, Some("current=1")) => Some(current.clone()),
                        (Method::GET, CONFIG_PATH, None) => Some(effective.clone()),
                        (Method::PUT, CONFIG_PATH, None) => Some(Value::Null),
                        _ => None,
                    };
                    async move {
                        let data = reply.ok_or(StatusCode::NOT_IMPLEMENTED)?;
                        Ok::<_, StatusCode>(axum::Json(json!({"data": data})))
                    }
                },
            )
            .with_state(requests.clone());
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        let config = Config::new(&url, "nephos@pve!panel", "fake-secret").unwrap();
        (PveClient::new(config).unwrap(), requests)
    }

    fn only_put(requests: &Requests) -> BTreeMap<String, String> {
        let requests = requests.lock().unwrap();
        let mutations: Vec<_> = requests.iter().filter(|r| r.0 != Method::GET).collect();
        let [(Method::PUT, body)] = mutations.as_slice() else {
            panic!("expected one PUT: {mutations:?}");
        };
        url::form_urlencoded::parse(body).into_owned().collect()
    }

    #[tokio::test]
    async fn reads_net_keys_by_index() {
        let config = json!({
            "net10": "bridge=vmbr1,name=eth10,type=veth",
            "net2": "bridge=vmbr0,name=eth2,type=veth",
            "networks": "ignored",
            "net+5": "ignored",
        });
        let (client, _) = fake_pve(config, None).await;
        assert_eq!(
            client.lxc_nets(VMID).await.unwrap(),
            BTreeMap::from([
                (2, "bridge=vmbr0,name=eth2,type=veth".into()),
                (10, "bridge=vmbr1,name=eth10,type=veth".into()),
            ])
        );
    }

    #[tokio::test]
    async fn unchanged_legs_send_nothing() {
        let config = json!({"net0": "bridge=vmbr0,ip=dhcp,name=eth0,type=veth"});
        let (client, requests) = fake_pve(config, None).await;
        let desired = [LxcNet::new("vmbr0").dhcp()];
        assert!(!client.set_lxc_nets(VMID, &desired).await.unwrap());
        assert!(requests.lock().unwrap().iter().all(|r| r.0 == Method::GET));
    }

    #[tokio::test]
    async fn adds_a_leg_and_deletes_extra_ones_in_one_put() {
        let effective =
            json!({"net0": "name=eth0,bridge=vmbr0", "net10": "name=eth10,bridge=vmbr10"});
        let mut current = effective.clone();
        current["net2"] = json!("name=eth2,bridge=vmbr2");
        let (client, requests) = fake_pve(effective, Some(current)).await;
        let desired = [LxcNet::new("vmbr0"), LxcNet::new("vmbr1").dhcp()];
        assert!(client.set_lxc_nets(VMID, &desired).await.unwrap());
        assert_eq!(
            only_put(&requests),
            BTreeMap::from([
                ("delete".into(), "net2,net10".into()),
                ("digest".into(), DIGEST.into()),
                ("net1".into(), "name=eth1,bridge=vmbr1,ip=dhcp".into()),
            ])
        );
    }

    #[tokio::test]
    async fn generated_hwaddr_does_not_count_as_a_change() {
        let config = json!({"net0": "bridge=vmbr0,hwaddr=BC:24:11:00:00:01,name=eth0,type=veth"});
        let (client, requests) = fake_pve(config, None).await;
        let desired = [LxcNet::new("vmbr0")];
        assert!(!client.set_lxc_nets(VMID, &desired).await.unwrap());
        assert!(requests.lock().unwrap().iter().all(|r| r.0 == Method::GET));
        let desired = [LxcNet::new("vmbr0").mac("BC:24:11:00:00:02")];
        assert!(client.set_lxc_nets(VMID, &desired).await.unwrap());
    }

    #[tokio::test]
    async fn retry_replays_pending_leg_and_keeps_current_mac() {
        let effective =
            json!({"net0": "bridge=vmbr1,hwaddr=BC:24:11:00:00:02,name=eth0,type=veth"});
        let current = json!({"net0": "bridge=vmbr0,hwaddr=BC:24:11:00:00:01,name=eth0,type=veth"});
        let (client, requests) = fake_pve(effective, Some(current)).await;
        let desired = [LxcNet::new("vmbr1")];
        assert!(client.set_lxc_nets(VMID, &desired).await.unwrap());
        assert_eq!(only_put(&requests)["net0"], UPDATED_NET);
    }

    #[tokio::test]
    async fn a_container_outside_the_nephos_range_is_refused() {
        let (client, requests) = fake_pve(json!({}), None).await;
        let read = client.lxc_nets(9_999).await.map(drop);
        let write = client.set_lxc_nets(9_999, &[]).await.map(drop);
        for result in [read, write] {
            assert!(matches!(
                result,
                Err(Error::Guard(GuardViolation::VmidOutOfRange { .. }))
            ));
        }
        assert!(requests.lock().unwrap().is_empty());
    }
}
