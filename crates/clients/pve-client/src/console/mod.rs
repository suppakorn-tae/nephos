//! Console tickets (VM-07, VM-09). The browser never talks to Proxmox: the
//! panel asks for a `termproxy` (serial terminal) or `vncproxy` (graphical)
//! ticket here, then relays bytes over its own WebSocket (issue #44).
//!
//! Both calls go through the VM guard first (ISO-01/02). A ticket is a
//! credential for one console session, so it lives in a [`Secret`] and never
//! appears in logs or `Debug` output.

mod socket;
pub use socket::ConsoleSocket;

use serde::Deserialize;

use crate::client::{GuestKind, PveClient};
use crate::config::Secret;
use crate::error::{Error, Result};
use crate::task::Upid;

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
    port: u16,
    #[serde(default)]
    upid: Option<String>,
}

impl PveClient {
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
}
