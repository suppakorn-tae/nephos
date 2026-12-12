//! Tailscale OAuth token management and connection checks.

use std::{fmt, sync::Arc, time::Duration};

use reqwest::{Method, RequestBuilder, Response, StatusCode, redirect};
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;
use tokio::sync::Mutex;
use url::Url;

use crate::{Error, Result};

/// Base URL of the Tailscale API.
pub const DEFAULT_BASE_URL: &str = "https://api.tailscale.com/api/v2/";
const REFRESH_EARLY: i64 = 60;

/// An OAuth client whose clones share a cached access token.
#[derive(Clone)]
pub struct TsClient {
    http: reqwest::Client,
    base: Url,
    tailnet: String,
    client_id: String,
    client_secret: String,
    token: Arc<Mutex<Option<(String, OffsetDateTime)>>>,
}

impl fmt::Debug for TsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TsClient").finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: i64,
}

impl TsClient {
    /// Configure access to a tailnet. Use `-` for the OAuth client's own tailnet.
    pub fn new(
        tailnet: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Result<Self> {
        Self::with_base_url(DEFAULT_BASE_URL, tailnet, client_id, client_secret)
    }

    /// Configure a client with a custom API base URL. No requests are sent yet.
    pub fn with_base_url(
        base: &str,
        tailnet: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Result<Self> {
        let base = Url::parse(base).map_err(|_| Error::Config("invalid API base URL".into()))?;
        if !matches!(base.scheme(), "http" | "https")
            || base.host_str().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(Error::Config("invalid API base URL".into()));
        }

        let tailnet = tailnet.into();
        if matches!(tailnet.as_str(), "" | "." | "..") {
            return Err(Error::Config("invalid tailnet".into()));
        }

        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|_| Error::Config("could not initialize HTTP client".into()))?;

        Ok(Self {
            http,
            base,
            tailnet,
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            token: Arc::new(Mutex::new(None)),
        })
    }

    async fn access_token(&self) -> Result<String> {
        // Keep the lock through refresh so concurrent callers share one fetch.
        let mut cache = self.token.lock().await;
        let requested_at = OffsetDateTime::now_utc();
        if let Some((token, refresh_at)) = cache.as_ref()
            && requested_at < *refresh_at
        {
            return Ok(token.clone());
        }

        let url = self.endpoint(&["oauth", "token"])?;
        let response = send(self.http.post(url).form(&[
            ("client_id", self.client_id.as_str()),
            ("client_secret", self.client_secret.as_str()),
            ("grant_type", "client_credentials"),
        ]))
        .await?;
        require_success(response.status())?;

        let token: TokenResponse = response.json().await.map_err(|error| {
            if error.is_decode() {
                Error::Decode("invalid OAuth token response".into())
            } else {
                transport_error(&error)
            }
        })?;
        if token.access_token.is_empty() || token.expires_in < 0 {
            return Err(Error::Decode("invalid OAuth token or lifetime".into()));
        }
        let refresh_after = time::Duration::seconds(token.expires_in - REFRESH_EARLY);
        let refresh_at = requested_at
            .checked_add(refresh_after)
            .ok_or_else(|| Error::Decode("invalid OAuth token lifetime".into()))?;
        *cache = Some((token.access_token.clone(), refresh_at));
        Ok(token.access_token)
    }

    /// Verify the OAuth credentials and tailnet by listing devices.
    pub async fn check(&self) -> Result<()> {
        let mut url = self.devices_endpoint()?;
        url.query_pairs_mut().append_pair("fields", "default");
        let response = self.authenticated_request(Method::GET, url, None).await?;
        require_success(response.status())
    }

    pub(crate) async fn authenticated_request(
        &self,
        method: Method,
        url: Url,
        body: Option<&Value>,
    ) -> Result<Response> {
        let token = self.access_token().await?;
        let response = self.send_authenticated(&method, &url, body, &token).await?;
        if response.status() != StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        drop(response);

        self.invalidate(&token).await;
        let token = self.access_token().await?;
        let response = self.send_authenticated(&method, &url, body, &token).await?;
        if response.status() == StatusCode::UNAUTHORIZED {
            self.invalidate(&token).await;
        }
        Ok(response)
    }

    /// Submit a non-idempotent request without replaying it on auth failure.
    pub(crate) async fn authenticated_request_once(
        &self,
        method: Method,
        url: Url,
        body: Option<&Value>,
    ) -> Result<Response> {
        let token = self.access_token().await?;
        self.send_authenticated(&method, &url, body, &token).await
    }

    async fn send_authenticated(
        &self,
        method: &Method,
        url: &Url,
        body: Option<&Value>,
        token: &str,
    ) -> Result<Response> {
        let builder = self
            .http
            .request(method.clone(), url.clone())
            .bearer_auth(token);
        let builder = match body {
            Some(body) => builder.json(body),
            None => builder,
        };
        send(builder).await
    }

    async fn invalidate(&self, rejected: &str) {
        let mut cache = self.token.lock().await;
        // A late 401 for an old token must leave a concurrent refresh intact.
        if cache.as_ref().is_some_and(|(token, _)| token == rejected) {
            *cache = None;
        }
    }

    pub(crate) fn devices_endpoint(&self) -> Result<Url> {
        self.endpoint(&["tailnet", &self.tailnet, "devices"])
    }

    pub(crate) fn endpoint(&self, segments: &[&str]) -> Result<Url> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| Error::Config("invalid API base path".into()))?
            .pop_if_empty()
            .extend(segments);
        Ok(url)
    }
}

async fn send(request: RequestBuilder) -> Result<Response> {
    request
        .send()
        .await
        .map_err(|error| transport_error(&error))
}

pub(crate) fn transport_error(error: &reqwest::Error) -> Error {
    let message = if error.is_timeout() {
        "HTTP request timed out"
    } else {
        "HTTP request failed"
    };
    Error::Transport(message.into())
}

pub(crate) fn require_success(status: StatusCode) -> Result<()> {
    if status.is_success() {
        return Ok(());
    }
    // API response bodies can echo credentials from the form or Authorization header.
    Err(Error::Api {
        status: status.as_u16(),
        message: status.canonical_reason().unwrap_or("HTTP error").into(),
    })
}
