//! The master key file: the versioned JSON keyring behind
//! `NEPHOS_MASTER_KEY_FILE`.
//!
//! The file format, its guarantees and rotation are documented on the
//! [module page](super); this module is the loader plus the key handle
//! [`MasterKeys`]. Format version 1 is a small JSON object:
//!
//! ```json
//! {
//!   "version": 1,
//!   "active_key_id": "2026-01",
//!   "keys": {
//!     "2026-01": "q6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6s=",
//!     "2023-06": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
//!   }
//! }
//! ```
//!
//! `keys` maps a key id to a 32-byte data key in standard padded base64;
//! `active_key_id` names the key that new writes use. Unknown fields,
//! unsupported versions, bad base64, wrong key lengths and an `active_key_id`
//! that is not in `keys` are all rejected on load.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chacha20poly1305::aead::KeyInit as _;
use chacha20poly1305::{Key, XChaCha20Poly1305};
use serde::Deserialize;
use zeroize::{Zeroize, Zeroizing};

use super::error::{Error, Result};

/// The environment variable that names the master key file.
pub const MASTER_KEY_FILE_ENV: &str = "NEPHOS_MASTER_KEY_FILE";

/// The only key-file format version this build understands.
const KEY_FILE_VERSION: u32 = 1;

/// Length of a data key, in bytes (XChaCha20-Poly1305 takes a 256-bit key).
pub(crate) const KEY_LEN: usize = 32;

/// The on-disk key file, before validation.
///
/// This type holds the base64 representation of the keys. It deliberately has
/// no `Debug` (so it cannot be logged) and each value is zeroized as soon as
/// it has been decoded.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFile {
    version: u32,
    active_key_id: String,
    keys: BTreeMap<String, String>,
}

/// One 256-bit data key.
///
/// The `Debug` implementation is redacted: it never prints the key bytes.
/// The bytes are zeroized when the key is dropped.
#[derive(Clone)]
pub(crate) struct DataKey(Zeroizing<[u8; KEY_LEN]>);

impl DataKey {
    /// Builds the AEAD cipher for this key.
    ///
    /// `chacha20poly1305`'s `zeroize` feature zeroizes the key material the
    /// cipher copies into itself when the cipher is dropped.
    pub(crate) fn cipher(&self) -> XChaCha20Poly1305 {
        // `new` copies the key into the cipher, which zeroizes its own copy on
        // drop (the `zeroize` feature of `chacha20poly1305`); the `Key` copy
        // built here is cleared right after.
        let mut key = Key::from(*self.0);
        let cipher = XChaCha20Poly1305::new(&key);
        key.zeroize();
        cipher
    }
}

impl fmt::Debug for DataKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DataKey(<redacted>)")
    }
}

/// The validated key set from a master key file: every data key by id, plus
/// the one new writes use.
///
/// Build it with [`MasterKeys::from_env`], [`MasterKeys::from_file`] or
/// [`MasterKeys::from_json`], then hand it to
/// [`SecretStore::new`](super::SecretStore::new). The `Debug` implementation
/// lists the key *ids* (safe: they are stored in the database) and never the
/// key bytes; the key material is zeroized when the handle is dropped.
#[derive(Clone)]
pub struct MasterKeys {
    active_key_id: String,
    keys: BTreeMap<String, DataKey>,
}

impl fmt::Debug for MasterKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MasterKeys")
            .field("active_key_id", &self.active_key_id)
            .field("key_ids", &self.key_ids().collect::<Vec<_>>())
            .finish()
    }
}

impl MasterKeys {
    /// Loads the key file named by [`MASTER_KEY_FILE_ENV`].
    ///
    /// The server configuration (`nephos_api::config::Config::master_key_file`)
    /// already resolves the path, including its default; prefer
    /// [`MasterKeys::from_file`] with that path when the environment is not
    /// the source of truth.
    pub fn from_env() -> Result<Self> {
        let path = std::env::var_os(MASTER_KEY_FILE_ENV).ok_or(Error::MasterKeyFileEnvMissing)?;
        Self::from_file(Path::new(&path))
    }

    /// Reads and validates the key file at `path`.
    pub fn from_file(path: &Path) -> Result<Self> {
        let bytes =
            Zeroizing::new(
                std::fs::read(path).map_err(|source| Error::MasterKeyFileRead {
                    path: path.to_path_buf(),
                    source,
                })?,
            );
        Self::from_json(&bytes)
    }

