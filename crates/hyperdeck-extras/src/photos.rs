use chrono::DateTime;
use hyperdeck_core::config::{ConfigStore, PhotoFrameConfig};
use hyperdeck_core::paths::{now_unix_ms, AppPaths};
use hyperdeck_integrations::tool_process::{find_tool, run_tool};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

const MAX_FILES: usize = 5000;
const MAX_ENTRIES: usize = 50_000;
const LONG_EDGE: u32 = 1600;
const MAX_SOURCE_BYTES: u64 = 60 * 1024 * 1024;
const MAX_PHONE_PIXELS: u64 = 4096 * 4096;
const ORIGINAL_MAX_BYTES: u64 = 6 * 1024 * 1024;
const SCAN_EVERY_MS: i64 = 5 * 60 * 1000;
const MAX_IMMICH_JSON_BYTES: usize = 16 * 1024 * 1024;
const MAX_IMMICH_IMAGE_BYTES: usize = 12 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImmichAlbum {
    pub id: String,
    pub name: String,
    pub count: i32,
}

#[derive(Debug, Clone)]
pub struct Photo {
    pub id: String,
    pub path: String,
    pub length: u64,
    pub ticks: i64,
}

#[derive(Debug, Clone)]
struct Library {
    key: String,
    photos: Vec<Photo>,
    scanned_at: i64,
    error: Option<String>,
    transient: bool,
}

#[derive(Default)]
struct PhotoState {
    library: Option<Library>,
    scanning: bool,
    generation: u64,
    failed: HashSet<String>,
}

pub struct PhotoFrame {
    config: ConfigStore,
    cache_dir: PathBuf,
    id_key: [u8; 32],
    state: Mutex<PhotoState>,
    scan_gate: AsyncMutex<()>,
    convert_gate: AsyncMutex<()>,
    immich_http: reqwest::Client,
}

