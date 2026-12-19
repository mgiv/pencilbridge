// PencilBridge browser-side encryption core.
// Bundled to web/crypto.js (PencilBridgeCrypto) by scripts/crypto/build.mjs.
// Keep labels, KDF parameters, transcript order and record framing in sync
// with src/crypto.rs.
import { argon2idAsync } from '@noble/hashes/argon2.js';
import { chacha20poly1305 } from '@noble/ciphers/chacha.js';
import { x25519 } from '@noble/curves/ed25519.js';
import { hkdf } from '@noble/hashes/hkdf.js';
import { sha256 } from '@noble/hashes/sha2.js';
import { randomBytes } from '@noble/hashes/utils.js';

export const PROTOCOL_VERSION = 1;
export const RECORD_VERSION = 0xE1;
export const KDF = Object.freeze({ m: 19456, t: 2, p: 1 });

const encoder = new TextEncoder();
const decoder = new TextDecoder();
const TRANSCRIPT_LABEL = encoder.encode('pencilbridge-e2e-v1');
const CONFIRM_CLIENT = encoder.encode('pencilbridge-v1-confirm-client');
const CONFIRM_SERVER = encoder.encode('pencilbridge-v1-confirm-server');
const DEVICE_ID_LABEL = encoder.encode('pencilbridge-v1-device-id');
const DEVICE_PSK_LABEL = encoder.encode('pencilbridge-v1-device-psk');
const RECORD_AAD = Uint8Array.of(RECORD_VERSION);
const MODE_BYTES = Object.freeze({ pin: 1, qr: 2, device: 3 });

function concatBytes(...parts) {
  let length = 0;
  for (const part of parts) length += part.length;
  const out = new Uint8Array(length);
  let offset = 0;
  for (const part of parts) {
    out.set(part, offset);
    offset += part.length;
  }
  return out;
}

export function bytesToHex(bytes) {
  let out = '';
  for (let i = 0; i < bytes.length; i++) out += bytes[i].toString(16).padStart(2, '0');
  return out;
}

export function hexToBytes(value, expectedLength) {
  const text = String(value == null ? '' : value).trim();
  if (text.length % 2 !== 0 || !/^[0-9a-fA-F]*$/.test(text)) {
    throw new Error('invalid hex');
  }
  if (expectedLength != null && text.length !== expectedLength * 2) {
    throw new Error('unexpected hex length');
  }
  const out = new Uint8Array(text.length / 2);
  for (let i = 0; i < out.length; i++) {
    out[i] = parseInt(text.slice(i * 2, i * 2 + 2), 16);
  }
  return out;
}

function constantTimeEqual(a, b) {
  if (a.length !== b.length) return false;
  let diff = 0;
  for (let i = 0; i < a.length; i++) diff |= a[i] ^ b[i];
  return diff === 0;
}

export function randomSecretHex() {
  return bytesToHex(randomBytes(32));
}

function normalizePin(code) {
  return String(code == null ? '' : code).toUpperCase().replace(/[^A-Z]/g, '');
}

export function validateHello(hello) {
  if (!hello || typeof hello !== 'object' || hello.type !== 'crypto_hello') {
    throw new Error('invalid handshake');
  }
  if (hello.v !== PROTOCOL_VERSION) throw new Error('unsupported version');
  const sid = hexToBytes(hello.sid, 16);
  const eph = hexToBytes(hello.eph, 32);
  const salt = hexToBytes(hello.salt, 16);
  const kdf = hello.kdf || {};
  if (kdf.m !== KDF.m || kdf.t !== KDF.t || kdf.p !== KDF.p) {
    throw new Error('unsupported key derivation');
  }
  return { sid, eph, salt };
}

// Typed pairing code -> Argon2id PSK (slow on purpose; runs once per try).
export async function derivePinKey(code, saltHex) {
  const salt = typeof saltHex === 'string' ? hexToBytes(saltHex, 16) : new Uint8Array(saltHex);
  if (salt.length !== 16) throw new Error('invalid salt');
  const password = encoder.encode(normalizePin(code));
  const key = await argon2idAsync(password, salt, {
    m: KDF.m, t: KDF.t, p: KDF.p, dkLen: 32,
  });
  return new Uint8Array(key);
}

// Trusted-device token -> non-reversible key id + PSK (matches trust.rs hashing).
export function deviceKeys(token) {
  const clean = String(token == null ? '' : token).trim().toLowerCase();
  if (!/^[0-9a-f]{64}$/.test(clean)) throw new Error('invalid device token');
  const hash = sha256(encoder.encode(clean));
  const kid = sha256(concatBytes(DEVICE_ID_LABEL, hash)).slice(0, 8);
  const psk = sha256(concatBytes(DEVICE_PSK_LABEL, hash));
  return { kid: bytesToHex(kid), psk };
}

