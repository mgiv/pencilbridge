//! Optional app-layer end-to-end encryption for the WebSocket transport.
//!
//! The WebSocket upgrade carries no credentials; a short JSON handshake
//! authenticates the client with a pairing code (slow Argon2id derivation), a
//! per-run QR secret held in the invite URL fragment, or a trusted-device
//! token (identified by a non-reversible key id). Both peers contribute
//! ephemeral X25519 keys, derive directional ChaCha20-Poly1305 keys with HKDF,
//! prove possession of the pre-shared secret, and then exchange encrypted
//! binary records with implicit per-direction counters.
//!
//! This file is the Rust side of the protocol; the browser implementation is
//! bundled into `web/crypto.js` from `scripts/crypto/src.js`. Keep the
//! transcript, labels, KDF parameters and counter layout in sync.

use argon2::{Algorithm, Argon2, Params, Version};
use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::agreement::{self, EphemeralPrivateKey, UnparsedPublicKey};
use ring::hkdf::{self, KeyType, Salt};
use ring::rand::SystemRandom;
use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const PROTOCOL_VERSION: u32 = 1;

/// Argon2id cost for manually typed pairing codes (OWASP-style 19 MiB, t=2).
pub const ARGON2_M_COST: u32 = 19_456;
pub const ARGON2_T_COST: u32 = 2;
pub const ARGON2_P_COST: u32 = 1;

pub const PIN_SALT_LEN: usize = 16;
pub const SID_LEN: usize = 16;
pub const X25519_LEN: usize = 32;
pub const PSK_LEN: usize = 32;
pub const DEVICE_KID_LEN: usize = 8;

/// First byte of every encrypted WebSocket binary record.
pub const RECORD_VERSION: u8 = 0xE1;
const RECORD_AAD: [u8; 1] = [RECORD_VERSION];
const TAG_LEN: usize = 16;
/// Generous ceiling above the largest stream packet or control message.
pub const MAX_RECORD_LEN: usize = 16 * 1024 * 1024;

const TRANSCRIPT_LABEL: &[u8] = b"pencilbridge-e2e-v1";
const CONFIRM_CLIENT: &[u8] = b"pencilbridge-v1-confirm-client";
const CONFIRM_SERVER: &[u8] = b"pencilbridge-v1-confirm-server";
const DEVICE_ID_LABEL: &[u8] = b"pencilbridge-v1-device-id";
const DEVICE_PSK_LABEL: &[u8] = b"pencilbridge-v1-device-psk";

/// How the client authenticates the encrypted handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AuthMode {
    Pin = 1,
    Qr = 2,
    Device = 3,
}

impl AuthMode {
    pub fn parse(mode: &str) -> Option<Self> {
        match mode {
            "pin" => Some(Self::Pin),
            "qr" => Some(Self::Qr),
            "device" => Some(Self::Device),
            _ => None,
        }
    }
}

/// Client handshake message (`crypto_auth`).
#[derive(Debug, Deserialize)]
pub struct ClientAuth {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub v: Option<u32>,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub eph: String,
    #[serde(default)]
    pub kid: Option<String>,
    #[serde(default)]
    pub proof: String,
}

/// A fresh 256-bit random secret (QR pre-shared key).
pub fn random_secret() -> [u8; PSK_LEN] {
    let mut bytes = [0u8; PSK_LEN];
    getrandom::fill(&mut bytes).expect("PencilBridge: OS random source unavailable");
    bytes
}

pub fn random_salt() -> [u8; PIN_SALT_LEN] {
    let mut bytes = [0u8; PIN_SALT_LEN];
    getrandom::fill(&mut bytes).expect("PencilBridge: OS random source unavailable");
    bytes
}

/// Derive the pairing-code pre-shared key with Argon2id (same parameters and
/// byte input as the browser client).
pub fn derive_pin_psk(code: &str, salt: &[u8; PIN_SALT_LEN]) -> Result<[u8; PSK_LEN], String> {
    let normalized = crate::app::normalize_token(code);
    let params = Params::new(ARGON2_M_COST, ARGON2_T_COST, ARGON2_P_COST, Some(PSK_LEN))
        .map_err(|e| format!("Argon2id parameters: {e}"))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut out = [0u8; PSK_LEN];
    argon
        .hash_password_into(normalized.as_bytes(), salt, &mut out)
        .map_err(|e| format!("Argon2id derivation: {e}"))?;
    Ok(out)
}

