//! VM login: SSH key resolution and canonical form, password hashing.

use super::*;

/// The longest key text accepted (a 16384-bit RSA key is about 3 KiB).
pub(super) const MAX_KEY_LEN: usize = 8192;
/// The longest comment kept on a key line.
pub(super) const MAX_COMMENT_LEN: usize = 100;

/// The canonical one-line form and SHA-256 fingerprint of a public key.
///
/// The line is built only from the parsed key: `algorithm base64`, plus the
/// comment when it is short and free of control characters. Raw text (a
/// newline in a comment, trailing data) never reaches `vm_ssh_keys` or
/// Proxmox, so one key cannot smuggle in a second `authorized_keys` line.
pub(super) fn canonical_key(text: &str) -> Result<(String, String), SpecError> {
    let bad = || {
        invalid(
            "a key is not a valid OpenSSH public key",
            "use the whole line of a .pub file",
        )
    };
    if text.len() > MAX_KEY_LEN {
        return Err(bad());
    }
    let mut key = ssh_key::PublicKey::from_openssh(text.trim()).map_err(|_| bad())?;
    let comment = key.comment().to_string();
    if comment.chars().any(char::is_control) || comment.chars().count() > MAX_COMMENT_LEN {
        key.set_comment("");
    }
    let fingerprint = ssh_key::Fingerprint::new(ssh_key::HashAlg::Sha256, key.key_data());
    let line = key.to_openssh().map_err(|_| bad())?;
    if line.chars().any(char::is_control) {
        return Err(bad());
    }
    Ok((line, fingerprint.to_string()))
}

/// Shape checks of the login fields on a create (no database).
pub(super) fn check_login(map: &Map<String, Value>) -> Result<(), SpecError> {
    uuid_list(map, "ssh_key_ids")?;
    uuid_list(map, "member_key_user_ids")?;
    for key in string_list(map, "ssh_public_keys")? {
        canonical_key(key)?;
    }
    if password_of(map)?.is_some() && map.get("password_login") != Some(&Value::Bool(true)) {
        return Err(invalid(
            "a password needs `password_login` to be true",
            "turn password login on, or remove the password",
        ));
    }
    Ok(())
}

/// A key to place in the VM, as a `vm_ssh_keys` row.
pub(super) struct KeyRow {
    pub(super) fingerprint: String,
    pub(super) public_key: String,
    pub(super) source: &'static str,
    pub(super) ssh_key_id: Option<Uuid>,
    pub(super) for_user_id: Option<Uuid>,
}

/// Resolves the three key sources into rows, one per fingerprint (first wins).
pub(super) async fn resolve_keys(
    pool: &PgPool,
    member: &ProjectMember,
    map: &Map<String, Value>,
) -> Result<Vec<KeyRow>, SpecError> {
    let mut rows: Vec<KeyRow> = Vec::new();
    let saved = uuid_list(map, "ssh_key_ids")?;
    if !saved.is_empty() {
        let found: Vec<(Uuid, String)> = sqlx::query_as(
            "select id, public_key from ssh_keys \
             where id = any($1) and user_id = $2 order by created_at, id",
        )
        .bind(&saved)
        .bind(member.caller.id())
        .fetch_all(pool)
        .await?;
        let distinct: std::collections::HashSet<_> = saved.iter().collect();
        if found.len() != distinct.len() {
            return Err(invalid(
                "a saved key is not on your profile",
                "pick keys from your own profile",
            ));
        }
        for (id, text) in found {
            let (public_key, fingerprint) = canonical_key(&text)?;
            rows.push(KeyRow {
                fingerprint,
                public_key,
                source: "saved",
                ssh_key_id: Some(id),
                for_user_id: None,
            });
        }
    }
    let users = uuid_list(map, "member_key_user_ids")?;
    if !users.is_empty() {
        // Eligible key owners are the project's effective members: manual
        // `project_members` plus OIDC project grants (issue #574). The view
        // holds each (project, user) once with the highest role, so an OIDC
        // member counts and a user listed twice still counts once.
        let members: i64 = sqlx::query_scalar(
            "select count(*) from project_effective_members where project_id = $1 and user_id = any($2)",
        )
        .bind(member.project_id)
        .bind(&users)
        .fetch_one(pool)
        .await?;
        let distinct: std::collections::HashSet<_> = users.iter().collect();
        if usize::try_from(members).ok() != Some(distinct.len()) {
            return Err(invalid(
                "a user whose keys you asked for is not a member of this project",
                "pick project members",
            ));
        }
        let found: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
            "select id, user_id, public_key from ssh_keys \
             where user_id = any($1) order by created_at, id",
        )
        .bind(&users)
        .fetch_all(pool)
        .await?;
        for (id, user_id, text) in found {
            // A member's stored key that no longer parses is skipped, not trusted.
            let Ok((public_key, fingerprint)) = canonical_key(&text) else {
                continue;
            };
            rows.push(KeyRow {
                fingerprint,
                public_key,
                source: "member",
                ssh_key_id: Some(id),
                for_user_id: Some(user_id),
            });
        }
    }
    for text in string_list(map, "ssh_public_keys")? {
        let (public_key, fingerprint) = canonical_key(text)?;
        rows.push(KeyRow {
            fingerprint,
            public_key,
            source: "uploaded",
            ssh_key_id: None,
            for_user_id: None,
        });
    }
    let mut seen = std::collections::HashSet::new();
    rows.retain(|r| seen.insert(r.fingerprint.clone()));
    Ok(rows)
}

/// SHA-crypt rounds: well above the library default of 5000.
pub(super) const HASH_ROUNDS: u32 = 100_000;

/// The salted SHA-512 crypt hash of `password` (`$6$rounds=...`), computed off
/// the async threads; the plaintext is wiped when the work is done.
pub(super) async fn hash_password(
    password: zeroize::Zeroizing<String>,
) -> Result<String, SpecError> {
    let failed = || invalid("the password could not be hashed", "try again");
    let params = sha_crypt::Params::new(HASH_ROUNDS).map_err(|_| failed())?;
    let hasher = ShaCrypt::new(sha_crypt::Algorithm::Sha512Crypt, params);
    tokio::task::spawn_blocking(move || {
        hasher
            .hash_password(password.as_bytes())
            .map(|h| h.to_string())
    })
    .await
    .map_err(|_| failed())?
    .map_err(|_| failed())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDvqaOcw1cS5tOLE9yq0NsfKcJkuiOQuqKcB1IidWonF";

    #[test]
    fn canonical_key_keeps_a_clean_comment() {
        let (line, fp) = canonical_key(&format!("{KEY} laptop@nephos\n")).expect("key");
        assert_eq!(line, format!("{KEY} laptop@nephos"));
        assert!(fp.starts_with("SHA256:"));
    }

    #[test]
    fn canonical_key_never_emits_a_second_line() {
        for text in [
            format!("{KEY} a\nssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAAAgQC evil"),
            format!("{KEY} a\r\nb"),
            format!("{KEY} a\u{7}b"),
        ] {
            if let Ok((line, _)) = canonical_key(&text) {
                assert!(!line.chars().any(char::is_control), "{line:?}");
                assert!(!line.contains("evil"), "{line:?}");
            }
        }
    }

    #[test]
    fn canonical_key_refuses_junk_and_huge_input() {
        assert!(canonical_key("not a key").is_err());
        assert!(canonical_key(&format!("{KEY} {}", "x".repeat(MAX_KEY_LEN))).is_err());
    }
}
