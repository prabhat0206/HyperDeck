use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::paths::now_unix_ms;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

static LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"v_(\w+)="([^"]*)""#).unwrap());
static CODE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:sh|sz|bj)[0-9]{6}|hk[0-9]{5}|us[a-z][a-z0-9]{0,7})$").unwrap()
});
static GUBA_LIST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)var article_list\s*=\s*(\{.*?\});").unwrap());
static GUBA_CODE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]{6}$").unwrap());

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StockQuote {
    pub code: String,
    pub name: String,
    pub price: f64,
    pub prev_close: f64,
    pub change: f64,
    pub change_pct: f64,
    pub market: String,
    pub time: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub english_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MinuteResult {
    pub points: Option<Vec<Vec<Value>>>,
    pub prev_close: f64,
    pub date: String,
    pub updated: i64,
    pub error: Option<String>,
}

pub struct StockService {
    config: ConfigStore,
    http: reqwest::Client,
    cache: Mutex<HashMap<String, StockQuote>>,
    meta: Mutex<(String, i64, i64, Option<String>)>,
    fetch_gate: AsyncMutex<()>,
    minutes: Mutex<HashMap<String, (i64, MinuteResult)>>,
    minute_gate: AsyncMutex<()>,
}

impl StockService {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(6))
            .build()
            .expect("stock http client");
        Arc::new(Self {
            config,
            http,
            cache: Mutex::new(HashMap::new()),
            meta: Mutex::new((String::new(), 0, 0, None)),
            fetch_gate: AsyncMutex::new(()),
            minutes: Mutex::new(HashMap::new()),
            minute_gate: AsyncMutex::new(()),
        })
    }

    pub fn normalize_code(code: &str) -> Option<String> {
        let v = code.trim().to_ascii_lowercase();
        CODE_RE.is_match(&v).then_some(v)
    }

    fn sanitize(code: &str) -> String {
        if let Some(rest) = code.strip_prefix("us") {
            format!("us{}", rest.to_ascii_uppercase())
        } else {
            code.to_string()
        }
    }

    pub async fn snapshot(&self) -> (Vec<StockQuote>, i64, Option<String>) {
        let list = self.config.get().stocks;
        if list.is_empty() {
            return (Vec::new(), 0, None);
        }
        let key = list.join(",");
        let need_fetch = {
            let m = self.meta.lock().unwrap();
            let now = now_unix_ms();
            m.0 != key || now - m.1 > 15_000
        };
        if need_fetch {
            let _g = self.fetch_gate.lock().await;
            let now = now_unix_ms();
            let due = {
                let m = self.meta.lock().unwrap();
                m.0 != key || now - m.1 > 15_000
            };
            if due {
                self.cache.lock().unwrap().retain(|k, _| list.contains(k));
                let joined: Vec<String> = list.iter().map(|s| Self::sanitize(s)).collect();
                let url = format!("https://qt.gtimg.cn/q={}", joined.join(","));
                let (updated, err) = match self.http.get(&url).send().await {
                    Ok(r) if r.status().is_success() => match r.bytes().await {
                        Ok(bytes) => {
                            let text = decode_gb18030_str(&bytes);
                            let mut next = HashMap::new();
                            for cap in LINE_RE.captures_iter(&text) {
                                let parts: Vec<&str> = cap[2].split('~').collect();
                                if let Some(q) = parse_quote(&cap[1], &parts) {
                                    if list.contains(&q.code) {
                                        next.insert(q.code.clone(), q);
                                    }
                                }
                            }
                            if next.is_empty() {
                                (
                                    self.meta.lock().unwrap().2,
                                    Some("no quotes".to_string()),
                                )
                            } else {
                                let count = next.len();
                                let mut c = self.cache.lock().unwrap();
                                for (k, q) in next {
                                    c.insert(k, q);
                                }
                                if count == list.len() {
                                    (now, None)
                                } else {
                                    (
                                        self.meta.lock().unwrap().2,
                                        Some("incomplete quotes".to_string()),
                                    )
                                }
                            }
                        }
                        Err(_) => (
                            self.meta.lock().unwrap().2,
                            Some("fetch failed".to_string()),
                        ),
                    },
                    _ => (
                        self.meta.lock().unwrap().2,
                        Some("fetch failed".to_string()),
                    ),
                };
                *self.meta.lock().unwrap() = (key, now, updated, err);
            }
        }

        let cache = self.cache.lock().unwrap();
        let quotes: Vec<StockQuote> = list
            .iter()
            .filter_map(|c| cache.get(c).cloned())
            .collect();
        let (_, _, updated_at, err) = self.meta.lock().unwrap().clone();
        (quotes, updated_at, err)
    }

    pub async fn minutes(&self, code: &str) -> MinuteResult {
        let Some(selected) = Self::normalize_code(code) else {
            return MinuteResult {
                points: None,
                prev_close: 0.0,
                date: String::new(),
                updated: 0,
                error: Some("code not in watchlist".to_string()),
            };
        };
        let watchlist = self.config.get().stocks;
        if !watchlist.contains(&selected) {
            return MinuteResult {
                points: None,
                prev_close: 0.0,
                date: String::new(),
                updated: 0,
                error: Some("code not in watchlist".to_string()),
            };
        }
        let now = now_unix_ms();
        {
            let mut mins = self.minutes.lock().unwrap();
            mins.retain(|k, _| watchlist.contains(k));
            if let Some((at, res)) = mins.get(&selected) {
                if now - *at < 30_000 {
                    return res.clone();
                }
            }
        }
        let _g = self.minute_gate.lock().await;
        let now2 = now_unix_ms();
        if let Some((at, res)) = self.minutes.lock().unwrap().get(&selected) {
            if now2 - *at < 30_000 {
                return res.clone();
            }
        }
        let previous = self
            .minutes
            .lock()
            .unwrap()
            .get(&selected)
            .map(|x| x.1.clone());
        let san = Self::sanitize(&selected);
        let url = format!(
            "https://proxy.finance.qq.com/ifzqgtimg/appstock/app/minute/query?code={}",
            san
        );
        let result = match self.http.get(&url).send().await {
            Ok(r) if r.status().is_success() => match r.json::<Value>().await {
                Ok(doc) => parse_minutes(&doc, &san, now2).unwrap_or_else(|| {
                    stale_or_failed(previous.as_ref())
                }),
                Err(_) => stale_or_failed(previous.as_ref()),
            },
            _ => stale_or_failed(previous.as_ref()),
        };
        self.minutes
            .lock()
            .unwrap()
            .insert(selected, (now2, result.clone()));
        result
    }
}

