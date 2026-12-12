//! Extraction of verified OIDC group claims from an ID token (ACC-03, NFR-04).
//!
//! The provider's `groups_claim` names the claim holding the user's groups.
//! Groups are read only after signature/issuer/audience/expiry/nonce
//! verification, matched exactly (case-sensitive, no trimming or coercion),
//! deduplicated, and validated with the same rules as group mapping input.
//! Warnings are sanitized: they never log the raw claim payload or group list.

use crate::auth::Error;
use nephos_store::users;
use openidconnect::AdditionalClaims;
use openidconnect::LocalizedClaim;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Additional ID token claims: every non-standard claim lands in a flattened
/// map so the provider's configured `groups_claim` can be read by name.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GroupClaims {
    #[serde(flatten)]
    pub claims: BTreeMap<String, Value>,
}

impl AdditionalClaims for GroupClaims {}

/// The most group entries honoured from one claim; anything larger is treated
/// as empty with a sanitized warning.
const MAX_GROUP_ENTRIES: usize = 2048;

/// Group name validity: 1-256 UTF-8 bytes, non-blank, no control characters.
/// The same rules as group mapping input (ACC-03).
fn is_valid_group_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 256
        && !name.trim().is_empty()
        && !bytes.iter().any(|byte| *byte < 0x20 || *byte == 0x7f)
}

/// Adds `name` to `groups` when it is a valid group name, deduplicating.
/// Returns false when `name` is invalid, in which case the whole claim is
/// malformed and `extract_groups` yields an empty set with a warning.
fn add_group(groups: &mut BTreeSet<String>, name: &str) -> bool {
    if is_valid_group_name(name) {
        groups.insert(name.to_owned());
        true
    } else {
        false
    }
}

/// Extract verified group names from the ID token's additional claims.
///
/// Returns an empty set for an unset, absent or empty claim. Any malformed
/// claim (a non-array and non-string claim, a non-string or invalid element,
/// or more than [`MAX_GROUP_ENTRIES`] entries) becomes an empty set with a
/// sanitized warning. Entries are deduplicated.
pub fn extract_groups(claims: &GroupClaims, groups_claim: &Option<String>) -> Vec<String> {
    let Some(name) = groups_claim.as_deref() else {
        return Vec::new();
    };
    let Some(value) = claims.claims.get(name) else {
        return Vec::new();
    };
    match value {
        Value::Null => Vec::new(),
        Value::String(s) if s.is_empty() => Vec::new(),
        Value::String(s) => {
            // A bare string claim names a single group.
            let mut groups = BTreeSet::new();
            if add_group(&mut groups, s) {
                groups.into_iter().collect()
            } else {
                tracing::warn!(
                    claim = %name,
                    "oidc groups claim has an invalid group name; treating as empty"
                );
                Vec::new()
            }
        }
        Value::Array(entries) => {
            if entries.is_empty() {
                return Vec::new();
            }
            if entries.len() > MAX_GROUP_ENTRIES {
                tracing::warn!(
                    claim = %name,
                    count = entries.len(),
                    "oidc groups claim has more than {MAX_GROUP_ENTRIES} entries; treating as empty",
                );
                return Vec::new();
            }
            let mut groups = BTreeSet::new();
            for entry in entries {
                let Value::String(s) = entry else {
                    tracing::warn!(
                        claim = %name,
                        "oidc groups claim has a non-string element; treating as empty"
                    );
                    return Vec::new();
                };
                if !add_group(&mut groups, s) {
                    tracing::warn!(
                        claim = %name,
                        "oidc groups claim has an invalid group name; treating as empty"
                    );
                    return Vec::new();
                }
            }
            groups.into_iter().collect()
        }
        _ => {
            tracing::warn!(
                claim = %name,
                "oidc groups claim is not an array or string; treating as empty"
            );
            Vec::new()
        }
    }
}

/// The first locale of a localized claim, or empty string.
pub(crate) fn localized<T>(claim: Option<&LocalizedClaim<T>>) -> &str
where
    T: std::ops::Deref<Target = String>,
{
    claim
        .and_then(|c| c.get(None))
        .map(|s| s.as_str())
        .unwrap_or("")
}

/// A username derived from `subject`: lower-cased, sanitized, made to start
/// with a letter.
pub(crate) fn username_base(subject: &str) -> String {
    let base: String = subject
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let base = base.trim_matches('-');
    if base.is_empty()
        || !base
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_lowercase())
    {
        format!("u{base}")
    } else {
        base.to_owned()
    }
}

/// Truncates `base` so it plus any `-{attempt}` suffix (attempt ≤ 1000) stays
/// within the 32-byte username limit, cutting at a character boundary.
pub(crate) fn truncate_username_base(base: &str) -> String {
    const MAX_USERNAME_BYTES: usize = 32;
    const MAX_ATTEMPT: usize = 1000;
    let max_base = MAX_USERNAME_BYTES.saturating_sub(format!("-{MAX_ATTEMPT}").len());
    if base.len() <= max_base {
        return base.to_owned();
    }
    let mut end = max_base;
    while end > 0 && !base.is_char_boundary(end) {
        end -= 1;
    }
    base[..end].to_owned()
}

/// A username derived from `base` that does not already exist, appending
/// `-1`, `-2`, … as needed, inside the caller's transaction.
pub(crate) async fn unique_username_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    base: &str,
) -> Result<String, Error> {
    use nephos_store::users::valid_username;
    let mut attempt = 0usize;
    loop {
        let candidate = if attempt == 0 {
            base.to_owned()
        } else {
            format!("{base}-{attempt}")
        };
        if valid_username(&candidate)
            && users::find_by_username(&mut **tx, &candidate)
                .await?
                .is_none()
        {
            return Ok(candidate);
        }
        attempt += 1;
        if attempt > 1000 {
            return Err(Error::Internal("could not allocate a username".to_string()));
        }
    }
}

