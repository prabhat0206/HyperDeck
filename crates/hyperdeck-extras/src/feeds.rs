use chrono::DateTime;
use hyperdeck_core::config::{ConfigStore, FeedSource};
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_core::security::is_public_ip;
use hyperdeck_integrations::tool_process::run_tool;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::Notify;
use url::Url;

const MAX_PER_FEED: usize = 50;
const MAX_ITEMS: usize = 200;
const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const MAX_TITLE: usize = 300;
const INTERVAL_MS: i64 = 15 * 60 * 1000;
const LOCAL_SUFFIXES: &[&str] = &[".local", ".lan", ".home", ".internal", ".home.arpa", ".ts.net"];

static RFC822_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:[A-Za-z]+,?\s*)?(\d{1,2})\s+([A-Za-z]{3})[A-Za-z]*\.?\s+(\d{2,4})\s+(\d{1,2}):(\d{2})(?::(\d{2}))?\s*(.*)$").unwrap()
});

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedItem {
    pub id: String,
    pub title: String,
    pub source: String,
    pub published: i64,
    #[serde(skip_serializing)]
    pub link: Option<String>,
    pub category: String,
    pub openable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct FeedSnapshot {
    pub items: Vec<FeedItem>,
    pub updated: i64,
    pub errors: Vec<String>,
}

#[derive(Default)]
struct FeedState {
    items: Vec<FeedItem>,
    next_at: i64,
    error: Option<String>,
    etag: Option<String>,
    last_modified: Option<String>,
}

pub struct FeedMonitor {
    config: ConfigStore,
    feeds: Mutex<HashMap<String, FeedState>>,
    snap: RwLock<FeedSnapshot>,
    shutdown: Arc<Notify>,
}

impl FeedMonitor {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        Arc::new(Self {
            config,
            feeds: Mutex::new(HashMap::new()),
            snap: RwLock::new(FeedSnapshot::default()),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    pub fn snapshot(&self) -> FeedSnapshot {
        self.snap.read().unwrap().clone()
    }

    pub fn shown(&self) -> bool {
        self.config
            .get()
            .widgets(true)
            .into_iter()
            .any(|w| w.widget_type == "feeds")
    }

    pub fn open_allowed(&self) -> bool {
        self.config
            .get()
            .widgets(true)
            .into_iter()
            .any(|w| w.widget_type == "feeds" && w.opt_bool("open") == Some(true))
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                self.tick().await;
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
            }
        })
    }

    async fn tick(&self) {
        let sources = self.sources();
        let src_urls: HashSet<String> = sources.iter().map(|s| s.url.clone()).collect();
        self.feeds
            .lock()
            .unwrap()
            .retain(|k, _| src_urls.contains(k));
        if sources.is_empty() || !self.shown() {
            self.publish(&sources);
            return;
        }
        let now = now_unix_ms();
        for src in &sources {
            if !self.shown() {
                break;
            }
            if !self.sources().iter().any(|s| s.url == src.url) {
                continue;
            }
            let (due, etag, last_mod) = {
                let mut map = self.feeds.lock().unwrap();
                let st = map.entry(src.url.clone()).or_default();
                if now < st.next_at {
                    continue;
                }
                st.next_at = now + INTERVAL_MS;
                (true, st.etag.clone(), st.last_modified.clone())
            };
            if !due {
                continue;
            }
            let res = tokio::time::timeout(
                Duration::from_secs(20),
                feed_http_get(&src.url, etag.as_deref(), last_mod.as_deref()),
            )
            .await;
            let mut map = self.feeds.lock().unwrap();
            let Some(st) = map.get_mut(&src.url) else {
                continue;
            };
            match res {
                Ok(Ok(FetchRes::NotModified)) => {
                    st.error = None;
                }
                Ok(Ok(FetchRes::Ok {
                    body,
                    final_url,
                    etag,
                    last_modified,
                })) => match parse_feed(&body, &final_url, &src.url, MAX_PER_FEED) {
                    Ok(items) => {
                        st.items = items;
                        st.error = None;
                        st.etag = etag;
                        st.last_modified = last_modified;
                    }
                    Err(e) => {
                        st.error = Some(e);
                    }
                },
                Ok(Err(e)) => {
                    st.error = Some(e);
                }
                Err(_) => {
                    st.error = Some("no answer in 20 s".to_string());
                }
            }
        }
        let cur = self.sources();
        self.publish(&cur);
    }

    fn sources(&self) -> Vec<FeedSource> {
        let mut seen = HashSet::new();
        self.config
            .get()
            .feeds
            .into_iter()
            .filter(|f| !f.url.trim().is_empty() && seen.insert(f.url.clone()))
            .collect()
    }

    fn publish(&self, sources: &[FeedSource]) {
        let mut items = Vec::new();
        let mut errors = Vec::new();
        {
            let map = self.feeds.lock().unwrap();
            for src in sources {
                let Some(st) = map.get(&src.url) else {
                    continue;
                };
                let name = if !src.name.trim().is_empty() {
                    src.name.trim().to_string()
                } else {
                    Url::parse(&src.url)
                        .ok()
                        .and_then(|u| u.host_str().map(str::to_string))
                        .unwrap_or_else(|| "Feed".to_string())
                };
                let cat = src.category.trim().to_string();
                for it in &st.items {
                    let mut copy = it.clone();
                    copy.source = name.clone();
                    copy.category = cat.clone();
                    items.push(copy);
                }
                if let Some(ref e) = st.error {
                    errors.push(format!("{}: {}", name, e));
                }
            }
        }
        let mut indexed: Vec<(usize, FeedItem)> = items.into_iter().enumerate().collect();
        indexed.sort_by(|a, b| b.1.published.cmp(&a.1.published).then_with(|| a.0.cmp(&b.0)));
        let final_items: Vec<FeedItem> = indexed
            .into_iter()
            .map(|(_, it)| it)
            .take(MAX_ITEMS)
            .collect();
        *self.snap.write().unwrap() = FeedSnapshot {
            items: final_items,
            updated: now_unix_ms(),
            errors,
        };
    }

    pub async fn open(&self, id: &str) -> Option<String> {
        if !self.open_allowed() {
            return Some(
                r#"Opening articles is off: turn on "Open articles on the PC" in the News feeds widget's settings"#.to_string(),
            );
        }
        if id.is_empty() {
            return Some("That headline is no longer in the list".to_string());
        }
        let item = self
            .snap
            .read()
            .unwrap()
            .items
            .iter()
            .find(|i| i.id == id)
            .cloned();
        let Some(item) = item else {
            return Some("That headline is no longer in the list".to_string());
        };
        let Some(link) = item.link.as_deref().and_then(safe_link) else {
            return Some("This headline has no link".to_string());
        };
        let bin = if cfg!(target_os = "macos") {
            "/usr/bin/open"
        } else {
            "xdg-open"
        };
        match run_tool(bin, &[link.as_str()], Duration::from_secs(15), None, &[]).await {
            Ok(out) if out.exit_code == 0 => None,
            _ => Some("Could not open it on the computer".to_string()),
        }
    }
}

