use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;

use crate::paths::{system_time_to_dotnet_ticks, write_private_atomic};

pub const WALLPAPER_MAX_BYTES: usize = 4 * 1024 * 1024;
pub const ICON_MAX_BYTES: usize = 512 * 1024;

const WALLPAPER_FORMATS: [(&str, &str); 3] = [
    ("image/jpeg", ".jpg"),
    ("image/png", ".png"),
    ("image/webp", ".webp"),
];

const ICON_FORMATS: [(&str, &str); 3] = [
    ("image/png", ".png"),
    ("image/webp", ".webp"),
    ("image/svg+xml", ".svg"),
];

pub fn content_revision(bytes: &[u8]) -> i64 {
    let digest = Sha256::digest(bytes);
    let mut arr = [0u8; 8];
    arr.copy_from_slice(&digest[..8]);
    i64::from_le_bytes(arr)
}

struct CachedRevision {
    path: PathBuf,
    len: u64,
    mtime_ticks: i64,
    revision: i64,
}

pub struct WallpaperStore {
    dir: PathBuf,
    cached: Mutex<Option<CachedRevision>>,
}

impl WallpaperStore {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            cached: Mutex::new(None),
        }
    }

    fn path_for(&self, ext: &str) -> PathBuf {
        self.dir.join(format!("wallpaper{}", ext))
    }

    fn current_locked(&self) -> Option<PathBuf> {
        WALLPAPER_FORMATS
            .iter()
            .map(|(_, ext)| self.path_for(ext))
            .find(|p| p.exists())
    }

    pub fn revision(&self) -> Option<i64> {
        let mut guard = self.cached.lock().unwrap();
        let Some(file) = self.current_locked() else {
            *guard = None;
            return None;
        };
        let meta = std::fs::metadata(&file).ok()?;
        let len = meta.len();
        let mtime_ticks = meta
            .modified()
            .ok()
            .and_then(system_time_to_dotnet_ticks)
            .unwrap_or(0);
        if let Some(ref c) = *guard {
            if c.path == file && c.len == len && c.mtime_ticks == mtime_ticks {
                return Some(c.revision);
            }
        }
        let bytes = std::fs::read(&file).ok()?;
        let rev = content_revision(&bytes);
        *guard = Some(CachedRevision {
            path: file,
            len,
            mtime_ticks,
            revision: rev,
        });
        Some(rev)
    }

    pub fn read(&self) -> Option<(Vec<u8>, &'static str)> {
        let _guard = self.cached.lock().unwrap();
        for (mime, ext) in WALLPAPER_FORMATS {
            let p = self.path_for(ext);
            if p.exists() {
                if let Ok(bytes) = std::fs::read(&p) {
                    return Some((bytes, mime));
                }
                return None;
            }
        }
        None
    }

    pub fn save(&self, bytes: Option<&[u8]>) -> Result<(), String> {
        let Some(bytes) = bytes else {
            return Err(format!(
                "The picture is larger than {} MB",
                WALLPAPER_MAX_BYTES / (1024 * 1024)
            ));
        };
        if bytes.is_empty() {
            return Err("The file is empty".to_string());
        }
        let ext = WALLPAPER_FORMATS
            .iter()
            .map(|(_, e)| *e)
            .find(|e| looks_valid_image(e, bytes))
            .ok_or_else(|| "Only JPEG, PNG or WEBP pictures are supported".to_string())?;

        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let target = self.path_for(ext);
        let mut guard = self.cached.lock().unwrap();
        write_private_atomic(&target, bytes).map_err(|e| e.to_string())?;
        for (_, other_ext) in WALLPAPER_FORMATS {
            if other_ext != ext {
                let _ = std::fs::remove_file(self.path_for(other_ext));
            }
        }
        *guard = None;
        Ok(())
    }

    pub fn remove(&self) -> Result<(), String> {
        let mut guard = self.cached.lock().unwrap();
        for (_, ext) in WALLPAPER_FORMATS {
            let _ = std::fs::remove_file(self.path_for(ext));
        }
        *guard = None;
        if self.current_locked().is_some() {
            Err("The wallpaper is in use and could not be removed. Try again in a moment.".to_string())
        } else {
            Ok(())
        }
    }
}

pub struct ShortcutIconUploads {
    dir: PathBuf,
    revisions: Mutex<HashMap<String, i64>>,
}

