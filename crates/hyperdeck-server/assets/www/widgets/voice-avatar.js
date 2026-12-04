// Painted anime avatar for OpenClaw Voice, built from two independent, swappable layers:
//
//  * a character: a cut-out painted portrait (transparent background) plus small feathered patches
//    cut from pixel-aligned variants of it (half-blink, closed eyes, smiling eyes, "ah"/"oh"/smile
//    mouths). Animation crossfades those patches from the voice state, the live audio level and the
//    vowels of the reply text, with gentle breathing, head tilt and nods on the whole figure.
//  * a background: an image or CSS fill covering the whole card, with slight parallax.
//
// A canvas overlay draws petals, sparkles and sleep "Z"s. Assets live in ../avatar/characters/<id>/
// and ../avatar/backgrounds/<id>/ (scripts/build-voice-avatar.py builds them). Add a character or a
// background by adding an entry below plus its folder. No external dependencies.

import { API, PANEL_HEADERS } from '../main.js';

const AVATAR_BASE = new URL('../avatar/', import.meta.url).href;

// Character geometry is in the portrait's own pixels.
export const CHARACTERS = {
  lavender: {
    label: 'Lavender',
    dir: 'characters/lavender/',
    image: 'character.webp',
    width: 1116,
    height: 2000,
    // Head and shoulders: what a normal card frames.
    focus: { x: 170, y: 120, w: 776, h: 1260 },
    // Face only: short cards frame this so she does not shrink to a thumbnail.
    face: { x: 270, y: 420, w: 576, h: 700 },
    // Rotation pivot for head tilt and nods: the base of the neck.
    pivot: { x: 558, y: 1240 },
    zzz: { x: 860, y: 560 },
    center: { x: 558, y: 760 },
    patches: {
      eyesHalf: { src: 'eyes-half.webp', x: 280, y: 545, w: 590, h: 270 },
      eyesClosed: { src: 'eyes-closed.webp', x: 280, y: 545, w: 590, h: 270 },
      eyesSmile: { src: 'eyes-smile.webp', x: 280, y: 545, w: 590, h: 270 },
      mouthSmile: { src: 'mouth-smile.webp', x: 405, y: 845, w: 335, h: 200 },
      mouthA: { src: 'mouth-a.webp', x: 405, y: 845, w: 335, h: 200 },
      mouthO: { src: 'mouth-o.webp', x: 405, y: 845, w: 335, h: 200 },
    },
  },
  // Rigged 3D VRM model (voice-avatar-3d.js). Placeholder until a custom VRoid character replaces it:
  // VRM1_Constraint_Twist_Sample (c) 2022 pixiv Inc., VRM Public License 1.0, redistribution allowed.
  sample3d: {
    label: '3D Sample',
    type: 'vrm',
    dir: 'characters/sample3d/',
    model: 'model.vrm',
  },
};

// Backgrounds cover the card independently of the character: an image (`src`) or a CSS fill (`css`).
export const BACKGROUNDS = {
  sakura: { label: 'Sakura', src: 'backgrounds/sakura/background.webp', position: '50% 30%', tint: '#f1c6e4' },
  twilight: { label: 'Twilight', src: 'backgrounds/twilight/background.webp', position: '50% 40%', tint: '#5b4486' },
  plain: { label: 'Plain', css: 'radial-gradient(120% 90% at 50% 18%, #4a3a6a 0%, #261c3c 55%, #120d1e 100%)', tint: '#3a2c56' },
};

export const DEFAULT_CHARACTER = 'lavender';

// Characters and backgrounds imported in Mac Settings > Voice avatar: their files stay on the Mac
// and are fetched through the agent API by content id (so a URL never changes meaning).
const importedIds = new Set();
export function registerImportedAvatars(va = {}) {
  const keep = new Set();
  for (const c of Array.isArray(va.characters) ? va.characters : []) {
    if (!c || !/^v[0-9a-f]{12}$/.test(c.id)) continue;
    keep.add(c.id);
    CHARACTERS[c.id] = {
      label: String(c.label || 'Imported avatar'),
      type: 'vrm',
      url: `${API}/avatar/character?id=${c.id}`,
      tuning: { zoom: Number(c.zoom) || 1, height: Number(c.height) || 0, brightness: Number(c.brightness) || 1 },
    };
  }
  for (const b of Array.isArray(va.backgrounds) ? va.backgrounds : []) {
    if (!b || !/^b[0-9a-f]{12}$/.test(b.id)) continue;
    keep.add(b.id);
    BACKGROUNDS[b.id] = { label: String(b.label || 'Imported background'), url: `${API}/avatar/background?id=${b.id}`, position: '50% 40%', tint: '#2a2040' };
  }
  for (const id of importedIds) {
    if (!keep.has(id)) {
      delete CHARACTERS[id];
      delete BACKGROUNDS[id];
    }
  }
  importedIds.clear();
  for (const id of keep) importedIds.add(id);
}
export const DEFAULT_BACKGROUND = 'sakura';

