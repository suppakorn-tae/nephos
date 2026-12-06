//! Errors for the secrets module.
//!
//! The messages are deliberately free of key material and plaintext: an
//! error may end up in a log or an audit trail, so it only ever names the
//! *key id* (not the key) and the secret id (not its value).

use thiserror::Error;

use super::store::SecretId;

/// A failure while loading a key, encrypting or decrypting a secret, or
/// reading or writing the `secrets` table.
#[derive(Debug, Error)]
pub enum Error {
    /// `NEPHOS_MASTER_KEY_FILE` is not set in the environment.
    #[error("NEPHOS_MASTER_KEY_FILE is not set; the server cannot encrypt secrets")]
    MasterKeyFileEnvMissing,

    /// The master key file could not be read.
    #[error("master key file {path} could not be read: {source}")]
    MasterKeyFileRead {
        /// The configured path (never the contents).
        path: std::path::PathBuf,
        /// The I/O error.
        source: std::io::Error,
    },

    /// The master key file is not valid JSON in the version 1 format.
    ///
    /// Only the parse position is kept: `serde_json`'s own message quotes the
    /// offending value, which in a mistyped file can be the key itself.
    #[error("master key file is not valid JSON (version 1 format) at line {line}, column {column}")]
    MasterKeyFileMalformed {
        /// 1-based line of the first parse error.
        line: usize,
        /// 1-based column of the first parse error.
        column: usize,
    },

    /// The master key file declares a format version this build cannot use.
    #[error("master key file version {0} is not supported (this build reads version 1)")]
    MasterKeyFileVersion(u32),

    /// No key is marked as active, so new writes have nothing to encrypt with.
    #[error("master key file has no active key id")]
    NoActiveKey,

    /// A key value is not valid standard base64.
    ///
    /// The decoder's own message names the offending symbol's byte value, so
    /// only the key id is kept.
    #[error("master key {key_id:?} is not valid base64")]
    KeyNotBase64 {
        /// The key id the bad value belongs to (never the key).
        key_id: String,
    },

    /// A key does not decode to a 256-bit value.
    #[error("master key {key_id:?} is {len} bytes, expected 32")]
    KeyWrongLength {
        /// The key id the bad value belongs to.
        key_id: String,
        /// The decoded length, in bytes.
        len: usize,
    },

    /// A row names a key id that the key file does not contain.
    #[error("master key id {0:?} is unknown (was the key file rotated or replaced?)")]
    UnknownKeyId(String),

    /// AEAD encryption failed (the plaintext or the purpose is too large).
    #[error("secret encryption failed")]
    EncryptFailed,

    /// AEAD decryption failed: wrong key, tampered ciphertext, or a changed
    /// purpose. The variants are deliberately not distinguished, so the error
    /// gives an attacker no oracle.
    #[error("secret decryption failed (wrong key, tampered ciphertext or changed purpose)")]
    DecryptFailed,

    /// The `nonce` column is not the 24 bytes XChaCha20-Poly1305 requires.
    #[error("secret nonce is {len} bytes, expected 24")]
    NonceWrongLength {
        /// The length found in the row.
        len: usize,
    },

    /// The requested secret row does not exist.
    #[error("secret {0} was not found")]
    NotFound(SecretId),

    /// The system random number generator failed.
    #[error("the system random number generator failed: {0}")]
    Random(String),

    /// A database query failed.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
}

/// `Result` with the secrets error attached.
pub type Result<T> = std::result::Result<T, Error>;
