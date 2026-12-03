import { API, D, PANEL_HEADERS, PREVIEW, api, bridge, cfg, curPage, gotoPageRef, h, haptic, icon, idle, onOpenClawVoice, online, pages, store, t, toast, tp, tpv } from '../main.js';
import { W } from '../registry.js';
import { every } from './helpers.js';
import { parseWidgets } from './stack.js';
import { BACKGROUNDS, CHARACTERS, DEFAULT_BACKGROUND, DEFAULT_CHARACTER, createAnimeAvatar } from './voice-avatar.js';

// ---------------------------------------------------------------- OpenClaw Realtime Voice Talk
// Full-duplex voice talk + live transcript widget for OpenClaw.
// Dual transport:
//   1. Android WebView (bridge?.voiceStart): drives native AudioRecord/AudioTrack + Rust WS
//      via bridge.voiceStart/voiceStop/voiceCommand/voiceState and window.onOpenClawVoice.
//   2. Desktop / standalone browser: connects directly to /api/openclaw/voice/ws, captures
//      microphone PCM16 resampled to 24 kHz mono via AudioContext, and plays incoming 24 kHz
//      PCM16 binary frames cleanly (flushing immediately on clear / interrupt), falling back
//      to HTTP query-parameter endpoints if WS or microphone permission is unavailable.

const TARGET_RATE = 24_000;
const FRAME_SAMPLES = 480; // 20 ms @ 24 kHz -> 960 bytes PCM16 LE
const SILENT_FRAME_960 = new Uint8Array(FRAME_SAMPLES * 2);

const MODE_CHOICES = [
  ['auto', 'Auto'],
  ['realtime', 'Realtime'],
  ['stt-tts', 'Voice Chat'],
  ['transcription', 'Transcribe'],
];

const TARGET_CHOICES = [
  ['phone', 'Phone'],
  ['mac', 'Mac'],
  ['both', 'Both'],
];

const VAD_THRESHOLDS = { low: 0.22, medium: 0.14, high: 0.08 };

const isNativeBridge = () => !!(bridge && typeof bridge.voiceStart === 'function');
const isActiveState = (s) => s === 'connecting' || s === 'listening' || s === 'thinking' || s === 'speaking';

function buildQuery(params = {}) {
  const sp = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) {
    if (v !== undefined && v !== null && String(v) !== '') sp.set(k, String(v));
  }
  const q = sp.toString();
  return q ? `?${q}` : '';
}

async function apiVoice(path, params = null, method = 'GET', timeout = 8000) {
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), timeout);
  const deadline = new Promise((_, fail) => setTimeout(() => fail(new Error('timeout')), timeout));
  const qs = params ? buildQuery(params) : '';
  try {
    const work = (async () => {
      const r = await fetch(`${API}${path}${qs}`, {
        method,
        cache: 'no-store',
        signal: ctl.signal,
        headers: { ...PANEL_HEADERS, 'X-PhoneBox-Timeout': String(timeout) },
      });
      const ct = r.headers.get('content-type') || '';
      const data = ct.includes('json') ? await r.json().catch(() => null) : await r.text().catch(() => null);
      if (!r.ok) {
        const msg = (data && typeof data === 'object' && (data.error || data.message || data.detail)) || `HTTP ${r.status}`;
        throw Object.assign(new Error(msg), { status: r.status });
      }
      return data;
    })();
    work.catch(() => {});
    return await Promise.race([work, deadline]);
  } finally {
    clearTimeout(timer);
  }
}

function safeParseJson(raw) {
  if (!raw) return null;
  if (typeof raw === 'object') return raw;
  if (typeof raw !== 'string') return null;
  try { return JSON.parse(raw); } catch (_) { return null; }
}

function defaultStatus() {
  const oc = cfg?.openclaw || {};
  return {
    enabled: oc.enabled !== false && oc.voiceEnabled !== false,
    connected: false,
    state: 'idle',
    lastError: null,
    muted: false,
    micLevel: 0,
    outputLevel: 0,
    playbackTarget: oc.playbackTarget || 'phone',
    configuredMode: oc.voiceMode || 'auto',
    vadBargeIn: oc.vadBargeIn !== false,
    interruptOnSpeech: oc.interruptOnSpeech !== false,
    silenceTimeoutMs: oc.silenceTimeoutMs || 900,
    session: null,
    turns: [],
  };
}

// Shared transport & state controller across mounted voice widgets (survives layout rebuilds/rotation).
const ctrl = {
  subscribers: new Set(),
  teardownTimer: 0,
  unsubNative: null,
  status: null,
  sessions: [],
  selectedMode: 'auto',
  selectedSessionKey: '',
  selectedTarget: 'phone',
  handsFree: true,
  bargeIn: true,
  vadSensitivity: 'medium',
  modeTouched: false,
  sessionTouched: false,
  targetTouched: false,
  inputModeTouched: false,
  pttActive: false,
  pttTailFrames: 0,
  micDesired: false,
  micError: '',
  playbackBlocked: false,
  ws: null,
  wsOpen: false,
  wsReconnectTimer: 0,
  wsAttempts: 0,
  // WebAudio capture & playback
  micStream: null,
  micCtx: null,
  micSource: null,
  micProcessor: null,
  micGain: null,
  micStarting: false,
  playbackCtx: null,
  playbackGain: null,
  nextPlayAt: 0,
  activeSources: new Set(),
  localMicLevel: 0,
  localOutputLevel: 0,
  lastLocalOutputAt: 0,
  vadSpeechFrames: 0,
  lastLocalBargeAt: 0,
  unlockBound: false,
  lastNativeStateAt: 0,
  actionBusy: false,
  startingUntil: 0,
  lastOptSig: '',
};

const frameBuf = new ArrayBuffer(FRAME_SAMPLES * 2);
const frameView = new DataView(frameBuf);

function notify() {
  for (const sub of [...ctrl.subscribers]) {
    try { sub.onUpdate(); } catch (e) { console.warn('openclaw-voice sync', e); }
  }
}

function getStatus() {
  if (!ctrl.status) ctrl.status = defaultStatus();
  return ctrl.status;
}

function ensureUnlockListener() {
  if (ctrl.unlockBound || PREVIEW || isNativeBridge()) return;
  ctrl.unlockBound = true;
  const unlock = () => {
    if (ctrl.playbackCtx && ctrl.playbackCtx.state === 'suspended') {
      ctrl.playbackCtx.resume().then(() => {
        ctrl.playbackBlocked = false;
        notify();
      }).catch(() => {});
    }
    if (ctrl.micCtx && ctrl.micCtx.state === 'suspended') {
      ctrl.micCtx.resume().catch(() => {});
    }
    if (ctrl.micDesired && !ctrl.micStream && !ctrl.micStarting && !ctrl.micError) {
      startBrowserMic();
    }
  };
  window.addEventListener('pointerdown', unlock, { passive: true });
  window.addEventListener('keydown', unlock, { passive: true });
}

function ensurePlaybackCtx() {
  if (PREVIEW || isNativeBridge()) return null;
  const Ctx = window.AudioContext || window.webkitAudioContext;
  if (!Ctx) return null;
  if (!ctrl.playbackCtx || ctrl.playbackCtx.state === 'closed') {
    try { ctrl.playbackCtx = new Ctx({ sampleRate: TARGET_RATE }); } catch (_) { ctrl.playbackCtx = new Ctx(); }
    ctrl.playbackGain = ctrl.playbackCtx.createGain();
    ctrl.playbackGain.gain.value = 1;
    ctrl.playbackGain.connect(ctrl.playbackCtx.destination);
    ctrl.nextPlayAt = 0;
  }
  if (ctrl.playbackCtx.state === 'suspended') {
    ctrl.playbackCtx.resume().then(() => {
      ctrl.playbackBlocked = false;
      notify();
    }).catch(() => {
      ctrl.playbackBlocked = true;
      notify();
    });
  } else {
    ctrl.playbackBlocked = false;
  }
  return ctrl.playbackCtx;
}

function flushPlayback() {
  for (const src of ctrl.activeSources) {
    try { src.stop(); src.disconnect(); } catch (_) {}
  }
  ctrl.activeSources.clear();
  ctrl.nextPlayAt = 0;
  ctrl.localOutputLevel = 0;
}

function handleIncomingPcm(buf) {
  if (!buf || buf.byteLength < 2) return;
  const st = getStatus();
  if (st.muted || st.playbackTarget === 'mac') return;
  const ctx = ensurePlaybackCtx();
  if (!ctx) return;
  if (ctx.state === 'suspended') {
    ctrl.playbackBlocked = true;
  }
  const count = Math.floor(buf.byteLength / 2);
  if (!count) return;
  const view = new DataView(buf);
  const f32 = new Float32Array(count);
  let peak = 0;
  for (let i = 0; i < count; i++) {
    const s = view.getInt16(i * 2, true) / 32768;
    f32[i] = s;
    const a = Math.abs(s);
    if (a > peak) peak = a;
  }
  ctrl.localOutputLevel = peak;
  ctrl.lastLocalOutputAt = performance.now();

  const audioBuf = ctx.createBuffer(1, count, TARGET_RATE);
  if (typeof audioBuf.copyToChannel === 'function') {
    audioBuf.copyToChannel(f32, 0);
  } else {
    audioBuf.getChannelData(0).set(f32);
  }
  const src = ctx.createBufferSource();
  src.buffer = audioBuf;
  src.connect(ctrl.playbackGain);
  const now = ctx.currentTime;
  if (ctrl.nextPlayAt < now + 0.015) ctrl.nextPlayAt = now + 0.035;
  src.start(ctrl.nextPlayAt);
  ctrl.nextPlayAt += audioBuf.duration;
  ctrl.activeSources.add(src);
  src.onended = () => {
    ctrl.activeSources.delete(src);
    if (!ctrl.activeSources.size && performance.now() - ctrl.lastLocalOutputAt > 180) {
      ctrl.localOutputLevel = 0;
    }
  };
  for (const sub of ctrl.subscribers) sub.kickLevel?.();
}

