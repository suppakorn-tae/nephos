//! Storage content and image import (IMG-06).
//!
//! Downloads go through the Proxmox `download-url` API onto shared storage
//! (`backup-nfs`, content type `import`) and are verified by Proxmox against
//! the checksum we pass. Nephos always passes one: a mismatch fails the task
//! and Proxmox removes the file, so a bad build is never used.
//!
//! Storage is cluster-shared and is not a VM, so the ISO-01/02 guard does not
//! apply here. Every name that becomes a URL path segment is still validated,
//! and a volume can only be deleted from the storage named in its own volume
//! ID.
mod appliance;
mod templates;

use std::net::ToSocketAddrs;

use serde::Deserialize;
use url::Url;

use crate::client::{PveClient, upid_from};
use crate::error::{Error, Result};
use crate::guard::valid_name;
use crate::task::Upid;

/// The storage content types Nephos imports (IMG-06). Proxmox accepts only
/// these three on `download-url`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageContent {
    /// An ISO image.
    Iso,
    /// A container template (`.tar`, `.tar.gz`, ...).
    VzTmpl,
    /// A VM disk image (`.qcow2`, `.raw`, `.vmdk`) or `.ova` (IMG-07).
    Import,
}

impl StorageContent {
    /// The value Proxmox expects.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Iso => "iso",
            Self::VzTmpl => "vztmpl",
            Self::Import => "import",
        }
    }

    /// The directory Proxmox stores this content in, as used in a volume ID.
    fn dir(self) -> &'static str {
        self.as_str()
    }

    /// File extensions Proxmox accepts for this content type (lower-case).
    fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::Iso => &["iso", "img"],
            Self::VzTmpl => &["tar", "tar.gz", "tar.xz", "tar.zst", "tar.bz2"],
            Self::Import => &["qcow2", "raw", "vmdk", "ova"],
        }
    }
}

/// Checksum algorithms `download-url` supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChecksumAlgorithm {
    /// MD5 (32 hex digits).
    Md5,
    /// SHA-1 (40).
    Sha1,
    /// SHA-224 (56).
    Sha224,
    /// SHA-256 (64).
    Sha256,
    /// SHA-384 (96).
    Sha384,
    /// SHA-512 (128).
    Sha512,
}

impl ChecksumAlgorithm {
    /// The value Proxmox expects.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Md5 => "md5",
            Self::Sha1 => "sha1",
            Self::Sha224 => "sha224",
            Self::Sha256 => "sha256",
            Self::Sha384 => "sha384",
            Self::Sha512 => "sha512",
        }
    }

    /// Length of the hex digest.
    fn hex_len(self) -> usize {
        match self {
            Self::Md5 => 32,
            Self::Sha1 => 40,
            Self::Sha224 => 56,
            Self::Sha256 => 64,
            Self::Sha384 => 96,
            Self::Sha512 => 128,
        }
    }
}

/// An expected file checksum (IMG-06). The digest is validated here so a typo
/// fails before a download starts, not after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checksum {
    algorithm: ChecksumAlgorithm,
    hex: String,
}

impl Checksum {
    /// A checksum of `hex` for `algorithm`. The digest must be exactly as long
    /// as the algorithm's output; upper-case is accepted and stored lower-case.
    pub fn new(algorithm: ChecksumAlgorithm, hex: &str) -> Result<Self> {
        let hex = hex.trim().to_ascii_lowercase();
        if hex.len() != algorithm.hex_len() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::Config(format!(
                "a {} checksum is {} hex digits",
                algorithm.as_str(),
                algorithm.hex_len()
            )));
        }
        Ok(Self { algorithm, hex })
    }

    /// The algorithm.
    pub fn algorithm(&self) -> ChecksumAlgorithm {
        self.algorithm
    }

    /// The lower-case hex digest.
    pub fn hex(&self) -> &str {
        &self.hex
    }
}

