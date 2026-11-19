//! WeCom callback signatures and AES payload encryption.

use std::fmt::Write as _;

use aes::Aes256;
use anyhow::{Context, Result, bail};
use base64::{
    Engine as _, alphabet,
    engine::{
        GeneralPurpose,
        general_purpose::{NO_PAD, STANDARD},
    },
};
#[cfg(test)]
use cbc::cipher::BlockModeEncrypt;
use cbc::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use sha1::{Digest, Sha1};

/// Maximum accepted difference between a callback timestamp and local time.
const MAX_SKEW_SECS: u64 = 300;

#[cfg(test)]
pub(crate) fn unix_now_secs_for_test() -> u64 {
    unix_now_secs()
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

// WeCom keys are 43 characters and may carry non-zero trailing bits.
const AES_KEY_ENGINE: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    NO_PAD.with_decode_allow_trailing_bits(true),
);

/// Signature and AES-256-CBC handling for one WeCom app.
#[derive(Clone)]
pub struct Crypto {
    token: String,
    key: [u8; 32],
}

impl Crypto {
    /// Build the callback crypto from the app token and the 43-character
    /// `EncodingAESKey`.
    pub fn new(token: &str, encoding_aes_key: &str) -> Result<Self> {
        if encoding_aes_key.len() != 43 {
            bail!(
                "WECOM_ENCODING_AES_KEY must be 43 characters, not {}",
                encoding_aes_key.len()
            );
        }
        let decoded = AES_KEY_ENGINE
            .decode(encoding_aes_key)
            .context("decode WECOM_ENCODING_AES_KEY")?;
        let key: [u8; 32] = decoded
            .try_into()
            .map_err(|_| anyhow::anyhow!("WECOM_ENCODING_AES_KEY must decode to 32 bytes"))?;
        Ok(Self {
            token: token.to_owned(),
            key,
        })
    }

    /// The `msg_signature` for a callback: SHA-1 over the sorted token,
    /// timestamp, nonce, and encrypted payload.
    pub fn signature(&self, timestamp: &str, nonce: &str, encrypted: &str) -> String {
        let mut parts = [self.token.as_str(), timestamp, nonce, encrypted];
        parts.sort_unstable();
        let mut digest = Sha1::new();
        for part in parts {
            digest.update(part.as_bytes());
        }
        let digest = digest.finalize();
        let mut hex = String::with_capacity(40);
        for byte in digest {
            write!(&mut hex, "{byte:02x}").expect("format into a string");
        }
        hex
    }

    /// Verify a callback signature. Comparison is case-insensitive because
    /// WeCom signatures are hexadecimal.
    pub fn verify_signature(
        &self,
        signature: &str,
        timestamp: &str,
        nonce: &str,
        encrypted: &str,
    ) -> bool {
        let expected = self.signature(timestamp, nonce, encrypted);
        let expected = expected.as_bytes();
        let given = signature.trim().as_bytes();
        if expected.len() != given.len() {
            return false;
        }
        let mut difference = 0u8;
        for (expected, given) in expected.iter().zip(given) {
            difference |= expected.to_ascii_lowercase() ^ given.to_ascii_lowercase();
        }
        difference == 0
    }