fn stale_or_failed(previous: Option<&MinuteResult>) -> MinuteResult {
    if let Some(mut p) = previous.filter(|x| x.points.is_some()).cloned() {
        p.error = Some("stale".to_string());
        p
    } else {
        MinuteResult {
            points: None,
            prev_close: 0.0,
            date: String::new(),
            updated: 0,
            error: Some("fetch failed".to_string()),
        }
    }
}

fn parse_minutes(doc: &Value, san: &str, now: i64) -> Option<MinuteResult> {
    let node = doc.get("data")?.get(san)?;
    let root = node.get("data")?;
    let date = root
        .get("date")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let arr = root.get("data")?.as_array()?;
    let mut pts = Vec::new();
    for row in arr {
        let Some(line) = row.as_str() else { continue };
        let mut parts = line.split(' ');
        let (Some(hhmm), Some(p_str)) = (parts.next(), parts.next()) else {
            continue;
        };
        if let Ok(p) = p_str.parse::<f64>() {
            if p.is_finite() && p > 0.0 {
                pts.push(vec![json!(hhmm), json!(p)]);
            }
        }
    }
    if pts.is_empty() {
        return None;
    }
    let prev = node
        .get("qt")
        .and_then(|q| q.get(san))
        .and_then(|a| a.get(4))
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n > 0.0)
        .unwrap_or(0.0);
    Some(MinuteResult {
        points: Some(pts),
        prev_close: prev,
        date,
        updated: now,
        error: None,
    })
}