impl PhotoFrame {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        let mut id_key = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut id_key);
        let immich_http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .expect("immich http client");
        Arc::new(Self {
            config,
            cache_dir: AppPaths::resolve(None).local_dir.join("photos-cache"),
            id_key,
            state: Mutex::new(PhotoState::default()),
            scan_gate: AsyncMutex::new(()),
            convert_gate: AsyncMutex::new(()),
            immich_http,
        })
    }

    pub fn shown(&self) -> bool {
        let c = self.config.get();
        c.widgets(true).into_iter().any(|w| w.widget_type == "photos")
            || c.pages
                .iter()
                .any(|p| p.enabled && p.photo_bg.as_ref().is_some_and(|b| b.enabled))
    }

    fn source_key(cfg: &PhotoFrameConfig) -> Option<(String, bool)> {
        if cfg.source == "immich" {
            let server = parse_immich_server(&cfg.immich_url)?;
            if cfg.immich_key.is_empty() || cfg.immich_album.is_empty() {
                return None;
            }
            let key_tag = hex_sha256_16(cfg.immich_key.as_bytes());
            return Some((
                format!("immich\n{}\n{}\n{}", server, cfg.immich_album, key_tag),
                true,
            ));
        }
        let folder = cfg.folder.trim();
        if folder.is_empty() {
            None
        } else {
            Some((
                format!("folder\n{}\n{}", if cfg.subfolders { 1 } else { 0 }, folder),
                false,
            ))
        }
    }

    pub fn list(self: &Arc<Self>) -> (Vec<String>, Option<String>, bool) {
        let cfg = self.config.get().photos;
        let Some((key, is_immich)) = Self::source_key(&cfg) else {
            self.forget_cache();
            return (Vec::new(), None, false);
        };
        if !self.shown() {
            return (
                Vec::new(),
                Some("Add a Photo frame widget to a page to show photos".to_string()),
                false,
            );
        }

        let now = now_unix_ms();
        let (cached_ids, cached_err, need_scan, fresh) = {
            let st = self.state.lock().unwrap();
            let lib = st.library.as_ref();
            let fresh = lib.is_some_and(|l| l.key == key);
            if fresh && now - lib.unwrap().scanned_at < SCAN_EVERY_MS {
                return (
                    lib.unwrap().photos.iter().map(|p| p.id.clone()).collect(),
                    lib.unwrap().error.clone(),
                    false,
                );
            }
            let ids: Vec<String> = lib
                .filter(|_| fresh)
                .map(|l| l.photos.iter().map(|p| p.id.clone()).collect())
                .unwrap_or_default();
            let err = lib.filter(|_| fresh).and_then(|l| l.error.clone());
            (!ids.is_empty(), err, !st.scanning, fresh)
        };

        if need_scan {
            let this = self.clone();
            tokio::spawn(async move {
                this.run_scan(cfg, key, is_immich).await;
            });
        }
        let _ = cached_ids;
        if fresh {
            let st = self.state.lock().unwrap();
            if let Some(ref lib) = st.library {
                return (
                    lib.photos.iter().map(|p| p.id.clone()).collect(),
                    cached_err,
                    false,
                );
            }
        }
        (Vec::new(), None, true)
    }

    async fn run_scan(&self, cfg: PhotoFrameConfig, key: String, is_immich: bool) {
        let _g = self.scan_gate.lock().await;
        let generation = {
            let mut st = self.state.lock().unwrap();
            st.scanning = true;
            st.generation
        };
        let next = if is_immich {
            self.scan_immich(&cfg, &key).await
        } else {
            let id_key = self.id_key;
            let root = cfg.folder.trim().to_string();
            let sub = cfg.subfolders;
            let k = key.clone();
            tokio::task::spawn_blocking(move || scan_folder(&root, sub, &k, &id_key))
                .await
                .unwrap_or_else(|_| Library {
                    key,
                    photos: Vec::new(),
                    scanned_at: now_unix_ms(),
                    error: Some("Photo scan failed".to_string()),
                    transient: false,
                })
        };

        let mut st = self.state.lock().unwrap();
        st.scanning = false;
        if st.generation != generation {
            return;
        }
        let now = now_unix_ms();
        if next.transient {
            if let Some(ref mut cur) = st.library {
                if cur.key == next.key && !cur.photos.is_empty() {
                    cur.scanned_at = now;
                    return;
                }
            }
        }
        let mut next = next;
        next.scanned_at = now;
        st.library = Some(next);
    }

    async fn scan_immich(&self, cfg: &PhotoFrameConfig, key: &str) -> Library {
        let Some(server) = parse_immich_server(&cfg.immich_url) else {
            return Library {
                key: key.to_string(),
                photos: Vec::new(),
                scanned_at: now_unix_ms(),
                error: Some("The Immich album can't be read".to_string()),
                transient: false,
            };
        };
        match immich_album_assets(&self.immich_http, &server, &cfg.immich_key, &cfg.immich_album)
            .await
        {
            Ok(assets) => {
                let photos: Vec<Photo> = assets
                    .into_iter()
                    .map(|(aid, ticks)| Photo {
                        id: photo_id(&self.id_key, &format!("immich:{}", cfg.immich_album), &aid),
                        path: aid,
                        length: 0,
                        ticks,
                    })
                    .collect();
                let err = photos.is_empty().then(|| "No photos in the album".to_string());
                Library {
                    key: key.to_string(),
                    photos,
                    scanned_at: now_unix_ms(),
                    error: err,
                    transient: false,
                }
            }
            Err((msg, transient)) => Library {
                key: key.to_string(),
                photos: Vec::new(),
                scanned_at: now_unix_ms(),
                error: Some(msg),
                transient,
            },
        }
    }

    pub fn forget_cache(&self) {
        let mut st = self.state.lock().unwrap();
        st.library = None;
        st.generation += 1;
        st.failed.clear();
    }

    pub async fn photo(&self, id: &str) -> (Option<Vec<u8>>, Option<String>, Option<String>) {
        if !self.shown() {
            return (
                None,
                None,
                Some("Add a Photo frame widget to a page to show photos".to_string()),
            );
        }
        let cfg = self.config.get().photos;
        let Some((key, is_immich)) = Self::source_key(&cfg) else {
            return (None, None, Some("Photo frame is not set up".to_string()));
        };
        let found = {
            let st = self.state.lock().unwrap();
            st.library
                .as_ref()
                .filter(|l| l.key == key)
                .and_then(|l| l.photos.iter().find(|p| p.id == id).cloned())
        };
        let Some(p) = found else {
            return (None, None, Some("Unknown photo".to_string()));
        };
        if is_immich {
            let Some(server) = parse_immich_server(&cfg.immich_url) else {
                return (None, None, Some("The Immich server can't be reached".to_string()));
            };
            match immich_preview(&self.immich_http, &server, &cfg.immich_key, &p.path).await {
                Ok(bytes) => {
                    let mime = sniff_photo_mime(&bytes)
                        .unwrap_or("image/jpeg")
                        .to_string();
                    return (Some(bytes), Some(mime), None);
                }
                Err(e) => return (None, None, Some(e)),
            }
        }
        self.fetch_local_photo(&p).await
    }

    async fn fetch_local_photo(&self, p: &Photo) -> (Option<Vec<u8>>, Option<String>, Option<String>) {
        let path = Path::new(&p.path);
        let Ok(meta) = tokio::fs::metadata(path).await else {
            return (None, None, Some("Photo is missing".to_string()));
        };
        if meta.len() == 0 || meta.len() > MAX_SOURCE_BYTES {
            return (None, None, Some("Photo cannot be read".to_string()));
        }
        let Ok(bytes) = tokio::fs::read(path).await else {
            return (None, None, Some("Photo cannot be read".to_string()));
        };
        let Some(mime) = sniff_photo_mime(&bytes) else {
            return (None, None, Some("Unsupported image format".to_string()));
        };

        if let Some((w, h)) = image_dimensions(&bytes) {
            if meta.len() <= ORIGINAL_MAX_BYTES
                && w <= 8192
                && h <= 8192
                && (w as u64) * (h as u64) <= MAX_PHONE_PIXELS
            {
                return (Some(bytes), Some(mime.to_string()), None);
            }
        }

        // Resize via sips on macOS with disk cache
        let cache_key = hex_sha256_16(format!("{}:{}:{}", p.id, p.length, p.ticks).as_bytes());
        if self.state.lock().unwrap().failed.contains(&cache_key) {
            return (None, None, Some("Photo is too large to scale".to_string()));
        }
        let cached_path = self.cache_dir.join(format!("{}.jpg", cache_key));
        if let Ok(c) = tokio::fs::read(&cached_path).await {
            if !c.is_empty() {
                return (Some(c), Some("image/jpeg".to_string()), None);
            }
        }

        let _cg = self.convert_gate.lock().await;
        if let Ok(c) = tokio::fs::read(&cached_path).await {
            if !c.is_empty() {
                return (Some(c), Some("image/jpeg".to_string()), None);
            }
        }
        if let Some(sips) = find_tool("sips") {
            let _ = std::fs::create_dir_all(&self.cache_dir);
            let tmp_out = self.cache_dir.join(format!("{}.tmp.jpg", cache_key));
            let res = run_tool(
                &sips.to_string_lossy(),
                &[
                    "-Z",
                    &LONG_EDGE.to_string(),
                    "-s",
                    "format",
                    "jpeg",
                    &p.path,
                    "--out",
                    &tmp_out.to_string_lossy(),
                ],
                Duration::from_secs(15),
                None,
                &[],
            )
            .await;
            if res.is_ok_and(|o| o.exit_code == 0) {
                if let Ok(scaled) = tokio::fs::read(&tmp_out).await {
                    if !scaled.is_empty() {
                        let _ = std::fs::rename(&tmp_out, &cached_path);
                        return (Some(scaled), Some("image/jpeg".to_string()), None);
                    }
                }
            }
            let _ = std::fs::remove_file(&tmp_out);
        }
        self.state.lock().unwrap().failed.insert(cache_key);
        (None, None, Some("Photo could not be scaled".to_string()))
    }

    pub async fn immich_albums(
        &self,
        url: Option<&str>,
        key: Option<&str>,
    ) -> (Option<Vec<ImmichAlbum>>, Option<String>) {
        let saved = self.config.get().photos;
        let Some(server) = parse_immich_server(url.unwrap_or("")) else {
            return (
                None,
                Some(
                    "Enter the address of your Immich server, like http://192.168.1.10:2283"
                        .to_string(),
                ),
            );
        };
        let use_key = if key.is_none_or(|k| k.trim().is_empty())
            && parse_immich_server(&saved.immich_url).as_ref() == Some(&server)
        {
            saved.immich_key
        } else {
            key.unwrap_or("").trim().to_string()
        };
        if use_key.is_empty() {
            return (None, Some("Enter an API key".to_string()));
        }
        match immich_list_albums(&self.immich_http, &server, &use_key).await {
            Ok(a) => (Some(a), None),
            Err((e, _)) => (None, Some(e)),
        }
    }
}

