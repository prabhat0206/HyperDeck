# DeskBox Roadmap

Planned features and improvements for **DeskBox** (`deskbox-agent`) and the Android companion app (`PhoneBox` / `net.oxog.phonebox.deskpanel`).

---

## 1. Realtime Voice Talk (OpenClaw + Companion App)

Goal: let you speak directly from the paired Android phone to **OpenClaw** and hear spoken replies cleanly — starting with turn-based talk on the current APK, then moving to continuous full-duplex conversation with barge-in.

### Phase 1 — Turn-Based Voice on Unmodified `PhoneBox-0.10.4.apk`
- **Gateway pairing prerequisite**: Pair this Mac's OpenClaw device identity with the configured remote Gateway (`operator.read`, `operator.approvals`, and agent invocation scopes).
- **Dictation -> OpenClaw routing** (`crates/deskbox-macos/src/dictation.rs`, `crates/deskbox-server/src/routes_macos.rs`):
  - Add an OpenClaw target mode on `dictate` / `POST /api/dictate` (instead of only typing into the frontmost Mac app) that sends recognized speech from Android's `SpeechRecognizer` (`bridge.listen()`) to `openclaw agent` / Gateway RPC.
- **Spoken reply playback**:
  - Trigger OpenClaw TTS (`talk-voice`, `tts-local-cli`, `elevenlabs`, `deepgram`, `azure-speech`, or `senseaudio`) to speak responses on the Mac's selected audio output.
  - Implement macOS audio streaming for `GET /api/controls/listen` (`crates/deskbox-server/src/routes_extras.rs`) so the existing `pc-listen` widget in `PhoneBox-0.10.4.apk` can stream spoken replies directly to the phone's WebView `AudioContext`.

### Phase 2 — Phone Microphone Bridge on macOS (`PhoneMic`)
- Replace the Windows-only `PhoneMic` stub (`crates/deskbox-extras/src/console.rs`) with `scrcpy-server` ADB audio capture into a macOS virtual audio device (such as BlackHole).
- Allows macOS apps and OpenClaw Talk Mode to treat the paired Android phone's microphone as a standard CoreAudio input device.

### Phase 3 — Full-Duplex Live Voice (Companion APK Update)
- **Bidirectional audio stream in Android APK**:
  - Extend the Android companion app beyond single-turn `SpeechRecognizer` (`onAndroidSpeech`) and body-less proxied calls (`MainActivity.fromPanel`) with a persistent duplex WebSocket / TCP audio channel (`PCM` / `Opus`) supporting Voice Activity Detection (VAD) and barge-in interruption.
- **Realtime voice relay in DeskBox**:
  - Bridge live phone mic frames from `deskbox-server` into OpenClaw's real-time voice / `talk-voice` pipeline and stream TTS/assistant audio chunks back to the phone with minimal latency.
- **Dedicated Live Voice widget**:
  - Add a live conversation widget to the APK's bundled `assets/www/` showing listening/thinking/speaking state, waveform/level meter, mute, and interrupt/stop controls.

---

## 2. OpenClaw Integration (Sessions, Approvals & Webhooks)

- **OpenClaw Session Tracking** (`crates/deskbox-integrations/src/sessions.rs`, `crates/deskbox-core/src/config.rs`, `crates/deskbox-server/assets/settings.html`):
  - Add `OpenClawConfig` (`sessions`, `shareSessionTitles`, `phoneApprovals`, optional remote gateway override) and a **Settings > AI > OpenClaw** card.
  - Read active & recent OpenClaw sessions via Gateway WebSocket RPC (`sessions.list` / `status`), with local SQLite fallback (`~/.openclaw/state/openclaw.sqlite` — `task_runs`, `session_state_heads`, `subagent_runs` — and `~/.openclaw/agents/*/agent/openclaw-agent.sqlite`) when running a local gateway.
- **Phone Approvals (`Allow` / `Always` / `Deny`)** (`crates/deskbox-integrations/src/approvals.rs`):
  - Subscribe/poll OpenClaw's pending `exec`, `plugin`, and `system-agent` approvals (`operator_approvals` / Gateway RPC) and surface them through DeskBox's native `/api/approvals` phone prompt, resolving decisions back (`allow-once` / `allow-always` / `deny`).
- **Hooks & Quick Actions**:
  - Optional hook/webhook helpers mapping OpenClaw events to `/api/notify` and `/api/push/<key>` plus shortcut templates for `openclaw agent`, `openclaw message send`, and `openclaw cron` runs.

---

## 3. Companion APK (`net.oxog.phonebox.deskpanel`) UI & Widget Updates

Items deferred until we update and ship a companion Android APK build (remember `PhoneBox-0.10.4.apk` loads `assets/www/*` from inside the APK rather than from the Mac agent):

- **Rich `mac-dock` Widget with App Icons**:
  - Render real macOS `.app` PNG icons (`/api/apps/icon?id=...`) inside the Dock grid instead of text-only `app-dock` buttons.
  - Restore live active/running indicators, unpinned running apps distinction, one-tap focus/launch, secondary Hide/Quit drawer (with tap-twice confirmation on Quit), and Auto-hide / Magnification toggle pills.
- **`AI sessions` Tool Badges**:
  - Add dedicated glyphs, accent colors, and detail-header titles for `warp` (`Warp`) and `openclaw` (`OpenClaw`) in `basic.js` and `style.css` so they no longer fall back to `◎` / `Codex`.
- **Audio Switcher Alignment**:
  - Include `direction` in `POST /api/controls/command/default` and fall back to `defaults[which + ':0']` / `item.default` in `controls.js` inside the APK (currently handled server-side in `deskbox` via `in:` prefixing and `0..=2` role mirroring).

---

## 4. macOS Agent Performance & Runtime Polish

- **Fix Menu Bar Run Loop Retention** (`crates/deskbox-macos/src/menubar_shim.m`):
  - Replace the manual `0.5s` `nextEventMatchingMask:untilDate:` polling loop in `pb_menubar_run` with `-[NSApplication run]` driven by a repeating `NSTimer` so CoreFoundation/AppKit stops accumulating `_dispatch_continuation_alloc_from_heap` entries and Mach ports over long uptimes.
- **Memory & Allocator Tuning**:
  - Evaluate purging allocator options (`mimalloc` / `jemalloc`) or reducing short-lived polling allocations to minimize `libmalloc` `Malloc Small` fragmentation after bursty session/dock polls.

---

## 5. Native OS Theme & Material Parity (Windows & Linux)

The Settings Web UI's live OS appearance/accent tracking and **Liquid Glass** theme option are scoped to **macOS** first. Upcoming cross-platform parity will extend `/api/info` and `settings.html` to follow each desktop OS's native theme:

- **Windows (Windows 11 Fluent / Mica)**:
  - Read `AppsUseLightTheme`, `SystemUsesLightTheme`, Windows accent color (`DWM` / `ColorizationColor` / `AccentPalette`), and `EnableTransparency` from the Windows registry.
  - Apply Windows accent color tokens and Mica/Acrylic-inspired translucent surfaces in `settings.html` when `os === "windows"`.
- **Linux (XDG Desktop Portal / GTK / Libadwaita)**:
  - Query `org.freedesktop.portal.Settings` (`color-scheme`, `accent-color`, `contrast`) over D-Bus with GTK/env fallbacks (`GTK_THEME`, `XDG_CURRENT_DESKTOP`).
  - Apply native Linux accent/tint colors and subtle translucent card styling when `os === "linux"`.
