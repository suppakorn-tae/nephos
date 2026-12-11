//! TOTP enrolment and validation primitives for local accounts (AUTH-05,
//! NFR-02).
//!
//! This module is deliberately transport-free: it generates and verifies
//! factor material so the HTTP handlers that land later only have to store
//! what they are told to store. Everything here is a pure function (or uses
//! the OS CSPRNG where randomness is required) and needs no database.
//!
//! # What is generated
//!
//! - [`new_seed`] makes the 20-byte (160-bit) OS-random seed for a local
//!   TOTP factor. [`otpauth_uri`] turns seed + username into the
//!   `otpauth://` URI a phone app scans; the label is the percent-encoded
//!   canonical username and the secret is unpadded Base32 (RFC 4648), with
//!   issuer `Nephos` and the fixed parameters SHA1 / 6 digits / 30 s steps.
//! - [`new_recovery_codes`] makes ten independent 128-bit OS-random recovery
//!   codes, displayed as four groups of eight uppercase hex digits separated
//!   by single spaces. Only their SHA-256 digests ([`recovery_digest`]) are
//!   ever stored (NFR-02): the display strings are shown once.
//!
//! # Validation and replay protection
//!
//! [`matching_step`] implements RFC 6238 HMAC-SHA1 verification over the
//! steps `now/30 − 1`, `now/30` and `now/30 + 1`. When more than one
//! candidate step matches, the **latest** matching step wins; a match is
//! only accepted when that step is strictly greater than the step saved for
//! the account, which makes each code usable once (RFC 6238 §5.2). The
//! function returns the accepted step and does **not** persist anything:
//! the caller must save the returned step in the same transaction that
//! records the successful sign-in, otherwise replay protection is void.
//!
//! # Secret hygiene
//!
//! None of the types or return values in this module carry a `Debug` impl
//! that prints key material: seeds and codes only ever travel as plain
//! bytes/strings that the caller must treat as secret (encrypt at rest per
//! NFR-02, never log, never include in audit payloads). The underlying
//! [`totp_rs::Totp`] value is built and dropped inside [`matching_step`]
//! and never escapes; [`totp_rs::Secret`]'s own `Debug` is redacted.

use sha2::{Digest as _, Sha256};
use totp_rs::{Builder, Secret, Totp};

/// The issuer name embedded in every Nephos otpauth URI.
pub const ISSUER: &str = "Nephos";

/// How many recovery codes one enrolment generates.
pub const RECOVERY_CODE_COUNT: usize = 10;

/// Bytes in one recovery code (128 bits, as the issue specifies).
const RECOVERY_CODE_BYTES: usize = 16;

/// Hex digits per display group (four groups of eight = 32 hex digits).
const RECOVERY_GROUP_DIGITS: usize = 8;

/// A fresh TOTP seed: 20 bytes (160 bits) from the OS CSPRNG, per RFC 4226
/// §4 and RFC 6238 §3.
///
/// The caller stores this encrypted (NFR-02) and never logs it.
pub fn new_seed() -> [u8; 20] {
    let mut seed = [0u8; 20];
    rand::fill(&mut seed[..]);
    seed
}

/// The `otpauth://` URI a phone app scans to enrol `username` with `seed`.
///
/// The label is the percent-encoded canonical username (AUTH-07 keeps
/// usernames canonical; this function only encodes, it does not normalise),
/// the secret is unpadded RFC 4648 Base32, and the parameters are fixed to
/// the contract: issuer `Nephos`, SHA1, 6 digits, 30 s period.
///
/// The URI contains the seed in clear text: show it once, over TLS, and
/// never log it.
pub fn otpauth_uri(username: &str, seed: &[u8; 20]) -> String {
    let secret = Secret::from(*seed);
    format!(
        "otpauth://totp/{ISSUER}:{}?secret={}&issuer={ISSUER}&algorithm=SHA1&digits=6&period=30",
        percent_encode(username),
        secret.to_base32()
    )
}

