//! Cloudflare zone metadata and paginated listing.

use serde::Deserialize;

use crate::{CfClient, Error, Result};

/// A zone visible to the configured Cloudflare API token.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Zone {
    pub id: String,
    pub name: String,
    pub status: String,
}

#[derive(Deserialize)]
struct Pagination {
    total_pages: Option<u32>,
}

impl CfClient {
    /// List every zone visible to the token in the given Cloudflare account.
    pub async fn list_zones(&self, account_id: &str) -> Result<Vec<Zone>> {
        let mut zones = Vec::new();
        let mut page = 1_u32;
        let mut last_page = page;
        loop {
            let (batch, pagination): (Vec<Zone>, _) = self
                .get(
                    &["zones"],
                    &[
                        ("account.id", account_id),
                        ("per_page", "50"),
                        ("page", &page.to_string()),
                    ],
                )
                .await?;
            zones.extend(batch);
            if let Some(info) = pagination {
                let info: Pagination = serde_json::from_value(info)
                    .map_err(|_| Error::Decode("invalid zone pagination".into()))?;
                last_page = info.total_pages.unwrap_or(last_page);
            }
            if page >= last_page {
                return Ok(zones);
            }
            page += 1;
        }
    }
}
