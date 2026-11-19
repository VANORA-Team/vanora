//! Feishu request signing and encrypted callback decryption.
//!
//! Feishu signs every callback request with
//! `sha256(timestamp + nonce + encrypt_key + body)` when an encrypt key is
//! configured, and wraps the payload of an encrypted callback in a
//! base64 AES-256-CBC envelope whose key is the base64-decoded encrypt key and
//! whose IV is the first 16 bytes of the envelope.

use aes::Aes256;
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use cbc::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use sha2::{Digest, Sha256};

/// Maximum accepted difference between the callback timestamp and local time.
pub const MAX_SKEW_SECS: u64 = 300;
/// Length in bytes of the AES-256 key an encrypt key decodes to.
const KEY_LEN: usize = 32;
/// Length in bytes of the CBC initialization vector prefixed to the ciphertext.
const IV_LEN: usize = 16;
/// Length in bytes of one AES block.
const BLOCK_LEN: usize = 16;

type Aes256CbcDecryptor = cbc::Decryptor<Aes256>;

/// The signature Feishu sends in `X-Lark-Signature`.
pub fn signature(encrypt_key: &str, timestamp: &str, nonce: &str, body: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(timestamp.as_bytes());
    hasher.update(nonce.as_bytes());
    hasher.update(encrypt_key.as_bytes());
    hasher.update(body);
    to_hex(&hasher.finalize())
}

/// Whether `signature` was produced for this timestamp, nonce, and body.
pub fn verify(
    encrypt_key: &str,
    timestamp: &str,
    nonce: &str,
    body: &[u8],
    signature: &str,
) -> bool {
    let expected = self::signature(encrypt_key, timestamp, nonce, body);
    constant_time_eq(expected.as_bytes(), signature.trim().as_bytes())
}

/// Decrypt the `encrypt` field of a callback envelope.
pub fn decrypt(encrypt_key: &str, encrypted: &str) -> Result<Vec<u8>> {
    let key = STANDARD
        .decode(encrypt_key.trim())
        .context("FEISHU_ENCRYPT_KEY is not valid base64")?;
    if key.len() != KEY_LEN {
        bail!(
            "FEISHU_ENCRYPT_KEY must decode to {KEY_LEN} bytes for AES-256, not {}",
            key.len()
        );
    }
    let envelope = STANDARD
        .decode(encrypted.trim())
        .context("encrypted Feishu callback body is not valid base64")?;
    if envelope.len() <= IV_LEN {
        bail!(
            "encrypted Feishu callback body is {} bytes, too short to hold an IV",
            envelope.len()
        );
    }
    let (iv, ciphertext) = envelope.split_at(IV_LEN);
    if ciphertext.len() % BLOCK_LEN != 0 {
        bail!(
            "encrypted Feishu callback body is {} bytes after the IV, not a whole number of AES blocks",
            ciphertext.len()
        );
    }
    let mut buffer = ciphertext.to_vec();
    let plaintext_len = Aes256CbcDecryptor::new_from_slices(&key, iv)
        .map_err(|_| anyhow!("build the AES-256-CBC decryptor"))?
        .decrypt_padded::<Pkcs7>(&mut buffer)
        .map_err(|_| anyhow!("decrypt Feishu callback body: invalid PKCS#7 padding"))?
        .len();
    buffer.truncate(plaintext_len);
    Ok(buffer)
}

/// Whether a callback timestamp is close enough to local time to reject
/// replays.
pub fn timestamp_is_fresh(timestamp: &str, now_secs: u64) -> bool {
    let Ok(timestamp) = timestamp.parse::<u64>() else {
        return false;
    };
    now_secs.abs_diff(timestamp) <= MAX_SKEW_SECS
}

/// Seconds since the Unix epoch.
pub fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

fn to_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// Whether two byte strings are equal, without leaking the first difference.
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

#[cfg(test)]
mod tests {
    use aes::cipher::{BlockModeEncrypt, KeyIvInit};
    use base64::engine::general_purpose::STANDARD;

    use super::*;

    const FIXTURE_KEY_B64: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const FIXTURE_IV: [u8; 16] = [
        0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e,
        0x1f,
    ];
    const FIXTURE_PLAINTEXT: &str = r#"{"encrypt":"fixture","schema":"2.0","challenge":"fixed"}"#;
    /// Produced from the same key, IV, and plaintext with an independent
    /// AES-256-CBC/PKCS#7 implementation.
    const FIXTURE_ENVELOPE: &str = "EBESExQVFhcYGRobHB0eH2XsvN1hujIRx2DKVhVJibvoSAQOPP9XLXCCWVDo9M4/AUItToGcJ3bO1tKSBeNigEZC7Cj8I+cyta8sjlzFM18=";

