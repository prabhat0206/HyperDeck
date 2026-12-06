// Stands in for the HyperDeck agent in the website demo: the panel (the real one, copied from the app) asks
// /agent/api/* for live data, and this worker answers with made-up but moving numbers. Nothing leaves the browser.
self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', (e) => e.waitUntil(self.clients.claim()));

const T0 = Date.now();
const json = (body, status = 200) => new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json', 'Cache-Control': 'no-store' } });
// smooth, repeatable wobble between lo and hi
const wave = (lo, hi, periodSec, phase = 0) => lo + (hi - lo) * (0.5 + 0.5 * Math.sin(((Date.now() - T0) / 1000 / periodSec) * 2 * Math.PI + phase));

const TRACKS = [
  { title: 'Night Drive', artist: 'Demo Artist', album: 'Synthetic Skies', durMs: 214000 },
  { title: 'Glass Horizon', artist: 'Demo Artist', album: 'Synthetic Skies', durMs: 187000 },
  { title: 'Low Orbit', artist: 'The Placeholders', album: 'Sample Rate', durMs: 241000 },
];
let seq = 0;
let playing = true;
let volume = 42;

function media() {
  const total = TRACKS.reduce((n, t) => n + t.durMs, 0);
  let at = (Date.now() - T0) % total, i = 0;
  while (at > TRACKS[i].durMs) { at -= TRACKS[i].durMs; i++; }
  return { ...TRACKS[i], app: 'Music', playing, posMs: Math.round(at), at: Date.now(), canSeek: true, canControl: true };
}

function state() {
  const cpu = wave(8, 46, 23), gpu = wave(12, 64, 31, 1);
  return {
    audio: { canControl: true, muted: false, volume },
    cfgVersion: 'demo', cycles: null, evSeq: 0, events: [], host: 'demo', os: 'macos',
    // the Mac's look, for pages that follow it (Settings › Display: Follow Mac)
    macLook: { appearance: self.__macAppearance || 'dark', accentHex: self.__macAccent || '#0a84ff', accentInk: '#ffffff', reduceTransparency: false, wallpaperRev: null, wallpaperProblem: null },
    media: media(), obs: null, phoneMic: null, privacy: null, rules: [], rulesPaused: null, toggles: { mute: false }, update: null,
    ping: { avgMs: 18.4, host: '1.1.1.1', lossPct: 0, ms: Math.round(wave(12, 26, 9)) },
    pc: {
      cpu: +cpu.toFixed(1), cpuName: 'Apple M4', cpuTemp: +wave(41, 58, 37).toFixed(1), cpuPower: null,
      disks: [{ name: '/', totalGb: 494, usedGb: 312 }],
      gpu: { name: 'Apple M4', vendor: 'apple', integrated: true, source: 'ioreg', util: +gpu.toFixed(1), temp: +wave(40, 55, 41).toFixed(1), vramTotal: 16, vramUsed: +wave(3.8, 6.2, 47).toFixed(1), clock: null, fan: null, power: null, powerLimit: null },
      gpus: [],
      netDownBps: Math.round(wave(20e3, 2.4e6, 13)), netUpBps: Math.round(wave(4e3, 380e3, 17, 2)),
      ramTotalGb: 16, ramUsedGb: +wave(9.2, 11.8, 61).toFixed(1),
      runId: 'demo', seq: ++seq, uptimeSec: Math.round(86400 + (Date.now() - T0) / 1000),
    },
    pushVersion: 1, ts: Date.now(),
  };
}

