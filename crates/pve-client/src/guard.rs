//! The isolation guard (ISO-01/02): pure rules, checked before every call that
//! lists or changes a VM. The client feeds them with a fresh read from Proxmox.

use crate::error::{Error, GuardViolation, Result};

/// No Nephos VM may have a VMID below this, whatever the configuration says.
pub const MIN_VMID_FLOOR: u32 = 10_000;
/// Default Proxmox tag on every Nephos VM.
pub const DEFAULT_TAG: &str = "nephos-managed";
/// Default Proxmox pool for Nephos VMs.
pub const DEFAULT_POOL: &str = "nephos";

/// What makes a VM "ours": tag, pool and VMID range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guard {
    pool: String,
    tag: String,
    min_vmid: u32,
}

impl Default for Guard {
    fn default() -> Self {
        Self {
            pool: DEFAULT_POOL.into(),
            tag: DEFAULT_TAG.into(),
            min_vmid: MIN_VMID_FLOOR,
        }
    }
}

impl Guard {
    /// A guard with custom names or a higher first VMID. `min_vmid` below
    /// [`MIN_VMID_FLOOR`] is refused.
    pub fn new(pool: impl Into<String>, tag: impl Into<String>, min_vmid: u32) -> Result<Self> {
        let (pool, tag) = (pool.into(), tag.into());
        if min_vmid < MIN_VMID_FLOOR {
            return Err(Error::Config(format!(
                "min_vmid {min_vmid} is below {MIN_VMID_FLOOR}"
            )));
        }
        if !valid_name(&pool) {
            return Err(Error::Config(format!("invalid pool name `{pool}`")));
        }
        if !valid_tag(&tag) {
            return Err(Error::Config(format!("invalid tag `{tag}`")));
        }
        Ok(Self {
            pool,
            tag,
            min_vmid,
        })
    }

    /// The Nephos pool.
    pub fn pool(&self) -> &str {
        &self.pool
    }

    /// The Nephos tag.
    pub fn tag(&self) -> &str {
        &self.tag
    }

    /// First VMID Nephos may use.
    pub fn min_vmid(&self) -> u32 {
        self.min_vmid
    }

    /// Range check. Needs no read, so it runs first.
    pub fn check_vmid(&self, vmid: u32) -> std::result::Result<(), GuardViolation> {
        if vmid < self.min_vmid {
            return Err(GuardViolation::VmidOutOfRange {
                vmid,
                min: self.min_vmid,
            });
        }
        Ok(())
    }

    /// True when `pool` is the Nephos pool.
    pub fn is_our_pool(&self, pool: Option<&str>) -> bool {
        pool == Some(self.pool.as_str())
    }

    /// True when the tag list (`a;b;c`) contains the Nephos tag exactly.
    pub fn has_tag(&self, tags: &str) -> bool {
        parse_tags(tags).any(|t| t == self.tag)
    }

    /// Tag check for one VM.
    pub fn check_tag(&self, vmid: u32, tags: &str) -> std::result::Result<(), GuardViolation> {
        if self.has_tag(tags) {
            Ok(())
        } else {
            Err(GuardViolation::MissingTag {
                vmid,
                tag: self.tag.clone(),
            })
        }
    }

    /// Pool check for one VM.
    pub fn check_pool(
        &self,
        vmid: u32,
        pool: Option<&str>,
    ) -> std::result::Result<(), GuardViolation> {
        if self.is_our_pool(pool) {
            Ok(())
        } else {
            Err(GuardViolation::NotInPool {
                vmid,
                pool: self.pool.clone(),
            })
        }
    }

    /// A summary from `/cluster/resources` is ours only when all three rules hold.
    pub fn owns(&self, vmid: u32, pool: Option<&str>, tags: &str) -> bool {
        self.check_vmid(vmid).is_ok() && self.is_our_pool(pool) && self.has_tag(tags)
    }
}

/// Split a Proxmox tag list. Proxmox writes `a;b`; commas and spaces are
/// accepted on input too.
pub fn parse_tags(tags: &str) -> impl Iterator<Item = &str> {
    tags.split([';', ',', ' '])
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

/// Proxmox tag syntax: `[A-Za-z0-9_][A-Za-z0-9_.+-]*`.
pub fn valid_tag(tag: &str) -> bool {
    let mut chars = tag.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphanumeric() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '-'))
}

/// Names that go into URL paths (pools, nodes, config keys): no separators or
/// other surprises.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vmid_below_range_is_refused() {
        let g = Guard::default();
        assert!(g.check_vmid(10_000).is_ok());
        assert!(g.check_vmid(123_456).is_ok());
        assert_eq!(
            g.check_vmid(9_999),
            Err(GuardViolation::VmidOutOfRange {
                vmid: 9_999,
                min: 10_000
            })
        );
        assert!(g.check_vmid(100).is_err());
        assert!(g.check_vmid(0).is_err());
    }

    #[test]
    fn range_cannot_be_configured_below_the_floor() {
        assert!(Guard::new("nephos", "nephos-managed", 9_999).is_err());
        assert!(Guard::new("nephos", "nephos-managed", 20_000).is_ok());
    }

    #[test]
    fn tag_must_match_exactly() {
        let g = Guard::default();
        assert!(g.has_tag("nephos-managed"));
        assert!(g.has_tag("web;nephos-managed;db"));
        assert!(g.has_tag("web, nephos-managed"));
        assert!(!g.has_tag(""));
        assert!(!g.has_tag("nephos"));
        assert!(!g.has_tag("nephos-managed-old"));
        assert!(!g.has_tag("Nephos-Managed"));
    }

    #[test]
    fn pool_must_match_exactly() {
        let g = Guard::default();
        assert!(g.is_our_pool(Some("nephos")));
        assert!(!g.is_our_pool(Some("nephos2")));
        assert!(!g.is_our_pool(Some("")));
        assert!(!g.is_our_pool(None));
    }

    #[test]
    fn owns_needs_all_three() {
        let g = Guard::default();
        assert!(g.owns(10_001, Some("nephos"), "nephos-managed"));
        assert!(!g.owns(101, Some("nephos"), "nephos-managed"));
        assert!(!g.owns(10_001, Some("other"), "nephos-managed"));
        assert!(!g.owns(10_001, None, "nephos-managed"));
        assert!(!g.owns(10_001, Some("nephos"), "web"));
    }

    #[test]
    fn name_and_tag_syntax() {
        assert!(valid_tag("nephos-uid_1.2+x"));
        assert!(!valid_tag(""));
        assert!(!valid_tag("-x"));
        assert!(!valid_tag("a b"));
        assert!(!valid_tag("a;b"));
        assert!(valid_name("node-1"));
        assert!(!valid_name("a/b"));
        assert!(!valid_name("../x"));
        assert!(!valid_name(""));
    }
}