enum FetchRes {
    NotModified,
    Ok {
        body: Vec<u8>,
        final_url: Url,
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

fn is_private_addr(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let b = v4.octets();
            b[0] == 10
                || (b[0] == 172 && (16..=31).contains(&b[1]))
                || (b[0] == 192 && b[1] == 168)
                || (b[0] == 100 && (b[1] & 0xC0) == 64)
        }
        IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

fn addr_allowed(ip: IpAddr, allow_private: bool) -> bool {
    let ip = match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        other => other,
    };
    if is_public_ip(ip) {
        return true;
    }
    allow_private && is_private_addr(ip)
}

fn is_local_name(host: &str) -> bool {
    let h = host.trim_end_matches('.');
    h.parse::<IpAddr>().is_ok()
        || !h.contains('.')
        || LOCAL_SUFFIXES
            .iter()
            .any(|s| h.to_ascii_lowercase().ends_with(s))
}

fn parse_target(raw: &str) -> Option<Url> {
    let mut t = raw.trim().to_string();
    if t.is_empty() || t.len() > 2048 {
        return None;
    }
    if t.len() >= 7 && t[..7].eq_ignore_ascii_case("feed://") {
        t = format!("https://{}", &t[7..]);
    }
    let u = Url::parse(&t).ok()?;
    if u.scheme() != "http" && u.scheme() != "https" {
        return None;
    }
    if !u.username().is_empty() || u.password().is_some() {
        return None;
    }
    Some(u)
}

async fn feed_http_get(
    configured: &str,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> Result<FetchRes, String> {
    let first = parse_target(configured)
        .ok_or_else(|| "the address must start with http:// or https://".to_string())?;
    let first_host = first.host_str().unwrap_or("").to_string();
    let mut uri = first.clone();

    for hop in 0..=MAX_REDIRECTS {
        let host = uri.host_str().ok_or_else(|| "missing host".to_string())?.to_string();
        let port = uri.port_or_known_default().unwrap_or(443);
        let allow_private = host.eq_ignore_ascii_case(&first_host) && is_local_name(&first_host);
        let addrs: Vec<SocketAddr> = if let Ok(lit) = host.parse::<IpAddr>() {
            if !addr_allowed(lit, allow_private) {
                return Err(format!("refused: {} is not a public address", host));
            }
            vec![SocketAddr::new(lit, port)]
        } else {
            let raw_addrs = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::lookup_host((host.as_str(), port)),
            )
            .await
            .map_err(|_| "DNS lookup timed out".to_string())?
            .map_err(|e| e.to_string())?;
            let allowed: Vec<SocketAddr> = raw_addrs
                .filter(|a| addr_allowed(a.ip(), allow_private))
                .collect();
            if allowed.is_empty() {
                return Err(if allow_private {
                    "refused: the address is this computer or not routable".to_string()
                } else {
                    format!("refused: {} is not a public address", host)
                });
            }
            allowed
        };

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .resolve_to_addrs(&host, &addrs)
            .user_agent(format!("HyperDeck/{}", hyperdeck_core::paths::VERSION))
            .build()
            .map_err(|e| e.to_string())?;

        let mut req = client.get(uri.as_str()).header(
            reqwest::header::ACCEPT,
            "application/rss+xml, application/atom+xml, application/xml;q=0.9, text/xml;q=0.8, */*;q=0.1",
        );
        if hop == 0 {
            if let Some(et) = etag {
                req = req.header(reqwest::header::IF_NONE_MATCH, et);
            }
            if let Some(lm) = last_modified {
                req = req.header(reqwest::header::IF_MODIFIED_SINCE, lm);
            }
        }
        let mut res = req.send().await.map_err(|e| e.to_string())?;
        let status = res.status();
        if status.is_redirection() {
            if hop >= MAX_REDIRECTS {
                return Err("too many redirects".to_string());
            }
            let loc = res
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| format!("HTTP {} without a Location", status.as_u16()))?;
            let next = uri
                .join(loc.trim())
                .ok()
                .and_then(|u| parse_target(u.as_str()))
                .ok_or_else(|| "redirected to an address that is not http(s)".to_string())?;
            uri = next;
            continue;
        }
        if status == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(FetchRes::NotModified);
        }
        if !status.is_success() {
            return Err(format!("HTTP {}", status.as_u16()));
        }
        if res.content_length().is_some_and(|n| n > MAX_BYTES as u64) {
            return Err("the feed is larger than 4 MB".to_string());
        }
        let out_etag = res
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let out_lm = res
            .headers()
            .get(reqwest::header::LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let mut buf = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
            if buf.len() + chunk.len() > MAX_BYTES {
                return Err("the feed is larger than 4 MB".to_string());
            }
            buf.extend_from_slice(&chunk);
        }
        return Ok(FetchRes::Ok {
            body: buf,
            final_url: uri,
            etag: out_etag,
            last_modified: out_lm,
        });
    }
    Err("too many redirects".to_string())
}