/// A `download-url` request (IMG-06): the file at `url` lands on `storage`
/// under `filename` in the `content` directory.
///
/// The source is guarded against SSRF (IMG-07): loopback, link-local and
/// private addresses are refused, as are the node's own name and
/// `localhost`, so `download-url` cannot be pointed at the cluster itself or
/// at other tenants' networks. A private mirror an admin explicitly trusts
/// can be allowlisted per request with
/// [`DownloadUrlRequest::with_allowed_host`]; the allowlist exempts the
/// private ranges only — loopback, link-local and the node's own name are
/// always refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadUrlRequest {
    /// Node whose storage is written.
    pub node: String,
    /// Storage ID, e.g. `backup-nfs`.
    pub storage: String,
    /// Source URL (`http` or `https`).
    pub url: String,
    /// What is downloaded.
    pub content: StorageContent,
    /// Target file name; must carry an extension for `content`.
    pub filename: String,
    /// Expected checksum. Always checked by Proxmox.
    pub checksum: Checksum,
    /// Whether Proxmox verifies the source's TLS certificate. On by default.
    pub verify_tls: bool,
    /// Hosts exempt from the private-range check, set by an admin for a
    /// trusted private mirror. Empty by default: nothing is exempt. Loopback,
    /// link-local, the node's own name and `localhost` are never exempt.
    allow_hosts: Vec<String>,
}

impl DownloadUrlRequest {
    /// A request that verifies the source's certificate.
    pub fn new(
        node: impl Into<String>,
        storage: impl Into<String>,
        url: impl Into<String>,
        content: StorageContent,
        filename: impl Into<String>,
        checksum: Checksum,
    ) -> Self {
        Self {
            node: node.into(),
            storage: storage.into(),
            url: url.into(),
            content,
            filename: filename.into(),
            checksum,
            verify_tls: true,
            allow_hosts: Vec::new(),
        }
    }

    /// Accept the source's certificate without checking it. Only for a source
    /// that cannot be fixed; the checksum still protects the content.
    pub fn without_tls_verify(mut self) -> Self {
        self.verify_tls = false;
        self
    }

    /// Exempt `host` (an IP or a name) from the private-range check. Only an
    /// admin-configured private mirror should ever need this; the checksum is
    /// still mandatory. Loopback, link-local, the node's own name,
    /// `localhost` and unresolvable names are never exempt.
    pub fn with_allowed_host(mut self, host: impl Into<String>) -> Self {
        self.allow_hosts.push(host.into());
        self
    }

    /// The volume ID the download creates, e.g. `backup-nfs:import/ubuntu.qcow2`.
    pub fn volume_id(&self) -> String {
        format!("{}:{}/{}", self.storage, self.content.dir(), self.filename)
    }

    fn validate(&self) -> Result<()> {
        valid_storage(&self.node, "node")?;
        valid_storage(&self.storage, "storage")?;
        let parsed = Url::parse(&self.url).map_err(|e| Error::Config(format!("URL: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(Error::Config(
                "download URL must be a plain http(s) URL without credentials".into(),
            ));
        }
        if self.url.len() > 2048 {
            return Err(Error::Config("download URL is too long".into()));
        }
        if !valid_filename(&self.filename, self.content) {
            return Err(Error::Config(format!(
                "`{}` is not a valid {} file name",
                self.filename,
                self.content.as_str()
            )));
        }
        self.guard_download_host(&parsed)?;
        Ok(())
    }

