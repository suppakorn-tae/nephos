//! Tests for the TOTP and recovery-code primitives: RFC 6238 windows, the
//! saved-step replay rule, recovery-code parsing/digesting and the otpauth
//! URI contract. Deterministic — no database, no wall-clock reads.

use super::*;
use totp_rs::Totp;

/// The RFC 6238 appendix B SHA-1 seed: the ASCII string
/// `12345678901234567890`.
fn rfc_seed() -> [u8; 20] {
    let mut seed = [0u8; 20];
    seed.copy_from_slice(b"12345678901234567890");
    seed
}

/// A fixed, obviously-not-random seed for the window tests.
fn fixed_seed() -> [u8; 20] {
    [0x5Au8; 20]
}

/// The six-digit code `totp` produces for the whole of `step`.
fn code_at(seed: &[u8; 20], step: u64) -> String {
    totp_from_seed(seed).generate(step * 30).to_string()
}

#[test]
fn totp_window_and_replay() {
    // RFC 6238 appendix B, SHA-1 vector with seed "12345678901234567890"
    // (ASCII): T = 59 s (step 1) yields the 8-digit code 94287082. Truncating
    // to six digits — which is exactly `value mod 10^6`, i.e. the tail of the
    // 8-digit rendering — gives 287082. Our implementation must agree.
    let seed = rfc_seed();
    assert_eq!(code_at(&seed, 1), "287082", "RFC 6238 SHA-1 vector");
    assert_eq!(
        matching_step(&seed, "287082", 59, 0),
        Some(1),
        "the RFC vector is accepted inside its own step"
    );

    // Leading zeroes: six ASCII digits are zero-padded. Scan a fixed seed
    // for a step whose code starts with '0' (about one step in ten; the
    // scan is deterministic) and check the padded code round-trips.
    let leading_seed = [0x42u8; 20];
    let leading_step = (0..1_000u64)
        .find(|&step| code_at(&leading_seed, step).starts_with('0'))
        .expect("a leading-zero step exists within 1000 steps");
    let leading_code = code_at(&leading_seed, leading_step);
    assert!(leading_code.starts_with('0'));
    assert_eq!(leading_code.len(), 6);
    assert_eq!(
        matching_step(&leading_seed, &leading_code, leading_step * 30, 0),
        Some(leading_step)
    );

    // Window acceptance: a code from step S is accepted while `now` sits in
    // step S+1 (−1 drift) or step S−1 (+1 drift), and rejected from S±2.
    let seed = fixed_seed();
    let step = 1_234_567u64;
    let code = code_at(&seed, step);
    assert_eq!(matching_step(&seed, &code, step * 30, 0), Some(step));
    assert_eq!(
        matching_step(&seed, &code, (step + 1) * 30 + 5, 0),
        Some(step),
        "previous step accepted (−1)"
    );
    assert_eq!(
        matching_step(&seed, &code, (step - 1) * 30 + 5, 0),
        Some(step),
        "next step accepted (+1)"
    );
    assert_eq!(
        matching_step(&seed, &code, (step + 2) * 30, 0),
        None,
        "two steps forward rejected"
    );
    assert_eq!(
        matching_step(&seed, &code, (step - 2) * 30 + 29, 0),
        None,
        "two steps back rejected"
    );

    // Malformed codes never match, whatever the time.
    for bad in ["", "28708", "2870823", "abcdef", " 287082", "287082 "] {
        assert_eq!(
            matching_step(&seed, bad, step * 30, 0),
            None,
            "malformed code rejected: {bad:?}"
        );
    }

    // Latest-match selection, exercised directly with crafted values: with
    // distinct steps two candidates cannot both match in practice, but the
    // selection rule (greatest matching candidate) is tested on its own.
    assert_eq!(
        latest_matching([10, 11, 12], |s| s == 11 || s == 12),
        Some(12)
    );
    assert_eq!(latest_matching([10, 11, 12], |s| s == 10), Some(10));
    assert_eq!(latest_matching([12, 10, 11], |s| s >= 11), Some(12));
    assert_eq!(latest_matching([10, 11, 12], |_| false), None);
    // The production call site really uses the latest match: craft two
    // "matching" steps around the origin and confirm the greater wins.
    let origin = 500u64;
    let picked = latest_matching([origin - 1, origin, origin + 1], |s| {
        s == origin || s == origin + 1
    });
    assert_eq!(picked, Some(origin + 1));

    // Saved-step rule (replay protection): the accepted step must exceed
    // the saved one. The confirmation step itself and anything earlier are
    // rejected; the caller persists the returned step on success.
    let seed = fixed_seed();
    let step = 77u64;
    let code = code_at(&seed, step);
    let now = step * 30 + 1;
    assert_eq!(matching_step(&seed, &code, now, step - 1), Some(step));
    assert_eq!(
        matching_step(&seed, &code, now, step),
        None,
        "the confirmation/accepted step itself is rejected"
    );
    assert_eq!(
        matching_step(&seed, &code, now, step + 1),
        None,
        "an earlier step is rejected"
    );
    assert_eq!(
        matching_step(&seed, &code, now, 0),
        Some(step),
        "a fresh enrolment (saved step 0) accepts any current step"
    );
}