function emitPcmFrame(samples) {
  if (!ctrl.ws || ctrl.ws.readyState !== WebSocket.OPEN) return;
  for (let i = 0; i < FRAME_SAMPLES; i++) {
    frameView.setInt16(i * 2, samples[i], true);
  }
  try { ctrl.ws.send(frameBuf); } catch (_) {}
}

async function startBrowserMic() {
  if (ctrl.micStream || ctrl.micStarting || PREVIEW || isNativeBridge()) return;
  if (!navigator.mediaDevices?.getUserMedia) {
    ctrl.micError = tp('Microphone unavailable — using text & playback');
    notify();
    return;
  }
  ctrl.micStarting = true;
  try {
    const stream = await navigator.mediaDevices.getUserMedia({
      audio: {
        channelCount: 1,
        echoCancellation: true,
        noiseSuppression: true,
        autoGainControl: true,
      },
    });
    if (!ctrl.subscribers.size || !ctrl.micDesired) {
      stream.getTracks().forEach((tr) => tr.stop());
      return;
    }
    const Ctx = window.AudioContext || window.webkitAudioContext;
    let ctx;
    try { ctx = new Ctx({ sampleRate: TARGET_RATE }); } catch (_) { ctx = new Ctx(); }
    if (ctx.state === 'suspended') await ctx.resume().catch(() => {});

    const source = ctx.createMediaStreamSource(stream);
    const processor = ctx.createScriptProcessor(1024, 1, 1);
    const silentGain = ctx.createGain();
    silentGain.gain.value = 0;

    const srcRate = ctx.sampleRate || 48_000;
    const step = srcRate / TARGET_RATE;
    let phase = 0;
    let prevSample = 0;
    const sampleQueue = new Int16Array(FRAME_SAMPLES);
    let queueLen = 0;

    processor.onaudioprocess = (ev) => {
      if (!ctrl.micStream) return;
      const input = ev.inputBuffer.getChannelData(0);
      if (!input || !input.length) return;
      const st = getStatus();
      const active = isActiveState(st.state);
      const muted = !!st.muted;
      const allowMic = !muted && (ctrl.handsFree || ctrl.pttActive);

      let peak = 0;
      for (let i = 0; i < input.length; i++) {
        const a = Math.abs(input[i]);
        if (a > peak) peak = a;
      }
      ctrl.localMicLevel = allowMic && active ? peak : 0;

      // Client-side VAD barge-in while speaking in hands-free mode
      if (allowMic && ctrl.handsFree && ctrl.bargeIn && st.state === 'speaking' && ctrl.wsOpen) {
        const thresh = VAD_THRESHOLDS[ctrl.vadSensitivity] ?? VAD_THRESHOLDS.medium;
        if (peak >= thresh) {
          ctrl.vadSpeechFrames++;
          if (ctrl.vadSpeechFrames >= 2 && Date.now() - ctrl.lastLocalBargeAt > 750) {
            ctrl.lastLocalBargeAt = Date.now();
            ctrl.vadSpeechFrames = 0;
            flushPlayback();
            sendWsJson({ type: 'interrupt', reason: 'vad-barge-in' });
          }
        } else {
          ctrl.vadSpeechFrames = 0;
        }
      } else {
        ctrl.vadSpeechFrames = 0;
      }

      if (!active || !ctrl.ws || ctrl.ws.readyState !== WebSocket.OPEN) {
        queueLen = 0;
        phase = 0;
        prevSample = input[input.length - 1];
        return;
      }

      if (!allowMic) {
        queueLen = 0;
        phase = 0;
        prevSample = input[input.length - 1];
        if (!ctrl.handsFree && !muted && ctrl.pttTailFrames > 0) {
          ctrl.pttTailFrames--;
          try { ctrl.ws.send(SILENT_FRAME_960); } catch (_) {}
        }
        return;
      }

      if (srcRate === TARGET_RATE) {
        for (let i = 0; i < input.length; i++) {
          const s = Math.max(-1, Math.min(1, input[i]));
          sampleQueue[queueLen++] = s < 0 ? Math.round(s * 32768) : Math.round(s * 32767);
          if (queueLen === FRAME_SAMPLES) {
            emitPcmFrame(sampleQueue);
            queueLen = 0;
          }
        }
      } else {
        const n = input.length;
        while (phase < n) {
          const idx = Math.floor(phase);
          const frac = phase - idx;
          const a = idx === 0 ? prevSample : input[idx - 1];
          const b = input[idx];
          const v = Math.max(-1, Math.min(1, a + (b - a) * frac));
          sampleQueue[queueLen++] = v < 0 ? Math.round(v * 32768) : Math.round(v * 32767);
          if (queueLen === FRAME_SAMPLES) {
            emitPcmFrame(sampleQueue);
            queueLen = 0;
          }
          phase += step;
        }
        phase -= n;
        prevSample = input[n - 1];
      }
      for (const sub of ctrl.subscribers) sub.kickLevel?.();
    };

    source.connect(processor);
    processor.connect(silentGain);
    silentGain.connect(ctx.destination);

    ctrl.micStream = stream;
    ctrl.micCtx = ctx;
    ctrl.micSource = source;
    ctrl.micProcessor = processor;
    ctrl.micGain = silentGain;
    ctrl.micError = '';
    notify();
  } catch (e) {
    const name = e?.name || '';
    ctrl.micError = name === 'NotAllowedError' || name === 'PermissionDeniedError'
      ? tp('Mic permission denied — using text & playback')
      : tp('Microphone unavailable — using text & playback');
    notify();
  } finally {
    ctrl.micStarting = false;
  }
}

function stopBrowserMic() {
  ctrl.localMicLevel = 0;
  ctrl.vadSpeechFrames = 0;
  try { ctrl.micProcessor?.disconnect(); } catch (_) {}
  try { ctrl.micSource?.disconnect(); } catch (_) {}
  try { ctrl.micGain?.disconnect(); } catch (_) {}
  if (ctrl.micStream) {
    try { ctrl.micStream.getTracks().forEach((tr) => tr.stop()); } catch (_) {}
  }
  if (ctrl.micCtx && ctrl.micCtx.state !== 'closed') {
    try { ctrl.micCtx.close(); } catch (_) {}
  }
  ctrl.micStream = null;
  ctrl.micCtx = null;
  ctrl.micSource = null;
  ctrl.micProcessor = null;
  ctrl.micGain = null;
}

function sendWsJson(obj) {
  if (!ctrl.ws || ctrl.ws.readyState !== WebSocket.OPEN) return false;
  try {
    ctrl.ws.send(JSON.stringify(obj));
    return true;
  } catch (_) {
    return false;
  }
}

function upsertFallbackTurn(role, text, turnId, streaming, append) {
  const st = getStatus();
  const turns = Array.isArray(st.turns) ? [...st.turns] : [];
  let target = null;
  if (turnId) target = [...turns].reverse().find((x) => x.role === role && x.turnId === turnId);
  else if (streaming) target = turns.length && turns[turns.length - 1].role === role && turns[turns.length - 1].streaming ? turns[turns.length - 1] : null;
  if (target) {
    target.text = append ? (target.text || '') + text : text;
    target.streaming = streaming;
    target.timestamp = Date.now();
  } else {
    turns.push({ id: `loc-${Date.now()}-${Math.random()}`, role, text, timestamp: Date.now(), streaming, turnId });
  }
  st.turns = turns.slice(-60);
}

function applyStatus(next) {
  if (!next || typeof next !== 'object') return;
  const prev = getStatus();
  const merged = { ...prev, ...next };
  if (!Array.isArray(merged.turns)) merged.turns = prev.turns || [];
  ctrl.status = merged;

  if (!ctrl.targetTouched && merged.playbackTarget) {
    ctrl.selectedTarget = merged.playbackTarget;
  } else if (merged.session?.playbackTarget) {
    ctrl.selectedTarget = merged.session.playbackTarget;
  }
  if (merged.session?.sessionKey && isActiveState(merged.state) && !ctrl.sessionTouched) {
    ctrl.selectedSessionKey = merged.session.sessionKey;
  }
  if (merged.session?.mode && isActiveState(merged.state) && !ctrl.modeTouched) {
    ctrl.selectedMode = merged.session.mode;
  }
  if (merged.muted) flushPlayback();

  if (!isActiveState(merged.state)) {
    if (Date.now() > ctrl.startingUntil) {
      ctrl.pttActive = false;
      ctrl.pttTailFrames = 0;
      ctrl.micDesired = false;
      stopBrowserMic();
      if (merged.state === 'idle') flushPlayback();
    }
  } else if (!isNativeBridge() && !PREVIEW && ctrl.micDesired && !ctrl.micStream && !ctrl.micStarting && !ctrl.micError) {
    startBrowserMic();
  }
  notify();
}

