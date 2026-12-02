import { API, PANEL_HEADERS, api, h, en, haptic, toast, tp, tpv } from '../main.js';
import { W } from '../registry.js';
import { every } from './helpers.js';

// macOS Dock widget: shows pinned Dock apps + running GUI apps with live active/running indicators,
// tap to open/focus, optional Hide/Unhide/Quit drawer, and live Dock Auto-hide & Magnification pills.
W['mac-dock'] = {
  needs: ['tick'],
  create(box, { o }) {
    const showRunning = o.showRunning !== false;
    const showPrefs = o.showPrefs !== false;
    const confirmQuit = o.confirmQuit !== false;
    let data = null, selectedId = null, armedQuit = null, armTimer = 0, busy = false, lastKey = '';

    const disarmQuit = () => {
      clearTimeout(armTimer);
      if (armedQuit) { armedQuit = null; render(true); }
    };

    const headLeft = h('div', 'dk-dock-title', o.title || en('Dock'), h('span', 'ap-count'));
    const prefsBar = h('div', 'dk-dock-prefs');
    const head = h('div', 'dk-dock-head', headLeft, ...(showPrefs ? [prefsBar] : []));
    const grid = h('div', 'dk-dock-grid');
    const bar = h('div', 'dk-dock-bar');
    bar.hidden = true;
    box.append(head, grid, bar);

    const load = async () => {
      try { data = await api('/dock', 'GET', 10_000); } catch (_) { return false; }
    };

    const act = async (action, params = {}, okMsg = '') => {
      if (!data?.control) {
        toast(tp('Turn on "Allow Dock & app actions from the phone" in the Mac Dock widget\'s settings'));
        return false;
      }
      haptic();
      busy = true;
      render(true);
      try {
        const qs = new URLSearchParams();
        for (const [k, v] of Object.entries(params)) {
          if (v != null && v !== '') qs.set(k, String(v));
        }
        const suffix = qs.toString() ? '?' + qs.toString() : '';
        const r = await fetch(`${API}/dock/${encodeURIComponent(action)}${suffix}`, {
          method: 'POST',
          cache: 'no-store',
          headers: PANEL_HEADERS,
        });
        const j = await r.json().catch(() => ({}));
        if (!r.ok || j.ok === false) {
          toast(j.error || tp('Dock action failed'), 'err');
          return false;
        }
        if (j.snapshot) data = j.snapshot;
        else await load();
        if (okMsg) toast(okMsg, 'ok');
        return true;
      } catch (_) {
        toast(tp('The PC did not answer'), 'err');
        return false;
      } finally {
        busy = false;
        render(true);
      }
    };

    const makeIcon = (a) => {
      const img = h('img', 'ap-ico');
      img.loading = 'lazy';
      img.decoding = 'async';
      img.alt = '';
      const src = `${API}/apps/icon?id=${encodeURIComponent(a.id)}`;
      img.src = src;
      img.addEventListener('error', () => {
        const letter = h('span', 'ap-ico ap-letter', (a.name || '?').slice(0, 1).toUpperCase());
        img.replaceWith(letter);
      }, { once: true });
      return img;
    };

    const tile = (a) => {
      const isSelected = selectedId === a.id;
      const cls = [
        'dk-app-tile',
        a.running ? 'running' : '',
        a.active ? 'active' : '',
        a.hidden ? 'is-hidden' : '',
        !a.pinned ? 'unpinned' : '',
        isSelected ? 'selected' : '',
      ].filter(Boolean).join(' ');

      const icoWrap = h('div', 'dk-ico-wrap', makeIcon(a), ...(a.running ? [h('span', 'dk-run-dot')] : []));
      const t = h('button', cls, icoWrap, h('span', 'ap-name', a.name));
      t.type = 'button';
      t.title = a.name;

      let holdTimer = 0, held = false;
      t.addEventListener('pointerdown', () => {
        held = false;
        if (!a.running) return;
        holdTimer = setTimeout(() => {
          held = true;
          haptic();
          selectedId = selectedId === a.id ? null : a.id;
          disarmQuit();
          render(true);
        }, 420);
      });
      const cancelHold = () => { clearTimeout(holdTimer); };
      t.addEventListener('pointerup', cancelHold);
      t.addEventListener('pointercancel', cancelHold);
      t.addEventListener('pointerleave', cancelHold);

      t.addEventListener('click', () => {
        if (held) { held = false; return; }
        if (a.running && a.active) {
          haptic();
          selectedId = selectedId === a.id ? null : a.id;
          disarmQuit();
          render(true);
          return;
        }
        selectedId = null;
        disarmQuit();
        act(a.running ? 'focus' : 'open', { id: a.id, pid: a.pid }, tpv('Opening {name}', { name: a.name }));
      });
      return t;
    };

    const renderBar = (items) => {
      const sel = items.find((i) => i.id === selectedId && i.running);
      if (!sel) {
        if (selectedId) selectedId = null;
        bar.hidden = true;
        bar.replaceChildren();
        return;
      }
      bar.hidden = false;
      const focusBtn = h('button', 'dk-dock-btn', tp('Focus'));
      focusBtn.type = 'button';
      focusBtn.disabled = busy;
      focusBtn.onclick = () => { selectedId = null; act('focus', { id: sel.id, pid: sel.pid }); };

      const hideBtn = h('button', 'dk-dock-btn', sel.hidden ? tp('Show') : tp('Hide'));
      hideBtn.type = 'button';
      hideBtn.disabled = busy;
      hideBtn.onclick = () => act(sel.hidden ? 'unhide' : 'hide', { id: sel.id, pid: sel.pid });

      const isArmed = armedQuit === sel.id;
      const quitBtn = h('button', 'dk-dock-btn danger' + (isArmed ? ' armed' : ''), isArmed ? tp('Confirm quit') : tp('Quit'));
      quitBtn.type = 'button';
      quitBtn.disabled = busy;
      quitBtn.onclick = () => {
        if (confirmQuit && !isArmed) {
          haptic();
          armedQuit = sel.id;
          clearTimeout(armTimer);
          armTimer = setTimeout(disarmQuit, 4000);
          render(true);
          return;
        }
        clearTimeout(armTimer);
        armedQuit = null;
        selectedId = null;
        act('quit', { id: sel.id, pid: sel.pid }, tpv('Quitting {name}', { name: sel.name }));
      };

      const closeBtn = h('button', 'dk-dock-btn', '✕');
      closeBtn.type = 'button';
      closeBtn.setAttribute('aria-label', tp('Close'));
      closeBtn.onclick = () => { selectedId = null; disarmQuit(); render(true); };

      bar.replaceChildren(h('span', 'dk-dock-sel', sel.name), focusBtn, hideBtn, quitBtn, closeBtn);
    };

    const render = (force = false) => {
      const rawItems = data?.items || [];
      const items = showRunning ? rawItems : rawItems.filter((i) => i.pinned);
      const prefs = data?.prefs || null;
      const key = JSON.stringify([
        items.map((i) => [i.id, i.name, i.pid, i.pinned, i.running, i.active, i.hidden]),
        prefs, data?.supported, data?.control, selectedId, armedQuit, busy,
      ]);
      if (!force && key === lastKey) return;
      lastKey = key;

      const runningCount = items.filter((i) => i.running).length;
      headLeft.querySelector('.ap-count').textContent = items.length ? ` ${runningCount}/${items.length}` : '';

      if (showPrefs && prefs) {
        const autoBtn = h('button', 'dk-pill' + (prefs.autohide ? ' on' : ''), tp('Auto-hide'));
        autoBtn.type = 'button';
        autoBtn.disabled = busy;
        autoBtn.setAttribute('aria-pressed', String(!!prefs.autohide));
        autoBtn.onclick = () => act('autohide', { value: String(!prefs.autohide) });

        const magBtn = h('button', 'dk-pill' + (prefs.magnification ? ' on' : ''), tp('Zoom'));
        magBtn.type = 'button';
        magBtn.disabled = busy;
        magBtn.setAttribute('aria-pressed', String(!!prefs.magnification));
        magBtn.onclick = () => act('magnification', { value: String(!prefs.magnification) });

        prefsBar.replaceChildren(autoBtn, magBtn);
      } else {
        prefsBar.replaceChildren();
      }

      if (!data) {
        grid.replaceChildren(h('div', 'empty', tp('Loading…')));
        renderBar([]);
        return;
      }
      if (!data.supported) {
        grid.replaceChildren(h('div', 'empty', tp('Mac Dock is available on macOS')));
        renderBar([]);
        return;
      }
      if (!items.length) {
        grid.replaceChildren(h('div', 'empty', tp('No Dock apps found')));
        renderBar([]);
        return;
      }
      grid.replaceChildren(...items.map(tile));
      renderBar(items);
    };

    const tick = every(4000, async () => { const ok = await load(); render(); return ok; }, 5000);
    return {
      update: () => { tick(); render(); },
      destroy: () => { clearTimeout(armTimer); },
    };
  },
};
