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

### 6. macOS Menu Bar Run Loop & Memory/Allocation Optimization (`7a8f7ab`)
- **Native `-[NSApplication run]` menu bar loop** (`crates/hyperdeck-macos/src/menubar_shim.m`, `menubar.rs`, `crates/hyperdeck-server/src/main.rs`):
  - Replaced the manual `0.5s` `nextEventMatchingMask:` polling loop in `pb_menubar_run` with standard `-[NSApplication run]` driven by a coalesced 1s `NSTimer` (`tolerance: 0.25`) on `NSRunLoopCommonModes`, added thread-safe `pb_menubar_stop()` (`dispatch_async` + `NSEventTypeApplicationDefined` wake-up) wired to `shutdown_notify` for instant shutdown, and fixed Objective-C MRC retain/release lifecycles.
- **Zero-clone `ConfigStore::get_arc()` & polling allocation reduction** (`crates/hyperdeck-core/src/config.rs`, `crates/hyperdeck-macos/src/system.rs`, `dock.rs`, `apps.rs`, `privacy.rs`, `crates/hyperdeck-extras/src/rule_engine.rs`, `crates/hyperdeck-integrations/src/sessions.rs`):
  - Stored `Arc<AgentConfig>` inside `ConfigStore` with a read-lock `get_arc()` fast path, switched hot 1–2 Hz loops (`RuleEngine`, `SystemMonitor`, `SessionMonitor`, `PrivacyMonitor`, session lock monitor) away from full `AgentConfig` cloning, cached serialized `RuleEngine` rule keys, `SystemMonitor` disk/GPU JSON values, `com.apple.dock.plist` pinned tiles by `(path, mtime, len)`, `AppCatalog::ensure_known_apps` read-checks, and reusable `iflist2` NIC buffers.
- **Native macOS `libmalloc` magazine purging** (`crates/hyperdeck-macos/src/menubar_shim.m`, `lib.rs`, `crates/hyperdeck-server/src/main.rs`):
  - Exposed `purge_unused_memory()` (`malloc_zone_pressure_relief(NULL, 0)`) and scheduled periodic 60s dirty-page relief to keep `Malloc Small` fragmentation minimal.

### 7. DeskBox → HyperDeck Rename (`3f39cff`)
- Renamed the workspace crates (`deskbox-*` → `hyperdeck-*`), binary, macOS bundle, `SMAppService` and notifier identifiers (`com.prabhat.hyperdeck*`, `HyperDeckNotifier`), CI workflows, scripts and docs.
- `AppPaths` now stores data under `~/Library/Application Support/HyperDeck/` and migrates non-destructively from `DeskBox` or `PhoneBox`.
- Kept the `x-phonebox-*` and `x-deskbox-*` wire headers working alongside `x-hyperdeck-*`, so older phone builds still connect.

### 8. Tauri v2 Android Companion App & Brand Assets (`431753c`)
- New `apps/hyperdeck-mobile` Tauri v2 app (`com.prabhat.hyperdeck.panel`): a Rust core with pinned TLS, SSE, WebSocket, pairing and Wake-on-LAN, plus a Kotlin native plugin and services. It wraps the shared `www/` panel.
- Both the new and the legacy package are discovered over ADB, with self-hosted APK pairing and install routes on the Mac.
- HyperDeck SVG, PNG and ICO brand assets across desktop, web UI and mobile icons; Android APK build and release jobs in GitHub Actions.
- Warp session titles and working directories are parsed from `agent_conversations.summary`.

### 9. OpenClaw Gateway Integration & Realtime Voice Talk (`cb28157`, `2517d4a`, `9c9a7ec`)
- **Gateway client:** a WebSocket v4 client with Ed25519 device auth and auto-discovery from `~/.openclaw/openclaw.json`. It covers OpenClaw sessions, transcripts, cron and exec/plugin approvals, with a **Settings › OpenClaw** card.
- **Realtime Voice Talk:**
  - Full-duplex relay through `talk.session.*`, with turn-based STT → chat → TTS and transcription-only fallbacks.
  - CoreAudio playback on the Mac, and the PhoneMic bridge.
  - The OpenClaw Voice widget, with Android native voice and mic relays.
- **Typed prompts during realtime voice:** `talk.session.steer` only steers an agent run that's already going. A typed prompt now gets a spoken reply when steering reports `no_active_run`, when it's rejected before `session.ready`, or when there's no live relay. The gateway's no-op `openclaw_agent_control` progress echo no longer leaves the widget on "Working", and the reply wait is extended to the consult timeout.
- **Android session state and playback levels:**
  - An idle status after the session is confirmed now surfaces as `session.closed`, so a restarted Mac no longer leaves the phone stuck on "Listening".
  - Playback RMS from `AudioTrack` streams as throttled `voice.level` events, so lip-sync follows the audio actually playing.

### 10. Painted Anime Avatar with Separate Character & Background Layers (`cf634aa`)
- **Card and character:** the OpenClaw Voice widget fills the whole card with a painted character ("Lavender"). Feathered eye and mouth patches cut from pixel-aligned variants of the painting crossfade for blinking, sleep, smiles, and lip-sync driven by audio level and reply vowels.
- **States:** she sleeps when idle, wakes on Start and drifts back to sleep on Stop.
- **Layout:** controls float on glass, and the framing adapts to any widget size (wide, tall, short and tiny cards).
- **Layers:** the character and the background (Sakura, Twilight, Plain) are independent layers. `scripts/build-voice-avatar.py` rebuilds the assets from `art/voice-avatar/` (anime matting with `rembg isnet-anime`, character painted out of the sakura backdrop).
- **Performance:** `voice.level` events take a fast path instead of full widget re-renders.

