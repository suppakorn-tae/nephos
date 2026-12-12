//! Remote-managed Cloudflare tunnels and their ingress configuration.

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{CfClient, Error, Result};

/// A Cloudflare tunnel in an account.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Tunnel {
    pub id: String,
    pub name: String,
}

/// A hostname and its upstream service, such as `http://172.16.4.10:8080`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Ingress {
    pub hostname: String,
    pub service: String,
}

impl CfClient {
    /// Create a remote-managed tunnel. Use `find_tunnel` before retrying creation.
    pub async fn create_tunnel(&self, account_id: &str, name: &str) -> Result<Tunnel> {
        let body = json!({"name": name, "config_src": "cloudflare"});
        let (tunnel, _) = self
            .request(
                Method::POST,
                &["accounts", account_id, "cfd_tunnel"],
                &[],
                Some(body),
            )
            .await?;
        Ok(tunnel)
    }

    /// Find the first non-deleted tunnel with this name for adoption on retry.
    pub async fn find_tunnel(&self, account_id: &str, name: &str) -> Result<Option<Tunnel>> {
        let (tunnels, _): (Vec<Tunnel>, _) = self
            .get(
                &["accounts", account_id, "cfd_tunnel"],
                &[("name", name), ("is_deleted", "false")],
            )
            .await?;
        Ok(tunnels.into_iter().next())
    }

    /// Fetch the secret connector token. Keep the returned token out of logs.
    pub async fn tunnel_token(&self, account_id: &str, tunnel_id: &str) -> Result<String> {
        let (token, _) = self
            .get(
                &["accounts", account_id, "cfd_tunnel", tunnel_id, "token"],
                &[],
            )
            .await?;
        Ok(token)
    }

    /// Check the complete remote ingress, including the final catch-all.
    pub async fn ingress_matches(
        &self,
        account_id: &str,
        tunnel_id: &str,
        rules: &[Ingress],
    ) -> Result<bool> {
        #[derive(Deserialize)]
        struct Configuration {
            config: Config,
        }
        #[derive(Deserialize)]
        struct Config {
            ingress: Vec<Value>,
        }
        let (configuration, _): (Configuration, _) = self
            .get(
                &[
                    "accounts",
                    account_id,
                    "cfd_tunnel",
                    tunnel_id,
                    "configurations",
                ],
                &[],
            )
            .await?;
        Ok(configuration.config.ingress == expected_ingress(rules))
    }

    /// Replace the ingress list, appending a final catch-all 404 rule.
    pub async fn put_ingress(
        &self,
        account_id: &str,
        tunnel_id: &str,
        rules: &[Ingress],
    ) -> Result<()> {
        let ingress = expected_ingress(rules);
        let body = json!({"config": {"ingress": ingress}});
        self.request::<Value>(
            Method::PUT,
            &[
                "accounts",
                account_id,
                "cfd_tunnel",
                tunnel_id,
                "configurations",
            ],
            &[],
            Some(body),
        )
        .await?;
        Ok(())
    }

    /// Delete the tunnel's connections, then the tunnel. Missing objects are already deleted.
    pub async fn delete_tunnel(&self, account_id: &str, tunnel_id: &str) -> Result<()> {
        self.delete_if_present(&[
            "accounts",
            account_id,
            "cfd_tunnel",
            tunnel_id,
            "connections",
        ])
        .await?;
        self.delete_if_present(&["accounts", account_id, "cfd_tunnel", tunnel_id])
            .await
    }

    async fn delete_if_present(&self, segments: &[&str]) -> Result<()> {
        match self
            .request::<Value>(Method::DELETE, segments, &[], None)
            .await
        {
            Ok(_) | Err(Error::Api { status: 404, .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

fn expected_ingress(rules: &[Ingress]) -> Vec<Value> {
    let mut ingress: Vec<Value> = rules.iter().map(|rule| json!(rule)).collect();
    ingress.push(json!({"service": "http_status:404"}));
    ingress
}
