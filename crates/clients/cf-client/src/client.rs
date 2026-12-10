//! Cloudflare request setup, response envelopes, and token verification.

use std::{fmt, time::Duration};

use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use reqwest::{Method, StatusCode, redirect};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use url::Url;

use crate::{Error, Result};

/// Base URL for Cloudflare's v4 API.
pub const DEFAULT_BASE_URL: &str = "https://api.cloudflare.com/client/v4/";

/// A Cloudflare v4 API client authenticated with a bearer token.
#[derive(Clone)]
pub struct CfClient {
    http: reqwest::Client,
    base: Url,
    token: String,
}

impl fmt::Debug for CfClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CfClient")
            .field("token", &"<redacted>")
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct Envelope {
    success: bool,
    #[serde(default)]
    errors: Vec<ApiError>,
    #[serde(default)]
    result: Value,
    result_info: Option<Value>,
}

#[derive(Deserialize)]
struct ApiError {
    code: i64,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct TokenStatus {
    status: String,
}

impl CfClient {
    /// Configure a client for Cloudflare's v4 API.
    pub fn new(token: impl Into<String>) -> Result<Self> {
        Self::with_base_url(DEFAULT_BASE_URL, token)
    }

    /// Configure a client with a custom API base URL. No requests are sent yet.
    pub fn with_base_url(base: &str, token: impl Into<String>) -> Result<Self> {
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

        let token = token.into();
        if token.is_empty() {
            return Err(Error::Config("API token is empty".into()));
        }
        let mut auth = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| Error::Config("invalid API token".into()))?;
        auth.set_sensitive(true);

        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, auth);
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(30))
            .redirect(redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|_| Error::Config("could not initialize HTTP client".into()))?;

        Ok(Self { http, base, token })
    }

    /// Verify a user API token is active.
    pub async fn verify_token(&self) -> Result<()> {
        let (token, _): (TokenStatus, _) = self.get(&["user", "tokens", "verify"], &[]).await?;
        if token.status == "active" {
            return Ok(());
        }
        Err(Error::Config("API token is not active".into()))
    }

    pub(crate) async fn get<T: DeserializeOwned>(
        &self,
        segments: &[&str],
        query: &[(&str, &str)],
    ) -> Result<(T, Option<Value>)> {
        self.request(Method::GET, segments, query, None).await
    }

    pub(crate) async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        segments: &[&str],
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<(T, Option<Value>)> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| Error::Config("invalid API base path".into()))?
            .pop_if_empty()
            .extend(segments);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        let mut request = self.http.request(method, url);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.map_err(transport_error)?;
        let status = response.status();
        tracing::debug!(status = status.as_u16(), "Cloudflare response received");
        let body = response.bytes().await.map_err(transport_error)?;
        let envelope = match serde_json::from_slice::<Envelope>(&body) {
            Ok(envelope) => envelope,
            Err(_) if !status.is_success() => return Err(self.api_error(status, None)),
            Err(_) => return Err(Error::Decode("invalid response envelope".into())),
        };
        if !status.is_success() || !envelope.success {
            return Err(self.api_error(status, envelope.errors.into_iter().next()));
        }

        let result = serde_json::from_value(envelope.result)
            .map_err(|_| Error::Decode("invalid response result".into()))?;
        Ok((result, envelope.result_info))
    }

    fn api_error(&self, status: StatusCode, error: Option<ApiError>) -> Error {
        let fallback = || {
            status
                .canonical_reason()
                .filter(|_| !status.is_success())
                .unwrap_or("request rejected")
        };
        let (code, message) = match error {
            Some(error) if !error.message.is_empty() => (error.code, error.message),
            Some(error) => (error.code, fallback().into()),
            None => (0, fallback().into()),
        };
        Error::Api {
            status: status.as_u16(),
            code,
            message: message.replace(&self.token, "<redacted>"),
        }
    }
}

fn transport_error(error: reqwest::Error) -> Error {
    let message = if error.is_timeout() {
        "HTTP request timed out"
    } else {
        "HTTP request failed"
    };
    Error::Transport(message.into())
}
