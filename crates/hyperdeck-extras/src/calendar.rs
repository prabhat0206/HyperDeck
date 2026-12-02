use chrono::{
    DateTime, Datelike, Duration as ChronoDur, Local, NaiveDate, NaiveDateTime, NaiveTime,
    TimeZone, Utc, Weekday,
};
use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::paths::now_unix_ms;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::Notify;

const DAYS_AHEAD: i64 = 14;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CalendarEvent {
    pub title: String,
    pub start: i64,
    pub end: i64,
    pub all_day: bool,
    pub location: Option<String>,
    pub calendar: String,
    pub color: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CalendarSnapshot {
    pub events: Vec<CalendarEvent>,
    pub updated: i64,
    pub errors: Vec<String>,
}

pub struct CalendarMonitor {
    config: ConfigStore,
    http: reqwest::Client,
    snap: RwLock<CalendarSnapshot>,
    last_good: Mutex<HashMap<String, Vec<CalendarEvent>>>,
    sources_key: Mutex<String>,
    wake: Arc<Notify>,
    shutdown: Arc<Notify>,
}

impl CalendarMonitor {
    pub fn new(config: ConfigStore) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("HyperDeck")
            .build()
            .expect("calendar http client");
        Arc::new(Self {
            config,
            http,
            snap: RwLock::new(CalendarSnapshot::default()),
            last_good: Mutex::new(HashMap::new()),
            sources_key: Mutex::new(String::new()),
            wake: Arc::new(Notify::new()),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    pub fn trigger_refresh(&self) {
        self.wake.notify_waiters();
    }

    pub fn snapshot(&self) -> CalendarSnapshot {
        self.snap.read().unwrap().clone()
    }

    pub fn current(&self, names: &[&str]) -> Option<CalendarEvent> {
        let now = now_unix_ms();
        self.snap.read().unwrap().events.iter().find(|e| {
            !e.all_day
                && e.start <= now
                && e.end > now
                && (names.is_empty()
                    || names.iter().any(|n| {
                        let nl = n.to_ascii_lowercase();
                        e.title.to_ascii_lowercase().contains(&nl)
                    }))
        }).cloned()
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut next_at = tokio::time::Instant::now();
            loop {
                let sources: Vec<_> = self
                    .config
                    .get()
                    .calendars
                    .into_iter()
                    .filter(|c| !c.url.trim().is_empty())
                    .collect();
                let key = sources
                    .iter()
                    .map(|s| format!("{}{}{}", s.url, s.name, s.color.as_deref().unwrap_or("")))
                    .collect::<Vec<_>>()
                    .join("|");
                let changed = {
                    let mut sk = self.sources_key.lock().unwrap();
                    if *sk != key {
                        *sk = key;
                        true
                    } else {
                        false
                    }
                };
                let due = changed || tokio::time::Instant::now() >= next_at;
                if due {
                    self.refresh(&sources).await;
                    next_at = tokio::time::Instant::now() + Duration::from_secs(600);
                }
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = self.wake.notified() => {
                        next_at = tokio::time::Instant::now();
                    }
                    _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                }
            }
        })
    }

    async fn refresh(&self, sources: &[hyperdeck_core::config::CalendarSource]) {
        let mut events = Vec::new();
        let mut errors = Vec::new();
        let today = Utc::now().date_naive().and_hms_opt(0, 0, 0).unwrap();
        let from = Utc.from_utc_datetime(&today) - ChronoDur::days(1);
        let to = from + ChronoDur::days(DAYS_AHEAD + 1);

        for src in sources {
            let name = if src.name.trim().is_empty() {
                "Calendar".to_string()
            } else {
                src.name.clone()
            };
            let color = src.color.clone().unwrap_or_else(|| "#60a5fa".to_string());
            let mut url = src.url.trim().to_string();
            if url.len() >= 9 && url[..9].eq_ignore_ascii_case("webcal://") {
                url = format!("https://{}", &url[9..]);
            }
            match self.http.get(&url).send().await {
                Ok(r) if r.status().is_success() => match r.text().await {
                    Ok(text) => {
                        let fresh: Vec<CalendarEvent> = parse_ics(&text, from, to)
                            .into_iter()
                            .map(|mut e| {
                                e.calendar = name.clone();
                                e.color = color.clone();
                                e
                            })
                            .collect();
                        self.last_good
                            .lock()
                            .unwrap()
                            .insert(src.url.clone(), fresh.clone());
                        events.extend(fresh);
                    }
                    Err(e) => {
                        errors.push(format!("{}: {}", name, e));
                        if let Some(prev) = self.last_good.lock().unwrap().get(&src.url).cloned() {
                            events.extend(prev);
                        }
                    }
                },
                Ok(r) => {
                    errors.push(format!("{}: HTTP {}", name, r.status().as_u16()));
                    if let Some(prev) = self.last_good.lock().unwrap().get(&src.url).cloned() {
                        events.extend(prev);
                    }
                }
                Err(e) => {
                    errors.push(format!("{}: {}", name, e));
                    if let Some(prev) = self.last_good.lock().unwrap().get(&src.url).cloned() {
                        events.extend(prev);
                    }
                }
            }
        }

        let live_urls: HashSet<&str> = sources.iter().map(|s| s.url.as_str()).collect();
        self.last_good
            .lock()
            .unwrap()
            .retain(|k, _| live_urls.contains(k.as_str()));

        events.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.title.cmp(&b.title)));
        *self.snap.write().unwrap() = CalendarSnapshot {
            events,
            updated: now_unix_ms(),
            errors,
        };
    }
}

