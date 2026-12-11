//! Tests for the secrets store: round-trips, key rotation, failure modes and redaction.

use base64::Engine as _;

use super::*;
use crate::{Database, TestDatabase};

/// Key bytes used by the "right key" store. Distinct from the "wrong key"
/// store below, so a mix-up is a decryption failure.
const RIGHT_KEY: [u8; 32] = [0xAB; 32];
const WRONG_KEY: [u8; 32] = [0xCD; 32];

fn key_file(active_key_id: &str, keys: &[(&str, [u8; 32])]) -> String {
    let keys: Vec<String> = keys
        .iter()
        .map(|(id, key)| {
            format!(
                r#""{id}": "{}""#,
                base64::engine::general_purpose::STANDARD.encode(key)
            )
        })
        .collect();
    format!(
        r#"{{"version": 1, "active_key_id": "{active_key_id}", "keys": {{{}}}}}"#,
        keys.join(", ")
    )
}

/// A store with key `k1` active and `k2` also present, both usable.
fn sample_store() -> SecretStore {
    let json = key_file("k1", &[("k1", RIGHT_KEY), ("k2", [0x11; 32])]);
    SecretStore::from_json(json.as_bytes()).expect("test key file")
}

/// A fresh, migrated database; `None` (with a printed reason) when no test
/// Postgres is reachable.
async fn fresh() -> Option<(TestDatabase, Database)> {
    let test = match TestDatabase::new().await {
        Ok(test) => test,
        Err(e) => {
            eprintln!("nephos-store::secrets: no test Postgres (set NEPHOS_TEST_ADMIN_URL): {e}");
            return None;
        }
    };
    let db = match Database::connect(test.url()).await {
        Ok(db) => db,
        Err(e) => {
            eprintln!("nephos-store::secrets: cannot connect to the test database: {e}");
            return None;
        }
    };
    Some((test, db))
}

/// Reads the raw columns of one row, bypassing decryption:
/// `(purpose, key_id, nonce, ciphertext, rotated)`.
async fn row(pool: &PgPool, id: SecretId) -> Option<(String, String, Vec<u8>, Vec<u8>, bool)> {
    sqlx::query_as(
        "SELECT purpose, key_id, nonce, ciphertext, rotated_at IS NOT NULL \
         FROM secrets WHERE id = $1",
    )
    .bind(id.as_uuid())
    .fetch_optional(pool)
    .await
    .expect("read secrets row")
}

#[tokio::test]
async fn put_then_get_round_trips_and_stores_only_ciphertext() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let store = sample_store();
    let plaintext = b"pve-token-secret: super-secret-value";

    let id = store
        .put(db.pool(), "pve_token", plaintext)
        .await
        .expect("put");
    let (purpose, key_id, nonce, ciphertext, rotated) =
        row(db.pool(), id).await.expect("row exists");

    assert_eq!(purpose, "pve_token");
    assert_eq!(key_id, "k1", "new writes use the active key");
    assert_eq!(nonce.len(), 24, "nonce is 24 bytes for XChaCha20");
    assert_ne!(
        ciphertext, plaintext,
        "the row holds ciphertext, not plaintext"
    );
    assert!(
        !ciphertext.windows(plaintext.len()).any(|w| w == plaintext),
        "the plaintext does not appear inside the ciphertext"
    );
    assert!(!rotated, "a new row has not been rotated");

    let got = store.get(db.pool(), id).await.expect("get");
    assert_eq!(got.expose(), plaintext);
    assert_ne!(got.expose(), ciphertext);
}

#[tokio::test]
async fn empty_and_unicode_values_round_trip() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let store = sample_store();
    for plaintext in ["", "🔐 не секрет?", "a\nb\tc\0d"] {
        let id = store
            .put(db.pool(), "oidc", plaintext.as_bytes())
            .await
            .expect("put");
        let got = store.get(db.pool(), id).await.expect("get");
        assert_eq!(got.expose(), plaintext.as_bytes());
    }
}

#[tokio::test]
async fn wrong_key_fails_to_decrypt() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let writer = sample_store();
    let id = writer
        .put(db.pool(), "cf_token", b"cloudflare-api-token")
        .await
        .expect("put");

    // Same key id, different key material: what a swapped or mistyped key
    // file looks like.
    let wrong = SecretStore::from_json(key_file("k1", &[("k1", WRONG_KEY)]).as_bytes())
        .expect("wrong key file");
    assert!(matches!(
        wrong.get(db.pool(), id).await,
        Err(Error::DecryptFailed)
    ));
}

