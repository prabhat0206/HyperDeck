# HyperDeck Application Roadmap

Product and engineering roadmap for **HyperDeck** (`prabhat0206/HyperDeck`), sequenced from building a new **Tauri** companion app based on the existing PhoneBox APK, integrating **OpenClaw**, expanding to **iOS** with Apple Continuity, and polishing branding and distribution.

---

## Phase 1 — New Tauri Companion Project (Based on Existing `PhoneBox` APK)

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

- **Original HyperDeck Brand Assets**:
  - Design and embed dedicated HyperDeck `.icns` / `.ico` app icons, macOS menu bar glyph, mobile app icons, and favicon (replacing `phonebox.ico` in `crates/hyperdeck-server/assets/` and `scripts/install-macos.sh`).
- **Automated Releases & Self-Updater** (`.github/workflows/release.yml`, `crates/hyperdeck-server/src/routes_core.rs`):
  - Build signed & notarized universal macOS `.dmg` / `.app` archives, signed Android `.apk`, iOS builds, and a Homebrew Cask formula on `v*` tags.
  - Enable `post_update_check` and `post_update_apply` against `prabhat0206/HyperDeck` Releases with SHA-256 verification.
- **macOS Desktop Experience**:
  - Optional AppKit Liquid Glass quick-popover from the menu bar icon showing live connection status, active AI sessions, and quick page-jump without opening the browser.
- **Windows & Linux Theme Parity** (`crates/hyperdeck-server/assets/settings.html`):
  - Extend `GET /api/info` and `settings.html` beyond macOS to adapt to Windows 11 Fluent/Mica registry settings (`AppsUseLightTheme`, `SystemUsesLightTheme`, DWM accent) and Linux XDG Desktop Portal (`org.freedesktop.portal.Settings`).
