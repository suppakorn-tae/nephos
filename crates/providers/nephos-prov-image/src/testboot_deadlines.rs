//! The test-boot deadlines an operator may set from the environment (#1010).

use std::time::Duration;

use crate::testboot::TestBootConfig;

/// Environment variable for the wait until the VM reads `running`.
pub const BOOT_DEADLINE_VAR: &str = "NEPHOS_TESTBOOT_BOOT_DEADLINE_SECS";
/// Environment variable for the wait until the guest agent answers.
pub const AGENT_DEADLINE_VAR: &str = "NEPHOS_TESTBOOT_AGENT_DEADLINE_SECS";
/// Environment variable for the wait until `cloud-init status` reports `done`.
pub const CLOUDINIT_DEADLINE_VAR: &str = "NEPHOS_TESTBOOT_CLOUDINIT_DEADLINE_SECS";

/// The longest deadline accepted, in seconds. It keeps the deadline sum far
/// from `Instant` overflow and stops a typo from parking a build for days.
pub const MAX_DEADLINE_SECS: u64 = 3600;

/// A deadline variable that is set but not usable.
#[derive(Debug, thiserror::Error)]
#[error("{var} must be a whole number of seconds from 1 to {MAX_DEADLINE_SECS}, got {value:?}")]
pub struct InvalidDeadline {
    /// The variable that holds the bad value.
    pub var: &'static str,
    /// The value as it was set.
    pub value: String,
}

/// The three waits of a test boot that depend on how fast the host can run a
/// guest. Unset variables keep the [`TestBootConfig`] defaults, so a KVM host
/// behaves as before; a nested lab without KVM raises them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TestBootDeadlines {
    /// How long to wait for the power status to read `running`.
    pub boot: Duration,
    /// How long to wait for the guest agent to answer a ping.
    pub agent: Duration,
    /// How long to wait for `cloud-init status` to report `done`.
    pub cloudinit: Duration,
}

impl Default for TestBootDeadlines {
    fn default() -> Self {
        let config = TestBootConfig::default();
        Self {
            boot: config.boot_deadline,
            agent: config.agent_deadline,
            cloudinit: config.cloudinit_deadline,
        }
    }
}

impl TestBootDeadlines {
    /// Reads the three variables from the process environment.
    ///
    /// # Errors
    ///
    /// A variable that is set to anything but a whole number of seconds from
    /// 1 to [`MAX_DEADLINE_SECS`] (including an empty or non-UTF-8 value).
    pub fn from_env() -> Result<Self, InvalidDeadline> {
        Self::from_lookup(|var| match std::env::var(var) {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(value)) => Some(value.to_string_lossy().into()),
        })
    }

    /// Reads the three variables through `lookup`, which returns `None` for
    /// an unset one.
    ///
    /// # Errors
    ///
    /// See [`Self::from_env`].
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, InvalidDeadline> {
        let defaults = Self::default();
        let read = |var: &'static str, default: Duration| match lookup(var) {
            None => Ok(default),
            Some(value) => parse_secs(var, &value),
        };
        Ok(Self {
            boot: read(BOOT_DEADLINE_VAR, defaults.boot)?,
            agent: read(AGENT_DEADLINE_VAR, defaults.agent)?,
            cloudinit: read(CLOUDINIT_DEADLINE_VAR, defaults.cloudinit)?,
        })
    }
}

fn parse_secs(var: &'static str, value: &str) -> Result<Duration, InvalidDeadline> {
    // Digits only: `u64::from_str` would also take a leading `+`.
    let secs = value
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| value.parse::<u64>().ok())
        .flatten()
        .filter(|secs| (1..=MAX_DEADLINE_SECS).contains(secs));
    secs.map(Duration::from_secs)
        .ok_or_else(|| InvalidDeadline {
            var,
            value: value.to_owned(),
        })
}

impl TestBootConfig {
    /// This config with the deadlines replaced.
    #[must_use]
    pub fn with_deadlines(self, deadlines: TestBootDeadlines) -> Self {
        Self {
            boot_deadline: deadlines.boot,
            agent_deadline: deadlines.agent,
            cloudinit_deadline: deadlines.cloudinit,
            ..self
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn read(vars: &[(&str, &str)]) -> Result<TestBootDeadlines, InvalidDeadline> {
        let vars: HashMap<_, _> = vars.iter().copied().collect();
        TestBootDeadlines::from_lookup(|var| vars.get(var).map(|value| (*value).to_owned()))
    }

    #[test]
    fn unset_keeps_the_defaults() {
        let deadlines = read(&[]).unwrap();
        assert_eq!(deadlines, TestBootDeadlines::default());
        assert_eq!(deadlines.boot, Duration::from_secs(60));
        assert_eq!(deadlines.agent, Duration::from_secs(60));
        assert_eq!(deadlines.cloudinit, Duration::from_secs(90));
        let config = TestBootConfig::default().with_deadlines(deadlines);
        assert_eq!(config.boot_deadline, Duration::from_secs(60));
        assert_eq!(config.agent_deadline, Duration::from_secs(60));
        assert_eq!(config.cloudinit_deadline, Duration::from_secs(90));
    }

    #[test]
    fn set_values_are_used_and_the_rest_keep_defaults() {
        let deadlines = read(&[
            (AGENT_DEADLINE_VAR, "300"),
            (CLOUDINIT_DEADLINE_VAR, "3600"),
        ])
        .unwrap();
        assert_eq!(deadlines.boot, Duration::from_secs(60));
        assert_eq!(deadlines.agent, Duration::from_secs(300));
        assert_eq!(deadlines.cloudinit, Duration::from_secs(3600));
        let config = TestBootConfig::default().with_deadlines(deadlines);
        assert_eq!(config.agent_deadline, Duration::from_secs(300));
        assert_eq!(config.packages_deadline, Duration::from_secs(30));
        let all = read(&[
            (BOOT_DEADLINE_VAR, "300"),
            (AGENT_DEADLINE_VAR, "300"),
            (CLOUDINIT_DEADLINE_VAR, "300"),
        ])
        .unwrap();
        assert_eq!(all.boot, Duration::from_secs(300));
    }

    #[test]
    fn invalid_values_name_the_variable() {
        for var in [
            BOOT_DEADLINE_VAR,
            AGENT_DEADLINE_VAR,
            CLOUDINIT_DEADLINE_VAR,
        ] {
            for bad in [
                "",
                "0",
                "-5",
                "+5",
                "1.5",
                "5s",
                " 5",
                "abc",
                "3601",
                "99999999999999999999",
            ] {
                let error = read(&[(var, bad)]).unwrap_err();
                assert_eq!(error.var, var, "value {bad:?}");
                assert!(error.to_string().contains(var), "value {bad:?}");
            }
        }
    }
}
