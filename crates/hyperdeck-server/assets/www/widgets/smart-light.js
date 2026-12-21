import { API, PANEL_HEADERS, api, h, haptic, store, t, toast } from '../main.js';
import { W } from '../registry.js';
import { every } from './helpers.js';

const PRESET_SWATCHES = ['#ff2a2a', '#ff7a00', '#ffaa40', '#ffe033', '#22c55e', '#2dd4bf', '#38bdf8', '#6366f1', '#c026d3', '#ffffff'];
const modeCache = new Map();

function rgbHex(r = 255, g = 160, b = 64) {
  return '#' + [r, g, b].map((v) => Math.max(0, Math.min(255, Number(v) || 0)).toString(16).padStart(2, '0')).join('');
}

function hexToRgb(hex) {
  const m = /^#?([0-9a-f]{6})$/i.exec(String(hex || ''));
  if (!m) return { r: 255, g: 160, b: 64 };
  const n = parseInt(m[1], 16);
  return { r: (n >> 16) & 255, g: (n >> 8) & 255, b: n & 255 };
}

async function fetchModes(family) {
  if (!family) return null;
  if (modeCache.has(family)) return modeCache.get(family);
  try {
    const data = await api('/smart-devices/modes?family=' + encodeURIComponent(family), 'GET', 4000);
    if (data && Array.isArray(data.modes)) {
      modeCache.set(family, data);
      return data;
    }
  } catch (_) {}
  return null;
}

async function postCommand(lightId, payload) {
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), 8000);
  // Query parameters instead of a JSON body: the Android WebView /agent/* proxy drops POST bodies.
  const qs = new URLSearchParams();
  for (const [k, v] of Object.entries(payload || {})) {
    if (v !== undefined && v !== null) qs.set(k, String(v));
  }
  try {
    const r = await fetch(`${API}/smart-devices/lights/${encodeURIComponent(lightId)}/command?${qs.toString()}`, {
      method: 'POST',
      cache: 'no-store',
      signal: ctl.signal,
      headers: { ...PANEL_HEADERS, 'X-PhoneBox-Timeout': '8000' },
    });
    const j = await r.json().catch(() => ({}));
    if (!r.ok || j.ok === false) {
      throw new Error(j.error || `HTTP ${r.status}`);
    }
    return j.light || null;
  } finally {
    clearTimeout(timer);
  }
}

