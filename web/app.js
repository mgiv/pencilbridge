/* PencilBridge iPad client: LAN screen stream renderer, pointer capture, touch gestures. */
(() => {
  'use strict';

  const TOKEN_KEY = 'pencilbridge.token';
  const DEVICE_KEY = 'pencilbridge.device';
  const SETTINGS_KEY = 'pencilbridge.settings';
  const MIN_ZOOM = 1;
  const MAX_ZOOM = 4;
  const ZOOM_STEP = 1.3;
  const HOVER_MIN_INTERVAL_MS = 12;

  const $ = (id) => document.getElementById(id);
  const els = {
    app: $('app'), stage: $('stage'), viewport: $('viewport'), canvas: $('screen'),
    emptyHint: $('emptyHint'), emptyHintText: $('emptyHintText'), ring: $('ring'),
    pauseChip: $('pauseChip'), statusPill: $('statusPill'), statusText: $('statusText'),
    toolbar: $('toolbar'), zoomOut: $('zoomOut'), zoomIn: $('zoomIn'), zoomFit: $('zoomFit'), zoomReadout: $('zoomReadout'),
    openSettings: $('openSettings'), fullscreenBtn: $('fullscreenBtn'), stats: $('stats'),
    connect: $('connect'), connectForm: $('connectForm'), codeInput: $('codeInput'), connectError: $('connectError'), connectBtn: $('connectBtn'),
    reconnect: $('reconnect'), reconnectTitle: $('reconnectTitle'), reconnectDetail: $('reconnectDetail'), retryBtn: $('retryBtn'), changeCodeBtn: $('changeCodeBtn'),
    settingsBackdrop: $('settingsBackdrop'), settingsSheet: $('settingsSheet'), closeSettings: $('closeSettings'), doneSettings: $('doneSettings'),
    optTouch: $('optTouch'), optHover: $('optHover'), optRing: $('optRing'), optStats: $('optStats'), optTrust: $('optTrust'), trustDesc: $('trustDesc'), disconnectBtn: $('disconnectBtn'),
    toast: $('toast'),
  };
  const toolButtons = Array.from(document.querySelectorAll('.tool[data-tool]'));

  const state = {
    token: '',
    deviceToken: '',
    trusted: false,
    trustPending: false,
    preferCodeOnce: false,
    ws: null,
    connected: false,
    connecting: false,
    hasEverConnected: false,
    attemptId: 0,
    session: 0,
    retryTimer: 0,
    retryDelay: 1000,
    pingTimer: 0,
    lastPongAt: 0,
    rtt: null,
    inputEnabled: true,
    wakeLock: null,

    streamW: 1280,
    streamH: 800,
    tileSize: 128,
    hasFull: false,
    hasFrameEver: false,
    ctx: null,
    decodeChain: Promise.resolve(),
    pendingDecodes: 0,

    tool: 'left',
    zoom: 1,
    panX: 0,
    panY: 0,
    layoutRaf: 0,

    pen: null,
    lastPenX: 0.5,
    lastPenY: 0.5,
    touches: new Map(),
    gesture: null,

    ring: { x: 0, y: 0, hasPos: false, visible: false, down: false },
    lastHoverAt: 0,
    hoverPending: null,
    hoverRaf: 0,
    pointerSeq: 0,
    lastPauseToastAt: 0,

    settings: { touchDraws: false, hoverCursor: true, showRing: true, showStats: false },
    stats: { windowStart: performance.now(), windowCount: 0, windowBytes: 0, pps: 0, mbps: 0, full: 0, tiles: 0, lastPacketAt: 0 },
    toastTimer: 0,
    sheetOpen: false,
  };

  // ---------- storage helpers ----------

  function storageGet(key) {
    try { return localStorage.getItem(key); } catch (_) { return null; }
  }
  function storageSet(key, value) {
    try { localStorage.setItem(key, value); } catch (_) {}
  }
  function storageRemove(key) {
    try { localStorage.removeItem(key); } catch (_) {}
  }
  function normalizeCode(value) {
    return String(value || '').toUpperCase().replace(/[^A-Z]/g, '');
  }
  function normalizeDeviceToken(value) {
    return String(value || '').trim().toLowerCase().replace(/[^0-9a-f]/g, '').slice(0, 64);
  }
  function clamp(v, lo, hi) { return Math.min(hi, Math.max(lo, v)); }

  // ---------- settings ----------

  function loadSettings() {
    const raw = storageGet(SETTINGS_KEY);
    if (!raw) return;
    try {
      const parsed = JSON.parse(raw);
      for (const key of Object.keys(state.settings)) {
        if (typeof parsed[key] === 'boolean') state.settings[key] = parsed[key];
      }
    } catch (_) {}
  }
  function saveSettings() {
    storageSet(SETTINGS_KEY, JSON.stringify(state.settings));
  }
  function applySettingsUi() {
    els.optTouch.setAttribute('aria-checked', String(state.settings.touchDraws));
    els.optHover.setAttribute('aria-checked', String(state.settings.hoverCursor));
    els.optRing.setAttribute('aria-checked', String(state.settings.showRing));
    els.optStats.setAttribute('aria-checked', String(state.settings.showStats));
    applyRing();
    refreshHud();
    applyTrustUi();
  }
  function applyTrustUi() {
    if (!els.optTrust) return;
    els.optTrust.setAttribute('aria-checked', String(state.trusted));
    els.optTrust.setAttribute('aria-busy', String(state.trustPending));
    if (els.trustDesc) {
      els.trustDesc.textContent = state.trustPending
        ? 'Updating trusted device...'
        : state.trusted
          ? 'This iPad can reconnect without the pairing code.'
          : 'Remember this iPad so it can reconnect without the pairing code.';
    }
  }
  function toggleSetting(name) {
    if (!Object.prototype.hasOwnProperty.call(state.settings, name)) return;
    state.settings[name] = !state.settings[name];
    if (name === 'touchDraws' && !state.settings.touchDraws) cancelTouchDrawIfAny();
    if (name === 'hoverCursor' && !state.settings.hoverCursor) clearHoverQueue();
    saveSettings();
    applySettingsUi();
  }

  // ---------- status, overlay, toast ----------

  function formatMs(ms) {
    if (ms == null) return '';
    return ms < 1 ? '<1 ms' : Math.round(ms) + ' ms';
  }
  function updateStatus() {
    let kind = 'offline';
    let text = 'Offline';
    if (state.connected) {
      kind = 'connected';
      text = state.rtt == null ? 'Live' : 'Live · ' + formatMs(state.rtt);
    } else if (state.connecting) {
      kind = 'connecting';
      text = 'Connecting…';
    }
    els.statusPill.dataset.state = kind;
    els.statusText.textContent = text;
    els.pauseChip.hidden = !(state.connected && !state.inputEnabled);
  }
  function updateEmptyHint() {
    const show = state.connected && !state.hasFrameEver;
    els.emptyHint.hidden = !show;
    if (show) els.emptyHintText.textContent = 'Starting the screen stream…';
  }
  function toast(text, durationMs = 2400) {
    els.toast.textContent = text;
    els.toast.classList.add('show');
    clearTimeout(state.toastTimer);
    state.toastTimer = setTimeout(() => els.toast.classList.remove('show'), durationMs);
  }
  function setConnectBusy(busy) {
    els.connectBtn.disabled = !!busy;
    els.connectBtn.textContent = busy ? 'Connecting…' : 'Connect';
    els.codeInput.disabled = !!busy;
  }
  function showConnect(prefill, error, focus = false) {
    els.reconnect.hidden = true;
    els.connect.hidden = false;
    els.codeInput.value = normalizeCode(prefill || state.token || '').slice(0, 12);
    els.codeInput.placeholder = state.deviceToken && !els.codeInput.value ? 'Trusted device - tap Connect' : 'ABCDEF';
    els.connectError.textContent = error || '';
    setConnectBusy(false);
    updateStatus();
    if (focus) {
      setTimeout(() => {
        if (els.connect.hidden) return;
        try { els.codeInput.focus({ preventScroll: true }); els.codeInput.select(); } catch (_) {}
      }, 80);
    }
  }
  function showReconnect(title, detail, opts = {}) {
    els.connect.hidden = true;
    els.reconnect.hidden = false;
    els.reconnectTitle.textContent = title;
    els.reconnectDetail.textContent = detail;
    const showRetry = opts.retry !== false;
    els.retryBtn.hidden = !showRetry;
    els.retryBtn.disabled = !!opts.busy;
    els.retryBtn.textContent = opts.busy ? 'Checking…' : 'Retry now';
    updateStatus();
  }

  // ---------- ring & canvas ----------

  function applyRing() {
    const show = state.settings.showRing && state.ring.visible;
    els.ring.classList.toggle('visible', show);
    els.ring.classList.toggle('down', show && state.ring.down);
    if (state.ring.hasPos) {
      els.ring.style.transform = 'translate3d(' + state.ring.x.toFixed(2) + 'px,' + state.ring.y.toFixed(2) + 'px,0)';
    }
    els.canvas.classList.toggle('no-ring', !state.settings.showRing);
  }
  function setRing(clientX, clientY, visible, down) {
    if (visible) {
      state.ring.x = clientX;
      state.ring.y = clientY;
      state.ring.hasPos = true;
    }
    state.ring.visible = !!visible;
    state.ring.down = !!down;
    applyRing();
  }

  function getViewportRect() {
    return els.viewport.getBoundingClientRect();
  }
  function baseLayout() {
    const vp = getViewportRect();
    const sw = state.streamW || 1280;
    const sh = state.streamH || 800;
    const availW = Math.max(1, vp.width);
    const availH = Math.max(1, vp.height);
    const baseScale = Math.min(availW / sw, availH / sh);
    return {
      vp, sw, sh, availW, availH, baseScale,
      cx: vp.left + vp.width / 2,
      cy: vp.top + vp.height / 2,
    };
  }
  function clampPan() {
    const b = baseLayout();
    const dispW = b.sw * b.baseScale * state.zoom;
    const dispH = b.sh * b.baseScale * state.zoom;
    const maxX = Math.max(0, (dispW - b.availW) / 2);
    const maxY = Math.max(0, (dispH - b.availH) / 2);
    state.panX = clamp(state.panX, -maxX, maxX);
    state.panY = clamp(state.panY, -maxY, maxY);
  }
  function layoutCanvas() {
    const b = baseLayout();
    const dispW = b.sw * b.baseScale * state.zoom;
    const dispH = b.sh * b.baseScale * state.zoom;
    const cx = b.cx + state.panX;
    const cy = b.cy + state.panY;
    els.canvas.style.width = dispW.toFixed(2) + 'px';
    els.canvas.style.height = dispH.toFixed(2) + 'px';
    els.canvas.style.left = (cx - dispW / 2).toFixed(2) + 'px';
    els.canvas.style.top = (cy - dispH / 2).toFixed(2) + 'px';
    els.zoomReadout.textContent = Math.round(state.zoom * 100) + '%';
  }
  function scheduleLayout() {
    if (state.layoutRaf) return;
    state.layoutRaf = requestAnimationFrame(() => {
      state.layoutRaf = 0;
      clampPan();
      layoutCanvas();
    });
  }
  function zoomTo(newZoom, focalX, focalY) {
    const target = clamp(newZoom, MIN_ZOOM, MAX_ZOOM);
    if (Math.abs(target - state.zoom) < 0.0005) return;
    const b = baseLayout();
    const fx = (focalX == null) ? b.cx : focalX;
    const fy = (focalY == null) ? b.cy : focalY;
    const s = target / state.zoom;
    state.panX = (fx - b.cx) - (fx - b.cx - state.panX) * s;
    state.panY = (fy - b.cy) - (fy - b.cy - state.panY) * s;
    state.zoom = target;
    clampPan();
    layoutCanvas();
  }
  function zoomBy(factor) { zoomTo(state.zoom * factor); }
  function fitScreen() {
    state.zoom = 1;
    state.panX = 0;
    state.panY = 0;
    layoutCanvas();
  }

  // ---------- JPEG decoding & packet application ----------

  async function decodeJpeg(blob) {
    if (typeof createImageBitmap === 'function') {
      try { return await createImageBitmap(blob); } catch (_) { /* fall through */ }
    }
    return await new Promise((resolve, reject) => {
      const url = URL.createObjectURL(blob);
      const img = new Image();
      img.onload = () => { URL.revokeObjectURL(url); resolve(img); };
      img.onerror = (err) => { URL.revokeObjectURL(url); reject(err); };
      img.src = url;
    });
  }
  function closeBitmap(bitmap) {
    if (bitmap && typeof bitmap.close === 'function') {
      try { bitmap.close(); } catch (_) {}
    }
  }
  function notePacket(bytes, isFull) {
    const s = state.stats;
    s.windowCount += 1;
    s.windowBytes += bytes;
    s.lastPacketAt = performance.now();
    if (isFull) s.full += 1; else s.tiles += 1;
  }
  function enqueuePacket(buffer) {
    const session = state.session;
    state.pendingDecodes += 1;
    state.decodeChain = state.decodeChain
      .then(async () => {
        if (session !== state.session) return;
        await applyPacket(buffer, session);
      })
      .catch((err) => { console.warn('PencilBridge packet error', err); })
      .finally(() => { state.pendingDecodes = Math.max(0, state.pendingDecodes - 1); });
  }

  const PEER_MARK = 1;
  async function applyPacket(buffer, session) {
    if (!(buffer instanceof ArrayBuffer) || buffer.byteLength < 1) return;
    const dv = new DataView(buffer);
    const type = dv.getUint8(0);

    if (type === PEER_MARK && buffer.byteLength >= 16) {
      // Full frame: [1][seq u32][w u16][h u16][tile_size u16][quality u8][len u32][jpeg...]
      const seq = dv.getUint32(1, true);
      const width = dv.getUint16(5, true);
      const height = dv.getUint16(7, true);
      const tileSize = dv.getUint16(9, true);
      const quality = dv.getUint8(11);
      const len = dv.getUint32(12, true);
      if (len === 0 || 16 + len !== buffer.byteLength) return;
      const blob = new Blob([new Uint8Array(buffer, 16, len)], { type: 'image/jpeg' });
      const bitmap = await decodeJpeg(blob);
      if (session !== state.session) { closeBitmap(bitmap); return; }
      const dimsChanged = width !== state.streamW || height !== state.streamH;
      if (els.canvas.width !== width || els.canvas.height !== height) {
        els.canvas.width = width;
        els.canvas.height = height;
      }
      state.streamW = width;
      state.streamH = height;
      state.tileSize = tileSize;
      const ctx = els.canvas.getContext('2d', { alpha: false, desynchronized: true });
      state.ctx = ctx;
      ctx.imageSmoothingEnabled = true;
      ctx.imageSmoothingQuality = 'high';
      ctx.drawImage(bitmap, 0, 0, width, height);
      closeBitmap(bitmap);
      if (dimsChanged && state.hasFull) {
        state.zoom = 1;
        state.panX = 0;
        state.panY = 0;
      }
      state.hasFull = true;
      state.hasFrameEver = true;
      els.canvas.classList.add('visible');
      els.canvas.dataset.seq = String(seq);
      els.canvas.dataset.quality = String(quality);
      els.emptyHint.hidden = true;
      state.stats.lastFullSeq = seq;
      clampPan();
      layoutCanvas();
      notePacket(buffer.byteLength, true);
      return;
    }

    if (type === 3 && buffer.byteLength >= 24) {
      // Band of a full frame:
      // [3][seq u32][band_index u16][band_count u16][w u16][h u16][tile_size u16]
      // [quality u8][y u16][band_h u16][len u32][jpeg...]
      const seq = dv.getUint32(1, true);
      const bandIndex = dv.getUint16(5, true);
      const bandCount = dv.getUint16(7, true);
      const width = dv.getUint16(9, true);
      const height = dv.getUint16(11, true);
      const tileSize = dv.getUint16(13, true);
      const quality = dv.getUint8(15);
      const y = dv.getUint16(16, true);
      const bandH = dv.getUint16(18, true);
      const len = dv.getUint32(20, true);
      if (len === 0 || 24 + len !== buffer.byteLength || bandCount === 0 || bandIndex >= bandCount) return;
      const blob = new Blob([new Uint8Array(buffer, 24, len)], { type: 'image/jpeg' });
      const bitmap = await decodeJpeg(blob);
      if (session !== state.session) { closeBitmap(bitmap); return; }
      const dimsChanged = width !== state.streamW || height !== state.streamH;
      if (els.canvas.width !== width || els.canvas.height !== height) {
        els.canvas.width = width;
        els.canvas.height = height;
      }
      state.streamW = width;
      state.streamH = height;
      state.tileSize = tileSize;
      const ctx = els.canvas.getContext('2d', { alpha: false, desynchronized: true });
      state.ctx = ctx;
      ctx.imageSmoothingEnabled = true;
      ctx.imageSmoothingQuality = 'high';
      ctx.drawImage(bitmap, 0, y, width, bandH);
      closeBitmap(bitmap);
      if (bandIndex === 0) {
        if (dimsChanged && state.hasFull) {
          state.zoom = 1;
          state.panX = 0;
          state.panY = 0;
        }
        state.hasFull = true;
        state.hasFrameEver = true;
        els.canvas.classList.add('visible');
        els.canvas.dataset.quality = String(quality);
        els.emptyHint.hidden = true;
        state.stats.lastFullSeq = seq;
        clampPan();
        layoutCanvas();
      }
      els.canvas.dataset.seq = String(seq);
      notePacket(buffer.byteLength, bandIndex === 0);
      return;
    }

    if (type === 2 && buffer.byteLength >= 19) {
      // Tile: [2][seq u32][index u16][x u16][y u16][w u16][h u16][len u32][jpeg...]
      if (!state.hasFull || !state.ctx) return;
      const x = dv.getUint16(7, true);
      const y = dv.getUint16(9, true);
      const w = dv.getUint16(11, true);
      const h = dv.getUint16(13, true);
      const len = dv.getUint32(15, true);
      if (len === 0 || 19 + len !== buffer.byteLength) return;
      const seq = dv.getUint32(1, true);
      const blob = new Blob([new Uint8Array(buffer, 19, len)], { type: 'image/jpeg' });
      const bitmap = await decodeJpeg(blob);
      if (session !== state.session || !state.hasFull || !state.ctx) { closeBitmap(bitmap); return; }
      state.ctx.drawImage(bitmap, x, y, w, h);
      closeBitmap(bitmap);
      const tiles = dv.getUint16(5, true);
      els.canvas.dataset.lastTile = String(tiles);
      els.canvas.dataset.seq = String(seq);
      notePacket(buffer.byteLength, false);
    }
  }

  // ---------- HUD ----------

  function refreshHud() {
    const s = state.stats;
    const now = performance.now();
    const elapsed = now - s.windowStart;
    if (elapsed >= 500) {
      s.pps = s.windowCount * 1000 / elapsed;
      s.mbps = s.windowBytes * 8 / (elapsed * 1000);
      s.windowCount = 0;
      s.windowBytes = 0;
      s.windowStart = now;
    }
    const show = state.settings.showStats && state.connected;
    els.stats.hidden = !show;
    if (!show) return;
    const idle = now - s.lastPacketAt > 1500;
    const pps = idle ? 0 : Math.round(s.pps);
    const mbps = idle ? '0.0' : s.mbps.toFixed(1);
    const rtt = state.rtt == null ? '—' : formatMs(state.rtt);
    const res = state.hasFull ? state.streamW + '×' + state.streamH : 'waiting for frame';
    let text = res + ' · ' + pps + ' pkt/s · ' + mbps + ' Mbps\nRTT ' + rtt + ' · full ' + s.full + ' · tiles ' + s.tiles;
    if (state.pendingDecodes > 3) text += ' · queue ' + state.pendingDecodes;
    if (!state.inputEnabled) text += '\ninput paused on PC';
    els.stats.textContent = text;
  }

  // ---------- connection ----------

  function wsUrl(code, deviceToken) {
    const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
    const query = deviceToken
      ? 'd=' + encodeURIComponent(deviceToken)
      : 'k=' + encodeURIComponent(code);
    return proto + '//' + location.host + '/ws?' + query + '&v=2';
  }

  function deviceName() {
    const ua = navigator.userAgent || '';
    const device = /iPad/.test(ua) ? 'iPad'
      : /iPhone/.test(ua) ? 'iPhone'
      : /Macintosh/.test(ua) ? 'Mac'
      : /Android/.test(ua) ? 'Android'
      : /Windows/.test(ua) ? 'Windows'
      : 'Browser';
    const browser = /Edge/.test(ua) ? 'Edge'
      : /CriOS|Chrome/.test(ua) ? 'Chrome'
      : /Firefox/.test(ua) ? 'Firefox'
      : /Safari/.test(ua) ? 'Safari'
      : 'browser';
    return device + ' ' + browser;
  }

  function toggleTrust() {
    if (state.trustPending) return;
    if (!state.connected || !state.ws || state.ws.readyState !== WebSocket.OPEN) {
      toast('Connect to your PC first.');
      applyTrustUi();
      return;
    }
    const payload = state.trusted
      ? { type: 'untrust', token: state.deviceToken }
      : { type: 'trust', name: deviceName() };
    state.trustPending = true;
    applyTrustUi();
    try {
      state.ws.send(JSON.stringify(payload));
    } catch (_) {
      state.trustPending = false;
      applyTrustUi();
      toast('Could not update trusted device.');
    }
  }

  async function probeHealth() {
    const ctrl = typeof AbortController !== 'undefined' ? new AbortController() : null;
    const timer = ctrl ? setTimeout(() => ctrl.abort(), 2500) : 0;
    try {
      const res = await fetch('/health', { cache: 'no-store', signal: ctrl ? ctrl.signal : undefined });
      return res.ok;
    } catch (_) {
      return false;
    } finally {
      clearTimeout(timer);
    }
  }

  function scheduleRetry(delayMs) {
    clearTimeout(state.retryTimer);
    state.retryTimer = setTimeout(() => {
      state.retryTimer = 0;
      attemptConnect();
    }, Math.max(300, delayMs));
  }

  function abortSocket() {
    stopPing();
    if (state.pen && state.ws && state.ws.readyState === WebSocket.OPEN) {
      sendPointerMessage('cancel', state.lastPenX, state.lastPenY, state.pen.button, 0, state.pen.pointerType);
    }
    const ws = state.ws;
    state.ws = null;
    state.attemptId += 1;
    state.connected = false;
    state.connecting = false;
    state.session += 1;
    clearTimeout(state.retryTimer);
    state.retryTimer = 0;
    if (ws) {
      ws.onopen = null; ws.onmessage = null; ws.onclose = null; ws.onerror = null;
      try { ws.close(); } catch (_) {}
    }
    resetInputState();
    updateEmptyHint();
    updateStatus();
  }

  async function attemptConnect() {
    if (state.connecting) return;
    if (state.ws && (state.ws.readyState === WebSocket.OPEN || state.ws.readyState === WebSocket.CONNECTING)) return;
    const useDevice = !!state.deviceToken && !state.preferCodeOnce;
    const credential = useDevice ? state.deviceToken : state.token;
    if (!credential) { showConnect('', ''); return; }
    clearTimeout(state.retryTimer);
    state.retryTimer = 0;
    state.connecting = true;
    const attemptId = ++state.attemptId;
    if (!els.connect.hidden) {
      setConnectBusy(true);
    } else {
      showReconnect('Connecting…', 'Looking for PencilBridge on your PC.', { retry: true, busy: true });
    }
    updateStatus();

    const healthy = await probeHealth();
    if (attemptId !== state.attemptId) return;
    if (!healthy) {
      state.connecting = false;
      if (!els.connect.hidden) {
        setConnectBusy(false);
        els.connectError.textContent = 'Cannot reach PencilBridge. Check that it is open on your PC and that both devices are on the same Wi-Fi.';
      } else {
        showReconnect('Waiting for your PC', 'Open PencilBridge on your computer and keep this screen nearby. Retrying automatically…', { retry: true });
        state.retryDelay = Math.min(Math.max(state.retryDelay, 1000) * 1.4, 3000);
        scheduleRetry(state.retryDelay);
      }
      updateStatus();
      return;
    }

    const auth = { kind: useDevice ? 'device' : 'code', value: credential };
    state.preferCodeOnce = false;
    let ws;
    try {
      ws = new WebSocket(wsUrl(auth.kind === 'code' ? auth.value : '', auth.kind === 'device' ? auth.value : ''));
    } catch (_) {
      state.connecting = false;
      if (!els.connect.hidden) {
        setConnectBusy(false);
        els.connectError.textContent = 'Could not open the connection. Check the address and try again.';
      } else {
        showReconnect('Waiting for your PC', 'Retrying automatically…', { retry: true });
        scheduleRetry(1500);
      }
      updateStatus();
      return;
    }
    ws.binaryType = 'arraybuffer';
    state.ws = ws;
    let opened = false;
    const handshakeTimer = setTimeout(() => {
      if (state.ws === ws && !opened) { try { ws.close(); } catch (_) {} }
    }, 5000);

    ws.onopen = () => {
      if (state.ws !== ws) return;
      opened = true;
      clearTimeout(handshakeTimer);
      onConnected(ws, auth);
    };
    ws.onmessage = (ev) => {
      if (state.ws !== ws) return;
      if (typeof ev.data === 'string') handleTextMessage(ev.data);
      else if (ev.data instanceof ArrayBuffer) enqueuePacket(ev.data);
    };
    ws.onerror = () => {};
    ws.onclose = () => {
      clearTimeout(handshakeTimer);
      if (state.ws !== ws) return;
      handleSocketClosed(opened, auth);
    };
  }

  function handleSocketClosed(opened, auth) {
    const wasConnected = state.connected;
    state.ws = null;
    state.connected = false;
    state.connecting = false;
    state.session += 1;
    state.hasFull = false;
    closeSettings();
    stopPing();
    resetInputState();
    updateEmptyHint();
    updateStatus();

    if (opened || wasConnected) {
      showReconnect('Connection lost', 'Reconnecting to your PC…', { retry: true });
      state.retryDelay = 1000;
      scheduleRetry(1000);
      return;
    }

    // The WebSocket never opened. A quick health check tells a rejected code
    // apart from the PC going offline between the probe and the upgrade.
    probeHealth().then((healthy) => {
      if (state.ws || state.connecting) return;
      if (!healthy) {
        showReconnect('Waiting for your PC', 'Open PencilBridge on your computer and keep this screen nearby. Retrying automatically…', { retry: true });
        state.retryDelay = Math.min(Math.max(state.retryDelay, 1000) * 1.4, 3000);
        scheduleRetry(state.retryDelay);
        return;
      }
      if (auth.kind === 'device') {
        storageRemove(DEVICE_KEY);
        state.deviceToken = '';
        state.trusted = false;
        state.trustPending = false;
        applyTrustUi();
        if (state.token) {
          state.preferCodeOnce = true;
          state.retryDelay = 1000;
          attemptConnect();
          return;
        }
        showConnect('', 'This device is no longer trusted. Enter the pairing code shown in PencilBridge on your PC.', true);
        updateStatus();
        return;
      }
      storageRemove(TOKEN_KEY);
      state.token = auth.value || state.token;
      showConnect(state.token, 'That code was not accepted. Enter the code shown in PencilBridge on your PC.', true);
      updateStatus();
    });
  }

  function onConnected(ws, auth) {
    state.connected = true;
    state.connecting = false;
    state.retryDelay = 1000;
    state.session += 1;
    state.hasFull = false;
    state.rtt = null;
    state.inputEnabled = true;
    state.hasEverConnected = true;
    if (auth.kind === 'code') {
      storageSet(TOKEN_KEY, auth.value);
      state.trusted = !!state.deviceToken;
    } else {
      state.trusted = true;
    }
    state.trustPending = false;
    applyTrustUi();
    els.connect.hidden = true;
    els.reconnect.hidden = true;
    setConnectBusy(false);
    closeSettings();
    updateEmptyHint();
    updateStatus();
    startPing();
    requestWakeLock();
  }

  function handleTextMessage(text) {
    let msg;
    try { msg = JSON.parse(text); } catch (_) { return; }
    if (!msg || typeof msg !== 'object') return;
    if (msg.type === 'pong') {
      state.lastPongAt = performance.now();
      if (typeof msg.t === 'number' && isFinite(msg.t)) {
        state.rtt = Math.max(0, performance.now() - msg.t);
      }
      const nowEnabled = msg.input !== false;
      if (nowEnabled !== state.inputEnabled) {
        state.inputEnabled = nowEnabled;
        if (!nowEnabled) cancelActivePenForPause();
      }
      updateStatus();
    } else if (msg.type === 'trusted') {
      const token = normalizeDeviceToken(msg.token || '');
      state.trustPending = false;
      if (token.length === 64) {
        state.deviceToken = token;
        state.trusted = true;
        storageSet(DEVICE_KEY, token);
        toast('Trusted: this device can skip the pairing code.');
      } else {
        toast('Could not trust this device.');
      }
      applyTrustUi();
    } else if (msg.type === 'untrusted') {
      state.trustPending = false;
      state.deviceToken = '';
      state.trusted = false;
      storageRemove(DEVICE_KEY);
      applyTrustUi();
      toast(msg.revoked ? 'Device forgotten on your PC.' : 'This device was not trusted.');
    } else if (msg.type === 'trust_error') {
      state.trustPending = false;
      applyTrustUi();
      toast(msg.message ? 'Trusted device: ' + msg.message : 'Could not update trusted device.');
    } else if (msg.type === 'hello') {
      // Full frames carry their own geometry; hello is informational.
    }
  }

  function sendPing() {
    if (!state.ws || state.ws.readyState !== WebSocket.OPEN) return;
    try { state.ws.send(JSON.stringify({ type: 'ping', t: performance.now() })); } catch (_) {}
  }
  function startPing() {
    stopPing();
    state.lastPongAt = performance.now();
    sendPing();
    state.pingTimer = setInterval(() => {
      if (!state.connected || !state.ws) return;
      if (performance.now() - state.lastPongAt > 7000) {
        try { state.ws.close(); } catch (_) {}
        return;
      }
      sendPing();
    }, 2000);
  }
  function stopPing() {
    if (state.pingTimer) { clearInterval(state.pingTimer); state.pingTimer = 0; }
  }

  async function requestWakeLock() {
    try {
      if (!('wakeLock' in navigator) || document.visibilityState !== 'visible') return;
      if (state.wakeLock) return;
      state.wakeLock = await navigator.wakeLock.request('screen');
      state.wakeLock.addEventListener('release', () => { state.wakeLock = null; });
    } catch (_) {}
  }

  function retryNow() {
    if (state.connecting) return;
    if (state.ws && state.ws.readyState === WebSocket.CONNECTING) return;
    if (state.ws && state.ws.readyState === WebSocket.OPEN) return;
    clearTimeout(state.retryTimer);
    state.retryTimer = 0;
    state.retryDelay = 1000;
    attemptConnect();
  }

  // ---------- pointer input ----------

  function pressureFromEvent(ev, down) {
    if (!ev) return 0;
    let p = (typeof ev.pressure === 'number' && isFinite(ev.pressure)) ? ev.pressure : 0;
    if (ev.pointerType === 'mouse') p = down ? Math.max(p, 0.5) : 0;
    return clamp(p, 0, 1);
  }
  function pointFromEvent(ev, useClamp) {
    const r = els.canvas.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return null;
    let x = (ev.clientX - r.left) / r.width;
    let y = (ev.clientY - r.top) / r.height;
    const inside = x >= 0 && x <= 1 && y >= 0 && y <= 1;
    if (useClamp) {
      x = clamp(x, 0, 1);
      y = clamp(y, 0, 1);
    }
    return { x, y, inside };
  }
  function sendPointerMessage(action, xNorm, yNorm, button, pressure, pointerType) {
    if (!state.connected || !state.ws || state.ws.readyState !== WebSocket.OPEN) return;
    if (!state.inputEnabled && action !== 'hover') return;
    if (action === 'hover' && !state.inputEnabled) return;
    if (state.ws.bufferedAmount > 256 * 1024 && (action === 'move' || action === 'hover')) return;
    const x = Math.round(clamp(xNorm, 0, 1) * 100000) / 100000;
    const y = Math.round(clamp(yNorm, 0, 1) * 100000) / 100000;
    const p = Math.round(clamp(pressure || 0, 0, 1) * 1000) / 1000;
    state.pointerSeq += 1;
    const msg = {
      type: 'pointer', action, x, y, button: button || state.tool,
      pressure: p, pointer: pointerType || 'unknown', seq: state.pointerSeq,
    };
    try { state.ws.send(JSON.stringify(msg)); } catch (_) {}
  }
  function buttonForEvent(ev, fallback) {
    if (ev && ev.pointerType === 'pen' && (ev.button === 5 || (typeof ev.buttons === 'number' && (ev.buttons & 32)))) return 'right';
    return fallback;
  }
  function startPen(ev, opts) {
    const pointerType = (opts && opts.pointerType) || ev.pointerType || 'mouse';
    if (!state.connected || !state.hasFull || !state.inputEnabled) {
      if (state.connected && !state.inputEnabled) {
        const now = performance.now();
        if (now - state.lastPauseToastAt > 1600) {
          state.lastPauseToastAt = now;
          toast('Input is paused on the PC');
        }
      }
      return false;
    }
    if (state.pen) return false;
    const button = (opts && opts.button) || buttonForEvent(ev, state.tool);
    const pt = pointFromEvent(ev, true);
    if (!pt) return false;
    state.pen = { id: ev.pointerId, pointerType, button, isTouch: !!(opts && opts.isTouch) };
    state.lastPenX = pt.x;
    state.lastPenY = pt.y;
    try { els.canvas.setPointerCapture(ev.pointerId); } catch (_) {}
    sendPointerMessage('down', pt.x, pt.y, button, pressureFromEvent(ev, true), pointerType);
    if (pointerType !== 'touch') updateRingFromEvent(ev, true);
    return true;
  }
  function finishPen(action, ev) {
    const pen = state.pen;
    if (!pen) return;
    let x = state.lastPenX;
    let y = state.lastPenY;
    let pressure = 0;
    if (ev) {
      const pt = pointFromEvent(ev, true);
      if (pt) { x = pt.x; y = pt.y; }
      if (action === 'up') pressure = pressureFromEvent(ev, false);
    }
    state.pen = null;
    sendPointerMessage(action, x, y, pen.button, pressure, pen.pointerType);
    try { els.canvas.releasePointerCapture(pen.id); } catch (_) {}
    if (pen.pointerType !== 'touch') {
      state.ring.down = false;
      applyRing();
    }
  }
  function cancelActivePenForPause() {
    if (!state.pen) return;
    finishPen('cancel', null);
    setRing(state.ring.x, state.ring.y, false, false);
  }
  function cancelTouchDrawIfAny() {
    if (state.pen && state.pen.isTouch) {
      finishPen('cancel', null);
      setRing(state.ring.x, state.ring.y, false, false);
    }
  }
  function updateRingFromEvent(ev, down) {
    if (!ev || ev.pointerType === 'touch') return;
    let x = ev.clientX;
    let y = ev.clientY;
    if (down) {
      const r = els.canvas.getBoundingClientRect();
      const pt = pointFromEvent(ev, true);
      if (pt) { x = r.left + pt.x * r.width; y = r.top + pt.y * r.height; }
    }
    setRing(x, y, true, !!down);
  }
  function sendMoveFromEvent(ev, pen) {
    let samples = [];
    try {
      if (typeof ev.getCoalescedEvents === 'function') samples = ev.getCoalescedEvents() || [];
    } catch (_) { samples = []; }
    if (!samples.length) samples = [ev];
    if (samples.length > 12) samples = samples.slice(-12);
    for (const sample of samples) {
      const pt = pointFromEvent(sample, true);
      if (!pt) continue;
      state.lastPenX = pt.x;
      state.lastPenY = pt.y;
      sendPointerMessage('move', pt.x, pt.y, pen.button, pressureFromEvent(sample, true), pen.pointerType);
    }
  }
  function clearHoverQueue() {
    state.hoverPending = null;
    if (state.hoverRaf) { cancelAnimationFrame(state.hoverRaf); state.hoverRaf = 0; }
  }
  function sendHoverAt(clientX, clientY, pressure, pointerType) {
    const pt = pointFromEvent({ clientX, clientY }, false);
    if (!pt || !pt.inside) return;
    sendPointerMessage('hover', pt.x, pt.y, state.tool, pressure || 0, pointerType || 'mouse');
  }
  function sendHoverThrottled(ev) {
    const now = performance.now();
    if (now - state.lastHoverAt >= HOVER_MIN_INTERVAL_MS) {
      state.lastHoverAt = now;
      sendHoverAt(ev.clientX, ev.clientY, ev.pressure, ev.pointerType);
      return;
    }
    state.hoverPending = { x: ev.clientX, y: ev.clientY, pressure: ev.pressure, pointerType: ev.pointerType };
    if (state.hoverRaf) return;
    state.hoverRaf = requestAnimationFrame(() => {
      state.hoverRaf = 0;
      const pending = state.hoverPending;
      state.hoverPending = null;
      if (!pending || state.pen || !state.connected || !state.inputEnabled) return;
      state.lastHoverAt = performance.now();
      sendHoverAt(pending.x, pending.y, pending.pressure, pending.pointerType);
    });
  }

  function twoTouchPoints() {
    if (state.touches.size < 2) return null;
    const iter = state.touches.values();
    const a = iter.next().value;
    const b = iter.next().value;
    return (a && b) ? [a, b] : null;
  }
  function beginGesture() {
    const pts = twoTouchPoints();
    if (!pts) { state.gesture = null; return; }
    const [a, b] = pts;
    state.gesture = {
      startDist: Math.max(1, Math.hypot(a.x - b.x, a.y - b.y)),
      startZoom: state.zoom,
      startPanX: state.panX,
      startPanY: state.panY,
      startX: (a.x + b.x) / 2,
      startY: (a.y + b.y) / 2,
    };
  }
  function updateGesture() {
    const g = state.gesture;
    if (!g) return;
    const pts = twoTouchPoints();
    if (!pts) return;
    const [a, b] = pts;
    const dist = Math.max(1, Math.hypot(a.x - b.x, a.y - b.y));
    const cx = (a.x + b.x) / 2;
    const cy = (a.y + b.y) / 2;
    const newZoom = clamp(g.startZoom * (dist / g.startDist), MIN_ZOOM, MAX_ZOOM);
    const b0 = baseLayout();
    const s = newZoom / g.startZoom;
    state.zoom = newZoom;
    state.panX = (cx - b0.cx) - (g.startX - b0.cx - g.startPanX) * s;
    state.panY = (cy - b0.cy) - (g.startY - b0.cy - g.startPanY) * s;
    clampPan();
    layoutCanvas();
  }

  function handleTouchDown(ev) {
    ev.preventDefault();
    // Palms and fingers never interfere while the Apple Pencil is drawing.
    if (state.pen && !state.pen.isTouch) return;
    if (state.pen && state.pen.isTouch) {
      // A second finger switches a finger stroke into a pinch/pan gesture.
      finishPen('cancel', null);
      setRing(state.ring.x, state.ring.y, false, false);
    }
    state.touches.set(ev.pointerId, { x: ev.clientX, y: ev.clientY });
    try { els.canvas.setPointerCapture(ev.pointerId); } catch (_) {}
    if (state.touches.size === 1) {
      if (state.settings.touchDraws) {
        const ok = startPen(ev, { isTouch: true, pointerType: 'touch', button: state.tool });
        if (ok) return;
      }
      state.gesture = null;
    } else if (state.touches.size >= 2) {
      beginGesture();
    }
  }

  function onPointerDown(ev) {
    const ptype = ev.pointerType || 'mouse';
    if (ptype === 'touch') { handleTouchDown(ev); return; }
    if (ptype === 'mouse' && ev.button !== 0) { ev.preventDefault(); return; }
    if (ptype === 'pen' && ev.button !== 0 && ev.button !== 5) return;
    ev.preventDefault();
    if (state.pen) return;
    if (state.touches.size > 0) { state.touches.clear(); state.gesture = null; }
    clearHoverQueue();
    startPen(ev, { pointerType: ptype });
  }

  function onPointerMove(ev) {
    const ptype = ev.pointerType || 'mouse';
    if (ptype === 'touch') {
      if (!state.touches.has(ev.pointerId)) return;
      ev.preventDefault();
      state.touches.set(ev.pointerId, { x: ev.clientX, y: ev.clientY });
      if (state.pen && state.pen.isTouch && state.pen.id === ev.pointerId) {
        sendMoveFromEvent(ev, state.pen);
        updateRingFromEvent(ev, true);
      } else if (state.gesture && state.touches.size >= 2) {
        updateGesture();
      }
      return;
    }
    if (state.pen && state.pen.id !== ev.pointerId) return;
    if (state.pen) {
      ev.preventDefault();
      sendMoveFromEvent(ev, state.pen);
      updateRingFromEvent(ev, true);
      return;
    }
    // Hover (mouse move without buttons, or Apple Pencil hover on supported iPads).
    if (ev.pointerType === 'touch') return;
    updateRingFromEvent(ev, false);
    if (state.connected && state.inputEnabled && state.hasFull && state.settings.hoverCursor) {
      sendHoverThrottled(ev);
    }
  }

  function onPointerEnd(ev, cancelled) {
    const ptype = ev.pointerType || '';
    if (ptype === 'touch') {
      ev.preventDefault();
      state.touches.delete(ev.pointerId);
      if (state.pen && state.pen.isTouch && state.pen.id === ev.pointerId) {
        finishPen(cancelled ? 'cancel' : 'up', ev);
        setRing(state.ring.x, state.ring.y, false, false);
      }
      if (state.touches.size >= 2) beginGesture(); else state.gesture = null;
      return;
    }
    if (!state.pen || state.pen.id !== ev.pointerId) return;
    ev.preventDefault();
    const wasTouch = state.pen.isTouch;
    finishPen(cancelled ? 'cancel' : 'up', ev);
    if (wasTouch) {
      setRing(state.ring.x, state.ring.y, false, false);
    } else if (cancelled) {
      setRing(state.ring.x, state.ring.y, false, false);
    } else {
      updateRingFromEvent(ev, false);
    }
  }

  function onLostCapture(ev) {
    if (!state.pen || state.pen.id !== ev.pointerId) return;
    const wasTouch = state.pen.isTouch;
    finishPen('cancel', null);
    if (wasTouch) setRing(state.ring.x, state.ring.y, false, false);
  }

  function onPointerLeave(ev) {
    if (!state.pen) setRing(state.ring.x, state.ring.y, false, false);
  }

  function resetInputState() {
    if (state.pen) {
      try { els.canvas.releasePointerCapture(state.pen.id); } catch (_) {}
    }
    state.pen = null;
    state.touches.clear();
    state.gesture = null;
    clearHoverQueue();
    state.inputEnabled = true;
    state.ring.visible = false;
    state.ring.down = false;
    applyRing();
  }

  // ---------- tool, sheet, fullscreen ----------

  function setTool(tool) {
    if (tool !== 'left' && tool !== 'right' && tool !== 'middle') return;
    state.tool = tool;
    for (const btn of toolButtons) {
      const active = btn.dataset.tool === tool;
      btn.classList.toggle('active', active);
      btn.setAttribute('aria-pressed', active ? 'true' : 'false');
    }
  }
  function openSettings() {
    state.sheetOpen = true;
    els.settingsBackdrop.hidden = false;
    els.settingsSheet.classList.add('open');
    els.settingsSheet.setAttribute('aria-hidden', 'false');
  }
  function closeSettings() {
    if (!state.sheetOpen && els.settingsSheet.getAttribute('aria-hidden') === 'true') return;
    state.sheetOpen = false;
    els.settingsSheet.classList.remove('open');
    els.settingsSheet.setAttribute('aria-hidden', 'true');
    els.settingsBackdrop.hidden = true;
  }
  function toggleFullscreen() {
    if (navigator.standalone) { toast('Already running as a Home Screen app.'); return; }
    const doc = document;
    const root = document.documentElement;
    const fsEl = doc.fullscreenElement || doc.webkitFullscreenElement;
    if (!fsEl) {
      const req = root.requestFullscreen || root.webkitRequestFullscreen;
      if (!req) { toast('On iPad: Share → Add to Home Screen for full screen.'); return; }
      try {
        const maybe = req.call(root);
        if (maybe && typeof maybe.catch === 'function') {
          maybe.catch(() => toast('On iPad: Share → Add to Home Screen for full screen.'));
        }
      } catch (_) { toast('On iPad: Share → Add to Home Screen for full screen.'); }
    } else {
      const exit = doc.exitFullscreen || doc.webkitExitFullscreen;
      if (exit) { try { const maybe = exit.call(doc); if (maybe && maybe.catch) maybe.catch(() => {}); } catch (_) {} }
    }
  }

  // ---------- token parsing & init events ----------

  function readTokenFromUrl() {
    try {
      const url = new URL(location.href);
      const raw = url.searchParams.get('k');
      if (raw) {
        const token = normalizeCode(raw).slice(0, 12);
        if (token) {
          state.token = token;
          storageSet(TOKEN_KEY, token);
        }
        url.searchParams.delete('k');
        history.replaceState(null, '', url.pathname + (url.search ? url.search : '') + url.hash);
      }
    } catch (_) {}
  }
  function loadStoredToken() {
    if (state.token) return;
    const stored = normalizeCode(storageGet(TOKEN_KEY) || '').slice(0, 12);
    if (stored) state.token = stored;
  }
  function loadStoredDevice() {
    if (state.deviceToken) return;
    const stored = normalizeDeviceToken(storageGet(DEVICE_KEY) || '');
    if (stored.length === 64) {
      state.deviceToken = stored;
      state.trusted = true;
    } else if (stored) {
      storageRemove(DEVICE_KEY);
    }
  }

  function bindEvents() {
    els.connectForm.addEventListener('submit', (ev) => {
      ev.preventDefault();
      if (state.connecting) return;
      const code = normalizeCode(els.codeInput.value).slice(0, 12);
      if (!code && state.deviceToken) {
        abortSocket();
        state.preferCodeOnce = false;
        state.retryDelay = 1000;
        els.connectError.textContent = '';
        attemptConnect();
        return;
      }
      if (code.length < 4) {
        els.connectError.textContent = 'Enter the pairing code shown in PencilBridge on your PC.';
        els.codeInput.focus();
        return;
      }
      abortSocket();
      state.token = code;
      state.preferCodeOnce = true;
      state.retryDelay = 1000;
      els.connectError.textContent = '';
      attemptConnect();
    });
    els.codeInput.addEventListener('input', () => {
      const clean = normalizeCode(els.codeInput.value).slice(0, 12);
      if (els.codeInput.value !== clean) els.codeInput.value = clean;
      if (els.connectError.textContent) els.connectError.textContent = '';
    });
    els.retryBtn.addEventListener('click', retryNow);
    els.changeCodeBtn.addEventListener('click', () => {
      abortSocket();
      storageRemove(TOKEN_KEY);
      state.token = '';
      showConnect('', '', true);
    });
    els.retryBtn.hidden = true;

    for (const btn of toolButtons) {
      btn.addEventListener('click', () => setTool(btn.dataset.tool));
    }
    els.zoomIn.addEventListener('click', () => zoomBy(ZOOM_STEP));
    els.zoomOut.addEventListener('click', () => zoomBy(1 / ZOOM_STEP));
    els.zoomFit.addEventListener('click', fitScreen);
    els.openSettings.addEventListener('click', openSettings);
    els.closeSettings.addEventListener('click', closeSettings);
    els.doneSettings.addEventListener('click', closeSettings);
    els.settingsBackdrop.addEventListener('click', closeSettings);
    els.fullscreenBtn.addEventListener('click', toggleFullscreen);
    els.disconnectBtn.addEventListener('click', () => {
      abortSocket();
      storageRemove(TOKEN_KEY);
      state.token = '';
      closeSettings();
      showConnect('', '');
      toast('Disconnected');
    });

    els.optTrust.addEventListener('click', toggleTrust);
    const switchMap = { optTouch: 'touchDraws', optHover: 'hoverCursor', optRing: 'showRing', optStats: 'showStats' };
    for (const id of Object.keys(switchMap)) {
      const el = els[id];
      if (el) el.addEventListener('click', () => toggleSetting(switchMap[id]));
    }

    els.canvas.addEventListener('pointerdown', onPointerDown, { passive: false });
    els.canvas.addEventListener('pointermove', onPointerMove, { passive: false });
    els.canvas.addEventListener('pointerup', (ev) => onPointerEnd(ev, false), { passive: false });
    els.canvas.addEventListener('pointercancel', (ev) => onPointerEnd(ev, true), { passive: false });
    els.canvas.addEventListener('lostpointercapture', onLostCapture);
    els.canvas.addEventListener('pointerleave', onPointerLeave);
    els.canvas.addEventListener('contextmenu', (ev) => ev.preventDefault());
    els.canvas.addEventListener('dragstart', (ev) => ev.preventDefault());
    els.canvas.addEventListener('dblclick', (ev) => ev.preventDefault());

    // Stop Safari's own pinch zoom/page zoom gestures around the tablet surface.
    document.addEventListener('gesturestart', (ev) => ev.preventDefault(), { passive: false });
    document.addEventListener('gesturechange', (ev) => ev.preventDefault(), { passive: false });
    document.addEventListener('gestureend', (ev) => ev.preventDefault(), { passive: false });

    window.addEventListener('resize', scheduleLayout);
    window.addEventListener('orientationchange', () => setTimeout(scheduleLayout, 120));
    if (window.visualViewport) {
      window.visualViewport.addEventListener('resize', scheduleLayout);
    }
    document.addEventListener('fullscreenchange', scheduleLayout);
    document.addEventListener('webkitfullscreenchange', scheduleLayout);

    document.addEventListener('keydown', (ev) => {
      if (ev.key === 'Escape' && state.sheetOpen) closeSettings();
    });

    window.addEventListener('online', () => {
      if (!state.connected && !state.connecting && els.connect.hidden) retryNow();
    });

    document.addEventListener('visibilitychange', () => {
      if (document.visibilityState !== 'visible') return;
      scheduleLayout();
      if (state.connected && state.ws && state.ws.readyState === WebSocket.OPEN) {
        state.lastPongAt = performance.now();
        sendPing();
        requestWakeLock();
        refreshHud();
      } else if (!state.connected && !state.connecting && (state.token || state.deviceToken) && els.connect.hidden) {
        state.retryDelay = 1000;
        retryNow();
      }
    });
  }

  function init() {
    loadSettings();
    state.ctx = els.canvas.getContext('2d', { alpha: false, desynchronized: true });
    state.streamW = 1280;
    state.streamH = 800;
    applySettingsUi();
    setTool('left');
    resetInputState();
    bindEvents();
    clampPan();
    layoutCanvas();
    updateEmptyHint();
    updateStatus();
    setInterval(refreshHud, 500);
    readTokenFromUrl();
    loadStoredToken();
    loadStoredDevice();
    applyTrustUi();
    if (state.token || state.deviceToken) {
      attemptConnect();
    } else {
      showConnect('', '');
    }
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', init);
  } else {
    init();
  }
})();