    /// Decrypt a callback payload into its XML body.
    ///
    /// The plaintext is 16 random bytes, a 4-byte network-order body length,
    /// the body, and the corp ID suffix. Only the body is returned.
    pub fn decrypt(&self, encrypted: &str) -> Result<String> {
        let ciphertext = STANDARD
            .decode(encrypted)
            .context("decode encrypted WeCom payload")?;
        if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
            bail!("encrypted WeCom payload is not a whole number of AES blocks");
        }
        let iv = self.iv();
        let plaintext = cbc::Decryptor::<Aes256>::new(&self.key.into(), &iv.into())
            .decrypt_padded_vec::<Pkcs7>(&ciphertext)
            .map_err(|_| anyhow::anyhow!("decrypt WeCom payload: invalid padding"))?;
        if plaintext.len() < 20 {
            bail!("decrypted WeCom payload is too short");
        }
        let length = u32::from_be_bytes(
            plaintext[16..20]
                .try_into()
                .map_err(|_| anyhow::anyhow!("read WeCom payload length"))?,
        ) as usize;
        let end = 20usize
            .checked_add(length)
            .context("WeCom payload length overflows")?;
        if end > plaintext.len() {
            bail!(
                "decrypted WeCom payload declares {length} body bytes but has {}",
                plaintext.len() - 20
            );
        }
        String::from_utf8(plaintext[20..end].to_vec()).context("decode WeCom callback XML")
    }

    /// Whether a callback timestamp is within the accepted replay window.
    pub fn timestamp_is_fresh(timestamp: &str) -> bool {
        let Ok(timestamp) = timestamp.parse::<u64>() else {
            return false;
        };
        unix_now_secs().abs_diff(timestamp) <= MAX_SKEW_SECS
    }

    fn iv(&self) -> [u8; 16] {
        let mut iv = [0u8; 16];
        iv.copy_from_slice(&self.key[..16]);
        iv
    }

    /// Encrypt a callback body in the WeCom wire format. Tests use this to
    /// build the requests WeCom would send.
    #[cfg(test)]
    pub fn encrypt_for_test(&self, body: &str, corp_id: &str, random: [u8; 16]) -> String {
        let mut plaintext = Vec::with_capacity(20 + body.len() + corp_id.len() + 16);
        plaintext.extend_from_slice(&random);
        plaintext.extend_from_slice(&(body.len() as u32).to_be_bytes());
        plaintext.extend_from_slice(body.as_bytes());
        plaintext.extend_from_slice(corp_id.as_bytes());
        let iv = self.iv();
        let ciphertext = cbc::Encryptor::<Aes256>::new(&self.key.into(), &iv.into())
            .encrypt_padded_vec::<Pkcs7>(&plaintext);
        STANDARD.encode(ciphertext)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "QDG6eK";
    const ENCODING_AES_KEY: &str = "jWmYm7qr5nMoAUwZRjGtBxmz3KA1tkAj3ykkR6q2B2C";
    const CORP_ID: &str = "wx5823bf96d3bd56c7";
    const TIMESTAMP: &str = "1409659589";
    const NONCE: &str = "263014780";
    const ENCRYPTED: &str =
        "P9nAzCzyDtyTWESHep1vC5X9xho/qYX3Zpb4yKa9SKld1DsH3Iyt3tP3zNdtp+4RPcs8TgAE7OaBO+FZXvnaqQ==";
    const SIGNATURE: &str = "5c45ff5e21c57e6ad56bac8758b79b1d9ac89fd3";

    fn crypto() -> Crypto {
        Crypto::new(TOKEN, ENCODING_AES_KEY).expect("crypto")
    }

    #[test]
    fn signature_matches_the_wecom_documentation_sample() {
        let crypto = crypto();
        assert_eq!(crypto.signature(TIMESTAMP, NONCE, ENCRYPTED), SIGNATURE);
        assert!(crypto.verify_signature(SIGNATURE, TIMESTAMP, NONCE, ENCRYPTED));
        assert!(crypto.verify_signature(&SIGNATURE.to_uppercase(), TIMESTAMP, NONCE, ENCRYPTED));
        assert!(!crypto.verify_signature("00", TIMESTAMP, NONCE, ENCRYPTED));
    }

    #[test]
    fn decrypts_the_wecom_documentation_sample() {
        assert_eq!(
            crypto().decrypt(ENCRYPTED).expect("decrypt"),
            "1616140317555161061"
        );
    }

    #[test]
    fn aes_round_trip_uses_the_known_key() {
        let crypto = crypto();
        let encrypted = crypto.encrypt_for_test("hello callback", CORP_ID, [7u8; 16]);
        assert_eq!(
            crypto.decrypt(&encrypted).expect("decrypt"),
            "hello callback"
        );
    }

    #[test]
    fn an_encoding_key_must_decode_to_32_bytes() {
        let error = Crypto::new(TOKEN, "too-short").err().expect("key length");
        assert!(error.to_string().contains("43"));
    }
}
