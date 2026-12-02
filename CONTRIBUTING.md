# Contributing to HyperDeck

Thanks for helping improve **HyperDeck**! HyperDeck is a native Rust rewrite of the [PhoneBox](https://github.com/ersinkoc/phonebox) desktop agent for macOS, maintained by **Prabhat Ranjan**. Because the agent runs persistently on a user's Mac, executes configured shortcuts, and exposes local/USB/Wi-Fi HTTP, SSE, and WebSocket endpoints, security, memory efficiency, and wire compatibility with the `PhoneBox` Android app (`0.10.4`) are top priorities.

## Before You Start

- **Small bug fixes, docs, or tests**: open a pull request directly.
- **New features, widgets, or protocol changes**: open an issue first describing the user-facing behavior and any security or privacy implications.
- **Keep pull requests focused**: separate unrelated refactors or dependency bumps from feature work or bug fixes.

## Workspace Layout

| Crate | Scope |
|---|---|
| `crates/hyperdeck-core` | Config schema/JSONC parsing/persistence, `PushStore`, `StateFrameCache`, ECDSA P-256 certificates, QR pairing, `RequestGate` policy |
| `crates/hyperdeck-adb` | Persistent `127.0.0.1:5037` ADB socket multiplexer (`host:track-devices`, `reverse:forward`, `UsbKey` sync, stay-awake) |
| `crates/hyperdeck-macos` | Native macOS FFI (`Mach`, `IOKit`/`AppleSMC`, `CoreAudio`, `CoreGraphics`, `libproc`, `NSPasteboard`, `AppKit` menu bar) |
| `crates/hyperdeck-integrations` | Discord Unix IPC, AI session/quota/GitHub monitors, AI approval hooks, `MediaMonitor`, Spotify PKCE, Plex |
| `crates/hyperdeck-bridge` | Clipboard bridge, `BridgeStream` (`Last-Event-ID` SSE), OTP detection, `UNUserNotificationCenter` notifier helper |
| `crates/hyperdeck-extras` | `RuleEngine`, `ChargeGuard`, `ControlDeck`, OBS WS5, MQTT 3.1.1, Home Assistant, Docker, Calendar, Feeds, Photos, Cameras, Steam, Slack, Batteries, Stocks |
| `crates/hyperdeck-server` | `tokio` + `axum` + `rustls` server, embedded `settings.html` and `www/` assets, route handlers, CLI entry point |

## Security & Privacy Rules

1. **Preserve listener boundaries (`crates/hyperdeck-core/src/security.rs`, `crates/hyperdeck-server/src/gate.rs`)**:
   - Local HTTP (`127.0.0.1:8765`) enforces loopback `Host`, same-origin CORS/`Sec-Fetch-Site` rules, and blocks phone bridge endpoints (`/api/bridge/clipboard`, `/api/bridge/notification`, `/api/bridge/stream`).
   - USB (`adb reverse`) requires a valid `UsbLink` bearer token and empty `Origin`.
   - Wi-Fi (`:8766`) exposes only endpoints explicitly listed in `allowed_over_lan`. Adding a new route to `allowed_over_lan` requires justification in the PR description.
2. **Phones send IDs, never arbitrary commands or URLs**:
   - Shortcuts, commands, feeds, calendars, Home Assistant entities, and MQTT actions are configured on the Mac and invoked by ID.
   - Computer-controlling actions (process kill, app launch, dictation, camera, OBS, Docker, MQTT actions, power controls) must check the active page's widget option (`control`, `allowKill`, `allowLaunch`) on each request.
3. **Never leak secrets**:
   - Tokens, API keys (`steam.apiKey`, `slack.token`, `mqtt.password`), calendar/feed URLs, and raw commands must never appear in `AgentConfig::to_public` (`/api/config`) or agent logs.
   - Keep `steam.apiKey` redacted from non-same-origin fetches and keep `mqtt.password` / `slack.token` write-only (`passwordSet` / `tokenSet`).
4. **Safe subprocess & network handling**:
   - Spawn external tools using explicit program paths and argument arrays (`Command::new` / `.args`), never through shell string interpolation with untrusted input.
   - Enforce request body size limits, SSRF public-IP checks (`is_public_ip`) for user-configured outbound fetches where applicable, and zero-DTD parsing for XML/SVG/RSS inputs.

## Performance & macOS Native Guidelines

- **Avoid steady-state subprocess forks**: Prefer `Mach`, `IOKit`, `CoreAudio`, `CoreGraphics`, `libproc`, and persistent sockets over spawning CLI tools (`ioreg`, `vm_stat`, `adb`, `osascript`) in background loops.
- **Keep the Tokio runtime responsive**: Offload blocking FFI or disk operations with `tokio::task::spawn_blocking` when appropriate, and guard AppKit/`NSPasteboard` calls behind Objective-C `@try/@catch` boundaries (`crates/hyperdeck-macos/src/*.m`).
- **Keep wire compatibility**: Response shapes and camelCase JSON field names must remain compatible with `PhoneBox-0.10.4.apk` and embedded `crates/hyperdeck-server/assets/settings.html` + `www/`.

## Running Checks & Tests Locally

Before opening a pull request, run:

```sh
RUSTFLAGS="-D warnings" cargo check --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked
cargo test --workspace --locked
cargo build --release --locked
python3 scripts/smoke-ci.py target/release/hyperdeck
```

### Writing Tests

- Tests must be deterministic and isolated: use temporary directories (`std::env::temp_dir()`) and ephemeral OS-assigned ports (`:0`), never the user's live `~/Library/Application Support/HyperDeck/config.json` or port `8765`.
- Use mock trait implementations (`TextPasteboard`, `MacNotifier`, `IdleSecondsProvider`) so test runs never touch the system clipboard or pop desktop notification banners.
- Regression fixes should include a test that fails without the fix.

## Pull Requests & Licensing

- Write code, comments, UI strings, and commit messages in clear English.
- AI-assisted contributions are welcome; contributors are responsible for reviewing their diff, verifying tests, and ensuring the PR description accurately reflects the changes.
- By contributing to HyperDeck, you agree that your contributions are licensed under the [MIT License](LICENSE).