#[tokio::test]
async fn tampered_ciphertext_fails_to_decrypt() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let store = sample_store();
    let id = store
        .put(db.pool(), "totp", b"otpauth://totp/x")
        .await
        .expect("put");

    let (_, _, _, mut ciphertext, _) = row(db.pool(), id).await.expect("row");
    ciphertext[0] ^= 0xFF;
    sqlx::query("UPDATE secrets SET ciphertext = $2 WHERE id = $1")
        .bind(id.as_uuid())
        .bind(&ciphertext)
        .execute(db.pool())
        .await
        .expect("tamper");

    assert!(matches!(
        store.get(db.pool(), id).await,
        Err(Error::DecryptFailed)
    ));
}

#[tokio::test]
async fn changed_purpose_fails_to_decrypt() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let store = sample_store();
    let id = store
        .put(db.pool(), "pve_token", b"secret")
        .await
        .expect("put");

    // `purpose` is the AAD: re-labelling a row must not decrypt.
    sqlx::query("UPDATE secrets SET purpose = 'cf_token' WHERE id = $1")
        .bind(id.as_uuid())
        .execute(db.pool())
        .await
        .expect("re-label");
    assert!(matches!(
        store.get(db.pool(), id).await,
        Err(Error::DecryptFailed)
    ));
}

#[tokio::test]
async fn unknown_key_id_is_a_clear_error() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let store = sample_store();
    let id = store.put(db.pool(), "totp", b"secret").await.expect("put");

    sqlx::query("UPDATE secrets SET key_id = '2023-06' WHERE id = $1")
        .bind(id.as_uuid())
        .execute(db.pool())
        .await
        .expect("retire key id");
    match store.get(db.pool(), id).await {
        Err(Error::UnknownKeyId(key_id)) => assert_eq!(key_id, "2023-06"),
        other => panic!("expected UnknownKeyId, got {other:?}"),
    }
}

#[tokio::test]
async fn nonce_is_24_bytes_and_unique_across_writes() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let store = sample_store();
    let mut nonces = std::collections::HashSet::new();
    for _ in 0..8 {
        let id = store
            .put(db.pool(), "pve_token", b"same value")
            .await
            .expect("put");
        let (_, _, nonce, _, _) = row(db.pool(), id).await.expect("row");
        assert_eq!(nonce.len(), NONCE_LEN);
        assert!(nonces.insert(nonce), "every write gets a fresh nonce");
    }
}

#[tokio::test]
async fn malformed_nonce_length_is_rejected() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let store = sample_store();
    let id = store.put(db.pool(), "totp", b"secret").await.expect("put");

    // The table's check constraint forbids this, so disable it for the
    // duration of the test: proves the module also validates the length.
    sqlx::query("ALTER TABLE secrets DROP CONSTRAINT secrets_nonce_check")
        .execute(db.pool())
        .await
        .expect("drop check constraint");
    sqlx::query("UPDATE secrets SET nonce = $2 WHERE id = $1")
        .bind(id.as_uuid())
        .bind(vec![0u8; 12])
        .execute(db.pool())
        .await
        .expect("shorten nonce");
    assert!(matches!(
        store.get(db.pool(), id).await,
        Err(Error::NonceWrongLength { len: 12 })
    ));
}

#[tokio::test]
async fn replace_re_encrypts_and_sets_rotated_at() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let store = sample_store();
    let id = store
        .put(db.pool(), "pve_token", b"old-value")
        .await
        .expect("put");
    let (_, _, old_nonce, old_ciphertext, _) = row(db.pool(), id).await.expect("row");

    store
        .replace(db.pool(), id, b"new-value")
        .await
        .expect("replace");
    let (_, key_id, nonce, ciphertext, rotated) = row(db.pool(), id).await.expect("row");

    assert_eq!(key_id, "k1");
    assert_ne!(nonce, old_nonce, "replace draws a fresh nonce");
    assert_ne!(ciphertext, old_ciphertext, "replace re-encrypts");
    assert!(rotated, "replace stamps rotated_at");
    let got = store.get(db.pool(), id).await.expect("get");
    assert_eq!(got.expose(), b"new-value");

    // Retry safety: replacing again with the same value still reads back.
    store
        .replace(db.pool(), id, b"new-value")
        .await
        .expect("replace again");
    assert_eq!(
        store.get(db.pool(), id).await.expect("get").expose(),
        b"new-value"
    );
}

