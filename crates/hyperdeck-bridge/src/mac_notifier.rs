use base64::Engine;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

pub const NOTIFIER_SWIFT_SOURCE: &str = include_str!("../assets/notifier.swift");
pub const HYPERDECK_ICO_BYTES: &[u8] = include_bytes!("../../hyperdeck-server/assets/hyperdeck.ico");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifierState {
    NotStarted = 0,
    Preparing = 1,
    Ready = 2,
    NotAllowed = 3,
    Undecided = 4,
    Unavailable = 5,
}

impl NotifierState {
    fn from_usize(v: usize) -> Self {
        match v {
            1 => Self::Preparing,
            2 => Self::Ready,
            3 => Self::NotAllowed,
            4 => Self::Undecided,
            5 => Self::Unavailable,
            _ => Self::NotStarted,
        }
    }
}

pub trait MacNotifier: Send + Sync {
    fn warm(&self) {}
    fn post_async<'a>(
        &'a self,
        title: &'a str,
        subtitle: &'a str,
        body: &'a str,
        icon_png: Option<&'a [u8]>,
        replace_id: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;
}

pub struct NotifierBundle;

impl NotifierBundle {
    pub const BUNDLE_ID: &'static str = "com.prabhat.hyperdeck.notifier";
    pub const BUILD_RECIPE: &'static str =
        "xcrun --sdk macosx swiftc -O; sips iconset 7 sizes; iconutil icns; codesign --force --deep -s -";
    pub const ICONSET_SIZES: [(&'static str, u32); 7] = [
        ("icon_16x16.png", 16),
        ("icon_16x16@2x.png", 32),
        ("icon_32x32.png", 32),
        ("icon_32x32@2x.png", 64),
        ("icon_128x128.png", 128),
        ("icon_128x128@2x.png", 256),
        ("icon_256x256.png", 256),
    ];

    pub fn version(swift_source: &str, icon_png: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(swift_source.as_bytes());
        h.update(b"\0");
        h.update(Self::info_plist("").as_bytes());
        h.update(b"\0");
        h.update(Self::BUILD_RECIPE.as_bytes());
        h.update([0u8]);
        h.update(icon_png);
        let d = h.finalize();
        let mut hex = String::with_capacity(16);
        for b in &d[..8] {
            hex.push_str(&format!("{:02x}", b));
        }
        hex
    }

    pub fn info_plist(version: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>HyperDeckNotifier</string>
<key>CFBundleIdentifier</key><string>{bundle_id}</string>
<key>CFBundleName</key><string>HyperDeck</string>
<key>CFBundleDisplayName</key><string>HyperDeck</string>
<key>CFBundleIconFile</key><string>HyperDeck</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>{version}</string>
<key>CFBundleShortVersionString</key><string>1.0</string>
<key>LSUIElement</key><true/>
<key>LSMinimumSystemVersion</key><string>11.0</string>
</dict></plist>
"#,
            bundle_id = Self::BUNDLE_ID,
            version = version
        )
    }

    pub fn directory_is_safe(path: &Path) -> bool {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        (meta.permissions().mode() & 0o022) == 0
    }

    pub fn find_swiftc() -> Option<PathBuf> {
        let out = std::process::Command::new("/usr/bin/xcode-select")
            .arg("-p")
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if dir.is_empty() {
            return None;
        }
        let base = Path::new(&dir);
        [
            base.join("usr/bin/swiftc"),
            base.join("Toolchains/XcodeDefault.xctoolchain/usr/bin/swiftc"),
        ]
        .into_iter()
        .find(|p| p.is_file())
    }

    pub fn largest_png(ico: &[u8]) -> Option<Vec<u8>> {
        if ico.len() < 6 || ico[2] != 1 || ico[3] != 0 {
            return None;
        }
        let count = (ico[4] as usize) | ((ico[5] as usize) << 8);
        let mut best: Option<&[u8]> = None;
        let mut best_w = 0u32;
        for i in 0..count {
            let entry = 6 + i * 16;
            if entry + 16 > ico.len() {
                break;
            }
            let size = u32::from_le_bytes(ico[entry + 8..entry + 12].try_into().ok()?) as usize;
            let offset = u32::from_le_bytes(ico[entry + 12..entry + 16].try_into().ok()?) as usize;
            if size < 24 || offset.saturating_add(size) > ico.len() {
                continue;
            }
            if ico[offset] != 0x89 || ico[offset + 1] != 0x50 {
                continue;
            }
            let w = u32::from_be_bytes(ico[offset + 16..offset + 20].try_into().ok()?);
            if w > best_w {
                best_w = w;
                best = Some(&ico[offset..offset + size]);
            }
        }
        best.map(|s| s.to_vec())
    }