pub fn decode_hex<const N: usize>(value: &str) -> Option<[u8; N]> {
    let bytes = hex::decode(value).ok()?;
    bytes.try_into().ok()
}

fn domain_hash(label: &[u8], hash: &[u8; 32]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(label);
    digest.update(hash);
    digest.finalize().into()
}

/// Stable, non-reversible 8-byte key id for a trusted device token hash.
pub fn device_kid(hash: &[u8; 32]) -> [u8; DEVICE_KID_LEN] {
    let digest = domain_hash(DEVICE_ID_LABEL, hash);
    let mut kid = [0u8; DEVICE_KID_LEN];
    kid.copy_from_slice(&digest[..DEVICE_KID_LEN]);
    kid
}

/// Trusted-device pre-shared key derived from the stored token hash.
pub fn device_psk(hash: &[u8; 32]) -> [u8; PSK_LEN] {
    domain_hash(DEVICE_PSK_LABEL, hash)
}

fn record_nonce(counter: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&counter.to_le_bytes());
    nonce
}

fn aead_key(key: &[u8; 32]) -> Result<LessSafeKey, String> {
    let unbound = UnboundKey::new(&aead::CHACHA20_POLY1305, key)
        .map_err(|_| "invalid AEAD key".to_owned())?;
    Ok(LessSafeKey::new(unbound))
}

fn aead_seal(
    key: &LessSafeKey,
    counter: u64,
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(plaintext.len() + TAG_LEN);
    out.extend_from_slice(plaintext);
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(record_nonce(counter)),
        Aad::from(aad),
        &mut out,
    )
    .map_err(|_| "encryption failed".to_owned())?;
    Ok(out)
}

