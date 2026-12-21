import { API, PANEL_HEADERS, api, h, haptic, store, t, toast } from '../main.js';
import { W } from '../registry.js';

const PRESET_SWATCHES = ['#ff2a2a', '#ff7a00', '#ffaa40', '#ffe033', '#22c55e', '#2dd4bf', '#38bdf8', '#6366f1', '#c026d3', '#ffffff'];
const SINGLE_MUSIC_MODES = new Set(['pulse', 'singleDynamic', 'singleFlash']);
const isSingleMusicMode = (m) => SINGLE_MUSIC_MODES.has(m);
const MUSIC_STYLES = [
  ['beatCycle', 's.smart.musicStyleBeatCycle'],
  ['singleDynamic', 's.smart.musicStyleSingleDynamic'],
  ['singleFlash', 's.smart.musicStyleSingleFlash'],
  ['pulse', 's.smart.musicStylePulse'],
  ['frequencyBlend', 's.smart.musicStyleFrequencyBlend'],
  ['energyShift', 's.smart.musicStyleEnergyShift'],
  ['effectModulate', 's.smart.musicStyleEffectModulate'],
];
const modeCache = new Map();

function rgbHex(r = 255, g = 160, b = 64) {
  return '#' + [r, g, b].map((v) => Math.max(0, Math.min(255, Number(v) || 0)).toString(16).padStart(2, '0')).join('');
}