function handleVoiceEvent(msg) {
  if (!msg || typeof msg !== 'object') return;
  if (msg.type === 'voice.level') {
    const st = getStatus();
    if (typeof msg.micLevel === 'number') st.micLevel = msg.micLevel;
    if (typeof msg.outputLevel === 'number') st.outputLevel = msg.outputLevel;
    for (const sub of ctrl.subscribers) sub.kickLevel?.();
    return;
  }
  if (msg.type === 'clear' || msg.type === 'voice.interrupted' || msg.type === 'session.closed') {
    flushPlayback();
  }
  if (msg.status && typeof msg.status === 'object') {
    applyStatus(msg.status);
  } else if ('state' in msg || 'turns' in msg || 'micLevel' in msg || 'outputLevel' in msg || 'muted' in msg) {
    applyStatus(msg);
  } else if (msg.type) {
    const st = getStatus();
    const p = msg.data?.payload || msg.data || {};
    const txt = p.text || p.delta || p.transcript || '';
    const tid = msg.data?.turnId || p.turnId;
    if (msg.type === 'transcript.delta' && txt) upsertFallbackTurn('user', txt, tid, true, true);
    else if (msg.type === 'transcript.done' && txt) upsertFallbackTurn('user', txt, tid, false, false);
    else if (msg.type === 'output.text.delta' && txt) { st.state = 'speaking'; upsertFallbackTurn('assistant', txt, tid, true, true); }
    else if (msg.type === 'output.text.done' && txt) upsertFallbackTurn('assistant', txt, tid, false, false);
    else if (msg.type === 'session.started' || msg.type === 'session.ready' || msg.type === 'output.audio.done') st.state = 'listening';
    else if (msg.type === 'output.audio.started') st.state = 'speaking';
    else if (msg.type === 'session.closed') { st.state = 'idle'; st.session = null; }
  }
  if (msg.type === 'voice.error') {
    const errText = msg.data?.error || msg.data?.message || msg.error || msg.status?.lastError || tp('Voice error');
    ctrl.status = { ...getStatus(), state: 'error', lastError: errText };
  }
  notify();
}

function wsUrl() {
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
  return `${proto}//${location.host}/api/openclaw/voice/ws`;
}

function ensureWs() {
  if (PREVIEW || isNativeBridge() || !ctrl.subscribers.size || online === false) return;
  if (ctrl.ws && (ctrl.ws.readyState === WebSocket.OPEN || ctrl.ws.readyState === WebSocket.CONNECTING)) return;
  clearTimeout(ctrl.wsReconnectTimer);
  ctrl.wsReconnectTimer = 0;
  let socket;
  try {
    socket = new WebSocket(wsUrl());
    socket.binaryType = 'arraybuffer';
  } catch (_) {
    scheduleWsReconnect();
    return;
  }
  ctrl.ws = socket;
  socket.onopen = () => {
    if (ctrl.ws !== socket) return;
    ctrl.wsOpen = true;
    ctrl.wsAttempts = 0;
    notify();
  };
  socket.onmessage = (ev) => {
    if (ctrl.ws !== socket) return;
    if (ev.data instanceof ArrayBuffer) {
      handleIncomingPcm(ev.data);
    } else if (typeof Blob !== 'undefined' && ev.data instanceof Blob) {
      ev.data.arrayBuffer().then(handleIncomingPcm).catch(() => {});
    } else if (typeof ev.data === 'string') {
      const doc = safeParseJson(ev.data);
      if (doc) handleVoiceEvent(doc);
    }
  };
  socket.onerror = () => {
    if (ctrl.ws !== socket) return;
    ctrl.wsOpen = false;
  };
  socket.onclose = () => {
    if (ctrl.ws !== socket) return;
    ctrl.ws = null;
    ctrl.wsOpen = false;
    notify();
    if (ctrl.subscribers.size && !PREVIEW) scheduleWsReconnect();
  };
}

function scheduleWsReconnect() {
  if (ctrl.wsReconnectTimer || PREVIEW || isNativeBridge() || !ctrl.subscribers.size) return;
  const delay = Math.min(10_000, Math.round(1200 * Math.pow(1.5, ctrl.wsAttempts++)));
  ctrl.wsReconnectTimer = setTimeout(() => {
    ctrl.wsReconnectTimer = 0;
    ensureWs();
  }, delay);
}

function closeWs() {
  clearTimeout(ctrl.wsReconnectTimer);
  ctrl.wsReconnectTimer = 0;
  const s = ctrl.ws;
  ctrl.ws = null;
  ctrl.wsOpen = false;
  if (s) {
    try { s.close(); } catch (_) {}
  }
}

async function refreshStatusHttp() {
  if (PREVIEW || online === false) return;
  try {
    const st = await apiVoice('/openclaw/voice/status', null, 'GET', 5000);
    if (st && typeof st === 'object') applyStatus(st);
  } catch (_) {}
}

function syncNativeState() {
  if (!isNativeBridge()) return;
  try {
    const raw = bridge.voiceState?.();
    const parsed = safeParseJson(raw);
    if (parsed) {
      applyStatus(parsed.status && typeof parsed.status === 'object' ? parsed.status : parsed);
      ctrl.lastNativeStateAt = Date.now();
    }
  } catch (_) {}
}

function mergeSessionsList(apiList = null) {
  const map = new Map();
  const add = (key, label, status = 'idle', meta = '') => {
    const k = String(key || '').trim();
    if (!k) return;
    const prev = map.get(k);
    map.set(k, {
      key: k,
      label: label || prev?.label || k,
      status: status || prev?.status || 'idle',
      meta: meta || prev?.meta || '',
    });
  };
  if (Array.isArray(apiList)) {
    for (const row of apiList) {
      const k = row.sessionKey || String(row.session?.id || '').replace(/^openclaw:/, '');
      const s = row.session;
      const lbl = s?.title || s?.name || k;
      const meta = s?.project && s.project !== lbl ? s.project : (s?.model || '');
      add(k, lbl, s?.status, meta);
    }
  }
  for (const s of D.work?.sessions || []) {
    if (s.tool !== 'openclaw') continue;
    const k = String(s.id || '').replace(/^openclaw:/, '');
    const lbl = s.title || s.name || k;
    const meta = s.project && s.project !== lbl ? s.project : (s.model || '');
    add(k, lbl, s.status, meta);
  }
  ctrl.sessions = [...map.values()];
  notify();
}

async function refreshSessionsHttp() {
  if (PREVIEW || online === false) { mergeSessionsList(); return false; }
  try {
    const res = await api('/openclaw/sessions', 'GET', 5000);
    mergeSessionsList(res?.sessions || []);
    return true;
  } catch (_) {
    mergeSessionsList();
    return false;
  }
}

function ensureTransportActive() {
  clearTimeout(ctrl.teardownTimer);
  ctrl.teardownTimer = 0;
  if (PREVIEW) return;
  if (isNativeBridge()) {
    if (!ctrl.unsubNative) ctrl.unsubNative = onOpenClawVoice(handleVoiceEvent);
    syncNativeState();
    if (!ctrl.status) refreshStatusHttp();
  } else {
    ensureUnlockListener();
    ensureWs();
    if (!ctrl.wsOpen) refreshStatusHttp();
  }
}

function scheduleTransportTeardown() {
  clearTimeout(ctrl.teardownTimer);
  ctrl.teardownTimer = setTimeout(() => {
    if (ctrl.subscribers.size > 0) return;
    ctrl.unsubNative?.();
    ctrl.unsubNative = null;
    closeWs();
    stopBrowserMic();
    flushPlayback();
    if (ctrl.playbackCtx && ctrl.playbackCtx.state !== 'closed') {
      try { ctrl.playbackCtx.close(); } catch (_) {}
      ctrl.playbackCtx = null;
      ctrl.playbackGain = null;
    }
  }, 250);
}

function sendNativeCmd(cmdObj, httpFallback) {
  if (bridge?.voiceCommand) {
    try {
      const res = bridge.voiceCommand(JSON.stringify(cmdObj));
      if (res !== false) return Promise.resolve(res);
    } catch (_) {}
  }
  return httpFallback();
}

