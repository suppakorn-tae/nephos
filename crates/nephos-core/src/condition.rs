//! Observed conditions per resource (the `resource_conditions` table):
//! `Placed`, `Cloned`, `Configured`, `Booted`, `Ready`, `SdnApplied`, …
//! Providers observe them; the engine and the dashboard react to them.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use utoipa::ToSchema;

use crate::error::{Error, Result};

/// Whether a condition holds. Mirrors the `condition_status` enum.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ConditionStatus {
    /// The condition holds.
    True,
    /// The condition does not hold.
    False,
    /// Not known yet (the check has not run or could not run).
    Unknown,
}

impl fmt::Display for ConditionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ConditionStatus::True => "true",
            ConditionStatus::False => "false",
            ConditionStatus::Unknown => "unknown",
        })
    }
}

/// What a condition is about. The database allows any `^[A-Z][A-Za-z]+$`; the
/// conditions Nephos itself uses are the named variants.
///
/// Serialized as a plain string (e.g. `"Ready"`); parsing validates the
/// database rule, so a malformed value can never enter the type.
#[derive(Clone, PartialEq, Eq, Hash, Debug, ToSchema)]
pub enum ConditionType {
    /// The resource is placed on a host.
    Placed,
    /// A clone or template step has finished.
    Cloned,
    /// Configuration (cloud-init, NICs, …) is applied.
    Configured,
    /// The guest is booting or has booted.
    Booted,
    /// The resource is usable.
    Ready,
    /// The SDN applier has applied the staged cluster-wide config (AD-05).
    SdnApplied,
    /// A condition this binary does not name; the database keeps an open set.
    Other(String),
}

impl ConditionType {
    /// The database rule: `^[A-Z][A-Za-z]+$`.
    fn validate(value: &str) -> Result<()> {
        let b = value.as_bytes();
        if b.len() >= 2
            && b[0].is_ascii_uppercase()
            && b[1..].iter().all(|c| c.is_ascii_alphabetic())
        {
            Ok(())
        } else {
            Err(Error::InvalidConditionType(value.to_owned()))
        }
    }

    /// The condition's value in the database and in JSON (e.g. `"Ready"`).
    pub fn as_str(&self) -> &str {
        match self {
            ConditionType::Placed => "Placed",
            ConditionType::Cloned => "Cloned",
            ConditionType::Configured => "Configured",
            ConditionType::Booted => "Booted",
            ConditionType::Ready => "Ready",
            ConditionType::SdnApplied => "SdnApplied",
            ConditionType::Other(value) => value,
        }
    }

    /// Parses a condition type. Unknown values are validated against the
    /// database rule and kept as [`ConditionType::Other`].
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "Placed" => Ok(ConditionType::Placed),
            "Cloned" => Ok(ConditionType::Cloned),
            "Configured" => Ok(ConditionType::Configured),
            "Booted" => Ok(ConditionType::Booted),
            "Ready" => Ok(ConditionType::Ready),
            "SdnApplied" => Ok(ConditionType::SdnApplied),
            other => {
                Self::validate(other)?;
                Ok(ConditionType::Other(other.to_owned()))
            }
        }
    }
}

impl FromStr for ConditionType {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        ConditionType::parse(s)
    }
}

impl Serialize for ConditionType {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ConditionType {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        ConditionType::parse(&value).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for ConditionType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One observed condition on a resource (a row of `resource_conditions`).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize, ToSchema)]
pub struct Condition {
    /// What the condition is about (`type` in the database and in JSON).
    #[serde(rename = "type")]
    pub kind: ConditionType,
    /// Whether it holds.
    pub status: ConditionStatus,
    /// Machine-readable reason, e.g. a Proxmox UPID or an error code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Human-readable detail for the dashboard.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The generation this observation was made at.
    pub observed_generation: u64,
    /// When the status last changed, UTC (AD-11).
    pub last_transition_at: OffsetDateTime,
}

impl Condition {
    /// A fresh condition observed at `now`.
    pub fn new(
        kind: ConditionType,
        status: ConditionStatus,
        observed_generation: u64,
        now: OffsetDateTime,
    ) -> Self {
        Self {
            kind,
            status,
            reason: None,
            message: None,
            observed_generation,
            last_transition_at: now,
        }
    }

    /// With a machine-readable reason.
    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    /// With a human-readable message.
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> OffsetDateTime {
        let format =
            time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");
        let defaults = time::parsing::Parsed::new()
            .with_offset_hour(0)
            .expect("0 is a valid offset hour")
            .with_offset_minute_signed(0)
            .expect("0 is a valid offset minute");
        OffsetDateTime::parse_with_defaults(s.as_bytes(), &format, defaults).expect("time")
    }

    #[test]
    fn known_conditions_round_trip() {
        for (ty, text) in [
            (ConditionType::Placed, "Placed"),
            (ConditionType::Cloned, "Cloned"),
            (ConditionType::Configured, "Configured"),
            (ConditionType::Booted, "Booted"),
            (ConditionType::Ready, "Ready"),
            (ConditionType::SdnApplied, "SdnApplied"),
        ] {
            assert_eq!(ty.as_str(), text);
            assert_eq!(text.parse::<ConditionType>().unwrap(), ty);
        }
    }

    #[test]
    fn unknown_conditions_pass_the_database_rule() {
        let other: ConditionType = "SdnStaged".parse().unwrap();
        assert_eq!(other, ConditionType::Other("SdnStaged".into()));
        for bad in ["lower", "A", "Ready1", "Ready-X", ""] {
            assert!(
                bad.parse::<ConditionType>().is_err(),
                "{bad:?} must not parse"
            );
        }
    }

    #[test]
    fn condition_serializes_with_type_key() {
        let c = Condition::new(
            ConditionType::Ready,
            ConditionStatus::True,
            2,
            at("2026-12-06T08:00:00Z"),
        )
        .with_reason("upid:…")
        .with_message("guest agent answers");
        let json = serde_json::to_string(&c).unwrap();
        assert!(json.contains(r#""type":"Ready""#), "{json}");
        let back: Condition = serde_json::from_str(&json).unwrap();
        assert_eq!(c, back);
    }
}
