# HyperDeck Achievements

Log of features, platform integrations, and fixes implemented in **HyperDeck** (`hyperdeck-agent`) so far.

---

## Shipped & Committed

### 1. Ground-Up Native Rust Rewrite (`174cd61`, `9d6a33c`, `f4ef9e7`)
- Replaced the `.NET 10` `PhoneBoxAgent` runtime with a 7-crate Rust workspace (`hyperdeck-core`, `hyperdeck-adb`, `hyperdeck-macos`, `hyperdeck-integrations`, `hyperdeck-bridge`, `hyperdeck-extras`, `hyperdeck-server`) achieving **100% protocol parity** across all 167 HTTP/HTTPS/TLS/SSE/WebSocket routes with the unmodified `PhoneBox-0.10.4.apk` Android app.
- **Native macOS FFI instead of subprocess polling**: Mach `host_statistics64` CPU/RAM, `IOAccelerator` & `AppleSMC` GPU/temperatures, `libproc` process monitoring, CoreAudio volume/mute listeners, `CGEvent` trackpad & keyboard/shortcut automation, `CGSession` lock sync, Darwin `IPPROTO_ICMP` ping, and persistent TCP ADB multiplexer (`127.0.0.1:5037`).
- **Full integration & automation parity**: Discord local IPC (voice, chat, screen share), AI session watchers (Claude, Codex, Grok, Cursor, Pi, Gentle Shell, Antigravity, OpenCode), phone permission approval hooks, GitHub GraphQL & AI quota monitors, clipboard/notification Phone Bridge, OBS WebSocket 5, MQTT 3.1.1, Home Assistant, Docker/Podman, Calendar ICS, RSS/Atom feeds, Photos/Immich, RTSP cameras, Steam/OtherGames, Slack, Stocks/Guba, `RuleEngine`, `ChargeGuard`, and `ControlDeck`.
- **CI & release pipelines**: Automated GitHub Actions macOS CI (`cargo check`, `clippy`, `test`, `x86_64-apple-darwin` cross-check, release binary + `smoke-ci.py`) and release packaging.

### 2. HyperDeck Branding, macOS App Bundle & `SMAppService` (`b073814`)
- Rebranded agent, launchd labels (`com.prabhat.deskbox` / `com.prabhat.deskbox.agent`), and data directories with automatic, non-destructive one-time migration from legacy `~/Library/Application Support/DeskBox/` and `~/Library/Application Support/PhoneBox/` directories into `~/Library/Application Support/HyperDeck/`.
- Packaged `/Applications/HyperDeck.app` (`scripts/install-macos.sh`, rollback script `scripts/rollback-macos.sh`) with code signing, menu bar tray item (`NSStatusBar`), and background agent registration via macOS `SMAppService`.
- Tailored the Settings Web UI for macOS (hiding Windows-only sections on macOS and adapting macOS hints/paths).

### 3. Zero-Config Bundled macOS Now Playing (`87664de`)
- Vendored `ungive/mediaremote-adapter` (`third_party/mediaremote-adapter/`), added universal `arm64;x86_64` build script (`scripts/build-mediaremote-adapter.sh`), and bundled `MediaRemoteAdapter.framework` + `mediaremote-adapter.pl` directly inside `HyperDeck.app` (no Homebrew/external `media-control` install required).
- Updated `MediaMonitor` (`crates/hyperdeck-integrations/src/media.rs`) for camelCase JSON fields, `parentApplicationBundleIdentifier` attribution (e.g. YouTube/Chrome/Spotify), Play/Pause/`SkipForward`/`SkipBackward` (`±15s`) commands, and microsecond `seek`.
- Fixed a `ControlDeck::focus_gate` re-entrancy deadlock on `POST /api/media/{action}` when coordinating radio playback and media focus.

### 4. Warp Sessions, Audio Input/Output Switching & macOS Dock Control (`577567a`, `8b874ca`)
- **Warp coding tool sessions** (`crates/hyperdeck-integrations/src/sessions.rs`, `tool_process.rs`, `config.rs`, `settings.html`):
  - Added `WarpConfig` (`sessions`, `shareSessionTitles`, `includeCloudRuns`) and a **Warp sessions** Settings card.
  - Reads local Warp turns from `warp.sqlite` (`-readonly -json`) and enriches runs asynchronously with `oz run list --output-format json` token counts and status (`busy` / `waiting` / `idle` / `failed` / `stopped`), with title redaction when `shareSessionTitles` is off.
- **macOS audio input & output device selection** (`crates/hyperdeck-macos/src/audio.rs`, `crates/hyperdeck-extras/src/control_deck.rs`, `routes_extras.rs`):
  - Filtered CoreAudio devices strictly by `INPUT` / `OUTPUT` stream direction and synced `DEFAULT_SYSTEM_OUTPUT` on output switches with immediate snapshot refresh.
  - Added CoreAudio per-device volume & mute readers/writers for both inputs and outputs.
  - Added `in:`/`out:` dual-stream UID disambiguation and populated `input:0..=2` & `output:0..=2` role defaults so `PhoneBox-0.10.4.apk`'s unmodified `audio-inputs` and `audio-outputs` widgets switch and highlight devices cleanly.