impl ShortcutIconUploads {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            revisions: Mutex::new(HashMap::new()),
        }
    }

    fn safe_name(id: &str) -> String {
        id.chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    }

    fn path_for(&self, id: &str, ext: &str) -> PathBuf {
        self.dir.join(format!("{}{}", Self::safe_name(id), ext))
    }

    pub fn exists(&self, id: &str) -> bool {
        ICON_FORMATS
            .iter()
            .any(|(_, ext)| self.path_for(id, ext).exists())
    }

    pub fn revision(&self, id: &str) -> Option<i64> {
        let mut revs = self.revisions.lock().unwrap();
        if let Some(&r) = revs.get(id) {
            return Some(r);
        }
        for (_, ext) in ICON_FORMATS {
            let p = self.path_for(id, ext);
            if p.exists() {
                if let Ok(bytes) = std::fs::read(&p) {
                    let rev = content_revision(&bytes);
                    revs.insert(id.to_string(), rev);
                    return Some(rev);
                }
                return None;
            }
        }
        None
    }

    pub fn read(&self, id: &str) -> Option<(Vec<u8>, &'static str)> {
        let _revs = self.revisions.lock().unwrap();
        for (mime, ext) in ICON_FORMATS {
            let p = self.path_for(id, ext);
            if p.exists() {
                if let Ok(bytes) = std::fs::read(&p) {
                    return Some((bytes, mime));
                }
                return None;
            }
        }
        None
    }

    pub fn save(&self, id: &str, content_type: Option<&str>, bytes: Option<&[u8]>) -> Result<(), String> {
        let Some(bytes) = bytes else {
            return Err(format!("The icon is larger than {} KB", ICON_MAX_BYTES / 1024));
        };
        if bytes.is_empty() {
            return Err("The file is empty".to_string());
        }
        let ct = content_type
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let ext = ICON_FORMATS
            .iter()
            .find(|(m, _)| m.eq_ignore_ascii_case(ct))
            .map(|(_, e)| *e)
            .ok_or_else(|| "Only PNG, WEBP or SVG icons are supported".to_string())?;
        if !looks_valid_image(ext, bytes) {
            return Err(format!(
                "That does not look like a valid {} file",
                ext[1..].to_ascii_uppercase()
            ));
        }

        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let target = self.path_for(id, ext);
        let mut revs = self.revisions.lock().unwrap();
        write_private_atomic(&target, bytes).map_err(|e| e.to_string())?;
        for (_, other_ext) in ICON_FORMATS {
            if other_ext != ext {
                let _ = std::fs::remove_file(self.path_for(id, other_ext));
            }
        }
        revs.insert(id.to_string(), content_revision(bytes));
        Ok(())
    }

    pub fn remove(&self, id: &str) {
        let mut revs = self.revisions.lock().unwrap();
        for (_, ext) in ICON_FORMATS {
            let _ = std::fs::remove_file(self.path_for(id, ext));
        }
        revs.remove(id);
    }

    pub fn cleanup<'a, I>(&self, live_ids: I)
    where
        I: IntoIterator<Item = &'a str>,
    {
        if !self.dir.exists() {
            return;
        }
        let keep: HashSet<&str> = live_ids.into_iter().collect();
        let mut revs = self.revisions.lock().unwrap();
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("tmp") {
                    continue;
                }
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    if !keep.contains(stem) {
                        let _ = std::fs::remove_file(&path);
                        revs.remove(stem);
                    }
                }
            }
        }
    }
}

pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        Some("image/jpeg")
    } else if bytes.len() >= 4 && &bytes[0..4] == b"\x89PNG" {
        Some("image/png")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

pub fn looks_valid_image(ext: &str, b: &[u8]) -> bool {
    match ext {
        ".jpg" => b.len() >= 3 && b[0] == 0xFF && b[1] == 0xD8 && b[2] == 0xFF,
        ".png" => {
            b.len() >= 8
                && b[0] == 0x89
                && b[1] == 0x50
                && b[2] == 0x4E
                && b[3] == 0x47
                && b[4] == 0x0D
                && b[5] == 0x0A
                && b[6] == 0x1A
                && b[7] == 0x0A
        }
        ".webp" => {
            b.len() >= 12
                && &b[0..4] == b"RIFF"
                && &b[8..12] == b"WEBP"
        }
        ".svg" => looks_like_svg(b),
        _ => false,
    }
}

fn looks_like_svg(b: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(b) else {
        return false;
    };
    let s = text.trim_start_matches('\u{feff}').trim();
    if s.is_empty() {
        return false;
    }
    let upper = s.to_ascii_uppercase();
    if upper.contains("<!DOCTYPE") || upper.contains("<!ENTITY") {
        return false;
    }
    let mut rest = s;
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("<?") {
            let Some(end) = after.find("?>") else {
                return false;
            };
            rest = &after[end + 2..];
        } else if let Some(after) = rest.strip_prefix("<!--") {
            let Some(end) = after.find("-->") else {
                return false;
            };
            rest = &after[end + 3..];
        } else {
            break;
        }
    }
    let Some(after_open) = rest.strip_prefix("<svg") else {
        return false;
    };
    if !after_open
        .chars()
        .next()
        .is_some_and(|c| c.is_whitespace() || c == '>' || c == '/')
    {
        return false;
    }
    let Some(gt_idx) = after_open.find('>') else {
        return false;
    };
    let attrs = &after_open[..gt_idx];
    if let Some(ns_pos) = attrs.find("xmlns=") {
        let after_eq = attrs[ns_pos + 6..].trim_start();
        let quote = after_eq.chars().next();
        if let Some(q @ ('"' | '\'')) = quote {
            if let Some(end_q) = after_eq[1..].find(q) {
                let ns = &after_eq[1..1 + end_q];
                if !ns.is_empty() && ns != "http://www.w3.org/2000/svg" {
                    return false;
                }
            }
        }
    }
    let self_closing = attrs.trim_end().ends_with('/');
    let after_root = after_open[gt_idx + 1..].trim();
    if self_closing {
        after_root.is_empty()
    } else {
        rest.ends_with("</svg>")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_self_closing_and_standard_svg_and_rejects_dtd() {
        assert!(looks_valid_image(
            ".svg",
            br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#
        ));
        assert!(looks_valid_image(
            ".svg",
            br#"<?xml version="1.0"?><svg viewBox="0 0 10 10"><path d="M0 0"/></svg>"#
        ));
        assert!(!looks_valid_image(
            ".svg",
            br#"<!DOCTYPE svg><svg xmlns="http://www.w3.org/2000/svg"/>"#
        ));
        assert!(!looks_valid_image(".svg", b"<html/>"));
    }
}