### 11. Mac Settings Avatar Imports & Rigged 3D VRM Characters (`df973dd`, `33e338c`)
- **Mac Settings › Voice avatar:**
  - Pick the avatar style, character and background.
  - Import `.vrm` models and background pictures. Files are validated (glTF + VRM humanoid; JPEG/PNG/WEBP by magic bytes) and stored by content-derived id under `<config>/avatars`.
  - Rename, delete, and tune each model's zoom, height and brightness.
  - Choices live in the `voiceAvatar` config section and reach the phone live with the panel config. The phone downloads imported models once through read-only `/api/avatar/*` routes and caches them.
  - The widget's own avatar pickers and widget options are removed.
- **3D VRM characters (three.js + three-vrm, vendored and loaded on demand):**
  - Blinking, smiles, `aa`/`oh` lip-sync, sleep and wake, head motion and spring-bone hair physics.
  - **Thinking** raises a hand to the chin under a pulsing thought bubble; **working** types at a holographic panel. Arms are aimed by direction, so the poses hold on any VRM.
- **Android WebView stability:**
  - Detaching or freeing a live WebGL canvas crashed the compositor's `RenderThread`, which showed up as white flashes and garbage, then a segfault. Settings now cover the character instead of removing it, canvases are hidden, parked and freed over two frames, textures over 1024 px are downscaled on phones (one VRoid export fell from about 259 MB to about 70 MB of GPU memory), and a lost context rebuilds the 3D character or falls back to the painted one.
- **Bundled characters and guide:** the built-in painted character is "Lavender"; pixiv's freely licensed VRM sample ships as a placeholder 3D character; `art/voice-avatar/VROID_GUIDE.md` explains how to make your own in VRoid Studio.

### 12. Signed Releases, Homebrew Cask & LaunchAgent Install (`cf22bfb`, `8a98145`, `8f17b76`, `547d5b6`, `43c4114`, `65016cf`, `cd69a96`, `c05181a`, `a117ff0`, `42a93df`)
- **Release signing:** the Android release APK is signed from a keystore (`keystore.properties` or `ANDROID_KEYSTORE_*` secrets), and macOS builds are signed with a code-signing identity imported in CI. CI and release workflows are hardened, the x86_64 macOS release build is dropped, and Android host tests get their Linux dependencies.
- **Release channels:** pushes to `main` refresh a single **nightly** pre-release; only `v*` tags (matching `Cargo.toml` and `package.json`) publish versioned releases. macOS ships `HyperDeck.app` as a signed **zip and DMG**, and tagged releases update `prabhat0206/homebrew-tap`.
- **Homebrew cask and installer:** `brew install --cask hyperdeck`, plus a checksum-verified one-line installer (`scripts/install.sh`, with `--uninstall`). A CI job installs and uninstalls the cask from each fresh build before anything is published. The cask only clears quarantine and asks the user to open HyperDeck once, since Homebrew's sandbox can neither load LaunchAgents nor open apps.
- **LaunchAgent instead of SMAppService:** without an Apple Team ID, macOS pinned the `SMAppService` login item to the first build's code hash, so every update left the agent unable to start (exit 78). The agent is now a per-user LaunchAgent in `~/Library/LaunchAgents` that starts the binary by path. Opening `HyperDeck.app` from Applications installs or starts it and opens Settings; `hyperdeck --setup-agent` (re)installs it. Old registrations are migrated away, and `scripts/package-macos.sh` builds and signs the app for both local installs and CI.

### 13. Native Settings Window, macOS Glass & First-Run Setup (`8c0d755`, `3997143`, `aa31ed7`, `5946efb`, PR #1)
- **Native Settings window:** `HyperDeck.app` bundles a small Tauri v2 helper, `Contents/Helpers/HyperDeck Settings.app` (`apps/hyperdeck-desktop`, about 4.5 MB), that shows the agent's own Settings page instead of a browser tab.
  - HyperDeck has a Dock icon only while the window is open. Closing it (✕, ⌘W, ⌘Q) quits only the helper, so the agent keeps running behind its menu bar icon.
  - "Open Settings" and Finder launches go through LaunchServices, which focuses an open window instead of starting a second one. Dev builds fall back to the browser.
  - When the agent isn't running, a startup screen starts it with `--setup-agent` and points to Login Items if macOS needs approval.
- **macOS look:** real window vibrancy behind a transparent page; Settings drops its painted Liquid Glass backdrop for it when its appearance matches the system's. The page header is the window's unified title bar (traffic lights inside, drag to move, double-click to zoom); a capability lets only the local Settings origin start dragging or zoom the window. Outside links open in the default browser.
- **First-run setup:** a fresh install opens Settings on a short setup.
  1. Welcome.
  2. Connect the phone: a live USB status with the phone-app installer, or Wi-Fi pairing, which turns pairing on and restarts the agent when needed.
  3. Pick a starter page: templates with previews and a recommendation from what's running; the chosen page goes first, so the phone opens on it.
  4. Done.
  - The `onboarded` setting records it. A missing key reads as true, so existing installs never see it. Advanced › "Run setup again" and `?setup=1` reopen it.
- **Packaging and CI:** `package-macos.sh --settings-bin` builds and signs the nested bundle; the installer, release workflow (zip, DMG, cask) and CI build, lint and test the helper; the cask smoke test checks it is signed, opens on first launch, and that closing it leaves the agent running.

---

## Documentation
- `ROADMAP.md`: Phase status (companion app, OpenClaw and releases shipped), the voice avatar companion track, iOS, branding/distribution, and what is next.
- `art/voice-avatar/VROID_GUIDE.md`: Making a custom 3D VRM character in VRoid Studio and importing it in Mac Settings.
- `ACHIEVEMENTS.md`: Living log of HyperDeck features implemented to date.
