// End-to-end check of the browser crypto bundle against a live PencilBridge
// server. Usage: node scripts/crypto/e2e.mjs <wsBase> <pairingCode> <qrSecretHex>
// Exits 0 on pass (or if this Node version lacks a global WebSocket).
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import path from 'node:path';

const [wsBase, token, qrSecret] = process.argv.slice(2);
if (!wsBase || !token || !qrSecret) {
  console.error('usage: node scripts/crypto/e2e.mjs <wsBase> <pairingCode> <qrSecretHex>');
  process.exit(2);
}
if (typeof WebSocket !== 'function') {
  console.log(JSON.stringify({ result: 'SKIPPED', reason: 'global WebSocket unavailable' }));
  process.exit(0);
}

const here = path.dirname(fileURLToPath(import.meta.url));
const bundle = readFileSync(path.resolve(here, '../../web/crypto.js'), 'utf8');
const C = new Function(bundle + '; return PencilBridgeCrypto;')();
const dec = new TextDecoder();

async function openSocket() {
  const ws = new WebSocket(wsBase + '/ws?e=1&v=2');
  ws.binaryType = 'arraybuffer';
  const queue = [];
  let waiter = null;
  let closed = false;
  ws.addEventListener('message', (ev) => {
    const item = { data: ev.data };
    if (waiter) { const w = waiter; waiter = null; w(item); }
    else queue.push(item);
  });
  ws.addEventListener('close', () => { closed = true; if (waiter) { const w = waiter; waiter = null; w(null); } });
  const opened = await new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('open timeout')), 4000);
    ws.addEventListener('open', () => { clearTimeout(timer); resolve(true); });
    ws.addEventListener('error', () => { clearTimeout(timer); reject(new Error('open failed')); });
  });
  assert.equal(opened, true);
  async function next(timeoutMs = 4000) {
    if (queue.length) return queue.shift();
    if (closed) return null;
    return await new Promise((resolve) => {
      const timer = setTimeout(() => { waiter = null; resolve(null); }, timeoutMs);
      waiter = (item) => { clearTimeout(timer); resolve(item); };
    });
  }
  async function nextObject(timeoutMs = 12000) {
    while (true) {
      const item = await next(timeoutMs);
      if (!item) throw new Error('timed out waiting for handshake message');
      if (typeof item.data !== 'string') throw new Error('expected text handshake message');
      return JSON.parse(item.data);
    }
  }
  return { ws, next, nextObject };
}

async function expectCryptoError(connect, expectedCode) {
  const sock = await openSocket();
  const hello = await sock.nextObject();
  const pending = await connect(hello);
  sock.ws.send(JSON.stringify(pending.auth));
  const reply = await sock.nextObject();
  assert.equal(reply.type, 'crypto_error');
  assert.equal(reply.code, expectedCode);
  sock.ws.close();
}

async function openEncrypted(mode, options) {
  const sock = await openSocket();
  const hello = await sock.nextObject();
  assert.equal(hello.type, 'crypto_hello');
  assert.equal(hello.v, 1);
  let authOptions;
  if (mode === 'pin') {
    const psk = await C.derivePinKey(options.code, hello.salt);
    authOptions = { mode: 'pin', psk };
  } else if (mode === 'qr') {
    authOptions = { mode: 'qr', psk: C.qrKey(options.secret) };
  } else if (mode === 'device') {
    const keys = C.deviceKeys(options.deviceToken);
    authOptions = { mode: 'device', psk: keys.psk, kid: keys.kid };
  }
  const pending = C.createClientAuth(hello, authOptions);
  sock.ws.send(JSON.stringify(pending.auth));
  const ready = await sock.nextObject();
  assert.equal(ready.type, 'crypto_ready');
  const session = pending.finish(ready);
  let sawHello = null;
  async function nextDecoded(timeoutMs = 4000) {
    while (true) {
      const item = await sock.next(timeoutMs);
      if (!item) throw new Error('timed out waiting for encrypted frame');
      if (typeof item.data === 'string') continue; // ignore any stray text
      const bytes = new Uint8Array(item.data);
      const plain = session.decrypt(bytes);
      if (plain.length && plain[0] === 0x7B) return JSON.parse(dec.decode(plain));
      // Stream packet; not expected in this capture-less test.
    }
  }
  async function sendJson(value) {
    sock.ws.send(session.encrypt(JSON.stringify(value)));
  }
  // First encrypted server message is hello.
  sawHello = await nextDecoded();
  assert.equal(sawHello.type, 'hello');
  return { sock, session, sendJson, nextDecoded };
}

async function pingPong(conn) {
  await conn.sendJson({ type: 'ping', t: 1.5 });
  const pong = await conn.nextDecoded();
  assert.equal(pong.type, 'pong');
  assert.equal(pong.t, 1.5);
  assert.equal(typeof pong.input, 'boolean');
}

// 1. Wrong code is refused (and counted as one failed PIN attempt).
await expectCryptoError(async (hello) => {
  const psk = await C.derivePinKey('WRONGX', hello.salt);
  return C.createClientAuth(hello, { mode: 'pin', psk });
}, 'bad_credential');
// A wrong QR secret is refused too.
await expectCryptoError(async (hello) => C.createClientAuth(hello, { mode: 'qr', psk: C.qrKey('00'.repeat(32)) }), 'bad_credential');

// 2. Correct pairing code (Argon2id) authenticates, pings, and trusts this device.
const pin = await openEncrypted('pin', { code: token });
await pingPong(pin);
await pin.sendJson({ type: 'trust', name: 'Node E2E' });
const trusted = await pin.nextDecoded();
assert.equal(trusted.type, 'trusted');
assert.equal(trusted.name, 'Node E2E');
const deviceToken = trusted.token;
assert.equal(deviceToken.length, 64);
pin.sock.ws.close();

// 3. Trusted-device reconnect uses the derived kid/PSK (no token in URL) and revokes.
const device = await openEncrypted('device', { deviceToken });
await pingPong(device);
await device.sendJson({ type: 'untrust', token: deviceToken });
const untrusted = await device.nextDecoded();
assert.equal(untrusted.type, 'untrusted');
assert.equal(untrusted.revoked, true);
device.sock.ws.close();

// 4. QR invite secret authenticates without Argon2.
const qr = await openEncrypted('qr', { secret: qrSecret });
await pingPong(qr);
qr.sock.ws.close();

console.log(JSON.stringify({ result: 'PASS', modes: ['pin', 'device', 'qr'], rejected: ['pin', 'qr'] }));