    /// Parses and validates key-file JSON (the version 1 format above).
    ///
    /// Takes the bytes rather than a path so the loader is testable without
    /// touching the filesystem and so a caller that gets the key material
    /// from somewhere else (systemd credentials, a KMS) can still use it.
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        // Keep only the parse position: `serde_json`'s own message quotes the
        // offending value, which in a mistyped file can be the key itself.
        let mut file: KeyFile =
            serde_json::from_slice(bytes).map_err(|e| Error::MasterKeyFileMalformed {
                line: e.line(),
                column: e.column(),
            })?;
        if file.version != KEY_FILE_VERSION {
            return Err(Error::MasterKeyFileVersion(file.version));
        }
        if file.active_key_id.is_empty() {
            return Err(Error::NoActiveKey);
        }

        let mut keys = BTreeMap::new();
        for (key_id, encoded) in std::mem::take(&mut file.keys) {
            let mut encoded = encoded;
            // The decoder's own error names the offending symbol's byte, so
            // only the key id is kept.
            let decoded = BASE64
                .decode(encoded.as_bytes())
                .map_err(|_| Error::KeyNotBase64 {
                    key_id: key_id.clone(),
                });
            // The base64 form is as sensitive as the key itself; clear it
            // whether or not decoding succeeded.
            encoded.zeroize();
            let decoded = Zeroizing::new(decoded?);
            if decoded.len() != KEY_LEN {
                return Err(Error::KeyWrongLength {
                    key_id,
                    len: decoded.len(),
                });
            }
            let mut key = Zeroizing::new([0u8; KEY_LEN]);
            key.copy_from_slice(&decoded);
            keys.insert(key_id, DataKey(key));
        }

