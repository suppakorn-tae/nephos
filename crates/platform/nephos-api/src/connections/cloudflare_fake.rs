//! The fake Cloudflare v4 API the connection tests run against: token
//! verification and zone listing, scripted per test so the routes can be
//! proven to verify before storing and to answer the documented codes.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

/// The scripted behaviour of the fake Cloudflare API.
#[derive(Clone)]
pub(super) struct Behaviour {
    /// What `GET /user/tokens/verify` answers.
    pub(super) token_active: bool,
    /// The zones `GET /zones` returns for the expected account.
    pub(super) zones: Vec<Value>,
}

/// A fake Cloudflare v4 API on an ephemeral port: token verification and
/// zone listing, the two calls the connection routes make.
#[derive(Clone)]
pub(super) struct FakeCloudflare {
    /// The account id the routes must query zones for.
    account_id: String,
    behaviour: Arc<tokio::sync::Mutex<Behaviour>>,
}

impl FakeCloudflare {
    pub(super) fn new(account_id: &str) -> Self {
        Self {
            account_id: account_id.to_owned(),
            behaviour: Arc::new(tokio::sync::Mutex::new(Behaviour {
                token_active: true,
                zones: Vec::new(),
            })),
        }
    }

    /// Scripts what the next calls see.
    pub(super) async fn script(&self, behaviour: Behaviour) {
        *self.behaviour.lock().await = behaviour;
    }

    /// Starts the fake server; returns its base URL (with the trailing
    /// slash `CfClient::with_base_url` requires) and the server task.
    pub(super) async fn start(self) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake Cloudflare server");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("the bound address")
        );
        let app = Router::new()
            .route("/user/tokens/verify", get(verify_token))
            .route("/zones", get(list_zones))
            .with_state(self);
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("the fake Cloudflare server");
        });
        (format!("{base}/"), server)
    }
}

/// `GET /user/tokens/verify`: active or rejected, like Cloudflare answers.
async fn verify_token(State(fake): State<FakeCloudflare>) -> (StatusCode, Json<Value>) {
    let behaviour = fake.behaviour.lock().await;
    if behaviour.token_active {
        (
            StatusCode::OK,
            Json(json!({"success": true, "errors": [], "result": {"status": "active"}})),
        )
    } else {
        (
            StatusCode::FORBIDDEN,
            Json(json!({
                "success": false,
                "errors": [{"code": 1000, "message": "Invalid access token"}],
                "result": null
            })),
        )
    }
}

/// `GET /zones`: the scripted zones, but only for the expected account id.
async fn list_zones(
    State(fake): State<FakeCloudflare>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
    let behaviour = fake.behaviour.lock().await;
    let sees = query
        .get("account.id")
        .is_some_and(|account| *account == fake.account_id);
    let zones = if sees {
        behaviour.zones.clone()
    } else {
        Vec::new()
    };
    Json(json!({
        "success": true,
        "errors": [],
        "result": zones,
        "result_info": {"count": zones.len(), "total_pages": 1, "page": 1, "per_page": 50}
    }))
}

/// One zone as the fake Cloudflare API returns it.
pub(super) fn zone(id: &str, name: &str) -> Value {
    json!({"id": id, "name": name, "status": "active"})
}
