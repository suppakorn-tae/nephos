//! The fake Tailscale API the connection tests run against: the OAuth token
//! exchange and the device listing the connection check makes, scripted per
//! test so the routes can be proven to verify before storing and to answer
//! the documented codes.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::{Json, Router};
use serde_json::{Value, json};

/// The scripted behaviour of the fake Tailscale API.
#[derive(Clone)]
pub(super) struct Behaviour {
    /// Whether the OAuth client credentials are accepted.
    pub(super) oauth_accepted: bool,
}

/// A fake Tailscale API on an ephemeral port: token exchange and device
/// listing, the two calls the connection routes make.
#[derive(Clone)]
pub(super) struct FakeTailscale {
    behaviour: Arc<tokio::sync::Mutex<Behaviour>>,
}

impl FakeTailscale {
    pub(super) fn new() -> Self {
        Self {
            behaviour: Arc::new(tokio::sync::Mutex::new(Behaviour {
                oauth_accepted: true,
            })),
        }
    }

    /// Scripts what the next calls see.
    pub(super) async fn script(&self, behaviour: Behaviour) {
        *self.behaviour.lock().await = behaviour;
    }

    /// Starts the fake server; returns its base URL (with the `/api/v2/`
    /// prefix `TsClient::with_base_url` joins paths onto) and the server
    /// task.
    pub(super) async fn start(self) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake Tailscale server");
        let base = format!(
            "http://{}/api/v2/",
            listener.local_addr().expect("the bound address")
        );
        // A plain handler (not `get(handle)`): the OAuth token exchange is a
        // POST, and a method-restricting fallback would answer it 405.
        let app = Router::new().fallback(handle).with_state(self);
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("the fake Tailscale server");
        });
        (base, server)
    }
}

/// Answers the two endpoints `TsClient` calls, plus a 404 for anything else.
async fn handle(State(fake): State<FakeTailscale>, uri: Uri) -> (StatusCode, Json<Value>) {
    let behaviour = fake.behaviour.lock().await;
    let path = uri.path();
    if path.ends_with("/oauth/token") {
        if behaviour.oauth_accepted {
            (
                StatusCode::OK,
                Json(json!({"access_token": "fake-token", "expires_in": 3600})),
            )
        } else {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "invalid client secret"})),
            )
        }
    } else if path.ends_with("/devices") {
        if behaviour.oauth_accepted {
            (StatusCode::OK, Json(json!({"devices": []})))
        } else {
            (
                StatusCode::FORBIDDEN,
                Json(json!({"message": "missing required scope"})),
            )
        }
    } else {
        (StatusCode::NOT_FOUND, Json(json!({"message": "not found"})))
    }
}
