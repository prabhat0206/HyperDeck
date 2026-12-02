use hyperdeck_core::config::DeckAction;
use hyperdeck_core::paths::{now_unix_ms, AppPaths};
use hyperdeck_core::security::is_public_ip;
use reqwest::header::CONTENT_TYPE;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::Notify;
use url::Url;

const FALLBACK_MIRRORS: &[&str] = &[
    "de1.api.radio-browser.info",
    "fi1.api.radio-browser.info",
    "nl1.api.radio-browser.info",
    "at1.api.radio-browser.info",
    "de2.api.radio-browser.info",
];
const MAX_REDIRECTS: usize = 5;
const MAX_DIRECTORY_BYTES: usize = 4 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_MEMORY_ENTRIES: usize = 128;
const MAX_DISK_ENTRIES: usize = 256;
const DISK_TTL_MS: i64 = 14 * 24 * 3600 * 1000;
const FALLBACK_TTL_MS: i64 = 5 * 60 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RadioCountryInfo {
    pub code: String,
    pub name: String,
    pub station_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RadioStationCandidate {
    pub id: String,
    pub label: String,
    pub stream_url: String,
    pub logo_url: Option<String>,
    pub click_count: i64,
    pub votes: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RadioCheckItem {
    pub id: String,
    pub stream_url: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RadioCheckResult {
    pub id: String,
    pub ok: bool,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct RadioLogo {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub is_fallback: bool,
}

pub fn validate_public_http_url(raw: &str) -> Result<Url, String> {
    let u = Url::parse(raw.trim()).map_err(|_| "invalid URL".to_string())?;
    if u.scheme() != "http" && u.scheme() != "https" {
        return Err("only HTTP and HTTPS URLs are allowed".to_string());
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err("URLs with embedded credentials are not allowed".to_string());
    }
    let host = u
        .host_str()
        .ok_or_else(|| "missing host".to_string())?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".local")
        || host.ends_with(".localhost")
        || host.ends_with(".internal")
        || host.ends_with(".home.arpa")
    {
        return Err("local address, not checked".to_string());
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_public_ip(ip) {
            return Err("local address, not checked".to_string());
        }
    }
    Ok(u)
}

pub async fn resolve_public_addrs(u: &Url) -> Result<Vec<SocketAddr>, String> {
    let host = u.host_str().ok_or_else(|| "missing host".to_string())?;
    let port = u.port_or_known_default().unwrap_or(443);
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_public_ip(ip) {
            return Err("local address, not checked".to_string());
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let addrs = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::lookup_host((host, port)),
    )
    .await
    .map_err(|_| "DNS lookup timed out".to_string())?
    .map_err(|e| e.to_string())?;
    let mut public = Vec::new();
    for addr in addrs {
        if !is_public_ip(addr.ip()) {
            return Err("local address, not checked".to_string());
        }
        public.push(addr);
    }
    if public.is_empty() {
        return Err("host could not be resolved".to_string());
    }
    Ok(public)
}

async fn public_get_follow(
    raw_url: &str,
    timeout: Duration,
    max_bytes: Option<usize>,
    method_head: bool,
) -> Result<(reqwest::StatusCode, Option<String>, Vec<u8>), String> {
    let mut current = validate_public_http_url(raw_url)?;
    for _hop in 0..=MAX_REDIRECTS {
        let addrs = resolve_public_addrs(&current).await?;
        let host = current.host_str().unwrap().to_string();
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(timeout)
            .user_agent(format!("HyperDeck/{}", hyperdeck_core::paths::VERSION));
        builder = builder.resolve_to_addrs(&host, &addrs);
        let client = builder.build().map_err(|e| e.to_string())?;
        let req = if method_head {
            client.head(current.as_str())
        } else {
            client.get(current.as_str())
        };
        let mut resp = req.send().await.map_err(|e| e.to_string())?;
        if resp.status().is_redirection() {
            if let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            {
                let next = current
                    .join(loc.trim())
                    .map_err(|_| "invalid redirect".to_string())?;
                current = validate_public_http_url(next.as_str())?;
                continue;
            }
            return Err("invalid redirect".to_string());
        }
        let status = resp.status();
        let ct = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if method_head {
            return Ok((status, ct, Vec::new()));
        }
        let mut buf = Vec::new();
        if let Some(limit) = max_bytes {
            while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
                if buf.len() + chunk.len() > limit {
                    return Err("response too large".to_string());
                }
                buf.extend_from_slice(&chunk);
            }
        }
        return Ok((status, ct, buf));
    }
    Err("too many redirects".to_string())
}

pub struct RadioBrowserDirectory;

static PREFERRED_MIRROR: RwLock<Option<String>> = RwLock::new(None);

impl RadioBrowserDirectory {
    async fn candidate_mirrors() -> Vec<String> {
        let mut list = Vec::new();
        let mut seen = HashSet::new();
        let mut add = |h: &str| {
            let t = h.trim().to_string();
            if !t.is_empty() && seen.insert(t.to_ascii_lowercase()) {
                list.push(t);
            }
        };
        if let Some(ref pref) = *PREFERRED_MIRROR.read().unwrap() {
            add(pref);
        }
        for m in FALLBACK_MIRRORS {
            add(m);
        }
        list
    }

    async fn get_directory_json(rel_path: &str) -> Result<String, String> {
        let hosts = Self::candidate_mirrors().await;
        for host in hosts {
            let url = format!("https://{}/json/{}", host, rel_path);
            if let Ok((st, _, bytes)) = public_get_follow(
                &url,
                Duration::from_secs(5),
                Some(MAX_DIRECTORY_BYTES),
                false,
            )
            .await
            {
                if st.is_success() {
                    let s = String::from_utf8_lossy(strip_utf8_bom(&bytes)).into_owned();
                    if s.trim_start().starts_with('[') {
                        *PREFERRED_MIRROR.write().unwrap() = Some(host);
                        return Ok(s);
                    }
                }
            }
        }
        Err("Could not reach radio-browser.info mirrors. Check your internet connection or try again shortly.".to_string())
    }

    pub async fn get_countries() -> Result<Vec<RadioCountryInfo>, String> {
        let json = Self::get_directory_json("countries?hidebroken=true").await?;
        Ok(Self::parse_countries(&json))
    }

    pub fn parse_countries(json_str: &str) -> Vec<RadioCountryInfo> {
        let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(json_str) else {
            return Vec::new();
        };
        let mut map: HashMap<String, RadioCountryInfo> = HashMap::new();
        for el in arr {
            let Some(code) = el
                .get("iso_3166_1")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| s.len() == 2)
                .map(str::to_ascii_uppercase)
            else {
                continue;
            };
            let Some(name) = el
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let count = el
                .get("stationcount")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if count <= 0 {
                continue;
            }
            if map.get(&code).is_none_or(|prev| count > prev.station_count) {
                map.insert(
                    code.clone(),
                    RadioCountryInfo {
                        code,
                        name: name.to_string(),
                        station_count: count,
                    },
                );
            }
        }
        let mut list: Vec<RadioCountryInfo> = map.into_values().collect();
        list.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
        list
    }

    pub async fn get_stations_by_country(
        country_code: &str,
        limit: usize,
    ) -> Result<Vec<RadioStationCandidate>, String> {
        let cc = country_code.trim().to_ascii_uppercase();
        if cc.len() != 2 || !cc.chars().all(|c| c.is_ascii_alphabetic()) {
            return Ok(Vec::new());
        }
        let max = if limit == 0 { 40 } else { limit.clamp(1, 100) };
        let rel = format!(
            "stations/search?countrycode={}&hidebroken=true&order=clickcount&reverse=true&limit={}",
            cc,
            max * 2
        );
        let json = Self::get_directory_json(&rel).await?;
        Ok(Self::parse_stations(&json, &cc, max))
    }

    pub fn parse_stations(json_str: &str, cc: &str, max: usize) -> Vec<RadioStationCandidate> {
        let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(json_str) else {
            return Vec::new();
        };
        let mut seen_urls = HashSet::new();
        let mut seen_names = HashSet::new();
        let mut out = Vec::new();
        let cc_lower = cc.to_ascii_lowercase();
        for el in arr {
            if out.len() >= max {
                break;
            }
            let stream_raw = el
                .get("url_resolved")
                .or_else(|| el.get("url"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let Ok(u) = validate_public_http_url(stream_raw) else {
                continue;
            };
            let stream_url = u.to_string();
            let label = el
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
                .trim()
                .to_string();
            if label.is_empty() {
                continue;
            }
            if !seen_urls.insert(stream_url.clone())
                || !seen_names.insert(label.to_ascii_lowercase())
            {
                continue;
            }
            let logo_url = el
                .get("favicon")
                .and_then(|v| v.as_str())
                .and_then(|s| validate_public_http_url(s).ok())
                .map(|u| u.to_string());
            let uuid = el
                .get("stationuuid")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("radio-{}-{}", cc_lower, out.len() + 1));
            out.push(RadioStationCandidate {
                id: uuid,
                label,
                stream_url,
                logo_url,
                click_count: el.get("clickcount").and_then(|v| v.as_i64()).unwrap_or(0),
                votes: el.get("votes").and_then(|v| v.as_i64()).unwrap_or(0),
            });
        }
        out
    }

    pub async fn check_streams(items: &[RadioCheckItem]) -> Vec<RadioCheckResult> {
        let mut out = Vec::with_capacity(items.len());
        for item in items.iter().take(40) {
            let id = item.id.clone();
            if validate_public_http_url(&item.stream_url).is_err() {
                out.push(RadioCheckResult {
                    id,
                    ok: false,
                    status: "local address, not checked".to_string(),
                });
                continue;
            }
            match public_get_follow(&item.stream_url, Duration::from_secs(4), Some(2048), false)
                .await
            {
                Ok((st, _, _)) if st.is_success() => out.push(RadioCheckResult {
                    id,
                    ok: true,
                    status: format!("OK ({})", st.as_u16()),
                }),
                Ok((st, _, _)) => out.push(RadioCheckResult {
                    id,
                    ok: false,
                    status: format!("HTTP {}", st.as_u16()),
                }),
                Err(e) => out.push(RadioCheckResult {
                    id,
                    ok: false,
                    status: e,
                }),
            }
        }
        out
    }
}

#[derive(Clone)]
struct CacheEntry {
    bytes: Vec<u8>,
    mime: String,
    expires_at: i64,
    is_fallback: bool,
    seq: u64,
}

pub struct RadioLogoCache {
    cache_dir: PathBuf,
    memory: Mutex<HashMap<String, CacheEntry>>,
    inflight: Mutex<HashMap<String, Arc<Notify>>>,
    seq: std::sync::atomic::AtomicU64,
}

impl Default for RadioLogoCache {
    fn default() -> Self {
        Self::new(None)
    }
}

impl RadioLogoCache {
    pub fn new(dir: Option<PathBuf>) -> Self {
        Self {
            cache_dir: dir.unwrap_or_else(|| AppPaths::resolve(None).local_dir.join("radio-logos")),
            memory: Mutex::new(HashMap::new()),
            inflight: Mutex::new(HashMap::new()),
            seq: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn cache_key(action: &DeckAction, allow_online_lookup: bool) -> String {
        let raw = format!(
            "{}|{}|{}|{}",
            action.id,
            action.label,
            action.icon.as_deref().unwrap_or(""),
            if allow_online_lookup { "1" } else { "0" }
        );
        hex_sha256(raw.as_bytes())
    }

    pub async fn get(&self, action: &DeckAction, allow_online_lookup: bool) -> RadioLogo {
        let key = Self::cache_key(action, allow_online_lookup);
        let now = now_unix_ms();
        if let Some(hit) = self
            .memory
            .lock()
            .unwrap()
            .get(&key)
            .filter(|e| e.expires_at > now)
            .cloned()
        {
            return RadioLogo {
                bytes: hit.bytes,
                mime: hit.mime,
                is_fallback: hit.is_fallback,
            };
        }

        let waiter = {
            let mut inf = self.inflight.lock().unwrap();
            if let Some(n) = inf.get(&key) {
                Some(n.clone())
            } else {
                inf.insert(key.clone(), Arc::new(Notify::new()));
                None
            }
        };
        if let Some(n) = waiter {
            let _ = tokio::time::timeout(Duration::from_secs(9), n.notified()).await;
            if let Some(hit) = self.memory.lock().unwrap().get(&key).cloned() {
                return RadioLogo {
                    bytes: hit.bytes,
                    mime: hit.mime,
                    is_fallback: hit.is_fallback,
                };
            }
        }

        let resolved = tokio::time::timeout(
            Duration::from_secs(8),
            self.resolve_and_cache(&key, action, allow_online_lookup),
        )
        .await
        .unwrap_or_else(|_| {
            let svg = build_monogram_svg(&action.label);
            let now2 = now_unix_ms();
            self.store_memory(&key, &svg, "image/svg+xml", now2 + FALLBACK_TTL_MS, true);
            RadioLogo {
                bytes: svg,
                mime: "image/svg+xml".to_string(),
                is_fallback: true,
            }
        });

        if let Some(n) = self.inflight.lock().unwrap().remove(&key) {
            n.notify_waiters();
        }
        resolved
    }

    async fn resolve_and_cache(
        &self,
        key: &str,
        action: &DeckAction,
        allow_online_lookup: bool,
    ) -> RadioLogo {
        let now = now_unix_ms();
        if let Some((bytes, mime)) = self.read_disk(key, now) {
            self.store_memory(key, &bytes, &mime, now + DISK_TTL_MS, false);
            return RadioLogo {
                bytes,
                mime,
                is_fallback: false,
            };
        }
        if let Some((bytes, mime)) = self.fetch_logo(action, allow_online_lookup).await {
            self.write_disk(key, &bytes, &mime);
            self.store_memory(key, &bytes, &mime, now + DISK_TTL_MS, false);
            return RadioLogo {
                bytes,
                mime,
                is_fallback: false,
            };
        }
        let svg = build_monogram_svg(&action.label);
        self.store_memory(key, &svg, "image/svg+xml", now + FALLBACK_TTL_MS, true);
        RadioLogo {
            bytes: svg,
            mime: "image/svg+xml".to_string(),
            is_fallback: true,
        }
    }

    async fn fetch_logo(
        &self,
        action: &DeckAction,
        allow_online_lookup: bool,
    ) -> Option<(Vec<u8>, String)> {
        if let Some(ref icon_url) = action.icon {
            if let Ok(u) = validate_public_http_url(icon_url) {
                if let Some(img) = download_raster(u.as_str()).await {
                    return Some(img);
                }
            }
        }
        if !allow_online_lookup {
            return None;
        }
        let q = clean_search_name(&action.label);
        if q.len() < 2 {
            return None;
        }
        let tunein = format!(
            "https://opml.radiotime.com/Search.ashx?query={}&types=station&render=json",
            urlencoding(&q)
        );
        if let Ok((st, _, body)) =
            public_get_follow(&tunein, Duration::from_secs(3), Some(256 * 1024), false).await
        {
            if st.is_success() {
                if let Ok(doc) = serde_json::from_slice::<Value>(&body) {
                    if let Some(arr) = doc.get("body").and_then(|v| v.as_array()) {
                        for item in arr.iter().take(6) {
                            let Some(img_url) = item.get("image").and_then(|v| v.as_str()) else {
                                continue;
                            };
                            let low = img_url.to_ascii_lowercase();
                            if low.contains("s0q.png") || low.contains("logod.png") {
                                continue;
                            }
                            if let Some(img) = download_raster(img_url).await {
                                return Some(img);
                            }
                        }
                    }
                }
            }
        }
        None
    }

    fn store_memory(
        &self,
        key: &str,
        bytes: &[u8],
        mime: &str,
        expires_at: i64,
        is_fallback: bool,
    ) {
        let mut mem = self.memory.lock().unwrap();
        let now = now_unix_ms();
        if mem.len() >= MAX_MEMORY_ENTRIES {
            mem.retain(|_, v| v.expires_at > now);
            while mem.len() >= MAX_MEMORY_ENTRIES {
                if let Some(old_k) = mem
                    .iter()
                    .min_by_key(|(_, v)| (v.expires_at, v.seq))
                    .map(|(k, _)| k.clone())
                {
                    mem.remove(&old_k);
                } else {
                    break;
                }
            }
        }
        let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        mem.insert(
            key.to_string(),
            CacheEntry {
                bytes: bytes.to_vec(),
                mime: mime.to_string(),
                expires_at,
                is_fallback,
                seq,
            },
        );
    }

    fn read_disk(&self, key: &str, now: i64) -> Option<(Vec<u8>, String)> {
        let meta_path = self.cache_dir.join(format!("{}.meta", key));
        let data_path = self.cache_dir.join(format!("{}.bin", key));
        let meta = std::fs::read_to_string(&meta_path).ok()?;
        let mut parts = meta.lines();
        let mime = parts.next()?.trim().to_string();
        let written: i64 = parts.next()?.trim().parse().ok()?;
        if now - written > DISK_TTL_MS {
            let _ = std::fs::remove_file(&meta_path);
            let _ = std::fs::remove_file(&data_path);
            return None;
        }
        let bytes = std::fs::read(&data_path).ok()?;
        (!bytes.is_empty()).then_some((bytes, mime))
    }

    fn write_disk(&self, key: &str, bytes: &[u8], mime: &str) {
        let _ = std::fs::create_dir_all(&self.cache_dir);
        if let Ok(entries) = std::fs::read_dir(&self.cache_dir) {
            let count = entries.filter_map(|e| e.ok()).count();
            if count > MAX_DISK_ENTRIES * 2 {
                // Keep directory bounded
                return;
            }
        }
        let meta_path = self.cache_dir.join(format!("{}.meta", key));
        let data_path = self.cache_dir.join(format!("{}.bin", key));
        let _ = std::fs::write(&data_path, bytes);
        let _ = std::fs::write(&meta_path, format!("{}\n{}", mime, now_unix_ms()));
    }
}

async fn download_raster(url: &str) -> Option<(Vec<u8>, String)> {
    let (st, ct, bytes) =
        public_get_follow(url, Duration::from_secs(4), Some(MAX_IMAGE_BYTES), false)
            .await
            .ok()?;
    if !st.is_success() || bytes.is_empty() {
        return None;
    }
    let mime = sniff_raster_mime(&bytes, ct.as_deref())?;
    Some((bytes, mime))
}

fn sniff_raster_mime(bytes: &[u8], ct: Option<&str>) -> Option<String> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png".to_string());
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg".to_string());
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp".to_string());
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif".to_string());
    }
    if let Some(c) = ct {
        let low = c.to_ascii_lowercase();
        if low.starts_with("image/") && !low.contains("svg") {
            return Some(low.split(';').next().unwrap_or("image/png").trim().to_string());
        }
    }
    None
}

pub fn build_monogram_svg(label: &str) -> Vec<u8> {
    let letters: String = label
        .split_whitespace()
        .filter_map(|w| w.chars().next())
        .filter(|c| c.is_alphanumeric())
        .take(2)
        .collect::<String>()
        .to_ascii_uppercase();
    let txt = if letters.is_empty() {
        "FM".to_string()
    } else {
        letters
    };
    let hash = Sha256::digest(label.as_bytes());
    let hue = ((hash[0] as u16) * 360 / 255) % 360;
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128"><rect width="128" height="128" rx="28" fill="hsl({},55%,28%)"/><text x="64" y="76" font-family="system-ui,-apple-system,sans-serif" font-size="48" font-weight="700" fill="#f8fafc" text-anchor="middle">{}</text></svg>"##,
        hue,
        escape_xml(&txt)
    )
    .into_bytes()
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn clean_search_name(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric() || *c == ' ')
        .collect::<String>()
        .trim()
        .to_string()
}

fn urlencoding(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn strip_utf8_bom(b: &[u8]) -> &[u8] {
    if b.starts_with(&[0xef, 0xbb, 0xbf]) {
        &b[3..]
    } else {
        b
    }
}

fn hex_sha256(bytes: &[u8]) -> String {
    let d = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in d {
        use std::fmt::Write;
        let _ = write!(&mut s, "{:02x}", b);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssrf_blocks_loopback_private_and_local_domains() {
        assert!(validate_public_http_url("http://127.0.0.1/stream").is_err());
        assert!(validate_public_http_url("http://192.168.1.50/radio").is_err());
        assert!(validate_public_http_url("http://nas.local/radio").is_err());
        assert!(validate_public_http_url("https://stream.example.org/live.mp3").is_ok());
        let svg = String::from_utf8(build_monogram_svg("BBC Radio 1")).unwrap();
        assert!(svg.contains(">BR<"));
    }
}
