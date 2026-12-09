//! The security issue model: normalised severities, the issue record as one
//! feed states it, and the build's package list entry (IMG-04, AD-10).

use serde::Deserialize;

/// How bad the distro says an issue is, normalised.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Negligible (Ubuntu) / unimportant (Debian) / Low (Rocky).
    Negligible,
    /// Low.
    Low,
    /// Medium (Ubuntu/Debian) or Moderate (Rocky).
    Medium,
    /// High (Ubuntu/Debian) or Important (Rocky).
    High,
    /// Critical.
    Critical,
    /// The feed gave no rating we know; fall back to the CVSS score.
    Unknown,
}

impl Severity {
    /// Ubuntu CVE priority: negligible, low, medium, high, critical.
    pub fn from_ubuntu(priority: &str) -> Self {
        let p = priority.trim();
        if p.eq_ignore_ascii_case("negligible") {
            Severity::Negligible
        } else if p.eq_ignore_ascii_case("low") {
            Severity::Low
        } else if p.eq_ignore_ascii_case("medium") {
            Severity::Medium
        } else if p.eq_ignore_ascii_case("high") {
            Severity::High
        } else if p.eq_ignore_ascii_case("critical") {
            Severity::Critical
        } else {
            Severity::Unknown
        }
    }

    /// Debian tracker urgency: "unimportant", "low", "medium", "high"
    /// ("not yet assigned" → Unknown; a trailing "*" or "**" is ignored).
    pub fn from_debian(urgency: &str) -> Self {
        let u = urgency.trim().trim_end_matches('*').trim();
        if u.eq_ignore_ascii_case("unimportant") {
            Severity::Negligible
        } else if u.eq_ignore_ascii_case("low") {
            Severity::Low
        } else if u.eq_ignore_ascii_case("medium") {
            Severity::Medium
        } else if u.eq_ignore_ascii_case("high") {
            Severity::High
        } else {
            Severity::Unknown
        }
    }

    /// Rocky errata severity: Low, Moderate, Important, Critical
    /// (Moderate → Medium, Important → High).
    pub fn from_rocky(severity: &str) -> Self {
        let s = severity.trim();
        if s.eq_ignore_ascii_case("low") {
            Severity::Low
        } else if s.eq_ignore_ascii_case("moderate") {
            Severity::Medium
        } else if s.eq_ignore_ascii_case("important") {
            Severity::High
        } else if s.eq_ignore_ascii_case("critical") {
            Severity::Critical
        } else {
            Severity::Unknown
        }
    }

    /// CVSS base score when the distro gives no rating: >= 9.0 Critical,
    /// >= 7.0 High, >= 4.0 Medium, else Low.
    pub fn from_cvss(score: f32) -> Self {
        if score >= 9.0 {
            Severity::Critical
        } else if score >= 7.0 {
            Severity::High
        } else if score >= 4.0 {
            Severity::Medium
        } else {
            Severity::Low
        }
    }

    /// High or Critical (IMG-04's "major").
    pub fn is_major(self) -> bool {
        matches!(self, Severity::High | Severity::Critical)
    }
}

/// Which version order a feed's versions use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VersionScheme {
    /// Debian package versions (`dpkg --compare-versions` order).
    Deb,
    /// RPM EVRs (`rpmvercmp` order).
    Rpm,
}

/// One issue as one feed states it for one source/binary package.
#[derive(Clone, Debug, PartialEq)]
pub struct SecurityIssue {
    /// Issue id as the feed states it: "USN-7001-1", "CVE-2026-1234",
    /// "RLSA-2026:1234".
    pub id: String,
    /// Binary package name as in the build's package list.
    pub package: String,
    /// Version that fixes the issue; `None` = not fixed yet.
    pub fixed_version: Option<String>,
    /// The distro's rating, normalised.
    pub severity: Severity,
    /// CVSS base score; used only when `severity` is `Unknown`.
    pub cvss: Option<f32>,
}

/// One entry of `image_builds.packages`
/// (`[{"name": .., "version": ..}]`, see `builds/store.rs`).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Package {
    /// Binary package name.
    pub name: String,
    /// Installed version as the agent read it.
    pub version: String,
}

#[cfg(test)]
mod tests {
    use super::Severity;

    #[test]
    fn ubuntu_priority_maps_every_listed_value() {
        assert_eq!(Severity::from_ubuntu("negligible"), Severity::Negligible);
        assert_eq!(Severity::from_ubuntu("low"), Severity::Low);
        assert_eq!(Severity::from_ubuntu("medium"), Severity::Medium);
        assert_eq!(Severity::from_ubuntu("high"), Severity::High);
        assert_eq!(Severity::from_ubuntu("critical"), Severity::Critical);
        assert_eq!(Severity::from_ubuntu("whatever"), Severity::Unknown);
        assert_eq!(Severity::from_ubuntu(""), Severity::Unknown);
    }

    #[test]
    fn debian_urgency_maps_every_listed_value() {
        assert_eq!(Severity::from_debian("unimportant"), Severity::Negligible);
        assert_eq!(Severity::from_debian("low"), Severity::Low);
        assert_eq!(Severity::from_debian("medium"), Severity::Medium);
        assert_eq!(Severity::from_debian("high"), Severity::High);
        assert_eq!(Severity::from_debian("not yet assigned"), Severity::Unknown);
        // A trailing "*" or "**" is ignored.
        assert_eq!(Severity::from_debian("high**"), Severity::High);
        assert_eq!(Severity::from_debian("low*"), Severity::Low);
        assert_eq!(
            Severity::from_debian("not yet assigned*"),
            Severity::Unknown
        );
        assert_eq!(Severity::from_debian(""), Severity::Unknown);
    }

    #[test]
    fn rocky_severity_maps_every_listed_value() {
        assert_eq!(Severity::from_rocky("Low"), Severity::Low);
        assert_eq!(Severity::from_rocky("Moderate"), Severity::Medium);
        assert_eq!(Severity::from_rocky("Important"), Severity::High);
        assert_eq!(Severity::from_rocky("Critical"), Severity::Critical);
        assert_eq!(Severity::from_rocky("bogus"), Severity::Unknown);
    }

    #[test]
    fn cvss_score_bands() {
        assert_eq!(Severity::from_cvss(9.8), Severity::Critical);
        assert_eq!(Severity::from_cvss(9.0), Severity::Critical);
        assert_eq!(Severity::from_cvss(7.5), Severity::High);
        assert_eq!(Severity::from_cvss(7.0), Severity::High);
        assert_eq!(Severity::from_cvss(6.9), Severity::Medium);
        assert_eq!(Severity::from_cvss(4.0), Severity::Medium);
        assert_eq!(Severity::from_cvss(3.9), Severity::Low);
        assert_eq!(Severity::from_cvss(0.0), Severity::Low);
    }

    #[test]
    fn only_high_and_critical_are_major() {
        assert!(Severity::High.is_major());
        assert!(Severity::Critical.is_major());
        assert!(!Severity::Negligible.is_major());
        assert!(!Severity::Low.is_major());
        assert!(!Severity::Medium.is_major());
        assert!(!Severity::Unknown.is_major());
    }
}
