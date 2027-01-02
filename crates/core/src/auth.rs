//! Password-based mutual authentication (HMAC-SHA256 challenge/response).
//!
//! The password is set once on the Pi (`audiorelay install`) and typed once on
//! each PC. Both sides only store `derive_key(password)`, never the password.

use crate::proto::{MAC_LEN, NONCE_LEN};
use sha2::{Digest, Sha256};

pub type Key = [u8; 32];

/// Derives the shared key from the password. Iterated to make offline
/// guessing from a sniffed handshake a little slower; this is a home-LAN
/// protection, not a vault.
pub fn derive_key(password: &str) -> Key {
    let mut h: [u8; 32] = Sha256::new()
        .chain_update(b"AudioRelay key v1\0")
        .chain_update(password.as_bytes())
        .finalize()
        .into();
    for _ in 0..10_000 {
        h = Sha256::new().chain_update(h).chain_update(password.as_bytes()).finalize().into();
    }
    h
}

pub fn hmac(key: &Key, parts: &[&[u8]]) -> [u8; MAC_LEN] {
    const B: usize = 64;
    let mut ipad = [0x36u8; B];
    let mut opad = [0x5cu8; B];
    for i in 0..key.len() {
        ipad[i] ^= key[i];
        opad[i] ^= key[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    for p in parts {
        inner.update(p);
    }
    let inner = inner.finalize();
    Sha256::new().chain_update(opad).chain_update(inner).finalize().into()
}

pub fn client_mac(key: &Key, nonce_c: &[u8; NONCE_LEN], nonce_s: &[u8; NONCE_LEN], client_id: u64) -> [u8; MAC_LEN] {
    hmac(key, &[b"c", nonce_c, nonce_s, &client_id.to_le_bytes()])
}

pub fn server_mac(key: &Key, nonce_s: &[u8; NONCE_LEN], nonce_c: &[u8; NONCE_LEN], session: u32) -> [u8; MAC_LEN] {
    hmac(key, &[b"s", nonce_s, nonce_c, &session.to_le_bytes()])
}

/// Proves that a restart request comes from a PC that knows the password.
/// The session ends with the restart: a copied request is worth nothing.
pub fn restart_mac(key: &Key, session: u32) -> [u8; MAC_LEN] {
    hmac(key, &[b"r", &session.to_le_bytes()])
}

/// Constant-time comparison.
pub fn mac_eq(a: &[u8; MAC_LEN], b: &[u8; MAC_LEN]) -> bool {
    let mut d = 0u8;
    for i in 0..MAC_LEN {
        d |= a[i] ^ b[i];
    }
    d == 0
}

pub fn key_to_hex(k: &Key) -> String {
    k.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn key_from_hex(s: &str) -> Option<Key> {
    let s = s.trim();
    if s.len() != 64 {
        return None;
    }
    let mut k = [0u8; 32];
    for i in 0..32 {
        k[i] = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(k)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc4231_case2() {
        // RFC 4231 test case 2 uses a 4-byte key; pad it to our 32-byte form
        // (HMAC zero-pads keys shorter than the block size, so it is equal).
        let mut key = [0u8; 32];
        key[..4].copy_from_slice(b"Jefe");
        let mac = hmac(&key, &[b"what do ya want ", b"for nothing?"]);
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    #[test]
    fn macs_bind_both_nonces() {
        let k = derive_key("secret");
        let a = client_mac(&k, &[1; 16], &[2; 16], 5);
        assert!(mac_eq(&a, &client_mac(&k, &[1; 16], &[2; 16], 5)));
        assert!(!mac_eq(&a, &client_mac(&k, &[1; 16], &[3; 16], 5)));
        assert!(!mac_eq(&a, &client_mac(&derive_key("other"), &[1; 16], &[2; 16], 5)));
        assert_ne!(a, server_mac(&k, &[1; 16], &[2; 16], 5));
        assert_ne!(restart_mac(&k, 5), restart_mac(&k, 6));
        assert_ne!(restart_mac(&k, 5), restart_mac(&derive_key("other"), 5));
    }

    #[test]
    fn hex_roundtrip() {
        let k = derive_key("x");
        assert_eq!(key_from_hex(&key_to_hex(&k)), Some(k));
        assert_eq!(key_from_hex("zz"), None);
    }
}