    /// The SSRF guard (IMG-07): a `download-url` fetch is executed by the
    /// Proxmox node, so its source must never be the node itself, loopback or
    /// link-local — and not a private range unless the admin allowlisted the
    /// host for a trusted private mirror ([`DownloadUrlRequest::with_allowed_host`]).
    /// Hostnames are resolved and refused when any answer is refused on its
    /// own (DNS rebinding); an unresolvable name is refused too, the node
    /// could not fetch it either way. Allowlisting a host exempts it from the
    /// private-range check only: loopback, link-local, the node's own name,
    /// `localhost` and unresolvable names are always refused.
    fn guard_download_host(&self, url: &Url) -> Result<()> {
        let Some(host) = url.host() else {
            return Ok(());
        };
        let host_name = host.to_string();
        // `Host`'s Display wraps an IPv6 literal in brackets, but the refusal
        // messages (and a natural allowlist entry) use the bare form, so
        // match both spellings.
        let bare = host_name.trim_start_matches('[').trim_end_matches(']');
        let allowlisted = self.allow_hosts.iter().any(|allowed| {
            allowed.eq_ignore_ascii_case(&host_name) || allowed.eq_ignore_ascii_case(bare)
        });
        match host {
            url::Host::Domain(domain) => {
                if domain.eq_ignore_ascii_case("localhost")
                    || domain.eq_ignore_ascii_case(&self.node)
                {
                    return Err(Error::Config(format!(
                        "download URL host `{domain}` must not be the node itself or localhost (IMG-07)"
                    )));
                }
                let port = url.port().unwrap_or(80);
                let addrs: Vec<std::net::SocketAddr> = (domain, port)
                    .to_socket_addrs()
                    .map_err(|_| {
                        Error::Config(format!("download URL host `{domain}` does not resolve"))
                    })?
                    .collect();
                if addrs
                    .iter()
                    .any(|addr| refused_address(&addr.ip(), allowlisted))
                {
                    return Err(Error::Config(format!(
                        "download URL host `{domain}` resolves to a local address (IMG-07)"
                    )));
                }
            }
            url::Host::Ipv4(ip) => {
                let ip: std::net::IpAddr = ip.into();
                return check_literal(&ip, allowlisted);
            }
            url::Host::Ipv6(ip) => {
                let ip: std::net::IpAddr = ip.into();
                return check_literal(&ip, allowlisted);
            }
        }
        Ok(())
    }
}

/// The SSRF decision for one address: loopback, link-local and the otherwise
/// unreachable are refused outright (an allowlist entry cannot override them),
/// and private ranges (RFC1918 / ULA) are refused unless the host was
/// allowlisted by an admin for a trusted private mirror.
fn refused_address(ip: &std::net::IpAddr, allowlisted: bool) -> bool {
    is_forbidden_address(ip) || (!allowlisted && is_private_address(ip))
}

/// `ip` with an embedded IPv4 address normalized to plain IPv4, so the range
/// checks below cannot be dodged by re-encoding. Covers both spellings:
/// `::ffff:a.b.c.d` (mapped) and the deprecated `::a.b.c.d` (compatible).
fn as_plain_ip(ip: &std::net::IpAddr) -> std::net::IpAddr {
    if let std::net::IpAddr::V6(v6) = ip {
        let s = v6.segments();
        if s[0..5].iter().all(|&g| g == 0) && matches!(s[5], 0 | 0xffff) {
            return std::net::IpAddr::V4(std::net::Ipv4Addr::new(
                (s[6] >> 8) as u8,
                (s[6] & 0xff) as u8,
                (s[7] >> 8) as u8,
                (s[7] & 0xff) as u8,
            ));
        }
    }
    *ip
}

/// The addresses a `download-url` must never fetch, even when allowlisted:
/// loopback, link-local (including the cloud-metadata address), `0.0.0.0/8`
/// (which routes to local scope on the node) and the otherwise unreachable.
fn is_forbidden_address(ip: &std::net::IpAddr) -> bool {
    // Raw v6 specials first: folding `::1` as `::0.0.0.1` must not turn the
    // v6 loopback into the (non-forbidden) 0.0.0.1.
    if let std::net::IpAddr::V6(v6) = ip
        && (v6.is_loopback() || v6.is_unicast_link_local() || v6.is_unspecified())
    {
        return true;
    }
    match as_plain_ip(ip) {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_link_local()
                || v4.octets().first() == Some(&0)
                || v4.is_unspecified()
                || v4.is_broadcast()
        }
        std::net::IpAddr::V6(_) => false,
    }
}

/// The private ranges: refused by default, exempted by the admin allowlist.
fn is_private_address(ip: &std::net::IpAddr) -> bool {
    match as_plain_ip(ip) {
        std::net::IpAddr::V4(ip) => ip.is_private(),
        std::net::IpAddr::V6(ip) => ip.is_unique_local(),
    }
}

