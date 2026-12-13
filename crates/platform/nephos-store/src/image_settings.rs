//! Validates the trusted security build evidence feed setting.

use serde_json::Value;

/// Setting key for the trusted security build evidence feed.
pub const SECURITY_EVIDENCE_URL_KEY: &str = "image.security_evidence_url";

/// Parses an HTTPS evidence feed URL suitable for storage as a setting.
pub fn security_evidence_url(value: &Value) -> std::result::Result<url::Url, &'static str> {
    value
        .as_str()
        .filter(|url| url.starts_with("https://") && url.len() <= 2048)
        .and_then(|url| url::Url::parse(url).ok())
        .filter(|url| {
            url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
        })
        .ok_or("security evidence URL must be an HTTPS URL without credentials or a fragment")
}
