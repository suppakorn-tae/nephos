//! Builds authenticated Proxmox API requests and decodes their response envelopes.

use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tracing::debug;

use super::PveClient;
use crate::{Error, Result};

impl PveClient {
    pub(crate) async fn get<T: DeserializeOwned>(
        &self,
        path: &[&str],
        query: &[(&str, String)],
    ) -> Result<T> {
        let data = self.send_unchecked(Method::GET, path, query, &[]).await?;
        serde_json::from_value(data).map_err(|e| Error::Decode(e.to_string()))
    }

    pub(crate) async fn send(
        &self,
        method: Method,
        path: &[&str],
        query: &[(&str, String)],
        form: &[(&str, String)],
    ) -> Result<Value> {
        if matches!(method, Method::POST | Method::PUT | Method::DELETE) {
            self.verify_write_quorum().await?;
        }
        self.send_unchecked(method, path, query, form).await
    }

    /// Checks live quorum immediately before submitting each write on this client.
    #[must_use]
    pub fn with_write_quorum(mut self) -> Self {
        self.config.require_write_quorum = true;
        self
    }

    pub(crate) async fn verify_write_quorum(&self) -> Result<()> {
        if self.config.require_write_quorum
            && !self
                .cluster_status()
                .await
                .map_err(|error| Error::QuorumUnavailable(Box::new(error)))?
                .quorate
        {
            return Err(Error::ReadOnly);
        }
        Ok(())
    }

    async fn send_unchecked(
        &self,
        method: Method,
        path: &[&str],
        query: &[(&str, String)],
        form: &[(&str, String)],
    ) -> Result<Value> {
        let mut req = self.request(method, path)?;
        if !query.is_empty() {
            req = req.query(query);
        }
        if !form.is_empty() {
            req = req.form(form);
        }
        Self::response(req).await
    }

    pub(crate) fn request(&self, method: Method, path: &[&str]) -> Result<reqwest::RequestBuilder> {
        let mut url = self.config.base_url.clone();
        url.path_segments_mut()
            .map_err(|()| Error::Config("base URL cannot carry a path".into()))?
            .pop_if_empty()
            .extend(["api2", "json"])
            .extend(path);
        debug!(%method, path = %url.path(), "proxmox request");
        Ok(self.http.request(method, url))
    }

    pub(crate) async fn response(req: reqwest::RequestBuilder) -> Result<Value> {
        let resp = req.send().await?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            return Err(Error::Api {
                status: status.as_u16(),
                message: api_message(status, &body),
            });
        }
        let mut envelope: Value =
            serde_json::from_str(&body).map_err(|e| Error::Decode(e.to_string()))?;
        Ok(envelope
            .get_mut("data")
            .map(Value::take)
            .unwrap_or(Value::Null))
    }

    /// Like [`Self::send`], with form keys built at run time (`net0`, ...).
    pub(crate) async fn send_owned(
        &self,
        method: Method,
        path: &[&str],
        form: &[(String, String)],
    ) -> Result<Value> {
        let form: Vec<(&str, String)> = form.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        self.send(method, path, &[], &form).await
    }

    /// A request with a form body, deserialised into `T`.
    pub(crate) async fn send_form<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &[&str],
        form: &[(&str, String)],
    ) -> Result<T> {
        let data = self.send(method, path, &[], form).await?;
        serde_json::from_value(data).map_err(|e| Error::Decode(e.to_string()))
    }
}

fn api_message(status: StatusCode, body: &str) -> String {
    let from_json = serde_json::from_str::<Value>(body).ok().and_then(|v| {
        let msg = v.get("message")?.as_str()?.to_owned();
        let errors = v.get("errors").map(Value::to_string);
        Some(match errors {
            Some(e) if e != "null" => format!("{msg} {e}"),
            _ => msg,
        })
    });
    from_json.unwrap_or_else(|| status.canonical_reason().unwrap_or("error").to_owned())
}