#[tokio::test]
async fn replace_moves_a_row_to_the_active_key() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    // An "old" key file: only k2 is available and active.
    let old_store = SecretStore::from_json(key_file("k2", &[("k2", [0x11; 32])]).as_bytes())
        .expect("old key file");
    let id = old_store
        .put(db.pool(), "oidc", b"client-secret")
        .await
        .expect("put under k2");

    // Rotation: k1 becomes active, k2 is kept for reads.
    let new_store = sample_store(); // k1 active, k2 present
    assert_eq!(new_store.active_key_id(), "k1");
    assert_eq!(
        new_store
            .get(db.pool(), id)
            .await
            .expect("old rows still read")
            .expose(),
        b"client-secret"
    );

    new_store
        .replace(db.pool(), id, b"client-secret")
        .await
        .expect("re-encrypt under k1");
    let (_, key_id, _, _, rotated) = row(db.pool(), id).await.expect("row");
    assert_eq!(key_id, "k1", "the row moved to the active key");
    assert!(rotated);

    // With k2 gone the row still reads: it no longer needs the old key.
    let only_k1 =
        SecretStore::from_json(key_file("k1", &[("k1", RIGHT_KEY)]).as_bytes()).expect("only k1");
    assert_eq!(
        only_k1
            .get(db.pool(), id)
            .await
            .expect("get under k1")
            .expose(),
        b"client-secret"
    );
}

#[tokio::test]
async fn delete_removes_the_row_and_is_idempotent() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let store = sample_store();
    let id = store.put(db.pool(), "totp", b"secret").await.expect("put");

    store.delete(db.pool(), id).await.expect("delete");
    assert!(row(db.pool(), id).await.is_none(), "row is gone");
    assert!(matches!(
        store.get(db.pool(), id).await,
        Err(Error::NotFound(missing)) if missing == id
    ));

    // Retry safety (ARC-03): the desired state already holds.
    store
        .delete(db.pool(), id)
        .await
        .expect("delete is idempotent");
}

#[tokio::test]
async fn missing_rows_report_not_found() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let store = sample_store();
    let absent = SecretId::from_uuid(Uuid::now_v7());

    match store.get(db.pool(), absent).await {
        Err(Error::NotFound(id)) => assert_eq!(id, absent),
        other => panic!("expected NotFound from get, got {other:?}"),
    }
    match store.replace(db.pool(), absent, b"x").await {
        Err(Error::NotFound(id)) => assert_eq!(id, absent),
        other => panic!("expected NotFound from replace, got {other:?}"),
    }
}

#[tokio::test]
async fn debug_output_never_contains_plaintext_or_key_material() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let store = sample_store();
    let plaintext = b"the-plaintext-must-never-be-logged";
    let id = store
        .put(db.pool(), "cf_token", plaintext)
        .await
        .expect("put");
    let got = store.get(db.pool(), id).await.expect("get");

    let key_base64 = base64::engine::general_purpose::STANDARD.encode(RIGHT_KEY);
    let debug = format!("{store:?}");
    assert!(debug.contains("k1"), "key ids are fine to log: {debug}");
    assert!(!debug.contains(&key_base64), "no key material: {debug}");
    assert!(
        !debug.contains(&format!("{RIGHT_KEY:?}")),
        "no key bytes: {debug}"
    );

    let debug = format!("{got:?}");
    assert_eq!(debug, "Plaintext(<redacted>)");
    assert!(
        !debug.contains("the-plaintext-must-never-be-logged"),
        "no plaintext in Debug: {debug}"
    );

    // The id is not a secret, so it prints normally.
    assert_eq!(format!("{id}"), id.as_uuid().to_string());
    assert!(!format!("{id:?}").contains("the-plaintext-must-never-be-logged"));

    // The error path is redacted too.
    let wrong = SecretStore::from_json(key_file("k1", &[("k1", WRONG_KEY)]).as_bytes())
        .expect("wrong key file");
    let err = wrong.get(db.pool(), id).await.expect_err("wrong key");
    let debug = format!("{err:?} {err}");
    assert!(!debug.contains("the-plaintext-must-never-be-logged"));
    assert!(!debug.contains(&key_base64));
}

