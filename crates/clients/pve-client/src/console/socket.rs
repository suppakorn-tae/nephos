//! The console WebSocket to a node, opened through the VM guard.

use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures::{Sink, Stream};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderValue};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
};
use url::Url;

use crate::client::{GuestKind, PveClient};
use crate::config::{TlsTrust, parse_fingerprint, pinned_tls_config};
use crate::console::ConsoleTicket;
use crate::error::{Error, Result};

/// An open console WebSocket: one binary message per item, both ways.
///
/// Text frames from Proxmox arrive as their bytes; ping/pong are answered
/// inside tungstenite and never surface; a close ends the stream.
pub struct ConsoleSocket {
    inner: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl fmt::Debug for ConsoleSocket {
    /// Prints `ConsoleSocket(..)`. The socket's URL carries the ticket, so
    /// the contents (and the `Debug` of the stream under it) are never shown.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ConsoleSocket(..)")
    }
}

impl Stream for ConsoleSocket {
    type Item = std::io::Result<Vec<u8>>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match Pin::new(&mut self.inner).poll_next(cx) {
                Poll::Ready(Some(Ok(message))) => match message {
                    Message::Binary(bytes) => return Poll::Ready(Some(Ok(bytes.to_vec()))),
                    Message::Text(text) => {
                        return Poll::Ready(Some(Ok(text.as_str().as_bytes().to_vec())));
                    }
                    // A close ends the stream.
                    Message::Close(_) => return Poll::Ready(None),
                    // Ping/pong are answered inside tungstenite; never data.
                    Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
                },
                Poll::Ready(Some(Err(e))) => {
                    return Poll::Ready(Some(Err(std::io::Error::other(e))));
                }
                // The peer closed (handshake done or connection gone): end.
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl Sink<Vec<u8>> for ConsoleSocket {
    type Error = std::io::Error;

    fn poll_ready(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), Self::Error>> {
        Pin::new(&mut self.inner).poll_ready(cx).map_err(io_error)
    }

    fn start_send(mut self: Pin<&mut Self>, item: Vec<u8>) -> std::result::Result<(), Self::Error> {
        Pin::new(&mut self.inner)
            .start_send(Message::Binary(item.into()))
            .map_err(io_error)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), Self::Error>> {
        Pin::new(&mut self.inner).poll_flush(cx).map_err(io_error)
    }

    fn poll_close(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), Self::Error>> {
        Pin::new(&mut self.inner).poll_close(cx).map_err(io_error)
    }
}

fn io_error(e: tokio_tungstenite::tungstenite::Error) -> std::io::Error {
    std::io::Error::other(e)
}

impl PveClient {
    /// Opens `wss://<api host>/api2/json/nodes/{node}/qemu/{vmid}/vncwebsocket?port={port}&vncticket={ticket}`
    /// for a ticket from `term_ticket` or `vnc_ticket`. Finds the VM with
    /// `require_guest(GuestKind::Vm, vmid)` first, so a non-Nephos VMID is
    /// refused (ISO-01/02).
    ///
    /// Host, port and TLS trust come from the client's own [`Config`][crate::Config];
    /// auth is the same `PVEAPIToken` header as the HTTP calls. The URL holds
    /// the ticket, so it is never logged.
    pub async fn open_console(&self, vmid: u32, ticket: &ConsoleTicket) -> Result<ConsoleSocket> {
        // The guard first: a non-Nephos VMID never reaches the node (ISO-01/02).
        let vm = self.require_guest(GuestKind::Vm, vmid).await?;
        let url = console_url(&self.config.base_url, &vm.node, vmid, ticket)?;
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|e| Error::Console(format!("console request: {e}")))?;
        let auth = HeaderValue::from_str(&format!(
            "PVEAPIToken={}={}",
            self.config.token_id,
            self.config.token_secret.expose()
        ))
        .map_err(|_| Error::Console("token contains invalid characters".into()))?;
        request.headers_mut().insert(AUTHORIZATION, auth);
        // Never log `url` or `request`: both carry the ticket.
        let (inner, _upgrade) = connect_async_tls_with_config(
            request,
            None,
            false,
            console_connector(&self.config.trust)?,
        )
        .await
        .map_err(|e| Error::Console(format!("could not open: {e}")))?;
        Ok(ConsoleSocket { inner })
    }
}

/// The `vncwebsocket` URL for a guarded VM and its ticket. The ticket is
/// percent-encoded into the query by `query_pairs_mut`.
fn console_url(base: &Url, node: &str, vmid: u32, ticket: &ConsoleTicket) -> Result<Url> {
    let mut url = base.clone();
    url.set_scheme(if base.scheme() == "https" {
        "wss"
    } else {
        "ws"
    })
    .map_err(|()| Error::Config("console URL scheme not supported".into()))?;
    url.path_segments_mut()
        .map_err(|()| Error::Config("base URL cannot carry a path".into()))?
        .pop_if_empty()
        .extend(["api2", "json"])
        .extend(["nodes", node, "qemu", &vmid.to_string(), "vncwebsocket"]);
    url.query_pairs_mut()
        .append_pair("port", &ticket.port().to_string())
        .append_pair("vncticket", ticket.ticket());
    Ok(url)
}

/// The TLS connector for the client's trust mode. `None` lets tokio-tungstenite
/// build its default (system roots), matching the HTTP client's `System`
/// trust; a fingerprint reuses the same pinned verifier the HTTP client uses
/// ([`pinned_tls_config`]).
fn console_connector(trust: &TlsTrust) -> Result<Option<Connector>> {
    match trust {
        TlsTrust::System => Ok(None),
        TlsTrust::Fingerprint(fp) => Ok(Some(Connector::Rustls(Arc::new(pinned_tls_config(
            parse_fingerprint(fp)?,
        )?)))),
        TlsTrust::CaPem(_) => Err(Error::Config(
            "CaPem trust is not supported for the console WebSocket; \
             use System or Fingerprint"
                .into(),
        )),
    }
}