function setRangeFill(inp, val) {
  if (!inp) return;
  const lo = Number(inp.min) || 0;
  const hi = Number(inp.max) || 100;
  const n = Number(val);
  const pct = hi > lo ? Math.max(0, Math.min(100, ((n - lo) / (hi - lo)) * 100)) : 0;
  inp.style.setProperty('--p', `${pct.toFixed(1)}%`);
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
    if (v !== undefined && v !== null) {
      qs.set(k, Array.isArray(v) ? v.join(',') : String(v));
    }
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
    const showMusicSync = o.showMusicSync !== false;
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
    let nextLoadAt = 0;
    let loadingInFlight = false;
    let pickedColorHex = '';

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
        syncUi(true);
      }
      lastCmdAt = Date.now();
      try {
        const updated = await postCommand(lightId, payload);
        if (gone) return;
        if (updated && Array.isArray(data?.lights)) {
          const idx = data.lights.findIndex((l) => l.id === updated.id);
          if (idx >= 0) data.lights[idx] = updated;
          lastCmdAt = Date.now();
          syncUi(true);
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

    const syncUi = (fromCmd = false) => {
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

      const ms = st.musicSync || {};
      const msActive = !!ms.active;
      const msSingle = msActive && isSingleMusicMode(ms.config?.mode);
      const activeSyncHex = msSingle && ms.config?.primaryColor ? ms.config.primaryColor.toLowerCase() : '';
      const colLow = col.toLowerCase();
      const freshFromCmd = !fromCmd && (Date.now() - lastCmdAt < 800);
      if (ui.colorIn && !dragging.has('color') && !freshFromCmd && document.activeElement !== ui.colorIn) {
        ui.colorIn.value = activeSyncHex || col;
      }
      if (ui.swatches) {
        const matchHex = msActive ? activeSyncHex : (st.activeKind === 'color' ? colLow : '');
        for (const btn of ui.swatches.querySelectorAll('.sml-sw')) {
          btn.classList.toggle('active', !!matchHex && (btn.dataset.hex || '').toLowerCase() === matchHex);
        }
      }
      if (ui.bri && !dragging.has('brightness') && !freshFromCmd) {
        const bVal = st.brightness ?? 100;
        ui.bri.value = String(bVal);
        ui.briVal.textContent = `${bVal}%`;
        setRangeFill(ui.bri, bVal);
      } else if (ui.bri) {
        setRangeFill(ui.bri, ui.bri.value);
      }
      if (ui.modeSel && !freshFromCmd && document.activeElement !== ui.modeSel && st.mode != null) {
        if ([...ui.modeSel.options].some((opt) => Number(opt.value) === st.mode)) {
          ui.modeSel.value = String(st.mode);
        }
      }
      if (ui.spd && !dragging.has('speed') && !freshFromCmd) {
        const sVal = st.speed ?? 50;
        ui.spd.value = String(sVal);
        ui.spdVal.textContent = `${sVal}%`;
        setRangeFill(ui.spd, sVal);
      } else if (ui.spd) {
        setRangeFill(ui.spd, ui.spd.value);
      }
      if (ui.playBtn) {
        ui.playBtn.textContent = st.playing === false ? '▶' : '⏸';
      }
      if (ui.dirBtn) {
        ui.dirBtn.textContent = st.reverse ? '⇄' : '→';
      }
      if (ui.musicBtn) {
        ui.musicBtn.classList.toggle('on', msActive);
        ui.musicBtn.setAttribute('aria-pressed', String(msActive));
        ui.musicBtn.style.setProperty('--sl-music-lvl', `${msActive ? (ms.level ?? 0) : 0}%`);
        if (ui.musicBtnTxt) {
          ui.musicBtnTxt.textContent = msActive ? t('w.smartLight.musicOn') : t('w.smartLight.musicOff');
        }
      }
      if (ui.musicStyleSel && !freshFromCmd && document.activeElement !== ui.musicStyleSel && ms.config?.mode) {
        if ([...ui.musicStyleSel.options].some((opt) => opt.value === ms.config.mode)) {
          ui.musicStyleSel.value = ms.config.mode;
        }
      }
      if (ui.musicPal) {
        const pal = Array.isArray(ms.config?.palette) && ms.config.palette.length
          ? ms.config.palette
          : ['#ff2a6d', '#ff9e00', '#00f5d4', '#3a86ff'];
        const palKey = pal.join(',');
        if (ui.musicPal.dataset.palKey !== palKey) {
          ui.musicPal.dataset.palKey = palKey;
          ui.musicPal.replaceChildren(...pal.slice(0, 6).map((hex) => {
            const dotBtn = h('button', 'sml-ms-dot');
            dotBtn.type = 'button';
            dotBtn.dataset.hex = hex.toLowerCase();
            dotBtn.style.background = hex;
            dotBtn.title = hex;
            dotBtn.disabled = !canControl;
            dotBtn.addEventListener('click', () => {
              haptic();
              const cur = currentLight();
              if (!cur) return;
              const curMs = cur.state?.musicSync || {};
              const curMode = curMs.config?.mode;
              const singleMode = isSingleMusicMode(curMode) ? curMode : 'singleDynamic';
              pickedColorHex = hex;
              sendCmd(cur.id, { action: 'musicSyncConfig', primaryColor: hex, mode: singleMode }, {
                musicSync: {
                  ...curMs,
                  config: { ...(curMs.config || {}), primaryColor: hex, mode: singleMode },
                },
              });
            });
            return dotBtn;
          }));
        }
        const palMatch = msSingle ? activeSyncHex : '';
        for (const dotBtn of ui.musicPal.querySelectorAll('.sml-ms-dot')) {
          dotBtn.classList.toggle('active', !!palMatch && dotBtn.dataset.hex === palMatch);
        }
      }
      if (ui.musicHint) {
        let msg = '';
        if (ms.error) msg = ms.error;
        else if (msActive && (ms.status === 'permissionDenied' || ms.status === 'permissionOrSilent')) msg = t('w.smartLight.musicPerm');
        ui.musicHint.textContent = msg;
        ui.musicHint.hidden = !msg;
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
        showMusicSync,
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
            const cur = currentLight() || light;
            const ms = cur.state?.musicSync;
            pickedColorHex = hex;
            if (ms?.active) {
              const curMode = ms.config?.mode;
              const nextMode = isSingleMusicMode(curMode) ? curMode : 'singleDynamic';
              sendCmd(cur.id, { action: 'musicSyncConfig', primaryColor: hex, mode: nextMode }, {
                musicSync: {
                  ...ms,
                  config: { ...(ms.config || {}), primaryColor: hex, mode: nextMode },
                },
              });
              return;
            }
            const rgb = hexToRgb(hex);
            sendCmd(cur.id, { action: 'color', ...rgb, w: 255 }, { ...rgb, power: true, activeKind: 'color' });
          });
          swWrap.append(b);
        }
        const colorIn = h('input', 'sml-color-in');
        colorIn.type = 'color';
        colorIn.disabled = !canControl;
        colorIn.setAttribute('aria-label', t('s.smart.color'));
        colorIn.addEventListener('pointerdown', (e) => { dragging.add('color'); e.stopPropagation(); });
        for (const ev of ['pointerup', 'pointercancel', 'lostpointercapture', 'blur']) {
          colorIn.addEventListener(ev, () => dragging.delete('color'));
        }
        const applyColorInput = (immediate) => {
          const hex = colorIn.value;
          const cur = currentLight() || light;
          const ms = cur.state?.musicSync;
          pickedColorHex = hex;
          if (ms?.active) {
            const curMode = ms.config?.mode;
            const nextMode = isSingleMusicMode(curMode) ? curMode : 'singleDynamic';
            sendThrottled(
              cur.id,
              'musicColor',
              { action: 'musicSyncConfig', primaryColor: hex, mode: nextMode },
              { musicSync: { ...ms, config: { ...(ms.config || {}), primaryColor: hex, mode: nextMode } } },
              immediate,
            );
            return;
          }
          const rgb = hexToRgb(hex);
          sendThrottled(cur.id, 'color', { action: 'color', ...rgb, w: 255 }, { ...rgb, power: true, activeKind: 'color' }, immediate);
        };
        colorIn.addEventListener('input', () => applyColorInput(false));
        colorIn.addEventListener('change', () => { dragging.delete('color'); applyColorInput(true); });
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
      briIn.value = String(light.state?.brightness ?? 100);
      briIn.disabled = !canControl;
      briIn.setAttribute('aria-label', t('s.smart.brightness'));
      setRangeFill(briIn, briIn.value);
      const briVal = h('span', 'sml-val', `${briIn.value}%`);
      briIn.addEventListener('pointerdown', (e) => { dragging.add('brightness'); e.stopPropagation(); });
      for (const ev of ['pointerup', 'pointercancel', 'lostpointercapture', 'blur']) {
        briIn.addEventListener(ev, () => dragging.delete('brightness'));
      }
      briIn.addEventListener('input', () => {
        const val = Number(briIn.value);
        briVal.textContent = `${val}%`;
        setRangeFill(briIn, val);
        sendThrottled(light.id, 'brightness', { action: 'brightness', value: val }, { brightness: val }, false);
      });
      briIn.addEventListener('change', () => {
        dragging.delete('brightness');
        const val = Number(briIn.value);
        briVal.textContent = `${val}%`;
        setRangeFill(briIn, val);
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
        spdIn.value = String(light.state?.speed ?? 50);
        spdIn.disabled = !canControl;
        spdIn.setAttribute('aria-label', t('s.smart.speed'));
        setRangeFill(spdIn, spdIn.value);
        const spdVal = h('span', 'sml-val', `${spdIn.value}%`);
        spdIn.addEventListener('pointerdown', (e) => { dragging.add('speed'); e.stopPropagation(); });
        for (const ev of ['pointerup', 'pointercancel', 'lostpointercapture', 'blur']) {
          spdIn.addEventListener(ev, () => dragging.delete('speed'));
        }
        spdIn.addEventListener('input', () => {
          const val = Number(spdIn.value);
          spdVal.textContent = `${val}%`;
          setRangeFill(spdIn, val);
          sendThrottled(light.id, 'speed', { action: 'speed', value: val }, { speed: val }, false);
        });
        spdIn.addEventListener('change', () => {
          dragging.delete('speed');
          const val = Number(spdIn.value);
          spdVal.textContent = `${val}%`;
          setRangeFill(spdIn, val);
          sendThrottled(light.id, 'speed', { action: 'speed', value: val }, { speed: val }, true);
        });
        ui.spd = spdIn;
        ui.spdVal = spdVal;
        bodyKids.push(h('div', 'sml-row', h('span', 'sml-lbl', t('s.smart.speed')), spdIn, spdVal));
      }

      if (showMusicSync) {
        const musicBtnTxt = h('span', null, t('w.smartLight.musicOff'));
        const musicBtn = h('button', 'sml-ms-btn', h('span', 'sml-ms-eq'), musicBtnTxt);
        musicBtn.type = 'button';
        musicBtn.disabled = !canControl;
        musicBtn.addEventListener('click', () => {
          haptic();
          const cur = currentLight();
          if (!cur) return;
          const active = !!cur.state?.musicSync?.active;
          const payload = active
            ? { action: 'musicSyncStop' }
            : (pickedColorHex && cur.state?.activeKind === 'color'
                ? { action: 'musicSyncStart', primaryColor: pickedColorHex }
                : { action: 'musicSyncStart' });
          sendCmd(cur.id, payload, {
            power: active ? cur.state?.power : true,
            activeKind: active ? 'color' : 'musicSync',
            musicSync: {
              ...(cur.state?.musicSync || {}),
              active: !active,
              config: !active && pickedColorHex && cur.state?.activeKind === 'color'
                ? { ...(cur.state?.musicSync?.config || {}), primaryColor: pickedColorHex }
                : cur.state?.musicSync?.config,
            },
          });
        });
        const musicStyleSel = h('select', 'sml-ms-sel', ...MUSIC_STYLES.map(([val, key]) => {
          const opt = h('option', null, t(key));
          opt.value = val;
          return opt;
        }));
        musicStyleSel.disabled = !canControl;
        musicStyleSel.setAttribute('aria-label', t('s.smart.musicStyle'));
        musicStyleSel.addEventListener('change', () => {
          haptic();
          const cur = currentLight();
          if (!cur) return;
          sendCmd(cur.id, { action: 'musicSyncConfig', mode: musicStyleSel.value });
        });
        const musicPal = h('div', 'sml-ms-pal');
        const musicHint = h('div', 'sml-ms-hint');
        musicHint.hidden = true;
        ui.musicBtn = musicBtn;
        ui.musicBtnTxt = musicBtnTxt;
        ui.musicStyleSel = musicStyleSel;
        ui.musicPal = musicPal;
        ui.musicHint = musicHint;
        bodyKids.push(h('div', 'sml-ms-row', musicBtn, musicStyleSel, musicPal), musicHint);
      }

      if (!canControl) {
        bodyKids.push(h('div', 'sml-ro', t('w.smartLight.controlOff')));
      }

      box.replaceChildren(head, compact, h('div', 'sml-body', ...bodyKids));
      syncUi();
    };

    const load = async () => {
      if (loadingInFlight || Date.now() < nextLoadAt) return;
      loadingInFlight = true;
      const epoch = ++pollEpoch;
      try {
        const res = await api('/smart-devices/lights', 'GET', 4000);
        if (gone || epoch !== pollEpoch) return;
        data = res;
        failed = false;
        await rebuild();
        const anySync = (data?.lights || []).some((l) => l.state?.musicSync?.active);
        nextLoadAt = Date.now() + (anySync ? 1000 : 4000);
      } catch (_) {
        if (gone || epoch !== pollEpoch) return;
        failed = true;
        if (!data) await rebuild();
        nextLoadAt = Date.now() + 8000;
      } finally {
        loadingInFlight = false;
      }
    };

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
