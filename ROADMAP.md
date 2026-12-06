# HyperDeck Application Roadmap

Product and engineering roadmap for **HyperDeck** (`prabhat0206/HyperDeck`), sequenced from building a new **Tauri** companion app based on the existing PhoneBox APK, integrating **OpenClaw**, expanding to **iOS** with Apple Continuity, and polishing branding and distribution.

---

## Phase 1 — New Tauri Companion Project (Based on Existing `PhoneBox` APK)

> **Status: shipped for Android** (`431753c`). The Tauri v2 app `com.prabhat.hyperdeck.panel` with pinned-TLS pairing, the Kotlin native plugin and dual-package ADB discovery is in daily use. See `ACHIEVEMENTS.md` #8.

Replace the unmodified `PhoneBox-0.10.4.apk` (`net.oxog.phonebox.deskpanel`) by building a brand-new **Tauri v2** companion project (`HyperDeck Mobile`) that wraps the existing `www/` panel assets (`crates/hyperdeck-server/assets/www/`) and ships **Android first** while establishing the shared Rust + WebView foundation for iOS.

- **New Tauri v2 Project & Shared `www/` Shell**:
  - Scaffold a new Tauri v2 mobile project (`com.prabhat.hyperdeck.panel`) reusing and syncing `crates/hyperdeck-server/assets/www/` (`index.html`, `main.js`, `style.css`, `widgets/*.js`).
  - Keep wire-protocol and widget-layout parity with `hyperdeck-server` while owning the full build, signing keystore, and native mobile bridge.
- **Android Native Plugin Parity (Replacing `PhoneBox-0.10.4.apk`)**:
  - Implement a Kotlin/JNI Tauri Android plugin providing `UsbKeyProvider` (`content://com.prabhat.hyperdeck.panel.usb/{key,pin}`) so `hyperdeck-adb` authenticates over `adb reverse` (`http://127.0.0.1:8765`) automatically over USB and Wireless Debugging.
  - Add Wi-Fi TLS pairing (`lan-cert.pfx` ECDSA P-256 fingerprint pinning, `Authorization: Bearer <token>`, `x-hyperdeck-platform: android`) and a camera QR pairing scanner.
  - Bridge native device capabilities to `www/`: Android `SpeechRecognizer` dictation (`POST /api/dictate`), tactile haptics, `FLAG_KEEP_SCREEN_ON` wake-lock, and optional `HomeAlias` kiosk/launcher mode.
  - Update `crates/hyperdeck-core/src/security.rs` (`USB_PACKAGE`, `OWNED_PROVIDER_RE`) and `crates/hyperdeck-adb/src/manager.rs` (`PANEL_ACTIVITY`, `HOME_ALIAS`) to authorize both `com.prabhat.hyperdeck.panel` and legacy `net.oxog.phonebox.deskpanel` during transition.
- **Shared `www/` Upgrades Unlocked by Our Own App**:
  - **Rich `mac-dock` widget** (`widgets/basic.js`, `style.css`): render real macOS `.app` PNG icons (`/api/apps/icon?id=...`), live `Active`/`Running`/`Pinned`/`Hidden` indicators, one-tap focus/launch, secondary Hide/Quit drawer (tap-twice Quit guard), and Auto-hide / Magnification pills.
  - **`AI sessions` tool badges**: dedicated icons, accent colors, and titles for `warp` (**Warp**) and `openclaw` (**OpenClaw**).
  - **Audio switcher alignment** (`widgets/controls.js`): send `direction` on `POST /api/controls/command/default` and resolve `defaults[which + ':0']` cleanly.
- **Self-Hosted APK Delivery & Update Checks** (`crates/hyperdeck-server/src/routes_core.rs`):
  - Point QR APK pairing links (`post_pair_start`), `Install the phone app` (`post_phone_install`), and `get_update` checks at `prabhat0206/HyperDeck` Releases (or an optional APK bundled inside `HyperDeck.app`).

---

## Phase 2 — OpenClaw Integration (Sessions, Approvals & Realtime Voice)

> **Status: shipped** (`cb28157`, with relay and Android fixes in `2517d4a` and `9c9a7ec`). Gateway sessions, transcripts, approvals, cron and full-duplex Realtime Voice Talk are live. See `ACHIEVEMENTS.md` #9.
>
> **Still open:**
> - A typed prompt sent while the realtime relay already has an agent run open is accepted as steering but never answered aloud. The gateway's reply needs logging, and a spoken fallback when the steer only queues.
> - Pushing a TTS reply into a live Gemini realtime session can end it with "Realtime provider error". Route spoken replies through the relay, or pause it while TTS plays.
> - Lip-sync on 3D characters is unverified end to end, because of the two issues above.

Integrate **OpenClaw** deeply across the macOS agent (`hyperdeck-integrations`), Desktop Settings, and the new Tauri companion app—from live session/approval control to real-time voice conversation.

