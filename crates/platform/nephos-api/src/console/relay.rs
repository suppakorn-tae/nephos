//! The byte relay between the browser and Proxmox, for both console kinds.
//!
//! The browser speaks a plain protocol to Nephos and never sees a Proxmox
//! ticket or password: this module logs in to Proxmox with the ticket the
//! backend returned and then copies bytes.
//!
//! - Serial (`termproxy`): the browser sends binary frames (terminal input)
//!   and text frames (`{"type":"resize","cols":80,"rows":24}`); Proxmox wants
//!   `0:<len>:<data>` and `1:<cols>:<rows>:` frames, a login line first and
//!   a keep-alive `2` now and then.
//! - Graphical (`vncproxy`): the browser speaks RFB (noVNC). Proxmox's RFB
//!   server wants the one-time VNC password, so this module answers its
//!   challenge itself and presents the browser an RFB server that needs no
//!   password; after the handshake it is a raw copy.

use std::io;
use std::time::Duration;

use des::Des;
use des::cipher::{BlockCipherEncrypt, KeyInit};
use futures::future::BoxFuture;
use futures::{Sink, SinkExt, Stream, StreamExt};
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use super::Credentials;

/// A message from the browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Down {
    /// A binary frame: terminal input, or RFB bytes.
    Data(Vec<u8>),
    /// A text frame: a serial control message (resize).
    Text(String),
}

/// How often the serial keep-alive is sent to Proxmox and access is checked
/// again while a session is open.
#[derive(Debug, Clone, Copy)]
pub(super) struct Timing {
    pub(super) keepalive: Duration,
    pub(super) recheck: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            keepalive: Duration::from_secs(30),
            recheck: Duration::from_secs(30),
        }
    }
}

/// Proxmox's terminal proxy takes input in pieces this size at most.
const INPUT_CHUNK: usize = 4096;
/// The largest terminal size a resize may ask for.
const MAX_DIMENSION: u16 = 1000;

/// Asks "may this person still use the console?" (session alive, still a
/// project member with write access). `false` ends the session.
pub(super) type Recheck = Box<dyn FnMut() -> BoxFuture<'static, bool> + Send>;

