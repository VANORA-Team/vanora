//! Feishu request signing and encrypted callback decryption.
//!
//! Feishu signs every callback request with
//! `sha256(timestamp + nonce + encrypt_key + body)` when an encrypt key is
//! configured. An encrypted callback carries `{"encrypt": "<base64>"}`: the
//! decoded bytes are a 16-byte IV followed by AES-256-CBC ciphertext with
//! PKCS#7 padding, and the AES key is the SHA-256 digest of the encrypt key
//! string as configured in the Feishu console.

use aes::Aes256;
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use cbc::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use sha2::{Digest, Sha256};

/// Maximum accepted difference between the callback timestamp and local time.
pub const MAX_SKEW_SECS: u64 = 300;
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

/// The AES-256 key Feishu derives from an encrypt key: its SHA-256 digest.
pub fn aes_key(encrypt_key: &str) -> [u8; 32] {
    let mut key = [0u8; 32];
    key.copy_from_slice(&Sha256::digest(encrypt_key.as_bytes()));
    key
}

/// Decrypt the `encrypt` field of a callback envelope.
pub fn decrypt(encrypt_key: &str, encrypted: &str) -> Result<Vec<u8>> {
    let key = aes_key(encrypt_key);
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
        .map_err(|_| {
            anyhow!(
                "decrypt Feishu callback body: invalid PKCS#7 padding (is FEISHU_ENCRYPT_KEY the app's Encrypt Key?)"
            )
        })?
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

/// Lowercase hexadecimal digits of `bytes`.
pub(crate) fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        hex.push(char::from(DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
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

/// Encrypt the way Feishu does, for round-trip tests.
#[cfg(test)]
pub(crate) fn encrypt(encrypt_key: &str, iv: &[u8], plaintext: &[u8]) -> String {
    use aes::cipher::BlockModeEncrypt;

    type Aes256CbcEncryptor = cbc::Encryptor<Aes256>;
    let key = aes_key(encrypt_key);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The example in Feishu's "Encrypt Key" guide: this envelope decrypts to
    /// `hello world` with the encrypt key `test key`.
    const DOC_KEY: &str = "test key";
    const DOC_ENVELOPE: &str = "P37w+VZImNgPEO1RBhJ6RtKl7n6zymIbEG1pReEzghk=";
    const DOC_PLAINTEXT: &str = "hello world";

    const FIXTURE_KEY: &str = "fixture-encrypt-key";
    const FIXTURE_IV: [u8; 16] = [
        0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e,
        0x1f,
    ];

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
    fn the_aes_key_is_the_sha256_of_the_encrypt_key() {
        assert_eq!(
            to_hex(&aes_key("test key")),
            to_hex(&Sha256::digest(b"test key"))
        );
    }

    #[test]
    fn decryption_matches_the_feishu_documentation_example() {
        let plaintext = decrypt(DOC_KEY, DOC_ENVELOPE).expect("decrypt");
        assert_eq!(String::from_utf8(plaintext).expect("utf-8"), DOC_PLAINTEXT);
    }

    #[test]
    fn decryption_round_trips_a_fresh_envelope() {
        let envelope = encrypt(FIXTURE_KEY, &FIXTURE_IV, br#"{"challenge":"round-trip"}"#);
        let plaintext = decrypt(FIXTURE_KEY, &envelope).expect("decrypt");
        assert_eq!(plaintext, br#"{"challenge":"round-trip"}"#);
    }

    #[test]
    fn a_wrong_key_fails_without_naming_the_key() {
        let error = decrypt("another key", DOC_ENVELOPE).expect_err("wrong key");
        let message = format!("{error:#}");
        assert!(message.contains("padding"));
        assert!(!message.contains("another key"));
    }

    #[test]
    fn decryption_rejects_malformed_envelopes() {
        let error = decrypt(FIXTURE_KEY, "!!!").expect_err("body");
        assert!(error.to_string().contains("base64"));

        let error = decrypt(FIXTURE_KEY, &STANDARD.encode([0u8; 8])).expect_err("iv");
        assert!(error.to_string().contains("too short"));

        let mut misaligned = FIXTURE_IV.to_vec();
        misaligned.extend_from_slice(&[0u8; 5]);
        let error = decrypt(FIXTURE_KEY, &STANDARD.encode(misaligned)).expect_err("blocks");
        assert!(error.to_string().contains("AES blocks"));

        let mut corrupt = STANDARD
            .decode(encrypt(FIXTURE_KEY, &FIXTURE_IV, b"{}"))
            .expect("envelope");
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0xff;
        let error = decrypt(FIXTURE_KEY, &STANDARD.encode(corrupt)).expect_err("padding");
        assert!(error.to_string().contains("padding"));
    }
}