// --- Zero-DTD Safe RSS / RDF / Atom XML Parser ---

#[derive(Debug, Clone)]
struct XmlElem {
    local: String,
    attrs: HashMap<String, String>,
    text: String,
    children: Vec<XmlElem>,
}

impl XmlElem {
    fn child(&self, local: &str) -> Option<&XmlElem> {
        self.children.iter().find(|c| c.local == local)
    }

    fn all_text(&self) -> String {
        let mut s = self.text.clone();
        for c in &self.children {
            let ct = c.all_text();
            if !ct.is_empty() {
                if !s.is_empty() {
                    s.push(' ');
                }
                s.push_str(&ct);
            }
        }
        s
    }
}

pub fn parse_feed(
    bytes: &[u8],
    base_uri: &Url,
    feed_key: &str,
    max: usize,
) -> Result<Vec<FeedItem>, String> {
    let text = String::from_utf8_lossy(bytes);
    let root = parse_xml_root(&text).ok_or_else(|| "not an RSS or Atom feed".to_string())?;
    let atom = match root.local.as_str() {
        "feed" => true,
        "rss" | "RDF" => false,
        _ => return Err("not an RSS or Atom feed".to_string()),
    };

    let target_tag = if atom { "entry" } else { "item" };
    let mut entries = Vec::new();
    collect_descendants(&root, target_tag, &mut entries);

    let mut items = Vec::new();
    for e in entries {
        let title_raw = if atom {
            e.child("title").map(|t| {
                let is_html = t.attrs.get("type").is_some_and(|x| x == "html");
                clean_title(&t.all_text(), is_html)
            }).unwrap_or_default()
        } else {
            e.child("title")
                .map(|t| clean_title(&t.all_text(), true))
                .unwrap_or_default()
        };

        let link = if atom {
            atom_link(e, base_uri, root.attrs.get("xml:base").map(String::as_str))
        } else {
            rss_link(e, base_uri)
        };
        let key_opt = if atom {
            e.child("id").map(|c| c.all_text())
        } else {
            e.child("guid").map(|c| c.all_text())
        }
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
        let key = key_opt
            .or_else(|| link.clone())
            .unwrap_or_else(|| title_raw.clone());
        let title = if title_raw.is_empty() {
            link.as_deref()
                .and_then(|l| Url::parse(l).ok())
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_default()
        } else {
            title_raw
        };
        if title.is_empty() {
            continue;
        }
        let date_str = if atom {
            e.child("published")
                .or_else(|| e.child("updated"))
                .map(|c| c.all_text())
        } else {
            e.child("pubDate")
                .or_else(|| e.child("date"))
                .map(|c| c.all_text())
        };
        let openable = link.is_some();
        items.push(FeedItem {
            id: id_of(feed_key, &key),
            title,
            source: String::new(),
            published: date_str.as_deref().map(parse_date_ms).unwrap_or(0),
            link,
            category: String::new(),
            openable,
        });
        if items.len() >= max {
            break;
        }
    }
    Ok(items)
}

