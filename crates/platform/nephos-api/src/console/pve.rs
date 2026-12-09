//! The console backend over pve-client (ARC-01: the only way the proxy reaches Proxmox).

use futures::future::BoxFuture;
use pve_client::PveClient;

use super::{BackendError, ConsoleBackend, ConsoleKind, Credentials, Upstream};

/// The real [`ConsoleBackend`]: asks `pve-client` for a ticket through its
/// guards (ISO-01/02) and opens the node's console WebSocket with
/// [`PveClient::open_console`].
pub struct PveConsole {
    client: PveClient,
}

impl PveConsole {
    /// Wraps a connected, guarded client — the one
    /// `nephos_prov_vm::connect_pve` builds from the `proxmox_connections`
    /// row.
    pub fn new(client: PveClient) -> Self {
        Self { client }
    }
}

impl ConsoleBackend for PveConsole {
    fn open(&self, vmid: u32, kind: ConsoleKind) -> BoxFuture<'_, Result<Upstream, BackendError>> {
        Box::pin(async move {
            // Every pve-client error goes through `Display` only. None of
            // them carries the ticket: the ticket is a response body or a
            // WebSocket query parameter, and no error's `Display` shows a
            // URL with a query string (checked against pve-client's
            // `Error`). `backend_error_text_has_no_ticket` proves it.
            let ticket = match kind {
                ConsoleKind::Serial => self.client.term_ticket(vmid, Some(0)).await,
                ConsoleKind::Graphical => self.client.vnc_ticket(vmid).await,
            }
            .map_err(|e| BackendError(e.to_string()))?;
            let socket = self
                .client
                .open_console(vmid, &ticket)
                .await
                .map_err(|e| BackendError(e.to_string()))?;
            Ok(Upstream {
                credentials: Credentials {
                    user: ticket.user().into(),
                    ticket: ticket.ticket().into(),
                    password: ticket.password().map(Into::into),
                },
                socket: Box::new(socket),
            })
        })
    }
}

#[cfg(test)]
#[path = "pve_tests.rs"]
mod tests;
