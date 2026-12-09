//! Server configuration from the environment (architecture §Configuration).
//!
//! Only what Nephos needs to start lives in the environment; everything an
//! admin changes later lives in the database and is edited in the dashboard
//! (ARC-05). Every default here matches the table in
//! `docs/architecture.md` §Configuration.
//!
//! A value that cannot be used is an error naming the variable and saying
//! what to set it to instead (UX-03). Unknown variables are ignored.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::str::FromStr;

use thiserror::Error;

/// The default `NEPHOS_LISTEN` when the variable is unset.
const DEFAULT_LISTEN: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8080);

/// The default `NEPHOS_AGENT_LISTEN` when the variable is unset.
const DEFAULT_AGENT_LISTEN: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8443);

/// The default `NEPHOS_WORKERS` when the variable is unset.
const DEFAULT_WORKERS: usize = 8;

/// The default `NEPHOS_MASTER_KEY_FILE` when the variable is unset.
const DEFAULT_MASTER_KEY_FILE: &str = "/etc/nephos/master.key";

/// The default `NEPHOS_DEFAULT_TZ` when the variable is unset.
const DEFAULT_TZ: &str = "Asia/Bangkok";

/// The default `NEPHOS_API_URL` when the variable is unset.
const DEFAULT_API_URL: &str = "http://nephos:8080";

/// A configuration error. The message names the offending variable and says
/// what to do about it (UX-03).
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    /// A required variable is missing.
    #[error("{variable} is required: {hint}")]
    Missing {
        /// The environment variable that must be set.
        variable: &'static str,
        /// What to set it to.
        hint: &'static str,
    },
    /// A variable is set but its value cannot be used.
    #[error("{variable} = {value:?} is not valid: {hint}")]
    Invalid {
        /// The environment variable that was rejected.
        variable: &'static str,
        /// The value that was rejected.
        value: String,
        /// What to set it to instead.
        hint: &'static str,
    },
}

/// What this process runs (AD-01: one binary, three roles).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// API and engine in one process; the default.
    All,
    /// The HTTP API only.
    Api,
    /// The job engine only.
    Worker,
}

impl Role {
    /// The value `NEPHOS_ROLE` accepts for this role.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Api => "api",
            Self::Worker => "worker",
        }
    }
}

impl FromStr for Role {
    type Err = ConfigError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "all" => Ok(Self::All),
            "api" => Ok(Self::Api),
            "worker" => Ok(Self::Worker),
            _ => Err(ConfigError::Invalid {
                variable: "NEPHOS_ROLE",
                value: value.to_owned(),
                hint: "use \"all\", \"api\" or \"worker\"",
            }),
        }
    }
}

/// Everything the server reads from the environment at start-up.
#[derive(Clone)]
pub struct Config {
    /// `NEPHOS_DATABASE_URL`: the PostgreSQL connection URL. Required.
    pub database_url: String,
    /// `NEPHOS_PUBLIC_URL`: how users reach the panel, e.g.
    /// `https://cloud.example.com`; used for cookies and OIDC redirects.
    /// Unset on a fresh install.
    pub public_url: Option<String>,
    /// `NEPHOS_AGENT_URL`: the URL agents use after enrolment (mutual TLS on
    /// port 8443). Defaults to `https://<host of NEPHOS_PUBLIC_URL>:8443`.
    pub agent_url: Option<String>,
    /// `NEPHOS_LISTEN`: the address the HTTP API binds behind Caddy.
    pub listen: SocketAddr,
    /// `NEPHOS_AGENT_LISTEN`: the address the mutual-TLS agent listener binds.
    pub agent_listen: SocketAddr,
    /// `NEPHOS_MASTER_KEY_FILE`: the secret-encryption key (NFR-02).
    pub master_key_file: PathBuf,
    /// `NEPHOS_DEFAULT_TZ`: the display zone for users without their own
    /// (UX-09). The IANA name is carried as-is; start-up validation needs a
    /// time-zone database and lands with `GET /api/config`.
    pub default_tz: String,
    /// `NEPHOS_WORKERS`: how many jobs run in parallel.
    pub workers: usize,
    /// `NEPHOS_ROLE`: what this process runs (AD-01).
    pub role: Role,
    /// `NEPHOS_API_URL`: where the dashboard reaches the API over the
    /// internal network.
    pub api_url: String,
    /// `NEPHOS_BOOTSTRAP_ADMIN`: the first admin's username; the password is
    /// printed once on first start. Unset once the first admin exists.
    pub bootstrap_admin: Option<String>,
}

impl Config {
    /// The host part of `NEPHOS_AGENT_URL`, e.g. `cloud.example.com` from
    /// `https://cloud.example.com:8443`. Used for the agent mTLS server cert.
    pub fn agent_host(&self) -> Option<&str> {
        self.agent_url.as_deref().and_then(host_from_url)
    }