        if !keys.contains_key(&file.active_key_id) {
            return Err(Error::UnknownKeyId(file.active_key_id));
        }
        Ok(Self {
            active_key_id: file.active_key_id,
            keys,
        })
    }

    /// The id of the key new writes use.
    pub fn active_key_id(&self) -> &str {
        &self.active_key_id
    }

    /// The key new writes use.
    pub(crate) fn active(&self) -> Result<(&str, &DataKey)> {
        self.get(&self.active_key_id)
            .map(|key| (self.active_key_id.as_str(), key))
    }

    /// Looks a key up by the id stored in a row.
    pub(crate) fn get(&self, key_id: &str) -> Result<&DataKey> {
        self.keys
            .get(key_id)
            .ok_or_else(|| Error::UnknownKeyId(key_id.to_owned()))
    }

    /// Every key id in the file, for diagnostics.
    pub(crate) fn key_ids(&self) -> impl Iterator<Item = &str> {
        self.keys.keys().map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(bytes: &[u8]) -> String {
        BASE64.encode(bytes)
    }

    /// A version 1 key file with keys `k1` and `k2`, `k1` active.
    fn sample_json() -> String {
        format!(
            r#"{{"version": 1, "active_key_id": "k1",
                "keys": {{"k1": "{}", "k2": "{}"}}}}"#,
            encode(&[0xAB; KEY_LEN]),
            encode(&[0x01; KEY_LEN])
        )
    }

    #[test]
    fn parses_a_version_1_file() {
        let keys = MasterKeys::from_json(sample_json().as_bytes()).expect("valid key file");
        assert_eq!(keys.active_key_id(), "k1");
        assert_eq!(keys.key_ids().collect::<Vec<_>>(), ["k1", "k2"]);
        assert!(keys.get("k1").is_ok());
        assert!(keys.get("k2").is_ok());
        assert!(matches!(keys.get("nope"), Err(Error::UnknownKeyId(id)) if id == "nope"));
    }

    #[test]
    fn rejects_an_unsupported_version() {
        let json = r#"{"version": 2, "active_key_id": "k1", "keys": {"k1": "AAAA"}}"#;
        assert!(matches!(
            MasterKeys::from_json(json.as_bytes()),
            Err(Error::MasterKeyFileVersion(2))
        ));
    }

    #[test]
    fn rejects_malformed_json_and_unknown_fields() {
        assert!(matches!(
            MasterKeys::from_json(b"not json"),
            Err(Error::MasterKeyFileMalformed { .. })
        ));
        let json = r#"{"version": 1, "active_key_id": "k1", "keys": {}, "extra": true}"#;
        assert!(matches!(
            MasterKeys::from_json(json.as_bytes()),
            Err(Error::MasterKeyFileMalformed { .. })
        ));
    }

    #[test]
    fn rejects_an_empty_active_key_id() {
        let json = r#"{"version": 1, "active_key_id": "", "keys": {"": "AAAA"}}"#;
        assert!(matches!(
            MasterKeys::from_json(json.as_bytes()),
            Err(Error::NoActiveKey)
        ));
    }

    #[test]
    fn rejects_an_active_key_id_that_is_not_in_the_file() {
        let json = format!(
            r#"{{"version": 1, "active_key_id": "k9", "keys": {{"k1": "{}"}}}}"#,
            encode(&[0x02; KEY_LEN])
        );
        assert!(matches!(
            MasterKeys::from_json(json.as_bytes()),
            Err(Error::UnknownKeyId(id)) if id == "k9"
        ));
    }

    #[test]
    fn rejects_a_key_that_is_not_base64_or_has_the_wrong_length() {
        let json = r#"{"version": 1, "active_key_id": "k1", "keys": {"k1": "not base64!!"}}"#;
        assert!(matches!(
            MasterKeys::from_json(json.as_bytes()),
            Err(Error::KeyNotBase64 { key_id }) if key_id == "k1"
        ));

        // 16 bytes, not 32.
        let json = format!(
            r#"{{"version": 1, "active_key_id": "k1", "keys": {{"k1": "{}"}}}}"#,
            encode(&[0x02; KEY_LEN / 2])
        );
        assert!(matches!(
            MasterKeys::from_json(json.as_bytes()),
            Err(Error::KeyWrongLength { key_id, len: 16 }) if key_id == "k1"
        ));
    }

    #[test]
    fn a_missing_file_is_a_read_error() {
        let path = std::path::Path::new("/nonexistent/nephos/master.key");
        match MasterKeys::from_file(path) {
            Err(Error::MasterKeyFileRead { path: reported, .. }) => {
                assert_eq!(reported, path, "the error names the path it tried");
            }
            other => panic!("expected a read error, got {other:?}"),
        }
    }

    /// A base64 data key pasted into the wrong JSON field must not reach the
    /// error: `serde_json`'s own message quotes the offending value, so the
    /// loader keeps only the parse position.
    #[test]
    fn a_key_pasted_into_the_wrong_field_is_not_echoed() {
        let pasted = encode(&[0xAB; KEY_LEN]);
        for json in [
            // A bare key where the `keys` map belongs (a realistic typo).
            format!(r#"{{"version": 1, "active_key_id": "k1", "keys": "{pasted}"}}"#),
            // A bare key where the format version belongs.
            format!(r#"{{"version": "{pasted}", "active_key_id": "k1", "keys": {{}}}}"#),
        ] {
            let err = MasterKeys::from_json(json.as_bytes()).expect_err("must not parse");
            assert!(matches!(err, Error::MasterKeyFileMalformed { .. }));
            let rendered = format!("{err} / {err:?}");
            assert!(!rendered.contains(&pasted), "the key is echoed: {rendered}");
            assert!(
                !rendered.contains("oq6u"),
                "a key fragment is echoed: {rendered}"
            );
            assert!(
                !rendered.contains("q6ur"),
                "a key prefix is echoed: {rendered}"
            );
            assert!(
                !rendered.contains("171"),
                "raw key bytes are echoed: {rendered}"
            );
        }
    }

    /// The base64 decoder's message names the offending symbol's byte value
    /// (`Invalid symbol 33, offset 43`), so the loader must not forward it.
    #[test]
    fn a_bad_base64_key_value_is_not_echoed() {
        let pasted = encode(&[0xAB; KEY_LEN]);
        // Same key, last symbol replaced: the raw decoder error would print
        // the symbol's byte value (33 for `!`).
        let bad = format!("{}!", &pasted[..KEY_LEN + 11]);
        let json = format!(r#"{{"version": 1, "active_key_id": "k1", "keys": {{"k1": "{bad}"}}}}"#);
        let err = MasterKeys::from_json(json.as_bytes()).expect_err("bad base64");
        assert_eq!(err.to_string(), r#"master key "k1" is not valid base64"#);
        let rendered = format!("{err} / {err:?}");
        assert!(!rendered.contains(&bad), "the key is echoed: {rendered}");
        assert!(
            !rendered.contains("Invalid symbol"),
            "the decoder message leaked: {rendered}"
        );
        assert!(!rendered.contains("33"), "a key byte is echoed: {rendered}");
    }

    #[test]
    fn debug_never_prints_the_key_material() {
        let keys = MasterKeys::from_json(sample_json().as_bytes()).expect("valid key file");
        let debug = format!("{keys:?}");
        assert!(
            debug.contains("k1") && debug.contains("k2"),
            "ids are shown"
        );
        assert!(!debug.contains("q6ur"), "no base64 key material: {debug}");
        assert!(!debug.contains("AB"), "no key bytes: {debug}");
        assert!(!debug.contains("171"), "no decimal key bytes: {debug}");
        assert_eq!(
            format!("{:?}", keys.active().expect("active key").1),
            "DataKey(<redacted>)"
        );
    }
}
