use futures_util::{SinkExt, StreamExt};
use hyperdeck_core::config::{AgentConfig, ConfigStore, HomeAssistantConfig, WidgetConfig};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use url::Url;

const MAX_ITEMS: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HaListing {
    pub id: String,
    pub name: String,
    pub switchable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HaEntity {
    pub id: String,
    pub state: String,
    pub name: String,
    pub unit: Option<String>,
    pub device_class: Option<String>,
    pub icon: Option<String>,
    pub changed: i64,
}

#[derive(Clone)]
struct DnsEntry {
    ips: Vec<String>,
    at: Instant,
    found: Instant,
}

static RESOLVED_LOCAL: LazyLock<Mutex<HashMap<String, DnsEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub struct HaAddress;

impl HaAddress {
    const KEEP_FOUND: Duration = Duration::from_secs(6 * 3600);

    pub fn for_phone(url: Option<&str>) -> Option<String> {
        let text = url?.trim();
        let u = Url::parse(text).ok()?;
        if u.scheme() != "http" && u.scheme() != "https" {
            return None;
        }
        if u.username().is_empty() && u.password().is_none() {
            return Some(text.to_string());
        }
        let mut clean = u.clone();
        let _ = clean.set_username("");
        let _ = clean.set_password(None);
        let s = clean.to_string();
        if text.ends_with('/') {
            Some(s)
        } else {
            Some(s.trim_end_matches('/').to_string())
        }
    }

    pub async fn alternatives(url: Option<&str>) -> Vec<String> {
        let Some(raw) = url.map(str::trim) else {
            return Vec::new();
        };
        let Ok(u) = Url::parse(raw) else {
            return Vec::new();
        };
        if (u.scheme() != "http" && u.scheme() != "https")
            || !u
                .host_str()
                .is_some_and(|h| h.to_ascii_lowercase().ends_with(".local"))
        {
            return Vec::new();
        }
        let host = u.host_str().unwrap().to_string();
        let slash = raw.ends_with('/');
        let ips = Self::lookup(&host).await;
        let mut out = Vec::new();
        for ip in ips {
            let mut copy = u.clone();
            if copy.set_host(Some(&ip)).is_ok() {
                let s = copy.to_string();
                let final_s = if slash {
                    s
                } else {
                    s.trim_end_matches('/').to_string()
                };
                if !out.contains(&final_s) {
                    out.push(final_s);
                }
            }
        }
        out
    }

    async fn lookup(host: &str) -> Vec<String> {
        let key = host.to_ascii_lowercase();
        let last = RESOLVED_LOCAL.lock().unwrap().get(&key).cloned();
        if let Some(ref l) = last {
            let ttl = if l.ips.is_empty() {
                Duration::from_secs(60)
            } else {
                Duration::from_secs(600)
            };
            if l.at.elapsed() < ttl && (l.ips.is_empty() || l.found.elapsed() < Self::KEEP_FOUND) {
                return l.ips.clone();
            }
        }
        let mut ips = Vec::new();
        if let Ok(Ok(addrs)) = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::lookup_host((host, 80)),
        )
        .await
        {
            for addr in addrs {
                if let IpAddr::V4(v4) = addr.ip() {
                    if !v4.is_loopback() {
                        ips.push(v4.to_string());
                    }
                }
            }
        }
        let now = Instant::now();
        if ips.is_empty() {
            if let Some(ref l) = last {
                if !l.ips.is_empty() && l.found.elapsed() < Self::KEEP_FOUND {
                    RESOLVED_LOCAL.lock().unwrap().insert(
                        key,
                        DnsEntry {
                            ips: l.ips.clone(),
                            at: now - Duration::from_secs(540),
                            found: l.found,
                        },
                    );
                    return l.ips.clone();
                }
            }
        }
        RESOLVED_LOCAL.lock().unwrap().insert(
            key,
            DnsEntry {
                ips: ips.clone(),
                at: now,
                found: now,
            },
        );
        ips
    }
}

pub struct PowerSwitchResult {
    pub error: Option<String>,
    pub submitted: bool,
}

