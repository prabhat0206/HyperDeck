use hyperdeck_core::config::{AgentConfig, ConfigStore};
use hyperdeck_core::paths::now_unix_ms;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::Notify;

const API: &str = "https://slack.com/api/";
const SEARCH_COUNT: usize = 50;
const MAX_ITEMS: usize = 150;
const MAX_PEOPLE_PER_POLL: usize = 10;
const MAX_MARKS_PER_POLL: usize = 20;
const MAX_PHONE_ITEMS: usize = 50;
const MAX_TEXT: usize = 140;
const MAX_NAME: usize = 60;
const POLL_EVERY_MS: i64 = 60_000;
const MARK_GRACE_MS: i64 = 10 * 60_000;
const MAX_RETRY_AFTER_MS: i64 = 3_600_000;
const TEXT_FOR_MS: i64 = 3_600_000;

const REQUIRED_SCOPES: &[&str] = &[
    "search:read",
    "users:read",
    "channels:read",
    "groups:read",
    "im:read",
    "mpim:read",
    "channels:history",
    "groups:history",
    "im:history",
    "mpim:history",
];

static MENTION_USER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<@([A-Z0-9]+)(?:\|[^>]*)?>").unwrap());

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlackMessage {
    pub kind: String,
    pub sender: String,
    pub conversation: String,
    pub at: i64,
    pub text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlackSnapshot {
    pub connected: bool,
    pub error: Option<String>,
    pub updated: Option<i64>,
    pub count: usize,
    pub capped: bool,
    pub items: Vec<SlackMessage>,
}

impl SlackSnapshot {
    pub fn empty(error: Option<String>) -> Self {
        Self {
            connected: false,
            error,
            updated: None,
            count: 0,
            capped: false,
            items: Vec::new(),
        }
    }
}

#[derive(Clone)]
struct RawItem {
    id: String,
    channel: String,
    thread: Option<String>,
    ts: f64,
    kind: String,
    user_id: Option<String>,
    username: Option<String>,
    conversation: Option<String>,
    text: String,
    seen_at: i64,
    in_mentions: bool,
    in_direct: bool,
}

impl RawItem {
    fn mark_key(&self) -> String {
        match self.thread {
            Some(ref t) => format!("{}:{}", self.channel, t),
            None => self.channel.clone(),
        }
    }

    fn at_ms(&self) -> i64 {
        (self.ts * 1000.0) as i64
    }
}

#[derive(Default)]
struct SlackState {
    token: Option<String>,
    me: Option<String>,
    me_name: Option<String>,
    rejected: bool,
    items: HashMap<String, RawItem>,
    people: HashMap<String, Option<String>>,
    last_read: HashMap<String, f64>,
    no_mark: HashSet<String>,
    checked: HashMap<String, i64>,
    next_poll_ms: i64,
    failures: i32,
}

pub struct SlackMonitor {
    config: ConfigStore,
    http: reqwest::Client,
    published: RwLock<(SlackSnapshot, Option<String>)>,
    extra_scopes: RwLock<Vec<String>>,
    state: Mutex<SlackState>,
    shutdown: Arc<Notify>,
}

impl SlackMonitor {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
            .expect("slack http client");
        Arc::new(Self {
            config,
            http,
            published: RwLock::new((SlackSnapshot::empty(None), None)),
            extra_scopes: RwLock::new(Vec::new()),
            state: Mutex::new(SlackState::default()),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    pub fn widget_wanted(cfg: &AgentConfig) -> bool {
        cfg.widgets(true)
            .into_iter()
            .any(|w| w.widget_type == "slack")
    }

    pub fn text_wanted(cfg: &AgentConfig) -> bool {
        cfg.widgets(true)
            .into_iter()
            .any(|w| w.widget_type == "slack" && w.opt_bool("text") == Some(true))
    }

    pub fn extra_scopes(&self) -> Vec<String> {
        self.extra_scopes.read().unwrap().clone()
    }

    pub fn snapshot(&self, include_text: bool) -> SlackSnapshot {
        let cfg = self.config.get();
        let (snap, pub_tok) = self.published.read().unwrap().clone();
        let cur_tok = cfg.slack.token.as_deref().unwrap_or("").trim().to_string();
        if !cfg.slack.enabled || !Self::widget_wanted(&cfg) || pub_tok.as_deref() != Some(&cur_tok)
        {
            return SlackSnapshot::empty(None);
        }
        let fresh = snap
            .updated
            .is_some_and(|u| now_unix_ms() - u <= TEXT_FOR_MS);
        if include_text && Self::text_wanted(&cfg) && fresh {
            snap
        } else {
            let mut copy = snap;
            for m in &mut copy.items {
                m.text = None;
            }
            copy
        }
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

    fn reset(&self, token: Option<&str>) {
        let mut st = self.state.lock().unwrap();
        *st = SlackState {
            token: token.map(str::to_string),
            ..Default::default()
        };
        *self.extra_scopes.write().unwrap() = Vec::new();
        *self.published.write().unwrap() =
            (SlackSnapshot::empty(None), token.map(str::to_string));
    }

    async fn tick(&self) {
        let cfg = self.config.get();
        if !cfg.slack.enabled || !Self::widget_wanted(&cfg) {
            self.reset(None);
            return;
        }
        let token = cfg.slack.token.as_deref().unwrap_or("").trim().to_string();
        {
            let cur = self.state.lock().unwrap().token.clone();
            if cur.as_deref() != Some(&token) {
                self.reset(Some(&token));
            }
        }
        if token.is_empty() {
            *self.published.write().unwrap() = (
                SlackSnapshot::empty(Some(
                    "Paste your Slack user token in Settings › General › Slack.".to_string(),
                )),
                Some(token),
            );
            return;
        }
        if !token.starts_with("xoxp-") {
            *self.published.write().unwrap() = (
                SlackSnapshot::empty(Some(
                    "The Slack token must be a user token that starts with xoxp-. See docs/SLACK.md."
                        .to_string(),
                )),
                Some(token),
            );
            return;
        }
        let now = now_unix_ms();
        {
            let st = self.state.lock().unwrap();
            if st.rejected || now < st.next_poll_ms {
                return;
            }
        }

        match self.poll(&token).await {
            Ok(()) => {
                let mut st = self.state.lock().unwrap();
                st.failures = 0;
                st.next_poll_ms = now_unix_ms() + POLL_EVERY_MS;
            }
            Err((msg, is_auth, retry_ms)) => {
                let clean_msg = msg.replace(&token, "");
                if is_auth {
                    self.reset(Some(&token));
                    self.state.lock().unwrap().rejected = true;
                }
                let mut st = self.state.lock().unwrap();
                st.failures += 1;
                let wait = retry_ms
                    .unwrap_or_else(|| backoff_ms(st.failures))
                    .min(MAX_RETRY_AFTER_MS);
                st.next_poll_ms = now_unix_ms() + wait;
                let prev = self.published.read().unwrap().clone();
                let mut kept = if prev.1.as_deref() == Some(&token) {
                    prev.0
                } else {
                    SlackSnapshot::empty(None)
                };
                kept.connected = false;
                kept.error = Some(clean_msg);
                *self.published.write().unwrap() = (kept, Some(token));
            }
        }
    }

    fn is_active(&self, token: &str) -> bool {
        let cfg = self.config.get();
        cfg.slack.enabled
            && Self::widget_wanted(&cfg)
            && cfg.slack.token.as_deref().unwrap_or("").trim() == token
    }

    async fn poll(&self, token: &str) -> Result<(), (String, bool, Option<i64>)> {
        let need_me = self.state.lock().unwrap().me.is_none();
        if need_me {
            let (auth, scopes) = self.call("auth.test", &[], token).await?;
            if !self.is_active(token) {
                return Ok(());
            }
            let user_id = auth
                .get("user_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    ("Slack did not say whose token this is.".to_string(), false, None)
                })?
                .to_string();
            let user_name = auth
                .get("user")
                .and_then(|v| v.as_str())
                .and_then(clean_name);
            let mut extra: Vec<String> = scopes
                .into_iter()
                .filter(|s| !REQUIRED_SCOPES.contains(&s.as_str()))
                .collect();
            extra.sort();
            *self.extra_scopes.write().unwrap() = extra;
            let mut st = self.state.lock().unwrap();
            st.me = Some(user_id);
            st.me_name = user_name;
        }

        let me_id = self.state.lock().unwrap().me.clone().unwrap_or_default();
        let mentions = self
            .search(&format!("<@{}>", me_id), token)
            .await?;
        if !self.is_active(token) {
            return Ok(());
        }
        let direct = self.search("to:me", token).await?;
        if !self.is_active(token) {
            return Ok(());
        }

        let mut people_to_fetch = Vec::new();
        {
            let st = self.state.lock().unwrap();
            let mut seen = HashSet::new();
            for m in mentions.iter().chain(direct.iter()) {
                if let Some(u) = m.get("user").and_then(|v| v.as_str()) {
                    if !st.people.contains_key(u) && seen.insert(u.to_string()) {
                        people_to_fetch.push(u.to_string());
                    }
                }
                if let Some(txt) = m.get("text").and_then(|v| v.as_str()) {
                    for cap in MENTION_USER_RE.captures_iter(txt) {
                        let uid = cap[1].to_string();
                        if !st.people.contains_key(&uid) && seen.insert(uid.clone()) {
                            people_to_fetch.push(uid);
                        }
                    }
                }
                if people_to_fetch.len() >= MAX_PEOPLE_PER_POLL {
                    break;
                }
            }
        }
        for uid in people_to_fetch.into_iter().take(MAX_PEOPLE_PER_POLL) {
            if let Some(res) = self.optional("users.info", &[("user", &uid)], token).await? {
                if !self.is_active(token) {
                    return Ok(());
                }
                let u = res.get("user");
                let name = u
                    .and_then(|x| x.get("profile"))
                    .and_then(|p| p.get("display_name"))
                    .and_then(|v| v.as_str())
                    .and_then(clean_name)
                    .or_else(|| u.and_then(|x| x.get("real_name")).and_then(|v| v.as_str()).and_then(clean_name))
                    .or_else(|| u.and_then(|x| x.get("name")).and_then(|v| v.as_str()).and_then(clean_name));
                self.state.lock().unwrap().people.insert(uid, name);
            } else {
                self.state.lock().unwrap().people.insert(uid, None);
            }
        }

        let now = now_unix_ms();
        let (mention_items, direct_items) = {
            let st = self.state.lock().unwrap();
            let mi: Vec<RawItem> = mentions
                .iter()
                .filter_map(|m| to_item(m, &me_id, st.me_name.as_deref(), &st.people))
                .collect();
            let di: Vec<RawItem> = direct
                .iter()
                .filter_map(|m| to_item(m, &me_id, st.me_name.as_deref(), &st.people))
                .collect();
            (mi, di)
        };

        let in_mentions: HashSet<String> = mention_items.iter().map(|i| i.id.clone()).collect();
        let in_direct: HashSet<String> = direct_items.iter().map(|i| i.id.clone()).collect();
        let oldest_ts = |arr: &[Value]| -> f64 {
            if arr.len() < SEARCH_COUNT {
                f64::NEG_INFINITY
            } else {
                arr.iter()
                    .filter_map(|m| m.get("ts").and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()))
                    .fold(f64::INFINITY, f64::min)
            }
        };
        let m_oldest = oldest_ts(&mentions);
        let d_oldest = oldest_ts(&direct);

        let due_marks: Vec<String> = {
            let mut st = self.state.lock().unwrap();
            st.items.retain(|id, it| {
                if in_mentions.contains(id) || in_direct.contains(id) {
                    return true;
                }
                (!it.in_mentions || it.ts <= m_oldest)
                    && (!(it.in_direct || it.kind == "dm") || it.ts <= d_oldest)
            });
            for item in mention_items.into_iter().chain(direct_items.into_iter()) {
                let id = item.id.clone();
                let seen_at = st.items.get(&id).map(|k| k.seen_at).unwrap_or(now);
                let mut merged = item;
                merged.seen_at = seen_at;
                merged.in_mentions = in_mentions.contains(&id);
                merged.in_direct = in_direct.contains(&id);
                st.items.insert(id, merged);
            }
            if st.items.len() > MAX_ITEMS {
                let mut by_ts: Vec<(String, f64)> =
                    st.items.iter().map(|(k, v)| (k.clone(), v.ts)).collect();
                by_ts.sort_by(|a, b| b.1.total_cmp(&a.1));
                let keep: HashSet<String> = by_ts.into_iter().take(MAX_ITEMS).map(|x| x.0).collect();
                st.items.retain(|k, _| keep.contains(k));
            }

            let mut mark_groups: HashMap<String, (bool, i64, f64)> = HashMap::new();
            for it in st.items.values() {
                let keys: Vec<String> = if it.thread.is_some() && st.no_mark.contains(&it.mark_key()) {
                    vec![it.mark_key(), it.channel.clone()]
                } else {
                    vec![it.mark_key()]
                };
                let unr = unread_state(it, &st.checked, &st.last_read, &st.no_mark);
                for k in keys {
                    let checked_at = st.checked.get(&k).copied().unwrap_or(0);
                    let entry = mark_groups.entry(k).or_insert((false, checked_at, 0.0));
                    if it.seen_at > checked_at {
                        entry.0 = true;
                    }
                    if unr != Some(false) {
                        entry.1 = checked_at;
                    } else {
                        entry.1 = checked_at + MARK_GRACE_MS;
                    }
                    if it.ts > entry.2 {
                        entry.2 = it.ts;
                    }
                }
            }
            let mut due_list: Vec<(String, bool, i64, f64)> = mark_groups
                .into_iter()
                .filter(|(k, (_, at, _))| !st.no_mark.contains(k) || *at <= now)
                .map(|(k, (nsc, at, newest))| (k, nsc, at, newest))
                .collect();
            due_list.sort_by(|a, b| {
                b.1.cmp(&a.1)
                    .then_with(|| a.2.cmp(&b.2))
                    .then_with(|| b.3.total_cmp(&a.3))
            });
            due_list
                .into_iter()
                .take(MAX_MARKS_PER_POLL)
                .map(|x| x.0)
                .collect()
        };

        for key in due_marks {
            let holder = if let Some((channel, thread)) = key.split_once(':') {
                self.optional(
                    "conversations.replies",
                    &[("channel", channel), ("ts", thread), ("limit", "1")],
                    token,
                )
                .await?
                .and_then(|r| {
                    r.get("messages")
                        .and_then(|v| v.as_array())
                        .and_then(|arr| {
                            arr.iter()
                                .find(|m| m.get("ts").and_then(|v| v.as_str()) == Some(thread))
                                .cloned()
                        })
                        .or_else(|| Some(Value::Object(Default::default())))
                })
            } else {
                self.optional("conversations.info", &[("channel", &key)], token)
                    .await?
                    .and_then(|r| r.get("channel").cloned())
            };
            if !self.is_active(token) {
                return Ok(());
            }
            let mut st = self.state.lock().unwrap();
            st.checked.insert(key.clone(), now);
            let mark = holder
                .as_ref()
                .and_then(|h| h.get("last_read"))
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<f64>().ok());
            if let Some(m) = mark {
                st.last_read.insert(key.clone(), m);
                st.no_mark.remove(&key);
            } else {
                st.last_read.remove(&key);
                st.no_mark.insert(key);
            }
        }

        let snap = {
            let mut st = self.state.lock().unwrap();
            let valid_keys: HashSet<String> = st
                .items
                .values()
                .flat_map(|i| {
                    if i.thread.is_some() && st.no_mark.contains(&i.mark_key()) {
                        vec![i.mark_key(), i.channel.clone()]
                    } else {
                        vec![i.mark_key()]
                    }
                })
                .collect();
            st.last_read.retain(|k, _| valid_keys.contains(k));
            st.checked.retain(|k, _| valid_keys.contains(k));
            st.no_mark.retain(|k| valid_keys.contains(k));

            let mut unread: Vec<RawItem> = st
                .items
                .values()
                .filter(|i| unread_state(i, &st.checked, &st.last_read, &st.no_mark) == Some(true))
                .cloned()
                .collect();
            unread.sort_by(|a, b| b.ts.total_cmp(&a.ts));
            let count = unread.len();
            let projected: Vec<SlackMessage> = unread
                .into_iter()
                .take(MAX_PHONE_ITEMS)
                .map(|i| {
                    let at_ms = i.at_ms();
                    let sender = i
                        .user_id
                        .as_deref()
                        .and_then(|id| {
                            if id == me_id {
                                st.me_name.clone()
                            } else {
                                st.people.get(id).cloned().flatten()
                            }
                        })
                        .or(i.username)
                        .unwrap_or_else(|| "…".to_string());
                    let conv = i.conversation.unwrap_or_else(|| sender.clone());
                    SlackMessage {
                        kind: i.kind,
                        sender,
                        conversation: conv,
                        at: at_ms,
                        text: Some(i.text),
                    }
                })
                .collect();
            SlackSnapshot {
                connected: true,
                error: None,
                updated: Some(now),
                count,
                capped: false,
                items: projected,
            }
        };
        if self.is_active(token) {
            *self.published.write().unwrap() = (snap, Some(token.to_string()));
        }
        Ok(())
    }

    async fn search(
        &self,
        query: &str,
        token: &str,
    ) -> Result<Vec<Value>, (String, bool, Option<i64>)> {
        let count_s = SEARCH_COUNT.to_string();
        let (r, _) = self
            .call(
                "search.messages",
                &[
                    ("query", query),
                    ("sort", "timestamp"),
                    ("sort_dir", "desc"),
                    ("count", &count_s),
                ],
                token,
            )
            .await?;
        Ok(r.get("messages")
            .and_then(|m| m.get("matches"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default())
    }

    async fn optional(
        &self,
        method: &str,
        args: &[(&str, &str)],
        token: &str,
    ) -> Result<Option<Value>, (String, bool, Option<i64>)> {
        match self.call(method, args, token).await {
            Ok((v, _)) => Ok(Some(v)),
            Err((msg, false, None))
                if msg.contains("channel_not_found")
                    || msg.contains("thread_not_found")
                    || msg.contains("not_in_channel")
                    || msg.contains("user_not_found")
                    || msg.contains("user_not_visible") =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    async fn call(
        &self,
        method: &str,
        args: &[(&str, &str)],
        token: &str,
    ) -> Result<(Value, Vec<String>), (String, bool, Option<i64>)> {
        let res = self
            .http
            .get(format!("{}{}", API, method))
            .query(args)
            .bearer_auth(token)
            .send()
            .await
            .map_err(|_| {
                (
                    "Slack is temporarily unavailable.".to_string(),
                    false,
                    None,
                )
            })?;
        if res.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let ra = res
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<i64>().ok())
                .map(|s| s * 1000);
            return Err((
                "Slack is rate limiting requests. The agent will retry automatically.".to_string(),
                false,
                ra,
            ));
        }
        if !res.status().is_success() {
            return Err((
                format!(
                    "Slack is temporarily unavailable (HTTP {}).",
                    res.status().as_u16()
                ),
                false,
                None,
            ));
        }
        let scopes: Vec<String> = res
            .headers()
            .get("x-oauth-scopes")
            .and_then(|v| v.to_str().ok())
            .map(|s| {
                s.split(',')
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let body: Value = res.json().await.map_err(|_| {
            (
                "Slack returned an unreadable response.".to_string(),
                false,
                None,
            )
        })?;
        if body.get("ok") == Some(&Value::Bool(true)) {
            return Ok((body, scopes));
        }
        let code = body
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown_error");
        let is_auth = matches!(
            code,
            "invalid_auth" | "not_authed" | "token_revoked" | "token_expired" | "account_inactive"
        );
        let msg = if is_auth {
            format!(
                "Slack refused the token ({}). Paste a new user token in Settings › General › Slack.",
                code
            )
        } else if code == "missing_scope" {
            "The Slack app is missing a permission (missing_scope). Create it from the manifest in docs/SLACK.md and paste its new token.".to_string()
        } else {
            format!("Slack returned an error ({}). The agent will try again.", code)
        };
        Err((msg, is_auth, None))
    }
}

fn unread_state(
    i: &RawItem,
    checked: &HashMap<String, i64>,
    last_read: &HashMap<String, f64>,
    no_mark: &HashSet<String>,
) -> Option<bool> {
    let mk = i.mark_key();
    if checked.get(&mk).is_none_or(|&at| at < i.seen_at) {
        return None;
    }
    if let Some(&mark) = last_read.get(&mk) {
        return Some(i.ts > mark);
    }
    if !no_mark.contains(&mk) {
        return None;
    }
    if i.thread.is_none() {
        return Some(false);
    }
    if checked.get(&i.channel).is_none_or(|&at| at < i.seen_at) {
        return None;
    }
    if let Some(&cm) = last_read.get(&i.channel) {
        Some(i.ts > cm)
    } else if no_mark.contains(&i.channel) {
        Some(false)
    } else {
        None
    }
}

fn to_item(
    m: &Value,
    me_id: &str,
    me_name: Option<&str>,
    people: &HashMap<String, Option<String>>,
) -> Option<RawItem> {
    let ch = m.get("channel")?;
    let channel = ch.get("id")?.as_str()?.to_string();
    let ts_str = m.get("ts")?.as_str()?;
    let ts: f64 = ts_str.parse().ok()?;
    let user_id = m.get("user").and_then(|v| v.as_str()).map(str::to_string);
    if user_id.as_deref() == Some(me_id) {
        return None;
    }
    let im = ch.get("is_im").and_then(|v| v.as_bool()).unwrap_or(false)
        || m.get("type").and_then(|v| v.as_str()) == Some("im");
    let mpim = ch.get("is_mpim").and_then(|v| v.as_bool()).unwrap_or(false);
    let ch_name = ch.get("name").and_then(|v| v.as_str());
    let thread = m
        .get("permalink")
        .and_then(|v| v.as_str())
        .and_then(thread_of)
        .filter(|t| t != ts_str);
    let conv = if im {
        None
    } else if mpim {
        Some(
            ch_name
                .and_then(|n| clean_name(n.trim_start_matches("mpdm-")))
                .unwrap_or_else(|| "…".to_string()),
        )
    } else {
        Some(format!(
            "#{}",
            ch_name.and_then(clean_name).unwrap_or_else(|| "…".to_string())
        ))
    };
    let raw_txt = m.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let txt = MENTION_USER_RE
        .replace_all(raw_txt, |caps: &regex::Captures| {
            let uid = &caps[1];
            let name = if uid == me_id {
                me_name.map(str::to_string)
            } else {
                people.get(uid).cloned().flatten()
            };
            format!("@{}", name.unwrap_or_else(|| "someone".to_string()))
        })
        .chars()
        .take(MAX_TEXT)
        .collect();

    Some(RawItem {
        id: format!("{}:{}", channel, ts_str),
        channel,
        thread,
        ts,
        kind: if im || mpim { "dm" } else { "mention" }.to_string(),
        user_id,
        username: m
            .get("username")
            .and_then(|v| v.as_str())
            .and_then(clean_name),
        conversation: conv,
        text: txt,
        seen_at: 0,
        in_mentions: false,
        in_direct: false,
    })
}

fn thread_of(permalink: &str) -> Option<String> {
    let idx = permalink.find("thread_ts=")?;
    let rest = &permalink[idx + "thread_ts=".len()..];
    let val = rest.split('&').next()?;
    (!val.is_empty()).then(|| val.to_string())
}

fn clean_name(s: &str) -> Option<String> {
    let cleaned: String = s
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_NAME)
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

fn backoff_ms(failures: i32) -> i64 {
    match failures {
        ..=1 => 60_000,
        2 => 120_000,
        3 => 240_000,
        4 => 480_000,
        _ => 900_000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_and_clean_name_helpers() {
        assert_eq!(
            thread_of("https://x.slack.com/archives/C1/p123?thread_ts=1700.01&cid=C1"),
            Some("1700.01".to_string())
        );
        assert_eq!(clean_name("  alice \n "), Some("alice".to_string()));
        assert_eq!(clean_name("   "), None);
    }
}