- **Native macOS Dock control** (`crates/hyperdeck-macos/src/dock.rs`, `dock_shim.m`, `apps.rs`, `shortcuts.rs`, `control_deck.rs`, `routes_macos.rs`):
  - Added Objective-C AppKit Dock reader (`com.apple.dock.plist` pinned tiles + `NSWorkspace.runningApplications` including Finder), app `focus`/`open`/`hide`/`unhide`/`quit`, `System Events` Dock toggles (`autohide`, `magnification`, `edge`), `builtin:dock-autohide`, and `/api/dock` + `/api/dock/{action}` endpoints.
  - Bridged live macOS Dock apps (`Active`/`Running`/`Hidden`/`Pinned`) and `Auto-hide Dock` / `Dock zoom` toggles into `ControlDeck` as `app-dock` actions so `PhoneBox-0.10.4.apk` renders and controls the Dock natively with zero black screen, plus automatic `mac-dock` -> `app-dock` migration and running-app focusing in `AppCatalog`.

### 5. macOS Native Theme Sync, Liquid Glass Settings UI & Studio Redesign (`ed9f1ae`)
- **Native macOS appearance & accent detection** (`crates/hyperdeck-macos/src/theme_shim.m`, `theme.rs`, `crates/hyperdeck-server/src/routes_core.rs`):
  - Queries live macOS `AppleInterfaceStyle`, `AppleAccentColor` (including Graphite `-1` and Multicolor), `NSColor.controlAccentColor` in sRGB hex, WCAG foreground contrast ink, and `NSWorkspace.accessibilityDisplayShouldReduceTransparency`.
  - Exposes `"macosTheme"` on `GET /api/info` exclusively under `#[cfg(target_os = "macos")]` (omitted on Windows and Linux), updating automatically every 5s without restarting the agent.
- **macOS-only Liquid Glass design system** (`crates/hyperdeck-server/assets/settings.html`):
  - Strictly gated to `osName === 'macos'` (Windows and Linux remain on standard CSS variables with the switcher hidden).
  - Applies layered translucent glass cards, sticky frosted header, floating glass sidebar, subtle accent-tinted ambient radial aura, specular top edges, squircle card radii, capsule pills, Graphite slate-silver calibration, automatic Reduced Transparency fallback, and a toolbar `Auto / Light / Dark` + `Glass / Solid` switcher.
- **Ergonomic Settings studio workflow** (`crates/hyperdeck-server/assets/settings.html`):
  - Added a lightweight live status strip (AI session count, rules status with quick Pause/Resume, and Now Playing badge when active).
  - Made the navigation sidebar collapsible both **feature-wise** (accordion feature groups collapsed by default with item counts, persisting expand/collapse state and auto-expanding on search or route navigation) and as a whole sidebar via `#navToggleBtn` in the header.
  - Redesigned the `Pages` editor with a single-row horizontal drag-to-reorder page switcher strip above symmetric, edge-aligned Liquid Glass Studio (`#peHead` + `#stage`) and `Inspector` (`#peRest`) cards, a single **`Add a widget`** button on `.stage-bar`, and an Apple-style **Widget Gallery popup sheet** (`#widgetGallery`) with category sidebar, live search, proportional miniature widget preview blocks, and click-empty-cell targeting.
  - Added Shortcuts search filter (`#deckSearch`) and `⌘K` / `/` settings search shortcut.

### 6. macOS Menu Bar Run Loop & Memory/Allocation Optimization
- **Native `-[NSApplication run]` menu bar loop** (`crates/hyperdeck-macos/src/menubar_shim.m`, `menubar.rs`, `crates/hyperdeck-server/src/main.rs`):
  - Replaced the manual `0.5s` `nextEventMatchingMask:` polling loop in `pb_menubar_run` with standard `-[NSApplication run]` driven by a coalesced 1s `NSTimer` (`tolerance: 0.25`) on `NSRunLoopCommonModes`, added thread-safe `pb_menubar_stop()` (`dispatch_async` + `NSEventTypeApplicationDefined` wake-up) wired to `shutdown_notify` for instant shutdown, and fixed Objective-C MRC retain/release lifecycles.
- **Zero-clone `ConfigStore::get_arc()` & polling allocation reduction** (`crates/hyperdeck-core/src/config.rs`, `crates/hyperdeck-macos/src/system.rs`, `dock.rs`, `apps.rs`, `privacy.rs`, `crates/hyperdeck-extras/src/rule_engine.rs`, `crates/hyperdeck-integrations/src/sessions.rs`):
  - Stored `Arc<AgentConfig>` inside `ConfigStore` with a read-lock `get_arc()` fast path, switched hot 1–2 Hz loops (`RuleEngine`, `SystemMonitor`, `SessionMonitor`, `PrivacyMonitor`, session lock monitor) away from full `AgentConfig` cloning, cached serialized `RuleEngine` rule keys, `SystemMonitor` disk/GPU JSON values, `com.apple.dock.plist` pinned tiles by `(path, mtime, len)`, `AppCatalog::ensure_known_apps` read-checks, and reusable `iflist2` NIC buffers.
- **Native macOS `libmalloc` magazine purging** (`crates/hyperdeck-macos/src/menubar_shim.m`, `lib.rs`, `crates/hyperdeck-server/src/main.rs`):
  - Exposed `purge_unused_memory()` (`malloc_zone_pressure_relief(NULL, 0)`) and scheduled periodic 60s dirty-page relief to keep `Malloc Small` fragmentation minimal.

---

## Documentation
- `ROADMAP.md`: Planned phases for Realtime Voice Talk with OpenClaw, OpenClaw sessions & phone approvals, deferred companion APK icon/widget updates, and Windows/Linux OS theme parity.
- `ACHEIVE.md`: Living log of HyperDeck features implemented to date.