/// The step number [`matching_step`] accepted, selected among the steps
/// whose code matches.
///
/// Verifies `code` against the TOTP factor derived from `seed` (RFC 6238
/// HMAC-SHA1, six ASCII digits, UTC seconds / 30) over the candidate steps
/// `now / 30 − 1`, `now / 30` and `now / 30 + 1`, where `now` is the current
/// Unix time in seconds supplied by the caller (kept a parameter so the
/// function stays deterministic and testable).
///
/// When several candidates match, the **latest** one is chosen. The result
/// is `Some(step)` only when that latest step is strictly greater than
/// `saved_step` — the step last accepted for this account — so every code
/// can be used once (RFC 6238 §5.2). The caller persists the returned step
/// in the same transaction as the successful sign-in; this function writes
/// nothing itself.
pub fn matching_step(seed: &[u8; 20], code: &str, now: u64, saved_step: u64) -> Option<u64> {
    let totp = totp_from_seed(seed);
    let step_secs = totp.step();
    let origin = now / step_secs;
    let candidates = [origin.checked_sub(1), Some(origin), origin.checked_add(1)]
        .into_iter()
        .flatten();
    let latest = latest_matching(candidates, |step| {
        // `generate` renders exactly six ASCII digits, so string equality
        // with the caller's code also rejects anything mis-shaped.
        totp.generate(step * step_secs).to_string() == code
    })?;
    (latest > saved_step).then_some(latest)
}

/// Ten independent recovery codes for one enrolment, in display form: four
/// groups of eight uppercase hex digits, separated by single spaces.
///
/// Each code is 128 bits from the OS CSPRNG. Show the strings once; store
/// only [`recovery_digest`] of each (NFR-02).
pub fn new_recovery_codes() -> Vec<String> {
    (0..RECOVERY_CODE_COUNT)
        .map(|_| {
            let mut bytes = [0u8; RECOVERY_CODE_BYTES];
            rand::fill(&mut bytes[..]);
            format_recovery_code(&bytes)
        })
        .collect()
}

/// The SHA-256 of the 16 bytes a recovery code decodes to — the only form
/// worth storing (NFR-02).
///
/// Accepts the display form (four groups of eight hex digits, single
/// spaces) and the bare 32-hex-digit form, case-insensitively, with outer
/// whitespace trimmed. Anything else — wrong grouping, wrong length,
/// non-ASCII hex — is `None`.
pub fn recovery_digest(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim();
    let compact = if trimmed.contains(' ') {
        let groups: Vec<&str> = trimmed.split(' ').collect();
        let [a, b, c, d] = groups.as_slice() else {
            return None;
        };
        if ![a, b, c, d]
            .iter()
            .all(|g| g.len() == RECOVERY_GROUP_DIGITS)
        {
            return None;
        }
        format!("{a}{b}{c}{d}")
    } else {
        trimmed.to_owned()
    };
    let bytes = decode_hex16(&compact)?;
    Some(Sha256::digest(bytes).to_vec())
}

/// Builds the [`Totp`] for a seed. The builder defaults are exactly the
/// Nephos contract (SHA1, 6 digits, 30 s steps) and the seed is always a
/// fresh 20-byte value, so the RFC checks in [`Builder::build`] cannot fail
/// here; `build_noncompliant` avoids a `Result` that no caller could act
/// on. The value never leaves [`matching_step`].
fn totp_from_seed(seed: &[u8; 20]) -> Totp {
    Builder::new()
        .with_secret(Secret::from(*seed))
        .build_noncompliant()
}

/// Picks the greatest candidate for which `is_match` holds; the selection
/// rule behind "the latest matching step wins" in [`matching_step`], kept
/// separate so tests can exercise it with crafted values.
fn latest_matching(
    candidates: impl IntoIterator<Item = u64>,
    is_match: impl Fn(u64) -> bool,
) -> Option<u64> {
    candidates.into_iter().filter(|&step| is_match(step)).max()
}

/// One recovery code in display form: four groups of eight uppercase hex
/// digits, single spaces between groups.
fn format_recovery_code(bytes: &[u8; RECOVERY_CODE_BYTES]) -> String {
    let hex: String = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
    hex.chars()
        .collect::<Vec<_>>()
        .chunks(RECOVERY_GROUP_DIGITS)
        .map(|group| group.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Decodes 32 ASCII hex digits (either case) into 16 bytes.
fn decode_hex16(hex: &str) -> Option<[u8; 16]> {
    let digits = hex.as_bytes();
    if digits.len() != RECOVERY_CODE_BYTES * 2 {
        return None;
    }
    let mut bytes = [0u8; RECOVERY_CODE_BYTES];
    for (index, pair) in digits.chunks(2).enumerate() {
        bytes[index] = hex_value(pair[0])? << 4 | hex_value(pair[1])?;
    }
    Some(bytes)
}

/// One ASCII hex digit, either case; everything else (including non-ASCII
/// look-alikes) is rejected.
fn hex_value(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

/// Percent-encodes everything outside the RFC 3986 unreserved set
/// (`A–Z a–z 0–9 - . _ ~`), uppercase `%XX` triplets. Used for the otpauth
/// label so usernames with spaces or specials survive the URI.
fn percent_encode(input: &str) -> String {
    let mut encoded = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char);
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
    }
    encoded
}

#[cfg(test)]
mod tests;