fn decode_gb18030_str(bytes: &[u8]) -> String {
    #[cfg(target_os = "macos")]
    {
        if let Some(s) = hyperdeck_macos::sys_ffi::decode_gb18030(bytes) {
            return s;
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

pub fn parse_quote(code: &str, f: &[&str]) -> Option<StockQuote> {
    let norm = StockService::normalize_code(code)?;
    if f.len() < 34 {
        return None;
    }
    let price = parse_d(f[3]);
    if price <= 0.0 {
        return None;
    }
    let market = match &norm[..2] {
        "hk" => "HK",
        "us" => "US",
        _ => "A",
    };
    let en = if (market == "HK" || market == "US") && f.len() > 46 {
        let s = f[46].trim();
        (!s.is_empty()).then(|| s.to_string())
    } else {
        None
    };
    Some(StockQuote {
        code: norm,
        name: f[1].trim().to_string(),
        price,
        prev_close: parse_d(f[4]),
        change: parse_d(f[31]),
        change_pct: parse_d(f[32]),
        market: market.to_string(),
        time: f[30].to_string(),
        english_name: en,
    })
}

fn parse_d(s: &str) -> f64 {
    s.trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
}

// --- East Money Guba Feed ---

const GUBA_MAX_POSTS: usize = 15;
const GUBA_CACHE_MS: i64 = 10 * 60 * 1000;
const GUBA_RETRY_MS: i64 = 5 * 60 * 1000;

#[derive(Clone)]
struct GubaEntry {
    updated: i64,
    posts: Option<Vec<Value>>,
    error: Option<String>,
}

pub struct GubaFeed {
    http: reqwest::Client,
    cache: Mutex<HashMap<String, (i64, GubaEntry)>>,
    gate: AsyncMutex<()>,
}

impl Default for GubaFeed {
    fn default() -> Self {
        Self::new()
    }
}

impl GubaFeed {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(3))
            .build()
            .expect("guba http client");
        Self {
            http,
            cache: Mutex::new(HashMap::new()),
            gate: AsyncMutex::new(()),
        }
    }

    pub async fn latest(
        &self,
        code: Option<&str>,
        count: i32,
    ) -> (Option<Vec<Value>>, i64, Option<String>) {
        let code = code.unwrap_or("").trim();
        if !GUBA_CODE_RE.is_match(code) {
            return (None, 0, Some("bad code".to_string()));
        }
        let max_count = count.clamp(1, GUBA_MAX_POSTS as i32) as usize;
        let now = now_unix_ms();
        let prev = {
            let cache = self.cache.lock().unwrap();
            if let Some((attempted, entry)) = cache.get(code) {
                let ttl = if entry.error.is_none() {
                    GUBA_CACHE_MS
                } else {
                    GUBA_RETRY_MS
                };
                if now - *attempted < ttl {
                    return (
                        entry
                            .posts
                            .as_ref()
                            .map(|p| p.iter().take(max_count).cloned().collect()),
                        entry.updated,
                        entry.error.clone(),
                    );
                }
                Some(entry.clone())
            } else {
                None
            }
        };

        let _g = self.gate.lock().await;
        let now2 = now_unix_ms();
        {
            let cache = self.cache.lock().unwrap();
            if let Some((attempted, entry)) = cache.get(code) {
                let ttl = if entry.error.is_none() {
                    GUBA_CACHE_MS
                } else {
                    GUBA_RETRY_MS
                };
                if now2 - *attempted < ttl {
                    return (
                        entry
                            .posts
                            .as_ref()
                            .map(|p| p.iter().take(max_count).cloned().collect()),
                        entry.updated,
                        entry.error.clone(),
                    );
                }
            }
        }

        let posts = match self.fetch_page(code).await {
            Some(p) => Some(p),
            None => self.fetch_api(code).await,
        };
        let entry = match posts {
            Some(p) => GubaEntry {
                updated: now2,
                posts: Some(p),
                error: None,
            },
            None => GubaEntry {
                updated: prev.as_ref().map(|p| p.updated).unwrap_or(0),
                posts: prev.as_ref().and_then(|p| p.posts.clone()),
                error: Some(if prev.as_ref().and_then(|p| p.posts.as_ref()).is_some() {
                    "stale".to_string()
                } else {
                    "fetch failed".to_string()
                }),
            },
        };
        {
            let mut cache = self.cache.lock().unwrap();
            if !cache.contains_key(code) && cache.len() >= 128 {
                if let Some(old_k) = cache
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(k, _)| k.clone())
                {
                    cache.remove(&old_k);
                }
            }
            cache.insert(code.to_string(), (now2, entry.clone()));
        }
        (
            entry
                .posts
                .map(|p| p.into_iter().take(max_count).collect()),
            entry.updated,
            entry.error,
        )
    }

    async fn fetch_page(&self, code: &str) -> Option<Vec<Value>> {
        let url = format!("https://guba.eastmoney.com/list,{},f.html", code);
        let html = self
            .http
            .get(&url)
            .header(
                reqwest::header::USER_AGENT,
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
            )
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .text()
            .await
            .ok()?;
        let cap = GUBA_LIST_RE.captures(&html)?;
        let doc: Value = serde_json::from_str(&cap[1]).ok()?;
        read_posts(&doc)
    }

    async fn fetch_api(&self, code: &str) -> Option<Vec<Value>> {
        let url = format!(
            "https://gbapi.eastmoney.com/webarticlelist/api/Article/Articlelist?code={}&type=0&ps={}",
            code, GUBA_MAX_POSTS
        );
        let doc: Value = self
            .http
            .get(&url)
            .header(
                reqwest::header::USER_AGENT,
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
            )
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .await
            .ok()?;
        read_posts(&doc)
    }
}