async function startSession(overrides = {}) {
  if (PREVIEW || ctrl.actionBusy) return;
  const st = getStatus();
  if (st.enabled === false && cfg.openclaw?.voiceEnabled === false) {
    toast(tp('Turn on OpenClaw Voice in Settings › OpenClaw'), 'warn');
    return;
  }
  for (const sub of ctrl.subscribers) sub.onWake?.();
  const mode = overrides.mode || ctrl.selectedMode || 'auto';
  const sessionKey = overrides.sessionKey !== undefined ? overrides.sessionKey : ctrl.selectedSessionKey;
  const playbackTarget = overrides.playbackTarget || ctrl.selectedTarget || st.playbackTarget || 'phone';
  const payload = {
    type: 'start',
    mode,
    playbackTarget,
  };
  if (sessionKey) payload.sessionKey = sessionKey;

  if (!isNativeBridge()) {
    ensurePlaybackCtx();
    ctrl.micDesired = true;
    ctrl.micError = '';
    startBrowserMic();
  }

  ctrl.status = { ...st, state: 'connecting', lastError: null };
  ctrl.startingUntil = Date.now() + 2500;
  notify();

  ctrl.actionBusy = true;
  try {
    if (isNativeBridge()) {
      const nativeOpts = {
        ...payload,
        handsFree: ctrl.handsFree,
        bargeIn: ctrl.bargeIn,
        vadSensitivity: ctrl.vadSensitivity,
      };
      delete nativeOpts.type;
      const res = bridge.voiceStart(JSON.stringify(nativeOpts));
      if (res === false) throw new Error(tp('Could not start native OpenClaw voice'));
      if (typeof res === 'string' && res.trim().startsWith('{')) {
        const doc = safeParseJson(res);
        if (doc?.error) throw new Error(doc.error);
        if (doc) handleVoiceEvent(doc);
      }
      setTimeout(syncNativeState, 250);
    } else if (ctrl.wsOpen && sendWsJson(payload)) {
      // Status arrives over WS broadcast
    } else {
      const { type: _drop, ...q } = payload;
      const res = await apiVoice('/openclaw/voice/start', q, 'POST', 15_000);
      if (res) {
        ctrl.startingUntil = 0;
        applyStatus(res);
      }
    }
  } catch (e) {
    ctrl.startingUntil = 0;
    ctrl.micDesired = false;
    stopBrowserMic();
    const msg = e?.message || tp('Could not start voice session');
    ctrl.status = { ...getStatus(), state: 'error', lastError: msg };
    notify();
    toast(msg, 'err');
  } finally {
    ctrl.actionBusy = false;
  }
}

async function stopSession(disposition = 'detach') {
  if (PREVIEW) return;
  ctrl.startingUntil = 0;
  ctrl.pttActive = false;
  ctrl.pttTailFrames = 0;
  ctrl.micDesired = false;
  stopBrowserMic();
  flushPlayback();
  for (const sub of ctrl.subscribers) sub.onSleep?.();
  try {
    if (isNativeBridge() && bridge?.voiceStop) {
      bridge.voiceStop(disposition);
      setTimeout(syncNativeState, 200);
    } else if (ctrl.wsOpen && sendWsJson({ type: 'stop', disposition })) {
      // Status arrives over WS broadcast
    } else {
      const res = await apiVoice('/openclaw/voice/stop', { disposition }, 'POST', 8000);
      if (res) applyStatus(res);
    }
  } catch (e) {
    toast(e?.message || tp('Could not stop voice session'), 'err');
  }
}

async function interruptSession(reason = 'user-tap') {
  if (PREVIEW) return;
  flushPlayback();
  try {
    if (isNativeBridge()) {
      await sendNativeCmd({ type: 'interrupt', reason }, () => apiVoice('/openclaw/voice/interrupt', { reason }, 'POST', 5000));
    } else if (ctrl.wsOpen && sendWsJson({ type: 'interrupt', reason })) {
      // WS updates status
    } else {
      const res = await apiVoice('/openclaw/voice/interrupt', { reason }, 'POST', 5000);
      if (res) applyStatus(res);
    }
  } catch (e) {
    toast(e?.message || tp('Could not interrupt'), 'err');
  }
}

async function toggleMute() {
  if (PREVIEW) return;
  const st = getStatus();
  const next = !st.muted;
  ctrl.status = { ...st, muted: next };
  if (next) flushPlayback();
  notify();
  try {
    if (isNativeBridge()) {
      await sendNativeCmd({ type: 'mute', muted: next }, () => apiVoice('/openclaw/voice/mute', { muted: next }, 'POST', 5000));
    } else if (ctrl.wsOpen && sendWsJson({ type: 'mute', muted: next })) {
      // WS updates status
    } else {
      const res = await apiVoice('/openclaw/voice/mute', { muted: next }, 'POST', 5000);
      if (res) applyStatus(res);
    }
  } catch (e) {
    toast(e?.message || tp('Could not update mute'), 'err');
  }
}

async function setTarget(target) {
  if (PREVIEW) return;
  ctrl.targetTouched = true;
  ctrl.selectedTarget = target;
  ctrl.status = { ...getStatus(), playbackTarget: target };
  if (target === 'mac') flushPlayback();
  notify();
  try {
    if (isNativeBridge()) {
      await sendNativeCmd({ type: 'target', playbackTarget: target }, () => apiVoice('/openclaw/voice/target', { target }, 'POST', 5000));
    } else if (ctrl.wsOpen && sendWsJson({ type: 'target', playbackTarget: target })) {
      // WS updates status
    } else {
      const res = await apiVoice('/openclaw/voice/target', { target }, 'POST', 5000);
      if (res) applyStatus(res);
    }
  } catch (e) {
    toast(e?.message || tp('Could not switch audio target'), 'err');
  }
}

async function sendPromptText(rawText) {
  const text = String(rawText || '').trim();
  if (!text || PREVIEW) return false;
  const st = getStatus();
  const realtimeLive = isActiveState(st.state) && st.session?.gatewaySession && st.session?.mode === 'realtime';
  try {
    if (realtimeLive) {
      if (isNativeBridge()) {
        await sendNativeCmd({ type: 'steer', text }, () => apiVoice('/openclaw/voice/steer', { text }, 'POST', 10_000));
      } else if (ctrl.wsOpen && sendWsJson({ type: 'steer', text })) {
        // Sent over WS
      } else {
        await apiVoice('/openclaw/voice/steer', { text }, 'POST', 10_000);
      }
      toast(tp('Steered OpenClaw'), 'ok');
    } else {
      const sk = ctrl.selectedSessionKey || st.session?.sessionKey || '';
      const cmd = { type: 'say', text, ask: true };
      if (sk) cmd.sessionKey = sk;
      if (isNativeBridge()) {
        await sendNativeCmd(cmd, () => apiVoice('/openclaw/voice/say', { text, ask: true, sessionKey: sk }, 'POST', 15_000));
      } else {
        // Ensure browser audio context unlocked when user submits a spoken-reply prompt
        ensurePlaybackCtx();
        if (ctrl.wsOpen && sendWsJson(cmd)) {
          // Sent over WS
        } else {
          await apiVoice('/openclaw/voice/say', { text, ask: true, sessionKey: sk }, 'POST', 15_000);
        }
      }
    }
    return true;
  } catch (e) {
    toast(e?.message || tp('Could not reach OpenClaw'), 'err');
    return false;
  }
}

function setPtt(active) {
  const next = !!active;
  if (next === ctrl.pttActive) return;
  ctrl.pttActive = next;
  const st = getStatus();
  if (next) {
    ctrl.pttTailFrames = 0;
    if (!isActiveState(st.state)) {
      startSession();
    } else {
      if (st.state === 'speaking') interruptSession('ptt-barge-in');
      if (!isNativeBridge()) {
        ensurePlaybackCtx();
        ctrl.micDesired = true;
        startBrowserMic();
      }
    }
    if (isNativeBridge()) {
      try { bridge.voiceCommand?.(JSON.stringify({ type: 'ptt', active: true })); } catch (_) {}
    }
  } else {
    if (!isNativeBridge() && isActiveState(st.state)) {
      ctrl.pttTailFrames = 22;
    }
    if (isNativeBridge()) {
      try { bridge.voiceCommand?.(JSON.stringify({ type: 'ptt', active: false })); } catch (_) {}
    }
  }
  notify();
}

export function findOpenClawVoicePage() {
  return pages.findIndex((p) => (p.widgets || []).some((w) =>
    w.type === 'openclaw-voice'
    || (w.type === 'stack' && parseWidgets(w.options?.widgets).some((c) => c.type === 'openclaw-voice'))
  ));
}

export async function startVoiceSession({ sessionKey = '', jump = false, onJump = null } = {}) {
  const key = String(sessionKey || '').replace(/^openclaw:/, '').trim();
  if (key) {
    ctrl.sessionTouched = true;
    ctrl.selectedSessionKey = key;
    notify();
  }
  if (jump) {
    const pi = findOpenClawVoicePage();
    if (pi >= 0) {
      if (typeof onJump === 'function') onJump();
      gotoPageRef(pi + 1);
    }
  }
  await startSession({ sessionKey: key || undefined });
  if (findOpenClawVoicePage() < 0) toast(tp('OpenClaw Voice started'), 'ok');
}

function stateLabel(state) {
  switch (state) {
    case 'connecting': return tp('Connecting');
    case 'listening': return tp('Listening');
    case 'thinking': return tp('Thinking');
    case 'speaking': return tp('Speaking');
    case 'error': return tp('Error');
    default: return tp('Idle');
  }
}

