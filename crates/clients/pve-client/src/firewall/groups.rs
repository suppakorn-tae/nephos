//! Cluster security groups (FW-02) and IP sets. Nephos only touches groups and
//! IP sets whose name carries its prefix; everything else in the cluster
//! firewall is invisible to it.

use reqwest::Method;
use serde::Deserialize;
use uuid::Uuid;

use super::ownership::OwnershipEvidence;
use super::rule::{Rule, RuleScope, RuleSpec};
use crate::client::PveClient;
use crate::error::{Error, Result};
use crate::sdn::names::{self, Form, flex_bool};

/// A security group as Proxmox lists it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SecurityGroup {
    /// Group name (`ng<short-id>`).
    pub group: String,
    /// Its comment.
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    digest: Option<String>,
}

/// An IP set as Proxmox lists it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct IpSet {
    /// IP set name.
    pub name: String,
    /// Its comment.
    #[serde(default)]
    pub comment: Option<String>,
}

/// An entry to put in an IP set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpSetEntrySpec {
    /// `a.b.c.d` or `a.b.c.d/n`.
    pub cidr: String,
    /// Exclude this address instead of matching it.
    pub nomatch: bool,
    /// Readable text (printable ASCII, at most 255).
    pub comment: Option<String>,
}

/// An IP set entry as Proxmox lists it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct IpSetEntry {
    /// The address or network.
    pub cidr: String,
    /// Whether it is an exclusion.
    #[serde(default, deserialize_with = "flex_bool")]
    pub nomatch: bool,
    /// Its comment.
    #[serde(default)]
    pub comment: Option<String>,
}

impl PveClient {
    // ---- security groups ---------------------------------------------------

    pub(super) async fn all_groups(&self) -> Result<Vec<SecurityGroup>> {
        self.get(&["cluster", "firewall", "groups"], &[]).await
    }

    /// The Nephos security groups (foreign groups are dropped).
    pub async fn list_security_groups(&self) -> Result<Vec<SecurityGroup>> {
        Ok(self
            .all_groups()
            .await?
            .into_iter()
            .filter(|g| names::is_group(&g.group))
            .collect())
    }

    /// Create a Nephos security group. `false` when it already exists.
    pub async fn ensure_security_group(&self, group: &str, comment: Option<&str>) -> Result<bool> {
        names::owned_group(group)?;
        if let Some(c) = comment {
            names::text("comment", c, 255)?;
        }
        if self.all_groups().await?.iter().any(|g| g.group == group) {
            return Ok(false);
        }
        let mut f = Form::new();
        f.put("group", group).put_opt("comment", comment);
        self.send(
            Method::POST,
            &["cluster", "firewall", "groups"],
            &[],
            f.as_slice(),
        )
        .await?;
        Ok(true)
    }

    /// Verify an existing group's marker or backfill it on a legacy Nephos group.
    /// Returns false when the group has not been published yet. `evidence` is
    /// the caller's allocation evidence: an empty, unmarked group at the
    /// allocated name is claimed only when it supplies it.
    pub async fn verify_security_group_owner(
        &self,
        group: &str,
        id: Uuid,
        evidence: Option<OwnershipEvidence>,
    ) -> Result<bool> {
        let Some(current) = self.owned_group_entry(group, id, evidence).await? else {
            return Ok(false);
        };
        let marker = format!("nephos-uid-{id}");
        if current.comment.as_deref() != Some(marker.as_str()) {
            self.publish_marker(&current, group, &marker).await?;
        }
        Ok(true)
    }

    /// Whether `group` belongs to this resource without publishing the marker.
    /// False when the group is absent; refuses a foreign group at the name. A
    /// legacy group counts as owned until the caller republishes it. An empty,
    /// unmarked group counts as owned only with the caller's allocation
    /// evidence for a live row.
    pub async fn owns_security_group(
        &self,
        group: &str,
        id: Uuid,
        evidence: Option<OwnershipEvidence>,
    ) -> Result<bool> {
        Ok(self.owned_group_entry(group, id, evidence).await?.is_some())
    }