- **OpenClaw Session Tracking & Settings** (`crates/hyperdeck-integrations/src/sessions.rs`, `crates/hyperdeck-core/src/config.rs`, `crates/hyperdeck-server/assets/settings.html`):
  - Add `OpenClawConfig` (`sessions`, `shareSessionTitles`, `phoneApprovals`, optional remote Gateway URL/token) and a **Settings > AI > OpenClaw** card.
  - Read active & recent OpenClaw sessions via Gateway WebSocket RPC (`sessions.list` / `status`), with local SQLite fallback (`~/.openclaw/state/openclaw.sqlite` and `~/.openclaw/agents/*/agent/openclaw-agent.sqlite`).
- **Phone Approvals (`Allow` / `Always` / `Deny`)** (`crates/hyperdeck-integrations/src/approvals.rs`):
  - Subscribe/poll OpenClaw pending `exec`, `plugin`, and `system-agent` approval requests and surface them via HyperDeck's native `/api/approvals` phone prompt and `Approval` widget.
- **Hooks & Quick Actions**:
  - Map OpenClaw events to `/api/notify` and `/api/push/<key>`, and ship shortcut templates for `openclaw agent`, `openclaw message send`, and `openclaw cron`.
- **Realtime Voice Talk (OpenClaw + Tauri App)**:
  - **Turn-based voice**: pair this Mac's OpenClaw device identity (`operator.read`, `operator.approvals`, agent invocation), add an OpenClaw target mode on `dictate` / `POST /api/dictate` (`crates/hyperdeck-macos/src/dictation.rs`, `routes_macos.rs`), and stream macOS TTS replies over `GET /api/controls/listen` (`routes_extras.rs`).
  - **Phone microphone bridge (`PhoneMic`)**: replace the Windows-only `PhoneMic` stub (`crates/hyperdeck-extras/src/console.rs`) with live audio streaming from the Tauri companion app (or `scrcpy-server`) into a macOS virtual audio input device (such as BlackHole).
  - **Full-duplex live voice**: add a bidirectional `PCM`/`Opus` WebSocket channel with Voice Activity Detection (VAD) and barge-in interruption, paired with a dedicated Live Voice widget in `www/`.

---

## Phase 2.5 — Voice Avatar Companion

The OpenClaw Voice widget's character, with its character and background as independent, swappable layers.

> **Status: shipped** (`cf634aa`, `df973dd`, `33e338c`):
> - the painted "Lavender" character and three backgrounds
> - rigged 3D VRM characters with blinking, lip-sync, sleep and wake, hair physics, and thinking and working poses with effects
> - Mac Settings › Voice avatar for importing `.vrm` models and background pictures, with per-model zoom, height and brightness
> - Android WebView crash hardening for WebGL
>
> See `ACHIEVEMENTS.md` #10–#11.

- **Personal characters:**
  - Build your own character in VRoid Studio following `art/voice-avatar/VROID_GUIDE.md`, with 2048 px textures, VRM 1.0 and an author licence set, then import it in Mac Settings.
  - Allow **painted character packs** (portrait plus eye and mouth variants, built by `scripts/build-voice-avatar.py`) to be imported in Mac Settings too, not only bundled.
- **Richer motion:**
  - Play **VRM animation clips (`.vrma`)** for idle variety, greetings, nods and gestures, on top of today's procedural poses.
  - **Emotion from the reply:** map the assistant's text (or a gateway hint) to the `happy`, `sad`, `surprised` and `angry` expressions while speaking.
  - Phoneme-accurate lip-sync from TTS timing data where the provider exposes it.
  - Optional **Live2D Cubism** character type for 2D rigs (needs a Cubism model and the SDK licence).
- **Per-device avatars:** a different character or background per phone or tablet, alongside today's per-device pages.
- **Quality and performance:**
  - Desktop browser and Mac panel checks of the 3D path.
  - Frame-time and GPU-memory profiling on low-end Android GPUs, with an adaptive quality tier (resolution, texture cap, frame rate).
  - Remove or gate the developer `canvas.__ocDebug()` hook before public release.

---

## Phase 3 — iOS / iPadOS App & Apple Continuity (`HyperDeck iOS`)

Extend the Phase 1 Tauri v2 project to **iOS / iPadOS** (`tauri ios`) and pair it with Apple-native peer-to-peer Continuity and wired USB support.

- **Tauri iOS Target & Swift Native Plugin**:
  - Reuse the Phase 1 Rust core and `www/` panel bundle on iOS/iPadOS inside Tauri's `WKWebView` shell, leveraging `hyperdeck-server`'s existing `is_ios_app` (`crates/hyperdeck-core/src/security.rs`) and `ios_state_frames` (`crates/hyperdeck-server/src/sse.rs`).
  - Implement a Swift Tauri plugin for `URLSession` ECDSA P-256 certificate-fingerprint pinning (`lan-cert.pfx`, `Authorization: Bearer <token>`, `x-hyperdeck-platform: ios`), `SFSpeechRecognizer` dictation, `AVFoundation` QR scanner, `AVAudioSession` voice capture, `UIImpactFeedbackGenerator` haptics, and `isIdleTimerDisabled` wake-lock.