function buildCharacterSvg() {
  const tpl = document.createElement('template');
  tpl.innerHTML = `<svg class="oc-char-svg" viewBox="0 0 120 120" aria-hidden="true">
    <defs>
      <radialGradient id="ocCharBg" cx="38%" cy="30%" r="72%">
        <stop offset="0%" stop-color="rgba(255,255,255,0.18)"/>
        <stop offset="100%" stop-color="rgba(10,14,22,0.92)"/>
      </radialGradient>
    </defs>
    <g class="oc-char-antenna">
      <line x1="60" y1="22" x2="60" y2="9" stroke="currentColor" stroke-width="3" stroke-linecap="round"/>
      <circle class="oc-char-spark" cx="60" cy="7" r="4.5"/>
    </g>
    <rect class="oc-char-ear oc-char-ear-l" x="11" y="47" width="10" height="26" rx="5"/>
    <rect class="oc-char-ear oc-char-ear-r" x="99" y="47" width="10" height="26" rx="5"/>
    <rect class="oc-char-shell" x="20" y="22" width="80" height="76" rx="28" fill="url(#ocCharBg)"/>
    <rect class="oc-char-visor" x="29" y="34" width="62" height="48" rx="18"/>
    <ellipse class="oc-cheek oc-cheek-l" cx="37" cy="63" rx="4.5" ry="2.5"/>
    <ellipse class="oc-cheek oc-cheek-r" cx="83" cy="63" rx="4.5" ry="2.5"/>
    <g class="oc-eyes">
      <g class="oc-eye oc-eye-l">
        <rect class="oc-eye-sclera" x="39" y="44" width="13" height="15" rx="6.5"/>
        <circle class="oc-pupil" cx="45.5" cy="51.5" r="3.4"/>
      </g>
      <g class="oc-eye oc-eye-r">
        <rect class="oc-eye-sclera" x="68" y="44" width="13" height="15" rx="6.5"/>
        <circle class="oc-pupil" cx="74.5" cy="51.5" r="3.4"/>
      </g>
    </g>
    <g class="oc-mouth">
      <path class="oc-mouth-arc" d="M 48 69 Q 60 76 72 69" fill="none" stroke-linecap="round" stroke-width="2.6"/>
      <g class="oc-mouth-eq">
        <rect class="oc-eq-b oc-eq-1" x="45" y="65" width="4" height="8" rx="2"/>
        <rect class="oc-eq-b oc-eq-2" x="51.5" y="63" width="4" height="12" rx="2"/>
        <rect class="oc-eq-b oc-eq-3" x="58" y="61" width="4" height="16" rx="2"/>
        <rect class="oc-eq-b oc-eq-4" x="64.5" y="63" width="4" height="12" rx="2"/>
        <rect class="oc-eq-b oc-eq-5" x="71" y="65" width="4" height="8" rx="2"/>
      </g>
    </g>
  </svg>`;
  return tpl.content.firstElementChild;
}

const AVATAR_STORE_KEY = 'oc:voice-avatar';
const CHARACTER_STORE_KEY = 'oc:voice-character';
const BACKGROUND_STORE_KEY = 'oc:voice-background';

// A choice tapped in Voice settings wins only until the widget's own option is changed again.
function resolvePref(key, optValue, allowed, fallback) {
  const opt = allowed.includes(optValue) ? optValue : fallback;
  const saved = store.get(key, null);
  if (saved && allowed.includes(saved.mode) && saved.opt === opt) return saved.mode;
  return opt;
}
// Matches the `max-height: 180px` container query that docks the action buttons to the right.
const SHORT_CARD_PX = 180;