#[test]
fn recovery_code_format_and_digest() {
    let codes = new_recovery_codes();
    assert_eq!(codes.len(), RECOVERY_CODE_COUNT);

    // Ten independent values, each four groups of eight uppercase hex
    // digits separated by single spaces.
    let unique: std::collections::HashSet<&str> = codes.iter().map(String::as_str).collect();
    assert_eq!(unique.len(), codes.len(), "recovery codes are distinct");
    for code in &codes {
        let groups: Vec<&str> = code.split(' ').collect();
        assert_eq!(groups.len(), 4, "four groups: {code:?}");
        for group in &groups {
            assert_eq!(group.len(), 8, "eight hex digits per group: {code:?}");
            assert!(
                group
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                    && group.bytes().all(|b| b.is_ascii_hexdigit()),
                "uppercase hex only: {code:?}"
            );
        }
    }

    // Equivalent inputs hash identically: grouped upper (the display form),
    // grouped lower, contiguous, and the display form with surrounding
    // whitespace.
    let code = &codes[0];
    let contiguous: String = code.chars().filter(|c| *c != ' ').collect();
    let expected = {
        let bytes: Vec<u8> = contiguous
            .as_bytes()
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect();
        Sha256::digest(bytes).to_vec()
    };
    let forms = [
        code.clone(),
        code.to_lowercase(),
        contiguous.clone(),
        contiguous.to_lowercase(),
        format!("  {code} \n"),
        format!("\t{contiguous}\r\n"),
    ];
    for form in &forms {
        assert_eq!(
            recovery_digest(form).as_deref(),
            Some(expected.as_slice()),
            "accepted form hashes identically: {form:?}"
        );
    }

    // Malformed input is rejected: wrong grouping, wrong length, non-ASCII
    // hex look-alikes and non-hex characters.
    let good = contiguous.clone();
    let malformed = [
        String::new(),
        "   ".to_owned(),
        good[..31].to_owned(),
        format!("{}G", &good[..31]),
        // Three and five groups.
        format!("{} {} {}", &good[..8], &good[8..16], &good[16..]),
        format!(
            "{} {} {} {} {}",
            &good[..8],
            &good[8..16],
            &good[16..24],
            &good[24..],
            "AABBCCDD"
        ),
        // Groups of the wrong size.
        format!(
            "{} {} {} {}",
            &good[..7],
            &good[7..15],
            &good[15..23],
            &good[23..]
        ),
        format!(
            "{} {} {} {}",
            &good[..9],
            &good[9..17],
            &good[17..25],
            &good[25..]
        ),
        // Double space between groups.
        format!(
            "{}  {} {} {}",
            &good[..8],
            &good[8..16],
            &good[16..24],
            &good[24..]
        ),
        // Non-hex characters, including non-ASCII look-alikes.
        format!("{}GGGGGGGG", &good[..24]),
        format!("{}0x123456", &good[..24]),
        format!("{}０１２３４５６７", &good[..16]), // fullwidth digits
        format!("{}ａｂｃｄｅｆｇ", &good[..16]),   // fullwidth letters
        format!("{}аааааааа", &good[..16]),         // Cyrillic 'а'
    ];
    for bad in malformed {
        assert_eq!(recovery_digest(&bad), None, "malformed rejected: {bad:?}");
    }
}

#[test]
fn otpauth_uri_matches_contract() {
    let seed = [0x11u8; 20];
    let username = "o'brien admin+2@exämple.io";
    let uri = otpauth_uri(username, &seed);

    // Exact contract string: issuer, percent-encoded label, unpadded
    // Base32 secret and the fixed parameters.
    let base32 = Secret::from(seed).to_base32();
    let expected = "otpauth://totp/Nephos:o%27brien%20admin%2B2%40ex%C3%A4mple.io\
?secret={base32}&issuer=Nephos&algorithm=SHA1&digits=6&period=30";
    assert_eq!(uri, expected.replace("{base32}", &base32));

    // The secret parameter is unpadded RFC 4648 Base32: 20 bytes → 32
    // characters, no '=' padding, uppercase A–Z2–7 only.
    let secret_param = uri
        .split("secret=")
        .nth(1)
        .and_then(|rest| rest.split('&').next())
        .expect("secret parameter present");
    assert_eq!(secret_param.len(), 32);
    assert!(!secret_param.contains('='), "unpadded");
    assert!(
        secret_param
            .bytes()
            .all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b))
    );

    // A plain username needs no encoding.
    assert!(otpauth_uri("alice", &seed).starts_with("otpauth://totp/Nephos:alice?secret="));

    // Round trip through the otpauth parser: the URI parses back to the
    // same factor and code, and the label/issuer decode to the originals.
    let parsed = Totp::from_url(&uri).expect("generated URI parses");
    assert_eq!(parsed.issuer(), Some("Nephos"));
    assert_eq!(parsed.account_name(), username);
    assert_eq!(parsed.digits(), 6);
    assert_eq!(parsed.step(), 30);
    let time = 1_700_000_000u64;
    assert_eq!(
        parsed.generate(time).to_string(),
        totp_from_seed(&seed).generate(time).to_string(),
        "parsed URI verifies identically"
    );
}
