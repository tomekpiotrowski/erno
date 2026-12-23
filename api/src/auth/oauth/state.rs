//! CSRF-safe signed OAuth `state` parameter (RFC 2104 HMAC-SHA256 over payload).

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::providers::OauthProvider;

const STATE_TTL_SECS: i64 = 600;

#[derive(Debug, Serialize, Deserialize)]
pub struct OauthState {
    pub provider: String,
    pub nonce: String,
    pub exp: i64,
}

pub fn sign_state_with_nonce(secret: &str, provider: OauthProvider) -> (String, String) {
    let nonce = crate::token::generate_secure_token(16);
    let payload = OauthState {
        provider: provider.as_str().to_string(),
        nonce: nonce.clone(),
        exp: Utc::now().timestamp() + STATE_TTL_SECS,
    };
    let json = serde_json::to_vec(&payload).expect("oauth state serialize");
    let body = URL_SAFE_NO_PAD.encode(&json);
    let sig = hmac_sha256_hex(secret.as_bytes(), body.as_bytes());
    (format!("{body}.{sig}"), nonce)
}

#[cfg(test)]
pub fn sign_state(secret: &str, provider: OauthProvider) -> String {
    sign_state_with_nonce(secret, provider).0
}

pub fn verify_state(secret: &str, state: &str) -> Result<OauthState, &'static str> {
    let (body, sig) = state.split_once('.').ok_or("invalid state format")?;
    let expected = hmac_sha256_hex(secret.as_bytes(), body.as_bytes());
    if !constant_time_eq(sig.as_bytes(), expected.as_bytes()) {
        return Err("invalid state signature");
    }
    let json = URL_SAFE_NO_PAD
        .decode(body)
        .map_err(|_| "invalid state encoding")?;
    let payload: OauthState = serde_json::from_slice(&json).map_err(|_| "invalid state payload")?;
    if payload.exp < Utc::now().timestamp() {
        return Err("state expired");
    }
    Ok(payload)
}

/// RFC 2104 HMAC-SHA256.
fn hmac_sha256_hex(key: &[u8], msg: &[u8]) -> String {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        key_block[..hashed.len()].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    hex_encode(outer.finalize())
}

fn hex_encode(bytes: impl AsRef<[u8]>) -> String {
    bytes.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_state() {
        let s = sign_state("test-secret-key-at-least-32-bytes!!", OauthProvider::Google);
        let decoded = verify_state("test-secret-key-at-least-32-bytes!!", &s).unwrap();
        assert_eq!(decoded.provider, "google");
    }

    #[test]
    fn rejects_tampered_state() {
        let s = sign_state(
            "test-secret-key-at-least-32-bytes!!",
            OauthProvider::Discord,
        );
        let bad = format!("{s}x");
        assert!(verify_state("test-secret-key-at-least-32-bytes!!", &bad).is_err());
    }

    #[test]
    fn matches_rfc_4231_hmac_sha256_test_vector() {
        let key = [0x0bu8; 20];
        let data = b"Hi There";
        assert_eq!(
            hmac_sha256_hex(&key, data),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }
}
