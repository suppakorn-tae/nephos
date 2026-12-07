//! Release index parser: turns a source's release index file into parsed
//! releases (IMG-04).
//!
//! An index is a JSON array of release objects, for example:
//! ```json
//! [
//!   { "version": "26.04", "codename": "platypus", "display_name": "Ubuntu 26.04 LTS",
//!     "track": "lts", "eol_standard": "2031-04-30" },
//!   { "version": "24.10", "codename": "oracular", "display_name": "Ubuntu 24.10",
//!     "track": "stable", "eol_standard": "2025-10-31" }
//! ]
//! ```
//! Only `version` is required; everything else is optional.

use serde::Deserialize;
use time::{Date, Month};

/// One release parsed from a source's release index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedRelease {
    /// The release version (`26.04`, `24.04`, ...).
    pub version: String,
    /// The distro codename, if any.
    pub codename: Option<String>,
    /// Human-readable name; falls back to the version when absent.
    pub display_name: String,
    /// The track the index assigns (`lts`, `stable`, ...), if any.
    pub track: Option<String>,
    /// Standard support end date, if known.
    pub eol_standard: Option<Date>,
}

/// Why a release was (or would be) pulled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullReason {
    /// A new release appeared in the index.
    NewRelease,
    /// A security update triggered a rebuild.
    Security,
    /// The release reached end of standard support.
    Eol,
}

/// Why parsing the release index failed.
#[derive(Debug, thiserror::Error)]
pub enum ParserError {
    /// A release entry has no version.
    #[error("release at position {0} has no version")]
    MissingVersion(usize),
    /// The release index could not be parsed as JSON.
    #[error("failed to parse the release index: {0}")]
    Invalid(#[from] serde_json::Error),
    /// A date in the index is not a calendar date.
    #[error("invalid date {0:?} for release {1}")]
    InvalidDate(String, String),
}

#[derive(Deserialize)]
struct IndexEntry {
    version: Option<String>,
    codename: Option<String>,
    display_name: Option<String>,
    track: Option<String>,
    eol_standard: Option<String>,
}

/// Parses a release index into [`ParsedRelease`]s.
///
/// Entries without a version are reported as an error at their position.
pub fn parse_index(content: &str) -> Result<Vec<ParsedRelease>, ParserError> {
    let entries: Vec<IndexEntry> = serde_json::from_str(content)?;
    let mut releases = Vec::with_capacity(entries.len());
    for (position, entry) in entries.into_iter().enumerate() {
        let Some(version) = entry.version else {
            return Err(ParserError::MissingVersion(position));
        };
        let eol_standard = match entry.eol_standard {
            Some(date) => {
                let mut parts = date.split('-');
                let year: i32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
                let month: u8 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(1);
                let day: u8 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(1);
                Some(
                    Date::from_calendar_date(
                        year,
                        Month::try_from(month).unwrap_or(Month::January),
                        day,
                    )
                    .map_err(|_| ParserError::InvalidDate(date, version.clone()))?,
                )
            }
            None => None,
        };
        let display_name = match entry.display_name {
            Some(name) => name,
            None => version.clone(),
        };
        releases.push(ParsedRelease {
            version,
            codename: entry.codename,
            display_name,
            track: entry.track,
            eol_standard,
        });
    }
    Ok(releases)
}