/// Creates a just-in-time user for a first OIDC login (AUTH-03) inside the
/// caller's transaction, named from `given_name`/`family_name` and the
/// subject, with a unique subject-derived username.
pub(crate) async fn create_user_on_first_login(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    given_name: &str,
    family_name: &str,
    subject: &str,
    email: Option<&str>,
) -> Result<Uuid, Error> {
    use nephos_store::users::NewUser;

    let given_name = given_name.trim();
    let family_name = family_name.trim();
    let first_name = if !given_name.is_empty() {
        given_name.to_owned()
    } else {
        "OIDC User".to_owned()
    };
    let last_name = if !family_name.is_empty() {
        family_name.to_owned()
    } else {
        subject.to_owned()
    };
    let base = truncate_username_base(&username_base(subject));
    let username = unique_username_in_tx(tx, &base).await?;
    let email = email.map(str::to_owned);

    let user = users::create_in_tx(
        tx,
        None,
        &NewUser {
            username,
            first_name,
            last_name,
            email,
            is_admin: false,
            password_hash: None, // OIDC-only account: no local password
            must_change: false,
        },
    )
    .await?;
    Ok(user.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims(map: BTreeMap<String, Value>) -> GroupClaims {
        GroupClaims { claims: map }
    }

    #[test]
    fn unset_or_absent_groups_claim_is_empty() {
        assert!(extract_groups(&claims(BTreeMap::new()), &Some("groups".to_owned())).is_empty());
        assert!(extract_groups(&claims(BTreeMap::new()), &None).is_empty());
        let mut map = BTreeMap::new();
        map.insert("groups".to_owned(), Value::Null);
        assert!(extract_groups(&claims(map), &Some("groups".to_owned())).is_empty());
    }

    #[test]
    fn empty_claim_is_empty() {
        let mut map = BTreeMap::new();
        map.insert("groups".to_owned(), Value::Array(vec![]));
        assert!(extract_groups(&claims(map), &Some("groups".to_owned())).is_empty());
        let mut map = BTreeMap::new();
        map.insert("groups".to_owned(), Value::String("".to_owned()));
        assert!(extract_groups(&claims(map), &Some("groups".to_owned())).is_empty());
    }

    #[test]
    fn string_and_array_claims_are_deduplicated() {
        let mut map = BTreeMap::new();
        map.insert("groups".to_owned(), Value::String("Admins".to_owned()));
        assert_eq!(
            extract_groups(&claims(map), &Some("groups".to_owned())),
            vec!["Admins".to_owned()]
        );

        let mut map = BTreeMap::new();
        map.insert(
            "groups".to_owned(),
            Value::Array(vec![
                Value::String("Admins".to_owned()),
                Value::String("admins".to_owned()), // case differs: distinct
                Value::String("Admins".to_owned()), // duplicate: dropped
            ]),
        );
        let mut got = extract_groups(&claims(map), &Some("groups".to_owned()));
        got.sort_unstable();
        assert_eq!(got, vec!["Admins".to_owned(), "admins".to_owned()]);
    }

    #[test]
    fn malformed_claims_become_empty_with_a_warning() {
        let mut map = BTreeMap::new();
        map.insert("groups".to_owned(), Value::Number(5.into()));
        assert!(extract_groups(&claims(map), &Some("groups".to_owned())).is_empty());

        let mut map = BTreeMap::new();
        map.insert(
            "groups".to_owned(),
            Value::Array(vec![Value::String("Admins".to_owned()), Value::Bool(true)]),
        );
        assert!(extract_groups(&claims(map), &Some("groups".to_owned())).is_empty());

        let mut map = BTreeMap::new();
        map.insert(
            "groups".to_owned(),
            Value::Array(
                (0..MAX_GROUP_ENTRIES + 1)
                    .map(|_| Value::String("g".to_owned()))
                    .collect(),
            ),
        );
        assert!(extract_groups(&claims(map), &Some("groups".to_owned())).is_empty());
    }

    #[test]
    fn invalid_group_names_become_empty_with_a_warning() {
        for bad in ["", "   ", "a\u{0001}b", &"a".repeat(257)] {
            let mut map = BTreeMap::new();
            map.insert(
                "groups".to_owned(),
                Value::Array(vec![
                    Value::String("Admins".to_owned()),
                    Value::String(bad.to_owned()),
                ]),
            );
            assert!(
                extract_groups(&claims(map), &Some("groups".to_owned())).is_empty(),
                "{bad:?} should invalidate the whole claim"
            );
        }
    }

    #[test]
    fn group_name_boundary_is_256_bytes() {
        let mut map = BTreeMap::new();
        map.insert(
            "groups".to_owned(),
            Value::Array(vec![Value::String("a".repeat(256))]),
        );
        assert_eq!(
            extract_groups(&claims(map), &Some("groups".to_owned())),
            vec!["a".repeat(256)]
        );
        let mut map = BTreeMap::new();
        map.insert(
            "groups".to_owned(),
            Value::Array(vec![Value::String("â".repeat(128))]), // 128 * 2 = 256 bytes
        );
        assert_eq!(
            extract_groups(&claims(map), &Some("groups".to_owned())),
            vec!["â".repeat(128)]
        );
    }
}
