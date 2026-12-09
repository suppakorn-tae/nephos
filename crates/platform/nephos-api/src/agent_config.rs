//! Agent listener configuration from the environment.
//!
//! `NEPHOS_AGENT_LISTEN` and `NEPHOS_AGENT_URL` control the mutual-TLS agent
//! listener (see `docs/architecture.md` §Configuration).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use crate::config::ConfigError;

/// The default `NEPHOS_AGENT_LISTEN` when the variable is unset.
const DEFAULT_AGENT_LISTEN: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8443);

/// Agent listener configuration: the bind address and the URL agents use.
#[derive(Clone, Debug)]
pub struct AgentConfig {
    /// `NEPHOS_AGENT_LISTEN`: the address the mutual-TLS agent listener binds.
    pub listen: SocketAddr,
    /// `NEPHOS_AGENT_URL`: the URL agents use after enrolment (mutual TLS on
    /// port 8443). Defaults to `https://<host of NEPHOS_PUBLIC_URL>:8443`.
    pub url: Option<String>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            listen: DEFAULT_AGENT_LISTEN,
            url: None,
        }
    }
}

impl AgentConfig {
    /// Reads agent configuration from an explicit set of variables.
    ///
    /// `public_url` is the value of `NEPHOS_PUBLIC_URL` (if any); the agent URL
    /// defaults to its host on port 8443.
    pub fn from_vars<I, K, V>(vars: I, public_url: Option<&str>) -> Result<Self, ConfigError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let vars: HashMap<String, String> = vars
            .into_iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect();
        let get = |name: &str| {
            vars.get(name)
                .map(String::as_str)
                .filter(|value| !value.is_empty())
        };

        let url = match get("NEPHOS_AGENT_URL") {
            Some(value) => Some(value.to_owned()),
            None => public_url
                .and_then(|url| host_from_url(url).map(|host| format!("https://{host}:8443"))),
        };

        let listen = match get("NEPHOS_AGENT_LISTEN") {
            Some(value) => value
                .parse::<SocketAddr>()
                .map_err(|_| ConfigError::Invalid {
                    variable: "NEPHOS_AGENT_LISTEN",
                    value: value.to_owned(),
                    hint: "use an ip:port pair, for example 0.0.0.0:8443",
                })?,
            None => DEFAULT_AGENT_LISTEN,
        };

        Ok(Self { listen, url })
    }

    /// The host part of `NEPHOS_AGENT_URL`, e.g. `cloud.example.com` from
    /// `https://cloud.example.com:8443`. Used for the agent mTLS server cert.
    pub fn host(&self) -> Option<&str> {
        self.url.as_deref().and_then(host_from_url)
    }
}

/// Extracts the host from a URL like `https://cloud.example.com` or
/// `https://cloud.example.com:443`, returning `cloud.example.com`.
pub(crate) fn host_from_url(url: &str) -> Option<&str> {
    let without_scheme = url
        .strip_prefix("https://")
        .or(url.strip_prefix("http://"))?;
    let host_port = without_scheme.split('/').next()?;
    host_port.split(':').next()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATABASE_URL: &str = "postgres://nephos:secret@localhost:5432/nephos";

    fn parse(vars: &[(&str, &str)], public_url: Option<&str>) -> Result<AgentConfig, ConfigError> {
        AgentConfig::from_vars(vars.iter().copied(), public_url)
    }

    #[test]
    fn agent_url_defaults_to_public_url_host_port_8443() {
        let config = parse(
            &[("NEPHOS_DATABASE_URL", DATABASE_URL)],
            Some("https://cloud.example.com"),
        )
        .expect("valid config");
        assert_eq!(
            config.url.as_deref(),
            Some("https://cloud.example.com:8443")
        );
        assert_eq!(config.listen, DEFAULT_AGENT_LISTEN);
    }

    #[test]
    fn agent_url_is_none_when_public_url_is_none() {
        let config = parse(&[("NEPHOS_DATABASE_URL", DATABASE_URL)], None).expect("valid config");
        assert_eq!(config.url, None);
    }

    #[test]
    fn agent_listen_can_be_overridden() {
        let config = parse(
            &[
                ("NEPHOS_DATABASE_URL", DATABASE_URL),
                ("NEPHOS_AGENT_LISTEN", "127.0.0.1:8443"),
            ],
            Some("https://cloud.example.com"),
        )
        .expect("valid config");
        assert_eq!(config.listen, "127.0.0.1:8443".parse().expect("addr"));
    }

    #[test]
    fn agent_url_can_be_overridden() {
        let config = parse(
            &[
                ("NEPHOS_DATABASE_URL", DATABASE_URL),
                ("NEPHOS_AGENT_URL", "https://agent.example.com:8443"),
            ],
            Some("https://cloud.example.com"),
        )
        .expect("valid config");
        assert_eq!(
            config.url.as_deref(),
            Some("https://agent.example.com:8443")
        );
    }

    #[test]
    fn empty_agent_listen_falls_back_to_default() {
        let config = parse(
            &[
                ("NEPHOS_DATABASE_URL", DATABASE_URL),
                ("NEPHOS_AGENT_LISTEN", ""),
            ],
            None,
        )
        .expect("valid config");
        assert_eq!(config.listen, DEFAULT_AGENT_LISTEN);
    }

    #[test]
    fn invalid_agent_listen_names_the_variable() {
        let vars = [
            ("NEPHOS_DATABASE_URL", DATABASE_URL),
            ("NEPHOS_AGENT_LISTEN", "8443"),
        ];
        let message = parse(&vars, None).unwrap_err().to_string();
        assert!(message.contains("NEPHOS_AGENT_LISTEN"), "{message}");
        assert!(message.contains("0.0.0.0:8443"), "{message}");
    }
}
