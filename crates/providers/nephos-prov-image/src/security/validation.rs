//! Syntax checks for advisory and package fields in security evidence.

pub(super) fn token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_graphic())
}

pub(super) fn deb_package_name(value: &str) -> bool {
    let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    value.len() >= 2
        && alnum(value.as_bytes()[0])
        && value
            .bytes()
            .all(|b| alnum(b) || matches!(b, b'+' | b'-' | b'.'))
}

pub(super) fn deb_version(value: &str) -> bool {
    let (version, has_epoch) = match value.split_once(':') {
        Some((epoch, version))
            if epoch.bytes().all(|b| b.is_ascii_digit()) && epoch.parse::<u64>().is_ok() =>
        {
            (version, true)
        }
        Some(_) => return false,
        None => (value, false),
    };
    let (upstream, revision) = version
        .rsplit_once('-')
        .map_or((version, None), |(upstream, revision)| {
            (upstream, Some(revision))
        });
    let common = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'~');
    upstream.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && upstream
            .bytes()
            .all(|b| common(b) || b == b'-' || (has_epoch && b == b':'))
        && revision.is_none_or(|r| !r.is_empty() && r.bytes().all(common))
}