    pub fn request_json(
        title: &str,
        subtitle: &str,
        body: &str,
        icon_png: Option<&[u8]>,
        replace_id: Option<&str>,
    ) -> String {
        let mut map = serde_json::Map::new();
        map.insert("title".to_string(), json!(title));
        map.insert("subtitle".to_string(), json!(subtitle));
        map.insert("body".to_string(), json!(body));
        if let Some(png) = icon_png.filter(|p| !p.is_empty()) {
            map.insert(
                "image".to_string(),
                json!(base64::engine::general_purpose::STANDARD.encode(png)),
            );
        }
        if let Some(rid) = replace_id.filter(|r| !r.is_empty()) {
            map.insert("id".to_string(), json!(rid));
        }
        serde_json::Value::Object(map).to_string()
    }
}

pub struct MacAppNotifier {
    dir: PathBuf,
    started: AtomicUsize,
    failures: AtomicUsize,
    denied_at_ms: AtomicI64,
    state: AtomicUsize,
    gate: Mutex<()>,
}

impl MacAppNotifier {
    const RECHECK_EVERY_MS: i64 = 10 * 60_000;
    const RECHECK_DENIED_MS: i64 = 60_000;
    const MAX_CONSECUTIVE_FAILURES: usize = 3;

    pub fn new(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            dir,
            started: AtomicUsize::new(0),
            failures: AtomicUsize::new(0),
            denied_at_ms: AtomicI64::new(0),
            state: AtomicUsize::new(NotifierState::NotStarted as usize),
            gate: Mutex::new(()),
        })
    }

    pub fn state(&self) -> NotifierState {
        NotifierState::from_usize(self.state.load(Ordering::Acquire))
    }

    fn executable_path(&self) -> PathBuf {
        self.dir.join("HyperDeck.app/Contents/MacOS/HyperDeckNotifier")
    }

    fn set_state(&self, next: NotifierState, why: Option<&str>) {
        let prev = self.state.swap(next as usize, Ordering::AcqRel);
        if prev == next as usize {
            return;
        }
        if next == NotifierState::Ready {
            tracing::info!("phone notifications now show the HyperDeck icon and the phone app's icon");
        } else if let Some(msg) = why {
            tracing::info!(
                "phone notifications use the plain macOS notification (HyperDeck icon not available: {})",
                msg
            );
        }
    }

    fn start_preparing(self: &Arc<Self>) {
        if self
            .started
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            me.prepare().await;
            me.started.store(0, Ordering::Release);
        });
    }

    async fn prepare(&self) {
        self.set_state(NotifierState::Preparing, None);
        let Some(icon) = NotifierBundle::largest_png(HYPERDECK_ICO_BYTES) else {
            self.set_state(NotifierState::Unavailable, Some("its files are missing"));
            return;
        };
        let version = NotifierBundle::version(NOTIFIER_SWIFT_SOURCE, &icon);
        if std::fs::create_dir_all(&self.dir).is_err() {
            self.set_state(NotifierState::Unavailable, Some("could not create notifier directory"));
            return;
        }
        let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
        if !NotifierBundle::directory_is_safe(&self.dir) {
            self.set_state(
                NotifierState::Unavailable,
                Some("its folder can be written by other users"),
            );
            return;
        }
        let stamp_path = self.dir.join("version");
        let built = self.executable_path().is_file()
            && self.dir.join("HyperDeck.app/Contents/Info.plist").is_file()
            && std::fs::read_to_string(&stamp_path)
                .ok()
                .is_some_and(|s| s.trim() == version);
        if !built {
            if NotifierBundle::find_swiftc().is_none() {
                self.set_state(
                    NotifierState::Unavailable,
                    Some("Xcode or the command line tools are not installed"),
                );
                return;
            }
            if !self.build_app(NOTIFIER_SWIFT_SOURCE, &icon, &version).await {
                self.set_state(NotifierState::Unavailable, Some("it could not be built"));
                return;
            }
        }
        let exit = self.run_authorize().await;
        self.denied_at_ms.store(mono_ms(), Ordering::Release);
        match exit {
            0 => self.set_state(NotifierState::Ready, None),
            3 => self.set_state(
                NotifierState::NotAllowed,
                Some("notifications are not allowed for HyperDeck in System Settings › Notifications"),
            ),
            _ => self.set_state(
                NotifierState::Undecided,
                Some("the permission question was not answered"),
            ),
        }
    }

    async fn build_app(&self, source: &str, icon: &[u8], version: &str) -> bool {
        let stage = self.dir.join("build");
        let app = self.dir.join("HyperDeck.app");
        let _ = std::fs::remove_file(self.dir.join("version"));
        let _ = std::fs::remove_dir_all(&stage);

        let staged = stage.join("HyperDeck.app");
        let staged_exe = staged.join("Contents/MacOS/HyperDeckNotifier");
        let staged_res = staged.join("Contents/Resources");
        if std::fs::create_dir_all(staged_exe.parent().unwrap()).is_err()
            || std::fs::create_dir_all(&staged_res).is_err()
        {
            return false;
        }
        let big = stage.join("icon.png");
        let swift_file = stage.join("main.swift");
        if std::fs::write(&big, icon).is_err() || std::fs::write(&swift_file, source).is_err() {
            return false;
        }
        let iconset = stage.join("HyperDeck.iconset");
        if std::fs::create_dir_all(&iconset).is_err() {
            return false;
        }
        let big_s = big.to_string_lossy().into_owned();
        for (file, px) in NotifierBundle::ICONSET_SIZES {
            let px_s = px.to_string();
            let out_p = iconset.join(file).to_string_lossy().into_owned();
            if run_cmd(
                "/usr/bin/sips",
                &["-z", &px_s, &px_s, &big_s, "--out", &out_p],
                None,
                Duration::from_secs(20),
            )
            .await
                != 0
            {
                return false;
            }
        }
        let iconset_s = iconset.to_string_lossy().into_owned();
        let icns_s = staged_res
            .join("HyperDeck.icns")
            .to_string_lossy()
            .into_owned();
        if run_cmd(
            "/usr/bin/iconutil",
            &["-c", "icns", &iconset_s, "-o", &icns_s],
            None,
            Duration::from_secs(20),
        )
        .await
            != 0
        {
            return false;
        }
        let swift_s = swift_file.to_string_lossy().into_owned();
        let exe_s = staged_exe.to_string_lossy().into_owned();
        if run_cmd(
            "/usr/bin/xcrun",
            &["--sdk", "macosx", "swiftc", "-O", &swift_s, "-o", &exe_s],
            None,
            Duration::from_secs(240),
        )
        .await
            != 0
        {
            return false;
        }
        if std::fs::write(
            staged.join("Contents/Info.plist"),
            NotifierBundle::info_plist(version),
        )
        .is_err()
        {
            return false;
        }
        let staged_s = staged.to_string_lossy().into_owned();
        if run_cmd(
            "/usr/bin/codesign",
            &["--force", "--deep", "-s", "-", &staged_s],
            None,
            Duration::from_secs(30),
        )
        .await
            != 0
        {
            return false;
        }
        let _ = std::fs::remove_dir_all(&app);
        if std::fs::rename(&staged, &app).is_err() {
            return false;
        }
        let _ = std::fs::write(self.dir.join("version"), version);
        let _ = std::fs::remove_dir_all(&stage);
        true
    }

    async fn run_authorize(&self) -> i32 {
        let res_file = self.dir.join("authorize.result");
        let _ = std::fs::remove_file(&res_file);
        let app_s = self.dir.join("HyperDeck.app").to_string_lossy().into_owned();
        let res_s = res_file.to_string_lossy().into_owned();
        let _ = run_cmd(
            "/usr/bin/open",
            &["-W", "-n", "-a", &app_s, "--args", "--authorize", "--result", &res_s],
            None,
            Duration::from_secs(180),
        )
        .await;
        std::fs::read_to_string(&res_file)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(-1)
    }

    async fn show_async(
        &self,
        title: &str,
        subtitle: &str,
        body: &str,
        icon_png: Option<&[u8]>,
        replace_id: Option<&str>,
    ) -> bool {
        let exe = self.executable_path().to_string_lossy().into_owned();
        let json = NotifierBundle::request_json(title, subtitle, body, icon_png, replace_id);
        let exit = run_cmd(&exe, &[], Some(&json), Duration::from_secs(10)).await;
        match exit {
            0 => {
                self.failures.store(0, Ordering::Release);
                true
            }
            3 => {
                self.failures.store(0, Ordering::Release);
                self.denied_at_ms.store(mono_ms(), Ordering::Release);
                self.set_state(NotifierState::NotAllowed, None);
                false
            }
            5 => {
                self.failures.store(0, Ordering::Release);
                self.denied_at_ms.store(mono_ms(), Ordering::Release);
                self.set_state(
                    NotifierState::Undecided,
                    Some("macOS has not been told yet whether HyperDeck may show notifications"),
                );
                false
            }
            _ => {
                if self.failures.fetch_add(1, Ordering::AcqRel) + 1 >= Self::MAX_CONSECUTIVE_FAILURES
                {
                    self.set_state(
                        NotifierState::Unavailable,
                        Some("the HyperDeck notifier stopped answering; falling back to osascript"),
                    );
                }
                false
            }
        }
    }
}