    /// Reads the configuration from the process environment.
    ///
    /// ```no_run
    /// # fn main() -> Result<(), nephos_api::ConfigError> {
    /// let config = nephos_api::Config::from_env()?;
    /// println!("listening on {}", config.listen);
    /// # Ok(())
    /// # }
    /// ```
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_vars(std::env::vars())
    }

    /// Reads the configuration from an explicit set of variables.
    ///
    /// [`from_env`](Self::from_env) calls this with the process environment;
    /// tests pass their own variables instead of mutating the process
    /// environment (which is not safe while other tests run).
    ///
    /// A variable set to the empty string counts as unset: the documented
    /// default applies, and a required variable reports that it is missing.
    pub fn from_vars<I, K, V>(vars: I) -> Result<Self, ConfigError>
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

        let database_url = get("NEPHOS_DATABASE_URL")
            .ok_or(ConfigError::Missing {
                variable: "NEPHOS_DATABASE_URL",
                hint: "set it to your PostgreSQL connection URL, for example \
                       postgres://nephos:secret@localhost:5432/nephos",
            })?
            .to_owned();

        let public_url = get("NEPHOS_PUBLIC_URL").map(str::to_owned);

        let agent_url = match get("NEPHOS_AGENT_URL") {
            Some(value) => Some(value.to_owned()),
            None => public_url
                .as_deref()
                .and_then(|url| host_from_url(url).map(|host| format!("https://{host}:8443"))),
        };

        let listen = match get("NEPHOS_LISTEN") {
            Some(value) => value
                .parse::<SocketAddr>()
                .map_err(|_| ConfigError::Invalid {
                    variable: "NEPHOS_LISTEN",
                    value: value.to_owned(),
                    hint: "use an ip:port pair, for example 0.0.0.0:8080",
                })?,
            None => DEFAULT_LISTEN,
        };

        let agent_listen = match get("NEPHOS_AGENT_LISTEN") {
            Some(value) => value
                .parse::<SocketAddr>()
                .map_err(|_| ConfigError::Invalid {
                    variable: "NEPHOS_AGENT_LISTEN",
                    value: value.to_owned(),
                    hint: "use an ip:port pair, for example 0.0.0.0:8443",
                })?,
            None => DEFAULT_AGENT_LISTEN,
        };

        let master_key_file =
            PathBuf::from(get("NEPHOS_MASTER_KEY_FILE").unwrap_or(DEFAULT_MASTER_KEY_FILE));

        let default_tz = get("NEPHOS_DEFAULT_TZ").unwrap_or(DEFAULT_TZ).to_owned();

        let workers = match get("NEPHOS_WORKERS") {
            Some(value) => match value.parse::<usize>() {
                Ok(workers) if workers > 0 => workers,
                _ => {
                    return Err(ConfigError::Invalid {
                        variable: "NEPHOS_WORKERS",
                        value: value.to_owned(),
                        hint: "use a whole number of 1 or more, for example 8",
                    });
                }
            },
            None => DEFAULT_WORKERS,
        };

        let role = match get("NEPHOS_ROLE") {
            Some(value) => value.parse::<Role>()?,
            None => Role::All,
        };

        let api_url = get("NEPHOS_API_URL").unwrap_or(DEFAULT_API_URL).to_owned();
        let bootstrap_admin = get("NEPHOS_BOOTSTRAP_ADMIN").map(str::to_owned);

        Ok(Self {
            database_url,
            public_url,
            agent_url,
            listen,
            agent_listen,
            master_key_file,
            default_tz,
            workers,
            role,
            api_url,
            bootstrap_admin,
        })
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

    fn parse(vars: &[(&str, &str)]) -> Result<Config, ConfigError> {
        Config::from_vars(vars.iter().copied())
    }

    #[test]
    fn defaults_match_the_documented_table() {
        let config = parse(&[("NEPHOS_DATABASE_URL", DATABASE_URL)]).expect("valid config");
        assert_eq!(config.database_url, DATABASE_URL);
        assert_eq!(config.listen, DEFAULT_LISTEN);
        assert_eq!(
            config.master_key_file,
            PathBuf::from("/etc/nephos/master.key")
        );
        assert_eq!(config.default_tz, "Asia/Bangkok");
        assert_eq!(config.workers, 8);
        assert_eq!(config.role, Role::All);
        assert_eq!(config.api_url, "http://nephos:8080");
        assert_eq!(config.public_url, None);
        assert_eq!(config.agent_url, None);
        assert_eq!(config.agent_listen, DEFAULT_AGENT_LISTEN);
        assert_eq!(config.bootstrap_admin, None);
    }

    #[test]
    fn every_variable_can_be_overridden() {
        let config = parse(&[
            ("NEPHOS_DATABASE_URL", DATABASE_URL),
            ("NEPHOS_PUBLIC_URL", "https://cloud.example.com"),
            ("NEPHOS_LISTEN", "127.0.0.1:18080"),
            ("NEPHOS_AGENT_LISTEN", "127.0.0.1:8443"),
            ("NEPHOS_AGENT_URL", "https://agent.example.com:8443"),
            ("NEPHOS_MASTER_KEY_FILE", "/run/secrets/master.key"),
            ("NEPHOS_DEFAULT_TZ", "UTC"),
            ("NEPHOS_WORKERS", "3"),
            ("NEPHOS_ROLE", "worker"),
            ("NEPHOS_API_URL", "http://api.example.com:8080"),
            ("NEPHOS_BOOTSTRAP_ADMIN", "admin"),
        ])
        .expect("valid config");
        assert_eq!(config.database_url, DATABASE_URL);
        assert_eq!(
            config.public_url.as_deref(),
            Some("https://cloud.example.com")
        );
        assert_eq!(
            config.agent_url.as_deref(),
            Some("https://agent.example.com:8443")
        );
        assert_eq!(config.listen, "127.0.0.1:18080".parse().expect("addr"));
        assert_eq!(config.agent_listen, "127.0.0.1:8443".parse().expect("addr"));
        assert_eq!(
            config.master_key_file,
            PathBuf::from("/run/secrets/master.key")
        );
        assert_eq!(config.default_tz, "UTC");
        assert_eq!(config.workers, 3);
        assert_eq!(config.role, Role::Worker);
        assert_eq!(config.api_url, "http://api.example.com:8080");
        assert_eq!(config.bootstrap_admin.as_deref(), Some("admin"));
    }

    #[test]
    fn agent_url_defaults_to_public_url_host_port_8443() {
        let config = parse(&[
            ("NEPHOS_DATABASE_URL", DATABASE_URL),
            ("NEPHOS_PUBLIC_URL", "https://cloud.example.com"),
        ])
        .expect("valid config");
        assert_eq!(
            config.agent_url.as_deref(),
            Some("https://cloud.example.com:8443")
        );
        assert_eq!(config.agent_listen, DEFAULT_AGENT_LISTEN);
    }

    #[test]
    fn agent_url_is_none_when_public_url_is_none() {
        let config = parse(&[("NEPHOS_DATABASE_URL", DATABASE_URL)]).expect("valid config");
        assert_eq!(config.agent_url, None);
    }

    #[test]
    fn empty_values_fall_back_to_the_defaults() {
        let config = parse(&[
            ("NEPHOS_DATABASE_URL", DATABASE_URL),
            ("NEPHOS_LISTEN", ""),
            ("NEPHOS_ROLE", ""),
            ("NEPHOS_WORKERS", ""),
        ])
        .expect("valid config");
        assert_eq!(config.listen, DEFAULT_LISTEN);
        assert_eq!(config.role, Role::All);
        assert_eq!(config.workers, DEFAULT_WORKERS);
    }

    fn error(vars: &[(&str, &str)]) -> ConfigError {
        match parse(vars) {
            Ok(_) => panic!("configuration must be rejected: {vars:?}"),
            Err(error) => error,
        }
    }

    #[test]
    fn missing_or_empty_database_url_names_the_variable_and_what_to_do() {
        for vars in [vec![], vec![("NEPHOS_DATABASE_URL", "")]] {
            let message = error(&vars).to_string();
            assert!(message.contains("NEPHOS_DATABASE_URL"), "{message}");
            assert!(
                message.contains("postgres://"),
                "says what to do: {message}"
            );
        }
    }

    #[test]
    fn an_invalid_value_names_its_variable_and_says_what_to_do() {
        for (name, value, example) in [
            ("NEPHOS_LISTEN", "8080", "0.0.0.0:8080"),
            ("NEPHOS_WORKERS", "0", "8"),
            ("NEPHOS_WORKERS", "-1", "8"),
            ("NEPHOS_WORKERS", "eight", "8"),
        ] {
            let vars = [("NEPHOS_DATABASE_URL", DATABASE_URL), (name, value)];
            let message = error(&vars).to_string();
            assert!(message.contains(name), "{name}: {message}");
            assert!(
                message.contains(example),
                "{name} says what to do: {message}"
            );
        }
    }

    #[test]
    fn an_unknown_role_names_the_variable_and_lists_the_choices() {
        let vars = [
            ("NEPHOS_DATABASE_URL", DATABASE_URL),
            ("NEPHOS_ROLE", "server"),
        ];
        let message = error(&vars).to_string();
        assert!(message.contains("NEPHOS_ROLE"), "{message}");
        for choice in ["all", "api", "worker"] {
            assert!(message.contains(choice), "lists {choice}: {message}");
        }
    }

    #[test]
    fn every_role_parses_and_round_trips() {
        for (value, role) in [
            ("all", Role::All),
            ("api", Role::Api),
            ("worker", Role::Worker),
        ] {
            assert_eq!(value.parse::<Role>(), Ok(role));
            assert_eq!(role.as_str(), value);
        }
    }

    #[test]
    fn unknown_variables_are_ignored() {
        let config = parse(&[
            ("NEPHOS_DATABASE_URL", DATABASE_URL),
            ("SOME_OTHER_SETTING", "whatever"),
        ])
        .expect("valid config");
        assert_eq!(config.role, Role::All);
    }
}
