use crate::batteries::BatteryMonitor;
use crate::calendar::CalendarMonitor;
use crate::obs::ObsMonitor;
use chrono::{DateTime, Datelike, Local, NaiveTime, Timelike, Weekday};
use hyperdeck_core::config::{AgentConfig, ConfigStore, RuleConfig};
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_core::push::{PushItem, PushStore};
use hyperdeck_core::state::{BatteryTracker, PhoneBatteryReport};
use hyperdeck_core::traits::SystemTelemetryProvider;
use hyperdeck_integrations::github::GitHubMonitor;
use hyperdeck_integrations::media::MediaMonitor;
use hyperdeck_integrations::quotas::QuotaMonitor;
use hyperdeck_integrations::sessions::SessionMonitor;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const CPU_SUSTAIN_SEC: i32 = 15;
pub const RELEASE_SEC: i32 = 4;
pub const PHONE_REPORT_FRESH_MS: i64 = 180_000;

const DAY_NAMES: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
const WEEK_ORDER: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

pub type IdleSecFn = Arc<dyn Fn() -> f64 + Send + Sync>;
pub type ProcessSetFn = Arc<dyn Fn() -> HashSet<String> + Send + Sync>;
pub type FrontAppFn = Arc<dyn Fn() -> Option<String> + Send + Sync>;
pub type RuleShortcutRunFn = Arc<dyn Fn(&hyperdeck_core::config::AgentConfig, &str) -> Result<(), String> + Send + Sync>;
pub type RuleShortcutStateFn = Arc<dyn Fn(&hyperdeck_core::config::AgentConfig, &str) -> Option<bool> + Send + Sync>;

struct RuleState {
    rule: RuleConfig,
    active: bool,
    true_since: i64,
    false_since: i64,
}

#[derive(Default)]
struct EngineCache {
    procs: Option<(i64, HashSet<String>)>,
    idle: Option<(i64, f64)>,
    front: Option<(i64, Option<String>)>,
    rules: Option<(
        Arc<AgentConfig>,
        Arc<Vec<(String, RuleConfig)>>,
        Arc<HashSet<String>>,
    )>,
}

pub struct RuleEngine {
    config: ConfigStore,
    push: PushStore,
    sessions: Arc<SessionMonitor>,
    media: Arc<MediaMonitor>,
    telemetry: Arc<dyn SystemTelemetryProvider>,
    calendar: Arc<CalendarMonitor>,
    obs: Arc<ObsMonitor>,
    quotas: Arc<QuotaMonitor>,
    github: Arc<GitHubMonitor>,
    batteries: Arc<BatteryMonitor>,
    battery_tracker: Arc<BatteryTracker>,
    idle_fn: IdleSecFn,
    procs_fn: ProcessSetFn,
    front_fn: FrontAppFn,
    run_shortcut: RuleShortcutRunFn,
    shortcut_state: RuleShortcutStateFn,
    started_at_ms: AtomicI64,
    paused_until: AtomicI64,
    states: Mutex<HashMap<String, RuleState>>,
    fired: Mutex<HashMap<String, i64>>,
    active_ids: RwLock<Vec<String>>,
    cache: Mutex<EngineCache>,
    shutdown: Arc<Notify>,
}