fn collect_descendants<'a>(el: &'a XmlElem, local: &str, out: &mut Vec<&'a XmlElem>) {
    if el.local == local {
        out.push(el);
    }
    for c in &el.children {
        collect_descendants(c, local, out);
    }
}

fn atom_link(entry: &XmlElem, feed_uri: &Url, root_base: Option<&str>) -> Option<String> {
    let mut base = feed_uri.clone();
    if let Some(rb) = root_base {
        if let Ok(u) = base.join(rb.trim()) {
            base = u;
        }
    }
    if let Some(eb) = entry.attrs.get("xml:base") {
        if let Ok(u) = base.join(eb.trim()) {
            base = u;
        }
    }
    let links: Vec<&XmlElem> = entry.children.iter().filter(|c| c.local == "link").collect();
    let chosen = links
        .iter()
        .find(|l| matches!(l.attrs.get("rel").map(String::as_str), None | Some("alternate")))
        .or_else(|| links.first())?;
    let href = chosen.attrs.get("href")?;
    let mut link_base = base;
    if let Some(lb) = chosen.attrs.get("xml:base") {
        if let Ok(u) = link_base.join(lb.trim()) {
            link_base = u;
        }
    }
    absolute_safe(href, &link_base)
}

fn rss_link(entry: &XmlElem, base_uri: &Url) -> Option<String> {
    if let Some(l) = entry
        .child("link")
        .and_then(|c| absolute_safe(&c.all_text(), base_uri))
    {
        return Some(l);
    }
    if let Some(guid) = entry.child("guid") {
        if !guid
            .attrs
            .get("isPermaLink")
            .is_some_and(|v| v.eq_ignore_ascii_case("false"))
        {
            return absolute_safe(&guid.all_text(), base_uri);
        }
    }
    None
}

