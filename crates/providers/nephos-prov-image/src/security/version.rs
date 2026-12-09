//! Debian (dpkg) and RPM version comparison, written by hand from the
//! published algorithms (IMG-04): Debian Policy §5.6.12 / dpkg's
//! `lib/dpkg/version.c`, and rpm's `rpmvercmp` (`rpmio/rpmvercmp.cc`,
//! historically `lib/rpmvercmp.c`).

use std::cmp::Ordering;

/// dpkg version order (epoch:upstream-revision, `~` sorts before everything,
/// letters before non-letters), as `dpkg --compare-versions`.
pub fn cmp_deb(a: &str, b: &str) -> Ordering {
    let (epoch_a, upstream_a, revision_a) = parse_deb(a);
    let (epoch_b, upstream_b, revision_b) = parse_deb(b);
    epoch_a
        .cmp(&epoch_b)
        .then_with(|| verrevcmp(upstream_a.as_bytes(), upstream_b.as_bytes()))
        .then_with(|| verrevcmp(revision_a.as_bytes(), revision_b.as_bytes()))
}

/// rpm version order (`rpmvercmp` on epoch, version, release; `~` and `^`
/// rules).
pub fn cmp_rpm(a: &str, b: &str) -> Ordering {
    let (epoch_a, evr_a) = split_epoch(a);
    let (epoch_b, evr_b) = split_epoch(b);
    epoch_a
        .cmp(&epoch_b)
        .then_with(|| rpmvercmp(version_of(evr_a).as_bytes(), version_of(evr_b).as_bytes()))
        .then_with(|| rpmvercmp(release_of(evr_a).as_bytes(), release_of(evr_b).as_bytes()))
}

/// Splits a Debian version into epoch, upstream version and revision.
/// The epoch is the numeric part before the first `:` (0 when absent); the
/// revision is everything after the last `-` (empty when absent).
fn parse_deb(version: &str) -> (u64, &str, &str) {
    let (epoch, rest) = split_epoch(version);
    match rest.rsplit_once('-') {
        Some((upstream, revision)) => (epoch, upstream, revision),
        None => (epoch, rest, ""),
    }
}

/// Splits an EVR into the numeric epoch (0 when absent or not numeric) and
/// the rest.
fn split_epoch(evr: &str) -> (u64, &str) {
    match evr.split_once(':') {
        Some((epoch, rest)) if !epoch.is_empty() && epoch.bytes().all(|c| c.is_ascii_digit()) => {
            (epoch.parse::<u64>().unwrap_or(u64::MAX), rest)
        }
        _ => (0, evr),
    }
}

/// The version part of `version[-release]`.
fn version_of(evr: &str) -> &str {
    match evr.rsplit_once('-') {
        Some((version, _)) => version,
        None => evr,
    }
}

/// The release part of `version[-release]`; empty when absent.
fn release_of(evr: &str) -> &str {
    match evr.rsplit_once('-') {
        Some((_, release)) => release,
        None => "",
    }
}

/// The dpkg character order (dpkg `lib/dpkg/version.c`): digits and the end
/// of string weigh 0, letters weigh their ASCII value, `~` weighs -1, and
/// every other character weighs its ASCII value + 256 (so letters sort
/// before non-letters).
fn order(c: u8) -> i32 {
    if c.is_ascii_digit() {
        0
    } else if c.is_ascii_alphabetic() {
        c as i32
    } else if c == b'~' {
        -1
    } else if c != 0 {
        c as i32 + 256
    } else {
        0
    }
}

fn byte_at(bytes: &[u8], index: usize) -> u8 {
    bytes.get(index).copied().unwrap_or(0)
}