#[derive(Default)]
struct HaCache {
    states: HashMap<String, HaEntity>,
    at: Option<Instant>,
    cache_key: String,
    server: String,
    error: Option<String>,
}

pub struct HomeAssistant {
    config: ConfigStore,
    http: reqwest::Client,
    cache: Mutex<HaCache>,
    gate: AsyncMutex<()>,
}

impl HomeAssistant {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .user_agent(format!("HyperDeck/{}", hyperdeck_core::paths::VERSION))
            .build()
            .expect("ha http client");
        Arc::new(Self {
            config,
            http,
            cache: Mutex::new(HaCache::default()),
            gate: AsyncMutex::new(()),
        })
    }

    fn widgets(cfg: &AgentConfig) -> Vec<WidgetConfig> {
        cfg.widgets(true)
            .into_iter()
            .filter(|w| w.widget_type == "ha")
            .collect()
    }

    pub fn items_of(w: &WidgetConfig) -> Vec<(String, bool)> {
        let widget_control = w.opt_bool("control") == Some(true);
        if let Some(Value::Array(items)) = w.opt("items") {
            if !items.is_empty() {
                let mut seen = HashSet::new();
                let mut out = Vec::new();
                for item in items {
                    if seen.len() >= MAX_ITEMS {
                        break;
                    }
                    let Some(obj) = item.as_object() else {
                        continue;
                    };
                    let Some(id) = obj.get("id").and_then(|v| v.as_str()).map(str::trim) else {
                        continue;
                    };
                    if !id.contains('.') || !seen.insert(id.to_string()) {
                        continue;
                    }
                    let ctrl = obj
                        .get("control")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(widget_control);
                    out.push((id.to_string(), ctrl));
                }
                return out;
            }
        }
        w.opt_str("entities")
            .unwrap_or("")
            .split([',', '\n', ' ', ';'])
            .map(str::trim)
            .filter(|e| e.contains('.'))
            .take(MAX_ITEMS)
            .map(|id| (id.to_string(), widget_control))
            .collect()
    }

    fn entities_of(w: &WidgetConfig) -> Vec<String> {
        Self::items_of(w).into_iter().map(|(id, _)| id).collect()
    }

    fn control_allowed(cfg: &AgentConfig, id: &str) -> bool {
        Self::widgets(cfg)
            .into_iter()
            .any(|w| Self::items_of(&w).into_iter().any(|(i, ctrl)| ctrl && i == id))
    }

    pub async fn states(&self, ids: &[String]) -> Value {
        let cfg = self.config.get();
        let ha = &cfg.home_assistant;
        if ha.url.as_deref().is_none_or(|s| s.trim().is_empty())
            || ha.token.as_deref().is_none_or(|s| s.trim().is_empty())
        {
            return json!({
                "configured": false,
                "error": "Set up Home Assistant in Settings › General",
                "entities": [],
            });
        }
        let (error, states) = self.read_states(&cfg, ids, false).await;
        let list: Vec<HaEntity> = states
            .into_iter()
            .map(|(id, ent)| {
                ent.unwrap_or(HaEntity {
                    id: id.clone(),
                    state: "unknown".to_string(),
                    name: id,
                    unit: None,
                    device_class: None,
                    icon: None,
                    changed: 0,
                })
            })
            .collect();
        json!({
            "configured": true,
            "error": error,
            "entities": list,
        })
    }

    async fn read_states(
        &self,
        cfg: &AgentConfig,
        ids: &[String],
        fresh: bool,
    ) -> (Option<String>, Vec<(String, Option<HaEntity>)>) {
        let ha = &cfg.home_assistant;
        let allowed: HashSet<String> = Self::widgets(cfg)
            .into_iter()
            .flat_map(|w| Self::entities_of(&w))
            .collect();
        let base_url = ha.url.as_deref().unwrap_or("").trim_end_matches('/');
        let token = ha.token.as_deref().unwrap_or("");
        let server = format!("{}\n{}", base_url, token);
        let mut sorted_allowed: Vec<&str> = allowed.iter().map(String::as_str).collect();
        sorted_allowed.sort_unstable();
        let key = format!("{}\n{}", server, sorted_allowed.join(","));

        let _lock = self.gate.lock().await;
        let need_fetch = {
            let c = self.cache.lock().unwrap();
            fresh
                || c.cache_key != key
                || c.at.is_none_or(|at| at.elapsed() > Duration::from_secs(3))
        };

        if need_fetch {
            let res = self
                .http
                .get(format!("{}/api/states", base_url))
                .bearer_auth(token)
                .send()
                .await;
            match res {
                Ok(r) if r.status().is_success() => {
                    if let Ok(Value::Array(arr)) = r.json::<Value>().await {
                        let mut map = HashMap::new();
                        for e in arr {
                            let Some(id) = e.get("entity_id").and_then(|v| v.as_str()) else {
                                continue;
                            };
                            if !allowed.contains(id) {
                                continue;
                            }
                            let attrs = e.get("attributes").and_then(|v| v.as_object());
                            let attr = |k: &str| {
                                attrs
                                    .and_then(|m| m.get(k))
                                    .and_then(|v| v.as_str())
                                    .map(str::to_string)
                            };
                            let changed = e
                                .get("last_changed")
                                .and_then(|v| v.as_str())
                                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                                .map(|dt| dt.timestamp_millis())
                                .unwrap_or(0);
                            map.insert(
                                id.to_string(),
                                HaEntity {
                                    id: id.to_string(),
                                    state: e
                                        .get("state")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string(),
                                    name: attr("friendly_name").unwrap_or_else(|| id.to_string()),
                                    unit: attr("unit_of_measurement"),
                                    device_class: attr("device_class"),
                                    icon: attr("icon"),
                                    changed,
                                },
                            );
                        }
                        let mut c = self.cache.lock().unwrap();
                        c.states = map;
                        c.server = server;
                        c.error = None;
                        c.cache_key = key;
                        c.at = Some(Instant::now());
                    } else {
                        let mut c = self.cache.lock().unwrap();
                        c.error = Some("Home Assistant returned unreadable states".to_string());
                        if c.server != server {
                            c.states.clear();
                            c.server = server;
                        }
                        c.at = Some(Instant::now());
                        c.cache_key = key;
                    }
                }
                Ok(r) => {
                    let msg = format!(
                        "Home Assistant answered {} {}",
                        r.status().as_u16(),
                        r.status().canonical_reason().unwrap_or("")
                    );
                    let mut c = self.cache.lock().unwrap();
                    c.error = Some(msg);
                    if c.server != server {
                        c.states.clear();
                        c.server = server;
                    }
                    c.at = Some(Instant::now());
                    c.cache_key = key;
                }
                Err(e) => {
                    let msg = if e.is_timeout() {
                        "Home Assistant did not answer".to_string()
                    } else {
                        e.to_string()
                    };
                    tracing::debug!("home assistant: {}", msg);
                    let mut c = self.cache.lock().unwrap();
                    c.error = Some(msg);
                    if c.server != server {
                        c.states.clear();
                        c.server = server;
                    }
                    c.at = Some(Instant::now());
                    c.cache_key = key;
                }
            }
        }

        let c = self.cache.lock().unwrap();
        let list = ids
            .iter()
            .filter(|id| allowed.contains(*id))
            .map(|id| (id.clone(), c.states.get(id).cloned()))
            .collect();
        (c.error.clone(), list)
    }

    pub async fn list_entities(&self) -> Value {
        let ha = self.config.get().home_assistant;
        let (Some(url), Some(tok)) = (
            ha.url.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            ha.token.as_deref().filter(|s| !s.trim().is_empty()),
        ) else {
            return json!({
                "configured": false,
                "error": "Set up Home Assistant in Settings › General",
                "entities": [],
            });
        };
        let res = self
            .http
            .get(format!("{}/api/states", url.trim_end_matches('/')))
            .bearer_auth(tok)
            .send()
            .await;
        match res {
            Ok(r) if r.status().is_success() => match r.json::<Value>().await {
                Ok(Value::Array(arr)) => {
                    let mut list: Vec<HaListing> = arr
                        .into_iter()
                        .filter_map(|e| {
                            let id = e.get("entity_id").and_then(|v| v.as_str())?.to_string();
                            let name = e
                                .get("attributes")
                                .and_then(|a| a.get("friendly_name"))
                                .and_then(|v| v.as_str())
                                .unwrap_or(&id)
                                .to_string();
                            let domain = id.split('.').next().unwrap_or("");
                            let switchable = Self::switchable(domain);
                            Some(HaListing {
                                id,
                                name,
                                switchable,
                            })
                        })
                        .collect();
                    list.sort_by(|a, b| a.id.cmp(&b.id));
                    json!({ "configured": true, "error": Value::Null, "entities": list })
                }
                Ok(_) | Err(_) => {
                    json!({ "configured": true, "error": "Unreadable states response", "entities": [] })
                }
            },
            Ok(r) => json!({
                "configured": true,
                "error": format!("Home Assistant answered {}", r.status().as_u16()),
                "entities": [],
            }),
            Err(e) => json!({
                "configured": true,
                "error": if e.is_timeout() { "Home Assistant did not answer".to_string() } else { e.to_string() },
                "entities": [],
            }),
        }
    }

    pub async fn list_dashboards(&self) -> Value {
        let ha = self.config.get().home_assistant;
        let (Some(url), Some(tok)) = (
            ha.url.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            ha.token.as_deref().filter(|s| !s.trim().is_empty()),
        ) else {
            return json!({
                "configured": false,
                "error": "Set up Home Assistant in Settings › General",
                "views": [],
            });
        };
        let Ok(parsed) = Url::parse(&format!("{}/api/websocket", url.trim_end_matches('/'))) else {
            return json!({
                "configured": false,
                "error": "Set up Home Assistant in Settings › General",
                "views": [],
            });
        };
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return json!({
                "configured": false,
                "error": "Set up Home Assistant in Settings › General",
                "views": [],
            });
        }
        let mut ws_url = parsed;
        let _ = ws_url.set_scheme(if ws_url.scheme() == "https" { "wss" } else { "ws" });

        let phone_url = HaAddress::for_phone(ha.url.as_deref());
        let alts = HaAddress::alternatives(phone_url.as_deref()).await;

        let res = tokio::time::timeout(
            Duration::from_secs(15),
            Self::fetch_ws_dashboards(ws_url.as_str(), tok),
        )
        .await;
        match res {
            Ok(Ok((problem, views))) => json!({
                "configured": true,
                "error": problem,
                "phoneUrl": phone_url,
                "alternatives": alts,
                "views": views,
            }),
            Ok(Err(err)) => json!({
                "configured": true,
                "error": err,
                "phoneUrl": phone_url,
                "alternatives": alts,
                "views": [],
            }),
            Err(_) => json!({
                "configured": true,
                "error": "Home Assistant did not answer",
                "phoneUrl": phone_url,
                "alternatives": alts,
                "views": [],
            }),
        }
    }

    async fn fetch_ws_dashboards(
        ws_url: &str,
        token: &str,
    ) -> Result<(Option<String>, Vec<Value>), String> {
        let mut ws = ws_connect(ws_url).await?;

        let _hello = recv_ws_json(&mut ws).await?;
        ws.send(WsMessage::Text(
            json!({ "type": "auth", "access_token": token })
                .to_string()
                .into(),
        ))
        .await
        .map_err(|e| e.to_string())?;
        let auth = recv_ws_json(&mut ws).await?;
        if auth.get("type").and_then(|v| v.as_str()) != Some("auth_ok") {
            return Err("The token was rejected".to_string());
        }

        let mut next_id = 0i64;
        async fn call(
            ws: &mut WsStream,
            next_id: &mut i64,
            mut cmd: serde_json::Map<String, Value>,
        ) -> Result<(Option<Value>, Option<String>, Option<String>), String> {
            *next_id += 1;
            let cid = *next_id;
            cmd.insert("id".to_string(), json!(cid));
            ws.send(WsMessage::Text(Value::Object(cmd).to_string().into()))
                .await
                .map_err(|e| e.to_string())?;
            while let Some(msg) = ws.next().await {
                let m = msg.map_err(|e| e.to_string())?;
                let txt = match m {
                    WsMessage::Text(t) => t.to_string(),
                    WsMessage::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
                    WsMessage::Close(_) => {
                        return Err("Home Assistant closed the connection".to_string());
                    }
                    _ => continue,
                };
                let doc: Value = serde_json::from_str(&txt).map_err(|e| e.to_string())?;
                if doc.get("id").and_then(|v| v.as_i64()) != Some(cid) {
                    continue;
                }
                if doc.get("success") == Some(&Value::Bool(true)) {
                    return Ok((doc.get("result").cloned(), None, None));
                }
                let err = doc.get("error").and_then(|v| v.as_object());
                let code = err
                    .and_then(|e| e.get("code"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown_error")
                    .to_string();
                let message = err
                    .and_then(|e| e.get("message"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("no reason given")
                    .to_string();
                return Ok((None, Some(code), Some(message)));
            }
            Err("Home Assistant closed the connection".to_string())
        }

        let mut problem: Option<String> = None;
        let mut dashboards: Vec<(Option<String>, String)> =
            vec![(None, "Overview".to_string())];
        let mut list_cmd = serde_json::Map::new();
        list_cmd.insert("type".to_string(), json!("lovelace/dashboards/list"));
        let (list_res, _, list_err) = call(&mut ws, &mut next_id, list_cmd).await?;
        if let Some(e) = list_err {
            problem = Some(format!("Home Assistant did not list its dashboards: {}", e));
        }
        if let Some(Value::Array(arr)) = list_res {
            for d in arr {
                if let Some(path) = d
                    .get("url_path")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    let name = d
                        .get("title")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(path)
                        .to_string();
                    if path == "lovelace" {
                        dashboards[0] = (None, name);
                    } else {
                        dashboards.push((Some(path.to_string()), name));
                    }
                }
            }
        }

        let mut views = Vec::new();
        for (path, name) in dashboards {
            let root = path.as_deref().unwrap_or("lovelace");
            let mut cmd = serde_json::Map::new();
            cmd.insert("type".to_string(), json!("lovelace/config"));
            if let Some(ref p) = path {
                cmd.insert("url_path".to_string(), json!(p));
            }
            let (res, code, err) = call(&mut ws, &mut next_id, cmd).await?;
            if let Some(e) = err {
                if code.as_deref() != Some("config_not_found") && problem.is_none() {
                    problem = Some(format!(
                        "Home Assistant did not give the views of {}: {}",
                        name, e
                    ));
                }
            }
            let mut listed = 0usize;
            if let Some(Value::Array(vs)) = res.as_ref().and_then(|r| r.get("views")) {
                for v in vs {
                    let key = v
                        .get("path")
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| listed.to_string());
                    let title = v
                        .get("title")
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&key);
                    views.push(json!({
                        "path": format!("{}/{}", root, key),
                        "name": format!("{} › {}", name, title),
                    }));
                    listed += 1;
                }
            }
            if listed == 0 {
                views.push(json!({ "path": root, "name": name }));
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), ws.close(None)).await;
        Ok((problem, views))
    }

    fn switchable(domain: &str) -> bool {
        matches!(
            domain,
            "light"
                | "switch"
                | "fan"
                | "input_boolean"
                | "automation"
                | "siren"
                | "humidifier"
                | "group"
                | "cover"
                | "media_player"
                | "scene"
                | "script"
                | "button"
                | "input_button"
                | "lock"
                | "vacuum"
        )
    }

    pub async fn toggle(&self, id: &str) -> Option<String> {
        let cfg = self.config.get();
        const NOT_ALLOWED: &str = "switching this entity is not allowed in the widget's settings";
        if !Self::control_allowed(&cfg, id) {
            return Some(NOT_ALLOWED.to_string());
        }
        let ha = cfg.home_assistant.clone();
        let Some(url_str) = ha.url.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return Some("Set up Home Assistant in Settings › General".to_string());
        };
        let Some(tok) = ha.token.as_deref().filter(|s| !s.trim().is_empty()) else {
            return Some("Set up Home Assistant in Settings › General".to_string());
        };
        if Url::parse(url_str)
            .ok()
            .is_none_or(|u| u.scheme() != "http" && u.scheme() != "https")
        {
            return Some("Set up Home Assistant in Settings › General".to_string());
        }
        let domain = id.split('.').next().unwrap_or("");
        let mut cur_state = String::new();
        if domain == "lock" || domain == "vacuum" {
            let (err, states) = self.read_states(&cfg, &[id.to_string()], true).await;
            if let Some(e) = err {
                return Some(e);
            }
            let Some(ent) = states.into_iter().next().and_then(|(_, e)| e) else {
                return Some("Home Assistant does not report this entity's state".to_string());
            };
            if ent.state.is_empty() || ent.state == "unavailable" || ent.state == "unknown" {
                return Some("Home Assistant does not report this entity's state".to_string());
            }
            cur_state = ent.state;
            let now = self.config.get();
            if !Self::control_allowed(&now, id) {
                return Some(NOT_ALLOWED.to_string());
            }
            if now.home_assistant.url != ha.url || now.home_assistant.token != ha.token {
                return Some("Home Assistant settings changed; try again".to_string());
            }
        }

        let (svc_domain, service) = match domain {
            "light" | "switch" | "fan" | "input_boolean" | "automation" | "siren"
            | "humidifier" | "group" => ("homeassistant", "toggle"),
            "cover" => ("cover", "toggle"),
            "media_player" => ("media_player", "media_play_pause"),
            "scene" => ("scene", "turn_on"),
            "script" => ("script", "turn_on"),
            "button" => ("button", "press"),
            "input_button" => ("input_button", "press"),
            "lock" => ("lock", if cur_state == "locked" { "unlock" } else { "lock" }),
            "vacuum" => (
                "vacuum",
                if cur_state == "cleaning" {
                    "return_to_base"
                } else {
                    "start"
                },
            ),
            _ => return Some(format!("{} entities cannot be switched", domain)),
        };

        let post_url = format!(
            "{}/api/services/{}/{}",
            url_str.trim_end_matches('/'),
            svc_domain,
            service
        );
        let res = self
            .http
            .post(&post_url)
            .bearer_auth(tok)
            .json(&json!({ "entity_id": id }))
            .send()
            .await;
        {
            let _lock = self.gate.lock().await;
            self.cache.lock().unwrap().at = None;
        }
        match res {
            Ok(r) => {
                tracing::info!(
                    "home assistant: {}.{} {} -> {}",
                    svc_domain,
                    service,
                    id,
                    r.status().as_u16()
                );
                if r.status().is_success() {
                    None
                } else {
                    Some(format!("Home Assistant answered {}", r.status().as_u16()))
                }
            }
            Err(e) => Some(if e.is_timeout() {
                "Home Assistant did not answer".to_string()
            } else {
                e.to_string()
            }),
        }
    }

    pub async fn switch(
        &self,
        id: &str,
        on: bool,
        settings: Option<&HomeAssistantConfig>,
    ) -> PowerSwitchResult {
        if !id.contains('.') {
            return PowerSwitchResult {
                error: Some("not an entity id".to_string()),
                submitted: false,
            };
        }
        let owned;
        let ha = match settings {
            Some(s) => s,
            None => {
                owned = self.config.get().home_assistant;
                &owned
            }
        };
        let url_str = ha.url.as_deref().unwrap_or("").trim();
        let Ok(parsed) = Url::parse(url_str) else {
            return PowerSwitchResult {
                error: Some("Home Assistant address must be an absolute HTTP or HTTPS URL".to_string()),
                submitted: false,
            };
        };
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return PowerSwitchResult {
                error: Some("Home Assistant address must be an absolute HTTP or HTTPS URL".to_string()),
                submitted: false,
            };
        }
        let svc = if on { "turn_on" } else { "turn_off" };
        let endpoint = format!("{}/api/services/homeassistant/{}", url_str.trim_end_matches('/'), svc);
        let mut req = self.http.post(&endpoint).json(&json!({ "entity_id": id }));
        if let Some(ref tok) = ha.token {
            req = req.bearer_auth(tok);
        }
        match req.send().await {
            Ok(r) => {
                self.cache.lock().unwrap().at = None;
                let err = (!r.status().is_success())
                    .then(|| format!("Home Assistant answered {}", r.status().as_u16()));
                PowerSwitchResult {
                    error: err,
                    submitted: true,
                }
            }
            Err(e) => PowerSwitchResult {
                error: Some(if e.is_timeout() {
                    "Home Assistant did not answer".to_string()
                } else {
                    e.to_string()
                }),
                submitted: true,
            },
        }
    }

    pub async fn test_connection(url: &str, token: &str) -> String {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let target = format!("{}/api/", url.trim().trim_end_matches('/'));
        match http.get(&target).bearer_auth(token).send().await {
            Ok(r) if r.status().is_success() => "Connected".to_string(),
            Ok(r) if r.status() == reqwest::StatusCode::UNAUTHORIZED => {
                "The token was rejected".to_string()
            }
            Ok(r) => format!("Home Assistant answered {}", r.status().as_u16()),
            Err(e) if e.is_timeout() => "No answer (check the address)".to_string(),
            Err(e) => e.to_string(),
        }
    }
}

