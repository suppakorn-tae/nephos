//! Unit tests for the Cloudflare failure mapping (#562): only Cloudflare's
//! own 401/403 is a token rejection (400); an upstream 5xx, a transport
//! failure and an unusable answer are 503, so an outage never blames the
//! caller's token. The `cf_client::Error` values are constructed directly,
//! so these run without a database or a fake Cloudflare server.

use axum::http::StatusCode;
use axum::response::IntoResponse;
use cf_client::Error as CfError;

use super::ConnectionError;

/// An API error as Cloudflare answers it: the status is all the mapping reads.
fn api(status: u16) -> CfError {
    CfError::Api {
        status,
        code: 1000,
        message: "api error".to_owned(),
    }
}

/// The status and the error body the routes answer with for a mapped error.
async fn answer(error: ConnectionError) -> (StatusCode, String) {
    let response = error.into_response();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("read the error body");
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn api_401_and_403_are_token_rejected() {
    for status in [401_u16, 403] {
        let error = ConnectionError::from(api(status));
        assert!(
            matches!(error, ConnectionError::TokenRejected),
            "HTTP {status} is a token rejection"
        );
        let (code, body) = answer(error).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "HTTP {status}");
        assert!(
            body.contains("Cloudflare rejected the token"),
            "HTTP {status} says what happened: {body}"
        );
    }
}

#[tokio::test]
async fn api_5xx_are_upstream_unavailable() {
    for status in [500_u16, 502, 503] {
        let error = ConnectionError::from(api(status));
        assert!(
            matches!(error, ConnectionError::CloudflareUnavailable),
            "HTTP {status} is an upstream failure"
        );
        let (code, body) = answer(error).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "HTTP {status}");
        assert!(
            !body.to_lowercase().contains("token"),
            "HTTP {status} must not blame the token: {body}"
        );
    }
}

#[tokio::test]
async fn transport_failure_is_upstream_unavailable() {
    let error = ConnectionError::from(CfError::Transport("HTTP request failed".to_owned()));
    assert!(
        matches!(error, ConnectionError::CloudflareUnavailable),
        "a transport failure is not a token rejection"
    );
    let (code, body) = answer(error).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        !body.to_lowercase().contains("token"),
        "a transport failure must not blame the token: {body}"
    );
}

#[tokio::test]
async fn decode_failure_is_upstream_unavailable() {
    // An unusable answer is treated as upstream unavailable (503): the same
    // retryable semantics as a transport failure, without a second variant.
    let error = ConnectionError::from(CfError::Decode("invalid response envelope".to_owned()));
    assert!(matches!(error, ConnectionError::CloudflareUnavailable));
    let (code, _) = answer(error).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn config_failure_is_a_client_error() {
    // A Nephos-side setup failure (empty or unusable token, bad base URL)
    // never reached a Cloudflare verdict; it stays a client error (400)
    // rather than an upstream outage, as documented in the mapping.
    let error = ConnectionError::from(CfError::Config("API token is empty".to_owned()));
    assert!(matches!(error, ConnectionError::TokenRejected));
    let (code, _) = answer(error).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
}