// --- iCalendar (RFC 5545) parser & RRULE expander ---

#[derive(Clone)]
struct Prop {
    name: String,
    params: HashMap<String, String>,
    value: String,
}

pub fn parse_ics(text: &str, from_utc: DateTime<Utc>, to_utc: DateTime<Utc>) -> Vec<CalendarEvent> {
    let mut events: Vec<Vec<Prop>> = Vec::new();
    let mut cur: Option<Vec<Prop>> = None;
    let mut nested = 0usize;

    for line in unfold_ics(text) {
        if line.eq_ignore_ascii_case("BEGIN:VEVENT") {
            cur = Some(Vec::new());
            nested = 0;
            continue;
        }
        if line.eq_ignore_ascii_case("END:VEVENT") {
            if let Some(ev) = cur.take() {
                events.push(ev);
            }
            continue;
        }
        let Some(ref mut ev) = cur else {
            continue;
        };
        if line.len() >= 6 && line[..6].eq_ignore_ascii_case("BEGIN:") {
            nested += 1;
            continue;
        }
        if line.len() >= 4 && line[..4].eq_ignore_ascii_case("END:") {
            nested = nested.saturating_sub(1);
            continue;
        }
        if nested > 0 {
            continue;
        }
        if let Some(p) = parse_prop_line(&line) {
            ev.push(p);
        }
    }

    let mut overrides: HashSet<(String, i64)> = HashSet::new();
    for ev in &events {
        let rid = ev.iter().find(|p| p.name == "RECURRENCE-ID");
        let uid = ev.iter().find(|p| p.name == "UID").map(|p| p.value.as_str());
        if let (Some(r), Some(u)) = (rid, uid) {
            if let Some((dt, _)) = parse_ics_dt(r) {
                overrides.insert((u.to_string(), dt.timestamp_millis()));
            }
        }
    }

    let mut result = Vec::new();
    for ev in events {
        if ev
            .iter()
            .find(|p| p.name == "STATUS")
            .is_some_and(|p| p.value.eq_ignore_ascii_case("CANCELLED"))
        {
            continue;
        }
        let Some(dt_start_prop) = ev.iter().find(|p| p.name == "DTSTART") else {
            continue;
        };
        let Some((start_utc, all_day)) = parse_ics_dt(dt_start_prop) else {
            continue;
        };
        let end_utc = if let Some(dt_end) = ev.iter().find(|p| p.name == "DTEND") {
            parse_ics_dt(dt_end).map(|x| x.0).unwrap_or(start_utc)
        } else if let Some(dur) = ev.iter().find(|p| p.name == "DURATION") {
            parse_ics_duration(&dur.value)
                .map(|d| start_utc + d)
                .unwrap_or(start_utc)
        } else if all_day {
            start_utc + ChronoDur::days(1)
        } else {
            start_utc
        };
        let length = end_utc - start_utc;
        let title = ev
            .iter()
            .find(|p| p.name == "SUMMARY")
            .map(|p| unescape_ics(&p.value))
            .unwrap_or_else(|| "(no title)".to_string());
        let location = ev
            .iter()
            .find(|p| p.name == "LOCATION")
            .map(|p| unescape_ics(&p.value))
            .filter(|s| !s.is_empty());
        let uid = ev
            .iter()
            .find(|p| p.name == "UID")
            .map(|p| p.value.as_str())
            .unwrap_or("");
        let rrule = ev.iter().find(|p| p.name == "RRULE").map(|p| p.value.as_str());
        let is_override = ev.iter().any(|p| p.name == "RECURRENCE-ID");

        let starts: Vec<DateTime<Utc>> = if let Some(rr) = rrule.filter(|_| !is_override) {
            let mut exdates = HashSet::new();
            for p in ev.iter().filter(|p| p.name == "EXDATE") {
                for raw in p.value.split(',') {
                    let fake = Prop {
                        name: "EXDATE".to_string(),
                        params: p.params.clone(),
                        value: raw.to_string(),
                    };
                    if let Some((ex, _)) = parse_ics_dt(&fake) {
                        exdates.insert(ex.timestamp_millis());
                    }
                }
            }
            let earliest = from_utc - ChronoDur::milliseconds(length.num_milliseconds().max(0));
            let is_utc = dt_start_prop.value.trim().ends_with('Z');
            expand_rrule(start_utc, rr, all_day || is_utc, earliest, to_utc)
                .into_iter()
                .filter(|s| {
                    let ms = s.timestamp_millis();
                    !exdates.contains(&ms) && !overrides.contains(&(uid.to_string(), ms))
                })
                .collect()
        } else {
            vec![start_utc]
        };

        for s in starts {
            let f = s + length;
            if f <= from_utc && !(length.is_zero() && s >= from_utc) {
                continue;
            }
            if s >= to_utc {
                break;
            }
            result.push(CalendarEvent {
                title: title.clone(),
                start: s.timestamp_millis(),
                end: f.timestamp_millis(),
                all_day,
                location: location.clone(),
                calendar: String::new(),
                color: String::new(),
            });
        }
    }
    result
}