#[tokio::test]
async fn transactional_secret_round_trip() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let store = sample_store();
    let plaintext = b"otpauth://totp/Nephos:alice?secret=JBSWY3DPEHPK3PXP";
    let mut tx = db.pool().begin().await.expect("begin");

    // Uncommitted: readable through the same transaction …
    let id = store
        .put_in_tx(&mut tx, "totp", plaintext)
        .await
        .expect("put_in_tx");
    let got = store.get_in_tx(&mut tx, id).await.expect("get_in_tx");
    assert_eq!(got.expose(), plaintext);

    // … but invisible to the pool, whose convention for an absent row is
    // `Error::NotFound`.
    assert!(
        row(db.pool(), id).await.is_none(),
        "invisible before commit"
    );
    assert!(matches!(
        store.get(db.pool(), id).await,
        Err(Error::NotFound(missing)) if missing == id
    ));

    // Ciphertext at rest inside the transaction (schema columns: purpose,
    // key_id, nonce, ciphertext): the encrypted form only, never plaintext.
    let raw: (String, String, Vec<u8>, Vec<u8>) =
        sqlx::query_as("SELECT purpose, key_id, nonce, ciphertext FROM secrets WHERE id = $1")
            .bind(id.as_uuid())
            .fetch_one(&mut *tx)
            .await
            .expect("raw row inside the tx");
    let (purpose, key_id, nonce, ciphertext) = raw;
    assert_eq!(purpose, "totp");
    assert_eq!(key_id, "k1", "the write used the active key");
    assert_eq!(nonce.len(), NONCE_LEN);
    assert!(
        !ciphertext.windows(plaintext.len()).any(|w| w == plaintext),
        "the plaintext does not appear inside the ciphertext"
    );

    // A second write of the same plaintext: a fresh id and a fresh nonce.
    let id2 = store
        .put_in_tx(&mut tx, "totp", plaintext)
        .await
        .expect("second put_in_tx");
    let raw2: (String, String, Vec<u8>, Vec<u8>) =
        sqlx::query_as("SELECT purpose, key_id, nonce, ciphertext FROM secrets WHERE id = $1")
            .bind(id2.as_uuid())
            .fetch_one(&mut *tx)
            .await
            .expect("second raw row");
    assert_ne!(id2, id);
    assert_ne!(raw2.2, nonce, "every write draws a fresh nonce");
    assert_ne!(raw2.3, ciphertext, "every write re-encrypts");

    // Commit: both rows decrypt through the pool.
    tx.commit().await.expect("commit");
    for id in [id, id2] {
        let got = store.get(db.pool(), id).await.expect("get after commit");
        assert_eq!(got.expose(), plaintext);
    }

    // Rollback: a later transaction's write leaves no trace.
    let mut tx2 = db.pool().begin().await.expect("begin tx2");
    let id3 = store
        .put_in_tx(&mut tx2, "totp", plaintext)
        .await
        .expect("put_in_tx in tx2");
    assert!(
        row(db.pool(), id3).await.is_none(),
        "invisible before rollback"
    );
    tx2.rollback().await.expect("rollback");
    assert!(
        row(db.pool(), id3).await.is_none(),
        "rollback removed the row"
    );
    assert!(matches!(
        store.get(db.pool(), id3).await,
        Err(Error::NotFound(missing)) if missing == id3
    ));
}

#[tokio::test]
async fn transactional_secret_fails_closed() {
    let Some((_test, db)) = fresh().await else {
        return;
    };
    let store = sample_store();
    let plaintext = b"otpauth://totp/Nephos:alice?secret=JBSWY3DPEHPK3PXP";
    let mut tx = db.pool().begin().await.expect("begin");
    let id = store
        .put_in_tx(&mut tx, "totp", plaintext)
        .await
        .expect("put_in_tx");

    // Missing key: the row names `k1`, but the reader's key file does not
    // contain it. A key file cannot load without its active key, so this is
    // the faithful in-process simulation of a missing master key: the row's
    // key lookup fails — with the store's existing variant — before any
    // decryption is attempted.
    let without_k1 = SecretStore::from_json(key_file("k2", &[("k2", [0x11; 32])]).as_bytes())
        .expect("key file without k1");
    let err = without_k1
        .get_in_tx(&mut tx, id)
        .await
        .expect_err("a missing key must fail closed");
    match &err {
        Error::UnknownKeyId(key_id) => assert_eq!(key_id, "k1"),
        other => panic!("expected UnknownKeyId, got {other:?}"),
    }
    let rendered = format!("{err:?} {err}");
    assert!(
        !rendered.contains("otpauth"),
        "no plaintext in the error: {rendered}"
    );

    // Damaged ciphertext: tamper with the row inside the same transaction
    // (the uncommitted row is visible only to this transaction), then read
    // it back through the transaction.
    let raw: (Vec<u8>,) = sqlx::query_as("SELECT ciphertext FROM secrets WHERE id = $1")
        .bind(id.as_uuid())
        .fetch_one(&mut *tx)
        .await
        .expect("raw ciphertext");
    let mut damaged = raw.0;
    damaged[0] ^= 0xFF;
    sqlx::query("UPDATE secrets SET ciphertext = $2 WHERE id = $1")
        .bind(id.as_uuid())
        .bind(&damaged)
        .execute(&mut *tx)
        .await
        .expect("tamper");
    let err = store
        .get_in_tx(&mut tx, id)
        .await
        .expect_err("a damaged ciphertext must fail closed");
    assert!(
        matches!(err, Error::DecryptFailed),
        "expected DecryptFailed, got {err:?}"
    );
    let rendered = format!("{err:?} {err}");
    assert!(
        !rendered.contains("otpauth"),
        "no plaintext in the error: {rendered}"
    );

    // The failed reads left the transaction usable; roll it back so the
    // damaged row never lands.
    tx.rollback().await.expect("rollback");
    assert!(row(db.pool(), id).await.is_none());
}