// QR invite secret from the URL fragment (64 hex chars = 32 random bytes).
export function qrKey(secretHex) {
  return hexToBytes(secretHex, 32);
}

function deriveKeys(psk, shared, transcript) {
  const okm = hkdf(sha256, shared, psk, transcript, 128);
  return {
    c2sKey: okm.slice(0, 32),
    s2cKey: okm.slice(32, 64),
    c2sConfirm: okm.slice(64, 96),
    s2cConfirm: okm.slice(96, 128),
  };
}

function makeNonce(counter) {
  const nonce = new Uint8Array(12);
  const view = new DataView(nonce.buffer);
  view.setUint32(4, counter >>> 0, true);
  view.setUint32(8, Math.floor(counter / 4294967296) >>> 0, true);
  return nonce;
}

function makeRecordCipher(key) {
  const keyBytes = new Uint8Array(key);
  let counter = 0;
  return {
    encrypt(plaintext) {
      const data = typeof plaintext === 'string' ? encoder.encode(plaintext) : new Uint8Array(plaintext);
      const sealed = chacha20poly1305(keyBytes, makeNonce(counter), RECORD_AAD).encrypt(data);
      counter += 1;
      const record = new Uint8Array(1 + sealed.length);
      record[0] = RECORD_VERSION;
      record.set(sealed, 1);
      return record;
    },
    decrypt(record) {
      const bytes = record instanceof Uint8Array ? record : new Uint8Array(record);
      if (bytes.length < 17 || bytes[0] !== RECORD_VERSION) throw new Error('invalid record');
      const plain = chacha20poly1305(keyBytes, makeNonce(counter), RECORD_AAD).decrypt(bytes.subarray(1));
      counter += 1;
      return plain;
    },
  };
}

function makeSession(keys) {
  const outbox = makeRecordCipher(keys.c2sKey);
  const inbox = makeRecordCipher(keys.s2cKey);
  return {
    encrypt(data) { return outbox.encrypt(data); },
    decrypt(data) { return inbox.decrypt(data); },
    encryptText(text) { return outbox.encrypt(encoder.encode(text)); },
    decryptText(record) { return decoder.decode(inbox.decrypt(record)); },
  };
}

// Build the client key-confirmation message for a server crypto_hello.
// options: { mode: 'pin'|'qr'|'device', psk: Uint8Array(32), kid?: hex(8) }.
export function createClientAuth(hello, options) {
  const { mode, psk, kid } = options || {};
  if (!Object.prototype.hasOwnProperty.call(MODE_BYTES, mode)) throw new Error('invalid mode');
  if (!(psk instanceof Uint8Array) || psk.length !== 32) throw new Error('invalid key');
  const { sid, eph: serverPublic } = validateHello(hello);
  const clientPrivate = x25519.utils.randomSecretKey();
  const clientPublic = x25519.getPublicKey(clientPrivate);
  const shared = x25519.getSharedSecret(clientPrivate, serverPublic);
  const transcript = concatBytes(
    TRANSCRIPT_LABEL, sid, serverPublic, clientPublic, Uint8Array.of(MODE_BYTES[mode]),
  );
  const keys = deriveKeys(psk, shared, transcript);
  const confirm = chacha20poly1305(keys.c2sConfirm, makeNonce(0), transcript).encrypt(CONFIRM_CLIENT);
  const auth = {
    type: 'crypto_auth',
    v: PROTOCOL_VERSION,
    mode,
    eph: bytesToHex(clientPublic),
    proof: bytesToHex(confirm),
  };
  if (mode === 'device') {
    if (!/^[0-9a-f]{16}$/i.test(String(kid || ''))) throw new Error('invalid device id');
    auth.kid = String(kid).toLowerCase();
  }
  return {
    auth,
    finish(ready) {
      if (!ready || typeof ready !== 'object' || ready.type !== 'crypto_ready' || ready.v !== PROTOCOL_VERSION) {
        throw new Error('invalid server confirmation');
      }
      const proof = hexToBytes(ready.proof);
      const opened = chacha20poly1305(keys.s2cConfirm, makeNonce(0), transcript).decrypt(proof);
      if (!constantTimeEqual(opened, CONFIRM_SERVER)) throw new Error('server proof rejected');
      return makeSession(keys);
    },
  };
}
