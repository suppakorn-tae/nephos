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
    #[serde(default)]
    pub comment: Option<String>,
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

    /// List all CNAME records in a zone, including every page.
    pub async fn list_cnames(&self, zone_id: &str) -> Result<Vec<DnsRecord>> {
        let mut records = Vec::new();
        let mut page = 1_u32;
        loop {
            let (batch, info): (Vec<DnsRecord>, _) = self
                .get(
                    &["zones", zone_id, "dns_records"],
                    &[
                        ("type", "CNAME"),
                        ("per_page", "100"),
                        ("page", &page.to_string()),
                    ],
                )
                .await?;
            records.extend(batch);
            let total = info
                .and_then(|v| v.get("total_pages").and_then(|n| n.as_u64()))
                .ok_or_else(|| Error::Decode("missing DNS pagination".into()))?;
            if u64::from(page) >= total {
                return Ok(records);
            }
            page = page
                .checked_add(1)
                .ok_or_else(|| Error::Decode("invalid DNS pagination".into()))?;
        }
    }

    /// Create a proxied tunnel CNAME. Use `find_cname` before retrying creation.
    pub async fn create_tunnel_cname(
        &self,
        zone_id: &str,
        hostname: &str,
        tunnel_id: &str,
    ) -> Result<DnsRecord> {
        self.create_tunnel_cname_with_comment(zone_id, hostname, tunnel_id, "nephos")
            .await
    }

    /// Create a proxied tunnel CNAME with an explicit ownership comment.
    pub async fn create_tunnel_cname_with_comment(
        &self,
        zone_id: &str,
        hostname: &str,
        tunnel_id: &str,
        comment: &str,
    ) -> Result<DnsRecord> {
        let body = json!({
            "type": "CNAME",
            "name": hostname,
            "content": format!("{tunnel_id}.cfargotunnel.com"),
            "proxied": true,
            "comment": comment,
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