impl MacNotifier for Arc<MacAppNotifier> {
    fn warm(&self) {
        let _g = self.gate.lock().unwrap();
        if self.state() == NotifierState::NotStarted {
            self.start_preparing();
        }
    }

    fn post_async<'a>(
        &'a self,
        title: &'a str,
        subtitle: &'a str,
        body: &'a str,
        icon_png: Option<&'a [u8]>,
        replace_id: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            match self.state() {
                NotifierState::NotStarted => {
                    self.start_preparing();
                    false
                }
                NotifierState::Undecided => {
                    if mono_ms() - self.denied_at_ms.load(Ordering::Acquire)
                        >= MacAppNotifier::RECHECK_EVERY_MS
                    {
                        self.denied_at_ms.store(mono_ms(), Ordering::Release);
                        self.start_preparing();
                    }
                    false
                }
                NotifierState::Ready => {
                    self.show_async(title, subtitle, body, icon_png, replace_id)
                        .await
                }
                NotifierState::NotAllowed => {
                    if mono_ms() - self.denied_at_ms.load(Ordering::Acquire)
                        >= MacAppNotifier::RECHECK_DENIED_MS
                    {
                        self.denied_at_ms.store(mono_ms(), Ordering::Release);
                        let exe = self.executable_path().to_string_lossy().into_owned();
                        if run_cmd(&exe, &["--status"], None, Duration::from_secs(10)).await == 0 {
                            self.set_state(NotifierState::Ready, None);
                            return self
                                .show_async(title, subtitle, body, icon_png, replace_id)
                                .await;
                        }
                    }
                    false
                }
                _ => false,
            }
        })
    }
}

