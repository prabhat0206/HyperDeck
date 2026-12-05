<p align="center">
  <img src="crates/hyperdeck-server/assets/hyperdeck-icon.png" width="112" height="112" alt="HyperDeck logo" />
</p>

<h1 align="center">HyperDeck</h1>

<p align="center">
  <a href="https://github.com/prabhat0206/HyperDeck/actions/workflows/ci.yml"><img src="https://github.com/prabhat0206/HyperDeck/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
</p>

<p align="center">
  <a href="https://prabhat0206.github.io/HyperDeck/"><b>Website</b></a> ·
  <a href="https://prabhat0206.github.io/HyperDeck/demo/"><b>Live demo</b></a> ·
  <a href="#install"><b>Install</b></a> ·
  <a href="ROADMAP.md"><b>Roadmap</b></a> ·
  <a href="ACHIEVEMENTS.md"><b>What's shipped</b></a> ·
  <a href="https://github.com/prabhat0206/HyperDeck/releases"><b>Releases</b></a> ·
  <a href="CONTRIBUTING.md"><b>Contributing</b></a>
</p>

**HyperDeck** is a native **Rust rewrite** of the [PhoneBox](https://github.com/ersinkoc/phonebox) desktop agent for macOS, maintained by **Prabhat Ranjan**.

It implements full HTTP, HTTPS/TLS, SSE, WebSocket, and ADB wire compatibility with the unmodified `PhoneBox` Android companion app (`0.10.4`), replacing the `.NET 10` CLR runtime and frequent subprocess forks with native macOS FFI (`Mach`, `IOKit`, `CoreAudio`, `CoreGraphics`, `libproc`, `NSPasteboard`, `UNUserNotificationCenter`) and persistent sockets.

## Project status

- **Shipped:** the native Rust macOS agent; the Tauri Android companion app; OpenClaw sessions, approvals and full-duplex Realtime Voice Talk with a painted or 3D (VRM) voice avatar; signed releases with a Homebrew cask, DMG and one-line installer; and a native Settings window with macOS glass and a first-run setup. Details and commits are in [ACHIEVEMENTS.md](ACHIEVEMENTS.md).
- **Next:** an AI approvals hub (diff previews, an agent wall, quota forecasts), realtime voice fixes, a meeting mode, a public demo, and a widget SDK. Then iOS/iPadOS and Windows/Linux. See [ROADMAP.md](ROADMAP.md).

## Highlights

- **Low, bounded physical memory footprint**: **~21 MB** `phys_footprint` (`20.7 MB` peak, `0` leaks) on Apple Silicon for the full `HyperDeck.app` bundle vs **117 MB** (127 MB peak) for the original `.NET 10` agent.
- **Zero steady-state `fork()`/`exec` & low-churn polling**: Uses Mach `host_statistics64`, `IOAccelerator`/`AppleSMC`, `libproc`, Darwin `IPPROTO_ICMP` `SOCK_DGRAM`, CoreAudio property listeners, `ConfigStore::get_arc()` zero-clone reads, cached Dock plist / telemetry JSON state, native `libmalloc` zone pressure relief (`malloc_zone_pressure_relief`), and a persistent TCP client to ADB (`127.0.0.1:5037`).
- **<1% idle/streaming CPU & compact binary**: Stripped LTO release binary with `0.9%` CPU during live `1 Hz` SSE panel streaming and a clean `-[NSApplication run]` + coalesced `NSTimer` AppKit menu bar loop with instant main-queue shutdown wake-up.
- **macOS Liquid Glass Settings UI & Native Theme Sync**: Live macOS appearance (`Light` / `Dark`), system accent color (including Graphite), and Reduce Transparency detection on `GET /api/info` powering a macOS-only Liquid Glass studio (`settings.html`) with feature-wise collapsible sidebar groups and an Apple-style Widget Gallery popup.
- **Full parity across all 167 upstream `(method, path)` routes**:
  - **Core & Security**: `ConfigStore` (`Arc<AgentConfig>` read-lock fast path, `0600` permissions, JSONC support, `X-Config-Version` conflict checks, secret redaction), `PushStore` (`data.json` persistence + 50-event ring buffer), ECDSA P-256 `lan-cert.pfx` pairing/TLS pinning, and `RequestGate` across Local HTTP (`:8765`), USB HTTPS (`adb reverse`), and optional Wi-Fi HTTPS (`:8766`).
  - **macOS Native**: Apple Silicon CPU/GPU/temp telemetry, CoreAudio input/output volume & `in:`/`out:` device switching, AppKit Dock control (`app-dock`), `libproc` process manager, `.app` icon catalog, `CGEvent` trackpad gestures & keyboard/shortcut runner, dictation, and `CGSession` lock sync.
  - **AI & Developer Integrations**: Discord Unix IPC voice/chat/screen-share, AI session watchers (`Claude`, `Codex`, `Grok`, `Cursor`, `Pi`, `GentleShell`, `Antigravity`, `OpenCode`, `Warp`), quota & GitHub GraphQL monitors, interactive phone approval hooks (`Claude`, `Codex`, `Cursor`, `WorkBuddy`, `Pi`), bundled `MediaRemoteAdapter.framework` Now Playing (`MediaMonitor`) + LRCLIB lyrics + Spotify PKCE + Plex.
  - **Bridge, Control Deck & Widget Backends**: Clipboard sync SSE + OTP-extracting macOS notifications, `RuleEngine` (`WhileActive` undo, sustain/cooldown), `ChargeGuard`, OBS WebSocket 5, MQTT 3.1.1 over TCP/TLS/WebSocket, Home Assistant, Docker/Podman, Calendar ICS, RSS/Atom feeds, Photos/Immich, RTSP cameras, Steam/OtherGames, Slack, Device Batteries, and Stocks/Guba.
  - **Menu Bar & Launchd Agent**: Automatic AppKit `NSStatusBar` tray icon inside `HyperDeck.app` (`--menu-bar` / `--no-menu-bar` overrides) with `SMAppService` background agent management.

## macOS Runtime & Memory Architecture

- **AppKit Run Loop (`crates/hyperdeck-macos/src/menubar_shim.m`)**: `pb_menubar_run` runs standard `-[NSApplication run]` driven by a coalesced 1s `NSTimer` (`tolerance: 0.25`) on `NSRunLoopCommonModes` instead of manual event-loop polling, paired with thread-safe `pb_menubar_stop()` (`dispatch_async` + `NSEventTypeApplicationDefined` wake-up) for instantaneous (`~0.25s`) shutdown and restart.
- **Zero-Clone Config & Cached Polls (`crates/hyperdeck-core/src/config.rs`, `system.rs`, `dock.rs`, `apps.rs`, `rule_engine.rs`)**: Background 1–2 Hz loops read shared `Arc<AgentConfig>` references via `ConfigStore::get_arc()`, reuse `iflist2` socket buffers, and cache serialized rule keys, disk/GPU JSON payloads, and `com.apple.dock.plist` pinned tiles by `(path, mtime, len)`.
- **Periodic `libmalloc` Purging (`crates/hyperdeck-server/src/main.rs`)**: Calls macOS `malloc_zone_pressure_relief(NULL, 0)` (`purge_unused_memory()`) shortly after startup and every 60s to return unused `Malloc Small` magazine pages cleanly while remaining compatible with Instruments, `leaks`, and `heap`.

## Workspace Architecture

| Crate | Responsibility |
|---|---|
| `hyperdeck-core` | Config schema/persistence, `PushStore`, `StateFrameCache`, ECDSA P-256 certificates, QR pairing, `RequestGate` security |
| `hyperdeck-adb` | Persistent `127.0.0.1:5037` ADB multiplexer, `UsbKeyProvider` key/pin sync, `adb reverse`, wake/stay-awake management |
| `hyperdeck-macos` | Native macOS FFI (`Mach`, `IOKit`/`AppleSMC`, `CoreAudio`, `CoreGraphics`, `libproc`, `NSPasteboard`, `AppKit` menu bar) |
| `hyperdeck-integrations` | Discord local IPC, AI session/quota/GitHub monitors, AI approval hooks, `MediaMonitor`, Spotify PKCE, Plex |
| `hyperdeck-bridge` | Phone clipboard bridge, `BridgeStream` (`Last-Event-ID` SSE), OTP detection, `UNUserNotificationCenter` helper |
| `hyperdeck-extras` | `RuleEngine`, `ChargeGuard`, `ControlDeck`, OBS WS5, MQTT 3.1.1, Home Assistant, Docker, Calendar, Feeds, Photos, Cameras, Steam, Slack, Batteries, Stocks |
| `hyperdeck-server` | `tokio` + `axum` + `rustls` daemon, embedded `settings.html` and `www/` panel assets, SSE/WebSocket handlers, CLI entry point |

## Install

HyperDeck runs on **Apple Silicon Macs with macOS 13 (Ventura) or newer**, plus an Android phone or tablet as the panel.

**Homebrew** (recommended; updates with `brew upgrade`):

```sh
brew install --cask prabhat0206/tap/hyperdeck
open -a HyperDeck   # first launch starts the background agent and opens Settings
```

**One-line installer.** It downloads the latest release, checks it against the release's `SHA256SUMS.txt`, installs `/Applications/HyperDeck.app` and starts it:

```sh
curl -fsSL https://raw.githubusercontent.com/prabhat0206/HyperDeck/main/scripts/install.sh | bash
```

Add `HYPERDECK_VERSION=x.y.z` before `bash` for a specific release, or `HYPERDECK_CHANNEL=nightly` for the latest build of `main`. To remove it: `curl -fsSL …/install.sh | bash -s -- --uninstall` (your settings are kept).

**DMG.** Download `HyperDeck-<version>-macos-arm64.dmg` from [Releases](https://github.com/prabhat0206/HyperDeck/releases) and drag HyperDeck into Applications. The first time you open it, macOS says it can't verify the app. Open **System Settings → Privacy & Security**, scroll down to the HyperDeck message and choose **Open Anyway** (once per version).

Opening HyperDeck sets up its background agent (a LaunchAgent at `~/Library/LaunchAgents/com.prabhat.hyperdeck.agent.plist`), starts it at login, and opens Settings in your browser so you can pair the phone.

**Phone app.** Install `HyperDeck-<version>.apk` from [Releases](https://github.com/prabhat0206/HyperDeck/releases), or track the releases with [Obtainium](https://github.com/ImranR98/Obtainium) for automatic updates. You can also scan the pairing QR code in Settings.

### Why isn't HyperDeck notarized?

Notarization needs a paid Apple Developer account, and HyperDeck is a free, unsponsored open-source project. Instead:
- Each release publishes SHA-256 checksums, and the installer verifies them.
- The app is signed with a stable HyperDeck certificate, so the macOS permissions you grant (Accessibility, Microphone, Automation) carry over between updates.
- The Homebrew cask and the one-line installer download outside the browser, so macOS doesn't block the app on first launch.

### Troubleshooting

- **HyperDeck doesn't start at login:** check that **HyperDeck** is allowed in **System Settings → General → Login Items**, then open HyperDeck from Applications again.
- **Restart the agent:** `launchctl kickstart -k gui/$(id -u)/com.prabhat.hyperdeck.agent`
- **Stop it and remove it from login:** `/Applications/HyperDeck.app/Contents/MacOS/hyperdeck --unregister-agent`

## Build & Run

Prerequisites: macOS (Apple Silicon or Intel), Rust toolchain (`rustc` / `cargo`), and `adb` (`brew install android-platform-tools`).

```sh
# Run the full test suite
cargo test --workspace

# Build the optimized release binary
cargo build --release

# Run locally on default port 8765 (with optional --menu-bar)
./target/release/hyperdeck
```

### Installing as macOS App & Background Agent

The helper scripts in `scripts/` do three things:
- Migrate any existing `~/Library/Application Support/DeskBox/` or `~/Library/Application Support/PhoneBox/` config, certificates and data into `~/Library/Application Support/HyperDeck/`, without changing the originals.
- Package `/Applications/HyperDeck.app` (`scripts/package-macos.sh`) and start its background agent: a LaunchAgent, `com.prabhat.hyperdeck.agent`.
- Keep any original `.NET` `PhoneBoxAgent` and its plist backup intact.

If the "HyperDeck Code Signing" certificate is in your keychain, the app is signed with it. Otherwise it is signed ad hoc.

```sh
# Build, bundle, sign and install HyperDeck.app with its background agent
./scripts/install-macos.sh

# Or install an already-built release binary
./scripts/install-macos.sh --prebuilt

# Instant rollback to original .NET PhoneBoxAgent if present
./scripts/rollback-macos.sh
```

## Upstream Attribution

HyperDeck is a ground-up Rust rewrite of the desktop agent from **[ersinkoc/phonebox](https://github.com/ersinkoc/phonebox)** (MIT License, Copyright (c) 2026 Ersin KOÇ).
The embedded web settings UI, panel widget assets (`crates/hyperdeck-server/assets/`), catalog definitions, and protocol specification originate from the upstream PhoneBox project so that HyperDeck remains a drop-in replacement for the `PhoneBox` Android app.

## Contributing & License

See [CONTRIBUTING.md](CONTRIBUTING.md) for architecture rules, security boundaries, and local check commands.

Maintained by **Prabhat Ranjan** ([github.com/prabhat0206/HyperDeck](https://github.com/prabhat0206/HyperDeck)) under the [MIT License](LICENSE).