fn unfold_ics(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if (line.starts_with(' ') || line.starts_with('\t')) && !out.is_empty() {
            if let Some(last) = out.last_mut() {
                last.push_str(&line[1..]);
            }
        } else if !line.is_empty() {
            out.push(line.to_string());
        }
    }
    out
}

fn parse_prop_line(line: &str) -> Option<Prop> {
    let mut in_quotes = false;
    let mut colon = None;
    for (idx, ch) in line.char_indices() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == ':' && !in_quotes {
            colon = Some(idx);
            break;
        }
    }
    let c = colon?;
    let head = &line[..c];
    let val = line[c + 1..].to_string();
    let mut parts = head.split(';');
    let name = parts.next()?.trim().to_ascii_uppercase();
    let mut params = HashMap::new();
    for p in parts {
        if let Some((k, v)) = p.split_once('=') {
            params.insert(
                k.trim().to_ascii_uppercase(),
                v.trim().trim_matches('"').to_string(),
            );
        }
    }
    Some(Prop {
        name,
        params,
        value: val,
    })
}

fn unescape_ics(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some('t' | 'T') => out.push('\t'),
                Some(o) => out.push(o),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out.trim().to_string()
}

fn parse_ics_dt(p: &Prop) -> Option<(DateTime<Utc>, bool)> {
    let v = p.value.trim();
    if v.len() == 8 && v.chars().all(|c| c.is_ascii_digit()) {
        let d = NaiveDate::parse_from_str(v, "%Y%m%d").ok()?;
        let ndt = d.and_hms_opt(0, 0, 0)?;
        let local_dt = Local.from_local_datetime(&ndt).earliest()?;
        return Some((local_dt.with_timezone(&Utc), true));
    }
    if v.ends_with('Z') {
        let clean = v.trim_end_matches('Z');
        let ndt = NaiveDateTime::parse_from_str(clean, "%Y%m%dT%H%M%S").ok()?;
        return Some((Utc.from_utc_datetime(&ndt), false));
    }
    let ndt = NaiveDateTime::parse_from_str(v, "%Y%m%dT%H%M%S").ok()?;
    let all_day = p
        .params
        .get("VALUE")
        .is_some_and(|x| x.eq_ignore_ascii_case("DATE"));
    let local_dt = Local.from_local_datetime(&ndt).earliest()?;
    Some((local_dt.with_timezone(&Utc), all_day))
}

