//! Console tickets (VM-07, VM-09). The browser never talks to Proxmox: the
//! panel asks for a `termproxy` (serial terminal) or `vncproxy` (graphical)
//! ticket here, then relays bytes over its own WebSocket (issue #44).
//!
//! Both calls go through the VM guard first (ISO-01/02). A ticket is a
//! credential for one console session, so it lives in a [`Secret`] and never
//! appears in logs or `Debug` output.

mod socket;
pub use socket::ConsoleSocket;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::client::{GuestKind, PveClient};
use crate::config::Secret;
use crate::error::{Error, Result};
use crate::task::Upid;

/// Proxmox sends console ports as numbers or strings (9.3 answers vncproxy
/// with `"port": "5900"`); accept both forms, still validating the u16 range.
fn flex_port<'de, D>(d: D) -> std::result::Result<u16, D::Error>
where
    D: Deserializer<'de>,
{
    match Value::deserialize(d)? {
        Value::Number(n) => n
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| D::Error::custom("console port out of u16 range")),
        Value::String(s) => s
            .parse()
            .map_err(|e| D::Error::custom(format!("invalid console port {s:?}: {e}"))),
        other => Err(D::Error::custom(format!(
            "expected a number or string console port, got {other}"
        ))),
    }
}

/// A console ticket, valid for one short session.
#[derive(Debug, Clone)]
pub struct ConsoleTicket {
    user: String,
    ticket: Secret,
    password: Option<Secret>,
    cert: Option<String>,
    port: u16,
    upid: Option<Upid>,
}

impl ConsoleTicket {
    /// The Proxmox user the ticket belongs to.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// The ticket string the console proxy presents to Proxmox.
    pub fn ticket(&self) -> &str {
        self.ticket.expose()
    }

    /// The VNC password, when Proxmox generated one.
    pub fn password(&self) -> Option<&str> {
        self.password.as_ref().map(Secret::expose)
    }

    /// The VNC certificate (PEM), when Proxmox returned one.
    pub fn cert(&self) -> Option<&str> {
        self.cert.as_deref()
    }

    /// TCP port of the proxy on the node.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The task that owns the proxy, while it runs.
    pub fn upid(&self) -> Option<&Upid> {
        self.upid.as_ref()
    }
}

#[derive(Debug, Deserialize)]
struct TermProxyResponse {
    #[serde(default)]
    user: String,
    ticket: String,
    #[serde(deserialize_with = "flex_port")]
    port: u16,
    #[serde(default)]
    upid: Option<String>,
}

#[derive(Debug, Deserialize)]
struct VncProxyResponse {
    #[serde(default)]
    user: String,
    ticket: String,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    cert: Option<String>,
    #[serde(deserialize_with = "flex_port")]
    port: u16,
    #[serde(default)]
    upid: Option<String>,
}

impl PveClient {
    /// Bytes read by a guarded, running VM from its virtual disks.
    pub async fn console_disk_reads(&self, vmid: u32) -> Result<u64> {
        #[derive(Deserialize)]
        struct DiskReads {
            #[serde(default)]
            diskread: u64,
        }
        let vm = self.require_guest(GuestKind::Vm, vmid).await?;
        let stats: DiskReads = self
            .get(
                &[
                    "nodes",
                    &vm.node,
                    "qemu",
                    &vmid.to_string(),
                    "status",
                    "current",
                ],
                &[],
            )
            .await?;
        Ok(stats.diskread)
    }

    /// A serial-console ticket (VM-09). `serial` is 0 to 3 for `serial0` to
    /// `serial3`; `None` opens the default display.
    ///
    /// Tickets are stateless and short-lived, so calling this twice is fine.
    pub async fn term_ticket(&self, vmid: u32, serial: Option<u32>) -> Result<ConsoleTicket> {
        let mut form = Vec::new();
        if let Some(serial) = serial {
            if serial > 3 {
                return Err(Error::Config(format!("invalid serial port {serial}")));
            }
            form.push(("serial", format!("serial{serial}")));
        }
        let vm = self.require_guest(GuestKind::Vm, vmid).await?;
        let data: TermProxyResponse = self
            .send_form(
                reqwest::Method::POST,
                &["nodes", &vm.node, "qemu", &vmid.to_string(), "termproxy"],
                &form,
            )
            .await?;
        Ok(ConsoleTicket {
            user: data.user,
            ticket: Secret::new(data.ticket),
            password: None,
            cert: None,
            port: data.port,
            upid: parse_upid(data.upid)?,
        })
    }

    /// A graphical-console ticket (VM-07), prepared for a WebSocket upgrade.
    pub async fn vnc_ticket(&self, vmid: u32) -> Result<ConsoleTicket> {
        let vm = self.require_guest(GuestKind::Vm, vmid).await?;
        let data: VncProxyResponse = self
            .send_form(
                reqwest::Method::POST,
                &["nodes", &vm.node, "qemu", &vmid.to_string(), "vncproxy"],
                &[("websocket", "1".to_owned())],
            )
            .await?;
        Ok(ConsoleTicket {
            user: data.user,
            ticket: Secret::new(data.ticket),
            password: data.password.map(Secret::new),
            cert: data.cert,
            port: data.port,
            upid: parse_upid(data.upid)?,
        })
    }
}

fn parse_upid(upid: Option<String>) -> Result<Option<Upid>> {
    match upid.as_deref() {
        None | Some("") => Ok(None),
        Some(raw) => Upid::parse(raw).map(Some),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tickets_keep_the_secret_out_of_debug() {
        let t = ConsoleTicket {
            user: "nephos@pve!panel".into(),
            ticket: Secret::new("PVEVNC:secret-ticket"),
            password: Some(Secret::new("vnc-password")),
            cert: None,
            port: 5900,
            upid: None,
        };
        assert_eq!(t.ticket(), "PVEVNC:secret-ticket");
        assert_eq!(t.password(), Some("vnc-password"));
        let debug = format!("{t:?}");
        assert!(!debug.contains("secret-ticket"));
        assert!(!debug.contains("vnc-password"));
    }

    #[test]
    fn empty_upid_is_none_and_garbage_is_an_error() {
        assert!(parse_upid(None).unwrap().is_none());
        assert!(parse_upid(Some(String::new())).unwrap().is_none());
        assert!(parse_upid(Some("nope".into())).is_err());
    }

    #[test]
    fn console_ports_accept_number_and_string_forms() {
        // PVE 9.3 answers vncproxy with the port as a JSON string; numbers
        // must keep working, and garbage must still fail (both endpoints).
        let vnc_number: VncProxyResponse =
            serde_json::from_str(r#"{"ticket":"t","port":5900}"#).unwrap();
        let vnc_string: VncProxyResponse =
            serde_json::from_str(r#"{"ticket":"t","port":"5901"}"#).unwrap();
        assert_eq!(vnc_number.port, 5900);
        assert_eq!(vnc_string.port, 5901);

        let term_number: TermProxyResponse =
            serde_json::from_str(r#"{"ticket":"t","port":5900}"#).unwrap();
        let term_string: TermProxyResponse =
            serde_json::from_str(r#"{"ticket":"t","port":"5902"}"#).unwrap();
        assert_eq!(term_number.port, 5900);
        assert_eq!(term_string.port, 5902);

        assert!(
            serde_json::from_str::<VncProxyResponse>(r#"{"ticket":"t","port":70000}"#).is_err(),
            "out-of-range number must fail"
        );
        assert!(
            serde_json::from_str::<VncProxyResponse>(r#"{"ticket":"t","port":"nope"}"#).is_err(),
            "unparseable string must fail"
        );
    }
}