fn absolute_safe(href: &str, base: &Url) -> Option<String> {
    let t = href.trim();
    if t.is_empty() {
        return None;
    }
    let u = base.join(t).ok()?;
    safe_link(u.as_str()).map(|x| x.to_string())
}

fn safe_link(raw: &str) -> Option<Url> {
    if raw.len() > 4096 {
        return None;
    }
    let u = Url::parse(raw.trim()).ok()?;
    if u.scheme() == "http" || u.scheme() == "https" {
        Some(u)
    } else {
        None
    }
}

fn id_of(feed_key: &str, item_key: &str) -> String {
    let d = Sha256::digest(format!("{}\n{}", feed_key, item_key).as_bytes());
    let mut s = String::with_capacity(16);
    for b in &d[..8] {
        use std::fmt::Write;
        let _ = write!(&mut s, "{:02x}", b);
    }
    s
}

fn clean_title(raw: &str, decode_html: bool) -> String {
    let mut s = if raw.len() > 8 * MAX_TITLE {
        raw.chars().take(8 * MAX_TITLE).collect()
    } else {
        raw.to_string()
    };
    if decode_html {
        s = decode_entities(&strip_tags(&s));
    }
    let mut out = String::new();
    let mut space = false;
    for ch in s.chars() {
        let code = ch as u32;
        if ch.is_whitespace() || ch.is_control() {
            space = !out.is_empty();
            continue;
        }
        if (0x202A..=0x202E).contains(&code)
            || (0x2066..=0x2069).contains(&code)
            || matches!(code, 0x200E | 0x200F | 0x061C | 0xFEFF)
        {
            continue;
        }
        if space {
            out.push(' ');
            space = false;
        }
        out.push(ch);
        if out.chars().count() >= MAX_TITLE {
            out.push('…');
            break;
        }
    }
    out
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        let after = &rest[lt + 1..];
        let Some(gt) = after.find('>') else {
            out.push('<');
            out.push_str(after);
            return out;
        };
        out.push(' ');
        rest = &after[gt + 1..];
    }
    out.push_str(rest);
    out
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';').filter(|&i| i <= 10) {
            let ent = &after[..semi];
            let decoded = match ent {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    u32::from_str_radix(&ent[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn parse_xml_root(input: &str) -> Option<XmlElem> {
    let mut stack: Vec<XmlElem> = Vec::new();
    let mut root: Option<XmlElem> = None;
    let mut rest = input.trim_start_matches('\u{feff}');

    while !rest.is_empty() {
        if rest.starts_with("<!--") {
            let end = rest.find("-->")?;
            rest = &rest[end + 3..];
            continue;
        }
        if rest.starts_with("<![CDATA[") {
            let end = rest.find("]]>")?;
            if let Some(top) = stack.last_mut() {
                top.text.push_str(&rest[9..end]);
            }
            rest = &rest[end + 3..];
            continue;
        }
        if rest.starts_with("<?") {
            let end = rest.find("?>")?;
            rest = &rest[end + 2..];
            continue;
        }
        if rest.starts_with("<!") {
            let end = rest.find('>')?;
            rest = &rest[end + 1..];
            continue;
        }
        if let Some(lt) = rest.find('<') {
            if lt > 0 {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&decode_entities(&rest[..lt]));
                }
                rest = &rest[lt..];
                continue;
            }
            // Starts with '<'
            if rest.starts_with("</") {
                let gt = rest.find('>')?;
                let raw_name = rest[2..gt].trim();
                let local = raw_name.rsplit(':').next().unwrap_or(raw_name).to_string();
                rest = &rest[gt + 1..];
                if let Some(closed) = stack.pop() {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(closed);
                    } else if root.is_none() && closed.local == local {
                        root = Some(closed);
                        break;
                    }
                }
                continue;
            }
            let gt = find_tag_end(rest)?;
            let inside = &rest[1..gt];
            let self_closing = inside.ends_with('/');
            let body = inside.trim_end_matches('/').trim();
            rest = &rest[gt + 1..];
            if body.is_empty() {
                continue;
            }
            let mut split_idx = body.len();
            for (i, ch) in body.char_indices() {
                if ch.is_whitespace() {
                    split_idx = i;
                    break;
                }
            }
            let raw_name = &body[..split_idx];
            let local = raw_name.rsplit(':').next().unwrap_or(raw_name).to_string();
            let attrs = parse_attrs(&body[split_idx..]);
            let elem = XmlElem {
                local,
                attrs,
                text: String::new(),
                children: Vec::new(),
            };
            if self_closing {
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(elem);
                } else if root.is_none() {
                    root = Some(elem);
                    break;
                }
            } else {
                stack.push(elem);
            }
        } else {
            break;
        }
    }
    root.or_else(|| stack.into_iter().next())
}