pub(crate) trait AsyncRwStream: tokio::io::AsyncRead + tokio::io::AsyncWrite {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + ?Sized> AsyncRwStream for T {}

pub(crate) type WsStream =
    tokio_tungstenite::WebSocketStream<std::pin::Pin<Box<dyn AsyncRwStream + Send>>>;

async fn recv_ws_json(ws: &mut WsStream) -> Result<Value, String> {
    while let Some(msg) = ws.next().await {
        let m = msg.map_err(|e| e.to_string())?;
        match m {
            WsMessage::Text(txt) => {
                return serde_json::from_str::<Value>(&txt).map_err(|e| e.to_string());
            }
            WsMessage::Binary(b) => {
                return serde_json::from_slice::<Value>(&b).map_err(|e| e.to_string());
            }
            WsMessage::Close(_) => {
                return Err("Home Assistant closed the connection".to_string());
            }
            _ => {}
        }
    }
    Err("Home Assistant closed the connection".to_string())
}

pub(crate) async fn ws_connect(url_str: &str) -> Result<WsStream, String> {
    let url = Url::parse(url_str).map_err(|e| e.to_string())?;
    let host = url
        .host_str()
        .ok_or_else(|| "missing host".to_string())?
        .to_string();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "missing port".to_string())?;
    let tcp = tokio::net::TcpStream::connect((host.as_str(), port))
        .await
        .map_err(|e| e.to_string())?;
    let stream: std::pin::Pin<Box<dyn AsyncRwStream + Send>> = if url.scheme() == "wss" {
        let mut root_store = rustls::RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cfg = rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(cfg));
        let server_name = rustls_pki_types::ServerName::try_from(host)
            .map_err(|_| "invalid TLS server name".to_string())?;
        let tls = connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| e.to_string())?;
        Box::pin(tls)
    } else {
        Box::pin(tcp)
    };
    let (ws, _) = tokio_tungstenite::client_async(url_str, stream)
        .await
        .map_err(|e| e.to_string())?;
    Ok(ws)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_redaction_and_widget_item_parsing() {
        assert_eq!(
            HaAddress::for_phone(Some("http://user:pass@ha.local:8123/")),
            Some("http://ha.local:8123/".to_string())
        );
        let w: WidgetConfig = serde_json::from_value(json!({
            "id": "h1",
            "type": "ha",
            "w": 4,
            "h": 4,
            "options": {
                "control": false,
                "items": [
                    { "id": "light.desk", "control": true },
                    { "id": "sensor.temp" }
                ]
            }
        }))
        .unwrap();
        let items = HomeAssistant::items_of(&w);
        assert_eq!(
            items,
            vec![
                ("light.desk".to_string(), true),
                ("sensor.temp".to_string(), false)
            ]
        );
    }
}
