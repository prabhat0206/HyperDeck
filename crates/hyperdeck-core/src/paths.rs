use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub const APP_NAME: &str = "HyperDeck";
pub const LEGACY_DESKBOX_APP_NAME: &str = "DeskBox";
pub const LEGACY_APP_NAME: &str = "PhoneBox";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_MACOS_CONFIG: &str = include_str!("../assets/config.default.macos.json");

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub local_dir: PathBuf,
    pub config_path: PathBuf,
    pub log_path: PathBuf,
    pub install_dir: PathBuf,
}

impl AppPaths {
    pub fn resolve(config_override: Option<&Path>) -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));

        #[cfg(target_os = "macos")]
        let default_dir = home.join("Library").join("Application Support").join(APP_NAME);
        #[cfg(not(target_os = "macos"))]
        let default_dir = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
            .join(APP_NAME);

        #[cfg(target_os = "macos")]
        let local_dir = default_dir.clone();
        #[cfg(not(target_os = "macos"))]
        let local_dir = std::env::var_os("XDG_DATA_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local").join("share"))
            .join(APP_NAME);

        let config_path = match config_override {
            Some(p) => {
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    std::env::current_dir()
                        .unwrap_or_else(|_| PathBuf::from("."))
                        .join(p)
                }
            }
            None => default_dir.join("config.json"),
        };

        let config_dir = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| default_dir.clone());

        let log_path = local_dir.join("agent.log");
        let install_dir = local_dir.join("app");

        Self {
            config_dir,
            local_dir,
            config_path,
            log_path,
            install_dir,
        }
    }

    pub fn os_name() -> &'static str {
        #[cfg(target_os = "macos")]
        {
            "macos"
        }
        #[cfg(target_os = "linux")]
        {
            "linux"
        }
        #[cfg(target_os = "windows")]
        {
            "windows"
        }
    }

    pub fn data_path(&self) -> PathBuf {
        self.config_dir.join("data.json")
    }

    pub fn icons_dir(&self) -> PathBuf {
        self.config_dir.join("icons")
    }

    pub fn ensure_default_config(&self) -> std::io::Result<()> {
        if self.config_path.exists() {
            return Ok(());
        }
        fs::create_dir_all(&self.config_dir)?;
        write_private_atomic(&self.config_path, DEFAULT_MACOS_CONFIG.as_bytes())
    }

    pub fn migrate_legacy_phonebox(&self) -> std::io::Result<bool> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        #[cfg(target_os = "macos")]
        let base_dir = home.join("Library").join("Application Support");
        #[cfg(not(target_os = "macos"))]
        let base_dir = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));

        let deskbox_dir = base_dir.join(LEGACY_DESKBOX_APP_NAME);
        if self.migrate_legacy_phonebox_from(&deskbox_dir)? {
            return Ok(true);
        }
        let legacy_dir = base_dir.join(LEGACY_APP_NAME);
        self.migrate_legacy_phonebox_from(&legacy_dir)
    }

    /// Non-destructive one-time copy of configuration, TLS cert, push store, tokens,
    /// wallpaper, and custom icons from an existing DeskBox or PhoneBox directory when
    /// HyperDeck has no config.json yet.
    pub fn migrate_legacy_phonebox_from(&self, legacy_dir: &Path) -> std::io::Result<bool> {
        if self.config_path.exists() {
            return Ok(false);
        }
        let legacy_cfg = legacy_dir.join("config.json");
        if !legacy_cfg.is_file() {
            return Ok(false);
        }
        fs::create_dir_all(&self.config_dir)?;
        #[cfg(unix)]
        let _ = fs::set_permissions(&self.config_dir, fs::Permissions::from_mode(0o700));

        let files = [
            "config.json",
            "config.json.bak",
            "config.json.spotify.json",
            "config.json.discord-token.json",
            "data.json",
            "lan-cert.pfx",
            "discord-token.json",
            "standby-originals.json",
            "wallpaper.jpg",
            "wallpaper.jpeg",
            "wallpaper.png",
            "wallpaper.webp",
        ];
        for name in files {
            let src = legacy_dir.join(name);
            let dst = self.config_dir.join(name);
            if src.is_file() && !dst.exists() {
                copy_private(&src, &dst)?;
            }
        }
        let legacy_icons = legacy_dir.join("icons");
        if legacy_icons.is_dir() {
            let dst_icons = self.icons_dir();
            fs::create_dir_all(&dst_icons)?;
            for entry in fs::read_dir(&legacy_icons)?.flatten() {
                let src = entry.path();
                if src.is_file() {
                    if let Some(fname) = src.file_name() {
                        let dst = dst_icons.join(fname);
                        if !dst.exists() {
                            copy_private(&src, &dst)?;
                        }
                    }
                }
            }
        }
        Ok(true)
    }

    pub fn restrict_config(&self) {
        restrict_to_owner(&self.config_path);
        let mut bak = self.config_path.as_os_str().to_os_string();
        bak.push(".bak");
        restrict_to_owner(Path::new(&bak));
    }
}

