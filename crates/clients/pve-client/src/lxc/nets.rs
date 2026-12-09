//! A container's network legs: `GET/PUT /nodes/{node}/lxc/{vmid}/config` `netN`.

use std::collections::BTreeMap;

use reqwest::Method;
use serde_json::Value;

use super::{Lxc, LxcNet};
use crate::{GuardViolation, PveClient, Result};

impl PveClient {
    /// The container's `netN` values as Proxmox stores them, by index.
    pub async fn lxc_nets(&self, vmid: u32) -> Result<BTreeMap<usize, String>> {
        let (_, config) = self.read_lxc_net_config(vmid).await?;
        Ok(net_keys(&config)
            .map(|(index, _, value)| (index, value.to_owned()))
            .collect())
    }

    /// Set changed `netN` values and remove extra legs in one request.
    /// Returns `false` when the legs already match.
    pub async fn set_lxc_nets(&self, vmid: u32, nets: &[LxcNet]) -> Result<bool> {
        let (lxc, config) = self.read_lxc_net_config(vmid).await?;
        let current: BTreeMap<_, _> = net_keys(&config)
            .map(|(index, key, value)| (index, (key, value)))
            .collect();
        let mut form = Vec::new();
        for (index, net) in nets.iter().enumerate() {
            let rendered = net.config(index)?;
            let ignore_mac = net.hwaddr.is_none();
            if current.get(&index).is_some_and(|(_, stored)| {
                net_properties(stored, ignore_mac) == net_properties(&rendered, ignore_mac)
            }) {
                continue;
            }
            form.push((format!("net{index}"), rendered));
        }
        let delete = current
            .range(nets.len()..)
            .map(|(_, (key, _))| *key)
            .collect::<Vec<_>>()
            .join(",");
        if !delete.is_empty() {
            form.push(("delete".into(), delete));
        }
        if form.is_empty() {
            return Ok(false);
        }

        // Tie the PUT to the configuration whose tag and legs we checked.
        if let Some(Value::String(digest)) = config.get("digest") {
            form.push(("digest".into(), digest.clone()));
        }
        self.send_owned(
            Method::PUT,
            &["nodes", &lxc.node, "lxc", &vmid.to_string(), "config"],
            &form,
        )
        .await?;
        Ok(true)
    }

    async fn read_lxc_net_config(&self, vmid: u32) -> Result<(Lxc, BTreeMap<String, Value>)> {
        let lxc = self
            .find_lxc(vmid)
            .await?
            .ok_or_else(|| GuardViolation::NotInPool {
                vmid,
                pool: self.guard().pool().to_owned(),
            })?;
        let config: BTreeMap<String, Value> = self
            .get(
                &["nodes", &lxc.node, "lxc", &vmid.to_string(), "config"],
                &[],
            )
            .await?;
        let tags = config.get("tags").and_then(Value::as_str).unwrap_or("");
        self.guard().check_tag(vmid, tags)?;
        Ok((lxc, config))
    }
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
    use axum::response::IntoResponse;
    use serde_json::json;

    use super::*;
    use crate::{Config, Error};

    const VMID: u32 = 10_100;
    const DIGEST: &str = "1234567890123456789012345678901234567890";
    const CONFIG_PATH: &str = "/api2/json/nodes/node-1/lxc/10100/config";

    type Requests = Arc<Mutex<Vec<(Method, String, Bytes)>>>;

