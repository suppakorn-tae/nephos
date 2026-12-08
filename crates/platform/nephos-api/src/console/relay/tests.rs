//! Tests for the console relay, over in-memory message channels (no network).

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use futures::{SinkExt, StreamExt};

use super::*;

/// One end of an in-memory message pipe pair.
struct Duplex<In, Out> {
    rx: UnboundedReceiver<In>,
    tx: UnboundedSender<Out>,
}

fn duplex<A, B>() -> (Duplex<A, B>, Duplex<B, A>) {
    let (a_tx, a_rx) = unbounded();
    let (b_tx, b_rx) = unbounded();
    (Duplex { rx: b_rx, tx: a_tx }, Duplex { rx: a_rx, tx: b_tx })
}

impl<In, Out> Stream for Duplex<In, Out> {
    type Item = io::Result<In>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_next_unpin(cx).map(|item| item.map(Ok))
    }
}

impl<In, Out> Sink<Out> for Duplex<In, Out> {
    type Error = io::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.tx.poll_ready_unpin(cx).map_err(io::Error::other)
    }

    fn start_send(mut self: Pin<&mut Self>, item: Out) -> io::Result<()> {
        self.tx.start_send_unpin(item).map_err(io::Error::other)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.tx.poll_flush_unpin(cx).map_err(io::Error::other)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.tx.poll_close_unpin(cx).map_err(io::Error::other)
    }
}

/// The next item, failing the test if none arrives.
async fn next<S: Stream<Item = io::Result<T>> + Unpin, T>(stream: &mut S) -> T {
    tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("a message in time")
        .expect("the stream is open")
        .expect("no error")
}

fn login(password: Option<&str>) -> Credentials {
    Credentials {
        user: "nephos@pve!panel".to_owned(),
        ticket: "PVETERM:secret".to_owned(),
        password: password.map(str::to_owned),
    }
}

fn allow() -> Recheck {
    Box::new(|| Box::pin(async { true }))
}

const SLOW: Timing = Timing {
    keepalive: Duration::from_secs(3600),
    recheck: Duration::from_secs(3600),
};

type Browser = Duplex<Vec<u8>, Down>;
type Proxmox = Duplex<Vec<u8>, Vec<u8>>;
/// The relay's two ends, then the browser's and Proxmox's.
type Pipes = (
    Duplex<Down, Vec<u8>>,
    Browser,
    Duplex<Vec<u8>, Vec<u8>>,
    Proxmox,
);

fn pipes() -> Pipes {
    let (down, browser) = duplex();
    let (up, proxmox) = duplex();
    (down, browser, up, proxmox)
}