impl RuleEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: ConfigStore,
        push: PushStore,
        sessions: Arc<SessionMonitor>,
        media: Arc<MediaMonitor>,
        telemetry: Arc<dyn SystemTelemetryProvider>,
        calendar: Arc<CalendarMonitor>,
        obs: Arc<ObsMonitor>,
        quotas: Arc<QuotaMonitor>,
        github: Arc<GitHubMonitor>,
        batteries: Arc<BatteryMonitor>,
        battery_tracker: Arc<BatteryTracker>,
        idle_fn: IdleSecFn,
        procs_fn: ProcessSetFn,
        front_fn: FrontAppFn,
        run_shortcut: RuleShortcutRunFn,
        shortcut_state: RuleShortcutStateFn,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            push,
            sessions,
            media,
            telemetry,
            calendar,
            obs,
            quotas,
            github,
            batteries,
            battery_tracker,
            idle_fn,
            procs_fn,
            front_fn,
            run_shortcut,
            shortcut_state,
            started_at_ms: AtomicI64::new(now_unix_ms()),
            paused_until: AtomicI64::new(0),
            states: Mutex::new(HashMap::new()),
            fired: Mutex::new(HashMap::new()),
            active_ids: RwLock::new(Vec::new()),
            cache: Mutex::new(EngineCache::default()),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    pub fn set_started_at_ms_for_test(&self, ms: i64) {
        self.started_at_ms.store(ms, Ordering::Release);
    }

    pub fn active(&self) -> Vec<String> {
        self.active_ids.read().unwrap().clone()
    }

    pub fn paused_until(&self) -> Option<i64> {
        let t = self.paused_until.load(Ordering::Acquire);
        (t > now_unix_ms()).then_some(t)
    }

    pub fn pause(&self, minutes: i32) {
        let next = if minutes <= 0 {
            0
        } else {
            now_unix_ms() + (minutes.min(24 * 60) as i64) * 60_000
        };
        self.paused_until.store(next, Ordering::Release);
        if minutes <= 0 {
            tracing::info!("rules resumed");
        } else {
            tracing::info!("rules paused for {} min", minutes);
        }
    }

    pub fn test(&self, rule: &RuleConfig) {
        self.do_action(rule, "test");
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            tokio::select! {
                _ = self.shutdown.notified() => return,
                _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            }
            loop {
                self.evaluate();
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        })
    }

    pub fn evaluate(&self) {
        self.evaluate_at(mono_ms(), Local::now(), now_unix_ms());
    }

    pub fn evaluate_at(&self, now_mono: i64, local_clock: DateTime<Local>, now_unix: i64) {
        let cfg_now = self.config.get_arc();
        let (keys, key_set) = {
            let mut c = self.cache.lock().unwrap();
            if let Some((ref cached_cfg, ref cached_keys, ref cached_set)) = c.rules {
                if Arc::ptr_eq(cached_cfg, &cfg_now) {
                    (Arc::clone(cached_keys), Arc::clone(cached_set))
                } else {
                    let mut keys_vec: Vec<(String, RuleConfig)> = Vec::new();
                    let mut set: HashSet<String> = HashSet::new();
                    for r in cfg_now.rules.iter().filter(|r| r.enabled) {
                        let k = serde_json::to_string(r).unwrap_or_else(|_| r.id.clone());
                        if set.insert(k.clone()) {
                            keys_vec.push((k, r.clone()));
                        }
                    }
                    let keys = Arc::new(keys_vec);
                    let key_set = Arc::new(set);
                    c.rules = Some((Arc::clone(&cfg_now), Arc::clone(&keys), Arc::clone(&key_set)));
                    (keys, key_set)
                }
            } else {
                let mut keys_vec: Vec<(String, RuleConfig)> = Vec::new();
                let mut set: HashSet<String> = HashSet::new();
                for r in cfg_now.rules.iter().filter(|r| r.enabled) {
                    let k = serde_json::to_string(r).unwrap_or_else(|_| r.id.clone());
                    if set.insert(k.clone()) {
                        keys_vec.push((k, r.clone()));
                    }
                }
                let keys = Arc::new(keys_vec);
                let key_set = Arc::new(set);
                c.rules = Some((Arc::clone(&cfg_now), Arc::clone(&keys), Arc::clone(&key_set)));
                (keys, key_set)
            }
        };
        let paused = self.paused_until().is_some();

        let to_remove: Vec<String> = {
            let states = self.states.lock().unwrap();
            states
                .keys()
                .filter(|k| paused || !key_set.contains(*k))
                .cloned()
                .collect()
        };
        for key in to_remove {
            let st = self.states.lock().unwrap().remove(&key);
            if let Some(st) = st {
                if st.active && st.rule.while_active {
                    self.undo(&st.rule);
                    self.fired.lock().unwrap().remove(&st.rule.id);
                }
            }
        }
        if paused {
            *self.active_ids.write().unwrap() = Vec::new();
            return;
        }

        let mut active = Vec::new();
        for (key, rule) in keys.iter() {
            {
                let mut states = self.states.lock().unwrap();
                states
                    .entry(key.clone())
                    .or_insert_with(|| RuleState {
                        rule: rule.clone(),
                        active: false,
                        true_since: 0,
                        false_since: 0,
                    });
            }

            let (holds, detail) = if Self::allowed(rule, &local_clock) {
                self.check(rule, now_mono, local_clock, now_unix)
            } else {
                (false, String::new())
            };

            let sustain_ms = (Self::sustain_sec(rule) as i64) * 1000;
            let cooldown_ms = (rule.cooldown_min as i64) * 60_000;
            let cooled = self
                .fired
                .lock()
                .unwrap()
                .get(&rule.id)
                .is_none_or(|&last| now_mono - last >= cooldown_ms);

            enum Transition {
                None,
                Fire,
                End,
            }
            let (transition, is_active_now) = {
                let mut states = self.states.lock().unwrap();
                let st = states.get_mut(key).unwrap();
                if holds {
                    st.false_since = 0;
                    if st.true_since == 0 {
                        st.true_since = now_mono;
                    }
                } else {
                    st.true_since = 0;
                    if st.false_since == 0 {
                        st.false_since = now_mono;
                    }
                }
                let sustained = holds && now_mono - st.true_since >= sustain_ms;
                let tr = if sustained && !st.active && cooled {
                    st.active = true;
                    Transition::Fire
                } else if !holds
                    && st.active
                    && (now_mono - st.false_since >= (RELEASE_SEC as i64) * 1000
                        || rule.when == "time")
                {
                    st.active = false;
                    Transition::End
                } else {
                    Transition::None
                };
                (tr, st.active)
            };

            match transition {
                Transition::Fire => {
                    self.fired.lock().unwrap().insert(rule.id.clone(), now_mono);
                    tracing::info!("rule {} fired ({})", rule.id, detail);
                    self.do_action(rule, &detail);
                }
                Transition::End => {
                    tracing::info!("rule {} ended", rule.id);
                    if rule.while_active {
                        self.undo(rule);
                    }
                }
                Transition::None => {}
            }
            if is_active_now {
                active.push(rule.id.clone());
            }
        }
        *self.active_ids.write().unwrap() = active;
    }

    pub fn allowed(r: &RuleConfig, now: &DateTime<Local>) -> bool {
        Self::on_day(r.days.as_deref(), now.weekday())
            && r.during
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none_or(|w| Self::in_window(w, now.time()))
    }

    pub fn on_day(days: Option<&str>, day: Weekday) -> bool {
        let Some(d_str) = days.map(str::trim).filter(|s| !s.is_empty()) else {
            return true;
        };
        let target = DAY_NAMES[day.num_days_from_sunday() as usize];
        d_str
            .split(',')
            .map(str::trim)
            .any(|x| x.eq_ignore_ascii_case(target))
    }

    pub fn normalize_days(days: Option<&str>) -> Option<String> {
        let raw = days?.trim();
        if raw.is_empty() {
            return None;
        }
        let mut set: HashSet<String> = raw
            .to_ascii_lowercase()
            .split([',', ' ', ';'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if set.remove("weekdays") {
            for d in ["mon", "tue", "wed", "thu", "fri"] {
                set.insert(d.to_string());
            }
        }
        if set.remove("weekends") {
            for d in ["sat", "sun"] {
                set.insert(d.to_string());
            }
        }
        let list: Vec<&str> = WEEK_ORDER
            .iter()
            .copied()
            .filter(|d| set.contains(*d))
            .collect();
        if list.is_empty() || list.len() == 7 {
            None
        } else {
            Some(list.join(","))
        }
    }

    fn do_action(&self, r: &RuleConfig, detail: &str) {
        match r.then.as_str() {
            "goto" => {
                if let Some(ref page) = r.page.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    let name = (!r.name.is_empty()).then_some(r.name.as_str());
                    self.push.emit(
                        "goto",
                        Some(json!({
                            "page": page,
                            "rule": r.id,
                            "hold": r.while_active,
                            "name": name,
                            "detail": detail,
                            "priority": r.priority,
                            "countdown": r.countdown_sec,
                        })),
                    );
                }
            }
            "notify" => {
                let title = if r.name.is_empty() {
                    "HyperDeck"
                } else {
                    r.name.as_str()
                };
                let text = match r.text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(t) => t.replace("{detail}", detail),
                    None => detail.to_string(),
                };
                let lvl = r.level.as_deref().unwrap_or("info");
                let wake = matches!(lvl, "warn" | "error");
                self.push.emit(
                    "notify",
                    Some(json!({
                        "title": title,
                        "text": text,
                        "level": lvl,
                        "wake": wake,
                    })),
                );
            }
            "push" => {
                if let Some(key) = r
                    .key
                    .as_deref()
                    .map(str::trim)
                    .filter(|k| PushStore::valid_key(k))
                {
                    let raw = r
                        .push_value
                        .as_deref()
                        .unwrap_or("true")
                        .replace("{detail}", detail);
                    let _ = self.push.set(key, PushStore::parse_scalar_value(&raw), None);
                }
            }
            "shortcut" => {
                if let Some(sc_id) = r.shortcut.as_deref().map(str::trim).filter(|s| !s.is_empty())
                {
                    let cfg_now = self.config.get_arc();
                    if r.while_active {
                        if let Some(target) = cfg_now.shortcuts.iter().find(|s| s.id == sc_id) {
                            if (target.toggle || target.cmd == "builtin:mute")
                                && (self.shortcut_state)(&cfg_now, &target.id) == Some(true)
                            {
                                return;
                            }
                        }
                    }
                    if let Err(e) = (self.run_shortcut)(&cfg_now, sc_id) {
                        tracing::warn!("rule {}: {}", r.id, e);
                    }
                }
            }
            "night" | _ => {}
        }
    }

    fn undo(&self, r: &RuleConfig) {
        match r.then.as_str() {
            "goto" => {
                self.push.emit("back", Some(json!({ "rule": r.id })));
            }
            "push" => {
                if let Some(ref k) = r.key {
                    if !k.trim().is_empty() {
                        self.push.remove(k);
                    }
                }
            }
            "shortcut" => {
                let cfg_now = self.config.get_arc();
                let Some(sc_id) = r.shortcut.as_deref().map(str::trim).filter(|s| !s.is_empty())
                else {
                    return;
                };
                let Some(sc) = cfg_now.shortcuts.iter().find(|s| s.id == sc_id) else {
                    return;
                };
                if !(sc.toggle || sc.cmd == "builtin:mute")
                    || (self.shortcut_state)(&cfg_now, &sc.id) == Some(false)
                {
                    return;
                }
                let still_held_by_other = self.states.lock().unwrap().values().any(|o| {
                    o.rule.id != r.id
                        && o.active
                        && o.rule.while_active
                        && o.rule.then == "shortcut"
                        && o.rule.shortcut.as_deref() == Some(sc_id)
                });
                if still_held_by_other {
                    return;
                }
                if let Err(e) = (self.run_shortcut)(&cfg_now, &sc.id) {
                    tracing::warn!("rule {}: could not switch {} back off: {}", r.id, sc.id, e);
                }
            }
            _ => {}
        }
    }

    pub fn sustain_sec(rule: &RuleConfig) -> i32 {
        if rule.for_sec > 0 {
            rule.for_sec
        } else if matches!(rule.when.as_str(), "cpu-above" | "cpu-temp-above") {
            CPU_SUSTAIN_SEC
        } else {
            0
        }
    }

    pub fn cpu_temp_above(temp: Option<f64>, limit: Option<f64>) -> (bool, String) {
        let lim = limit.unwrap_or(85.0);
        match temp {
            Some(t) if t >= lim => (true, format!("CPU {:.0} °C", t)),
            _ => (false, String::new()),
        }
    }

    pub fn phone_battery_temp_above(
        report: Option<&PhoneBatteryReport>,
        limit: Option<f64>,
        now_ms: i64,
    ) -> (bool, String) {
        let lim = limit.unwrap_or(40.0);
        let Some(r) = report else {
            return (false, String::new());
        };
        let Some(temp) = r.temp else {
            return (false, String::new());
        };
        if now_ms - r.at < PHONE_REPORT_FRESH_MS && temp >= lim {
            (true, format!("Phone battery {:.0} °C", temp))
        } else {
            (false, String::new())
        }
    }

    fn check(
        &self,
        r: &RuleConfig,
        now_mono: i64,
        local_clock: DateTime<Local>,
        now_unix: i64,
    ) -> (bool, String) {
        let m = r.match_expr.as_deref().unwrap_or("").trim();
        let names: Vec<&str> = m
            .split('|')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();

        match r.when.as_str() {
            "session-waiting" | "session-busy" => {
                let status = if r.when == "session-waiting" {
                    "waiting"
                } else {
                    "busy"
                };
                let found = self.sessions.snapshot().into_iter().find(|s| {
                    s.status == status
                        && (names.is_empty()
                            || names.iter().any(|n| {
                                contains_ic(&s.project, n) || s.tool.eq_ignore_ascii_case(n)
                            }))
                });
                match found {
                    Some(s) => (
                        true,
                        if status == "waiting" {
                            format!(
                                "{}: {}",
                                s.project,
                                s.waiting_for.as_deref().unwrap_or("needs you")
                            )
                        } else {
                            format!("{} is working", s.project)
                        },
                    ),
                    None => (false, String::new()),
                }
            }
            "media-playing" => {
                let snap = self.media.snapshot();
                match snap {
                    Some(ref med)
                        if med.playing
                            && (names.is_empty()
                                || names.iter().any(|n| contains_ic(&med.app, n))) =>
                    {
                        let d = if med.artist.is_empty() {
                            med.title.clone()
                        } else {
                            format!("{} · {}", med.title, med.artist)
                        };
                        (true, d)
                    }
                    _ => (false, String::new()),
                }
            }
            "process-running" => {
                let procs = self.cached_procs(now_mono);
                let hit = names.iter().find_map(|raw| {
                    let n = if raw.len() >= 4 && raw[raw.len() - 4..].eq_ignore_ascii_case(".exe") {
                        &raw[..raw.len() - 4]
                    } else {
                        *raw
                    };
                    let nl = n.to_ascii_lowercase();
                    if procs.contains(&nl)
                        || procs.iter().any(|p| p.len() >= 15 && nl.starts_with(p.as_str()))
                    {
                        Some(n.to_string())
                    } else {
                        None
                    }
                });
                match hit {
                    Some(h) => (true, h),
                    None => (false, String::new()),
                }
            }
            "app-in-front" => {
                let front = self.cached_front(now_mono);
                if let Some(ref f) = front {
                    if names.iter().any(|n| contains_ic(f, n)) {
                        return (true, f.clone());
                    }
                }
                (false, String::new())
            }
            "mic-in-use" | "camera-in-use" => {
                let p = self.telemetry.privacy_snapshot();
                let key = if r.when == "mic-in-use" {
                    "micApps"
                } else {
                    "cameraApps"
                };
                let hit = p
                    .as_ref()
                    .and_then(|v| v.get(key))
                    .and_then(|v| v.as_array())
                    .and_then(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str())
                            .find(|a| names.is_empty() || names.iter().any(|n| contains_ic(a, n)))
                            .map(str::to_string)
                    });
                match hit {
                    Some(a) => (true, a),
                    None => (false, String::new()),
                }
            }
            "obs-live" => {
                let o = self.obs.snapshot();
                if o.enabled && o.connected && (o.streaming || o.recording) {
                    (
                        true,
                        if o.streaming {
                            "OBS is streaming"
                        } else {
                            "OBS is recording"
                        }
                        .to_string(),
                    )
                } else {
                    (false, String::new())
                }
            }
            "calendar-event" => match self.calendar.current(&names) {
                Some(ev) => (true, ev.title),
                None => (false, String::new()),
            },
            "cpu-temp-above" => {
                let temp = self.telemetry.pc_snapshot().and_then(|s| s.cpu_temp);
                Self::cpu_temp_above(temp, r.value)
            }
            "phone-battery-temp-above" => {
                let rep = self.battery_tracker.last_report();
                Self::phone_battery_temp_above(rep.as_ref(), r.value, now_unix)
            }
            "cpu-above" => {
                let lim = r.value.unwrap_or(85.0);
                match self.telemetry.pc_snapshot().and_then(|s| s.cpu) {
                    Some(c) if c >= lim => (true, format!("CPU {:.0}%", c)),
                    _ => (false, String::new()),
                }
            }
            "idle" => {
                let mins = r.value.unwrap_or(5.0);
                if self.cached_idle(now_mono) >= mins * 60.0 {
                    (true, format!("away for {:.0} min", mins))
                } else {
                    (false, String::new())
                }
            }
            "time" => {
                if Self::in_window(m, local_clock.time()) {
                    (true, m.to_string())
                } else {
                    (false, String::new())
                }
            }
            "quota-above" => {
                let lim = r.value.unwrap_or(80.0);
                for q in self.quotas.snapshot() {
                    if !names.is_empty()
                        && !names
                            .iter()
                            .any(|n| contains_ic(&q.id, n) || contains_ic(&q.name, n))
                    {
                        continue;
                    }
                    if let Some(hit) = q
                        .limits
                        .iter()
                        .filter(|l| l.percent >= lim)
                        .max_by(|a, b| a.percent.total_cmp(&b.percent))
                    {
                        return (true, format!("{} {} {:.0}%", q.name, hit.label, hit.percent));
                    }
                }
                (false, String::new())
            }
            "review-requested" => {
                let matching: Vec<_> = self
                    .github
                    .snapshot()
                    .map(|g| g.review_requests)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|p| {
                        !p.draft && (names.is_empty() || names.iter().any(|n| contains_ic(&p.repo, n)))
                    })
                    .collect();
                if matching.is_empty() {
                    (false, String::new())
                } else if matching.len() > 1 {
                    (true, format!("{} reviews waiting", matching.len()))
                } else {
                    (true, format!("{}#{}", matching[0].repo, matching[0].number))
                }
            }
            "ci-failed" => {
                let found = self
                    .github
                    .snapshot()
                    .map(|g| g.my_prs)
                    .unwrap_or_default()
                    .into_iter()
                    .find(|p| {
                        p.ci.as_deref()
                            .is_some_and(|c| c.eq_ignore_ascii_case("FAILURE") || c.eq_ignore_ascii_case("ERROR"))
                            && (names.is_empty() || names.iter().any(|n| contains_ic(&p.repo, n)))
                    });
                match found {
                    Some(pr) => (true, format!("CI failed: {}#{}", pr.repo, pr.number)),
                    None => (false, String::new()),
                }
            }
            "battery-low" => {
                let lim = r.value.unwrap_or(20.0);
                let hit = self.batteries.snapshot().into_iter().find(|d| {
                    (d.level as f64) <= lim
                        && d.charging != Some(true)
                        && (names.is_empty() || names.iter().any(|n| contains_ic(&d.name, n)))
                });
                match hit {
                    Some(b) => (true, format!("{} {}%", b.name, b.level)),
                    None => (false, String::new()),
                }
            }
            "ping-high" => {
                let lim = r.value.unwrap_or(150.0);
                match self.telemetry.ping_snapshot() {
                    Some(p) if p.ms.is_none() || p.loss_pct >= 50.0 => {
                        (true, format!("{} unreachable", p.host))
                    }
                    Some(p) if p.ms.is_some_and(|ms| ms >= lim) => {
                        (true, format!("{} {:.0} ms", p.host, p.ms.unwrap()))
                    }
                    _ => (false, String::new()),
                }
            }
            "always" => (true, String::new()),
            "push" => {
                if r.op.as_deref() == Some("stale") {
                    if m.is_empty() {
                        return (false, String::new());
                    }
                    return Self::stale(
                        m,
                        self.push.get(m).as_ref(),
                        r.arg.as_deref(),
                        now_unix,
                        self.started_at_ms.load(Ordering::Acquire),
                    );
                }
                if m.is_empty() {
                    return (false, String::new());
                }
                let Some(item) = self.push.get(m) else {
                    return (false, String::new());
                };
                let d = &item.data;
                if let Some(op) = r.op.as_deref().filter(|s| !s.is_empty() && *s != "on") {
                    return if Self::compare(d, op, r.arg.as_deref()) {
                        (true, value_text(d))
                    } else {
                        (false, String::new())
                    };
                }
                let v = d
                    .as_object()
                    .and_then(|o| o.get("value"))
                    .unwrap_or(d);
                let truthy = match v {
                    Value::Bool(b) => *b,
                    Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
                    Value::String(s) => {
                        !s.is_empty()
                            && !matches!(
                                s.to_ascii_lowercase().as_str(),
                                "0" | "false" | "off" | "no"
                            )
                    }
                    Value::Object(_) | Value::Array(_) => true,
                    Value::Null => false,
                };
                if truthy {
                    (true, value_text(d))
                } else {
                    (false, String::new())
                }
            }
            _ => (false, String::new()),
        }
    }

    pub fn stale(
        key: &str,
        item: Option<&PushItem>,
        arg: Option<&str>,
        now_ms: i64,
        started_at_ms: i64,
    ) -> (bool, String) {
        if !PushStore::valid_key(key) {
            return (false, String::new());
        }
        let Ok(sec) = arg.unwrap_or("").trim().parse::<f64>() else {
            return (false, String::new());
        };
        if !sec.is_finite() || sec <= 0.0 {
            return (false, String::new());
        }
        let since = item.map(|i| i.at).unwrap_or(0).max(started_at_ms);
        if ((now_ms - since) as f64) < sec * 1000.0 {
            return (false, String::new());
        }
        let detail = match item {
            None => format!("{}: no value", key),
            Some(i) => format!("{}: no update for {}", key, format_age(now_ms - i.at)),
        };
        (true, detail)
    }

    pub fn compare(d: &Value, op: &str, arg: Option<&str>) -> bool {
        let text = d.as_object().and_then(|o| o.get("value")).unwrap_or(d);
        let num = match text {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse::<f64>().ok().filter(|n| n.is_finite()),
            _ => None,
        };
        let arg_num = arg
            .and_then(|a| a.trim().parse::<f64>().ok())
            .filter(|n| n.is_finite());
        let str_val = match text {
            Value::String(s) => s.clone(),
            _ => text.to_string(),
        };
        let arg_s = arg.unwrap_or("");
        match op {
            ">" => num.zip(arg_num).is_some_and(|(a, b)| a > b),
            ">=" => num.zip(arg_num).is_some_and(|(a, b)| a >= b),
            "<" => num.zip(arg_num).is_some_and(|(a, b)| a < b),
            "<=" => num.zip(arg_num).is_some_and(|(a, b)| a <= b),
            "=" => match num.zip(arg_num) {
                Some((a, b)) => a == b,
                None => str_val.eq_ignore_ascii_case(arg_s),
            },
            "!=" => match num.zip(arg_num) {
                Some((a, b)) => a != b,
                None => !str_val.eq_ignore_ascii_case(arg_s),
            },
            _ => false,
        }
    }

    pub fn in_window(window: &str, now: NaiveTime) -> bool {
        let parts: Vec<&str> = window.split('-').map(str::trim).collect();
        if parts.is_empty() || parts.len() > 2 {
            return false;
        }
        let Some((from_sec, _)) = parse_clock_sec(parts[0]) else {
            return false;
        };
        let to_sec = if parts.len() == 2 {
            let Some((t, _)) = parse_clock_sec(parts[1]) else {
                return false;
            };
            t
        } else {
            from_sec + 60
        };
        let now_sec = now.num_seconds_from_midnight() as i32;
        if from_sec <= to_sec {
            now_sec >= from_sec && now_sec < to_sec
        } else {
            now_sec >= from_sec || now_sec < to_sec
        }
    }

    fn cached_procs(&self, now_mono: i64) -> HashSet<String> {
        if let Some((at, ref p)) = self.cache.lock().unwrap().procs {
            if now_mono - at < 3000 {
                return p.clone();
            }
        }
        let fresh = (self.procs_fn)();
        self.cache.lock().unwrap().procs = Some((now_mono, fresh.clone()));
        fresh
    }

    fn cached_idle(&self, now_mono: i64) -> f64 {
        if let Some((at, val)) = self.cache.lock().unwrap().idle {
            if now_mono - at < 5000 {
                return val;
            }
        }
        let fresh = (self.idle_fn)();
        self.cache.lock().unwrap().idle = Some((now_mono, fresh));
        fresh
    }

    fn cached_front(&self, now_mono: i64) -> Option<String> {
        if let Some((at, ref val)) = self.cache.lock().unwrap().front {
            if now_mono - at < 1500 {
                return val.clone();
            }
        }
        let fresh = (self.front_fn)();
        self.cache.lock().unwrap().front = Some((now_mono, fresh.clone()));
        fresh
    }
}