    /// Publish the ownership marker on a group whose rules are installed. A
    /// no-op when the marker is already present.
    pub async fn publish_security_group_owner(&self, group: &str, id: Uuid) -> Result<()> {
        names::owned_group(group)?;
        let Some(current) = self
            .all_groups()
            .await?
            .into_iter()
            .find(|g| g.group == group)
        else {
            return Err(Error::Config(format!(
                "security group `{group}` disappeared before publication"
            )));
        };
        let marker = format!("nephos-uid-{id}");
        if current.comment.as_deref() == Some(marker.as_str()) {
            return Ok(());
        }
        self.publish_marker(&current, group, &marker).await
    }

    /// Write the ownership marker through a digest-guarded update.
    async fn publish_marker(
        &self,
        current: &SecurityGroup,
        group: &str,
        marker: &str,
    ) -> Result<()> {
        let digest = current
            .digest
            .as_deref()
            .ok_or_else(|| Error::Decode("security group has no digest".into()))?;
        self.send(
            Method::POST,
            &["cluster", "firewall", "groups"],
            &[],
            &[
                ("group", group.into()),
                ("rename", group.into()),
                ("comment", marker.into()),
                ("digest", digest.into()),
            ],
        )
        .await?;
        Ok(())
    }

    /// Delete a Nephos security group and its rules. `false` when it is gone.
    /// The caller must check for VM references before deleting the group.
    pub async fn delete_security_group(&self, group: &str) -> Result<bool> {
        names::owned_group(group)?;
        if !self.all_groups().await?.iter().any(|g| g.group == group) {
            return Ok(false);
        }
        self.flush_rules_at(&["cluster", "firewall", "groups", group])
            .await?;
        self.send(
            Method::DELETE,
            &["cluster", "firewall", "groups", group],
            &[],
            &[],
        )
        .await?;
        Ok(true)
    }

    /// Rules of a Nephos security group, in order.
    pub async fn group_rules(&self, group: &str) -> Result<Vec<Rule>> {
        names::owned_group(group)?;
        self.rules_at(&["cluster", "firewall", "groups", group])
            .await
    }

    /// Create or update one rule of a Nephos security group. `true` when
    /// something was sent. The group must exist.
    pub async fn ensure_group_rule(&self, group: &str, rule: &RuleSpec) -> Result<bool> {
        names::owned_group(group)?;
        rule.validate(RuleScope::Group)?;
        if !self.all_groups().await?.iter().any(|g| g.group == group) {
            return Err(Error::Config(format!(
                "security group `{group}` does not exist"
            )));
        }
        self.ensure_rule_at(&["cluster", "firewall", "groups", group], rule)
            .await
    }

    /// Delete a rule of a Nephos security group by its Nephos ID. `false` when
    /// it, or the group, is already gone.
    pub async fn delete_group_rule(&self, group: &str, id: &str) -> Result<bool> {
        names::owned_group(group)?;
        check_rule_id(id)?;
        if !self.all_groups().await?.iter().any(|g| g.group == group) {
            return Ok(false);
        }
        self.delete_rule_at(&["cluster", "firewall", "groups", group], id)
            .await
    }

    // ---- IP sets -------------------------------------------------------------

    async fn all_ipsets(&self) -> Result<Vec<IpSet>> {
        self.get(&["cluster", "firewall", "ipset"], &[]).await
    }

    /// The Nephos IP sets (foreign sets are dropped).
    pub async fn list_ipsets(&self) -> Result<Vec<IpSet>> {
        Ok(self
            .all_ipsets()
            .await?
            .into_iter()
            .filter(|s| names::is_ipset(&s.name))
            .collect())
    }

    /// Create a Nephos IP set. `false` when it already exists.
    pub async fn ensure_ipset(&self, name: &str, comment: Option<&str>) -> Result<bool> {
        names::owned_ipset(name)?;
        if let Some(c) = comment {
            names::text("comment", c, 255)?;
        }
        if self.all_ipsets().await?.iter().any(|s| s.name == name) {
            return Ok(false);
        }
        let mut f = Form::new();
        f.put("name", name).put_opt("comment", comment);
        self.send(
            Method::POST,
            &["cluster", "firewall", "ipset"],
            &[],
            f.as_slice(),
        )
        .await?;
        Ok(true)
    }