fn scan_folder(root: &str, subfolders: bool, key: &str, id_key: &[u8; 32]) -> Library {
    let p = Path::new(root);
    if !p.is_dir() {
        return Library {
            key: key.to_string(),
            photos: Vec::new(),
            scanned_at: now_unix_ms(),
            error: Some("Folder was not found".to_string()),
            transient: false,
        };
    }
    let mut photos = Vec::new();
    let mut seen = 0usize;
    let mut stack = vec![(p.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if photos.len() >= MAX_FILES || seen >= MAX_ENTRIES {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.filter_map(|e| e.ok()) {
            seen += 1;
            if seen > MAX_ENTRIES || photos.len() >= MAX_FILES {
                break;
            }
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if name_s.starts_with('.') {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let full = entry.path();
            if ft.is_dir() {
                if subfolders && depth < 6 {
                    stack.push((full, depth + 1));
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let ext = full
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default();
            if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp" | "gif") {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.len() == 0 || meta.len() > MAX_SOURCE_BYTES {
                continue;
            }
            let rel = full
                .strip_prefix(p)
                .map(|r| r.to_string_lossy().into_owned())
                .unwrap_or_else(|_| name_s.into_owned());
            let ticks = meta
                .modified()
                .ok()
                .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            photos.push(Photo {
                id: photo_id(id_key, root, &rel),
                path: full.to_string_lossy().into_owned(),
                length: meta.len(),
                ticks,
            });
        }
    }
    photos.sort_by(|a, b| a.id.cmp(&b.id));
    Library {
        key: key.to_string(),
        photos,
        scanned_at: now_unix_ms(),
        error: None,
        transient: false,
    }
}

fn photo_id(id_key: &[u8; 32], scope: &str, name: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(id_key);
    hasher.update(scope.as_bytes());
    hasher.update(b"\n");
    hasher.update(name.as_bytes());
    let d = hasher.finalize();
    let mut s = String::with_capacity(24);
    for b in &d[..12] {
        use std::fmt::Write;
        let _ = write!(&mut s, "{:02x}", b);
    }
    s
}

fn hex_sha256_16(bytes: &[u8]) -> String {
    let d = Sha256::digest(bytes);
    let mut s = String::with_capacity(16);
    for b in &d[..8] {
        use std::fmt::Write;
        let _ = write!(&mut s, "{:02x}", b);
    }
    s
}

pub fn parse_immich_server(url: &str) -> Option<Url> {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let u = Url::parse(&format!("{}/", trimmed)).ok()?;
    if (u.scheme() == "http" || u.scheme() == "https")
        && u.host_str().is_some_and(|h| !h.is_empty())
        && u.username().is_empty()
        && u.password().is_none()
        && u.query().is_none()
        && u.fragment().is_none()
    {
        Some(u)
    } else {
        None
    }
}

async fn immich_send(
    http: &reqwest::Client,
    method: reqwest::Method,
    server: &Url,
    path: &str,
    key: &str,
    json_body: Option<Value>,
    max_bytes: usize,
) -> Result<Vec<u8>, (String, bool)> {
    if key.chars().any(|c| c.is_control() || (c as u32) > 126) {
        return Err((
            "The Immich API key has characters that are not allowed".to_string(),
            false,
        ));
    }
    let target = server
        .join(path)
        .map_err(|_| ("The Immich server can't be reached".to_string(), true))?;
    let mut req = http.request(method, target).header("x-api-key", key);
    if let Some(body) = json_body {
        req = req.json(&body);
    }
    let mut res = req.send().await.map_err(|e| {
        if e.is_timeout() {
            ("The Immich server didn't answer in time".to_string(), true)
        } else {
            ("The Immich server can't be reached".to_string(), true)
        }
    })?;
    let st = res.status();
    if st == reqwest::StatusCode::UNAUTHORIZED || st == reqwest::StatusCode::FORBIDDEN {
        return Err(("The Immich server rejected the API key".to_string(), false));
    }
    if st == reqwest::StatusCode::NOT_FOUND || st == reqwest::StatusCode::BAD_REQUEST {
        return Err(("Immich couldn't find that".to_string(), false));
    }
    if !st.is_success() {
        return Err((
            format!("The Immich server answered {}", st.as_u16()),
            st.is_server_error(),
        ));
    }
    if res.content_length().is_some_and(|n| n > max_bytes as u64) {
        return Err(("The Immich answer is too large".to_string(), false));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = res
        .chunk()
        .await
        .map_err(|_| ("The Immich server can't be reached".to_string(), true))?
    {
        if buf.len() + chunk.len() > max_bytes {
            return Err(("The Immich answer is too large".to_string(), false));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn immich_list_albums(
    http: &reqwest::Client,
    server: &Url,
    key: &str,
) -> Result<Vec<ImmichAlbum>, (String, bool)> {
    let body = immich_send(
        http,
        reqwest::Method::GET,
        server,
        "api/albums",
        key,
        None,
        MAX_IMMICH_JSON_BYTES,
    )
    .await?;
    let Value::Array(arr) = serde_json::from_slice(&body)
        .map_err(|_| ("That doesn't look like an Immich server".to_string(), false))?
    else {
        return Err(("That doesn't look like an Immich server".to_string(), false));
    };
    let mut albums = Vec::new();
    for a in arr.into_iter().take(500) {
        let Some(id) = a.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        if uuid::Uuid::parse_str(id).is_err() {
            continue;
        }
        albums.push(ImmichAlbum {
            id: id.to_string(),
            name: a
                .get("albumName")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            count: a.get("assetCount").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
        });
    }
    albums.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
    Ok(albums)
}

async fn immich_album_assets(
    http: &reqwest::Client,
    server: &Url,
    key: &str,
    album: &str,
) -> Result<Vec<(String, i64)>, (String, bool)> {
    if uuid::Uuid::parse_str(album).is_err() {
        return Err(("Choose an album in Settings › General".to_string(), false));
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for page in 1..=10 {
        if out.len() >= MAX_FILES {
            break;
        }
        let body = immich_send(
            http,
            reqwest::Method::POST,
            server,
            "api/search/metadata",
            key,
            Some(json!({ "albumIds": [album], "type": "IMAGE", "size": 1000, "page": page })),
            MAX_IMMICH_JSON_BYTES,
        )
        .await?;
        let doc: Value = serde_json::from_slice(&body)
            .map_err(|_| ("That doesn't look like an Immich server".to_string(), false))?;
        let items = doc
            .get("assets")
            .and_then(|a| a.get("items"))
            .and_then(|v| v.as_array())
            .ok_or_else(|| ("That doesn't look like an Immich server".to_string(), false))?;
        for a in items {
            if a.get("type").and_then(|v| v.as_str()) != Some("IMAGE") {
                continue;
            }
            if a.get("isTrashed").and_then(|v| v.as_bool()) == Some(true) {
                continue;
            }
            let Some(id) = a.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            if uuid::Uuid::parse_str(id).is_err() || !seen.insert(id.to_string()) {
                continue;
            }
            let ticks = a
                .get("updatedAt")
                .and_then(|v| v.as_str())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.timestamp_millis())
                .unwrap_or(0);
            out.push((id.to_string(), ticks));
            if out.len() >= MAX_FILES {
                break;
            }
        }
        if doc
            .get("assets")
            .and_then(|a| a.get("nextPage"))
            .and_then(|v| v.as_str())
            .is_none_or(|s| s.is_empty())
        {
            break;
        }
    }
    Ok(out)
}

async fn immich_preview(
    http: &reqwest::Client,
    server: &Url,
    key: &str,
    asset: &str,
) -> Result<Vec<u8>, String> {
    if uuid::Uuid::parse_str(asset).is_err() {
        return Err("Unknown photo".to_string());
    }
    immich_send(
        http,
        reqwest::Method::GET,
        server,
        &format!("api/assets/{}/thumbnail?size=preview", asset),
        key,
        None,
        MAX_IMMICH_IMAGE_BYTES,
    )
    .await
    .map_err(|(e, _)| e)
}

fn sniff_photo_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

pub fn image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // PNG
    if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return Some((w, h));
    }
    // GIF
    if bytes.len() >= 10 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        return Some((w, h));
    }
    // JPEG SOF0/SOF2
    if bytes.len() >= 4 && bytes[0] == 0xff && bytes[1] == 0xd8 {
        let mut i = 2usize;
        while i + 4 <= bytes.len() {
            if bytes[i] != 0xff {
                break;
            }
            let marker = bytes[i + 1];
            if marker == 0xd9 || marker == 0xda {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
            if seg_len < 2 || i + 2 + seg_len > bytes.len() {
                break;
            }
            if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) && seg_len >= 7 {
                let h = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                let w = u16::from_be_bytes([bytes[i + 7], bytes[i + 8]]) as u32;
                return Some((w, h));
            }
            i += 2 + seg_len;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_png_and_gif_dimensions_and_immich_url() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&1200u32.to_be_bytes());
        png.extend_from_slice(&800u32.to_be_bytes());
        assert_eq!(image_dimensions(&png), Some((1200, 800)));
        assert!(parse_immich_server("http://192.168.1.5:2283").is_some());
        assert!(parse_immich_server("http://user:pw@192.168.1.5:2283").is_none());
    }
}