fn read_posts(root: &Value) -> Option<Vec<Value>> {
    let arr = root.get("re")?.as_array()?;
    let mut posts = Vec::new();
    for a in arr {
        if posts.len() >= GUBA_MAX_POSTS {
            break;
        }
        let Some(obj) = a.as_object() else { continue };
        if obj
            .get("post_top_status")
            .and_then(|v| v.as_i64())
            .is_some_and(|s| s != 0)
        {
            continue;
        }
        let s_field = |name: &str| -> String {
            match obj.get(name) {
                Some(Value::String(s)) => s.clone(),
                Some(v) => v.to_string(),
                None => String::new(),
            }
        };
        posts.push(json!({
            "id": s_field("post_id"),
            "title": s_field("post_title"),
            "author": s_field("user_nickname"),
            "time": s_field("post_publish_time"),
            "reads": obj.get("post_click_count").and_then(|v| v.as_i64()).unwrap_or(0),
            "comments": obj.get("post_comment_count").and_then(|v| v.as_i64()).unwrap_or(0),
        }));
    }
    Some(posts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_stock_codes_and_parses_tencent_row() {
        assert_eq!(StockService::normalize_code("  SH600519 "), Some("sh600519".to_string()));
        assert_eq!(StockService::normalize_code("bad$code"), None);
        let mut fields = vec![""; 50];
        fields[1] = "Apple";
        fields[3] = "230.5";
        fields[4] = "228.0";
        fields[30] = "2026-12-01";
        fields[31] = "2.5";
        fields[32] = "1.10";
        fields[46] = "Apple Inc.";
        let q = parse_quote("usAAPL", &fields).unwrap();
        assert_eq!(q.market, "US");
        assert_eq!(q.english_name.as_deref(), Some("Apple Inc."));
    }
}