    fn encrypt(encrypt_key_b64: &str, iv: &[u8], plaintext: &[u8]) -> String {
        type Aes256CbcEncryptor = cbc::Encryptor<Aes256>;
        let key = STANDARD.decode(encrypt_key_b64).expect("fixture key");
        let mut buffer = vec![0u8; plaintext.len() + BLOCK_LEN];
        buffer[..plaintext.len()].copy_from_slice(plaintext);
        let ciphertext = Aes256CbcEncryptor::new_from_slices(&key, iv)
            .expect("key and IV lengths")
            .encrypt_padded::<Pkcs7>(&mut buffer, plaintext.len())
            .expect("padded encryption")
            .to_vec();
        let mut envelope = iv.to_vec();
        envelope.extend_from_slice(&ciphertext);
        STANDARD.encode(envelope)
    }

    #[test]
    fn signature_matches_the_reference_digest() {
        let body = br#"{"type":"url_verification","challenge":"abc"}"#;
        assert_eq!(
            signature("test-key", "1700000000", "nonce", body),
            "f1077961de3024945355b44471cee0247c443053e0a2c81c9f483e50c1f2aebd"
        );
    }

    #[test]
    fn verification_accepts_the_matching_signature_only() {
        let body = b"{}";
        let signature = signature("test-key", "1700000000", "nonce", body);
        assert!(verify("test-key", "1700000000", "nonce", body, &signature));
        assert!(verify(
            "test-key",
            "1700000000",
            "nonce",
            body,
            &format!("  {signature}\n")
        ));
        assert!(!verify("test-key", "1700000001", "nonce", body, &signature));
        assert!(!verify("test-key", "1700000000", "other", body, &signature));
        assert!(!verify(
            "other-key",
            "1700000000",
            "nonce",
            body,
            &signature
        ));
        assert!(!verify(
            "test-key",
            "1700000000",
            "nonce",
            b"{\"a\":1}",
            &signature
        ));
        assert!(!verify("test-key", "1700000000", "nonce", body, ""));
    }

    #[test]
    fn decryption_unwraps_a_known_envelope() {
        let plaintext = decrypt(FIXTURE_KEY_B64, FIXTURE_ENVELOPE).expect("decrypt");
        assert_eq!(
            String::from_utf8(plaintext).expect("utf-8"),
            FIXTURE_PLAINTEXT
        );
    }

    #[test]
    fn decryption_round_trips_a_fresh_envelope() {
        let envelope = encrypt(
            FIXTURE_KEY_B64,
            &FIXTURE_IV,
            br#"{"challenge":"round-trip"}"#,
        );
        let plaintext = decrypt(FIXTURE_KEY_B64, &envelope).expect("decrypt");
        assert_eq!(plaintext, br#"{"challenge":"round-trip"}"#);
    }

    #[test]
    fn decryption_rejects_malformed_envelopes() {
        let error = decrypt("not base64", FIXTURE_ENVELOPE).expect_err("key");
        assert!(error.to_string().contains("FEISHU_ENCRYPT_KEY"));

        let short_key = STANDARD.encode([0u8; 16]);
        let error = decrypt(&short_key, FIXTURE_ENVELOPE).expect_err("key length");
        assert!(error.to_string().contains("AES-256"));

        let error = decrypt(FIXTURE_KEY_B64, "!!!").expect_err("body");
        assert!(error.to_string().contains("base64"));

        let error = decrypt(FIXTURE_KEY_B64, &STANDARD.encode([0u8; 8])).expect_err("iv");
        assert!(error.to_string().contains("too short"));

        let mut misaligned = FIXTURE_IV.to_vec();
        misaligned.extend_from_slice(&[0u8; 5]);
        let error = decrypt(FIXTURE_KEY_B64, &STANDARD.encode(misaligned)).expect_err("blocks");
        assert!(error.to_string().contains("AES blocks"));

        let mut corrupt = STANDARD
            .decode(encrypt(FIXTURE_KEY_B64, &FIXTURE_IV, b"{}"))
            .expect("envelope");
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0xff;
        let error = decrypt(FIXTURE_KEY_B64, &STANDARD.encode(corrupt)).expect_err("padding");
        assert!(error.to_string().contains("padding"));
    }
}
