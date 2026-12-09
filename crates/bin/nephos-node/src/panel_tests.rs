//! Exercises the panel client's response limits over loopback HTTP.

use std::io::Write;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::{HttpPanel, MAX_CONFIG_BYTES, Panel, PanelError};

// A one-request Tokio server controls the HTTP framing without extra test dependencies.
async fn fetch_response(status: &str, framing: &str, body: Vec<u8>) -> Result<Vec<u8>, PanelError> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let panel = HttpPanel::plain(&format!("http://{}", listener.local_addr().unwrap()));
    let headers = format!("HTTP/1.1 {status}\r\n{framing}\r\nConnection: close\r\n\r\n");
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
        }
        stream
            .get_mut()
            .write_all(headers.as_bytes())
            .await
            .unwrap();
        // The client may close the connection as soon as it reaches its limit.
        let _ = stream.get_mut().write_all(&body).await;
    });
    let result = panel.fetch_config().await;
    server.await.unwrap();
    result
}

#[tokio::test]
async fn body_over_limit_is_too_large() {
    let length = 5 * 1024 * 1024;
    let framing = format!("Content-Length: {length}");
    // The empty body proves the advertised length is rejected before any body read.
    for body in [vec![b'a'; length], Vec::new()] {
        let result = fetch_response("200 OK", &framing, body).await;
        assert!(matches!(
            result,
            Err(PanelError::TooLarge {
                limit: MAX_CONFIG_BYTES
            })
        ));
    }
}

#[tokio::test]
async fn body_without_content_length_over_limit_is_too_large() {
    let chunk = vec![b'a'; 1024 * 1024];
    let mut body = Vec::new();
    for _ in 0..5 {
        write!(body, "{:x}\r\n", chunk.len()).unwrap();
        body.extend_from_slice(&chunk);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"0\r\n\r\n");
    let result = fetch_response("200 OK", "Transfer-Encoding: chunked", body).await;
    assert!(matches!(
        result,
        Err(PanelError::TooLarge {
            limit: MAX_CONFIG_BYTES
        })
    ));
}

#[tokio::test]
async fn body_at_limit_is_read() {
    let framing = format!("Content-Length: {MAX_CONFIG_BYTES}");
    let body = vec![b'a'; MAX_CONFIG_BYTES];
    let result = fetch_response("200 OK", &framing, body).await.unwrap();
    assert_eq!(result.len(), MAX_CONFIG_BYTES);
    assert!(result.iter().all(|&byte| byte == b'a'));
}

#[tokio::test]
async fn error_body_is_truncated_to_4_kib() {
    let length = MAX_CONFIG_BYTES + 1;
    let framing = format!("Content-Length: {length}");
    let mut body = vec![b'a'; length];
    // A lossy replacement near the boundary must still fit the byte limit.
    body[4093] = 0xff;
    let result = fetch_response("503 Service Unavailable", &framing, body).await;
    let Err(PanelError::Status { status, body }) = result else {
        panic!("expected a panel status error");
    };
    assert_eq!(status, 503);
    assert_eq!(body.len(), 4096);
    assert_eq!(body, format!("{}�", "a".repeat(4093)));
}