W['openclaw-voice'] = {
  needs: ['work', 'state', 'tick'],
  create(box, { o, page }) {
    let showTranscript = o.showTranscript !== false;
    let settingsOpen = false;
    const resolveAvatarMode = () => {
      // A tap in Voice settings wins only until the widget's own `avatar` option is changed again.
      const optMode = o.avatar === 'classic' ? 'classic' : 'anime';
      const saved = store.get(AVATAR_STORE_KEY, null);
      if (saved && (saved.mode === 'anime' || saved.mode === 'classic') && saved.opt === optMode) return saved.mode;
      return optMode;
    };
    let avatarMode = resolveAvatarMode();
    const characterIds = Object.keys(CHARACTERS);
    const backgroundIds = Object.keys(BACKGROUNDS);
    let characterId = resolvePref(CHARACTER_STORE_KEY, o.character, characterIds, DEFAULT_CHARACTER);
    let backgroundId = resolvePref(BACKGROUND_STORE_KEY, o.background, backgroundIds, DEFAULT_BACKGROUND);
    box.classList.toggle('no-transcript', !showTranscript);
    box.dataset.avatar = avatarMode;

    // Seed defaults when first mounted or when widget options changed in Settings
    const optSig = JSON.stringify([o.mode || '', o.sessionKey || '', o.agentId || '', o.handsFree !== false, o.avatar || '', o.character || '', o.background || '', cfg.openclaw?.voiceMode || '', cfg.openclaw?.playbackTarget || '']);
    if (optSig !== ctrl.lastOptSig && !isActiveState(getStatus().state)) {
      ctrl.lastOptSig = optSig;
      ctrl.modeTouched = false;
      ctrl.sessionTouched = false;
      ctrl.targetTouched = false;
      ctrl.inputModeTouched = false;
    }
    if (!ctrl.modeTouched) ctrl.selectedMode = o.mode || cfg.openclaw?.voiceMode || 'auto';
    if (!ctrl.sessionTouched) {
      const optSk = String(o.sessionKey || '').trim();
      const optAgent = String(o.agentId || '').trim();
      ctrl.selectedSessionKey = optSk || (optAgent ? `agent:${optAgent}:main` : '');
    }
    if (!ctrl.targetTouched) ctrl.selectedTarget = cfg.openclaw?.playbackTarget || 'phone';
    if (!ctrl.inputModeTouched) ctrl.handsFree = o.handsFree !== false;
    ctrl.bargeIn = o.bargeIn !== false;
    ctrl.vadSensitivity = ['low', 'medium', 'high'].includes(o.vadSensitivity) ? o.vadSensitivity : 'medium';

    // Header
    const statePill = h('span', 'oc-pill', tp('Idle'));
    const metaChip = h('span', 'oc-meta');
    const viewToggle = h('button', 'oc-icon-btn oc-view-btn', icon('message-square'));
    viewToggle.type = 'button';
    viewToggle.title = tp('Transcript');
    viewToggle.setAttribute('aria-label', tp('Toggle transcript'));
    if (!showTranscript) viewToggle.hidden = true;

    const settingsBtn = h('button', 'oc-icon-btn oc-gear-btn', icon('settings'));
    settingsBtn.type = 'button';
    settingsBtn.title = tp('Voice settings');
    settingsBtn.setAttribute('aria-label', tp('Voice settings'));

    const head = h('div', 'oc-head',
      h('div', 'oc-title-wrap',
        h('span', 'oc-lobster', '🦞'),
        h('span', 'oc-title', o.title || 'OpenClaw Voice'),
        statePill),
      h('div', 'oc-head-meta', metaChip, viewToggle, settingsBtn));

    const noticeEl = h('div', 'oc-notice');
    noticeEl.hidden = true;

    // Reactive AI Character Stage
    const charHalo = h('span', 'oc-char-halo');
    const charOrbit = h('span', 'oc-char-orbit',
      h('span', 'oc-orbit-dot oc-od-1'),
      h('span', 'oc-orbit-dot oc-od-2'),
      h('span', 'oc-orbit-dot oc-od-3'));
    const charSvg = buildCharacterSvg();
    const animeAvatar = createAnimeAvatar({ character: characterId, background: backgroundId });
    const syncAvatarVisibility = () => {
      const isAnime = avatarMode === 'anime';
      box.dataset.avatar = avatarMode;
      // SVGElement has no `hidden` IDL property; set the attribute so `[hidden]` CSS applies.
      charSvg.toggleAttribute('hidden', isAnime);
      animeAvatar.el.hidden = !isAnime;
    };
    const charMuteBadge = h('span', 'oc-char-mute-badge', icon('mic-off'));
    charMuteBadge.hidden = true;
    const charBtn = h('button', 'oc-char-btn', charHalo, charOrbit, charSvg, animeAvatar.el, charMuteBadge);
    charBtn.type = 'button';
    syncAvatarVisibility();
    const charCaption = h('div', 'oc-orb-caption', tp('Tap to wake'));

    // Primary Action Dock (Mute + Start/End only)
    const muteBtn = h('button', 'oc-btn oc-mute', icon('mic'), h('span', 'oc-btn-lbl', tp('Mute')));
    muteBtn.type = 'button';

    const primaryBtn = h('button', 'oc-btn oc-primary', icon('play'), h('span', 'oc-btn-lbl', tp('Start')));
    primaryBtn.type = 'button';

    const actionsRow = h('div', 'oc-actions', muteBtn, primaryBtn);

    const orbArea = h('div', 'oc-orb-area', charBtn, charCaption);
    const stage = h('div', 'oc-stage', orbArea, actionsRow);

    // Streaming Transcript + Prompt Bar (tool names excluded)
    const turnsEl = h('div', 'oc-turns');
    const promptInput = h('input', 'oc-prompt-input');
    promptInput.type = 'text';
    promptInput.autocomplete = 'off';
    promptInput.spellcheck = false;
    promptInput.enterKeyhint = 'send';
    promptInput.placeholder = tp('Ask or steer OpenClaw…');

    const promptSend = h('button', 'oc-prompt-send', icon('send'));
    promptSend.type = 'submit';
    promptSend.setAttribute('aria-label', tp('Send'));

    const promptForm = h('form', 'oc-prompt', promptInput, promptSend);
    const conv = h('div', 'oc-conv', turnsEl, promptForm);
    if (!showTranscript) conv.hidden = true;

    const body = h('div', 'oc-body', stage, conv);

    // Secondary Controls inside Settings View (revealed via gear button)
    const modeSel = h('select', 'oc-sel oc-mode');
    modeSel.setAttribute('aria-label', tp('Voice mode'));
    for (const [val, lbl] of MODE_CHOICES) {
      const opt = document.createElement('option');
      opt.value = val;
      opt.textContent = tp(lbl);
      modeSel.appendChild(opt);
    }

    const sessSel = h('select', 'oc-sel oc-session');
    sessSel.setAttribute('aria-label', tp('Session'));

    const targetBtns = TARGET_CHOICES.map(([val, lbl]) => {
      const b = h('button', 'oc-seg-btn', tp(lbl));
      b.type = 'button';
      b.dataset.val = val;
      b.addEventListener('click', () => { haptic(); setTarget(val); });
      return b;
    });
    const targetSeg = h('div', 'oc-seg oc-target', ...targetBtns);
    targetSeg.setAttribute('role', 'group');
    targetSeg.setAttribute('aria-label', tp('Playback output'));

    const vadBtn = h('button', 'oc-seg-btn', 'VAD');
    vadBtn.type = 'button';
    vadBtn.title = tp('Hands-free listening');
    const pttBtnMode = h('button', 'oc-seg-btn', 'PTT');
    pttBtnMode.type = 'button';
    pttBtnMode.title = tp('Push to talk');
    const inputSeg = h('div', 'oc-seg oc-input-mode', vadBtn, pttBtnMode);

    const avatarAnimeBtn = h('button', 'oc-seg-btn', tp('Anime'));
    avatarAnimeBtn.type = 'button';
    const avatarClassicBtn = h('button', 'oc-seg-btn', tp('Classic'));
    avatarClassicBtn.type = 'button';
    const avatarSeg = h('div', 'oc-seg oc-avatar-seg', avatarAnimeBtn, avatarClassicBtn);

    // Character and background are independent layers; each gets its own picker.
    const mkSeg = (ids, table, cls) => {
      const btns = ids.map((id) => {
        const b = h('button', 'oc-seg-btn', tp(table[id].label));
        b.type = 'button';
        b.dataset.val = id;
        return b;
      });
      return { btns, el: h('div', `oc-seg ${cls}`, ...btns) };
    };
    const characterSeg = mkSeg(characterIds, CHARACTERS, 'oc-character-seg');
    const backgroundSeg = mkSeg(backgroundIds, BACKGROUNDS, 'oc-background-seg');
    const characterField = h('div', 'oc-set-field oc-anime-only', h('span', 'oc-set-lbl', tp('Character')), characterSeg.el);
    const backgroundField = h('div', 'oc-set-field oc-anime-only', h('span', 'oc-set-lbl', tp('Background')), backgroundSeg.el);

    const interruptBtn = h('button', 'oc-btn oc-interrupt', icon('square'), h('span', 'oc-btn-lbl', tp('Interrupt AI')));
    interruptBtn.type = 'button';

    const transcriptBtn = h('button', 'oc-btn oc-transcript-toggle', icon('message-square'), h('span', 'oc-btn-lbl', tp('Transcript')));
    transcriptBtn.type = 'button';
    if (o.showTranscript === false) transcriptBtn.hidden = true;

    const settingsDoneBtn = h('button', 'oc-settings-done', tp('Done'));
    settingsDoneBtn.type = 'button';
    const settingsMeta = h('div', 'oc-settings-meta');

    const settingsPane = h('div', 'oc-settings',
      h('div', 'oc-settings-head',
        h('span', 'oc-settings-title', tp('Voice settings')),
        settingsDoneBtn),
      h('div', 'oc-settings-grid',
        h('label', 'oc-set-field', h('span', 'oc-set-lbl', tp('Mode')), modeSel),
        h('label', 'oc-set-field', h('span', 'oc-set-lbl', tp('Session')), sessSel),
        h('div', 'oc-set-field', h('span', 'oc-set-lbl', tp('Output')), targetSeg),
        h('div', 'oc-set-field', h('span', 'oc-set-lbl', tp('Input')), inputSeg),
        h('div', 'oc-set-field oc-set-span', h('span', 'oc-set-lbl', tp('Avatar')), avatarSeg),
        characterField,
        backgroundField),
      h('div', 'oc-settings-actions', interruptBtn, transcriptBtn),
      settingsMeta);
    settingsPane.hidden = true;

    box.append(head, noticeEl, body, settingsPane);

    // Anime mode paints the character across the whole card; frame her face inside the space the
    // overlaid controls leave free: the stage column (beside a transcript or above it) down to the
    // action buttons. Re-solved whenever the card or that region changes size.
    const frameAvatar = () => {
      if (avatarMode !== 'anime' || !box.isConnected) return;
      const br = box.getBoundingClientRect();
      if (!br.width || !br.height) return;
      const sr = stage.getBoundingClientRect();
      const ar = actionsRow.getBoundingClientRect();
      const hr = head.getBoundingClientRect();
      const stageShown = sr.width > 0 && sr.height > 0;
      const left = stageShown ? sr.left - br.left : 0;
      const width = stageShown ? sr.width : br.width;
      // Short cards dock the buttons in a right-hand column (see style.css), so she gets the full card
      // height beside them, framed face-first.
      if (br.height <= SHORT_CARD_PX) {
        const or = orbArea.getBoundingClientRect();
        const ox = or.width > 0 ? or.left - br.left : left;
        const ow = or.width > 0 ? or.width : width;
        animeAvatar.layout(br.width, br.height, { x: ox, y: 0, w: ow, h: br.height }, { face: true });
        return;
      }
      const top = Math.max(0, hr.top - br.top);
      const bottom = ar.height > 0 ? ar.top - br.top : (stageShown ? sr.bottom - br.top : br.height);
      animeAvatar.layout(br.width, br.height, { x: left, y: top, w: width, h: Math.max(0, bottom - top) });
    };
    let frameRaf = 0;
    const scheduleFrame = () => {
      if (frameRaf) return;
      frameRaf = requestAnimationFrame(() => { frameRaf = 0; frameAvatar(); });
    };
    const frameObserver = typeof ResizeObserver === 'function' ? new ResizeObserver(scheduleFrame) : null;
    frameObserver?.observe(box);
    frameObserver?.observe(stage);
    frameObserver?.observe(actionsRow);

    // Event wiring
    let compactChat = false;
    const setSettingsOpen = (open) => {
      settingsOpen = !!open;
      box.classList.toggle('is-settings', settingsOpen);
      settingsPane.hidden = !settingsOpen;
      body.hidden = settingsOpen;
      settingsBtn.classList.toggle('on', settingsOpen);
      settingsBtn.setAttribute('aria-expanded', String(settingsOpen));
    };

    settingsBtn.addEventListener('click', () => {
      haptic();
      setSettingsOpen(!settingsOpen);
    });
    settingsDoneBtn.addEventListener('click', () => {
      haptic();
      setSettingsOpen(false);
    });

    viewToggle.addEventListener('click', () => {
      haptic();
      compactChat = !compactChat;
      box.classList.toggle('show-chat-compact', compactChat);
      viewToggle.replaceChildren(icon(compactChat ? 'mic' : 'message-square'));
      viewToggle.classList.toggle('on', compactChat);
    });

    transcriptBtn.addEventListener('click', () => {
      haptic();
      showTranscript = !showTranscript;
      box.classList.toggle('no-transcript', !showTranscript);
      conv.hidden = !showTranscript;
      viewToggle.hidden = !showTranscript;
      notify();
    });

    modeSel.addEventListener('change', () => {
      haptic();
      ctrl.modeTouched = true;
      ctrl.selectedMode = modeSel.value;
      if (isActiveState(getStatus().state)) {
        startSession({ mode: ctrl.selectedMode });
      }
    });

    sessSel.addEventListener('change', () => {
      haptic();
      ctrl.sessionTouched = true;
      ctrl.selectedSessionKey = sessSel.value;
      if (isActiveState(getStatus().state)) {
        startSession({ sessionKey: ctrl.selectedSessionKey });
      }
    });

    vadBtn.addEventListener('click', () => {
      haptic();
      ctrl.inputModeTouched = true;
      ctrl.handsFree = true;
      setPtt(false);
      notify();
    });

    pttBtnMode.addEventListener('click', () => {
      haptic();
      ctrl.inputModeTouched = true;
      ctrl.handsFree = false;
      notify();
    });

    const setAvatarMode = (nextMode) => {
      haptic();
      avatarMode = nextMode === 'classic' ? 'classic' : 'anime';
      store.set(AVATAR_STORE_KEY, { mode: avatarMode, opt: o.avatar === 'classic' ? 'classic' : 'anime' });
      syncAvatarVisibility();
      render();
      scheduleFrame();
    };
    for (const b of characterSeg.btns) {
      b.addEventListener('click', () => {
        haptic();
        characterId = b.dataset.val;
        store.set(CHARACTER_STORE_KEY, { mode: characterId, opt: characterIds.includes(o.character) ? o.character : DEFAULT_CHARACTER });
        animeAvatar.setCharacter(characterId);
        render();
      });
    }
    for (const b of backgroundSeg.btns) {
      b.addEventListener('click', () => {
        haptic();
        backgroundId = b.dataset.val;
        store.set(BACKGROUND_STORE_KEY, { mode: backgroundId, opt: backgroundIds.includes(o.background) ? o.background : DEFAULT_BACKGROUND });
        animeAvatar.setBackground(backgroundId);
        render();
      });
    }
    avatarAnimeBtn.addEventListener('click', () => setAvatarMode('anime'));
    avatarClassicBtn.addEventListener('click', () => setAvatarMode('classic'));

    muteBtn.addEventListener('click', () => {
      haptic();
      toggleMute();
    });

    interruptBtn.addEventListener('click', () => {
      haptic();
      interruptSession('settings-tap');
      setSettingsOpen(false);
    });

    primaryBtn.addEventListener('click', () => {
      haptic();
      if (isActiveState(getStatus().state)) stopSession('detach');
      else startSession();
    });

    // Character tap (VAD) & hold-to-talk (PTT)
    let pttPointer = null;
    let suppressNextCharClick = false;
    const endPttChar = (e) => {
      if (pttPointer === null || (e && e.pointerId != null && e.pointerId !== pttPointer)) return;
      pttPointer = null;
      charBtn.classList.remove('held');
      setPtt(false);
    };
    charBtn.addEventListener('pointerdown', (e) => {
      if (ctrl.handsFree) return;
      if (e.pointerType === 'mouse' && e.button !== 0) return;
      e.preventDefault();
      haptic();
      pttPointer = e.pointerId ?? 0;
      suppressNextCharClick = true;
      charBtn.classList.add('held');
      try { charBtn.setPointerCapture(e.pointerId); } catch (_) {}
      setPtt(true);
    });
    charBtn.addEventListener('pointerup', endPttChar);
    charBtn.addEventListener('pointercancel', endPttChar);
    charBtn.addEventListener('lostpointercapture', endPttChar);
    charBtn.addEventListener('contextmenu', (e) => { if (!ctrl.handsFree) e.preventDefault(); });

    charBtn.addEventListener('click', () => {
      if (suppressNextCharClick) {
        suppressNextCharClick = false;
        return;
      }
      if (!ctrl.handsFree) return;
      haptic();
      const st = getStatus();
      animeAvatar.triggerReact();
      if (!isActiveState(st.state)) {
        startSession();
      } else if (st.state === 'speaking' || st.state === 'thinking') {
        charBtn.classList.add('is-reacting');
        setTimeout(() => charBtn.classList.remove('is-reacting'), 260);
        interruptSession('char-tap');
      } else {
        toggleMute();
      }
    });

    let sendingPrompt = false;
    promptForm.addEventListener('submit', async (e) => {
      e.preventDefault();
      if (sendingPrompt) return;
      const text = promptInput.value.trim();
      if (!text) return;
      haptic();
      sendingPrompt = true;
      promptSend.disabled = true;
      const ok = await sendPromptText(text);
      sendingPrompt = false;
      promptSend.disabled = false;
      if (ok) {
        promptInput.value = '';
        promptInput.focus();
      }
    });

    // Level & character equalizer animation loop (only runs during active listening/speaking when visible)
    let levelRaf = 0;
    let shownLvl = 0;
    let lastCssLvl = -1;
    let lastSessSig = '';
    let lastTurnsSig = '';

    const visible = () => !idle() && !document.body.classList.contains('night')
      && box.isConnected && pages[curPage] === page && !box.closest('.stack-item:not(.active)');

    const setMouthBars = (lvl, speaking, nowMs) => {
      if (!speaking && lvl < 0.03) {
        charBtn.style.setProperty('--oc-b1', '0.28');
        charBtn.style.setProperty('--oc-b2', '0.42');
        charBtn.style.setProperty('--oc-b3', '0.56');
        charBtn.style.setProperty('--oc-b4', '0.42');
        charBtn.style.setProperty('--oc-b5', '0.28');
        return;
      }
      const base = speaking ? Math.max(0.24, lvl) : lvl * 0.85;
      const phase = nowMs * 0.014;
      const b = [0.65, 0.9, 1.0, 0.88, 0.62].map((w, i) => {
        const wave = 0.55 + 0.45 * Math.sin(phase + i * 1.15);
        return Math.max(0.22, Math.min(1.35, 0.22 + base * w * wave * 1.1)).toFixed(2);
      });
      charBtn.style.setProperty('--oc-b1', b[0]);
      charBtn.style.setProperty('--oc-b2', b[1]);
      charBtn.style.setProperty('--oc-b3', b[2]);
      charBtn.style.setProperty('--oc-b4', b[3]);
      charBtn.style.setProperty('--oc-b5', b[4]);
    };

    const stepLevel = (nowMs = performance.now()) => {
      levelRaf = 0;
      if (!box.isConnected || !visible()) return;
      const st = getStatus();
      const listening = st.state === 'listening';
      const speaking = st.state === 'speaking';
      if (!listening && !speaking) {
        shownLvl = 0;
        if (lastCssLvl !== 0) {
          lastCssLvl = 0;
          charBtn.style.setProperty('--oc-lvl', '0');
          setMouthBars(0, false, nowMs);
        }
        if (avatarMode === 'anime') {
          const keep = animeAvatar.step(nowMs, 0);
          if (keep) levelRaf = requestAnimationFrame(stepLevel);
        }
        return;
      }
      const rawServer = speaking ? Number(st.outputLevel || 0) : Number(st.micLevel || 0);
      const rawLocal = speaking
        ? (performance.now() - ctrl.lastLocalOutputAt < 250 ? ctrl.localOutputLevel : 0)
        : ctrl.localMicLevel;
      const raw = Math.max(rawServer, rawLocal);
      const shaped = Math.min(1, Math.pow(Math.max(0, raw), 0.62) * 1.35);
      shownLvl = shownLvl * 0.45 + shaped * 0.55;
      if (Math.abs(shownLvl - lastCssLvl) >= 0.015 || speaking || avatarMode === 'anime') {
        lastCssLvl = shownLvl;
        charBtn.style.setProperty('--oc-lvl', shownLvl.toFixed(3));
        if (avatarMode === 'classic') setMouthBars(shownLvl, speaking, nowMs);
      }
      if (avatarMode === 'anime') {
        animeAvatar.step(nowMs, shownLvl);
      }
      levelRaf = requestAnimationFrame(stepLevel);
    };

    const kickLevel = () => {
      if (!levelRaf && visible() && (avatarMode === 'anime' || getStatus().state === 'listening' || getStatus().state === 'speaking')) {
        levelRaf = requestAnimationFrame(stepLevel);
      }
    };

    const renderSessionsSelect = (st) => {
      const activeKey = st.session?.sessionKey || '';
      const opts = [
        ['', tp('Default (main)')],
        ...ctrl.sessions.map((s) => [
          s.key,
          `${s.status === 'busy' ? '● ' : s.status === 'waiting' ? '◆ ' : ''}${s.label}${s.meta ? ` · ${s.meta}` : ''}`,
        ]),
      ];
      if (ctrl.selectedSessionKey && !opts.some(([k]) => k === ctrl.selectedSessionKey)) {
        opts.push([ctrl.selectedSessionKey, ctrl.selectedSessionKey]);
      }
      if (activeKey && !opts.some(([k]) => k === activeKey)) {
        opts.push([activeKey, activeKey]);
      }
      const sig = JSON.stringify([opts, ctrl.selectedSessionKey]);
      if (sig === lastSessSig) return;
      lastSessSig = sig;
      sessSel.replaceChildren(...opts.map(([val, label]) => {
        const opt = document.createElement('option');
        opt.value = val;
        opt.textContent = label;
        return opt;
      }));
      sessSel.value = ctrl.selectedSessionKey;
    };

    const renderTurns = (st) => {
      if (!showTranscript) return;
      const turns = (Array.isArray(st.turns) ? st.turns : []).filter((x) => x && x.role !== 'tool');
      const sig = JSON.stringify([turns, PREVIEW]);
      if (sig === lastTurnsSig) return;
      lastTurnsSig = sig;

      const atEnd = !turnsEl.childElementCount || turnsEl.scrollHeight - turnsEl.scrollTop - turnsEl.clientHeight < 28;
      const prevTop = atEnd ? null : turnsEl.scrollTop;

      if (!turns.length) {
        const emptyText = PREVIEW
          ? tp('OpenClaw Voice live preview')
          : tp('Tap Start to talk or send a prompt below.');
        turnsEl.replaceChildren(h('div', 'oc-turns-empty', emptyText));
        return;
      }

      const nodes = turns.map((turn) => {
        const role = turn.role || 'assistant';
        const who = role === 'user' ? tp('You') : role === 'system' ? tp('System') : 'OpenClaw';
        const row = h('div', `oc-turn oc-turn-${role}${turn.streaming ? ' streaming' : ''}`,
          h('div', 'oc-turn-head',
            h('span', 'oc-turn-who', who),
            turn.streaming ? h('span', 'oc-turn-live', '●') : null),
          h('div', 'oc-turn-text', turn.text || ''));
        row.querySelector('.oc-turn-text').dir = 'auto';
        return row;
      });
      turnsEl.replaceChildren(...nodes);
      if (prevTop !== null) turnsEl.scrollTop = prevTop;
      else turnsEl.scrollTop = turnsEl.scrollHeight;
    };

    const render = () => {
      const st = getStatus();
      const state = PREVIEW ? 'idle' : (st.state || 'idle');
      const active = isActiveState(state);
      const muted = !!st.muted;

      box.dataset.state = state;
      box.classList.toggle('is-active', active);
      box.classList.toggle('is-muted', muted);
      box.classList.toggle('is-working', !!st.working);
      box.classList.toggle('is-ptt', !ctrl.handsFree);
      box.classList.toggle('ptt-held', ctrl.pttActive);

      statePill.textContent = st.working && state === 'thinking' ? tp('Working') : stateLabel(state);
      statePill.className = `oc-pill state-${state}`;

      const modeShown = st.session?.mode || ctrl.selectedMode || st.configuredMode || 'auto';
      const gwUp = st.connected || D.state?.openclaw?.connected;
      if (active && st.session) {
        const parts = [st.session.mode, st.session.provider || st.session.model].filter(Boolean);
        metaChip.textContent = parts.join(' · ');
      } else if (online === false) {
        metaChip.textContent = tp('PC offline');
      } else {
        metaChip.textContent = gwUp ? tp('Gateway ready') : tp('Gateway offline');
      }
      metaChip.classList.toggle('ok', !!gwUp);
      settingsMeta.textContent = metaChip.textContent;

      // Notices (Settings disabled / error / mic unavailable / browser autoplay suspended)
      let notice = '';
      let noticeKind = '';
      if (!PREVIEW && (st.enabled === false || (cfg.openclaw && (cfg.openclaw.enabled === false || cfg.openclaw.voiceEnabled === false)))) {
        notice = tp('Turn on OpenClaw & Voice Talk in Settings › OpenClaw.');
        noticeKind = 'warn';
      } else if (state === 'error' && st.lastError) {
        notice = st.lastError;
        noticeKind = 'err';
      } else if (ctrl.micError) {
        notice = ctrl.micError;
        noticeKind = 'warn';
      } else if (ctrl.playbackBlocked && active) {
        notice = tp('Tap anywhere to enable browser audio');
        noticeKind = 'warn';
      }
      noticeEl.textContent = notice;
      noticeEl.className = `oc-notice${noticeKind ? ' ' + noticeKind : ''}`;
      noticeEl.hidden = !notice;

      // AI Character state & accessibility
      syncAvatarVisibility();
      charBtn.classList.toggle('is-pulsing', state === 'connecting' || state === 'thinking');
      charMuteBadge.hidden = !muted;
      charBtn.setAttribute('aria-label', !ctrl.handsFree
        ? tp('Hold to talk')
        : active
          ? ((state === 'speaking' || state === 'thinking') ? tp('Interrupt AI speech') : tp('Toggle mute'))
          : tp('Start OpenClaw Voice'));

      // Caption under character (never displays raw tool turns)
      const visibleTurns = (Array.isArray(st.turns) ? st.turns : []).filter((x) => x && x.role !== 'tool');
      const lastTurn = visibleTurns.length ? visibleTurns[visibleTurns.length - 1] : null;
      const assistantText = lastTurn?.role === 'assistant' ? (lastTurn.text || '') : '';
      animeAvatar.setState({
        state,
        working: !!st.working,
        muted,
        level: shownLvl,
        assistantText,
      });

      if (state === 'connecting') charCaption.textContent = tp('Waking up…');
      else if (state === 'listening') charCaption.textContent = ctrl.pttActive
        ? tp('Release to send…')
        : ctrl.handsFree
          ? (lastTurn?.text || tp('Listening…'))
          : tp('Hold character to talk');
      else if (state === 'thinking') charCaption.textContent = st.working ? tp('Working…') : tp('Thinking…');
      else if (state === 'speaking') charCaption.textContent = lastTurn?.role === 'assistant' && lastTurn.text ? lastTurn.text : tp('Speaking…');
      else if (state === 'error') charCaption.textContent = st.lastError || tp('Tap to retry');
      else if (avatarMode === 'anime') charCaption.textContent = ctrl.handsFree ? tp('Sleeping · Tap to wake') : tp('Sleeping · Hold to talk');
      else charCaption.textContent = lastTurn?.text || (ctrl.handsFree ? tp('Tap to talk') : tp('Hold character to talk'));

      // Settings controls state
      if (modeSel.value !== (ctrl.modeTouched ? ctrl.selectedMode : modeShown)) {
        modeSel.value = MODE_CHOICES.some(([v]) => v === (ctrl.modeTouched ? ctrl.selectedMode : modeShown))
          ? (ctrl.modeTouched ? ctrl.selectedMode : modeShown)
          : 'auto';
      }
      renderSessionsSelect(st);

      const curTarget = st.playbackTarget || ctrl.selectedTarget || 'phone';
      for (const b of targetBtns) {
        const on = b.dataset.val === curTarget;
        b.classList.toggle('on', on);
        b.setAttribute('aria-pressed', String(on));
      }
      vadBtn.classList.toggle('on', ctrl.handsFree);
      vadBtn.setAttribute('aria-pressed', String(ctrl.handsFree));
      pttBtnMode.classList.toggle('on', !ctrl.handsFree);
      pttBtnMode.setAttribute('aria-pressed', String(!ctrl.handsFree));
      avatarAnimeBtn.classList.toggle('on', avatarMode === 'anime');
      avatarAnimeBtn.setAttribute('aria-pressed', String(avatarMode === 'anime'));
      avatarClassicBtn.classList.toggle('on', avatarMode === 'classic');
      avatarClassicBtn.setAttribute('aria-pressed', String(avatarMode === 'classic'));
      characterField.hidden = avatarMode !== 'anime';
      backgroundField.hidden = avatarMode !== 'anime';
      for (const b of characterSeg.btns) {
        b.classList.toggle('on', b.dataset.val === characterId);
        b.setAttribute('aria-pressed', String(b.dataset.val === characterId));
      }
      for (const b of backgroundSeg.btns) {
        b.classList.toggle('on', b.dataset.val === backgroundId);
        b.setAttribute('aria-pressed', String(b.dataset.val === backgroundId));
      }
      interruptBtn.disabled = !active;
      transcriptBtn.classList.toggle('on', showTranscript);
      transcriptBtn.setAttribute('aria-pressed', String(showTranscript));

      // Action buttons (Mute + Start/End only)
      muteBtn.classList.toggle('on', muted);
      muteBtn.setAttribute('aria-pressed', String(muted));
      muteBtn.replaceChildren(icon(muted ? 'mic-off' : 'mic'), h('span', 'oc-btn-lbl', muted ? tp('Muted') : tp('Mute')));

      primaryBtn.classList.toggle('active', active);
      primaryBtn.replaceChildren(icon(active ? 'x' : 'play'), h('span', 'oc-btn-lbl', active ? tp('End') : tp('Start')));

      // Prompt placeholder context
      const rtLive = active && st.session?.gatewaySession && st.session?.mode === 'realtime';
      promptInput.placeholder = rtLive ? tp('Steer active session…') : tp('Ask OpenClaw…');

      renderTurns(st);
      if (avatarMode === 'anime' || state === 'listening' || state === 'speaking') kickLevel();
      else setMouthBars(0, false, performance.now());
    };

    const sub = {
      onUpdate: render,
      kickLevel,
      onSleep: () => {
        animeAvatar.setState({
          state: 'idle',
          working: false,
          muted: !!getStatus().muted,
          level: 0,
          forceSleep: true,
        });
        kickLevel();
      },
      onWake: () => {
        animeAvatar.clearSleepHold();
      },
    };
    ctrl.subscribers.add(sub);
    ensureTransportActive();
    mergeSessionsList();

    const pollSessions = every(15_000, refreshSessionsHttp, 10_000);
    const pollStatusFallback = every(4_000, async () => {
      if (isNativeBridge()) syncNativeState();
      else if (!ctrl.wsOpen) await refreshStatusHttp();
    }, 5_000);

    render();

    return {
      update(kind) {
        if (kind === 'work') mergeSessionsList();
        if (kind === 'state') {
          if (!isNativeBridge() && online && !ctrl.wsOpen) ensureWs();
          render();
        }
        if (kind === 'tick' && visible()) {
          pollSessions();
          pollStatusFallback();
          kickLevel();
        }
      },
      destroy() {
        ctrl.subscribers.delete(sub);
        if (levelRaf) cancelAnimationFrame(levelRaf);
        levelRaf = 0;
        frameObserver?.disconnect();
        if (frameRaf) cancelAnimationFrame(frameRaf);
        animeAvatar.destroy();
        if (!ctrl.subscribers.size) scheduleTransportTeardown();
      },
    };
  },
};