function clamp(v, lo, hi) {
  return v < lo ? lo : v > hi ? hi : v;
}

function lerp(a, b, t) {
  return a + (b - a) * t;
}

function easeOutCubic(t) {
  const u = 1 - clamp(t, 0, 1);
  return 1 - u * u * u;
}

function easeInOutQuad(t) {
  const x = clamp(t, 0, 1);
  return x < 0.5 ? 2 * x * x : 1 - Math.pow(-2 * x + 2, 2) / 2;
}

// Mouth shape per character of streamed reply text: `open` scales the audio-driven opening,
// `round` picks the "oh" patch over the "ah" patch.
function extractVisemes(text) {
  const out = [];
  const s = String(text || '').toLowerCase();
  for (let i = 0; i < s.length; i++) {
    const ch = s[i];
    if ('aáàä'.includes(ch)) out.push({ open: 1.0, round: 0 });
    else if ('eéè'.includes(ch)) out.push({ open: 0.72, round: 0.1 });
    else if ('iíy'.includes(ch)) out.push({ open: 0.5, round: 0 });
    else if ('oóö'.includes(ch)) out.push({ open: 0.92, round: 1 });
    else if ('uúü'.includes(ch)) out.push({ open: 0.7, round: 0.9 });
    else if ('mbp'.includes(ch)) out.push({ open: 0.08, round: 0.2 });
    else if (' ,.!?'.includes(ch)) out.push({ open: 0.25, round: 0.3 });
  }
  return out;
}