fn parse_ics_duration(s: &str) -> Option<ChronoDur> {
    let mut text = s.trim();
    let neg = text.starts_with('-');
    if neg || text.starts_with('+') {
        text = &text[1..];
    }
    if !text.starts_with('P') {
        return None;
    }
    text = &text[1..];
    let mut total_sec = 0i64;
    let mut in_time = false;
    let mut num = String::new();
    for ch in text.chars() {
        if ch == 'T' {
            in_time = true;
            num.clear();
            continue;
        }
        if ch.is_ascii_digit() {
            num.push(ch);
            continue;
        }
        let n: i64 = num.parse().ok()?;
        num.clear();
        match (in_time, ch) {
            (false, 'W') => total_sec += n * 7 * 86400,
            (false, 'D') => total_sec += n * 86400,
            (true, 'H') => total_sec += n * 3600,
            (true, 'M') => total_sec += n * 60,
            (true, 'S') => total_sec += n,
            _ => return None,
        }
    }
    Some(ChronoDur::seconds(if neg { -total_sec } else { total_sec }))
}

fn parse_byday_token(s: &str) -> Option<(i32, Weekday)> {
    let t = s.trim().to_ascii_uppercase();
    if t.len() < 2 {
        return None;
    }
    let wd = match &t[t.len() - 2..] {
        "MO" => Weekday::Mon,
        "TU" => Weekday::Tue,
        "WE" => Weekday::Wed,
        "TH" => Weekday::Thu,
        "FR" => Weekday::Fri,
        "SA" => Weekday::Sat,
        "SU" => Weekday::Sun,
        _ => return None,
    };
    let prefix = &t[..t.len() - 2];
    let ord = if prefix.is_empty() {
        0
    } else {
        prefix.parse::<i32>().ok()?
    };
    Some((ord, wd))
}

