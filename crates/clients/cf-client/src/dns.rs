//! Cloudflare DNS records for tunnel hostnames.

use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{CfClient, Error, Result};

/// A DNS record in a Cloudflare zone.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct DnsRecord {
    pub id: String,
    pub name: String,
    pub content: String,
    pub proxied: bool,
}

impl CfClient {
    /// Find the CNAME for this hostname in the zone.
    pub async fn find_cname(&self, zone_id: &str, hostname: &str) -> Result<Option<DnsRecord>> {
        let (records, _): (Vec<DnsRecord>, _) = self
            .get(
                &["zones", zone_id, "dns_records"],
                &[("type", "CNAME"), ("name", hostname)],
            )
            .await?;
        Ok(records.into_iter().next())
    }

    /// Create a proxied tunnel CNAME. Use `find_cname` before retrying creation.
    pub async fn create_tunnel_cname(
        &self,
        zone_id: &str,
        hostname: &str,
        tunnel_id: &str,
    ) -> Result<DnsRecord> {
        let body = json!({
            "type": "CNAME",
            "name": hostname,
            "content": format!("{tunnel_id}.cfargotunnel.com"),
            "proxied": true,
            "comment": "nephos",
        });
        let (record, _) = self
            .request(
                Method::POST,
                &["zones", zone_id, "dns_records"],
                &[],
                Some(body),
            )
            .await?;
        Ok(record)
    }

    /// Delete a DNS record, treating a missing record as already deleted.
    pub async fn delete_dns_record(&self, zone_id: &str, record_id: &str) -> Result<()> {
        match self
            .request::<Value>(
                Method::DELETE,
                &["zones", zone_id, "dns_records", record_id],
                &[],
                None,
            )
            .await
        {
            Ok(_) | Err(Error::Api { status: 404, .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }
}