/// dpkg's `verrevcmp`: compare two strings by the dpkg order, comparing runs
/// of digits numerically (leading zeros ignored, the longer run of digits
/// wins) and remembering the first digit difference in a run.
fn verrevcmp(a: &[u8], b: &[u8]) -> Ordering {
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() || j < b.len() {
        let mut first_diff = 0i32;
        // The run of non-digits, compared by the character order.
        while (i < a.len() && !a[i].is_ascii_digit()) || (j < b.len() && !b[j].is_ascii_digit()) {
            let order_a = order(byte_at(a, i));
            let order_b = order(byte_at(b, j));
            if order_a != order_b {
                return order_a.cmp(&order_b);
            }
            i += 1;
            j += 1;
        }
        // Leading zeros are not significant in a number.
        while i < a.len() && a[i] == b'0' {
            i += 1;
        }
        while j < b.len() && b[j] == b'0' {
            j += 1;
        }
        // The run of digits, compared digit by digit.
        while i < a.len() && a[i].is_ascii_digit() && j < b.len() && b[j].is_ascii_digit() {
            if first_diff == 0 {
                first_diff = a[i] as i32 - b[j] as i32;
            }
            i += 1;
            j += 1;
        }
        // Whichever run of digits is longer wins.
        if i < a.len() && a[i].is_ascii_digit() {
            return Ordering::Greater;
        }
        if j < b.len() && b[j].is_ascii_digit() {
            return Ordering::Less;
        }
        if first_diff != 0 {
            return first_diff.cmp(&0);
        }
    }
    Ordering::Equal
}