fn expand_rrule(
    first_utc: DateTime<Utc>,
    rrule: &str,
    keep_utc: bool,
    from_utc: DateTime<Utc>,
    to_utc: DateTime<Utc>,
) -> Vec<DateTime<Utc>> {
    let mut map: HashMap<String, String> = HashMap::new();
    for part in rrule.split(';') {
        if let Some((k, v)) = part.split_once('=') {
            let ku = k.trim().to_ascii_uppercase();
            if map.contains_key(&ku) {
                return vec![first_utc];
            }
            map.insert(ku, v.trim().to_string());
        }
    }
    let freq = map
        .get("FREQ")
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_default();
    let interval: i64 = map
        .get("INTERVAL")
        .and_then(|s| s.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(1);
    let count: usize = map
        .get("COUNT")
        .and_then(|s| s.parse().ok())
        .unwrap_or(usize::MAX);
    let until = map.get("UNTIL").and_then(|u| {
        parse_ics_dt(&Prop {
            name: "UNTIL".to_string(),
            params: HashMap::new(),
            value: u.clone(),
        })
        .map(|x| x.0)
    });
    let by_day: Vec<(i32, Weekday)> = map
        .get("BYDAY")
        .map(|s| s.split(',').filter_map(parse_byday_token).collect())
        .unwrap_or_default();
    let by_month_day: Vec<i32> = map
        .get("BYMONTHDAY")
        .map(|s| {
            s.split(',')
                .filter_map(|x| x.parse::<i32>().ok())
                .filter(|&n| n != 0)
                .collect()
        })
        .unwrap_or_default();
    let by_month: Vec<u32> = map
        .get("BYMONTH")
        .map(|s| {
            s.split(',')
                .filter_map(|x| x.parse::<u32>().ok())
                .filter(|&n| (1..=12).contains(&n))
                .collect()
        })
        .unwrap_or_default();

    let local_start: NaiveDateTime = if keep_utc {
        first_utc.naive_utc()
    } else {
        first_utc.with_timezone(&Local).naive_local()
    };
    let time = local_start.time();

    let skip = if count == usize::MAX && from_utc > first_utc {
        let days = (from_utc - first_utc).num_days() as f64;
        let p_days = match freq.as_str() {
            "DAILY" => 1.0,
            "WEEKLY" => 7.0,
            "MONTHLY" => 31.0,
            "YEARLY" => 366.0,
            _ => f64::MAX,
        };
        ((days / (p_days * interval as f64)).floor() as i64 - 2).max(0)
    } else {
        0
    };

    let mut out = Vec::new();
    let mut emitted = 0usize;
    for period in skip..skip + 3000 {
        if emitted >= count {
            break;
        }
        let n = period * interval;
        let mut cands: Vec<NaiveDateTime> = match freq.as_str() {
            "DAILY" => {
                let d = local_start.date() + ChronoDur::days(n);
                if by_day.is_empty() || by_day.iter().any(|(_, w)| *w == d.weekday()) {
                    vec![NaiveDateTime::new(d, time)]
                } else {
                    Vec::new()
                }
            }
            "WEEKLY" => {
                let base = local_start.date() + ChronoDur::weeks(n);
                if by_day.is_empty() {
                    vec![NaiveDateTime::new(base, time)]
                } else {
                    let week_start =
                        base - ChronoDur::days(base.weekday().num_days_from_monday() as i64);
                    let mut v = Vec::new();
                    for off in 0..7 {
                        let d = week_start + ChronoDur::days(off);
                        if by_day.iter().any(|(_, w)| *w == d.weekday()) {
                            v.push(NaiveDateTime::new(d, time));
                        }
                    }
                    v
                }
            }
            "MONTHLY" => {
                let (yr, mo) = add_months(local_start.year(), local_start.month(), n as i32);
                month_days(yr, mo, local_start.day(), time, &by_day, &by_month_day)
            }
            "YEARLY" => {
                let yr = local_start.year() + n as i32;
                if !by_month.is_empty() {
                    by_month
                        .iter()
                        .flat_map(|&m| month_days(yr, m, local_start.day(), time, &by_day, &by_month_day))
                        .collect()
                } else {
                    NaiveDate::from_ymd_opt(yr, local_start.month(), local_start.day())
                        .map(|d| vec![NaiveDateTime::new(d, time)])
                        .unwrap_or_default()
                }
            }
            _ => {
                if period == 0 {
                    vec![local_start]
                } else {
                    Vec::new()
                }
            }
        };

        if !by_month.is_empty() && matches!(freq.as_str(), "DAILY" | "WEEKLY" | "MONTHLY") {
            cands.retain(|dt| by_month.contains(&dt.month()));
        }
        cands.sort();
        cands.dedup();
        if cands.is_empty() && matches!(freq.as_str(), "" | "DAILY" | "WEEKLY") {
            break;
        }
        for l in cands {
            if l < local_start {
                continue;
            }
            let utc = if keep_utc {
                Utc.from_utc_datetime(&l)
            } else {
                Local
                    .from_local_datetime(&l)
                    .earliest()
                    .map(|x| x.with_timezone(&Utc))
                    .unwrap_or_else(|| Utc.from_utc_datetime(&l))
            };
            if until.is_some_and(|u| utc > u) || utc >= to_utc {
                return out;
            }
            emitted += 1;
            if utc >= from_utc {
                out.push(utc);
            }
            if emitted >= count {
                return out;
            }
        }
    }
    out
}

fn add_months(year: i32, month: u32, delta: i32) -> (i32, u32) {
    let total = year * 12 + (month as i32 - 1) + delta;
    let yr = total.div_euclid(12);
    let mo = total.rem_euclid(12) as u32 + 1;
    (yr, mo)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    NaiveDate::from_ymd_opt(ny, nm, 1)
        .and_then(|d| d.pred_opt())
        .map(|d| d.day())
        .unwrap_or(28)
}

fn month_days(
    year: i32,
    month: u32,
    default_day: u32,
    time: NaiveTime,
    by_day: &[(i32, Weekday)],
    by_month_day: &[i32],
) -> Vec<NaiveDateTime> {
    let dim = days_in_month(year, month) as i32;
    if by_day.is_empty() && by_month_day.is_empty() {
        return NaiveDate::from_ymd_opt(year, month, default_day)
            .map(|d| vec![NaiveDateTime::new(d, time)])
            .unwrap_or_default();
    }
    let mut out = Vec::new();
    for &bmd in by_month_day {
        let day = if bmd > 0 { bmd } else { dim + 1 + bmd };
        if (1..=dim).contains(&day) {
            if let Some(d) = NaiveDate::from_ymd_opt(year, month, day as u32) {
                out.push(NaiveDateTime::new(d, time));
            }
        }
    }
    for &(ord, wd) in by_day {
        let matching: Vec<NaiveDate> = (1..=dim as u32)
            .filter_map(|d| NaiveDate::from_ymd_opt(year, month, d))
            .filter(|d| d.weekday() == wd)
            .collect();
        if ord == 0 {
            for d in matching {
                out.push(NaiveDateTime::new(d, time));
            }
        } else if ord > 0 {
            if let Some(&d) = matching.get((ord - 1) as usize) {
                out.push(NaiveDateTime::new(d, time));
            }
        } else {
            let idx = matching.len() as i32 + ord;
            if idx >= 0 {
                if let Some(&d) = matching.get(idx as usize) {
                    out.push(NaiveDateTime::new(d, time));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_recurring_ics_events_and_exdates() {
        let ics = "\
BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
UID:standup@test\r\n\
DTSTART:20261201T090000Z\r\n\
DURATION:PT30M\r\n\
SUMMARY:Daily Standup\r\n\
RRULE:FREQ=DAILY;COUNT=4\r\n\
EXDATE:20261202T090000Z\r\n\
END:VEVENT\r\n\
END:VCALENDAR";
        let from = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        let to = Utc.with_ymd_and_hms(2026, 12, 10, 0, 0, 0).unwrap();
        let evs = parse_ics(ics, from, to);
        assert_eq!(evs.len(), 3);
        assert_eq!(evs[0].title, "Daily Standup");
        assert_eq!(evs[1].start, Utc.with_ymd_and_hms(2026, 12, 3, 9, 0, 0).unwrap().timestamp_millis());
    }
}