/// Why a session ended abnormally. The detail goes to the log only.
#[derive(Debug, thiserror::Error)]
pub(super) enum RelayError {
    #[error("proxmox refused the console login")]
    LoginRefused,
    #[error("unsupported console protocol: {0}")]
    Protocol(&'static str),
    #[error("console stream closed during the handshake")]
    Closed,
    #[error("console stream error: {0}")]
    Io(#[from] io::Error),
}

/// Serial console: log in, then translate frames both ways until either
/// side closes or `recheck` fails.
pub(super) async fn serial<D, U>(
    mut down: D,
    mut up: U,
    login: &Credentials,
    timing: Timing,
    mut recheck: Recheck,
) -> Result<(), RelayError>
where
    D: Stream<Item = io::Result<Down>> + Sink<Vec<u8>, Error = io::Error> + Unpin,
    U: Stream<Item = io::Result<Vec<u8>>> + Sink<Vec<u8>, Error = io::Error> + Unpin,
{
    up.send(format!("{}:{}\n", login.user, login.ticket).into_bytes())
        .await?;
    let first = up.next().await.ok_or(RelayError::Closed)??;
    let Some(rest) = first.strip_prefix(b"OK") else {
        return Err(RelayError::LoginRefused);
    };
    if !rest.is_empty() {
        down.send(rest.to_vec()).await?;
    }

    let mut keepalive = ticker(timing.keepalive);
    let mut check = ticker(timing.recheck);
    loop {
        tokio::select! {
            message = down.next() => match message {
                Some(Ok(Down::Data(bytes))) => {
                    for chunk in bytes.chunks(INPUT_CHUNK) {
                        up.send(input_frame(chunk)).await?;
                    }
                }
                Some(Ok(Down::Text(text))) => {
                    if let Some(frame) = resize_frame(&text) {
                        up.send(frame).await?;
                    }
                }
                Some(Err(error)) => return Err(error.into()),
                None => return Ok(()),
            },
            message = up.next() => match message {
                Some(Ok(bytes)) => down.send(bytes).await?,
                Some(Err(error)) => return Err(error.into()),
                None => return Ok(()),
            },
            _ = keepalive.tick() => up.send(b"2".to_vec()).await?,
            _ = check.tick() => if !recheck().await { return Ok(()) },
        }
    }
}

/// Graphical console: answer Proxmox's RFB password challenge, present the
/// browser a passwordless RFB server, then copy bytes both ways.
pub(super) async fn graphical<D, U>(
    mut down: D,
    mut up: U,
    login: &Credentials,
    timing: Timing,
    mut recheck: Recheck,
) -> Result<(), RelayError>
where
    D: Stream<Item = io::Result<Down>> + Sink<Vec<u8>, Error = io::Error> + Unpin,
    U: Stream<Item = io::Result<Vec<u8>>> + Sink<Vec<u8>, Error = io::Error> + Unpin,
{
    let password = login.password.as_deref().ok_or(RelayError::LoginRefused)?;
    // The bytes that arrive in the same message as the end of the handshake
    // are not lost: `Buffered` keeps what was read past what was asked for.
    let mut upstream = Buffered::default();
    let mut browser = Buffered::default();

    // Proxmox side: version, security types, VNC authentication.
    let version = upstream.take(&mut up, 12).await?;
    if version != b"RFB 003.008\n" && version != b"RFB 003.007\n" {
        return Err(RelayError::Protocol("RFB version"));
    }
    up.send(version).await?;
    let count = usize::from(upstream.take(&mut up, 1).await?[0]);
    if count == 0 {
        return Err(RelayError::Protocol("no security types"));
    }
    if !upstream.take(&mut up, count).await?.contains(&2) {
        return Err(RelayError::Protocol("no VNC authentication"));
    }
    up.send(vec![2]).await?;
    let challenge = upstream.take(&mut up, 16).await?;
    up.send(vnc_response(password, &challenge)).await?;
    if upstream.take(&mut up, 4).await? != [0; 4] {
        return Err(RelayError::LoginRefused);
    }

    // Browser side: an RFB 3.8 server with the "None" security type.
    down.send(b"RFB 003.008\n".to_vec()).await?;
    let client_version = browser.take_down(&mut down, 12).await?;
    if !(client_version == b"RFB 003.008\n" || client_version == b"RFB 003.007\n") {
        return Err(RelayError::Protocol("browser RFB version"));
    }
    down.send(vec![1, 1]).await?;
    browser.take_down(&mut down, 1).await?;
    if client_version == b"RFB 003.008\n" {
        down.send(vec![0; 4]).await?;
    }

    // From here on both sides speak RFB to each other.
    if let Some(rest) = upstream.rest() {
        down.send(rest).await?;
    }
    if let Some(rest) = browser.rest() {
        up.send(rest).await?;
    }
    let mut check = ticker(timing.recheck);
    loop {
        tokio::select! {
            message = down.next() => match message {
                Some(Ok(Down::Data(bytes))) => up.send(bytes).await?,
                Some(Ok(Down::Text(_))) => {}
                Some(Err(error)) => return Err(error.into()),
                None => return Ok(()),
            },
            message = up.next() => match message {
                Some(Ok(bytes)) => down.send(bytes).await?,
                Some(Err(error)) => return Err(error.into()),
                None => return Ok(()),
            },
            _ = check.tick() => if !recheck().await { return Ok(()) },
        }
    }
}

/// Bytes read from a message stream but not consumed yet.
#[derive(Default)]
struct Buffered(Vec<u8>);

impl Buffered {
    /// Exactly `n` bytes from the Proxmox stream.
    async fn take<S>(&mut self, stream: &mut S, n: usize) -> Result<Vec<u8>, RelayError>
    where
        S: Stream<Item = io::Result<Vec<u8>>> + Unpin,
    {
        while self.0.len() < n {
            self.0
                .extend(stream.next().await.ok_or(RelayError::Closed)??);
        }
        Ok(self.0.drain(..n).collect())
    }

    /// Exactly `n` bytes of binary frames from the browser.
    async fn take_down<S>(&mut self, stream: &mut S, n: usize) -> Result<Vec<u8>, RelayError>
    where
        S: Stream<Item = io::Result<Down>> + Unpin,
    {
        while self.0.len() < n {
            match stream.next().await.ok_or(RelayError::Closed)?? {
                Down::Data(bytes) => self.0.extend(bytes),
                Down::Text(_) => return Err(RelayError::Protocol("text frame in RFB")),
            }
        }
        Ok(self.0.drain(..n).collect())
    }

    fn rest(&mut self) -> Option<Vec<u8>> {
        (!self.0.is_empty()).then(|| std::mem::take(&mut self.0))
    }
}

fn ticker(period: Duration) -> tokio::time::Interval {
    let mut ticker = interval_at(Instant::now() + period, period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticker
}

/// `0:<len>:<data>`: terminal input for Proxmox's terminal proxy.
fn input_frame(data: &[u8]) -> Vec<u8> {
    let mut frame = format!("0:{}:", data.len()).into_bytes();
    frame.extend_from_slice(data);
    frame
}

/// `1:<cols>:<rows>:` from the browser's resize message, or `None` when the
/// message is not a sane resize.
fn resize_frame(text: &str) -> Option<Vec<u8>> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if value.get("type")?.as_str()? != "resize" {
        return None;
    }
    let dimension = |key: &str| {
        let n = u16::try_from(value.get(key)?.as_u64()?).ok()?;
        (1..=MAX_DIMENSION).contains(&n).then_some(n)
    };
    Some(format!("1:{}:{}:", dimension("cols")?, dimension("rows")?).into_bytes())
}

/// The answer to an RFB VNC-authentication challenge: the 16 bytes encrypted
/// with DES, keyed by the first 8 bytes of the password with each byte's
/// bits reversed (the RFB quirk).
fn vnc_response(password: &str, challenge: &[u8]) -> Vec<u8> {
    let mut key = [0u8; 8];
    for (slot, byte) in key.iter_mut().zip(password.bytes()) {
        *slot = byte.reverse_bits();
    }
    // A fixed 8-byte key is always valid for DES.
    let Ok(cipher) = Des::new_from_slice(&key) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(challenge.len());
    for block in challenge.as_chunks::<8>().0 {
        let mut block = *block;
        cipher.encrypt_block((&mut block).into());
        out.extend_from_slice(&block);
    }
    out
}

#[cfg(test)]
mod tests;
