//! Local TOTP enrolment, replay checks and recovery-code primitives.

use rand::{TryRng as _, rngs::SysRng};
use sha2::{Digest as _, Sha256};
use totp_rs::{Algorithm, Builder, Secret};
use zeroize::Zeroizing;

const ISSUER: &str = "Nephos";
const SEED_BYTES: usize = 20;
const DIGITS: u8 = 6;
const PERIOD: u64 = 30;
const RECOVERY_CODE_COUNT: usize = 10;

#[derive(Debug, thiserror::Error)]
pub(crate) enum FactorError {
    #[error("could not generate factor credentials")]
    Randomness,
    #[error("could not create the TOTP enrolment URI")]
    EnrolmentUri,
}

/// Generates a fresh 160-bit seed from the operating system RNG.
pub(crate) fn new_seed() -> Result<Zeroizing<[u8; SEED_BYTES]>, FactorError> {
    let mut seed = Zeroizing::new([0; SEED_BYTES]);
    SysRng
        .try_fill_bytes(seed.as_mut())
        .map_err(|_| FactorError::Randomness)?;
    Ok(seed)
}

fn builder(seed: [u8; SEED_BYTES]) -> Builder {
    Builder::new()
        .with_secret(Secret::new_stack(seed))
        .with_algorithm(Algorithm::SHA1)
        .with_digits(DIGITS)
        .with_step_duration(PERIOD)
}

/// Builds the enrolment URI using the caller's canonical username.
pub(crate) fn otpauth_uri(
    seed: &[u8; SEED_BYTES],
    canonical_username: &str,
) -> Result<Zeroizing<String>, FactorError> {
    let mut uri = Zeroizing::new(
        builder(*seed)
            .with_issuer(Some(ISSUER))
            .with_account_name(canonical_username)
            .build()
            .and_then(|totp| totp.to_url())
            .map_err(|_| FactorError::EnrolmentUri)?,
    );
    // totp-rs percent-encodes the label and omits these default parameters.
    uri.push_str(&format!("&algorithm=SHA1&digits={DIGITS}&period={PERIOD}"));
    Ok(uri)
}

/// Returns the latest matching step within one step of the supplied UTC Unix time.
/// Pass `None` for enrolment confirmation. Persist the returned step in the
/// transaction that accepts the factor and pass that step on subsequent checks.
pub(crate) fn matching_step(
    seed: &[u8],
    code: &str,
    unix_seconds: i64,
    last_used_step: Option<i64>,
) -> Option<i64> {
    if code.len() != usize::from(DIGITS) || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let current = u64::try_from(unix_seconds).ok()? / PERIOD;
    let totp = builder(seed.try_into().ok()?).with_skew(0).build().ok()?;
    let matched = (current.saturating_sub(1)..=current + 1)
        .rev()
        .find_map(|step| totp.check(code, step * PERIOD))?;
    let matched = i64::try_from(matched).ok()?;
    (last_used_step.is_none_or(|last| matched > last)).then_some(matched)
}

/// Generates ten independent 128-bit recovery codes for one-time display.
pub(crate) fn new_recovery_codes() -> Result<Vec<Zeroizing<String>>, FactorError> {
    (0..RECOVERY_CODE_COUNT)
        .map(|_| {
            let mut bytes = Zeroizing::new([[0; 4]; 4]);
            SysRng
                .try_fill_bytes(bytes.as_flattened_mut())
                .map_err(|_| FactorError::Randomness)?;
            let [a, b, c, d] = bytes.map(u32::from_be_bytes);
            Ok(Zeroizing::new(format!("{a:08X}-{b:08X}-{c:08X}-{d:08X}")))
        })
        .collect()
}

/// Hashes the raw 16 bytes from either supported recovery-code spelling.
pub(crate) fn recovery_digest(code: &str) -> Option<Zeroizing<[u8; 32]>> {
    let code = code.trim();
    let value = match code.len() {
        32 => parse_hex(code)?,
        35 => code.split('-').try_fold(0, |value, group| {
            if group.len() != 8 {
                return None;
            }
            Some((value << 32) | parse_hex(group)?)
        })?,
        _ => return None,
    };
    Some(Zeroizing::new(Sha256::digest(value.to_be_bytes()).into()))
}