fn aead_open(
    key: &LessSafeKey,
    counter: u64,
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, String> {
    if ciphertext.len() < TAG_LEN {
        return Err("encrypted payload is too short".to_owned());
    }
    let mut buf = ciphertext.to_vec();
    let plain_len = key
        .open_in_place(
            Nonce::assume_unique_for_key(record_nonce(counter)),
            Aad::from(aad),
            &mut buf,
        )
        .map_err(|_| "authentication failed".to_owned())?
        .len();
    buf.truncate(plain_len);
    Ok(buf)
}

/// Directional ChaCha20-Poly1305 record cipher with implicit counters.
pub struct RecordCipher {
    key: LessSafeKey,
    counter: u64,
}

impl RecordCipher {
    fn new(key: &[u8; 32]) -> Result<Self, String> {
        Ok(Self {
            key: aead_key(key)?,
            counter: 0,
        })
    }

    /// Encrypt one message as `[0xE1][ciphertext][tag]`.
    pub fn seal(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        if plaintext.len() > MAX_RECORD_LEN {
            return Err("record is too large".to_owned());
        }
        let counter = self.counter;
        let next = counter
            .checked_add(1)
            .ok_or_else(|| "record counter exhausted".to_owned())?;
        let body = aead_seal(&self.key, counter, &RECORD_AAD, plaintext)?;
        let mut out = Vec::with_capacity(1 + body.len());
        out.push(RECORD_VERSION);
        out.extend_from_slice(&body);
        self.counter = next;
        Ok(out)
    }

    /// Decrypt one encrypted record, advancing the counter only on success.
    pub fn open(&mut self, record: &[u8]) -> Result<Vec<u8>, String> {
        if record.len() > MAX_RECORD_LEN + 1 + TAG_LEN {
            return Err("record is too large".to_owned());
        }
        if record.first() != Some(&RECORD_VERSION) {
            return Err("unknown encrypted record".to_owned());
        }
        let counter = self.counter;
        let next = counter
            .checked_add(1)
            .ok_or_else(|| "record counter exhausted".to_owned())?;
        let out = aead_open(&self.key, counter, &RECORD_AAD, &record[1..])?;
        self.counter = next;
        Ok(out)
    }
}

/// Server side of an in-progress handshake (before client authentication).
pub struct ServerHandshake {
    sid: [u8; SID_LEN],
    server_public: [u8; X25519_LEN],
    ephemeral: EphemeralPrivateKey,
}

/// Authenticated server session keys and the proof sent in `crypto_ready`.
pub struct ServerSession {
    /// Decrypts client -> server records.
    pub recv: RecordCipher,
    /// Encrypts server -> client records.
    pub send: RecordCipher,
    pub server_proof: Vec<u8>,
}

impl ServerSession {
    pub fn server_proof_hex(&self) -> String {
        hex::encode(&self.server_proof)
    }
}

fn transcript(
    sid: &[u8; SID_LEN],
    server_public: &[u8; X25519_LEN],
    client_public: &[u8; X25519_LEN],
    mode: AuthMode,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(TRANSCRIPT_LABEL.len() + SID_LEN + 64 + 1);
    out.extend_from_slice(TRANSCRIPT_LABEL);
    out.extend_from_slice(sid);
    out.extend_from_slice(server_public);
    out.extend_from_slice(client_public);
    out.push(mode as u8);
    out
}

struct KeyLen;

impl KeyType for KeyLen {
    fn len(&self) -> usize {
        // c2s key, s2c key, c2s confirm, s2c confirm
        128
    }
}

struct SessionKeys {
    c2s_key: [u8; 32],
    s2c_key: [u8; 32],
    c2s_confirm: [u8; 32],
    s2c_confirm: [u8; 32],
}

fn derive_session_keys(
    psk: &[u8; PSK_LEN],
    shared: &[u8; 32],
    transcript: &[u8],
) -> Result<SessionKeys, String> {
    let salt = Salt::new(hkdf::HKDF_SHA256, psk);
    let prk = salt.extract(shared);
    let info = [transcript];
    let okm = prk
        .expand(&info, KeyLen)
        .map_err(|_| "key derivation failed".to_owned())?;
    let mut material = [0u8; 128];
    okm.fill(&mut material)
        .map_err(|_| "key derivation failed".to_owned())?;
    let mut keys = SessionKeys {
        c2s_key: [0u8; 32],
        s2c_key: [0u8; 32],
        c2s_confirm: [0u8; 32],
        s2c_confirm: [0u8; 32],
    };
    keys.c2s_key.copy_from_slice(&material[0..32]);
    keys.s2c_key.copy_from_slice(&material[32..64]);
    keys.c2s_confirm.copy_from_slice(&material[64..96]);
    keys.s2c_confirm.copy_from_slice(&material[96..128]);
    Ok(keys)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

impl ServerHandshake {
    pub fn new() -> Result<Self, String> {
        let rng = SystemRandom::new();
        let ephemeral = EphemeralPrivateKey::generate(&agreement::X25519, &rng)
            .map_err(|_| "X25519 key generation failed".to_owned())?;
        let public = ephemeral
            .compute_public_key()
            .map_err(|_| "X25519 public key failed".to_owned())?;
        let mut server_public = [0u8; X25519_LEN];
        if public.as_ref().len() != X25519_LEN {
            return Err("unexpected X25519 public key length".to_owned());
        }
        server_public.copy_from_slice(public.as_ref());
        let mut sid = [0u8; SID_LEN];
        getrandom::fill(&mut sid).map_err(|e| format!("OS random source unavailable: {e}"))?;
        Ok(Self {
            sid,
            server_public,
            ephemeral,
        })
    }

    pub fn sid_hex(&self) -> String {
        hex::encode(self.sid)
    }

    pub fn public_hex(&self) -> String {
        hex::encode(self.server_public)
    }

    /// Complete the handshake using the candidate pre-shared key for `mode`.
    /// Fails if the client proof does not authenticate under that key.
    pub fn finish(
        self,
        client_public: &[u8; X25519_LEN],
        mode: AuthMode,
        psk: &[u8; PSK_LEN],
        client_proof: &[u8],
    ) -> Result<ServerSession, String> {
        let shared = agreement::agree_ephemeral(
            self.ephemeral,
            &UnparsedPublicKey::new(&agreement::X25519, client_public.as_slice()),
            |secret| {
                if secret.len() != 32 {
                    return Err(());
                }
                let mut out = [0u8; 32];
                out.copy_from_slice(secret);
                Ok(out)
            },
        )
        .map_err(|_| "X25519 key agreement failed".to_owned())?
        .map_err(|_| "X25519 key agreement failed".to_owned())?;

        let transcript = transcript(&self.sid, &self.server_public, client_public, mode);
        let keys = derive_session_keys(psk, &shared, &transcript)?;
        let c2s_confirm = aead_key(&keys.c2s_confirm)?;
        let s2c_confirm = aead_key(&keys.s2c_confirm)?;
        let opened = aead_open(&c2s_confirm, 0, &transcript, client_proof)
            .map_err(|_| "client authentication failed".to_owned())?;
        if !constant_time_eq(&opened, CONFIRM_CLIENT) {
            return Err("client authentication failed".to_owned());
        }
        let server_proof = aead_seal(&s2c_confirm, 0, &transcript, CONFIRM_SERVER)?;
        Ok(ServerSession {
            recv: RecordCipher::new(&keys.c2s_key)?,
            send: RecordCipher::new(&keys.s2c_key)?,
            server_proof,
        })
    }
}

/// Minimal client-side handshake helper used by the server integration tests.
/// The browser implementation lives in `scripts/crypto/src.js`.
#[cfg(test)]
pub(crate) struct TestClientHandshake {
    keys: SessionKeys,
    transcript: Vec<u8>,
}

#[cfg(test)]
pub(crate) struct TestClientSession {
    pub send: RecordCipher,
    pub recv: RecordCipher,
}

#[cfg(test)]
pub(crate) fn test_client_auth(
    hello_json: &str,
    psk: &[u8; PSK_LEN],
    mode: AuthMode,
    kid: Option<&str>,
) -> Result<(String, TestClientHandshake), String> {
    let hello: serde_json::Value =
        serde_json::from_str(hello_json).map_err(|e| format!("hello json: {e}"))?;
    if hello["type"] != "crypto_hello" || hello["v"].as_u64() != Some(PROTOCOL_VERSION as u64) {
        return Err("unexpected crypto_hello".to_owned());
    }
    let kdf = &hello["kdf"];
    if kdf["m"].as_u64() != Some(ARGON2_M_COST as u64)
        || kdf["t"].as_u64() != Some(ARGON2_T_COST as u64)
        || kdf["p"].as_u64() != Some(ARGON2_P_COST as u64)
    {
        return Err("unexpected KDF parameters".to_owned());
    }
    let sid = hello["sid"]
        .as_str()
        .and_then(decode_hex::<SID_LEN>)
        .ok_or_else(|| "bad sid".to_owned())?;
    let server_public = hello["eph"]
        .as_str()
        .and_then(decode_hex::<X25519_LEN>)
        .ok_or_else(|| "bad server key".to_owned())?;

    let rng = SystemRandom::new();
    let ephemeral = EphemeralPrivateKey::generate(&agreement::X25519, &rng)
        .map_err(|_| "client key generation failed".to_owned())?;
    let public = ephemeral
        .compute_public_key()
        .map_err(|_| "client public key failed".to_owned())?;
    let mut client_public = [0u8; X25519_LEN];
    client_public.copy_from_slice(public.as_ref());
    let shared = agreement::agree_ephemeral(
        ephemeral,
        &UnparsedPublicKey::new(&agreement::X25519, server_public.as_slice()),
        |secret| {
            let mut out = [0u8; 32];
            out.copy_from_slice(secret);
            out
        },
    )
    .map_err(|_| "client key agreement failed".to_owned())?;
    let transcript = transcript(&sid, &server_public, &client_public, mode);
    let keys = derive_session_keys(psk, &shared, &transcript)?;
    let confirm = aead_seal(
        &aead_key(&keys.c2s_confirm)?,
        0,
        &transcript,
        CONFIRM_CLIENT,
    )?;
    let mode_name = match mode {
        AuthMode::Pin => "pin",
        AuthMode::Qr => "qr",
        AuthMode::Device => "device",
    };
    let mut auth = serde_json::json!({
        "type": "crypto_auth",
        "v": PROTOCOL_VERSION,
        "mode": mode_name,
        "eph": hex::encode(client_public),
        "proof": hex::encode(confirm),
    });
    if let Some(kid) = kid {
        auth["kid"] = serde_json::Value::String(kid.to_owned());
    }
    Ok((auth.to_string(), TestClientHandshake { keys, transcript }))
}

#[cfg(test)]
impl TestClientHandshake {
    pub fn finish(self, ready_json: &str) -> Result<TestClientSession, String> {
        let ready: serde_json::Value =
            serde_json::from_str(ready_json).map_err(|e| format!("ready json: {e}"))?;
        if ready["type"] != "crypto_ready" || ready["v"].as_u64() != Some(PROTOCOL_VERSION as u64) {
            return Err("unexpected crypto_ready".to_owned());
        }
        let proof = hex::decode(
            ready["proof"]
                .as_str()
                .ok_or_else(|| "missing server proof".to_owned())?,
        )
        .map_err(|_| "bad server proof hex".to_owned())?;
        let opened = aead_open(
            &aead_key(&self.keys.s2c_confirm)?,
            0,
            &self.transcript,
            &proof,
        )?;
        if !constant_time_eq(&opened, CONFIRM_SERVER) {
            return Err("server confirmation mismatch".to_owned());
        }
        Ok(TestClientSession {
            send: RecordCipher::new(&self.keys.c2s_key)?,
            recv: RecordCipher::new(&self.keys.s2c_key)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argon2id_matches_browser_vector() {
        let salt = [7u8; PIN_SALT_LEN];
        let key = derive_pin_psk("test-ab", &salt).unwrap();
        assert_eq!(
            hex::encode(key),
            "2204cf12528e3b25d70305d7fba03a3d08d37bb2b4df4938150839161b350a41"
        );
    }

    #[test]
    fn device_derivation_matches_browser_vector() {
        let token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let hash: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        assert_eq!(hex::encode(device_kid(&hash)), "8a38db0f94a2eaf2");
        assert_eq!(
            hex::encode(device_psk(&hash)),
            "944c411d56f66d7bff05dcd3ec8d531011f88c451bf5f2d573727e3c13f4f9e9"
        );
        assert_ne!(device_psk(&hash), hash);
    }

    #[test]
    fn handshake_and_records_round_trip_and_reject_tampering() {
        let psk = [9u8; 32];
        let handshake = ServerHandshake::new().unwrap();
        let sid = handshake.sid;
        let server_public = handshake.server_public;

        let rng = SystemRandom::new();
        let client_ephemeral = EphemeralPrivateKey::generate(&agreement::X25519, &rng).unwrap();
        let client_public_key = client_ephemeral.compute_public_key().unwrap();
        let mut client_public = [0u8; 32];
        client_public.copy_from_slice(client_public_key.as_ref());
        let shared = agreement::agree_ephemeral(
            client_ephemeral,
            &UnparsedPublicKey::new(&agreement::X25519, server_public.as_slice()),
            |secret| secret.to_vec(),
        )
        .unwrap();
        let shared: [u8; 32] = shared.try_into().unwrap();
        let mode = AuthMode::Pin;
        let transcript_bytes = transcript(&sid, &server_public, &client_public, mode);
        let keys = derive_session_keys(&psk, &shared, &transcript_bytes).unwrap();
        let proof = aead_seal(
            &aead_key(&keys.c2s_confirm).unwrap(),
            0,
            &transcript_bytes,
            CONFIRM_CLIENT,
        )
        .unwrap();

        // Wrong key is rejected.
        let wrong = ServerHandshake::new().unwrap();
        assert!(
            wrong
                .finish(&client_public, mode, &[8u8; 32], &proof)
                .is_err()
        );

        let mut session = handshake
            .finish(&client_public, mode, &psk, &proof)
            .unwrap();
        let ready = aead_open(
            &aead_key(&keys.s2c_confirm).unwrap(),
            0,
            &transcript_bytes,
            &session.server_proof,
        )
        .unwrap();
        assert_eq!(ready, CONFIRM_SERVER);

        // Client -> server record.
        let mut client_send = RecordCipher::new(&keys.c2s_key).unwrap();
        let mut client_recv = RecordCipher::new(&keys.s2c_key).unwrap();
        let record = client_send.seal(br#"{"type":"ping"}"#).unwrap();
        assert_eq!(record[0], RECORD_VERSION);
        assert_eq!(session.recv.open(&record).unwrap(), br#"{"type":"ping"}"#);

        // Replay is rejected because the counter moved on.
        assert!(session.recv.open(&record).is_err());

        // Server -> client record and tamper check.
        let out = session.send.seal(b"hello").unwrap();
        let mut tampered = out.clone();
        tampered[1] ^= 1;
        assert!(client_recv.open(&tampered).is_err());
        assert_eq!(client_recv.open(&out).unwrap(), b"hello");

        // Wrong direction key cannot open the record.
        let mut wrong_dir = RecordCipher::new(&keys.c2s_key).unwrap();
        assert!(wrong_dir.open(&out).is_err());
    }
}