#[test]
fn frames_follow_the_termproxy_protocol() {
    assert_eq!(input_frame(b"ls\n"), b"0:3:ls\n");
    assert_eq!(input_frame(b""), b"0:0:");
    assert_eq!(
        resize_frame(r#"{"type":"resize","cols":120,"rows":40}"#).as_deref(),
        Some(&b"1:120:40:"[..])
    );
    for bad in [
        "not json",
        r#"{"type":"other","cols":80,"rows":24}"#,
        r#"{"type":"resize","cols":0,"rows":24}"#,
        r#"{"type":"resize","cols":80,"rows":100000}"#,
        r#"{"type":"resize","cols":"80","rows":24}"#,
        r#"{"type":"resize","cols":80}"#,
    ] {
        assert_eq!(resize_frame(bad), None, "{bad}");
    }
}

#[test]
fn vnc_response_is_des_with_reversed_key_bits() {
    let challenge: Vec<u8> = (0..16).collect();
    let response = vnc_response("secret", &challenge);
    assert_eq!(response.len(), 16);
    assert_ne!(response, challenge);
    assert_eq!(response, vnc_response("secret", &challenge));
    assert_ne!(response, vnc_response("secreT", &challenge));
    // Only the first 8 characters count.
    assert_eq!(
        vnc_response("12345678", &challenge),
        vnc_response("12345678-and-more", &challenge)
    );
    // RFB's quirk: each key byte has its bits reversed ('a' = 0x61 -> 0x86).
    assert_eq!(b'a'.reverse_bits(), 0x86);
}

#[tokio::test]
async fn serial_logs_in_then_relays_both_ways() {
    let (down, mut browser, up, mut proxmox) = pipes();
    let session = tokio::spawn(async move { serial(down, up, &login(None), SLOW, allow()).await });

    assert_eq!(
        next(&mut proxmox).await,
        b"nephos@pve!panel:PVETERM:secret\n"
    );
    proxmox.send(b"OKlogin: ".to_vec()).await.expect("send");
    assert_eq!(next(&mut browser).await, b"login: ");

    browser
        .send(Down::Data(b"root\n".to_vec()))
        .await
        .expect("send");
    assert_eq!(next(&mut proxmox).await, b"0:5:root\n");
    browser
        .send(Down::Text(
            r#"{"type":"resize","cols":100,"rows":30}"#.into(),
        ))
        .await
        .expect("send");
    assert_eq!(next(&mut proxmox).await, b"1:100:30:");
    // A junk control message is dropped, not forwarded.
    browser.send(Down::Text("{}".into())).await.expect("send");
    browser.send(Down::Data(b"x".to_vec())).await.expect("send");
    assert_eq!(next(&mut proxmox).await, b"0:1:x");

    proxmox.send(b"Password: ".to_vec()).await.expect("send");
    assert_eq!(next(&mut browser).await, b"Password: ");

    drop(browser);
    assert!(session.await.expect("join").is_ok());
}

#[tokio::test]
async fn serial_splits_large_input() {
    let (down, mut browser, up, mut proxmox) = pipes();
    let session = tokio::spawn(async move { serial(down, up, &login(None), SLOW, allow()).await });
    next(&mut proxmox).await;
    proxmox.send(b"OK".to_vec()).await.expect("send");
    browser
        .send(Down::Data(vec![b'a'; INPUT_CHUNK + 1]))
        .await
        .expect("send");
    let first = next(&mut proxmox).await;
    assert!(first.starts_with(format!("0:{INPUT_CHUNK}:").as_bytes()));
    assert_eq!(next(&mut proxmox).await, b"0:1:a");
    drop(proxmox);
    assert!(session.await.expect("join").is_ok());
}

#[tokio::test]
async fn serial_refused_login_ends_the_session_without_output() {
    let (down, mut browser, up, mut proxmox) = pipes();
    let session = tokio::spawn(async move { serial(down, up, &login(None), SLOW, allow()).await });
    next(&mut proxmox).await;
    proxmox
        .send(b"ERR bad ticket".to_vec())
        .await
        .expect("send");
    assert!(matches!(
        session.await.expect("join"),
        Err(RelayError::LoginRefused)
    ));
    // The refusal text (which may name the ticket) never reaches the browser.
    assert!(browser.next().await.is_none());
}

#[tokio::test]
async fn serial_sends_keepalives_and_stops_when_access_is_lost() {
    let (down, _browser, up, mut proxmox) = pipes();
    let timing = Timing {
        keepalive: Duration::from_millis(20),
        recheck: Duration::from_millis(120),
    };
    let mut calls = 0;
    let recheck: Recheck = Box::new(move || {
        calls += 1;
        let allowed = calls < 2;
        Box::pin(async move { allowed })
    });
    let session =
        tokio::spawn(async move { serial(down, up, &login(None), timing, recheck).await });
    next(&mut proxmox).await;
    proxmox.send(b"OK".to_vec()).await.expect("send");
    assert_eq!(next(&mut proxmox).await, b"2");
    // The second recheck says no: the session ends by itself.
    let ended = tokio::time::timeout(Duration::from_secs(5), session)
        .await
        .expect("ends");
    assert!(ended.expect("join").is_ok());
}

/// Plays Proxmox's RFB server up to and including the security result.
async fn rfb_server_handshake(proxmox: &mut Proxmox, password: &str, accept: bool) {
    proxmox.send(b"RFB 003.008\n".to_vec()).await.expect("send");
    assert_eq!(next(proxmox).await, b"RFB 003.008\n");
    proxmox.send(vec![1, 2]).await.expect("send");
    assert_eq!(next(proxmox).await, [2]);
    let challenge: Vec<u8> = (100..116).collect();
    proxmox.send(challenge.clone()).await.expect("send");
    assert_eq!(next(proxmox).await, vnc_response(password, &challenge));
    let result = if accept { [0; 4] } else { [0, 0, 0, 1] };
    proxmox.send(result.to_vec()).await.expect("send");
}

#[tokio::test]
async fn graphical_authenticates_for_the_browser_then_copies_bytes() {
    let (down, mut browser, up, mut proxmox) = pipes();
    let session =
        tokio::spawn(
            async move { graphical(down, up, &login(Some("pw123456")), SLOW, allow()).await },
        );
    rfb_server_handshake(&mut proxmox, "pw123456", true).await;

    // The browser sees an RFB server that wants no password.
    assert_eq!(next(&mut browser).await, b"RFB 003.008\n");
    browser
        .send(Down::Data(b"RFB 003.008\n".to_vec()))
        .await
        .expect("send");
    assert_eq!(next(&mut browser).await, [1, 1]);
    browser.send(Down::Data(vec![1])).await.expect("send");
    assert_eq!(next(&mut browser).await, [0; 4]);

    // ClientInit and everything after is a plain copy.
    browser.send(Down::Data(vec![1])).await.expect("send");
    assert_eq!(next(&mut proxmox).await, [1]);
    proxmox.send(b"server-init".to_vec()).await.expect("send");
    assert_eq!(next(&mut browser).await, b"server-init");
    browser
        .send(Down::Data(vec![4, 1, 0, 0]))
        .await
        .expect("send");
    assert_eq!(next(&mut proxmox).await, [4, 1, 0, 0]);

    drop(proxmox);
    assert!(session.await.expect("join").is_ok());
}

#[tokio::test]
async fn graphical_wrong_password_or_missing_password_fails_closed() {
    let (down, mut browser, up, mut proxmox) = pipes();
    let session =
        tokio::spawn(
            async move { graphical(down, up, &login(Some("pw123456")), SLOW, allow()).await },
        );
    rfb_server_handshake(&mut proxmox, "pw123456", false).await;
    assert!(matches!(
        session.await.expect("join"),
        Err(RelayError::LoginRefused)
    ));
    assert!(browser.next().await.is_none());

    let (down, _browser, up, _proxmox) = pipes();
    assert!(matches!(
        graphical(down, up, &login(None), SLOW, allow()).await,
        Err(RelayError::LoginRefused)
    ));
}

#[tokio::test]
async fn graphical_refuses_unknown_rfb_versions() {
    let (down, _browser, up, mut proxmox) = pipes();
    let session =
        tokio::spawn(
            async move { graphical(down, up, &login(Some("pw123456")), SLOW, allow()).await },
        );
    proxmox.send(b"RFB 003.003\n".to_vec()).await.expect("send");
    assert!(matches!(
        session.await.expect("join"),
        Err(RelayError::Protocol(_))
    ));
}
