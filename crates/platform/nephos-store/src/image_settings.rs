//! Validates the trusted security build evidence feed setting.

use serde_json::Value;

/// Setting key for the trusted security build evidence feed.
pub const SECURITY_EVIDENCE_URL_KEY: &str = "image.security_evidence_url";

const URL_ERROR: &str =
    "security evidence URL must be an HTTPS URL without credentials, a query or a fragment";

/// Parses an HTTPS evidence feed URL suitable for storage as a setting.
pub fn security_evidence_url(value: &Value) -> std::result::Result<url::Url, &'static str> {
    parse_security_https_url(value.as_str().ok_or(URL_ERROR)?).ok_or(URL_ERROR)
}

/// Parses a security feed or image URL with an HTTPS host and no credentials.
pub fn parse_security_https_url(raw: &str) -> Option<url::Url> {
    let authority = raw.strip_prefix("https://")?.split('/').next()?;
    if authority.is_empty()
        || authority.contains('@')
        || raw.len() > 2048
        || raw
            .bytes()
            .any(|byte| byte <= b' ' || matches!(byte, 127 | b'\\' | b'?' | b'#'))
    {
        return None;
    }
    url::Url::parse(raw).ok().filter(|url| url.host().is_some())
}