fn find_tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (i, ch) in s.char_indices() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == '>' => return Some(i),
            None => {}
        }
    }
    None
}

fn parse_attrs(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut rest = raw.trim();
    while !rest.is_empty() {
        let Some(eq) = rest.find('=') else { break };
        let key = rest[..eq].trim().to_string();
        rest = rest[eq + 1..].trim_start();
        if let Some(q) = rest.chars().next().filter(|&c| c == '"' || c == '\'') {
            let after = &rest[1..];
            if let Some(end) = after.find(q) {
                map.insert(key, decode_entities(&after[..end]));
                rest = after[end + 1..].trim_start();
                continue;
            }
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        map.insert(key, decode_entities(&rest[..end]));
        rest = rest[end..].trim_start();
    }
    map
}

fn parse_date_ms(raw: &str) -> i64 {
    let s = raw.trim();
    if s.is_empty() {
        return 0;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return dt.timestamp_millis();
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(s) {
        return dt.timestamp_millis();
    }
    if let Some(cap) = RFC822_RE.captures(s) {
        let day: u32 = cap[1].parse().unwrap_or(1);
        let mon_str = cap[2].to_ascii_lowercase();
        let mon = ["jan","feb","mar","apr","may","jun","jul","aug","sep","oct","nov","dec"]
            .iter()
            .position(|&m| m == mon_str)
            .map(|i| (i + 1) as u32)
            .unwrap_or(1);
        let mut yr: i32 = cap[3].parse().unwrap_or(1970);
        if yr < 100 {
            yr += if yr >= 70 { 1900 } else { 2000 };
        }
        let hr: u32 = cap[4].parse().unwrap_or(0);
        let min: u32 = cap[5].parse().unwrap_or(0);
        let sec: u32 = cap.get(6).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
        if let Some(nd) = chrono::NaiveDate::from_ymd_opt(yr, mon, day)
            .and_then(|d| d.and_hms_opt(hr.min(23), min.min(59), sec.min(59)))
        {
            return nd.and_utc().timestamp_millis();
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rss_and_atom_feeds_safely() {
        let rss = br#"<?xml version="1.0"?>
        <!DOCTYPE rss PUBLIC "-//W3C//DTD RSS//EN" "http://evil.invalid/dtd">
        <rss version="2.0"><channel><item>
          <title><![CDATA[Hello <b>World</b> &amp; Friends]]></title>
          <link>https://example.com/news/1</link>
          <guid>item-1</guid>
          <pubDate>Tue, 01 Dec 2026 10:00:00 GMT</pubDate>
        </item></channel></rss>"#;
        let base = Url::parse("https://example.com/feed.xml").unwrap();
        let items = parse_feed(rss, &base, "https://example.com/feed.xml", 10).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Hello World & Friends");
        assert!(items[0].openable);
        assert!(items[0].published > 0);
    }
}