    async fn fake_pve(mut config: Value) -> (PveClient, Requests) {
        config["tags"] = json!("nephos-managed");
        let requests: Requests = Arc::default();
        let app = Router::new()
            .fallback(
                move |State(requests): State<Requests>, method: Method, uri: Uri, body: Bytes| {
                    let config = config.clone();
                    async move {
                        requests.lock().unwrap().push((
                            method.clone(),
                            uri.path().to_owned(),
                            body,
                        ));
                        let data = match (method, uri.path()) {
                            (Method::GET, "/api2/json/pools/nephos")
                                if uri.query() == Some("type=lxc") =>
                            {
                                json!({
                                    "members": [{"type": "lxc", "vmid": VMID, "node": "node-1"}],
                                })
                            }
                            (Method::GET, CONFIG_PATH) => config,
                            (Method::PUT, CONFIG_PATH) => Value::Null,
                            _ => return StatusCode::NOT_IMPLEMENTED.into_response(),
                        };
                        axum::Json(json!({"data": data})).into_response()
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

    #[tokio::test]
    async fn reads_net_keys_by_index() {
        let (client, _) = fake_pve(json!({
            "net10": "bridge=vmbr1,name=eth10,type=veth",
            "net2": "bridge=vmbr0,name=eth2,type=veth",
            "networks": "ignored",
            "net+5": "ignored",
        }))
        .await;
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
        let (client, requests) =
            fake_pve(json!({"net0": "bridge=vmbr0,ip=dhcp,name=eth0,type=veth"})).await;
        let desired = [LxcNet::new("vmbr0").dhcp()];
        assert!(!client.set_lxc_nets(VMID, &desired).await.unwrap());
        assert!(!client.set_lxc_nets(VMID, &desired).await.unwrap());
        assert!(requests.lock().unwrap().iter().all(|r| r.0 == Method::GET));
    }

    #[tokio::test]
    async fn adds_a_leg_and_deletes_extra_ones_in_one_put() {
        let (client, requests) = fake_pve(json!({
            "digest": DIGEST,
            "net0": "name=eth0,bridge=vmbr0",
            "net2": "name=eth2,bridge=vmbr2",
            "net10": "name=eth10,bridge=vmbr10",
        }))
        .await;
        let desired = [LxcNet::new("vmbr0"), LxcNet::new("vmbr1").dhcp()];
        assert!(client.set_lxc_nets(VMID, &desired).await.unwrap());
        let requests = requests.lock().unwrap();
        let mutations: Vec<_> = requests.iter().filter(|r| r.0 != Method::GET).collect();
        let [(method, path, body)] = mutations.as_slice() else {
            panic!("expected one mutation: {mutations:?}");
        };
        assert_eq!(*method, Method::PUT);
        assert_eq!(path, CONFIG_PATH);
        let form: BTreeMap<_, _> = url::form_urlencoded::parse(body).into_owned().collect();
        assert_eq!(
            form,
            BTreeMap::from([
                ("delete".into(), "net2,net10".into()),
                ("digest".into(), DIGEST.into()),
                ("net1".into(), "name=eth1,bridge=vmbr1,ip=dhcp".into()),
            ])
        );
    }

    #[tokio::test]
    async fn generated_hwaddr_does_not_count_as_a_change() {
        let (client, requests) = fake_pve(json!({
            "net0": "bridge=vmbr0,hwaddr=BC:24:11:00:00:01,name=eth0,type=veth",
        }))
        .await;
        assert!(
            !client
                .set_lxc_nets(VMID, &[LxcNet::new("vmbr0")])
                .await
                .unwrap()
        );
        assert!(requests.lock().unwrap().iter().all(|r| r.0 == Method::GET));
        let desired = [LxcNet::new("vmbr0").mac("BC:24:11:00:00:02")];
        assert!(client.set_lxc_nets(VMID, &desired).await.unwrap());
    }

    #[tokio::test]
    async fn a_container_outside_the_nephos_range_is_refused() {
        let (client, requests) = fake_pve(json!({})).await;
        for result in [
            client.lxc_nets(9_999).await.map(|_| false),
            client.set_lxc_nets(9_999, &[]).await,
        ] {
            assert!(matches!(
                result,
                Err(Error::Guard(GuardViolation::VmidOutOfRange { .. }))
            ));
        }
        assert!(requests.lock().unwrap().is_empty());
    }
}
