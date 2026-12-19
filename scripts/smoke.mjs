#!/usr/bin/env node
// Smoke test against a running PencilBridge server. Read-only: it never sends pointer input.
// Usage: node scripts/smoke.mjs [baseUrl] [token]
// Example: node scripts/smoke.mjs http://127.0.0.1:8770 TESTAB
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const base = (process.argv[2] || process.env.PENCILBRIDGE_URL || 'http://127.0.0.1:8770').replace(/\/$/, '');
const token = process.argv[3] || process.env.PENCILBRIDGE_TOKEN || '';
if (!token) {
  console.error('usage: node scripts/smoke.mjs <baseUrl> <pairing-code>');
  process.exit(2);
}
const wsBase = base.replace(/^http/, 'ws');
const checks = [];
const check = (name, ok, detail) => { checks.push({ name, ok: !!ok, detail }); };

const healthRes = await fetch(base + '/health');
const health = await healthRes.json().catch(() => null);
check('health endpoint', healthRes.ok && health && health.ok === true, health);
const full = health?.stream?.width >= 2 && health?.stream?.height >= 2;
check('stream geometry', full, health?.stream);
check('app-layer encryption advertised', health?.e2e === true, { e2e: health?.e2e, protocol: health?.e2e_protocol });

for (const [path, type, minBytes] of [
  ['/', 'text/html', 1000],
  ['/app.js', 'application/javascript', 5000],
  ['/crypto.js', 'application/javascript', 10000],
  ['/style.css', 'text/css', 2000],
  ['/manifest.webmanifest', 'application/manifest+json', 100],
  ['/icon-180.png', 'image/png', 500],
  ['/icon-512.png', 'image/png', 500],
]) {
  const res = await fetch(base + path);
  const body = await res.arrayBuffer();
  check('asset ' + path, res.ok && (res.headers.get('content-type') || '').includes(type) && body.byteLength >= minBytes, {
    status: res.status, type: res.headers.get('content-type'), bytes: body.byteLength,
  });
}

async function connect(code) {
  return await new Promise((resolve) => {
    const ws = new WebSocket(wsBase + '/ws?k=' + encodeURIComponent(code));
    ws.binaryType = 'arraybuffer';
    const out = { opened: false, hello: null, pong: null, first: null, packets: 0, bytes: 0, tiles: 0, fulls: 0, closed: false, error: false };
    let settled = false;
    const finish = () => { if (settled) return; settled = true; try { ws.close(); } catch {} resolve(out); };
    const timer = setTimeout(finish, 2200);
    ws.onopen = () => { out.opened = true; ws.send(JSON.stringify({ type: 'ping', t: 1.5 })); };
    ws.onmessage = (ev) => {
      if (typeof ev.data === 'string') {
        try { const m = JSON.parse(ev.data); if (m.type === 'hello') out.hello = m; if (m.type === 'pong') out.pong = m; } catch {}
        return;
      }
      const dv = new DataView(ev.data);
      const type = dv.getUint8(0);
      out.packets += 1; out.bytes += ev.data.byteLength;
      if (type === 1) {
        out.fulls += 1;
        if (!out.first) {
          const len = dv.getUint32(12, true);
          const magic = new Uint8Array(ev.data, 16, Math.min(2, len));
          out.first = { width: dv.getUint16(5, true), height: dv.getUint16(7, true), tileSize: dv.getUint16(9, true), quality: dv.getUint8(11), bytes: ev.data.byteLength, jpegMagic: [magic[0], magic[1]] };
        }
      } else if (type === 2) out.tiles += 1;
    };
    ws.onclose = () => { out.closed = true; clearTimeout(timer); finish(); };
    ws.onerror = () => { out.error = true; };
  });
}

function loadCryptoBundle() {
  const file = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../web/crypto.js');
  return new Function(readFileSync(file, 'utf8') + '; return PencilBridgeCrypto;')();
}

async function connectEncrypted(code) {
  const C = loadCryptoBundle();
  const out = { opened: false, hello: null, pong: null, error: null };
  const ws = new WebSocket(wsBase + '/ws?e=1&v=2');
  ws.binaryType = 'arraybuffer';
  let session = null;
  let pending = null;
  let settled = false;
  await new Promise((resolve) => {
    const finish = () => { if (settled) return; settled = true; try { ws.close(); } catch {} resolve(); };
    const timer = setTimeout(finish, 6000);
    const stop = () => { clearTimeout(timer); finish(); };
    ws.onopen = () => { out.opened = true; };
    ws.onclose = stop;
    ws.onerror = () => { out.error = 'websocket error'; stop(); };
    ws.onmessage = async (ev) => {
      try {
        if (!session) {
          if (typeof ev.data !== 'string') return;
          const msg = JSON.parse(ev.data);
          if (msg.type === 'crypto_hello') {
            const psk = await C.derivePinKey(code, msg.salt);
            pending = C.createClientAuth(msg, { mode: 'pin', psk });
            ws.send(JSON.stringify(pending.auth));
          } else if (msg.type === 'crypto_ready') {
            session = pending.finish(msg);
          } else if (msg.type === 'crypto_error') {
            out.error = msg.code || 'crypto_error';
            stop();
          }
          return;
        }
        const plain = session.decrypt(new Uint8Array(ev.data));
        const text = new TextDecoder().decode(plain);
        if (!text.startsWith('{')) return;
        const obj = JSON.parse(text);
        if (obj.type === 'hello') {
          out.hello = obj;
          ws.send(session.encrypt(JSON.stringify({ type: 'ping', t: 1.5 })));
        } else if (obj.type === 'pong') {
          out.pong = obj;
          stop();
        }
      } catch (err) {
        out.error = String((err && err.message) || err);
        stop();
      }
    };
  });
  return out;
}

const bad = await connect('NOTTHE');
check('wrong pairing code rejected', bad.opened === false, { opened: bad.opened });

const good = await connect(token);
check('websocket opens with pairing code', good.opened, { opened: good.opened });
check('hello message', good.hello?.type === 'hello' && good.hello?.protocol === 1, good.hello);
check('ping / pong', good.pong?.type === 'pong' && typeof good.pong?.input === 'boolean', good.pong);
check('full JPEG frame received', good.first && good.first.jpegMagic[0] === 0xFF && good.first.jpegMagic[1] === 0xD8, good.first);
check('stream packet counters', good.packets >= 1 && good.bytes > 1000, { packets: good.packets, fulls: good.fulls, tiles: good.tiles, bytes: good.bytes });

if (health?.e2e === true) {
  const enc = await connectEncrypted(token);
  check('encrypted websocket opens with pairing code', enc.opened && !enc.error, { opened: enc.opened, error: enc.error });
  check('encrypted hello received', enc.hello?.type === 'hello' && enc.hello?.protocol === 1, enc.hello);
  check('encrypted ping / pong', enc.pong?.type === 'pong' && typeof enc.pong?.input === 'boolean', enc.pong);
}

const failed = checks.filter(c => !c.ok);
console.log(JSON.stringify({ base, checks, result: failed.length ? 'FAIL' : 'PASS' }, null, 2));
process.exit(failed.length ? 1 : 0);