/// rpm's `rpmvercmp` on two version strings (the epoch/version/release split
/// happens in `cmp_rpm`), ported from `rpmio/rpmvercmp.cc`:
/// - `~` sorts before everything, including the end of the string;
/// - `^` sorts after the end of the string but before any segment;
/// - segments alternate between numeric and alpha; a numeric segment is
///   always newer than an alpha segment (rpm bugzilla #50977, patch #60884);
/// - numeric segments ignore leading zeros, then the longer one wins, then
///   bytes decide; alpha segments compare by bytes.
fn rpmvercmp(a: &[u8], b: &[u8]) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let (mut one, mut two) = (0usize, 0usize);
    while one < a.len() || two < b.len() {
        // Skip separators, but keep `~` and `^` (they order specially).
        while one < a.len() && !a[one].is_ascii_alphanumeric() && a[one] != b'~' && a[one] != b'^' {
            one += 1;
        }
        while two < b.len() && !b[two].is_ascii_alphanumeric() && b[two] != b'~' && b[two] != b'^' {
            two += 1;
        }
        let char_a = a.get(one).copied();
        let char_b = b.get(two).copied();

        // The tilde separator sorts before everything else.
        if char_a == Some(b'~') || char_b == Some(b'~') {
            if char_a != Some(b'~') {
                return Ordering::Greater;
            }
            if char_b != Some(b'~') {
                return Ordering::Less;
            }
            one += 1;
            two += 1;
            continue;
        }

        // The caret separator: when one string ends (the base version), the
        // other, with its caret, is the higher version.
        if char_a == Some(b'^') || char_b == Some(b'^') {
            if char_a.is_none() {
                return Ordering::Less;
            }
            if char_b.is_none() {
                return Ordering::Greater;
            }
            if char_a != Some(b'^') {
                return Ordering::Greater;
            }
            if char_b != Some(b'^') {
                return Ordering::Less;
            }
            one += 1;
            two += 1;
            continue;
        }

        // If we ran to the end of either, we are finished with the loop.
        if char_a.is_none() || char_b.is_none() {
            break;
        }

        // Grab the next completely numeric or completely alpha segment; the
        // segment type follows the first string, as in rpmvercmp.
        let is_num = a[one].is_ascii_digit();
        let segment_a_start = one;
        let segment_b_start = two;
        if is_num {
            while one < a.len() && a[one].is_ascii_digit() {
                one += 1;
            }
            while two < b.len() && b[two].is_ascii_digit() {
                two += 1;
            }
        } else {
            while one < a.len() && a[one].is_ascii_alphabetic() {
                one += 1;
            }
            while two < b.len() && b[two].is_ascii_alphabetic() {
                two += 1;
            }
        }
        if segment_a_start == one {
            // An empty segment on the side of `a` (arbitrary, as in rpm).
            return Ordering::Less;
        }
        if segment_b_start == two {
            // The segments differ in type: numeric beats alpha.
            return if is_num {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
        let segment_a = &a[segment_a_start..one];
        let segment_b = &b[segment_b_start..two];
        let rc = if is_num {
            let number_a = trim_leading_zeros(segment_a);
            let number_b = trim_leading_zeros(segment_b);
            number_a
                .len()
                .cmp(&number_b.len())
                .then_with(|| number_a.cmp(number_b))
        } else {
            segment_a.cmp(segment_b)
        };
        if rc != Ordering::Equal {
            return rc;
        }
        // Segments are equal; `one`/`two` are now at the segment ends and
        // the next segments are compared in the next round.
    }
    // Whichever version still has characters left over wins.
    if one < a.len() {
        Ordering::Greater
    } else if two < b.len() {
        Ordering::Less
    } else {
        Ordering::Equal
    }
}

fn trim_leading_zeros(segment: &[u8]) -> &[u8] {
    let start = segment
        .iter()
        .position(|c| *c != b'0')
        .unwrap_or(segment.len());
    &segment[start..]
}

#[cfg(test)]
mod tests {
    use super::{cmp_deb, cmp_rpm};
    use std::cmp::Ordering;

    /// Each row is checked against real `dpkg --compare-versions` (Debian
    /// stable) and the published algorithm (Debian Policy §5.6.12).
    #[test]
    fn deb_versions_compare_like_dpkg() {
        let table = [
            ("1.0", "1.0.1", Ordering::Less),
            ("1.0~rc1", "1.0", Ordering::Less),
            ("1:0.9", "2.0", Ordering::Greater),
            ("2.0-1", "2.0-1ubuntu1", Ordering::Less),
            ("1.0a", "1.0", Ordering::Greater),
            ("6.8.0-45", "6.8.0-49", Ordering::Less),
            ("1:9.6p1-3ubuntu13", "1:9.6p1-3ubuntu13.5", Ordering::Less),
            ("1.0", "1.0", Ordering::Equal),
            // More probes checked against `dpkg --compare-versions`.
            ("1.0", "1.0-0", Ordering::Equal),
            ("1.0", "01.0", Ordering::Equal),
            ("1:1.0", "01:1.0", Ordering::Equal),
            ("1.0a", "1.00", Ordering::Greater),
            ("1.0a", "1.0.", Ordering::Less),
            ("1.0.", "1.0/", Ordering::Less),
            ("1.0~", "1.0-0", Ordering::Less),
            ("1:0", "1:1", Ordering::Less),
            ("10", "9", Ordering::Greater),
        ];
        for (a, b, expected) in table {
            assert_eq!(cmp_deb(a, b), expected, "cmp_deb({a:?}, {b:?})");
            assert_eq!(cmp_deb(b, a), expected.reverse(), "cmp_deb({b:?}, {a:?})");
        }
    }

    /// Each row is checked against real `rpmdev-vercmp` (CentOS Stream 9,
    /// rpm 4.16) and the published algorithm (`rpmio/rpmvercmp.cc`).
    #[test]
    fn rpm_versions_compare_like_rpmvercmp() {
        let table = [
            ("1.0", "1.0.1", Ordering::Less),
            ("1.0-1.el9", "1.0-2.el9", Ordering::Less),
            ("1:1.0", "2.0", Ordering::Greater),
            ("1.0~rc1", "1.0", Ordering::Less),
            ("1.0^1", "1.0", Ordering::Greater),
            // rpm's real rule: a numeric segment is always newer than an
            // alpha segment, so 2.a < 2.1 (verified with rpmdev-vercmp;
            // rpmio/rpmvercmp.cc, bugzilla #50977).
            ("2.a", "2.1", Ordering::Less),
            // More probes checked against `rpmdev-vercmp`.
            ("1.0", "1.0-0", Ordering::Less),
            ("01", "1", Ordering::Equal),
            ("1.0^", "1.0.1", Ordering::Less),
            ("1.0a", "1.0", Ordering::Greater),
            ("2.A", "2.a", Ordering::Less),
            ("1.0~rc1", "1.0~rc2", Ordering::Less),
            ("1.0^post1", "1.0^post2", Ordering::Less),
            ("1:1.0", "1:2.0", Ordering::Less),
            ("10", "9", Ordering::Greater),
            ("1.0-1", "1.0-1.el9", Ordering::Less),
        ];
        for (a, b, expected) in table {
            assert_eq!(cmp_rpm(a, b), expected, "cmp_rpm({a:?}, {b:?})");
            assert_eq!(cmp_rpm(b, a), expected.reverse(), "cmp_rpm({b:?}, {a:?})");
        }
    }
}
