//! Desired settings for a gateway's Tailscale subnet router.

use serde::{Deserialize, Serialize};

/// A wire credential with redacted Debug and Display, like the tunnel token.
pub type TailscaleAuthKey = crate::TunnelToken;

/// The gateway's expected identity and complete advertised subnet list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TailscaleConfig {
    pub hostname: String,
    pub tag: String,
    pub routes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_key: Option<TailscaleAuthKey>,
}
