//! Ownership evidence for Nephos security groups: which group at a name this
//! resource may claim, and what a legacy group must look like to be adopted.

use uuid::Uuid;

use super::groups::SecurityGroup;
use crate::client::PveClient;
use crate::error::Result;
use crate::sdn::names;

/// Independent allocation evidence for an empty, unmarked group: the caller
/// positively established a live `security_groups` row whose UUID derives the
/// group name. pve-client has no store access, so only the caller (a provider)
/// can supply it; the client refuses an empty, unmarked group at the
/// allocated name unless this evidence is supplied for the resource.
#[derive(Debug, Clone, Copy)]
pub struct OwnershipEvidence {
    allocated: Uuid,
}

impl OwnershipEvidence {
    /// Evidence that the row `id` allocates `group`, when the group name
    /// derives from the row's UUID. `None` when it does not: a name no row
    /// allocates never carries evidence.
    #[must_use]
    pub fn new(id: Uuid, group: &str) -> Option<Self> {
        (names::group_name(id) == group).then_some(Self { allocated: id })
    }
}

impl PveClient {
    /// `Ok(None)` when the group is absent. Refuses a group at the name that is
    /// not this resource's: an unmarked group is claimed only with independent
    /// evidence of legacy Nephos ownership.
    pub(super) async fn owned_group_entry(
        &self,
        group: &str,
        id: Uuid,
        evidence: Option<OwnershipEvidence>,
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
        // markers. An empty group carries no rule evidence, so it is claimed
        // only when the caller supplies the allocation evidence of a live row
        // for this resource. Otherwise refuse and leave the group untouched.
        let allocated = evidence.is_some_and(|evidence| evidence.allocated == id);
        if current.comment.as_deref().is_some_and(|c| !c.is_empty())
            || group != names::group_name(id)
            || !self.legacy_group(group, allocated).await?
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

    /// Whether a legacy, unmarked group at the allocated name is ours: its
    /// rules match the provider's shape, `sg-in-<n>`/`sg-out-<n>` Nephos IDs
    /// and no `nephos-uid-` marker of another resource. An empty group carries
    /// no evidence either way: an operator's empty group at the allocated name
    /// looks exactly like a half-built one of ours, so it is claimed only when
    /// `allocated` (the caller's live row that derives this name) says the
    /// group is ours to adopt.
    pub(super) async fn legacy_group(&self, group: &str, allocated: bool) -> Result<bool> {
        let rules = self.group_rules(group).await?;
        if rules.is_empty() {
            return Ok(allocated);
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
