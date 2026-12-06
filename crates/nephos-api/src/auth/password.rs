//! Password hashing, policy and one-time generated passwords (AUTH-01).
//!
//! Every local password is stored as an argon2id PHC string
//! (`$argon2id$v=19$m=19456,t=2,p=1$…`, the crate's defaults) through the
//! `argon2` crate. That crate parses the parameters from the stored string on
//! verification, so hashes written by an older build keep working, and its
//! comparison of the computed hash is constant-time.
//!
//! # No plaintext, no leak
//!
//! A password is handed to [`hash`] as bytes and never stored, logged or
//! returned. [`GeneratedPassword`] is the one type that carries a plaintext
//! password (the bootstrap admin's, or an admin reset); it has a redacting
//! `Debug` and zeroizes on drop.
//!
//! # Policy
//!
//! A person choosing a password must use [`MIN_PASSWORD_LENGTH`] to
//! [`MAX_PASSWORD_LENGTH`] characters. The lower bound is a deliberate
//! engineering choice for a private home-lab panel; the upper bound keeps one
//! request from costing unbounded hashing time. Generated passwords are
//! always longer than the minimum.

use std::fmt;
use std::sync::OnceLock;

use argon2::Argon2;
use argon2::password_hash::{PasswordHasher as _, PasswordVerifier as _, phc::PasswordHash};
use zeroize::Zeroizing;

use super::error::Error;

/// The shortest password a person may choose.
pub const MIN_PASSWORD_LENGTH: usize = 12;

/// The longest password accepted, to bound the hashing work per request.
pub const MAX_PASSWORD_LENGTH: usize = 1024;

/// A generated password is this long; well above the minimum.
const GENERATED_LENGTH: usize = 24;

/// The characters a generated password is made from: letters and digits
/// without the pairs people confuse (I/l, O/0).
const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";

/// The password a failed sign-in is checked against, so "no such user" costs
/// the same as "wrong password" (see [`verify_dummy`]).
const DUMMY_PASSWORD: &str = "nephos-dummy-password-never-used";

/// Hashes a password for storage: an argon2id PHC string.
pub fn hash(password: &str) -> Result<String, Error> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|error| Error::Internal(format!("hash a password: {error}")))
}

/// Whether `password` matches the stored PHC string.
///
/// A stored value that cannot be parsed is a non-match, not a server error:
/// the account then simply cannot sign in with a password.
pub fn verify(stored_hash: &str, password: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(stored_hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// Spends the same argon2 work as [`verify`] without checking anything.
///
/// Sign-in calls this when the username is unknown or has no local password,
/// so a stranger cannot tell an existing username from a missing one by the
/// response time.
pub fn verify_dummy(password: &str) {
    static DUMMY_HASH: OnceLock<String> = OnceLock::new();
    let dummy = DUMMY_HASH.get_or_init(|| hash(DUMMY_PASSWORD).unwrap_or_default());
    let _ = verify(dummy, password);
}

/// Accepts a password a person chose (a new password, not a sign-in).
pub fn validate(password: &str) -> Result<(), Error> {
    let length = password.chars().count();
    if (MIN_PASSWORD_LENGTH..=MAX_PASSWORD_LENGTH).contains(&length) {
        Ok(())
    } else {
        Err(Error::WeakPassword {
            min: MIN_PASSWORD_LENGTH,
            max: MAX_PASSWORD_LENGTH,
        })
    }
}

/// A freshly generated password, shown once and then forgotten.
///
/// The bytes are zeroized when the value is dropped, and `Debug` is redacted:
/// `format!("{:?}", password)` prints `GeneratedPassword(<redacted>)`. There
/// is deliberately no `Display`, so it cannot be formatted into a log line by
/// accident.
pub struct GeneratedPassword(Zeroizing<String>);

impl GeneratedPassword {
    /// The plaintext password, for the response that shows it once.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for GeneratedPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GeneratedPassword(<redacted>)")
    }
}

/// Generates a random password from [`ALPHABET`] with the OS random source.
///
/// Each character is drawn with `rand`'s unbiased range sampling, so no
/// character is more likely than another: a 24-character password from 58
/// symbols carries about 141 bits of entropy.
pub fn generate() -> GeneratedPassword {
    let mut password = String::with_capacity(GENERATED_LENGTH);
    for _ in 0..GENERATED_LENGTH {
        let index = rand::random_range(0..ALPHABET.len());
        password.push(ALPHABET[index] as char);
    }
    GeneratedPassword(Zeroizing::new(password))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hash_is_argon2id_and_verifies_only_its_own_password() {
        let hash = hash("correct horse battery staple").expect("hash");
        assert!(hash.starts_with("$argon2id$"), "{hash}");
        assert!(verify(&hash, "correct horse battery staple"));
        assert!(!verify(&hash, "Corrrect horse battery staple"));
        assert!(!verify(&hash, ""));
    }

    #[test]
    fn two_hashes_of_one_password_differ() {
        let first = hash("correct horse battery staple").expect("hash");
        let second = hash("correct horse battery staple").expect("hash");
        assert_ne!(first, second, "each hash carries a fresh salt");
        assert!(verify(&first, "correct horse battery staple"));
        assert!(verify(&second, "correct horse battery staple"));
    }

    #[test]
    fn junk_in_the_stored_value_is_a_non_match_not_a_panic() {
        for stored in ["", "plaintext", "$argon2id$", "$argon2id$v=19$m=x"] {
            assert!(!verify(stored, "anything"), "{stored:?}");
        }
    }

    #[test]
    fn the_policy_has_a_floor_and_a_ceiling() {
        assert!(validate(&"a".repeat(MIN_PASSWORD_LENGTH)).is_ok());
        assert!(matches!(
            validate(&"a".repeat(MIN_PASSWORD_LENGTH - 1)),
            Err(Error::WeakPassword { .. })
        ));
        assert!(matches!(
            validate(&"a".repeat(MAX_PASSWORD_LENGTH + 1)),
            Err(Error::WeakPassword { .. })
        ));
        assert!(validate("é".repeat(MIN_PASSWORD_LENGTH).as_str()).is_ok());
    }

    #[test]
    fn a_generated_password_is_long_strong_and_redacted() {
        let password = generate();
        let plaintext = password.expose();
        assert_eq!(plaintext.chars().count(), GENERATED_LENGTH);
        assert!(validate(plaintext).is_ok());
        assert!(
            plaintext.chars().all(|c| ALPHABET.contains(&(c as u8))),
            "{plaintext}"
        );
        let debug = format!("{password:?}");
        assert!(!debug.contains(plaintext), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
        assert_ne!(generate().expose(), plaintext, "a fresh password each time");
    }

    #[test]
    fn the_dummy_check_costs_a_verification_and_matches_nothing() {
        // Nothing to assert about timing without a flaky benchmark; the point
        // is that it runs, does not panic and never reports a match.
        verify_dummy("whatever");
        verify_dummy("");
    }
}