    /// Delete a Nephos IP set and its entries. `false` when it is gone. Proxmox
    /// refuses while a rule still refers to it.
    pub async fn delete_ipset(&self, name: &str) -> Result<bool> {
        names::owned_ipset(name)?;
        if !self.all_ipsets().await?.iter().any(|s| s.name == name) {
            return Ok(false);
        }
        // entries an admin added may be IPv6 or aliases that Nephos cannot
        // parse: delete each by the exact string Proxmox stores
        for e in self.ipset_entries(name).await? {
            self.send_ipset_entry_delete(name, &e.cidr).await?;
        }
        self.send(
            Method::DELETE,
            &["cluster", "firewall", "ipset", name],
            &[],
            &[],
        )
        .await?;
        Ok(true)
    }

    /// Entries of a Nephos IP set.
    pub async fn ipset_entries(&self, name: &str) -> Result<Vec<IpSetEntry>> {
        names::owned_ipset(name)?;
        self.get(&["cluster", "firewall", "ipset", name], &[]).await
    }

    /// Add an entry to a Nephos IP set. `false` when the address is already in
    /// it. The IP set must exist.
    pub async fn ensure_ipset_entry(&self, name: &str, entry: &IpSetEntrySpec) -> Result<bool> {
        names::owned_ipset(name)?;
        names::ipv4_or_cidr(&entry.cidr)?;
        if let Some(c) = &entry.comment {
            names::text("comment", c, 255)?;
        }
        if !self.all_ipsets().await?.iter().any(|s| s.name == name) {
            return Err(Error::Config(format!("ip set `{name}` does not exist")));
        }
        if self
            .ipset_entries(name)
            .await?
            .iter()
            .any(|e| e.cidr == entry.cidr)
        {
            return Ok(false);
        }
        let mut f = Form::new();
        f.put("cidr", &entry.cidr)
            .put_opt("comment", entry.comment.as_deref());
        if entry.nomatch {
            f.put("nomatch", "1");
        }
        self.send(
            Method::POST,
            &["cluster", "firewall", "ipset", name],
            &[],
            f.as_slice(),
        )
        .await?;
        Ok(true)
    }

    /// Remove an entry from a Nephos IP set. `false` when it, or the set, is gone.
    pub async fn delete_ipset_entry(&self, name: &str, cidr: &str) -> Result<bool> {
        names::owned_ipset(name)?;
        names::ipv4_or_cidr(cidr)?;
        if !self.all_ipsets().await?.iter().any(|s| s.name == name) {
            return Ok(false);
        }
        if !self
            .ipset_entries(name)
            .await?
            .iter()
            .any(|e| e.cidr == cidr)
        {
            return Ok(false);
        }
        self.send_ipset_entry_delete(name, cidr).await?;
        Ok(true)
    }

    /// `DELETE` one entry by its stored string. The path builder
    /// percent-encodes it (`/` becomes `%2F`), so it cannot add path segments;
    /// strings that could not be one segment are refused.
    async fn send_ipset_entry_delete(&self, name: &str, stored: &str) -> Result<()> {
        let ok = !stored.is_empty()
            && stored.len() <= 255
            && !matches!(stored, "." | "..")
            && stored.bytes().all(|b| (0x21..0x7f).contains(&b));
        if !ok {
            return Err(Error::Decode(format!(
                "ip set `{name}` has an entry that cannot be addressed: `{}`",
                stored.escape_debug()
            )));
        }
        self.send(
            Method::DELETE,
            &["cluster", "firewall", "ipset", name, stored],
            &[],
            &[],
        )
        .await?;
        Ok(())
    }
}

/// A rule ID in a delete call.
pub(super) fn check_rule_id(id: &str) -> Result<()> {
    if crate::guard::valid_name(id) {
        Ok(())
    } else {
        Err(Error::Config(format!("invalid rule ID `{id}`")))
    }
}
