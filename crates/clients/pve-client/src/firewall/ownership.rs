//! Ownership evidence for Nephos security groups: which group at a name this
//! resource may claim, and what a legacy group must look like to be adopted.

use uuid::Uuid;

use super::groups::SecurityGroup;
use crate::client::PveClient;
use crate::error::Result;
use crate::sdn::names;

impl PveClient {
    /// `Ok(None)` when the group is absent. Refuses a group at the name that is
    /// not this resource's: an unmarked group is claimed only with independent
    /// evidence of legacy Nephos ownership.
    pub(super) async fn owned_group_entry(
        &self,
        group: &str,
        id: Uuid,
    ) -> Result<Option<SecurityGroup>> {
        names::owned_group(group)?;
        let Some(current) = self
            .all_groups()
            .await?
            .into_iter()
            .find(|g| g.group == group)
        else {
            return Ok(None);
        };
        let marker = format!("nephos-uid-{id}");
        if current.comment.as_deref() == Some(marker.as_str()) {
            return Ok(Some(current));
        }
        // Older providers wrote no comment. Claim one only with independent
        // evidence of legacy ownership: the exact name allocated from this ID,
        // no comment, and rules in the provider's shape without foreign
        // markers. Otherwise refuse and leave the group untouched.
        if current.comment.as_deref().is_some_and(|c| !c.is_empty())
            || group != format!("ng{:016x}", id.as_u128() as u64)
            || !self.legacy_group_rules(group).await?
        {
            return Err(crate::GuardViolation::NotOwned {
                kind: "security group",
                id: group.into(),
                why: "missing the matching Nephos resource marker".into(),
            }
            .into());
        }
        Ok(Some(current))
    }

    /// Whether a group's rules match the provider's shape: `sg-in-<n>`/`sg-out-<n>`
    /// Nephos IDs and no `nephos-uid-` marker of another resource. An empty
    /// group carries no evidence either way: an operator's empty group at the
    /// allocated name looks exactly like a half-built one of ours, so only
    /// rules in the provider's shape can prove a legacy group.
    pub(super) async fn legacy_group_rules(&self, group: &str) -> Result<bool> {
        let rules = self.group_rules(group).await?;
        if rules.is_empty() {
            return Ok(false);
        }
        for rule in &rules {
            let shaped = rule.id.as_deref().is_some_and(|id| {
                ["sg-in-", "sg-out-"].iter().any(|prefix| {
                    id.strip_prefix(prefix).is_some_and(|slot| {
                        !slot.is_empty() && slot.bytes().all(|b| b.is_ascii_digit())
                    })
                })
            });
            let foreign = rule
                .fields
                .get("comment")
                .is_some_and(|comment| comment.contains("nephos-uid-"));
            if !shaped || foreign {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