function work() {
  const now = Date.now(), base = { pid: 1, recent: null, heartbeat: null, outcome: null, waitingFor: null, title: null };
  return {
    sessions: [
      { ...base, id: 'demo-1', name: 'Claude Code', tool: 'claude', project: 'hyperdeck', status: 'busy', lastTool: 'Edit', model: 'claude-opus-5-5', since: now - 95e3, startedAt: now - 1.8e6, totalTokens: 184000 },
      { ...base, id: 'demo-2', name: 'Codex', tool: 'codex', project: 'website', status: 'waiting', waitingFor: 'Approve: npm run build', since: now - 40e3, startedAt: now - 9e5 },
      { ...base, id: 'demo-3', name: 'Cursor', tool: 'cursor', project: 'api-server', status: 'idle', since: now - 6e5, startedAt: now - 3.6e6 },
    ],
    github: {
      user: 'demo', notifications: 3, updatedAt: now, error: null,
      myPrs: [{ repo: 'demo/hyperdeck', number: 42, title: 'Add the live demo', author: 'demo', ci: 'success', draft: false, review: 'approved', updated: now - 3.6e6 }],
      reviewRequests: [{ repo: 'demo/widgets', number: 7, title: 'New weather widget', author: 'friend', ci: 'pending', draft: false, review: null, updated: now - 7.2e6 }],
    },
    workbuddy: { approvals: false, installed: false, sessions: false },
  };
}

function quotas() {
  const reset = (h) => Date.now() + h * 3.6e6;
  return {
    overview: null,
    providers: [
      { id: 'claude', name: 'Claude', plan: 'Max', source: 'demo', error: null, extra: null, codex: null, updatedAt: Date.now(),
        limits: [{ label: '5-hour', percent: Math.round(wave(28, 46, 120)), resetsAt: reset(2.4) }, { label: 'Weekly', percent: 61, resetsAt: reset(80) }] },
      { id: 'codex', name: 'Codex', plan: 'Plus', source: 'demo', error: null, extra: null, codex: null, updatedAt: Date.now(),
        limits: [{ label: '5-hour', percent: 18, resetsAt: reset(3.1) }, { label: 'Weekly', percent: 34, resetsAt: reset(120) }] },
    ],
  };
}

function procs() {
  const g = (name, cpu, memMb, count = 1) => ({ name, title: name, cpu: +cpu.toFixed(1), memMb: Math.round(memMb), count });
  const groups = [
    g('Safari', wave(3, 14, 19), 1450, 9), g('Xcode', wave(1, 22, 27, 1), 2210, 4), g('Music', wave(1, 4, 11), 310, 2),
    g('Claude', wave(2, 9, 15, 2), 640, 5), g('WindowServer', wave(4, 11, 7), 420), g('HyperDeck', wave(0.2, 0.9, 5), 25),
    g('Terminal', wave(0.5, 3, 13), 180, 3), g('Finder', wave(0.1, 1, 9), 160),
  ];
  return { groups, groupCount: groups.length, total: groups.reduce((n, x) => n + x.count, 0) };
}

self.addEventListener('fetch', (e) => {
  const url = new URL(e.request.url);
  const i = url.pathname.indexOf('/agent/api/');
  if (url.origin !== self.location.origin || i < 0) return;
  const path = url.pathname.slice(i + '/agent/api'.length);
  const method = e.request.method;
  if (path === '/look' && method === 'POST') {
    // test hook: sets the pretend Mac's look
    return e.respondWith(e.request.json().then((b) => { self.__macAppearance = b.appearance; self.__macAccent = b.accentHex; return json({ ok: true }); }));
  }
  if (path === '/state') return e.respondWith(json(state()));
  if (path === '/work') return e.respondWith(json(work()));
  if (path === '/quotas') return e.respondWith(json(quotas()));
  if (path === '/procs') return e.respondWith(json(procs()));
  if (path.startsWith('/media/') && method === 'POST') {
    if (path.includes('toggle') || path.includes('play') || path.includes('pause')) playing = !playing;
    return e.respondWith(json({ ok: true }));
  }
  if (path.startsWith('/volume') && method === 'POST') {
    const v = Number(url.searchParams.get('value') ?? url.searchParams.get('v'));
    if (Number.isFinite(v)) volume = Math.max(0, Math.min(100, v));
    return e.respondWith(json({ ok: true }));
  }
  // everything else (shortcuts, Discord, photos…) needs a real computer: the widget shows its empty state
  e.respondWith(json({ error: 'Not available in the web demo' }, 404));
});