export function createAnimeAvatar(opts = {}) {
  const root = document.createElement('div');
  root.className = 'oc-anime-stage';

  // Background layer: covers the card; drifts slightly against the character for depth.
  const backdrop = document.createElement('div');
  backdrop.className = 'oc-pp-backdrop';
  let bgId = '';
  function setBackground(id) {
    const next = BACKGROUNDS[id] ? id : DEFAULT_BACKGROUND;
    if (next === bgId) return;
    bgId = next;
    const bg = BACKGROUNDS[next];
    backdrop.style.backgroundImage = bg.url ? `url("${bg.url}")` : bg.src ? `url("${AVATAR_BASE}${bg.src}")` : bg.css;
    backdrop.style.backgroundPosition = bg.position || '50% 50%';
    root.style.setProperty('--oc-bg-tint', bg.tint || '#2a2040');
    root.dataset.background = next;
  }

  // Character layer. rig: placed and scaled into the card by layout(); pose: breathing, tilt, nods.
  const rig = document.createElement('div');
  rig.className = 'oc-pp-rig';
  const pose = document.createElement('div');
  pose.className = 'oc-pp-pose';
  rig.append(pose);

  const mkImg = (src, cls) => {
    const img = document.createElement('img');
    img.className = cls;
    img.alt = '';
    img.decoding = 'async';
    img.draggable = false;
    img.src = src;
    return img;
  };
  let ART = CHARACTERS[DEFAULT_CHARACTER];
  let charId = '';
  let vrmChar = null; // 3D character controller when ART.type === 'vrm'
  let charToken = 0;
  // GPU context losses (phones under memory pressure): rebuild a few times, then fall back to 2D.
  let contextLosses = [];
  let patchEls = {};
  let patchOpacity = {};
  const setPatch = (key, value) => {
    const el = patchEls[key];
    if (!el) return;
    const v = Math.round(clamp(value, 0, 1) * 100) / 100;
    if (patchOpacity[key] === v) return;
    patchOpacity[key] = v;
    el.style.opacity = String(v);
  };
  function setCharacter(id) {
    const next = CHARACTERS[id] ? id : DEFAULT_CHARACTER;
    if (next === charId) return;
    charId = next;
    ART = CHARACTERS[next];
    const token = ++charToken;
    vrmChar?.destroy(); // hides, frees and removes its own canvas safely
    vrmChar = null;
    root.dataset.character = next;
    root.classList.toggle('is-3d', ART.type === 'vrm');
    const dir = AVATAR_BASE + ART.dir;
    if (ART.type === 'vrm') {
      pose.replaceChildren();
      patchEls = {};
      patchOpacity = {};
      root.classList.add('is-loading');
      import('./voice-avatar-3d.js')
        .then(({ createVrmCharacter }) => createVrmCharacter({
          modelUrl: ART.url || dir + ART.model,
          // Imported models come from the Mac through the phone's native proxy, which only forwards
          // panel requests; large files need more than the default proxy timeout.
          headers: ART.url ? { ...PANEL_HEADERS, 'X-PhoneBox-Timeout': '35000' } : null,
          tuning: ART.tuning,
          onReady: () => { if (token === charToken) root.classList.remove('is-loading'); },
          onError: (e) => { console.warn('vrm load failed', e); if (token === charToken) root.classList.remove('is-loading'); },
          onContextLost: () => {
            if (token !== charToken) return;
            const now = performance.now();
            contextLosses = contextLosses.filter((t) => now - t < 60000);
            contextLosses.push(now);
            const id = charId;
            charId = '';
            // Repeated losses mean this GPU cannot hold the model: show the painted character instead.
            setTimeout(() => setCharacter(contextLosses.length > 3 ? DEFAULT_CHARACTER : id), 700);
          },
        }))
        .then((ctl) => {
          if (token !== charToken) { ctl.destroy(); return; }
          vrmChar = ctl;
          root.insertBefore(ctl.el, rig);
          if (lastLayout) layout(...lastLayout);
        })
        .catch((e) => { console.warn('vrm renderer unavailable', e); root.classList.remove('is-loading'); });
      return;
    }
    rig.style.width = `${ART.width}px`;
    rig.style.height = `${ART.height}px`;
    pose.style.transformOrigin = `${ART.pivot.x}px ${ART.pivot.y}px`;
    patchEls = {};
    patchOpacity = {};
    const nodes = [mkImg(dir + ART.image, 'oc-pp-base')];
    // Eyes first, mouths above; within each group the stronger state sits on top.
    for (const [key, p] of Object.entries(ART.patches)) {
      const img = mkImg(dir + p.src, 'oc-pp-patch');
      img.style.left = `${p.x}px`;
      img.style.top = `${p.y}px`;
      img.style.width = `${p.w}px`;
      img.style.height = `${p.h}px`;
      img.style.opacity = '0';
      patchEls[key] = img;
      patchOpacity[key] = 0;
      nodes.push(img);
    }
    pose.replaceChildren(...nodes);
    if (lastLayout) layout(...lastLayout);
  }

  const halo = document.createElement('span');
  halo.className = 'oc-anime-halo';
  const canvas = document.createElement('canvas');
  canvas.className = 'oc-anime-fx';
  canvas.setAttribute('aria-hidden', 'true');
  const scrim = document.createElement('span');
  scrim.className = 'oc-anime-scrim';
  root.append(backdrop, rig, halo, canvas, scrim);

  // Card framing: scale/offset so the focus box lands centred in the free region the controls leave.
  let view = { s: 0.2, left: 0, top: 0, W: 1, H: 1 };
  let lastLayout = null;
  const toFrac = (ax, ay) => (ART.type === 'vrm' ? vrmAnchor(ax, ay) : {
    x: clamp((view.left + ax * view.s) / Math.max(1, view.W), 0, 1),
    y: clamp((view.top + ay * view.s) / Math.max(1, view.H), 0, 1),
  });
  // 3D characters: place particles relative to the framed region (head sits in its upper half).
  const vrmAnchor = (ax) => {
    const [W, H, T] = lastLayout || [1, 1, null];
    const t = T && T.w > 40 && T.h > 40 ? T : { x: 0, y: 0, w: W, h: H };
    const zzz = ax === 'zzz';
    const panel = ax === 'panel';
    return {
      x: clamp((t.x + t.w * (zzz ? 0.66 : 0.5)) / W, 0, 1),
      y: clamp((t.y + t.h * (zzz ? 0.22 : panel ? 0.86 : 0.4)) / H, 0, 1),
    };
  };

  function layout(W, H, T, opts = {}) {
    if (!(W > 0 && H > 0)) return;
    lastLayout = [W, H, T, opts];
    if (ART.type === 'vrm') {
      vrmChar?.layout(W, H, T, opts);
      return;
    }
    const t = T && T.w > 40 && T.h > 40 ? T : { x: 0, y: 0, w: W, h: H };
    const F = opts.face ? ART.face : ART.focus;
    // Fill the region's height first; allow mild side cropping before shrinking for narrow regions.
    const s = Math.max(0.05, Math.min(t.h / F.h, (t.w * 1.25) / F.w));
    const left = t.x + t.w / 2 - (F.x + F.w / 2) * s;
    const top = t.y + t.h / 2 - (F.y + F.h / 2) * s;
    view = { s, left, top, W, H };
    rig.style.transform = `translate(${left.toFixed(1)}px, ${top.toFixed(1)}px) scale(${s.toFixed(4)})`;
  }

  // Lifecycle & animation state
  let voiceState = 'idle';
  let working = false;
  let muted = false;
  let level = 0;
  let phase = 'sleeping'; // 'sleeping' | 'waking' | 'going-to-sleep' | 'active'
  let transitionStartMs = 0;
  const wakeDurationMs = 760;
  const sleepDurationMs = 820;

  let curOpen = 0; // eyes: 0 closed .. 1 open
  let curJoy = 0; // smiling eyes + smiling mouth when not talking
  let curMouth = 0; // mouth opening 0..1
  let curRound = 0; // 0 = "ah", 1 = "oh"
  let curTilt = 1.2; // degrees
  let curNod = 10; // art px, positive = head lowered
  let reactBoost = 0;
  let curSleep = 1; // 0 awake .. 1 asleep, smoothed (3D characters)
  // Set on a local Stop so late renders that still carry the old active state can't wake the avatar
  // before the server confirms idle. Cleared on a real idle status, on Start, or after a safety timeout.
  let sleepHoldUntilMs = 0;

  // Blinking
  let nextBlinkAtMs = performance.now() + 2600;
  let blinkStartMs = 0;
  const BLINK_MS = 190;

  // Text-driven viseme queue
  let lastSeenText = '';
  let visemeQueue = [];
  let visemeTimer = 0;

  // Particle system (sakura petals, sparkles, sleep Zzz)
  const particles = [];
  let lastParticleSpawnMs = 0;
  let lastZzzSpawnMs = 0;
  let canvasW = 0;
  let canvasH = 0;
  let lastTickMs = performance.now();
  let lastSleepDrawMs = 0;

  function spawnParticle(kind, burst = false) {
    if (particles.length > 26) return;
    if (kind === 'zzz') {
      const a = ART.type === 'vrm' ? toFrac('zzz') : toFrac(ART.zzz.x, ART.zzz.y);
      particles.push({
        kind: 'zzz',
        x: a.x + Math.random() * 0.03,
        y: a.y + Math.random() * 0.03,
        vx: 0.025 + Math.random() * 0.02,
        vy: -0.09 - Math.random() * 0.04,
        age: 0,
        life: 2.3 + Math.random() * 0.6,
        size: 11 + Math.random() * 5,
        rot: (Math.random() - 0.5) * 0.25,
        vrot: (Math.random() - 0.5) * 0.12,
      });
    } else if (kind === 'petal') {
      const c = ART.type === 'vrm' ? toFrac('center') : toFrac(ART.center.x, ART.center.y);
      particles.push({
        kind: 'petal',
        x: burst ? c.x + (Math.random() - 0.5) * 0.25 : Math.random(),
        y: burst ? c.y + (Math.random() - 0.5) * 0.25 : -0.08,
        vx: burst ? (Math.random() - 0.5) * 0.18 : (Math.random() - 0.3) * 0.06,
        vy: burst ? -0.04 - Math.random() * 0.08 : 0.08 + Math.random() * 0.08,
        age: 0,
        life: burst ? 1.5 + Math.random() * 0.7 : 3.2 + Math.random() * 1.4,
        size: 5.5 + Math.random() * 4.5,
        rot: Math.random() * Math.PI * 2,
        vrot: (Math.random() - 0.5) * 2.2,
      });
    } else {
      particles.push({
        kind: 'sparkle',
        x: 0.14 + Math.random() * 0.72,
        y: 0.14 + Math.random() * 0.68,
        vx: (Math.random() - 0.5) * 0.02,
        vy: -0.025 - Math.random() * 0.03,
        age: 0,
        life: 1.3 + Math.random() * 0.9,
        size: 3 + Math.random() * 3.5,
        rot: 0,
        vrot: 0,
      });
    }
  }

  function renderParticles(dtSec, nowMs) {
    const w = canvas.clientWidth;
    const h = canvas.clientHeight;
    if (!w || !h) return;
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    const pw = Math.round(w * dpr);
    const ph = Math.round(h * dpr);
    if (canvasW !== pw || canvasH !== ph) {
      canvasW = pw;
      canvasH = ph;
      canvas.width = pw;
      canvas.height = ph;
    }
    const ctx = canvas.getContext('2d');
    if (!ctx) return;

    if (phase === 'sleeping') {
      if (nowMs - lastZzzSpawnMs > 1250) {
        lastZzzSpawnMs = nowMs;
        spawnParticle('zzz');
      }
      if (nowMs - lastParticleSpawnMs > 1900) {
        lastParticleSpawnMs = nowMs;
        spawnParticle('petal');
      }
    } else if (phase !== 'going-to-sleep') {
      const rate = voiceState === 'speaking' ? 520 : voiceState === 'thinking' ? 680 : 1050;
      if (nowMs - lastParticleSpawnMs > rate) {
        lastParticleSpawnMs = nowMs;
        spawnParticle(Math.random() < 0.56 ? 'petal' : 'sparkle');
      }
    }

    ctx.clearRect(0, 0, pw, ph);
    ctx.save();
    ctx.scale(dpr, dpr);
    for (let i = particles.length - 1; i >= 0; i--) {
      const p = particles[i];
      p.age += dtSec;
      if (p.age >= p.life) {
        particles.splice(i, 1);
        continue;
      }
      const prog = p.age / p.life;
      p.x += p.vx * dtSec;
      p.y += p.vy * dtSec;
      p.rot += p.vrot * dtSec;
      if (p.kind === 'petal') p.x += Math.sin(p.age * 2.4 + i) * 0.014 * dtSec;
      const fade = prog < 0.18 ? prog / 0.18 : prog > 0.72 ? (1 - prog) / 0.28 : 1;

      ctx.save();
      ctx.translate(p.x * w, p.y * h);
      ctx.rotate(p.rot);
      ctx.globalAlpha = clamp(fade, 0, 1);
      if (p.kind === 'zzz') {
        ctx.font = `700 ${Math.round(p.size)}px system-ui, sans-serif`;
        ctx.fillStyle = '#efe6ff';
        ctx.shadowColor = 'rgba(196, 178, 255, 0.8)';
        ctx.shadowBlur = 6;
        ctx.fillText('Z', 0, 0);
      } else if (p.kind === 'petal') {
        ctx.fillStyle = 'rgba(255, 214, 230, 0.9)';
        ctx.shadowColor = 'rgba(255, 190, 220, 0.5)';
        ctx.shadowBlur = 5;
        ctx.beginPath();
        ctx.moveTo(0, -p.size * 0.65);
        ctx.quadraticCurveTo(p.size * 0.75, -p.size * 0.1, 0, p.size * 0.65);
        ctx.quadraticCurveTo(-p.size * 0.65, -p.size * 0.1, 0, -p.size * 0.65);
        ctx.fill();
      } else {
        const s = p.size * (0.65 + 0.35 * Math.sin(p.age * 6));
        ctx.fillStyle = voiceState === 'thinking' ? 'rgba(226, 210, 255, 0.95)' : 'rgba(255, 246, 222, 0.92)';
        ctx.beginPath();
        ctx.moveTo(0, -s);
        ctx.lineTo(s * 0.28, -s * 0.28);
        ctx.lineTo(s, 0);
        ctx.lineTo(s * 0.28, s * 0.28);
        ctx.lineTo(0, s);
        ctx.lineTo(-s * 0.28, s * 0.28);
        ctx.lineTo(-s, 0);
        ctx.lineTo(-s * 0.28, -s * 0.28);
        ctx.closePath();
        ctx.fill();
      }
      ctx.restore();
    }
    drawActivityFx(ctx, w, h, dtSec, nowMs / 1000);
    ctx.restore();
  }

  // "She is on it" cues, shared by painted and 3D characters: a thought bubble while thinking, a
  // holographic panel with scrolling lines while the agent works (tool calls). Weights fade in/out.
  let fxThink = 0;
  let fxWork = 0;
  function fxAnchor(kind) {
    if (ART.type === 'vrm') return toFrac(kind === 'panel' ? 'panel' : 'zzz');
    return kind === 'panel' ? toFrac(ART.center.x, ART.center.y + 640) : toFrac(ART.zzz.x + 40, ART.zzz.y - 260);
  }
  function roundRect(ctx, x, y, w, h, r) {
    ctx.beginPath();
    ctx.moveTo(x + r, y);
    ctx.arcTo(x + w, y, x + w, y + h, r);
    ctx.arcTo(x + w, y + h, x, y + h, r);
    ctx.arcTo(x, y + h, x, y, r);
    ctx.arcTo(x, y, x + w, y, r);
    ctx.closePath();
  }
  function drawActivityFx(ctx, w, h, dtSec, t) {
    const awake = phase === 'active';
    const k = clamp(dtSec * 4, 0.04, 0.4);
    fxThink += ((awake && voiceState === 'thinking' && !working ? 1 : 0) - fxThink) * k;
    fxWork += ((awake && working ? 1 : 0) - fxWork) * k;
    const unit = Math.min(w, h);

    if (fxThink > 0.02) {
      const a = fxAnchor('bubble');
      const bx = a.x * w;
      const by = a.y * h;
      const r = unit * 0.075;
      ctx.save();
      ctx.globalAlpha = fxThink;
      // trailing bubbles back toward her head, then the cloud with three pulsing dots
      ctx.fillStyle = 'rgba(245, 240, 255, 0.85)';
      ctx.beginPath(); ctx.arc(bx - r * 1.3, by + r * 1.45, r * 0.16, 0, Math.PI * 2); ctx.fill();
      ctx.beginPath(); ctx.arc(bx - r * 0.75, by + r * 0.95, r * 0.26, 0, Math.PI * 2); ctx.fill();
      ctx.shadowColor = 'rgba(200, 180, 255, 0.7)';
      ctx.shadowBlur = 8;
      roundRect(ctx, bx - r * 0.2, by - r * 0.55, r * 2.3, r * 1.1, r * 0.55);
      ctx.fill();
      ctx.shadowBlur = 0;
      for (let i = 0; i < 3; i++) {
        const pulse = 0.5 + 0.5 * Math.sin(t * 5 - i * 0.9);
        ctx.fillStyle = `rgba(120, 92, 190, ${0.35 + pulse * 0.6})`;
        ctx.beginPath();
        ctx.arc(bx + r * (0.35 + i * 0.6), by - pulse * r * 0.12, r * (0.13 + pulse * 0.05), 0, Math.PI * 2);
        ctx.fill();
      }
      ctx.restore();
    }

    if (fxWork > 0.02) {
      const a = fxAnchor('panel');
      const pw = Math.min(w * 0.46, unit * 0.95);
      const ph = pw * 0.36;
      const px = a.x * w - pw / 2;
      const py = a.y * h - ph / 2;
      ctx.save();
      ctx.globalAlpha = fxWork * (0.85 + 0.15 * Math.sin(t * 3));
      ctx.translate(px + pw / 2, py + ph / 2);
      ctx.transform(1, 0, -0.18, 0.82, 0, 0); // tilted toward her, like a floating keyboard screen
      ctx.translate(-pw / 2, -ph / 2);
      const g = ctx.createLinearGradient(0, 0, 0, ph);
      g.addColorStop(0, 'rgba(120, 220, 255, 0.28)');
      g.addColorStop(1, 'rgba(170, 130, 255, 0.18)');
      ctx.fillStyle = g;
      ctx.strokeStyle = 'rgba(160, 235, 255, 0.85)';
      ctx.lineWidth = 1.4;
      ctx.shadowColor = 'rgba(110, 210, 255, 0.8)';
      ctx.shadowBlur = 12;
      roundRect(ctx, 0, 0, pw, ph, ph * 0.12);
      ctx.fill();
      ctx.stroke();
      ctx.shadowBlur = 0;
      // scrolling "code" lines, clipped to the panel
      ctx.save();
      roundRect(ctx, 0, 0, pw, ph, ph * 0.12);
      ctx.clip();
      const lineH = ph / 5;
      const scroll = (t * lineH * 1.6) % lineH;
      for (let i = -1; i < 7; i++) {
        const row = Math.floor(t * 1.6) + i;
        const len = 0.25 + 0.6 * Math.abs(Math.sin(row * 12.9898) * 0.5 + 0.5) * 0.9;
        const indent = (row % 3) * 0.06;
        const y = ph * 0.18 + i * lineH - scroll;
        ctx.fillStyle = row % 4 === 0 ? 'rgba(255, 210, 240, 0.85)' : 'rgba(200, 245, 255, 0.75)';
        roundRect(ctx, pw * (0.08 + indent), y, pw * len * 0.78, lineH * 0.32, lineH * 0.16);
        ctx.fill();
      }
      ctx.restore();
      // blinking cursor
      if (Math.sin(t * 8) > 0) {
        ctx.fillStyle = 'rgba(230, 250, 255, 0.95)';
        ctx.fillRect(pw * 0.86, ph * 0.72, pw * 0.035, ph * 0.12);
      }
      ctx.restore();
      // sparks rising off the panel
      if (Math.random() < dtSec * 6) spawnParticle('sparkle');
    }
  }

  const isActive = (s) => s === 'connecting' || s === 'listening' || s === 'thinking' || s === 'speaking';

  function setState(next) {
    const prevActive = isActive(voiceState);
    const nowMs = performance.now();
    if (next.forceSleep) {
      sleepHoldUntilMs = nowMs + 5000;
    } else if ((next.state || 'idle') === 'idle' || nowMs >= sleepHoldUntilMs) {
      sleepHoldUntilMs = 0;
    }
    voiceState = sleepHoldUntilMs ? 'idle' : (next.state || 'idle');
    const nextActive = isActive(voiceState);
    working = !!next.working;
    muted = !!next.muted;
    level = clamp(Number(next.level || 0), 0, 1);

    if (next.forceSleep && phase !== 'sleeping' && phase !== 'going-to-sleep') {
      phase = 'going-to-sleep';
      transitionStartMs = nowMs;
      visemeQueue = [];
    } else if (!prevActive && nextActive) {
      if (phase === 'sleeping' || phase === 'going-to-sleep') {
        phase = 'waking';
        transitionStartMs = nowMs;
        for (let i = 0; i < 6; i++) spawnParticle('petal', true);
        for (let i = 0; i < 4; i++) spawnParticle('sparkle', true);
      } else {
        phase = 'active';
      }
    } else if (voiceState === 'idle' && (phase === 'active' || phase === 'waking')) {
      phase = 'going-to-sleep';
      transitionStartMs = nowMs;
      visemeQueue = [];
    } else if (nextActive && phase === 'sleeping') {
      phase = 'waking';
      transitionStartMs = nowMs;
    }

    const txt = String(next.assistantText || '');
    if (txt !== lastSeenText) {
      if (txt.startsWith(lastSeenText)) visemeQueue.push(...extractVisemes(txt.slice(lastSeenText.length)));
      else visemeQueue = extractVisemes(txt.slice(-32));
      if (visemeQueue.length > 48) visemeQueue = visemeQueue.slice(-48);
      lastSeenText = txt;
    }
    if (voiceState !== 'speaking') visemeQueue = [];

    root.dataset.phase = phase;
    root.classList.toggle('is-sleeping', phase === 'sleeping' || phase === 'going-to-sleep');
  }

  function triggerReact() {
    reactBoost = 1;
  }

  function step(nowMs, liveLevel = level) {
    level = clamp(Number(liveLevel || 0), 0, 1);
    // Throttle steady sleeping draws to ~16 fps to save battery. Checked before the clock advances
    // so the next drawn frame integrates the full elapsed time.
    if (phase === 'sleeping' && nowMs - lastSleepDrawMs < 60 && reactBoost <= 0.01) return true;
    lastSleepDrawMs = nowMs;
    const dtMs = clamp(nowMs - lastTickMs, 8, 120);
    lastTickMs = nowMs;
    const dtSec = dtMs / 1000;
    const tSec = nowMs / 1000;

    if (phase === 'waking' && nowMs - transitionStartMs >= wakeDurationMs) {
      phase = 'active';
      root.dataset.phase = phase;
      root.classList.remove('is-sleeping');
    } else if (phase === 'going-to-sleep' && nowMs - transitionStartMs >= sleepDurationMs) {
      phase = 'sleeping';
      root.dataset.phase = phase;
      root.classList.add('is-sleeping');
    }

    let tgtOpen = 1;
    let tgtJoy = 0;
    let tgtMouth = 0;
    let tgtRound = curRound;
    let tgtTilt = 0;
    let tgtNod = 0;

    if (phase === 'sleeping') {
      tgtOpen = 0;
      tgtTilt = 1.4 + Math.sin(tSec * 0.55) * 0.25;
      tgtNod = 14 + Math.sin(tSec * 1.1) * 3;
    } else if (phase === 'waking') {
      const p = easeOutCubic((nowMs - transitionStartMs) / wakeDurationMs);
      tgtOpen = p < 0.35 ? lerp(0, 0.55, p / 0.35) : lerp(0.55, 1, (p - 0.35) / 0.65);
      tgtTilt = lerp(1.4, 0, p);
      tgtNod = lerp(14, -4, p);
      tgtJoy = p * 0.6;
    } else if (phase === 'going-to-sleep') {
      const p = easeInOutQuad((nowMs - transitionStartMs) / sleepDurationMs);
      // A drowsy half-close, a flutter back up, then down for good.
      const flutter = p > 0.3 && p < 0.55 ? Math.sin(((p - 0.3) / 0.25) * Math.PI) * 0.3 : 0;
      tgtOpen = clamp(lerp(0.9, 0, p) + flutter, 0, 1);
      tgtTilt = lerp(0, 1.4, p);
      tgtNod = lerp(0, 14, p);
    } else if (muted && voiceState !== 'speaking') {
      tgtOpen = 0.45;
      tgtTilt = 0.8;
      tgtNod = 6;
    } else if (voiceState === 'thinking' || working) {
      tgtOpen = 0.78 + Math.sin(tSec * 0.9) * 0.05;
      tgtTilt = -1.6 + Math.sin(tSec * 1.3) * 0.35;
      tgtNod = -6;
    } else if (voiceState === 'speaking') {
      tgtOpen = 1;
      tgtJoy = 0.15;
      tgtTilt = Math.sin(tSec * 1.9) * 0.6;
      tgtNod = -level * 10 + Math.sin(tSec * 4.2) * 2.5;
      visemeTimer += dtMs;
      if (visemeTimer >= 92 && visemeQueue.length > 0) {
        visemeTimer = 0;
        visemeQueue.shift();
      }
      const vis = visemeQueue[0];
      const syllable = 0.62 + 0.38 * Math.sin(nowMs * 0.021);
      const energy = clamp(Math.max(level * 1.25, 0.12) * syllable, 0, 1);
      tgtMouth = vis ? clamp(energy * (0.45 + vis.open * 0.75), 0.1, 1) : clamp(energy, 0.1, 1);
      tgtRound = vis ? vis.round : 0.25 + 0.25 * Math.sin(nowMs * 0.006);
    } else if (voiceState === 'error') {
      tgtOpen = 0.85;
      tgtTilt = -1.2;
      tgtNod = 4;
    } else {
      // listening / connecting: soft smile that brightens with the user's voice
      tgtOpen = 1;
      tgtJoy = 0.55 + level * 0.35;
      tgtTilt = Math.sin(tSec * 0.7) * 0.7;
      tgtNod = Math.sin(tSec * 1.2) * 2 - level * 4;
    }

    // Natural blinking whenever the eyes are meant to be open.
    if (phase === 'active' && tgtOpen > 0.6) {
      if (nowMs >= nextBlinkAtMs && !blinkStartMs) blinkStartMs = nowMs;
      if (blinkStartMs) {
        const bp = (nowMs - blinkStartMs) / BLINK_MS;
        if (bp >= 1) {
          blinkStartMs = 0;
          nextBlinkAtMs = nowMs + 2400 + Math.random() * 2800;
        } else {
          tgtOpen *= 1 - (bp < 0.45 ? bp / 0.45 : (1 - bp) / 0.55);
        }
      }
    }

    reactBoost = Math.max(0, reactBoost - dtSec * 3.8);
    tgtNod -= reactBoost * 12;
    tgtTilt += reactBoost * 1.2;

    const smooth = clamp(dtSec * 10, 0.08, 0.6);
    curOpen = lerp(curOpen, tgtOpen, clamp(dtSec * 26, 0.25, 0.9));
    curJoy = lerp(curJoy, tgtJoy, smooth);
    curMouth = lerp(curMouth, tgtMouth, clamp(dtSec * 24, 0.25, 0.9));
    curRound = lerp(curRound, tgtRound, clamp(dtSec * 14, 0.15, 0.7));
    curTilt = lerp(curTilt, tgtTilt, smooth);
    curNod = lerp(curNod, tgtNod, smooth);

    // Eyes: open base -> half-blink patch -> closed patch on top; smiling eyes only while open.
    const halfW = curOpen >= 0.92 ? 0 : curOpen >= 0.5 ? (0.92 - curOpen) / 0.42 : 1;
    const closedW = curOpen >= 0.5 ? 0 : (0.5 - curOpen) / 0.5;
    setPatch('eyesHalf', halfW);
    setPatch('eyesClosed', closedW);
    setPatch('eyesSmile', curJoy * clamp((curOpen - 0.75) / 0.2, 0, 1));
    // Mouth: smile at rest, "ah"/"oh" blend while talking.
    const talk = clamp(curMouth, 0, 1);
    setPatch('mouthSmile', curJoy * (1 - clamp(talk * 3, 0, 1)));
    setPatch('mouthA', talk * (1 - curRound));
    setPatch('mouthO', talk * curRound);

    const breath = Math.sin(tSec * (phase === 'sleeping' ? 1.05 : 1.9));
    const breathAmp = phase === 'sleeping' ? 0.006 : 0.0035;
    backdrop.style.transform = `translate(${(-curTilt * 3).toFixed(2)}px, ${(-curNod * 0.04).toFixed(2)}px) scale(1.04)`;
    curSleep = lerp(curSleep, phase === 'sleeping' || phase === 'going-to-sleep' ? 1 : 0, clamp(dtSec * 2.2, 0.03, 0.4));
    if (vrmChar) {
      vrmChar.update(dtSec, {
        open: curOpen, joy: curJoy, mouth: curMouth, round: curRound, tiltDeg: curTilt, nod: curNod,
        sleeping: curSleep, level, tSec, thinking: voiceState === 'thinking' || working, working, surprised: reactBoost,
      });
      renderParticles(dtSec, nowMs);
      return true;
    }
    pose.style.transform =
      `translateY(${(curNod + breath * 4).toFixed(2)}px) rotate(${curTilt.toFixed(3)}deg) scale(${(1 + breath * breathAmp).toFixed(4)})`;

    renderParticles(dtSec, nowMs);
    return true;
  }

  setBackground(opts.background);
  setCharacter(opts.character);

  // Paint the sleeping pose immediately.
  setPatch('eyesHalf', 1);
  setPatch('eyesClosed', 1);
  setPatch('eyesSmile', 0);
  setPatch('mouthSmile', 0);
  setPatch('mouthA', 0);
  setPatch('mouthO', 0);
  pose.style.transform = `translateY(${curNod}px) rotate(${curTilt}deg)`;
  root.dataset.phase = 'sleeping';
  root.classList.add('is-sleeping');

  return {
    el: root,
    setState,
    step,
    triggerReact,
    layout,
    setCharacter,
    setBackground,
    // Re-read zoom/height/brightness of the current imported character (edited in Mac Settings).
    applyTuning() {
      // Look the entry up again: registerImportedAvatars() replaces entries on every config update.
      const tuning = CHARACTERS[charId]?.tuning;
      if (vrmChar && tuning) vrmChar.setTuning(tuning);
    },
    clearSleepHold() { sleepHoldUntilMs = 0; },
    getPhase: () => phase,
    destroy() {
      particles.length = 0;
      charToken++;
      vrmChar?.destroy();
      vrmChar = null;
    },
  };
}
