/* PencilBridge iPad client: LAN screen stream renderer, pointer capture, touch gestures. */
(() => {
  'use strict';

  const TOKEN_KEY = 'pencilbridge.token';
  const DEVICE_KEY = 'pencilbridge.device';
  const SETTINGS_KEY = 'pencilbridge.settings';
  const QR_KEY = 'pencilbridge.qr';
  const MIN_ZOOM = 1;
  const MAX_ZOOM = 4;
  const ZOOM_STEP = 1.3;
  const HOVER_MIN_INTERVAL_MS = 12;
  const MAX_DECODE_IN_FLIGHT = 4;
  const REMOTE_LONG_PRESS_MS = 450;
  const REMOTE_DRAG_SLOP_PX = 10;
  const REMOTE_SCROLL_STEP_PX = 36;
  const MAX_TEXT_CHARS = 1024;
  const MAX_SCROLL_NOTCHES = 20;
  const MAX_NATIVE_TOUCH_CONTACTS = 10;
  const KBD_SENTINEL = '\u200B';
  const NO_MODIFIERS = { ctrl: false, alt: false, shift: false, meta: false };
  const SPECIAL_KEY_CODES = {
    Enter: 'Enter', Backspace: 'Backspace', Tab: 'Tab', Escape: 'Escape',
    Delete: 'Delete', Insert: 'Insert', Home: 'Home', End: 'End',
    PageUp: 'PageUp', PageDown: 'PageDown',
    ArrowLeft: 'ArrowLeft', ArrowUp: 'ArrowUp', ArrowRight: 'ArrowRight', ArrowDown: 'ArrowDown',
    CapsLock: 'CapsLock', PrintScreen: 'PrintScreen', ScrollLock: 'ScrollLock',
    Pause: 'Pause', ContextMenu: 'ContextMenu', NumLock: 'NumLock',
  };

  const $ = (id) => document.getElementById(id);
  const utf8Decoder = new TextDecoder();
  const els = {
    app: $('app'), stage: $('stage'), viewport: $('viewport'), canvas: $('screen'),
    emptyHint: $('emptyHint'), emptyHintText: $('emptyHintText'), ring: $('ring'),
    pauseChip: $('pauseChip'), statusPill: $('statusPill'), statusText: $('statusText'),
    screenChip: $('screenChip'), screenChipLabel: $('screenChipLabel'), screenBackdrop: $('screenBackdrop'),
    screenMenu: $('screenMenu'), screenOptions: $('screenOptions'),
    toolbar: $('toolbar'), zoomOut: $('zoomOut'), zoomIn: $('zoomIn'), zoomFit: $('zoomFit'), zoomReadout: $('zoomReadout'),
    openSettings: $('openSettings'), fullscreenBtn: $('fullscreenBtn'), stats: $('stats'),
    connect: $('connect'), connectForm: $('connectForm'), codeInput: $('codeInput'), connectError: $('connectError'), connectBtn: $('connectBtn'),
    reconnect: $('reconnect'), reconnectTitle: $('reconnectTitle'), reconnectDetail: $('reconnectDetail'), retryBtn: $('retryBtn'), changeCodeBtn: $('changeCodeBtn'),
    settingsBackdrop: $('settingsBackdrop'), settingsSheet: $('settingsSheet'), closeSettings: $('closeSettings'), doneSettings: $('doneSettings'),
    optTouch: $('optTouch'), optHover: $('optHover'), optRing: $('optRing'), optStats: $('optStats'), optTrust: $('optTrust'), trustDesc: $('trustDesc'),
    optEncrypt: $('optEncrypt'), encryptDesc: $('encryptDesc'), connectFineprint: $('connectFineprint'), disconnectBtn: $('disconnectBtn'),
    modeToggle: $('modeToggle'), modeToggleLabel: $('modeToggleLabel'), remoteKeys: $('remoteKeys'), remoteScroll: $('remoteScroll'),
    keyboardDock: $('keyboardDock'), kbdInput: $('kbdInput'), kbdDone: $('kbdDone'),
    toast: $('toast'),
  };
  const toolButtons = Array.from(document.querySelectorAll('.tool[data-tool]'));
  const kbdModButtons = Array.from(document.querySelectorAll('[data-kbd-mod]'));
  const kbdKeyButtons = Array.from(document.querySelectorAll('[data-kbd-key]'));

  const state = {
    token: '',
    deviceToken: '',
    trusted: false,
    trustPending: false,
    preferCodeOnce: false,
    qrSecret: '',
    ws: null,
    crypto: null,
    encryptedActive: false,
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
    nativeTouch: false,
    wakeLock: null,

    display: { mode: 'single', monitor: 0, monitors: [], width: 1280, height: 800 },
    screenMenuOpen: false,

    streamW: 1280,
    streamH: 800,
    tileSize: 128,
    hasFull: false,
    hasFrameEver: false,
    ctx: null,
    decodeQueue: [],
    decodeActive: 0,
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
    bgTouches: new Map(),
    touchContacts: new Map(),
    nextTouchId: 1,
    gesture: null,
    remoteTool: 'point',
    remote: null,
    kbd: { open: false, ctrl: false, alt: false, shift: false, meta: false, composing: false, draft: '' },

    ring: { x: 0, y: 0, hasPos: false, visible: false, down: false },
    lastHoverAt: 0,
    hoverPending: null,
    hoverRaf: 0,
    pointerSeq: 0,
    lastPauseToastAt: 0,

    settings: { touchDraws: false, hoverCursor: true, showRing: true, showStats: false, encryptStream: true, remoteMode: false },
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
  function sessionGet(key) {
    try { return sessionStorage.getItem(key); } catch (_) { return null; }
  }
  function sessionSet(key, value) {
    try { sessionStorage.setItem(key, value); } catch (_) {}
  }
  function sessionRemove(key) {
    try { sessionStorage.removeItem(key); } catch (_) {}
  }
  function normalizeCode(value) {
    return String(value || '').toUpperCase().replace(/[^A-Z]/g, '');
  }
  function normalizeSecret(value) {
    const clean = String(value || '').trim().toLowerCase();
    return /^[0-9a-f]{64}$/.test(clean) ? clean : '';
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
    applyModeUi();
    applyRing();
    refreshHud();
    applyTrustUi();
    applyEncryptUi();
  }
  function applyEncryptUi() {
    if (!els.optEncrypt) return;
    const on = !!state.settings.encryptStream;
    els.optEncrypt.setAttribute('aria-checked', String(on));
    els.optEncrypt.setAttribute('aria-busy', String(state.connecting));
    if (els.encryptDesc) {
      els.encryptDesc.textContent = !on
        ? 'Plain connection: video and input are unencrypted on your Wi-Fi.'
        : state.connected && state.encryptedActive
          ? 'Encrypting video, input and control (X25519 + ChaCha20-Poly1305).'
          : 'Encrypt video, input and pairing over plain HTTP.';
    }
    if (els.connectFineprint) {
      els.connectFineprint.textContent = on
        ? 'Use the same Wi-Fi as your PC. Video, input and pairing stay encrypted on your local network.'
        : 'Use the same Wi-Fi as your PC. Plain connection: video and input are unencrypted on your local network.';
    }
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
    if (name === 'encryptStream' && (state.connected || state.connecting || state.ws)) {
      const wasConnected = state.connected;
      abortSocket();
      if (wasConnected) closeSettings();
      state.retryDelay = 1000;
      if (state.token || state.deviceToken) attemptConnect();
      else showConnect('', '');
    }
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

  // ---------- screen / display selection ----------

  function normalizeMonitors(raw) {
    if (!Array.isArray(raw)) return [];
    const out = [];
    for (let i = 0; i < raw.length; i++) {
      const m = raw[i];
      if (!m || typeof m !== 'object') continue;
      const index = Number.isInteger(m.index) ? m.index : i;
      const width = Number(m.width) || 0;
      const height = Number(m.height) || 0;
      out.push({
        index,
        label: typeof m.label === 'string' && m.label ? m.label : 'Display ' + (index + 1),
        width,
        height,
        primary: !!m.primary,
      });
    }
    out.sort((a, b) => a.index - b.index);
    return out;
  }

  function applyDisplayState(msg, announce) {
    if (!msg || typeof msg !== 'object') return;
    const previous = state.display;
    const monitors = msg.monitors ? normalizeMonitors(msg.monitors) : previous.monitors;
    let monitor = Number.isInteger(msg.monitor) ? msg.monitor : previous.monitor;
    if (monitors.length) {
      const valid = monitors.some((m) => m.index === monitor);
      if (!valid) monitor = monitors[0].index;
    } else {
      monitor = 0;
    }
    const mode = msg.mode === 'side_by_side' ? 'side_by_side' : 'single';
    state.display = {
      mode,
      monitor,
      monitors,
      width: Number(msg.width) || previous.width,
      height: Number(msg.height) || previous.height,
    };
    const changed = mode !== previous.mode || monitor !== previous.monitor ||
      monitors.length !== previous.monitors.length;
    syncScreenUi();
    if (state.screenMenuOpen) renderScreenOptions();
    if (announce && changed) {
      const label = screenLabel();
      toast(mode === 'side_by_side' ? 'Side by side: all displays' : 'Showing ' + label, 1600);
    }
  }

  function screenLabel() {
    const d = state.display;
    const monitors = d.monitors || [];
    if (d.mode === 'side_by_side' && monitors.length > 1) return 'All screens';
    const m = monitors.find((item) => item.index === d.monitor);
    return m ? m.label : 'Display ' + (d.monitor + 1);
  }

  function syncScreenUi() {
    if (!els.screenChip) return;
    const monitors = state.display.monitors || [];
    const show = !!state.connected && monitors.length > 0;
    els.screenChip.hidden = !show;
    if (show) {
      els.screenChipLabel.textContent = screenLabel();
      els.screenChip.setAttribute('aria-expanded', state.screenMenuOpen ? 'true' : 'false');
    }
    if (!show && state.screenMenuOpen) closeScreenMenu();
  }

  function closeScreenMenu() {
    if (!state.screenMenuOpen) return;
    state.screenMenuOpen = false;
    if (els.screenMenu) els.screenMenu.hidden = true;
    if (els.screenBackdrop) els.screenBackdrop.hidden = true;
    if (els.screenChip) els.screenChip.setAttribute('aria-expanded', 'false');
  }

  function openScreenMenu() {
    if (!state.connected || !(state.display.monitors || []).length) return;
    state.screenMenuOpen = true;
    renderScreenOptions();
    if (els.screenMenu) els.screenMenu.hidden = false;
    if (els.screenBackdrop) els.screenBackdrop.hidden = false;
    if (els.screenChip) els.screenChip.setAttribute('aria-expanded', 'true');
  }

  function chooseDisplay(mode, monitor) {
    if (!state.connected || !state.ws || state.ws.readyState !== WebSocket.OPEN) {
      toast('Connect to your PC first.');
      return;
    }
    const payload = mode === 'side_by_side'
      ? { type: 'display', mode: 'side_by_side' }
      : { type: 'display', mode: 'single', monitor: monitor };
    if (!sendSocketJson(payload)) {
      toast('Could not switch screen.');
      return;
    }
    // Optimistically reflect the choice; the PC broadcast confirms it.
    if (mode === 'side_by_side') {
      state.display.mode = 'side_by_side';
    } else {
      state.display.mode = 'single';
      state.display.monitor = monitor;
    }
    closeScreenMenu();
    syncScreenUi();
  }

  function renderScreenOptions() {
    if (!els.screenOptions) return;
    els.screenOptions.textContent = '';
    const monitors = state.display.monitors || [];
    const sideActive = state.display.mode === 'side_by_side' && monitors.length > 1;
    const monitorIcon = '<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="2.5" y="4" width="19" height="13" rx="2.4"/><path d="M8.5 20h7M12 17v3"/></svg>';
    const sideIcon = '<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="2" y="5" width="9" height="14" rx="1.8"/><rect x="13" y="5" width="9" height="14" rx="1.8"/></svg>';
    const addOption = (mode, monitor, title, desc, active, icon) => {
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'screen-option' + (active ? ' active' : '');
      btn.setAttribute('aria-pressed', active ? 'true' : 'false');
      btn.dataset.screenMode = mode;
      if (monitor != null) btn.dataset.screenMonitor = String(monitor);
      const iconEl = document.createElement('span');
      iconEl.className = 'screen-option-icon';
      iconEl.innerHTML = icon;
      const textEl = document.createElement('span');
      textEl.className = 'screen-option-text';
      const titleEl = document.createElement('span');
      titleEl.className = 'screen-option-title';
      titleEl.textContent = title;
      const descEl = document.createElement('span');
      descEl.className = 'screen-option-desc';
      descEl.textContent = desc;
      textEl.appendChild(titleEl);
      textEl.appendChild(descEl);
      const checkEl = document.createElement('span');
      checkEl.className = 'screen-option-check';
      checkEl.textContent = active ? 'Active' : '';
      btn.appendChild(iconEl);
      btn.appendChild(textEl);
      btn.appendChild(checkEl);
      btn.addEventListener('click', () => chooseDisplay(mode, monitor));
      els.screenOptions.appendChild(btn);
    };
    for (const m of monitors) {
      const active = !sideActive && state.display.mode === 'single' && state.display.monitor === m.index;
      const desc = (m.width && m.height ? m.width + '×' + m.height : 'Display') + (m.primary ? ' · primary' : '');
      addOption('single', m.index, m.label, desc, active, monitorIcon);
    }
    if (monitors.length > 1) {
      addOption('side_by_side', null, 'Side by side', 'All displays in one view', sideActive, sideIcon);
    }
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
    if (!(buffer instanceof ArrayBuffer) || buffer.byteLength < 1) return;
    const dv = new DataView(buffer);
    const type = dv.getUint8(0);
    const total = buffer.byteLength;
    let entry = null;

    if (type === PEER_MARK && total >= 16) {
      // Full frame: [1][seq u32][w u16][h u16][tile_size u16][quality u8][len u32][jpeg...]
      const jpegLen = dv.getUint32(12, true);
      if (jpegLen === 0 || 16 + jpegLen !== total) return;
      entry = {
        type: 1, bytes: total,
        seq: dv.getUint32(1, true), width: dv.getUint16(5, true), height: dv.getUint16(7, true),
        tileSize: dv.getUint16(9, true), quality: dv.getUint8(11), jpegOffset: 16, jpegLen,
      };
    } else if (type === 3 && total >= 24) {
      // Band of a full frame:
      // [3][seq u32][band_index u16][band_count u16][w u16][h u16][tile_size u16]
      // [quality u8][y u16][band_h u16][len u32][jpeg...]
      const bandIndex = dv.getUint16(5, true);
      const bandCount = dv.getUint16(7, true);
      const jpegLen = dv.getUint32(20, true);
      if (jpegLen === 0 || 24 + jpegLen !== total || bandCount === 0 || bandIndex >= bandCount) return;
      entry = {
        type: 3, bytes: total,
        seq: dv.getUint32(1, true), bandIndex, bandCount,
        width: dv.getUint16(9, true), height: dv.getUint16(11, true), tileSize: dv.getUint16(13, true),
        quality: dv.getUint8(15), y: dv.getUint16(16, true), bandH: dv.getUint16(18, true),
        jpegOffset: 24, jpegLen,
      };
    } else if (type === 2 && total >= 19) {
      // Tile: [2][seq u32][index u16][x u16][y u16][w u16][h u16][len u32][jpeg...]
      const jpegLen = dv.getUint32(15, true);
      if (jpegLen === 0 || 19 + jpegLen !== total) return;
      entry = {
        type: 2, bytes: total,
        seq: dv.getUint32(1, true), index: dv.getUint16(5, true),
        x: dv.getUint16(7, true), y: dv.getUint16(9, true), w: dv.getUint16(11, true), h: dv.getUint16(13, true),
        jpegOffset: 19, jpegLen,
      };
    } else {
      return;
    }

    entry.session = state.session;
    entry.blob = new Blob([new Uint8Array(buffer, entry.jpegOffset, entry.jpegLen)], { type: 'image/jpeg' });
    entry.started = false;
    entry.done = false;
    entry.bitmap = null;
    state.decodeQueue.push(entry);
    state.pendingDecodes = state.decodeQueue.length;
    pumpDecodeQueue();
  }

  // Start JPEG decodes concurrently (up to MAX_DECODE_IN_FLIGHT) but commit
  // their bitmaps strictly in arrival order. This keeps frame/band/tile
  // ordering exact while letting the four complete-frame bands and tile bursts
  // decode in parallel instead of summing their decode times.
  function pumpDecodeQueue() {
    const q = state.decodeQueue;
    for (let i = 0; i < q.length && state.decodeActive < MAX_DECODE_IN_FLIGHT; i++) {
      const entry = q[i];
      if (entry.started) continue;
      entry.started = true;
      state.decodeActive += 1;
      const blob = entry.blob;
      entry.blob = null;
      decodeJpeg(blob).then((bitmap) => {
        if (entry.session !== state.session) {
          closeBitmap(bitmap);
          entry.done = true;
          return;
        }
        entry.bitmap = bitmap;
        entry.done = true;
      }, (err) => {
        entry.done = true;
        console.warn('PencilBridge packet error', err);
      }).then(() => {
        state.decodeActive = Math.max(0, state.decodeActive - 1);
        pumpDecodeQueue();
        commitDecodeQueue();
      });
    }
  }

  function commitDecodeQueue() {
    while (state.decodeQueue.length && state.decodeQueue[0].done) {
      const entry = state.decodeQueue.shift();
      state.pendingDecodes = state.decodeQueue.length;
      if (entry.session !== state.session) {
        closeBitmap(entry.bitmap);
        entry.bitmap = null;
        continue;
      }
      if (entry.bitmap) {
        applyDecodedPacket(entry);
        closeBitmap(entry.bitmap);
        entry.bitmap = null;
      }
    }
  }

  function resetDecodeQueue() {
    for (const entry of state.decodeQueue) {
      closeBitmap(entry.bitmap);
      entry.bitmap = null;
    }
    state.decodeQueue.length = 0;
    state.pendingDecodes = 0;
  }

  const PEER_MARK = 1;
  function applyDecodedPacket(entry) {
    const bitmap = entry.bitmap;
    const sessionOk = entry.session === state.session;
    if (!sessionOk) return;
    const type = entry.type;

    if (type === 1) {
      const dimsChanged = entry.width !== state.streamW || entry.height !== state.streamH;
      const firstFull = !state.hasFull;
      if (els.canvas.width !== entry.width || els.canvas.height !== entry.height) {
        els.canvas.width = entry.width;
        els.canvas.height = entry.height;
      }
      state.streamW = entry.width;
      state.streamH = entry.height;
      state.tileSize = entry.tileSize;
      const ctx = state.ctx || els.canvas.getContext('2d', { alpha: false, desynchronized: true });
      state.ctx = ctx;
      ctx.imageSmoothingEnabled = true;
      ctx.imageSmoothingQuality = 'high';
      ctx.drawImage(bitmap, 0, 0, entry.width, entry.height);
      if (dimsChanged && state.hasFull) {
        state.zoom = 1;
        state.panX = 0;
        state.panY = 0;
      }
      state.hasFull = true;
      state.hasFrameEver = true;
      els.canvas.classList.add('visible');
      els.canvas.dataset.seq = String(entry.seq);
      els.canvas.dataset.quality = String(entry.quality);
      els.emptyHint.hidden = true;
      state.stats.lastFullSeq = entry.seq;
      if (dimsChanged || firstFull) {
        clampPan();
        layoutCanvas();
      }
      notePacket(entry.bytes, true);
      return;
    }

    if (type === 3) {
      const dimsChanged = entry.width !== state.streamW || entry.height !== state.streamH;
      const firstFull = !state.hasFull;
      if (els.canvas.width !== entry.width || els.canvas.height !== entry.height) {
        els.canvas.width = entry.width;
        els.canvas.height = entry.height;
      }
      state.streamW = entry.width;
      state.streamH = entry.height;
      state.tileSize = entry.tileSize;
      const ctx = state.ctx || els.canvas.getContext('2d', { alpha: false, desynchronized: true });
      state.ctx = ctx;
      ctx.imageSmoothingEnabled = true;
      ctx.imageSmoothingQuality = 'high';
      ctx.drawImage(bitmap, 0, entry.y, entry.width, entry.bandH);
      if (entry.bandIndex === 0) {
        if (dimsChanged && state.hasFull) {
          state.zoom = 1;
          state.panX = 0;
          state.panY = 0;
        }
        state.hasFull = true;
        state.hasFrameEver = true;
        els.canvas.classList.add('visible');
        els.canvas.dataset.quality = String(entry.quality);
        els.emptyHint.hidden = true;
        state.stats.lastFullSeq = entry.seq;
        if (dimsChanged || firstFull) {
          clampPan();
          layoutCanvas();
        }
      }
      els.canvas.dataset.seq = String(entry.seq);
      notePacket(entry.bytes, entry.bandIndex === 0);
      return;
    }

    if (type === 2) {
      if (!state.hasFull || !state.ctx) return;
      state.ctx.drawImage(bitmap, entry.x, entry.y, entry.w, entry.h);
      els.canvas.dataset.lastTile = String(entry.index);
      els.canvas.dataset.seq = String(entry.seq);
      notePacket(entry.bytes, false);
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

  function wsUrl(code, deviceToken, encrypted) {
    const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
    if (encrypted) return proto + '//' + location.host + '/ws?e=1&v=2';
    const query = deviceToken
      ? 'd=' + encodeURIComponent(deviceToken)
      : 'k=' + encodeURIComponent(code);
    return proto + '//' + location.host + '/ws?' + query + '&v=2';
  }

  function cryptoLib() {
    return (typeof window !== 'undefined' && window.PencilBridgeCrypto) || null;
  }

  function sendSocketJson(value) {
    const ws = state.ws;
    if (!ws || ws.readyState !== WebSocket.OPEN) return false;
    const text = typeof value === 'string' ? value : JSON.stringify(value);
    try {
      if (state.crypto) ws.send(state.crypto.encryptText(text));
      else ws.send(text);
      return true;
    } catch (_) {
      return false;
    }
  }

  function arrayBufferFromBytes(bytes) {
    if (bytes.byteOffset === 0 && bytes.byteLength === bytes.buffer.byteLength) return bytes.buffer;
    return bytes.slice().buffer;
  }

  function clearQrSecret() {
    state.qrSecret = '';
    sessionRemove(QR_KEY);
  }

  async function buildCryptoAuth(hello, auth) {
    const lib = cryptoLib();
    if (!lib) throw new Error('encrypted transport unavailable');
    const info = lib.validateHello(hello);
    let mode;
    let options;
    if (auth.kind === 'device') {
      mode = 'device';
      const keys = lib.deviceKeys(auth.value);
      options = { mode, psk: keys.psk, kid: keys.kid };
    } else if (state.qrSecret) {
      mode = 'qr';
      options = { mode, psk: lib.qrKey(state.qrSecret) };
    } else {
      mode = 'pin';
      const psk = await lib.derivePinKey(auth.value, lib.bytesToHex(info.salt));
      options = { mode, psk };
    }
    return { mode, pending: lib.createClientAuth(hello, options) };
  }

  function closeQuietly(ws) {
    try { ws.close(); } catch (_) {}
  }

  function handleCryptoHello(conn, ws, auth, hello) {
    if (conn.handshakeStarted || conn.session) return;
    conn.handshakeStarted = true;
    buildCryptoAuth(hello, auth).then(({ mode, pending }) => {
      if (state.ws !== ws || ws.readyState !== WebSocket.OPEN) return;
      conn.mode = mode;
      conn.pending = pending;
      try {
        ws.send(JSON.stringify(pending.auth));
      } catch (_) {
        conn.cryptoError = { code: 'send_failed', message: 'Could not start the encrypted connection.' };
        closeQuietly(ws);
      }
    }).catch(() => {
      if (state.ws !== ws) return;
      conn.cryptoError = { code: 'client_handshake_failed', message: 'Could not start the encrypted connection.' };
      closeQuietly(ws);
    });
  }

  function handleCryptoText(conn, ws, auth, text) {
    let msg;
    try { msg = JSON.parse(text); } catch (_) { return; }
    if (!msg || typeof msg !== 'object') return;
    if (msg.type === 'crypto_hello') {
      handleCryptoHello(conn, ws, auth, msg);
    } else if (msg.type === 'crypto_ready') {
      if (!conn.pending || conn.session) return;
      try {
        conn.session = conn.pending.finish(msg);
      } catch (_) {
        conn.cryptoError = { code: 'bad_server_proof', message: 'The PC could not be verified.' };
        closeQuietly(ws);
        return;
      }
      if (conn.cryptoTimer) { clearTimeout(conn.cryptoTimer); conn.cryptoTimer = 0; }
      conn.wasConnected = true;
      onConnected(ws, auth, conn.session);
    } else if (msg.type === 'crypto_error') {
      conn.cryptoError = {
        code: String(msg.code || ''),
        message: String(msg.message || ''),
      };
      closeQuietly(ws);
    }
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
    if (!sendSocketJson(payload)) {
      state.trustPending = false;
      applyTrustUi();
      toast('Could not update trusted device.');
    }
  }

  async function fetchHealth() {
    const ctrl = typeof AbortController !== 'undefined' ? new AbortController() : null;
    const timer = ctrl ? setTimeout(() => ctrl.abort(), 2500) : 0;
    try {
      const res = await fetch('/health', { cache: 'no-store', signal: ctrl ? ctrl.signal : undefined });
      if (!res.ok) return null;
      const data = await res.json().catch(() => null);
      return data && data.ok ? data : null;
    } catch (_) {
      return null;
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
    if (state.remote) cancelRemoteGesture(true);
    cancelAllNativeTouches(true);
    const ws = state.ws;
    state.ws = null;
    state.crypto = null;
    state.encryptedActive = false;
    state.attemptId += 1;
    state.connected = false;
    state.connecting = false;
    state.nativeTouch = false;
    state.session += 1;
    closeScreenMenu();
    syncScreenUi();
    applyNativeTouchUi();
    resetDecodeQueue();
    clearTimeout(state.retryTimer);
    state.retryTimer = 0;
    if (ws) {
      ws.onopen = null; ws.onmessage = null; ws.onclose = null; ws.onerror = null;
      try { ws.close(); } catch (_) {}
    }
    resetInputState();
    updateEmptyHint();
    applyEncryptUi();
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
    applyEncryptUi();
    updateStatus();

    const health = await fetchHealth();
    if (attemptId !== state.attemptId) return;
    if (!health) {
      state.connecting = false;
      applyEncryptUi();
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
    const useEncrypted = !!state.settings.encryptStream && health.e2e === true && !!cryptoLib();
    let ws;
    try {
      ws = new WebSocket(wsUrl(
        auth.kind === 'code' ? auth.value : '',
        auth.kind === 'device' ? auth.value : '',
        useEncrypted,
      ));
    } catch (_) {
      state.connecting = false;
      applyEncryptUi();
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
    const conn = {
      ws, auth, useEncrypted, wasConnected: false,
      handshakeStarted: false, pending: null, session: null, mode: '', cryptoError: null, cryptoTimer: 0,
    };
    let opened = false;
    const handshakeTimer = setTimeout(() => {
      if (state.ws === ws && !opened) closeQuietly(ws);
    }, 5000);

    ws.onopen = () => {
      if (state.ws !== ws) return;
      opened = true;
      clearTimeout(handshakeTimer);
      if (conn.useEncrypted) {
        conn.cryptoTimer = setTimeout(() => {
          if (state.ws === ws && !conn.session) closeQuietly(ws);
        }, 20000);
      } else {
        conn.wasConnected = true;
        onConnected(ws, auth, null);
      }
    };
    ws.onmessage = (ev) => {
      if (state.ws !== ws) return;
      if (conn.useEncrypted) {
        if (typeof ev.data === 'string') {
          if (!conn.session) handleCryptoText(conn, ws, auth, ev.data);
          return;
        }
        if (!conn.session) return;
        let plain;
        try {
          const bytes = ev.data instanceof ArrayBuffer
            ? new Uint8Array(ev.data)
            : new Uint8Array(ev.data.buffer || ev.data);
          plain = conn.session.decrypt(bytes);
        } catch (_) {
          closeQuietly(ws);
          return;
        }
        if (plain.length && plain[0] === 0x7B) handleTextMessage(utf8Decoder.decode(plain));
        else enqueuePacket(arrayBufferFromBytes(plain));
        return;
      }
      if (typeof ev.data === 'string') handleTextMessage(ev.data);
      else if (ev.data instanceof ArrayBuffer) enqueuePacket(ev.data);
    };
    ws.onerror = () => {};
    ws.onclose = () => {
      clearTimeout(handshakeTimer);
      if (conn.cryptoTimer) { clearTimeout(conn.cryptoTimer); conn.cryptoTimer = 0; }
      if (state.ws !== ws) return;
      handleSocketClosed(conn);
    };
  }

  function handleSocketClosed(conn) {
    const auth = conn.auth;
    const wasConnected = conn.wasConnected;
    state.ws = null;
    state.crypto = null;
    state.encryptedActive = false;
    state.connected = false;
    state.connecting = false;
    state.session += 1;
    state.nativeTouch = false;
    resetDecodeQueue();
    state.hasFull = false;
    closeSettings();
    closeScreenMenu();
    syncScreenUi();
    applyNativeTouchUi();
    stopPing();
    resetInputState();
    updateEmptyHint();
    applyEncryptUi();
    updateStatus();

    if (wasConnected) {
      showReconnect('Connection lost', 'Reconnecting to your PC…', { retry: true });
      state.retryDelay = 1000;
      scheduleRetry(1000);
      return;
    }

    const err = conn.cryptoError;
    if (conn.useEncrypted) {
      if (err && err.code === 'bad_credential') {
        if (conn.mode === 'qr') {
          clearQrSecret();
          if (state.token) {
            state.retryDelay = 1000;
            attemptConnect();
          } else {
            showConnect('', 'This invite link has expired. Enter the pairing code shown in PencilBridge on your PC.', true);
            updateStatus();
          }
          return;
        }
        if (conn.mode === 'device' || auth.kind === 'device') {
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
        showConnect(state.token, err.message || 'That code was not accepted. Enter the code shown in PencilBridge on your PC.', true);
        updateStatus();
        return;
      }
      if (err && err.code === 'rate_limited') {
        showReconnect('Too many attempts', err.message || 'Wait a few seconds and try again.', { retry: true });
        state.retryDelay = 3000;
        scheduleRetry(3000);
        return;
      }
      if (err) {
        showReconnect('Encrypted connection failed', err.message || 'Retrying automatically…', { retry: true });
        state.retryDelay = 1500;
        scheduleRetry(1500);
        return;
      }
      showReconnect('Connection lost', 'Reconnecting to your PC…', { retry: true });
      state.retryDelay = 1000;
      scheduleRetry(1000);
      return;
    }

    // The plaintext WebSocket never opened. A quick health check tells a
    // rejected code apart from the PC going offline between probe and upgrade.
    fetchHealth().then((health) => {
      if (state.ws || state.connecting) return;
      if (!health) {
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

  function onConnected(ws, auth, session) {
    state.connected = true;
    state.connecting = false;
    state.retryDelay = 1000;
    state.session += 1;
    resetDecodeQueue();
    state.hasFull = false;
    state.rtt = null;
    state.inputEnabled = true;
    state.hasEverConnected = true;
    state.crypto = session || null;
    state.encryptedActive = !!session;
    if (auth.kind === 'code') {
      storageSet(TOKEN_KEY, auth.value);
      state.trusted = !!state.deviceToken;
    } else {
      state.trusted = true;
    }
    state.trustPending = false;
    applyTrustUi();
    applyEncryptUi();
    els.connect.hidden = true;
    els.reconnect.hidden = true;
    setConnectBusy(false);
    closeSettings();
    syncScreenUi();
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
      // Full frames carry their own geometry; hello carries display options and
      // the backend's native-touch capability.
      state.nativeTouch = msg.native_touch === true;
      applyDisplayState(msg, false);
      applyNativeTouchUi();
    } else if (msg.type === 'display') {
      applyDisplayState(msg, true);
    }
  }

  function sendPing() {
    sendSocketJson({ type: 'ping', t: performance.now() });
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

  // ---------- remote control mode ----------

  function touchPressure(ev, fallback) {
    let p = (ev && typeof ev.pressure === 'number' && isFinite(ev.pressure)) ? ev.pressure : fallback;
    if (!(p > 0)) p = fallback;
    return clamp(p, 0, 1);
  }

  function applyNativeTouchUi() {
    if (els.app) els.app.classList.toggle('native-touch', !!state.nativeTouch);
    if (state.nativeTouch && state.remoteTool === 'scroll') state.remoteTool = 'point';
    applyModeUi();
  }

  function activeTouchPoints() {
    const points = [];
    for (const contact of state.touchContacts.values()) {
      points.push({ id: contact.id, x: contact.x, y: contact.y, pressure: contact.pressure });
    }
    return points;
  }

  function sendTouchMessage(action, points) {
    if (!state.connected || !state.ws || state.ws.readyState !== WebSocket.OPEN) return false;
    if (!state.inputEnabled) return false;
    return sendSocketJson({ type: 'touch', action: action, points: points || [] });
  }

  function hideTouchRingIfIdle() {
    if (state.touchContacts.size === 0 && state.settings.showRing) {
      setRing(state.ring.x, state.ring.y, false, false);
    }
  }

  function cancelNativeTouch(pointerId, sendCancel) {
    const contact = state.touchContacts.get(pointerId);
    if (!contact) return;
    state.touchContacts.delete(pointerId);
    try { els.canvas.releasePointerCapture(pointerId); } catch (_) {}
    if (sendCancel) {
      sendTouchMessage('cancel', [{ id: contact.id, x: contact.x, y: contact.y, pressure: contact.pressure }]);
    }
    hideTouchRingIfIdle();
  }

  function cancelAllNativeTouches(sendCancel) {
    if (!state.touchContacts.size) return;
    const pointerIds = Array.from(state.touchContacts.keys());
    state.touchContacts.clear();
    for (const id of pointerIds) {
      try { els.canvas.releasePointerCapture(id); } catch (_) {}
    }
    if (sendCancel) sendTouchMessage('cancel', []);
    hideTouchRingIfIdle();
  }

  function handleNativeTouchDown(ev) {
    ev.preventDefault();
    if (state.pen && !state.pen.isTouch) return;
    if (state.pen && state.pen.isTouch) {
      finishPen('cancel', null);
      setRing(state.ring.x, state.ring.y, false, false);
    }
    if (!state.connected || !state.hasFull) return;
    if (!state.inputEnabled) { showRemotePauseToast(); return; }
    if (state.touchContacts.size >= MAX_NATIVE_TOUCH_CONTACTS) return;
    if (state.touchContacts.has(ev.pointerId)) return;
    const pt = pointFromEvent(ev, true);
    if (!pt) return;
    let id = state.nextTouchId;
    const used = new Set(Array.from(state.touchContacts.values(), (c) => c.id));
    for (let tries = 0; tries < MAX_NATIVE_TOUCH_CONTACTS && used.has(id); tries++) {
      id = id >= 0xffffffff ? 1 : id + 1;
    }
    if (used.has(id)) return;
    state.nextTouchId = id >= 0xffffffff ? 1 : id + 1;
    const pressure = touchPressure(ev, 0.5);
    state.touchContacts.set(ev.pointerId, { id: id, x: pt.x, y: pt.y, pressure: pressure });
    try { els.canvas.setPointerCapture(ev.pointerId); } catch (_) {}
    if (!sendTouchMessage('down', [{ id: id, x: pt.x, y: pt.y, pressure: pressure }])) {
      state.touchContacts.delete(ev.pointerId);
      try { els.canvas.releasePointerCapture(ev.pointerId); } catch (_) {}
      if (!state.inputEnabled) showRemotePauseToast();
      return;
    }
    if (state.settings.showRing) setRing(ev.clientX, ev.clientY, true, true);
  }

  function handleNativeTouchMove(ev) {
    const contact = state.touchContacts.get(ev.pointerId);
    if (!contact) return;
    ev.preventDefault();
    let samples = [];
    try {
      if (typeof ev.getCoalescedEvents === 'function') samples = ev.getCoalescedEvents() || [];
    } catch (_) { samples = []; }
    if (!samples.length) samples = [ev];
    if (samples.length > 12) samples = samples.slice(-12);
    for (const sample of samples) {
      const pt = pointFromEvent(sample, true);
      if (!pt) continue;
      contact.x = pt.x;
      contact.y = pt.y;
      contact.pressure = touchPressure(sample, contact.pressure);
      if (!sendTouchMessage('move', activeTouchPoints())) return;
      if (state.settings.showRing &&
          typeof sample.clientX === 'number' && typeof sample.clientY === 'number') {
        setRing(sample.clientX, sample.clientY, true, true);
      }
    }
  }

  function handleNativeTouchEnd(ev, cancelled) {
    const contact = state.touchContacts.get(ev.pointerId);
    if (!contact) return;
    ev.preventDefault();
    if (!cancelled) {
      const pt = pointFromEvent(ev, true);
      if (pt) { contact.x = pt.x; contact.y = pt.y; }
    }
    state.touchContacts.delete(ev.pointerId);
    try { els.canvas.releasePointerCapture(ev.pointerId); } catch (_) {}
    const point = { id: contact.id, x: contact.x, y: contact.y, pressure: cancelled ? 0.5 : 0 };
    if (cancelled) sendTouchMessage('cancel', [point]);
    else sendTouchMessage('up', [point]);
    hideTouchRingIfIdle();
  }

  function showRemotePauseToast() {
    const now = performance.now();
    if (now - state.lastPauseToastAt > 1600) {
      state.lastPauseToastAt = now;
      toast('Input is paused on the PC');
    }
  }

  function updateViewportOffset() {
    let lift = 0;
    if (state.kbd.open && state.settings.remoteMode && window.visualViewport) {
      const vv = window.visualViewport;
      if (vv && Number.isFinite(vv.height) && vv.height > 0) {
        lift = Math.max(0, Math.round(window.innerHeight - vv.height - (vv.offsetTop || 0)));
      }
    }
    try { document.documentElement.style.setProperty('--kb-lift', lift + 'px'); } catch (_) {}
  }

  function updateKeyboardModifierUi() {
    for (const btn of kbdModButtons) {
      const name = btn.dataset.kbdMod;
      const on = !!state.kbd[name];
      btn.setAttribute('aria-pressed', on ? 'true' : 'false');
    }
  }

  function clearRemoteModifiers() {
    state.kbd.ctrl = false;
    state.kbd.alt = false;
    state.kbd.shift = false;
    state.kbd.meta = false;
    updateKeyboardModifierUi();
  }

  function applyModeUi() {
    const remote = !!state.settings.remoteMode;
    const kbdOpen = remote && !!state.kbd.open;
    if (els.app) {
      els.app.classList.toggle('remote-mode', remote);
      els.app.classList.toggle('kbd-open', kbdOpen);
      els.app.dataset.mode = remote ? 'remote' : 'tablet';
    }
    if (els.keyboardDock) els.keyboardDock.hidden = !kbdOpen;
    if (els.modeToggleLabel) els.modeToggleLabel.textContent = remote ? 'Tablet' : 'Remote';
    if (els.modeToggle) {
      els.modeToggle.title = remote ? 'Switch to tablet drawing' : 'Switch to remote control';
      els.modeToggle.setAttribute('aria-label', remote ? 'Switch to tablet drawing mode' : 'Switch to remote control mode');
      els.modeToggle.setAttribute('aria-pressed', remote ? 'true' : 'false');
    }
    if (els.remoteKeys) {
      const on = remote && state.kbd.open;
      els.remoteKeys.classList.toggle('active', on);
      els.remoteKeys.setAttribute('aria-pressed', on ? 'true' : 'false');
    }
    if (els.app) els.app.classList.toggle('native-touch', !!state.nativeTouch);
    if (els.remoteScroll) {
      const on = remote && !state.nativeTouch && state.remoteTool === 'scroll';
      els.remoteScroll.classList.toggle('active', on);
      els.remoteScroll.setAttribute('aria-pressed', on ? 'true' : 'false');
    }
    updateKeyboardModifierUi();
    updateViewportOffset();
  }

  function setMode(remote) {
    remote = !!remote;
    if (!!state.settings.remoteMode === remote) return;
    if (state.pen) finishPen('cancel', null);
    if (state.remote) cancelRemoteGesture(true);
    cancelAllNativeTouches(true);
    state.touches.clear();
    state.bgTouches.clear();
    state.gesture = null;
    clearHoverQueue();
    setRing(state.ring.x, state.ring.y, false, false);
    if (!remote) setKeyboardOpen(false);
    state.remoteTool = 'point';
    state.settings.remoteMode = remote;
    saveSettings();
    applyModeUi();
    scheduleLayout();
    if (remote) {
      toast(state.nativeTouch
        ? 'Touch, drag or pinch the screen · hold for right-click'
        : 'Tap to click · hold for right-click · drag to move', 2800);
    }
  }

  function toggleRemoteScroll() {
    if (!state.settings.remoteMode || state.nativeTouch) return;
    if (state.remote) cancelRemoteGesture(true);
    state.touches.clear();
    state.gesture = null;
    state.remoteTool = state.remoteTool === 'scroll' ? 'point' : 'scroll';
    applyModeUi();
    toast(state.remoteTool === 'scroll'
      ? 'Scroll: drag one finger to scroll'
      : 'Touch: tap, hold for right-click, drag to move', 1700);
  }

  function clampDraft(text) {
    return Array.from(String(text == null ? '' : text)).slice(0, MAX_TEXT_CHARS).join('');
  }

  function resetKbdInputValue() {
    if (!els.kbdInput) return;
    const value = KBD_SENTINEL + (state.kbd.draft || '');
    els.kbdInput.value = value;
    try { els.kbdInput.setSelectionRange(value.length, value.length); } catch (_) {}
  }

  function clearKbdDraft() {
    state.kbd.draft = '';
    resetKbdInputValue();
  }

  function keepKeyboardFocus() {
    if (!state.kbd.open || !els.kbdInput) return;
    if (document.activeElement === els.kbdInput) return;
    try { els.kbdInput.focus({ preventScroll: true }); } catch (_) {}
  }

  function setKeyboardOpen(open) {
    open = !!open && !!state.settings.remoteMode;
    if (open) {
      if (state.remote) {
        cancelRemoteGesture(true);
        state.touches.clear();
        state.gesture = null;
      }
      cancelAllNativeTouches(true);
    }
    if (state.kbd.open === open) {
      if (open) { state.kbd.draft = ''; resetKbdInputValue(); keepKeyboardFocus(); }
      applyModeUi();
      return;
    }
    state.kbd.open = open;
    state.kbd.ctrl = false;
    state.kbd.alt = false;
    state.kbd.shift = false;
    state.kbd.meta = false;
    state.kbd.composing = false;
    state.kbd.draft = '';
    if (!open) {
      try { if (els.kbdInput) els.kbdInput.blur(); } catch (_) {}
    }
    // Unhide the dock before focusing so mobile browsers open the soft keyboard.
    applyModeUi();
    if (open) {
      resetKbdInputValue();
      try { els.kbdInput.focus({ preventScroll: true }); } catch (_) {}
    }
    scheduleLayout();
  }

  function sendRemoteKey(key, code, mods) {
    if (!state.connected || !state.ws || state.ws.readyState !== WebSocket.OPEN) return false;
    if (!state.inputEnabled) { showRemotePauseToast(); return false; }
    const name = String(key == null ? '' : key).slice(0, 32);
    if (!name) return false;
    const source = mods || state.kbd;
    const modifiers = [];
    if (source.ctrl) modifiers.push('ctrl');
    if (source.alt) modifiers.push('alt');
    if (source.shift) modifiers.push('shift');
    if (source.meta) modifiers.push('meta');
    const payload = { type: 'key', key: name, modifiers };
    const codeName = String(code == null ? '' : code).slice(0, 32);
    if (codeName) payload.code = codeName;
    const ok = sendSocketJson(payload);
    if (ok) clearRemoteModifiers();
    return ok;
  }

  function sendRemoteText(text) {
    if (!state.connected || !state.ws || state.ws.readyState !== WebSocket.OPEN) return false;
    if (!state.inputEnabled) { showRemotePauseToast(); return false; }
    const clean = Array.from(String(text == null ? '' : text)).slice(0, MAX_TEXT_CHARS).join('');
    if (!clean) return false;
    const ok = sendSocketJson({ type: 'text', text: clean });
    if (ok) clearRemoteModifiers();
    return ok;
  }

  function sendScrollMessage(dx, dy) {
    if (!state.connected || !state.ws || state.ws.readyState !== WebSocket.OPEN) return false;
    if (!state.inputEnabled) return false;
    const x = clamp(Math.round(dx || 0), -MAX_SCROLL_NOTCHES, MAX_SCROLL_NOTCHES);
    const y = clamp(Math.round(dy || 0), -MAX_SCROLL_NOTCHES, MAX_SCROLL_NOTCHES);
    if (!x && !y) return true;
    return sendSocketJson({ type: 'scroll', dx: x, dy: y });
  }

  function isSpecialKey(key) {
    return Object.prototype.hasOwnProperty.call(SPECIAL_KEY_CODES, key) || /^F([1-9]|1[0-2])$/.test(key);
  }

  function codeForSpecialKey(key) {
    if (SPECIAL_KEY_CODES[key]) return SPECIAL_KEY_CODES[key];
    return /^F([1-9]|1[0-2])$/.test(key) ? key : '';
  }

  function sendRemoteBackspaces(count) {
    if (!state.connected || !state.ws || state.ws.readyState !== WebSocket.OPEN) return;
    if (!state.inputEnabled) { showRemotePauseToast(); return; }
    const n = Math.max(1, Math.min(count || 1, MAX_TEXT_CHARS));
    for (let i = 0; i < n; i++) {
      if (!state.connected || !state.inputEnabled) break;
      sendRemoteKey('Backspace', 'Backspace', NO_MODIFIERS);
    }
  }

  function removeLastDraftChar() {
    const chars = Array.from(state.kbd.draft || '');
    if (!chars.length) return;
    chars.pop();
    state.kbd.draft = chars.join('');
    resetKbdInputValue();
  }

  function handleRemoteKeyDown(ev) {
    if (!state.kbd.open || state.kbd.composing) return;
    if (ev.isComposing || ev.keyCode === 229) return;
    const key = ev.key || '';
    if (!key) return;
    if (key === 'Control' || key === 'Shift' || key === 'Alt' || key === 'Meta' || key === 'OS' || key === 'AltGraph') return;
    if (key === 'Dead' || key === 'Process' || key === 'Unidentified') return;
    const merged = {
      ctrl: !!(ev.ctrlKey || state.kbd.ctrl),
      alt: !!(ev.altKey || state.kbd.alt),
      shift: !!(ev.shiftKey || state.kbd.shift),
      meta: !!(ev.metaKey || state.kbd.meta),
    };
    const named = isSpecialKey(key);
    const shortcut = merged.ctrl || merged.alt || merged.meta;
    if (named || shortcut || (state.kbd.shift && key.length === 1)) {
      ev.preventDefault();
      const code = ev.code || codeForSpecialKey(key);
      const sent = sendRemoteKey(key, code, merged);
      if (sent && key === 'Enter') clearKbdDraft();
      else if (sent && key === 'Backspace') removeLastDraftChar();
    }
  }

  function handleRemoteBeforeInput(ev) {
    if (!state.kbd.open || state.kbd.composing) return;
    if (ev.inputType === 'insertLineBreak' || ev.inputType === 'insertParagraph') {
      ev.preventDefault();
      if (sendRemoteKey('Enter', 'Enter')) clearKbdDraft();
    }
  }

  function handleRemoteInput() {
    if (!state.kbd.open || !els.kbdInput) return;
    if (state.kbd.composing) return;
    const value = els.kbdInput.value || '';
    const hadSentinel = value.indexOf(KBD_SENTINEL) !== -1;
    const next = value.split(KBD_SENTINEL).join('');
    const prev = state.kbd.draft || '';
    if (next === prev) {
      if (!hadSentinel && !prev) {
        // Soft-keyboard Backspace on an empty field deleted the sentinel.
        sendRemoteBackspaces(1);
      }
      resetKbdInputValue();
      return;
    }
    let newDraft = next;
    const shortcutMods = state.kbd.ctrl || state.kbd.alt || state.kbd.meta;
    if (!hadSentinel && next === '') {
      // Select-all/clear or deleting the sentinel and draft at once.
      sendRemoteBackspaces(prev.length || 1);
      newDraft = '';
    } else if (next.startsWith(prev)) {
      const added = next.slice(prev.length);
      if (added && shortcutMods && Array.from(added).length === 1) {
        // Sticky Ctrl/Alt/Cmd applies to a single soft-keyboard character.
        sendRemoteKey(added, '', state.kbd);
        newDraft = prev;
      } else {
        if (added) sendRemoteText(added);
        newDraft = next;
      }
    } else if (prev.startsWith(next)) {
      sendRemoteBackspaces(prev.length - next.length);
      newDraft = next;
    } else {
      // Mid-string edit or autocorrect replacement: resync the remote line.
      sendRemoteBackspaces(prev.length);
      if (next) sendRemoteText(next);
      newDraft = next;
    }
    state.kbd.draft = clampDraft(newDraft);
    resetKbdInputValue();
  }

  function handleRemoteCompositionStart() {
    if (!state.kbd.open) return;
    state.kbd.composing = true;
    if (els.kbdInput) els.kbdInput.value = '';
  }

  function handleRemoteCompositionEnd() {
    if (!state.kbd.open) { state.kbd.composing = false; return; }
    state.kbd.composing = false;
    const value = (els.kbdInput && els.kbdInput.value) || '';
    const raw = value.split(KBD_SENTINEL).join('');
    if (raw) {
      state.kbd.draft = clampDraft((state.kbd.draft || '') + raw);
      sendRemoteText(raw);
    }
    resetKbdInputValue();
  }

  function handleRemoteKeyboardFocus() {
    if (!state.kbd.open || state.kbd.composing) return;
    resetKbdInputValue();
  }

  function cancelRemoteGesture(sendCancel) {
    const remote = state.remote;
    if (!remote) return;
    if (remote.timer) { clearTimeout(remote.timer); remote.timer = 0; }
    if (sendCancel && remote.phase === 'drag') {
      sendPointerMessage('cancel', remote.lastNormX, remote.lastNormY, 'left', 0, 'touch');
    }
    state.remote = null;
    if (state.settings.showRing) setRing(state.ring.x, state.ring.y, false, false);
  }

  function sendRemoteDragMoves(ev, remote) {
    let samples = [];
    try {
      if (typeof ev.getCoalescedEvents === 'function') samples = ev.getCoalescedEvents() || [];
    } catch (_) { samples = []; }
    if (!samples.length) samples = [ev];
    if (samples.length > 12) samples = samples.slice(-12);
    for (const sample of samples) {
      const pt = pointFromEvent(sample, true);
      if (!pt) continue;
      remote.lastNormX = pt.x;
      remote.lastNormY = pt.y;
      sendPointerMessage('move', pt.x, pt.y, 'left', 0.5, 'touch');
    }
  }

  function handleRemoteTouchDown(ev) {
    ev.preventDefault();
    // Palms and fingers never interfere while the Apple Pencil is drawing.
    if (state.pen && !state.pen.isTouch) return;
    if (state.pen && state.pen.isTouch) {
      finishPen('cancel', null);
      setRing(state.ring.x, state.ring.y, false, false);
    }
    if (state.remote) cancelRemoteGesture(true);
    state.touches.set(ev.pointerId, { x: ev.clientX, y: ev.clientY });
    try { els.canvas.setPointerCapture(ev.pointerId); } catch (_) {}
    if (state.touches.size === 1) {
      state.gesture = null;
      if (!state.connected || !state.hasFull) return;
      if (!state.inputEnabled) { showRemotePauseToast(); return; }
      const pt = pointFromEvent(ev, true);
      if (!pt) return;
      if (state.remoteTool === 'scroll') {
        state.remote = {
          id: ev.pointerId, phase: 'scroll',
          lastX: ev.clientX, lastY: ev.clientY, accumX: 0, accumY: 0, timer: 0,
          startX: ev.clientX, startY: ev.clientY,
          startNormX: pt.x, startNormY: pt.y, lastNormX: pt.x, lastNormY: pt.y,
        };
        if (state.settings.showRing) setRing(ev.clientX, ev.clientY, true, false);
        return;
      }
      const remote = {
        id: ev.pointerId, phase: 'pending',
        startX: ev.clientX, startY: ev.clientY,
        startNormX: pt.x, startNormY: pt.y, lastNormX: pt.x, lastNormY: pt.y,
        timer: 0,
      };
      remote.timer = setTimeout(() => {
        if (state.remote !== remote || remote.phase !== 'pending') return;
        remote.timer = 0;
        if (!state.connected || !state.inputEnabled) { cancelRemoteGesture(false); return; }
        remote.phase = 'held';
        sendPointerMessage('down', remote.startNormX, remote.startNormY, 'right', 0.5, 'touch');
        sendPointerMessage('up', remote.startNormX, remote.startNormY, 'right', 0, 'touch');
        try { if (navigator.vibrate) navigator.vibrate(14); } catch (_) {}
        if (state.settings.showRing) setRing(state.ring.x, state.ring.y, true, true);
        setTimeout(() => {
          if (state.remote === remote && remote.phase === 'held' && state.settings.showRing) {
            setRing(state.ring.x, state.ring.y, true, false);
          }
        }, 130);
        toast('Right click', 900);
      }, REMOTE_LONG_PRESS_MS);
      state.remote = remote;
      if (state.settings.showRing) setRing(ev.clientX, ev.clientY, true, false);
      return;
    }
    if (state.touches.size >= 2) {
      cancelRemoteGesture(true);
      beginGesture();
    }
  }

  function handleRemoteTouchMove(ev) {
    ev.preventDefault();
    state.touches.set(ev.pointerId, { x: ev.clientX, y: ev.clientY });
    const remote = state.remote;
    if (!remote || remote.id !== ev.pointerId) {
      if (state.gesture && state.touches.size >= 2) updateGesture();
      return;
    }
    if (remote.phase === 'scroll') {
      remote.accumX += remote.lastX - ev.clientX;
      remote.accumY += remote.lastY - ev.clientY;
      remote.lastX = ev.clientX;
      remote.lastY = ev.clientY;
      const nx = Math.trunc(remote.accumX / REMOTE_SCROLL_STEP_PX);
      if (nx) {
        remote.accumX -= nx * REMOTE_SCROLL_STEP_PX;
        sendScrollMessage(nx, 0);
      }
      const ny = Math.trunc(remote.accumY / REMOTE_SCROLL_STEP_PX);
      if (ny) {
        remote.accumY -= ny * REMOTE_SCROLL_STEP_PX;
        sendScrollMessage(0, -ny);
      }
      return;
    }
    if (remote.phase === 'pending') {
      const dist = Math.hypot(ev.clientX - remote.startX, ev.clientY - remote.startY);
      if (dist < REMOTE_DRAG_SLOP_PX) return;
      if (remote.timer) { clearTimeout(remote.timer); remote.timer = 0; }
      if (!state.connected || !state.inputEnabled || !state.hasFull) { cancelRemoteGesture(false); return; }
      remote.phase = 'drag';
      sendPointerMessage('down', remote.startNormX, remote.startNormY, 'left', 0.5, 'touch');
      if (state.settings.showRing) setRing(ev.clientX, ev.clientY, true, true);
      sendRemoteDragMoves(ev, remote);
      return;
    }
    if (remote.phase === 'drag') {
      if (state.settings.showRing) setRing(ev.clientX, ev.clientY, true, true);
      sendRemoteDragMoves(ev, remote);
    }
  }

  function handleRemoteTouchEnd(ev, cancelled) {
    ev.preventDefault();
    const hadTouch = state.touches.has(ev.pointerId);
    state.touches.delete(ev.pointerId);
    const remote = state.remote;
    if (remote && remote.id === ev.pointerId) {
      if (remote.timer) { clearTimeout(remote.timer); remote.timer = 0; }
      const pt = cancelled ? null : pointFromEvent(ev, true);
      const normX = pt ? pt.x : remote.lastNormX;
      const normY = pt ? pt.y : remote.lastNormY;
      // Clear the active gesture before releasing capture so a synchronous
      // lostpointercapture cannot mistake this release for a cancel.
      state.remote = null;
      if (remote.phase === 'pending' && !cancelled) {
        if (state.connected && state.inputEnabled && state.hasFull) {
          sendPointerMessage('down', normX, normY, 'left', 0.5, 'touch');
          sendPointerMessage('up', normX, normY, 'left', 0, 'touch');
        } else if (!state.inputEnabled) {
          showRemotePauseToast();
        }
      } else if (remote.phase === 'drag') {
        sendPointerMessage(cancelled ? 'cancel' : 'up', normX, normY, 'left', 0, 'touch');
      }
      if (state.settings.showRing) setRing(state.ring.x, state.ring.y, false, false);
    }
    try { els.canvas.releasePointerCapture(ev.pointerId); } catch (_) {}
    if (!hadTouch) return;
    if (state.touches.size >= 2) beginGesture(state.touches, { source: 'canvas' }); else if (state.gesture && state.gesture.source === 'canvas') state.gesture = null;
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
    sendSocketJson(msg);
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
    if (state.pen) finishPen('cancel', null);
    if (state.remote) cancelRemoteGesture(false);
    cancelAllNativeTouches(true);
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

  function twoTouchPoints(map) {
    const touches = map || state.touches;
    if (touches.size < 2) return null;
    const iter = touches.values();
    const a = iter.next().value;
    const b = iter.next().value;
    return (a && b) ? [a, b] : null;
  }
  function beginGesture(map, opts) {
    const source = (opts && opts.source) || 'canvas';
    const touches = map || state.touches;
    const pts = twoTouchPoints(touches);
    if (!pts) {
      if (state.gesture && state.gesture.source === source) state.gesture = null;
      return;
    }
    const [a, b] = pts;
    const startX = (a.x + b.x) / 2;
    const startY = (a.y + b.y) / 2;
    state.gesture = {
      source: source,
      startDist: Math.max(1, Math.hypot(a.x - b.x, a.y - b.y)),
      startZoom: state.zoom,
      startPanX: state.panX,
      startPanY: state.panY,
      startX,
      startY,
      lastX: startX,
      lastY: startY,
      accumX: 0,
      accumY: 0,
      // Fallback (non-touch-injection) remote mode at fit zoom: two-finger drag
      // scrolls the PC by wheel; pinching past 1x switches to view zoom/pan.
      // The black-area background gesture always zooms/pans the local view.
      scrollMode: source === 'canvas' && !!state.settings.remoteMode &&
        !state.nativeTouch && state.zoom <= MIN_ZOOM + 0.001,
    };
  }
  function updateGesture() {
    const g = state.gesture;
    if (!g) return;
    const map = g.source === 'bg' ? state.bgTouches : state.touches;
    const pts = twoTouchPoints(map);
    if (!pts) return;
    const [a, b] = pts;
    const dist = Math.max(1, Math.hypot(a.x - b.x, a.y - b.y));
    const cx = (a.x + b.x) / 2;
    const cy = (a.y + b.y) / 2;
    const newZoom = clamp(g.startZoom * (dist / g.startDist), MIN_ZOOM, MAX_ZOOM);
    if (g.scrollMode) {
      // Generous hysteresis: sequential two-finger move events briefly change
      // the finger distance too; only a clear pinch-out switches to zoom/pan.
      if (newZoom <= MIN_ZOOM + 0.2) {
        g.accumX += g.lastX - cx;
        g.accumY += g.lastY - cy;
        g.lastX = cx;
        g.lastY = cy;
        const nx = Math.trunc(g.accumX / REMOTE_SCROLL_STEP_PX);
        if (nx) {
          g.accumX -= nx * REMOTE_SCROLL_STEP_PX;
          sendScrollMessage(nx, 0);
        }
        const ny = Math.trunc(g.accumY / REMOTE_SCROLL_STEP_PX);
        if (ny) {
          g.accumY -= ny * REMOTE_SCROLL_STEP_PX;
          sendScrollMessage(0, -ny);
        }
        return;
      }
      g.scrollMode = false;
    }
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
      beginGesture(state.touches, { source: 'canvas' });
    }
  }

  function onStagePointerDown(ev) {
    if (ev.pointerType !== 'touch') return;
    // Only the black background outside the screen panel zooms/pans the local
    // view; touches on the panel itself go to the canvas/PC.
    if (ev.target !== els.stage) return;
    ev.preventDefault();
    state.bgTouches.set(ev.pointerId, { x: ev.clientX, y: ev.clientY });
    try { els.stage.setPointerCapture(ev.pointerId); } catch (_) {}
    if (state.bgTouches.size >= 2) beginGesture(state.bgTouches, { source: 'bg' });
  }

  function onStagePointerMove(ev) {
    if (!state.bgTouches.has(ev.pointerId)) return;
    ev.preventDefault();
    state.bgTouches.set(ev.pointerId, { x: ev.clientX, y: ev.clientY });
    if (state.gesture && state.gesture.source === 'bg' && state.bgTouches.size >= 2) {
      updateGesture();
    }
  }

  function onStagePointerEnd(ev, cancelled) {
    if (!state.bgTouches.has(ev.pointerId)) return;
    ev.preventDefault();
    state.bgTouches.delete(ev.pointerId);
    try { els.stage.releasePointerCapture(ev.pointerId); } catch (_) {}
    if (state.bgTouches.size >= 2) beginGesture(state.bgTouches, { source: 'bg' });
    else if (state.gesture && state.gesture.source === 'bg') state.gesture = null;
  }

  function onStageLostCapture(ev) {
    if (!state.bgTouches.has(ev.pointerId)) return;
    state.bgTouches.delete(ev.pointerId);
    if (state.bgTouches.size >= 2) beginGesture(state.bgTouches, { source: 'bg' });
    else if (state.gesture && state.gesture.source === 'bg') state.gesture = null;
  }

  function onPointerDown(ev) {
    const ptype = ev.pointerType || 'mouse';
    if (ptype === 'touch') {
      if (state.settings.remoteMode) {
        if (state.nativeTouch) handleNativeTouchDown(ev);
        else handleRemoteTouchDown(ev);
      } else {
        handleTouchDown(ev);
      }
      return;
    }
    if (ptype === 'mouse' && ev.button !== 0) { ev.preventDefault(); return; }
    if (ptype === 'pen' && ev.button !== 0 && ev.button !== 5) return;
    ev.preventDefault();
    if (state.pen) return;
    if (state.touches.size > 0) { state.touches.clear(); state.gesture = null; }
    if (state.remote) cancelRemoteGesture(true);
    clearHoverQueue();
    startPen(ev, { pointerType: ptype });
  }

  function onPointerMove(ev) {
    const ptype = ev.pointerType || 'mouse';
    if (ptype === 'touch') {
      if (state.settings.remoteMode && state.nativeTouch) {
        handleNativeTouchMove(ev);
        return;
      }
      if (!state.touches.has(ev.pointerId)) return;
      ev.preventDefault();
      if (state.settings.remoteMode) { handleRemoteTouchMove(ev); return; }
      state.touches.set(ev.pointerId, { x: ev.clientX, y: ev.clientY });
      if (state.pen && state.pen.isTouch && state.pen.id === ev.pointerId) {
        updateRingFromEvent(ev, true);
        sendMoveFromEvent(ev, state.pen);
      } else if (state.gesture && state.touches.size >= 2) {
        updateGesture();
      }
      return;
    }
    if (state.pen && state.pen.id !== ev.pointerId) return;
    if (state.pen) {
      ev.preventDefault();
      // Move the local ring first so feedback never waits on socket sends.
      updateRingFromEvent(ev, true);
      sendMoveFromEvent(ev, state.pen);
      return;
    }
    // Hover (mouse move without buttons, or Apple Pencil hover on supported iPads).
    if (ev.pointerType === 'touch') return;
    updateRingFromEvent(ev, false);
    if (state.connected && state.inputEnabled && state.hasFull && state.settings.hoverCursor && !state.remote) {
      sendHoverThrottled(ev);
    }
  }

  function onPointerEnd(ev, cancelled) {
    const ptype = ev.pointerType || '';
    if (ptype === 'touch') {
      if (state.settings.remoteMode && state.nativeTouch) {
        handleNativeTouchEnd(ev, cancelled);
        return;
      }
      ev.preventDefault();
      if (state.settings.remoteMode) { handleRemoteTouchEnd(ev, cancelled); return; }
      state.touches.delete(ev.pointerId);
      if (state.pen && state.pen.isTouch && state.pen.id === ev.pointerId) {
        finishPen(cancelled ? 'cancel' : 'up', ev);
        setRing(state.ring.x, state.ring.y, false, false);
      }
      if (state.touches.size >= 2) beginGesture(state.touches, { source: 'canvas' }); else if (state.gesture && state.gesture.source === 'canvas') state.gesture = null;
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
    if (state.touchContacts.has(ev.pointerId)) {
      cancelNativeTouch(ev.pointerId, true);
      return;
    }
    if (state.remote && state.remote.id === ev.pointerId) {
      const remote = state.remote;
      if (remote.timer) clearTimeout(remote.timer);
      state.remote = null;
      state.touches.delete(ev.pointerId);
      state.gesture = null;
      if (remote.phase === 'drag') {
        sendPointerMessage('cancel', remote.lastNormX, remote.lastNormY, 'left', 0, 'touch');
      }
      if (state.settings.showRing) setRing(state.ring.x, state.ring.y, false, false);
    }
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
    if (state.remote) cancelRemoteGesture(false);
    cancelAllNativeTouches(false);
    state.touches.clear();
    state.bgTouches.clear();
    state.gesture = null;
    clearHoverQueue();
    state.inputEnabled = true;
    state.kbd.ctrl = false;
    state.kbd.alt = false;
    state.kbd.shift = false;
    state.kbd.meta = false;
    state.kbd.composing = false;
    state.kbd.draft = '';
    if (state.kbd.open) setKeyboardOpen(false);
    resetKbdInputValue();
    updateKeyboardModifierUi();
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
    closeScreenMenu();
    if (state.kbd.open) setKeyboardOpen(false);
    if (state.remote) cancelRemoteGesture(true);
    cancelAllNativeTouches(true);
    state.touches.clear();
    state.bgTouches.clear();
    state.gesture = null;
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

  function parseUrlCredentials() {
    try {
      const url = new URL(location.href);
      let changed = false;
      const raw = url.searchParams.get('k');
      if (raw) {
        const token = normalizeCode(raw).slice(0, 12);
        if (token) {
          state.token = token;
          storageSet(TOKEN_KEY, token);
        }
        url.searchParams.delete('k');
        changed = true;
      }
      if (url.hash) {
        const params = new URLSearchParams(url.hash.replace(/^#/, ''));
        const hashCode = params.get('k');
        if (hashCode) {
          const token = normalizeCode(hashCode).slice(0, 12);
          if (token) {
            state.token = token;
            storageSet(TOKEN_KEY, token);
          }
        }
        const secret = normalizeSecret(params.get('s'));
        if (secret) {
          state.qrSecret = secret;
          sessionSet(QR_KEY, secret);
        }
        url.hash = '';
        changed = true;
      }
      if (changed) {
        history.replaceState(null, '', url.pathname + (url.search ? url.search : ''));
      }
    } catch (_) {}
  }
  function loadStoredQr() {
    if (state.qrSecret) return;
    const stored = normalizeSecret(sessionGet(QR_KEY) || '');
    if (stored) state.qrSecret = stored;
    else sessionRemove(QR_KEY);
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
    if (els.screenChip) els.screenChip.addEventListener('click', () => {
      if (state.screenMenuOpen) closeScreenMenu();
      else openScreenMenu();
    });
    if (els.screenBackdrop) els.screenBackdrop.addEventListener('click', closeScreenMenu);
    if (els.modeToggle) els.modeToggle.addEventListener('click', () => setMode(!state.settings.remoteMode));
    if (els.remoteScroll) els.remoteScroll.addEventListener('click', toggleRemoteScroll);
    if (els.remoteKeys) els.remoteKeys.addEventListener('click', () => setKeyboardOpen(!state.kbd.open));
    if (els.kbdDone) els.kbdDone.addEventListener('click', () => setKeyboardOpen(false));
    for (const btn of kbdModButtons) {
      btn.addEventListener('mousedown', (ev) => ev.preventDefault());
      btn.addEventListener('click', () => {
        const name = btn.dataset.kbdMod;
        if (name !== 'ctrl' && name !== 'alt' && name !== 'shift' && name !== 'meta') return;
        state.kbd[name] = !state.kbd[name];
        updateKeyboardModifierUi();
        keepKeyboardFocus();
      });
    }
    for (const btn of kbdKeyButtons) {
      btn.addEventListener('mousedown', (ev) => ev.preventDefault());
      btn.addEventListener('click', () => {
        const key = btn.dataset.kbdKey || '';
        if (!key) return;
        const sent = sendRemoteKey(key, btn.dataset.kbdCode || codeForSpecialKey(key), null);
        if (sent && key === 'Enter') clearKbdDraft();
        else if (sent && key === 'Backspace') removeLastDraftChar();
        keepKeyboardFocus();
      });
    }
    if (els.kbdInput) {
      els.kbdInput.addEventListener('keydown', handleRemoteKeyDown);
      els.kbdInput.addEventListener('beforeinput', handleRemoteBeforeInput);
      els.kbdInput.addEventListener('input', handleRemoteInput);
      els.kbdInput.addEventListener('compositionstart', handleRemoteCompositionStart);
      els.kbdInput.addEventListener('compositionend', handleRemoteCompositionEnd);
      els.kbdInput.addEventListener('focus', handleRemoteKeyboardFocus);
    }
    els.disconnectBtn.addEventListener('click', () => {
      abortSocket();
      storageRemove(TOKEN_KEY);
      state.token = '';
      closeSettings();
      showConnect('', '');
      toast('Disconnected');
    });

    els.optTrust.addEventListener('click', toggleTrust);
    const switchMap = { optTouch: 'touchDraws', optHover: 'hoverCursor', optRing: 'showRing', optStats: 'showStats', optEncrypt: 'encryptStream' };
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

    // Two-finger pinch/pan on the black area around the panel scales the view.
    els.stage.addEventListener('pointerdown', onStagePointerDown, { passive: false });
    els.stage.addEventListener('pointermove', onStagePointerMove, { passive: false });
    els.stage.addEventListener('pointerup', (ev) => onStagePointerEnd(ev, false), { passive: false });
    els.stage.addEventListener('pointercancel', (ev) => onStagePointerEnd(ev, true), { passive: false });
    els.stage.addEventListener('lostpointercapture', onStageLostCapture);

    // Stop Safari's own pinch zoom/page zoom gestures around the tablet surface.
    document.addEventListener('gesturestart', (ev) => ev.preventDefault(), { passive: false });
    document.addEventListener('gesturechange', (ev) => ev.preventDefault(), { passive: false });
    document.addEventListener('gestureend', (ev) => ev.preventDefault(), { passive: false });

    window.addEventListener('resize', scheduleLayout);
    window.addEventListener('orientationchange', () => setTimeout(scheduleLayout, 120));
    if (window.visualViewport) {
      window.visualViewport.addEventListener('resize', () => { updateViewportOffset(); scheduleLayout(); });
      window.visualViewport.addEventListener('scroll', updateViewportOffset);
    }
    document.addEventListener('fullscreenchange', scheduleLayout);
    document.addEventListener('webkitfullscreenchange', scheduleLayout);

    document.addEventListener('keydown', (ev) => {
      if (ev.key !== 'Escape') return;
      if (state.sheetOpen) closeSettings();
      if (state.screenMenuOpen) closeScreenMenu();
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
    parseUrlCredentials();
    loadStoredToken();
    loadStoredQr();
    loadStoredDevice();
    applyTrustUi();
    applyEncryptUi();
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