W['smart-light'] = {
  needs: ['tick'],
  create(box, { o, w }) {
    box.classList.add('w-smart-light');
    const canControl = o.control === true;
    const showPresets = o.showPresets !== false;
    const showEffects = o.showEffects !== false;
    const boundId = typeof o.lightId === 'string' ? o.lightId.trim() : '';
    const storeKey = `sl-pick:${w?.id || 'default'}`;

    let data = null;
    let failed = false;
    let gone = false;
    let selectedId = boundId || store.get(storeKey, '');
    let builtStructureKey = '';
    let lastCmdAt = 0;
    let pollEpoch = 0;

    const dragging = new Set();
    const throttleTimers = new Map();
    const ui = {};

    const currentLight = () => {
      const lights = Array.isArray(data?.lights) ? data.lights : [];
      if (!lights.length) return null;
      if (boundId) return lights.find((l) => l.id === boundId) || null;
      return lights.find((l) => l.id === selectedId) || lights[0];
    };

    const sendCmd = async (lightId, payload, optimistic) => {
      if (!canControl) {
        toast(t('w.smartLight.controlOff'), 'err');
        return;
      }
      const target = (data?.lights || []).find((l) => l.id === lightId);
      if (target && optimistic) {
        Object.assign(target.state, optimistic);
        syncUi();
      }
      lastCmdAt = Date.now();
      try {
        const updated = await postCommand(lightId, payload);
        if (gone) return;
        if (updated && Array.isArray(data?.lights)) {
          const idx = data.lights.findIndex((l) => l.id === updated.id);
          if (idx >= 0) data.lights[idx] = updated;
          lastCmdAt = Date.now();
          syncUi();
        }
      } catch (err) {
        if (!gone) toast(err?.message || t('panel.pcNoAnswer'), 'err');
      }
    };

    const sendThrottled = (lightId, key, payload, optimistic, immediate = false) => {
      const tKey = `${lightId}:${key}`;
      const existing = throttleTimers.get(tKey);
      if (immediate) {
        if (existing?.timer) clearTimeout(existing.timer);
        throttleTimers.delete(tKey);
        sendCmd(lightId, payload, optimistic);
        return;
      }
      const target = (data?.lights || []).find((l) => l.id === lightId);
      if (target && optimistic) Object.assign(target.state, optimistic);

      const now = performance.now();
      const wait = existing ? Math.max(0, existing.last + 70 - now) : 0;
      if (wait <= 0 && !existing?.timer) {
        throttleTimers.set(tKey, { last: now, timer: 0, latest: null });
        sendCmd(lightId, payload, null);
      } else {
        const st = existing || { last: now, timer: 0, latest: null };
        st.latest = payload;
        if (!st.timer) {
          st.timer = setTimeout(() => {
            const cur = throttleTimers.get(tKey);
            if (!cur || gone) return;
            cur.timer = 0;
            cur.last = performance.now();
            const next = cur.latest;
            cur.latest = null;
            if (next) sendCmd(lightId, next, null);
          }, Math.max(25, wait));
        }
        throttleTimers.set(tKey, st);
      }
    };

    const syncUi = () => {
      const light = currentLight();
      if (!light) return;
      const st = light.state || {};
      const col = rgbHex(st.r, st.g, st.b);
      box.style.setProperty('--sl-col', col);

      if (ui.dot) {
        ui.dot.className = 'sml-dot ' + (light.lastError ? 'err' : light.connecting ? 'busy' : light.connected ? 'on' : '');
      }
      if (ui.title) {
        ui.title.textContent = o.title || light.name || t('w.smartLight.title');
      }
      if (ui.pwr) {
        ui.pwr.classList.toggle('on', !!st.power);
        ui.pwr.lastChild.textContent = st.power ? t('s.smart.powerOn') : t('s.smart.powerOff');
      }
      if (ui.compactBtn) {
        ui.compactBtn.classList.toggle('on', !!st.power);
        ui.compactBtn.setAttribute('aria-pressed', String(!!st.power));
      }
      if (ui.compactLbl) {
        ui.compactLbl.textContent = o.title || light.name || t('w.smartLight.title');
      }

      const freshFromCmd = Date.now() - lastCmdAt < 800;
      if (ui.colorIn && !dragging.has('color') && !freshFromCmd && document.activeElement !== ui.colorIn) {
        ui.colorIn.value = col;
      }
      if (ui.swatches) {
        for (const btn of ui.swatches.querySelectorAll('.sml-sw')) {
          btn.classList.toggle('active', btn.dataset.hex === col && st.activeKind === 'color');
        }
      }
      if (ui.bri && !dragging.has('brightness') && !freshFromCmd && document.activeElement !== ui.bri) {
        ui.bri.value = String(st.brightness ?? 100);
        ui.briVal.textContent = `${ui.bri.value}%`;
      }
      if (ui.modeSel && !freshFromCmd && document.activeElement !== ui.modeSel && st.mode != null) {
        if ([...ui.modeSel.options].some((opt) => Number(opt.value) === st.mode)) {
          ui.modeSel.value = String(st.mode);
        }
      }
      if (ui.spd && !dragging.has('speed') && !freshFromCmd && document.activeElement !== ui.spd) {
        ui.spd.value = String(st.speed ?? 50);
        ui.spdVal.textContent = `${ui.spd.value}%`;
      }
      if (ui.playBtn) {
        ui.playBtn.textContent = st.playing === false ? '▶' : '⏸';
      }
      if (ui.dirBtn) {
        ui.dirBtn.textContent = st.reverse ? '⇄' : '→';
      }
    };

    const rebuild = async () => {
      if (gone) return;
      if (!data) {
        builtStructureKey = '';
        box.replaceChildren(h('div', 'empty', failed ? t('w.offline') : t('w.loading')));
        return;
      }
      if (!data.enabled) {
        builtStructureKey = '';
        box.replaceChildren(h('div', 'empty', t('w.smartLight.disabled')));
        return;
      }
      const lights = Array.isArray(data.lights) ? data.lights : [];
      if (!lights.length) {
        builtStructureKey = '';
        box.replaceChildren(h('div', 'empty', t('w.smartLight.empty')));
        return;
      }
      const light = currentLight();
      if (!light) {
        builtStructureKey = '';
        box.replaceChildren(h('div', 'empty', t('w.unavailable')));
        return;
      }
      selectedId = light.id;
      const modeCatalog = showEffects ? await fetchModes(light.family) : null;
      if (gone) return;

      const sKey = JSON.stringify([
        light.id,
        light.family,
        lights.map((l) => [l.id, l.name]),
        canControl,
        showPresets,
        showEffects,
        !!modeCatalog,
      ]);
      if (sKey === builtStructureKey) {
        syncUi();
        return;
      }
      builtStructureKey = sKey;
      Object.keys(ui).forEach((k) => delete ui[k]);

      const dot = h('span', 'sml-dot');
      const title = h('span', 'sml-title', o.title || light.name || t('w.smartLight.title'));
      ui.dot = dot;
      ui.title = title;

      let picker = null;
      if (!boundId && lights.length > 1) {
        picker = h('select', 'sml-pick', ...lights.map((l) => {
          const opt = h('option', null, l.name || l.id);
          opt.value = l.id;
          opt.selected = l.id === light.id;
          return opt;
        }));
        picker.addEventListener('change', (e) => {
          selectedId = e.target.value;
          store.set(storeKey, selectedId);
          builtStructureKey = '';
          rebuild();
        });
      }

      const pwr = h('button', 'sml-pwr', h('span', 'sml-swatch-dot'), h('span', null, t('s.smart.powerOff')));
      pwr.type = 'button';
      pwr.disabled = !canControl;
      pwr.addEventListener('click', () => {
        haptic();
        const cur = currentLight();
        if (!cur) return;
        const nextOn = !cur.state?.power;
        sendCmd(cur.id, { action: 'power', on: nextOn }, { power: nextOn });
      });
      ui.pwr = pwr;

      const head = h('div', 'sml-head', dot, title, picker, pwr);

      const compactBtn = h('button', 'sml-compact-btn', h('i'));
      compactBtn.type = 'button';
      compactBtn.setAttribute('aria-label', o.title || light.name || t('w.smartLight.title'));
      compactBtn.addEventListener('click', () => {
        haptic();
        const cur = currentLight();
        if (!cur) return;
        if (!canControl) {
          toast(t('w.smartLight.controlOff'), 'err');
          return;
        }
        const nextOn = !cur.state?.power;
        sendCmd(cur.id, { action: 'power', on: nextOn }, { power: nextOn });
      });
      const compactLbl = h('span', 'sml-compact-lbl', o.title || light.name || t('w.smartLight.title'));
      ui.compactBtn = compactBtn;
      ui.compactLbl = compactLbl;
      const compact = h('div', 'sml-compact', compactBtn, compactLbl);

      const bodyKids = [];
      if (showPresets) {
        const swWrap = h('div', 'sml-swatches');
        for (const hex of PRESET_SWATCHES) {
          const b = h('button', 'sml-sw');
          b.type = 'button';
          b.dataset.hex = hex;
          b.style.background = hex;
          b.setAttribute('aria-label', hex);
          b.disabled = !canControl;
          b.addEventListener('click', () => {
            haptic();
            const rgb = hexToRgb(hex);
            sendCmd(light.id, { action: 'color', ...rgb, w: 255 }, { ...rgb, power: true, activeKind: 'color' });
          });
          swWrap.append(b);
        }
        const colorIn = h('input', 'sml-color-in');
        colorIn.type = 'color';
        colorIn.disabled = !canControl;
        colorIn.setAttribute('aria-label', t('s.smart.color'));
        colorIn.addEventListener('pointerdown', () => dragging.add('color'));
        for (const ev of ['pointerup', 'pointercancel', 'lostpointercapture', 'blur']) {
          colorIn.addEventListener(ev, () => dragging.delete('color'));
        }
        colorIn.addEventListener('input', () => {
          const rgb = hexToRgb(colorIn.value);
          sendThrottled(light.id, 'color', { action: 'color', ...rgb, w: 255 }, { ...rgb, power: true, activeKind: 'color' }, false);
        });
        colorIn.addEventListener('change', () => {
          dragging.delete('color');
          const rgb = hexToRgb(colorIn.value);
          sendThrottled(light.id, 'color', { action: 'color', ...rgb, w: 255 }, { ...rgb, power: true, activeKind: 'color' }, true);
        });
        swWrap.append(colorIn);
        ui.swatches = swWrap;
        ui.colorIn = colorIn;
        bodyKids.push(swWrap);
      }

      const briIn = h('input', 'sml-range');
      briIn.type = 'range';
      briIn.min = '0';
      briIn.max = '100';
      briIn.step = '1';
      briIn.disabled = !canControl;
      briIn.setAttribute('aria-label', t('s.smart.brightness'));
      const briVal = h('span', 'sml-val', '100%');
      briIn.addEventListener('pointerdown', () => dragging.add('brightness'));
      for (const ev of ['pointerup', 'pointercancel', 'lostpointercapture', 'blur']) {
        briIn.addEventListener(ev, () => dragging.delete('brightness'));
      }
      briIn.addEventListener('input', () => {
        const val = Number(briIn.value);
        briVal.textContent = `${val}%`;
        sendThrottled(light.id, 'brightness', { action: 'brightness', value: val }, { brightness: val }, false);
      });
      briIn.addEventListener('change', () => {
        dragging.delete('brightness');
        const val = Number(briIn.value);
        briVal.textContent = `${val}%`;
        sendThrottled(light.id, 'brightness', { action: 'brightness', value: val }, { brightness: val }, true);
      });
      ui.bri = briIn;
      ui.briVal = briVal;
      bodyKids.push(h('div', 'sml-row', h('span', 'sml-lbl', t('s.smart.brightness')), briIn, briVal));

      if (showEffects) {
        const modes = modeCatalog?.modes || [];
        const modeSel = h('select', 'sml-mode-sel');
        modeSel.disabled = !canControl;
        modeSel.setAttribute('aria-label', t('s.smart.effect'));
        for (const m of modes) {
          const opt = h('option', null, m.name);
          opt.value = String(m.id);
          modeSel.append(opt);
        }
        if (!modes.length) {
          const opt = h('option', null, `Mode ${light.state?.mode ?? 1}`);
          opt.value = String(light.state?.mode ?? 1);
          modeSel.append(opt);
        }
        modeSel.addEventListener('change', () => {
          haptic();
          const m = Number(modeSel.value);
          sendCmd(light.id, { action: 'mode', mode: m }, { mode: m, power: true, activeKind: 'effect' });
        });
        ui.modeSel = modeSel;

        const caps = light.capabilities || modeCatalog?.capabilities || {};
        const fxRow = h('div', 'sml-effects', modeSel);
        if (caps.supportsPlayPause) {
          const playBtn = h('button', 'sml-btn-sm', '⏸');
          playBtn.type = 'button';
          playBtn.disabled = !canControl;
          playBtn.addEventListener('click', () => {
            haptic();
            const cur = currentLight();
            const nextPlay = !(cur?.state?.playing ?? true);
            sendCmd(light.id, { action: 'playPause', playing: nextPlay }, { playing: nextPlay });
          });
          ui.playBtn = playBtn;
          fxRow.append(playBtn);
        }
        if (caps.supportsDirection) {
          const dirBtn = h('button', 'sml-btn-sm', '→');
          dirBtn.type = 'button';
          dirBtn.disabled = !canControl;
          dirBtn.addEventListener('click', () => {
            haptic();
            const cur = currentLight();
            const nextRev = !(cur?.state?.reverse ?? false);
            sendCmd(light.id, { action: 'direction', reverse: nextRev }, { reverse: nextRev });
          });
          ui.dirBtn = dirBtn;
          fxRow.append(dirBtn);
        }
        bodyKids.push(fxRow);

        const spdIn = h('input', 'sml-range');
        spdIn.type = 'range';
        spdIn.min = '1';
        spdIn.max = '100';
        spdIn.step = '1';
        spdIn.disabled = !canControl;
        spdIn.setAttribute('aria-label', t('s.smart.speed'));
        const spdVal = h('span', 'sml-val', '50%');
        spdIn.addEventListener('pointerdown', () => dragging.add('speed'));
        for (const ev of ['pointerup', 'pointercancel', 'lostpointercapture', 'blur']) {
          spdIn.addEventListener(ev, () => dragging.delete('speed'));
        }
        spdIn.addEventListener('input', () => {
          const val = Number(spdIn.value);
          spdVal.textContent = `${val}%`;
          sendThrottled(light.id, 'speed', { action: 'speed', value: val }, { speed: val }, false);
        });
        spdIn.addEventListener('change', () => {
          dragging.delete('speed');
          const val = Number(spdIn.value);
          spdVal.textContent = `${val}%`;
          sendThrottled(light.id, 'speed', { action: 'speed', value: val }, { speed: val }, true);
        });
        ui.spd = spdIn;
        ui.spdVal = spdVal;
        bodyKids.push(h('div', 'sml-row', h('span', 'sml-lbl', t('s.smart.speed')), spdIn, spdVal));
      }

      if (!canControl) {
        bodyKids.push(h('div', 'sml-ro', t('w.smartLight.controlOff')));
      }

      box.replaceChildren(head, compact, h('div', 'sml-body', ...bodyKids));
      syncUi();
    };

    const load = every(4000, async () => {
      const epoch = ++pollEpoch;
      try {
        const res = await api('/smart-devices/lights', 'GET', 4000);
        if (gone || epoch !== pollEpoch) return true;
        data = res;
        failed = false;
        await rebuild();
        return true;
      } catch (_) {
        if (gone || epoch !== pollEpoch) return false;
        failed = true;
        if (!data) await rebuild();
        return false;
      }
    }, 8000);

    return {
      update(kind) {
        if (kind === 'tick') load();
      },
      destroy() {
        gone = true;
        for (const entry of throttleTimers.values()) {
          if (entry?.timer) clearTimeout(entry.timer);
        }
        throttleTimers.clear();
      },
    };
  },
};