pub struct OsaScriptNotifier;

impl OsaScriptNotifier {
    pub fn build_arguments(title: &str, subtitle: &str, body: &str) -> Vec<String> {
        vec![
            "-e".to_string(),
            "on run argv".to_string(),
            "-e".to_string(),
            "display notification (item 1 of argv) with title (item 2 of argv) subtitle (item 3 of argv)".to_string(),
            "-e".to_string(),
            "end run".to_string(),
            "--".to_string(),
            body.to_string(),
            title.to_string(),
            subtitle.to_string(),
        ]
    }
}

impl MacNotifier for OsaScriptNotifier {
    fn post_async<'a>(
        &'a self,
        title: &'a str,
        subtitle: &'a str,
        body: &'a str,
        _icon_png: Option<&'a [u8]>,
        _replace_id: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            let args = Self::build_arguments(title, subtitle, body);
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            run_cmd("/usr/bin/osascript", &refs, None, Duration::from_secs(5)).await == 0
        })
    }
}

pub struct FallbackNotifier {
    primary: Arc<dyn MacNotifier>,
    fallback: Arc<dyn MacNotifier>,
}

impl FallbackNotifier {
    pub fn new(primary: Arc<dyn MacNotifier>, fallback: Arc<dyn MacNotifier>) -> Arc<Self> {
        Arc::new(Self { primary, fallback })
    }
}

impl MacNotifier for FallbackNotifier {
    fn warm(&self) {
        self.primary.warm();
    }

    fn post_async<'a>(
        &'a self,
        title: &'a str,
        subtitle: &'a str,
        body: &'a str,
        icon_png: Option<&'a [u8]>,
        replace_id: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            if self
                .primary
                .post_async(title, subtitle, body, icon_png, replace_id)
                .await
            {
                return true;
            }
            self.fallback
                .post_async(title, subtitle, body, icon_png, replace_id)
                .await
        })
    }
}

async fn run_cmd(program: &str, args: &[&str], stdin_data: Option<&str>, timeout: Duration) -> i32 {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(std::env::temp_dir())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .kill_on_drop(true);
    let Ok(mut child) = cmd.spawn() else {
        return -1;
    };
    if let Some(data) = stdin_data {
        if let Some(mut stdin) = child.stdin.take() {
            let bytes = data.as_bytes().to_vec();
            tokio::spawn(async move {
                let _ = stdin.write_all(&bytes).await;
                let _ = stdin.shutdown().await;
            });
        }
    }
    if let Some(mut out) = child.stdout.take() {
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            while let Ok(n) = out.read(&mut buf).await {
                if n == 0 {
                    break;
                }
            }
        });
    }
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(st)) => st.code().unwrap_or(-1),
        _ => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            -1
        }
    }
}

fn mono_ms() -> i64 {
    static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
    START.elapsed().as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osascript_places_user_text_after_double_dash_and_ico_png_extracts() {
        let args = OsaScriptNotifier::build_arguments("-e bad", "sub", "hello");
        let dash = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(&args[dash + 1..], &["hello", "-e bad", "sub"]);

        let png = NotifierBundle::largest_png(HYPERDECK_ICO_BYTES).unwrap();
        assert_eq!(&png[0..4], &[0x89, 0x50, 0x4e, 0x47]);
    }
}