/// The literal-address arm of the SSRF guard, with a message that says
/// whether the host could be allowlisted.
fn check_literal(ip: &std::net::IpAddr, allowlisted: bool) -> Result<()> {
    if is_forbidden_address(ip) {
        return Err(Error::Config(format!(
            "download URL host `{ip}` must not be loopback, link-local or otherwise local (IMG-07)"
        )));
    }
    if !allowlisted && is_private_address(ip) {
        return Err(Error::Config(format!(
            "download URL host `{ip}` is a private address (IMG-07); allowlist it for a trusted private mirror"
        )));
    }
    Ok(())
}

/// The content directories Nephos itself writes — exactly the
/// [`StorageContent`] directories `download_url` can create (IMG-06); only
/// volumes under these may be deleted (IMG-10).
const NEPHOS_WRITTEN_CONTENT: [StorageContent; 3] = [
    StorageContent::Iso,
    StorageContent::VzTmpl,
    StorageContent::Import,
];

/// One volume from `GET /nodes/{node}/storage/{storage}/content`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct StorageVolume {
    /// Volume ID, e.g. `backup-nfs:import/ubuntu-24.04.qcow2`.
    pub volid: String,
    /// `qcow2`, `raw`, `iso`, `tar.zst`, ...
    #[serde(default)]
    pub format: Option<String>,
    /// Size in bytes.
    #[serde(default)]
    pub size: Option<u64>,
    /// Owning VMID, for a VM disk.
    #[serde(default)]
    pub vmid: Option<u32>,
    /// Content type, when Proxmox reports it.
    #[serde(default)]
    pub content: Option<String>,
}

impl PveClient {
    /// List the content of a storage, optionally only one content type.
    pub async fn storage_content(
        &self,
        node: &str,
        storage: &str,
        content: Option<StorageContent>,
    ) -> Result<Vec<StorageVolume>> {
        valid_storage(node, "node")?;
        valid_storage(storage, "storage")?;
        let query: Vec<(&str, String)> = content
            .map(|c| vec![("content", c.as_str().to_owned())])
            .unwrap_or_default();
        self.get(&["nodes", node, "storage", storage, "content"], &query)
            .await
    }

    /// Import a file with `POST .../download-url` (IMG-06).
    ///
    /// Retry-safe: when the target volume is already there, the download is not
    /// started again and `None` is returned. Proxmox verifies the checksum; a
    /// mismatch fails the task and the volume is not kept.
    pub async fn download_url(&self, req: &DownloadUrlRequest) -> Result<Option<Upid>> {
        req.validate()?;
        let volume = req.volume_id();
        if self
            .storage_content(&req.node, &req.storage, Some(req.content))
            .await?
            .iter()
            .any(|v| v.volid == volume)
        {
            return Ok(None);
        }
        let form = vec![
            ("url", req.url.clone()),
            ("content", req.content.as_str().to_owned()),
            ("filename", req.filename.clone()),
            ("checksum", req.checksum.hex().to_owned()),
            (
                "checksum-algorithm",
                req.checksum.algorithm().as_str().to_owned(),
            ),
            (
                "verify-certificates",
                if req.verify_tls { "1" } else { "0" }.to_owned(),
            ),
        ];
        let upid = self
            .send(
                reqwest::Method::POST,
                &["nodes", &req.node, "storage", &req.storage, "download-url"],
                &[],
                &form,
            )
            .await?;
        Ok(Some(upid_from(&upid)?))
    }

    /// Delete one volume from a storage (for example a failed or superseded
    /// image build, IMG-10). Retry-safe: `None` when the volume is already gone.
    ///
    /// The volume ID must belong to `storage` and live in a directory Nephos
    /// itself writes (one of the [`StorageContent`] directories, `import/`,
    /// `iso/` or `vztmpl/`), so backups, snippets and volumes created by
    /// someone else are never deleted.
    pub async fn delete_volume(
        &self,
        node: &str,
        storage: &str,
        volid: &str,
    ) -> Result<Option<Upid>> {
        valid_storage(node, "node")?;
        valid_storage(storage, "storage")?;
        if !valid_volume_id(volid)
            || !volid.starts_with(&format!("{storage}:"))
            || !NEPHOS_WRITTEN_CONTENT.iter().any(|content| {
                volid[storage.len() + 1..].starts_with(&format!("{}/", content.as_str()))
            })
        {
            return Err(Error::Config(format!(
                "`{volid}` is not a Nephos-managed volume on storage `{storage}`"
            )));
        }
        if !self
            .storage_content(node, storage, None)
            .await?
            .iter()
            .any(|v| v.volid == volid)
        {
            return Ok(None);
        }
        let upid = self
            .send(
                reqwest::Method::DELETE,
                &["nodes", node, "storage", storage, "content", volid],
                &[],
                &[],
            )
            .await?;
        Ok(Some(upid_from(&upid)?))
    }
}