pub fn default_mac_front_app() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/bin/osascript")
            .args([
                "-e",
                r#"tell application "System Events" to get name of first application process whose frontmost is true"#,
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!s.is_empty()).then_some(s)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

fn parse_clock_sec(text: &str) -> Option<(i32, bool)> {
    let t = text.trim();
    if t == "24:00" || t == "24:00:00" {
        return Some((86_400, true));
    }
    let nt = NaiveTime::parse_from_str(t, "%H:%M:%S")
        .or_else(|_| NaiveTime::parse_from_str(t, "%H:%M"))
        .ok()?;
    Some((nt.num_seconds_from_midnight() as i32, false))
}

fn contains_ic(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

fn value_text(d: &Value) -> String {
    match d {
        Value::String(s) => s.clone(),
        _ => d.to_string(),
    }
}

fn format_age(ms: i64) -> String {
    if ms < 120_000 {
        format!("{} s", (ms / 1000).max(0))
    } else if ms < 2 * 3_600_000 {
        format!("{} min", ms / 60_000)
    } else if ms < 2 * 86_400_000 {
        format!("{} h", ms / 3_600_000)
    } else {
        format!("{} days", ms / 86_400_000)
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
    fn rule_time_window_days_and_push_comparisons() {
        assert!(RuleEngine::in_window(
            "22:00-07:00",
            NaiveTime::from_hms_opt(23, 30, 0).unwrap()
        ));
        assert!(!RuleEngine::in_window(
            "22:00-07:00",
            NaiveTime::from_hms_opt(12, 0, 0).unwrap()
        ));
        assert_eq!(
            RuleEngine::normalize_days(Some("weekdays")),
            Some("mon,tue,wed,thu,fri".to_string())
        );
        assert!(RuleEngine::compare(
            &json!({ "value": 42.5, "unit": "°C" }),
            ">=",
            Some("40")
        ));
        assert!(!RuleEngine::compare(&json!("off"), "=", Some("on")));
        assert_eq!(
            RuleEngine::cpu_temp_above(Some(91.0), None),
            (true, "CPU 91 °C".to_string())
        );
    }
}
