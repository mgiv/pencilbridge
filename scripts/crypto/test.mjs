// Node self-test for the browser crypto bundle (no network).
// Run: npm test  (in scripts/crypto) or node scripts/crypto/test.mjs
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import path from 'node:path';
import { chacha20poly1305 } from '@noble/ciphers/chacha.js';
import { x25519 } from '@noble/curves/ed25519.js';
import { hkdf } from '@noble/hashes/hkdf.js';
import { sha256 } from '@noble/hashes/sha2.js';
import { randomBytes } from '@noble/hashes/utils.js';

const here = path.dirname(fileURLToPath(import.meta.url));
const code = readFileSync(path.resolve(here, '../../web/crypto.js'), 'utf8');
const C = new Function(code + '; return PencilBridgeCrypto;')();
const enc = new TextEncoder();
const dec = new TextDecoder();

const LABEL = enc.encode('pencilbridge-e2e-v1');
const CLIENT_CONFIRM = enc.encode('pencilbridge-v1-confirm-client');
const SERVER_CONFIRM = enc.encode('pencilbridge-v1-confirm-server');
const MODE_BYTE = { pin: 1, qr: 2, device: 3 };

function concat(...parts) {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let off = 0;
  for (const p of parts) { out.set(p, off); off += p.length; }
  return out;
}
function nonce(counter) {
  const n = new Uint8Array(12);
  const dv = new DataView(n.buffer);
  dv.setUint32(4, counter >>> 0, true);
  dv.setUint32(8, Math.floor(counter / 4294967296) >>> 0, true);
  return n;
}
function transcript(sid, serverPub, clientPub, mode) {
  return concat(LABEL, sid, serverPub, clientPub, Uint8Array.of(MODE_BYTE[mode]));
}
function derive(psk, shared, info) {
  const okm = hkdf(sha256, shared, psk, info, 128);
  return { c2sKey: okm.slice(0, 32), s2cKey: okm.slice(32, 64), c2sConfirm: okm.slice(64, 96), s2cConfirm: okm.slice(96, 128) };
}

// Argon2id vector shared with src/crypto.rs.
const pinKey = await C.derivePinKey('test-ab', '07'.repeat(16));
assert.equal(C.bytesToHex(pinKey), '2204cf12528e3b25d70305d7fba03a3d08d37bb2b4df4938150839161b350a41');

// Device derivation vector shared with src/crypto.rs.
const dev = C.deviceKeys('0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef');
assert.equal(dev.kid, '8a38db0f94a2eaf2');
assert.equal(C.bytesToHex(dev.psk), '944c411d56f66d7bff05dcd3ec8d531011f88c451bf5f2d573727e3c13f4f9e9');

assert.equal(C.randomSecretHex().length, 64);
assert.equal(C.qrKey('ab'.repeat(32)).length, 32);
assert.throws(() => C.validateHello({ type: 'crypto_hello', v: 1, sid: '00'.repeat(16), eph: '00'.repeat(32), salt: '00'.repeat(16), kdf: { m: 1, t: 1, p: 1 } }));

async function roundTrip(mode) {
  const serverPrivate = x25519.utils.randomSecretKey();
  const serverPublic = x25519.getPublicKey(serverPrivate);
  const sid = randomBytes(16);
  const salt = randomBytes(16);
  const hello = {
    type: 'crypto_hello', v: 1,
    sid: C.bytesToHex(sid), eph: C.bytesToHex(serverPublic), salt: C.bytesToHex(salt),
    kdf: { ...C.KDF },
  };
  let psk, kid;
  if (mode === 'pin') psk = await C.derivePinKey('TESTAB', hello.salt);
  if (mode === 'qr') psk = C.qrKey(C.randomSecretHex());
  if (mode === 'device') { const keys = C.deviceKeys('0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'); psk = keys.psk; kid = keys.kid; }
  const pending = C.createClientAuth(hello, { mode, psk, kid });
  assert.equal(pending.auth.type, 'crypto_auth');
  assert.equal(pending.auth.mode, mode);
  if (mode === 'device') assert.equal(pending.auth.kid, kid); else assert.equal(pending.auth.kid, undefined);

  const clientPublic = C.hexToBytes(pending.auth.eph, 32);
  const shared = x25519.getSharedSecret(serverPrivate, clientPublic);
  const info = transcript(sid, serverPublic, clientPublic, mode);
  const keys = derive(psk, shared, info);
  const proof = C.hexToBytes(pending.auth.proof);
  const opened = chacha20poly1305(keys.c2sConfirm, nonce(0), info).decrypt(proof);
  assert.deepEqual(opened, CLIENT_CONFIRM);
  const serverProof = chacha20poly1305(keys.s2cConfirm, nonce(0), info).encrypt(SERVER_CONFIRM);
  const ready = { type: 'crypto_ready', v: 1, proof: C.bytesToHex(serverProof) };

  const session = pending.finish(ready);
  // Client -> server record.
  const record = session.encrypt('{"type":"ping","t":1.5}');
  assert.equal(record[0], C.RECORD_VERSION);
  assert.equal(dec.decode(chacha20poly1305(keys.c2sKey, nonce(0), Uint8Array.of(C.RECORD_VERSION)).decrypt(record.subarray(1))), '{"type":"ping","t":1.5}');
  // Server -> client record.
  const serverRecord = chacha20poly1305(keys.s2cKey, nonce(0), Uint8Array.of(C.RECORD_VERSION)).encrypt(enc.encode('{"type":"pong"}'));
  const framed = concat(Uint8Array.of(C.RECORD_VERSION), serverRecord);
  assert.equal(dec.decode(session.decrypt(framed)), '{"type":"pong"}');
  // Replay/tamper checks.
  assert.throws(() => session.decrypt(framed));
  const tampered = session.encrypt('secret');
  tampered[1] ^= 1;
  assert.throws(() => session.decrypt(tampered));

  // Wrong server confirmation is rejected.
  const bad = C.createClientAuth(hello, { mode, psk, kid });
  const badReady = { ...ready, proof: C.bytesToHex(randomBytes(serverProof.length)) };
  assert.throws(() => bad.finish(badReady));
}

await roundTrip('pin');
await roundTrip('qr');
await roundTrip('device');
console.log('crypto bundle tests passed (pin, qr, device)');
