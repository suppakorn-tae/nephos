//! URL admission and a bounded format check for project image sources.

use std::time::Duration;

use reqwest::{Client, Url, header, redirect};

use crate::download::{Checksum, ChecksumAlgorithm};

const TAR_BLOCK_SIZE: usize = 512;
const OVF_PROBE_SIZE: usize = 4096;

/// A validated import source and its required SHA-256 digest.
pub struct Source {
    pub(super) url: Url,
    pub(super) checksum: Checksum,
    extension: &'static str,
}

impl Source {
    /// Accepts direct image links on the deployment's trusted HTTPS origin.
    pub fn parse(url: &str, sha256: &str, origin: &Url) -> Result<Self, &'static str> {
        let url = (url.len() <= 2048)
            .then(|| Url::parse(url).ok())
            .flatten()
            .filter(|url| {
                url.scheme() == "https"
                    && url.origin() == origin.origin()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
            .ok_or("use a direct HTTPS URL on the configured image import origin")?;
        let extension = match url.path().rsplit_once('.').map(|(_, ext)| ext) {
            Some(ext) if ext.eq_ignore_ascii_case("qcow2") => "qcow2",
            Some(ext) if ext.eq_ignore_ascii_case("raw") || ext.eq_ignore_ascii_case("img") => {
                "raw"
            }
            Some(ext) if ext.eq_ignore_ascii_case("ova") => "ova",
            _ => return Err("image URL must end in .qcow2, .raw, .img or .ova"),
        };
        let checksum = Checksum::new(ChecksumAlgorithm::Sha256, sha256)
            .map_err(|_| "sha256 must contain 64 hexadecimal digits")?;
        Ok(Self {
            url,
            checksum,
            extension,
        })
    }

    /// The canonical URL persisted for the worker.
    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    /// The digest in the same representation as a downloaded build.
    pub fn stored_checksum(&self) -> String {
        format!("sha256:{}", self.checksum.hex())
    }

    pub(super) fn filename(&self, build_id: uuid::Uuid) -> String {
        format!("nephos-{build_id}.{}", self.extension)
    }

    pub(super) async fn probe(&self) -> Result<(), super::Error> {
        let size = match self.extension {
            "qcow2" => 4,
            "ova" => TAR_BLOCK_SIZE + OVF_PROBE_SIZE,
            _ => TAR_BLOCK_SIZE,
        };
        let client = Client::builder()
            .redirect(redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()?;
        let mut response = client
            .get(self.url.clone())
            .header(header::RANGE, format!("bytes=0-{}", size - 1))
            .header(header::ACCEPT_ENCODING, "identity")
            .send()
            .await?;
        if !matches!(
            response.status(),
            reqwest::StatusCode::OK | reqwest::StatusCode::PARTIAL_CONTENT
        ) {
            return Err(super::Error::InvalidSource);
        }
        let mut prefix = Vec::with_capacity(size);
        while prefix.len() < size {
            let Some(chunk) = response.chunk().await? else {
                break;
            };
            prefix.extend_from_slice(&chunk[..chunk.len().min(size - prefix.len())]);
        }
        if valid_magic(self.extension, &prefix) {
            Ok(())
        } else {
            Err(super::Error::InvalidSource)
        }
    }
}

fn valid_magic(extension: &str, prefix: &[u8]) -> bool {
    match extension {
        "qcow2" => prefix.starts_with(b"QFI\xfb"),
        "ova" => ova_descriptor_prefix(prefix).is_some_and(ovf_envelope),
        // Raw has no magic. Refuse empty files and known container signatures.
        _ => {
            !prefix.is_empty()
                && !valid_magic("qcow2", prefix)
                && !tar_header(prefix)
                && ![b"PK\x03\x04", b"PK\x05\x06", b"PK\x07\x08"]
                    .iter()
                    .any(|magic| prefix.starts_with(*magic))
                && !html_prefix(prefix)
        }
    }
}

fn tar_header(prefix: &[u8]) -> bool {
    prefix.len() >= TAR_BLOCK_SIZE && prefix.get(257..262) == Some(b"ustar")
}

fn ova_descriptor_prefix(prefix: &[u8]) -> Option<&[u8]> {
    // An OVA starts with a regular OVF descriptor member. Its size excludes
    // tar padding and any following members from the descriptor probe.
    if !tar_header(prefix) || !matches!(prefix[156], 0 | b'0') {
        return None;
    }
    let name = prefix[..100].split(|byte| *byte == 0).next()?;
    if !name.ends_with(b".ovf") {
        return None;
    }
    let size = std::str::from_utf8(&prefix[124..136]).ok()?;
    let size = usize::from_str_radix(size.trim_matches(['\0', ' ']), 8).ok()?;
    let contents = &prefix[TAR_BLOCK_SIZE..];
    Some(&contents[..size.min(contents.len())])
}

fn ovf_envelope(prefix: &[u8]) -> bool {
    let mut xml = prefix.strip_prefix(b"\xef\xbb\xbf").unwrap_or(prefix);
    // Skip the optional XML declaration, processing instructions and comments.
    loop {
        xml = xml.trim_ascii_start();
        let (contents, end) = if let Some(contents) = xml.strip_prefix(b"<?") {
            (contents, b"?>".as_slice())
        } else if let Some(contents) = xml.strip_prefix(b"<!--") {
            (contents, b"-->".as_slice())
        } else {
            break;
        };
        let Some(offset) = contents.windows(end.len()).position(|part| part == end) else {
            return false;
        };
        xml = &contents[offset + end.len()..];
    }
    let Some(tag) = xml.strip_prefix(b"<") else {
        return false;
    };
    let Some(end) = tag.iter().position(|byte| *byte == b'>') else {
        return false;
    };
    let mut fields = tag[..end].splitn(2, u8::is_ascii_whitespace);
    let name = fields.next().unwrap_or_default();
    let attributes = fields.next().unwrap_or_default();
    const OVF_NAMESPACE: &[u8] = b"http://schemas.dmtf.org/ovf/envelope/";
    name.rsplit(|byte| *byte == b':').next() == Some(b"Envelope")
        && attributes.windows(OVF_NAMESPACE.len() + 3).any(|part| {
            matches!(part, [quote @ (b'\'' | b'"'), uri @ .., b'1' | b'2', end]
                if quote == end && uri == OVF_NAMESPACE)
        })
}

fn html_prefix(prefix: &[u8]) -> bool {
    let prefix = prefix
        .strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(prefix)
        .trim_ascii_start();
    let lower = prefix.to_ascii_lowercase();
    let tag_boundary = |rest: &[u8]| {
        rest.first()
            .is_none_or(|byte| byte.is_ascii_whitespace() || matches!(byte, b'>' | b'/'))
    };
    let html_doctype = lower
        .strip_prefix(b"<!doctype")
        .filter(|rest| rest.first().is_some_and(u8::is_ascii_whitespace))
        .and_then(|rest| rest.trim_ascii_start().strip_prefix(b"html"))
        .is_some_and(tag_boundary);
    lower.starts_with(b"<!--")
        || html_doctype
        || [
            b"<html".as_slice(),
            b"<head",
            b"<title",
            b"<body",
            b"<script",
            b"<iframe",
            b"<style",
            b"<div",
            b"<p",
            b"<table",
            b"<h1",
        ]
        .iter()
        .any(|tag| lower.strip_prefix(*tag).is_some_and(tag_boundary))
}

/// Returns the operator-configured origin, or disables URL imports if unset or invalid.
pub fn configured_origin() -> Option<Url> {
    Url::parse(&std::env::var("NEPHOS_IMAGE_IMPORT_ORIGIN").ok()?)
        .ok()
        .filter(|url| {
            url.scheme() == "https"
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::tests::tar_fixture;

    #[test]
    fn import_extensions_and_magic_match_the_declared_format() {
        let origin = Url::parse("https://example.com").unwrap();
        let sha = "ab".repeat(32);
        let id = uuid::Uuid::now_v7();
        for (extension, target) in [
            ("qcow2", "qcow2"),
            ("raw", "raw"),
            ("IMG", "raw"),
            ("ova", "ova"),
        ] {
            let url = format!("https://example.com/image.{extension}");
            assert!(
                Source::parse(&url, &sha, &origin)
                    .unwrap()
                    .filename(id)
                    .ends_with(target)
            );
        }
        assert!(Source::parse("https://example.com/image.iso", &sha, &origin).is_err());
        assert!(Source::parse("https://other.example.com/image.raw", &sha, &origin).is_err());
        assert!(valid_magic("qcow2", b"QFI\xfb"));
        assert!(!valid_magic("qcow2", b"html"));
        let descriptor = br#"<?xml version="1.0" encoding="UTF-8"?>
            <!-- Generated by an OVF exporter -->
            <Envelope xmlns="http://schemas.dmtf.org/ovf/envelope/1">
                <References/>
            </Envelope>"#;
        let tar = tar_fixture(b"image.ovf", descriptor);
        assert!(valid_magic(
            "ova",
            &tar[..TAR_BLOCK_SIZE + descriptor.len()]
        ));
        assert!(!valid_magic("ova", &tar[..TAR_BLOCK_SIZE]));
        assert!(!valid_magic("ova", b"html"));
        assert!(!valid_magic("raw", &tar));
        assert!(!valid_magic("raw", b"QFI\xfb"));
    }
}