fn parse_hex(group: &str) -> Option<u128> {
    if !group.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u128::from_str_radix(group, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const RFC_SEED: &[u8; SEED_BYTES] = b"12345678901234567890";

    #[test]
    fn totp_window_and_replay() {
        let confirm_step = matching_step(RFC_SEED, "287082", 59, None);
        assert_eq!(confirm_step, Some(1)); // RFC 6238: 94287082 modulo 10^6.
        assert_eq!(
            matching_step(RFC_SEED, "081804", 1_111_111_109, None),
            Some(37_037_036)
        );
        assert_eq!(matching_step(RFC_SEED, "81804", 1_111_111_109, None), None);
        assert_eq!(matching_step(RFC_SEED, "２870", 59, None), None);

        assert_eq!(matching_step(RFC_SEED, "287082", 29, None), Some(1));
        assert_eq!(matching_step(RFC_SEED, "287082", 60, None), Some(1));
        assert_eq!(matching_step(RFC_SEED, "359152", 29, None), None);
        assert_eq!(matching_step(RFC_SEED, "287082", 90, None), None);
        assert_eq!(matching_step(RFC_SEED, "755224", 0, None), Some(0));
        assert_eq!(matching_step(RFC_SEED, "755224", -1, None), None);
        assert_eq!(matching_step(&RFC_SEED[..19], "287082", 59, None), None);

        assert_eq!(matching_step(RFC_SEED, "287082", 60, confirm_step), None);
        assert_eq!(matching_step(RFC_SEED, "755224", 59, confirm_step), None);
        assert_eq!(matching_step(RFC_SEED, "359152", 59, confirm_step), Some(2));

        // For this seed, 468457 occurs in both steps 153567 and 153569.
        let between = 153_568 * 30;
        assert_eq!(
            matching_step(RFC_SEED, "468457", between, None),
            Some(153_569)
        );
        assert_eq!(
            matching_step(RFC_SEED, "468457", between, Some(153_567)),
            Some(153_569)
        );
        assert_eq!(
            matching_step(RFC_SEED, "468457", between, Some(153_569)),
            None
        );
    }

    #[test]
    fn recovery_code_format_and_digest() {
        let codes = new_recovery_codes().unwrap();
        assert_eq!(codes.len(), 10);
        assert_eq!(
            codes
                .iter()
                .map(|code| code.as_str())
                .collect::<HashSet<_>>()
                .len(),
            10
        );
        for code in &codes {
            let groups: Vec<_> = code.split('-').collect();
            assert_eq!(groups.len(), 4);
            assert!(groups.iter().all(|group| {
                group.len() == 8
                    && group
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'A'..=b'F').contains(&byte))
            }));
            assert!(recovery_digest(code).is_some());
            assert!(!format!("{code:?}").contains(code.as_str()));
        }

        let expected: [u8; 32] = Sha256::digest([
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ])
        .into();
        for valid in [
            "00112233-44556677-8899AABB-CCDDEEFF",
            "  00112233-44556677-8899aAbB-cCdDeEfF\n",
            "00112233445566778899aabbccddeeff",
        ] {
            assert_eq!(*recovery_digest(valid).unwrap(), expected);
        }
        for invalid in [
            "0011223-344556677-8899AABB-CCDDEEFF",
            "00112233 44556677-8899AABB-CCDDEEFF",
            "00112233445566778899AABBCCDDEEF",
            "00112233445566778899AABBCCDDEEFF0",
            "00112233445566778899AABBCCDDEEé",
            "+0112233445566778899AABBCCDDEEFF",
        ] {
            assert!(recovery_digest(invalid).is_none());
        }
    }

    #[test]
    fn otpauth_uri_matches_contract() {
        let uri = otpauth_uri(RFC_SEED, "ana+ops /é?%#@").unwrap();
        assert_eq!(
            uri.as_str(),
            concat!(
                "otpauth://totp/Nephos:ana%2Bops%20%2F%C3%A9%3F%25%23%40",
                "?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=Nephos&algorithm=SHA1&digits=6&period=30"
            )
        );
        assert!(!format!("{uri:?}").contains("secret="));
        assert_ne!(new_seed().unwrap(), new_seed().unwrap());
    }
}
