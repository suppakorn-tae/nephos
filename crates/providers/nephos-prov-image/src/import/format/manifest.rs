//! Checks the optional OVF manifest against the exact archived members.

use sha1::Sha1;
use sha2::{Digest, Sha256};

#[derive(Default)]
pub(super) struct Digests(Sha1, Sha256);

impl Digests {
    pub(super) fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
        self.1.update(bytes);
    }
}

pub(super) fn verify(bytes: &[u8], descriptor: (&str, Digests), disk: (&str, Digests)) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut expected = [Some(descriptor), Some(disk)];
    for line in text.lines() {
        let Some((algorithm, member)) = line.split_once('(') else {
            return false;
        };
        let Some((name, value)) = member.split_once(')') else {
            return false;
        };
        let Some(value) = value.trim_ascii_start().strip_prefix('=') else {
            return false;
        };
        let Some((_, digests)) = expected
            .iter_mut()
            .find(|entry| entry.as_ref().is_some_and(|(member, _)| *member == name))
            .and_then(Option::take)
        else {
            return false;
        };
        let actual = match algorithm {
            "SHA1" => hex::encode(digests.0.finalize()),
            "SHA256" => hex::encode(digests.1.finalize()),
            _ => return false,
        };
        if !actual.eq_ignore_ascii_case(value.trim_ascii_start()) {
            return false;
        }
    }
    expected.iter().all(Option::is_none)
}