pub fn restrict_to_owner(path: &Path) {
    #[cfg(unix)]
    {
        if let Ok(meta) = fs::metadata(path) {
            let mode = meta.permissions().mode() & 0o777;
            if mode != 0o600 {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

pub fn create_private_file(path: &Path) -> std::io::Result<fs::File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let _ = fs::remove_file(path);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(path)
}

pub fn write_private_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = create_private_file(path)?;
    f.write_all(bytes)?;
    f.flush()
}

pub fn copy_private(src: &Path, dst: &Path) -> std::io::Result<()> {
    let bytes = fs::read(src)?;
    write_private_bytes(dst, &bytes)
}

pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp_path = PathBuf::from(tmp);
    write_private_bytes(&tmp_path, bytes)?;
    fs::rename(&tmp_path, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp_path);
    })
}

pub fn try_write_ignored_usb(output_path: &Path, config_path: &Path) -> bool {
    let ignored: Vec<String> = match fs::read_to_string(config_path) {
        Ok(text) => match crate::jsonc::parse_jsonc_value(&text) {
            Ok(v) => v
                .get("ignoredDeviceSerials")
                .and_then(|arr| arr.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty() && !s.chars().any(char::is_whitespace))
                        .collect()
                })
                .unwrap_or_default(),
            Err(_) => return false,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return false,
    };

    let mut seen = std::collections::HashSet::new();
    let mut out = String::new();
    for s in ignored {
        if seen.insert(s.clone()) {
            out.push_str(&s);
            out.push('\n');
        }
    }

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    match opts.open(output_path) {
        Ok(mut f) => f.write_all(out.as_bytes()).is_ok(),
        Err(_) => false,
    }
}

pub fn file_mtime_dotnet_ticks(path: &Path) -> Option<i64> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    system_time_to_dotnet_ticks(modified)
}

pub fn system_time_to_dotnet_ticks(t: std::time::SystemTime) -> Option<i64> {
    const DOTNET_EPOCH_OFFSET_TICKS: i128 = 621_355_968_000_000_000;
    let dur = t.duration_since(std::time::UNIX_EPOCH).ok()?;
    let ticks = DOTNET_EPOCH_OFFSET_TICKS + (dur.as_nanos() as i128 / 100);
    i64::try_from(ticks).ok()
}

pub fn now_unix_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn bump_file_mtime_if_not_newer(path: &Path, before_ticks: i64) {
    let after = file_mtime_dotnet_ticks(path).unwrap_or(0);
    if after <= before_ticks {
        let target_unix_ticks = (before_ticks + 10).saturating_sub(621_355_968_000_000_000);
        if target_unix_ticks > 0 {
            let secs = (target_unix_ticks / 10_000_000) as i64;
            let nsec = ((target_unix_ticks % 10_000_000) * 100) as i64;
            #[cfg(unix)]
            {
                if let Ok(c_path) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) {
                    let times = [
                        libc::timespec {
                            tv_sec: secs,
                            tv_nsec: nsec,
                        },
                        libc::timespec {
                            tv_sec: secs,
                            tv_nsec: nsec,
                        },
                    ];
                    unsafe {
                        libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_private_sets_0600() {
        let dir = std::env::temp_dir().join(format!("pb_paths_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("secret.json");
        write_private_atomic(&p, b"{}").unwrap();
        #[cfg(unix)]
        {
            let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_phonebox_migration_copies_once_without_modifying_source() {
        let base = std::env::temp_dir().join(format!("hyperdeck_mig_test_{}", uuid::Uuid::new_v4()));
        let legacy = base.join("DeskBox");
        let fresh = base.join("HyperDeck");
        fs::create_dir_all(legacy.join("icons")).unwrap();
        fs::write(legacy.join("config.json"), b"{\"weather\":{\"city\":\"Tokyo\"}}").unwrap();
        fs::write(legacy.join("lan-cert.pfx"), b"cert-bytes").unwrap();
        fs::write(legacy.join("icons").join("a.png"), b"png").unwrap();

        let paths = AppPaths {
            config_dir: fresh.clone(),
            local_dir: fresh.clone(),
            config_path: fresh.join("config.json"),
            log_path: fresh.join("agent.log"),
            install_dir: fresh.join("app"),
        };

        assert!(paths.migrate_legacy_phonebox_from(&legacy).unwrap());
        assert_eq!(
            fs::read_to_string(fresh.join("config.json")).unwrap(),
            "{\"weather\":{\"city\":\"Tokyo\"}}"
        );
        assert_eq!(fs::read(fresh.join("lan-cert.pfx")).unwrap(), b"cert-bytes");
        assert_eq!(fs::read(fresh.join("icons").join("a.png")).unwrap(), b"png");
        // Second call is a no-op because config.json already exists
        assert!(!paths.migrate_legacy_phonebox_from(&legacy).unwrap());
        // Source remains untouched
        assert!(legacy.join("config.json").is_file());
        let _ = fs::remove_dir_all(&base);
    }
}
