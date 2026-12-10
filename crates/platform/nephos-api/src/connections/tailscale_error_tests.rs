//! Unit tests for the Tailscale failure mapping (#564): only Tailscale's own
//! 401/403 is an OAuth client rejection (400); an upstream 5xx, any other API
//! status, a transport failure and an unusable answer are 503, so an outage
//! never blames the caller's client. The `ts_client::Error` values are
//! constructed directly, so these run without a database or a fake Tailscale
//! server.

use axum::http::StatusCode;
use axum::response::IntoResponse;
use ts_client::Error as TsError;

use super::ConnectionError;

/// An API error as Tailscale answers it: the status is all the mapping reads.
fn api(status: u16) -> TsError {
    TsError::Api {
        status,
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

/// Asserts a 503 answer that does not blame the caller: no "rejected" and no
/// "token" wording (#564 regression proof against misattribution).
fn assert_not_a_rejection(status: u16, body: &str) {
    let lowered = body.to_lowercase();
    assert!(
        !lowered.contains("rejected") && !lowered.contains("token"),
        "HTTP {status} must not blame the caller: {body}"
    );
}

#[tokio::test]
async fn api_401_and_403_are_client_rejected() {
    for status in [401_u16, 403] {
        let error = ConnectionError::from(api(status));
        assert!(
            matches!(error, ConnectionError::ClientRejected),
            "HTTP {status} is a client rejection"
        );
        let (code, body) = answer(error).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "HTTP {status}");
        assert!(
            body.contains("Tailscale rejected the OAuth client"),
            "HTTP {status} says what happened: {body}"
        );
    }
}

#[tokio::test]
async fn api_5xx_are_upstream_unavailable() {
    for status in [500_u16, 502, 503] {
        let error = ConnectionError::from(api(status));
        assert!(
            matches!(error, ConnectionError::TailscaleUnavailable),
            "HTTP {status} is an upstream failure"
        );
        let (code, body) = answer(error).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "HTTP {status}");
        assert_not_a_rejection(status, &body);
    }
}

#[tokio::test]
async fn api_other_statuses_are_upstream_unavailable() {
    // Only 401/403 is a verdict on the credentials; any other API status (a
    // 4xx the client cannot act on, a rate limit) is upstream trouble, not a
    // rejection of the caller — as in #562.
    for status in [400_u16, 404, 429] {
        let error = ConnectionError::from(api(status));
        assert!(
            matches!(error, ConnectionError::TailscaleUnavailable),
            "HTTP {status} is not a credential verdict"
        );
        let (code, body) = answer(error).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "HTTP {status}");
        assert_not_a_rejection(status, &body);
    }
}

#[tokio::test]
async fn transport_failure_is_upstream_unavailable() {
    let error = ConnectionError::from(TsError::Transport("HTTP request failed".to_owned()));
    assert!(
        matches!(error, ConnectionError::TailscaleUnavailable),
        "a transport failure is not a client rejection"
    );
    let (code, body) = answer(error).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
    assert_not_a_rejection(code.as_u16(), &body);
}

#[tokio::test]
async fn decode_failure_is_upstream_unavailable() {
    // An unusable answer is treated as upstream unavailable (503): the same
    // retryable semantics as a transport failure, without a second variant.
    let error = ConnectionError::from(TsError::Decode("invalid token response".to_owned()));
    assert!(matches!(error, ConnectionError::TailscaleUnavailable));
    let (code, _) = answer(error).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn config_failure_is_a_client_error() {
    // A Nephos-side setup failure (an empty or `.` tailnet from the request,
    // a misconfigured base URL) never reached a Tailscale verdict; it stays a
    // client error (400) rather than an upstream outage, as documented in the
    // mapping.
    let error = ConnectionError::from(TsError::Config("invalid tailnet".to_owned()));
    assert!(matches!(error, ConnectionError::ClientRejected));
    let (code, _) = answer(error).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
}