- **Zero-Router Apple Peer-to-Peer Continuity (`AWDL` / `Network.framework`)**:
  - Advertise `_hyperdeck._tcp` via Bonjour + `NWListener` (`includePeerToPeer = true`) on macOS (`hyperdeck-macos`) and discover via `NWBrowser` on iOS (`Info.plist`: `NSLocalNetworkUsageDescription`, `NSBonjourServices`).
  - Establish direct BLE-discovered, peer-to-peer Wi-Fi (`AWDL`) TLS tunnels—working seamlessly without a shared Wi-Fi router or on isolated guest networks.
- **Wired iOS USB Tunnel (`usbmuxd`)**:
  - Communicate with `/var/run/usbmuxd` on macOS so a docked iPhone/iPad connects over USB-C / Lightning just like `hyperdeck-adb` handles Android over `adb reverse`.
- **Apple Continuity & `WidgetKit` Extras**:
  - `NSUserActivity` Handoff between Mac and iPhone/iPad, plus StandBy / Lock Screen / Dynamic Island Live Activities for active AI approvals and Now Playing.

---

## Phase 4 — HyperDeck Branding, Distribution & Cross-Platform Parity

> **Status: partly shipped.** See `ACHIEVEMENTS.md` #12–#13.
> - **Done:** HyperDeck brand assets; signed Android APK; signed macOS zip and DMG; nightly and versioned releases; the Homebrew cask pipeline (the cask in `prabhat0206/homebrew-tap` is published with the first tag after it, `v0.10.5`); a one-line installer; the LaunchAgent install that survives updates; a native Settings window with macOS glass; first-run setup.
> - **Open:**
>   - **Notarisation** needs an Apple Developer ID; until then the README explains the Gatekeeper step.
>   - The in-app **self-updater** (`post_update_check` / `post_update_apply`).
>   - The menu bar **quick-popover**.
>   - Windows and Linux theme parity.

- **Original HyperDeck Brand Assets**:
  - Design and embed dedicated HyperDeck `.icns` / `.ico` app icons, macOS menu bar glyph, mobile app icons, and favicon (replacing `phonebox.ico` in `crates/hyperdeck-server/assets/` and `scripts/install-macos.sh`).
- **Automated Releases & Self-Updater** (`.github/workflows/release.yml`, `crates/hyperdeck-server/src/routes_core.rs`):
  - Build signed & notarized universal macOS `.dmg` / `.app` archives, signed Android `.apk`, iOS builds, and a Homebrew Cask formula on `v*` tags.
  - Enable `post_update_check` and `post_update_apply` against `prabhat0206/HyperDeck` Releases with SHA-256 verification.
- **macOS Desktop Experience**:
  - Optional AppKit Liquid Glass quick-popover from the menu bar icon showing live connection status, active AI sessions, and quick page-jump without opening the browser.
- **Windows & Linux Theme Parity** (`crates/hyperdeck-server/assets/settings.html`):
  - Extend `GET /api/info` and `settings.html` beyond macOS to adapt to Windows 11 Fluent/Mica registry settings (`AppsUseLightTheme`, `SystemUsesLightTheme`, DWM accent) and Linux XDG Desktop Portal (`org.freedesktop.portal.Settings`).

---

## Next Up — Making HyperDeck Matter to More People

Picked after the install and onboarding work, in this order:

1. **Ship what just merged:**
   - Check the native window by hand: ✕ removes the Dock icon, the traffic lights line up, glass, file pickers.
   - Check first-run setup on a fresh install.
   - Tag `v0.10.5` so Homebrew and DMG users get the native window and setup.
   - Add Gradle caching to the Android CI jobs, which keep failing on Maven Central `429 Too Many Requests` rate limits.
2. **AI approvals hub:**
   - Diff previews on the phone for file-edit approvals, with Approve, Deny, and "allow this session for 10 minutes".
   - An agent wall: one card per running agent (Claude Code, Codex, Cursor, OpenClaw, Warp) with its current step, elapsed time, tokens and cost, a Stop button, and a buzz when one needs you.
   - Quota forecasts on the quota rings.
3. **Realtime voice loose ends:** the open items under Phase 2, then verify 3D-avatar lip-sync end to end.
4. **Meeting mode:** detect Zoom, Meet or Teams and show mute, camera, leave, a timer and the next meeting.
5. **Public demo site:** ✅ shipped at [hyperdeck.site](https://hyperdeck.site): a scroll-story landing page, the real panel running on sample data, a download page fed by the live releases, and a public roadmap (`site/`, deployed by `.github/workflows/pages.yml`).
6. **Ecosystem:** a widget SDK with a template repo, page and theme sharing, and a documented `/api/push` for scripts; later, Windows and Linux agents.