/// A node or storage ID: a plain name that is safe in a URL path.
fn valid_storage(name: &str, what: &str) -> Result<()> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(Error::Config(format!("invalid {what} `{name}`")))
    }
}

/// A file name for `download-url`: safe characters, no traversal, and an
/// extension Proxmox accepts for the content type.
fn valid_filename(name: &str, content: StorageContent) -> bool {
    if name.is_empty()
        || name.len() > 255
        || name.contains("..")
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '='))
    {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    content
        .extensions()
        .iter()
        .any(|ext| lower.ends_with(&format!(".{ext}")))
}

/// A volume ID (`storage:dir/name`) whose path has no traversal or separators
/// that could address another storage.
pub(crate) fn valid_volume_id(volid: &str) -> bool {
    let Some((storage, path)) = volid.split_once(':') else {
        return false;
    };
    valid_name(storage)
        && !path.is_empty()
        && path.len() <= 255
        && path.split('/').all(|seg| {
            !seg.is_empty()
                && seg != "."
                && seg != ".."
                && seg
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '='))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_are_length_checked_and_normalised() {
        let sha = Checksum::new(ChecksumAlgorithm::Sha256, &"AB".repeat(32)).unwrap();
        assert_eq!(sha.hex(), "ab".repeat(32));
        assert!(Checksum::new(ChecksumAlgorithm::Sha256, &"ab".repeat(31)).is_err());
        assert!(Checksum::new(ChecksumAlgorithm::Sha256, &"zz".repeat(32)).is_err());
    }

    #[test]
    fn download_requests_reject_bad_urls_and_names() {
        let sum = Checksum::new(ChecksumAlgorithm::Sha256, &"ab".repeat(32)).unwrap();
        let base = || {
            // TEST-NET-3: a documentation address that is neither local nor
            // private, so the SSRF guard accepts it without any lookup —
            // this test stays hermetic.
            DownloadUrlRequest::new(
                "node-1",
                "backup-nfs",
                "https://203.0.113.10/ubuntu.qcow2",
                StorageContent::Import,
                "ubuntu.qcow2",
                sum.clone(),
            )
        };
        assert!(base().validate().is_ok());
        assert_eq!(
            base().volume_id(),
            "backup-nfs:import/ubuntu.qcow2".to_owned()
        );
        for (field, value) in [
            ("url", "file:///etc/passwd"),
            ("url", "https://user:pw@example.com/x.qcow2"),
            ("filename", "x.iso"),
            ("filename", "../x.qcow2"),
            ("filename", "x qcow2"),
            ("storage", "a/b"),
            ("node", "../node"),
        ] {
            let mut req = base();
            match field {
                "url" => req.url = value.into(),
                "filename" => req.filename = value.into(),
                "storage" => req.storage = value.into(),
                _ => req.node = value.into(),
            }
            assert!(req.validate().is_err(), "{field}={value}");
        }
    }

    #[test]
    fn volume_ids_cannot_address_another_storage() {
        assert!(valid_volume_id("backup-nfs:import/x.qcow2"));
        assert!(!valid_volume_id("backup-nfs"));
        assert!(!valid_volume_id("backup-nfs:"));
        assert!(!valid_volume_id("backup-nfs:../etc/passwd"));
        assert!(!valid_volume_id("backup-nfs:import//x"));
        assert!(!valid_volume_id("a/b:import/x"));
    }
}
