use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveDate, Utc};
use hyperdeck_core::config::{ClaudeCredentialDir, ConfigStore};
use hyperdeck_core::paths::{now_unix_ms, write_private_atomic};
use hyperdeck_core::push::WakeSignal;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::Notify;

use crate::tool_process::{find_tool, home_dir, list_process_cmdlines, run_tool, run_tool_blocking};

const CLAUDE_HEALTHY_MS: i64 = 180_000;
const CLAUDE_MAX_WAIT_MS: i64 = 3_605_000;
const CLAUDE_TOKEN_MARGIN_MS: i64 = 60_000;
const CLAUDE_OFFLINE_RETRIES: i32 = 3;
const CLAUDE_OFFLINE_RETRY_MS: i64 = 30_000;
const CLAUDE_UNRECOGNIZED_MS: i64 = 900_000;
const CLAUDE_TOKEN_RECHECK_MS: i64 = 60_000;
const CLAUDE_REFUSED_RETRY_MS: i64 = 1_800_000;
const CLAUDE_CACHE_MAX_AGE_MS: i64 = 7 * 24 * 3600 * 1000;

const GROK_HEALTHY_MS: i64 = 180_000;
const GROK_TOKEN_RECHECK_MS: i64 = 60_000;
const GROK_REFUSED_RETRY_MS: i64 = 1_800_000;
const GROK_OFFLINE_RETRY_MS: i64 = 30_000;
const GROK_OFFLINE_RETRIES: i32 = 3;
const GROK_UNRECOGNIZED_MS: i64 = 900_000;
const GROK_MAX_WAIT_MS: i64 = 3_605_000;
const GROK_PLAN_CACHE_MS: i64 = 6 * 3_600_000;
const GROK_BILLING_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";
const GROK_SETTINGS_URL: &str = "https://cli-chat-proxy.grok.com/v1/settings";

const CODEXBAR_LAST_GOOD_HOLD_MS: i64 = 6 * 3_600_000;
const CODEXBAR_FRESH_EXTERNAL_MS: i64 = 600_000;
const CODEXBAR_OVERVIEW_STALE_MS: i64 = 3_600_000;

const CODEX_LIVE_INTERVAL_MS: i64 = 180_000;
const CODEX_LIVE_STALE_MS: i64 = 360_000;

const AGY_CLI_RETRY_MS: i64 = 30 * 60_000;
const AGY_CLI_REFRESH_COOLDOWN_MS: i64 = 60_000;

static MAX_TIER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"max_(\d+x)").unwrap());
static AGY_FLAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:^|\s)--(?P<name>[a-zA-Z_-]+)(?:=|\s+)(?:"(?P<double>[^"]*)"|'(?P<single>[^']*)'|(?P<bare>[^\s"']+))"#,
    )
    .unwrap()
});

const AGY_PROCESS_NAMES: [&str; 11] = [
    "agy",
    "language_server",
    "language-server",
    "Antigravity",
    "Antigravity IDE",
    "language_server_macos",
    "language_server_macos_arm",
    "language_server_linux",
    "language_server_windows_x64",
    "language_server_linux_x64",
    "language_server_linux_arm",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuotaLimit {
    pub label: String,
    pub percent: f64,
    pub resets_at: Option<i64>,
    pub window_sec: Option<i64>,
    pub severity: String,
    pub reset_description: Option<String>,
    pub delta_percent: Option<f64>,
    pub expected_percent: Option<f64>,
    pub pace_on_track: Option<bool>,
}

impl QuotaLimit {
    pub fn simple(
        label: impl Into<String>,
        percent: f64,
        resets_at: Option<i64>,
        window_sec: Option<i64>,
        severity: impl Into<String>,
    ) -> Self {
        Self {
            label: label.into(),
            percent,
            resets_at,
            window_sec,
            severity: severity.into(),
            reset_description: None,
            delta_percent: None,
            expected_percent: None,
            pace_on_track: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CodexUsage {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub total_input: Option<i64>,
    pub total_cached: Option<i64>,
    pub total_output: Option<i64>,
    pub total_reasoning: Option<i64>,
    pub total_tokens: Option<i64>,
    pub last_input: Option<i64>,
    pub last_output: Option<i64>,
    pub context_window: Option<i64>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuotaProvider {
    pub id: String,
    pub name: String,
    pub plan: String,
    pub limits: Vec<QuotaLimit>,
    pub extra: Option<String>,
    pub updated_at: Option<i64>,
    pub error: Option<String>,
    pub codex: Option<CodexUsage>,
    #[serde(default = "default_source")]
    pub source: String,
}

fn default_source() -> String {
    "local".to_string()
}

impl QuotaProvider {
    pub fn local(
        id: impl Into<String>,
        name: impl Into<String>,
        plan: impl Into<String>,
        limits: Vec<QuotaLimit>,
        extra: Option<String>,
        updated_at: Option<i64>,
        error: Option<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            plan: plan.into(),
            limits,
            extra,
            updated_at,
            error,
            codex: None,
            source: "local".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuotaSubscriptionCost {
    pub id: String,
    pub name: String,
    pub tokens: i64,
    pub cost: f64,
    pub currency_code: String,
    pub session_cost: f64,
    pub session_tokens: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuotaTopModelCost {
    pub model_name: String,
    pub provider_id: String,
    pub provider_name: String,
    pub cost: f64,
    pub tokens: i64,
    pub currency_code: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuotaOverview {
    pub total_tokens: i64,
    pub total_cost: f64,
    pub currency_code: String,
    pub window_days: i32,
    pub provider_count: usize,
    pub updated_at: i64,
    pub subscriptions: Vec<QuotaSubscriptionCost>,
    pub top_models: Vec<QuotaTopModelCost>,
}

// ---- CodexBar

pub struct CodexBar;

impl CodexBar {
    pub fn display_name(raw_id: &str) -> String {
        match raw_id.to_ascii_lowercase().as_str() {
            "claude" => "Claude",
            "codex" => "Codex",
            "antigravity" => "Antigravity",
            "cursor" => "Cursor",
            "copilot" => "Copilot",
            "gemini" => "Gemini",
            "windsurf" => "Windsurf",
            "zai" => "z.ai",
            "openrouter" => "OpenRouter",
            "alibaba" => "Alibaba Coding Plan",
            "alibabatokenplan" => "Alibaba Token Plan",
            "deepseek" => "DeepSeek",
            "perplexity" => "Perplexity",
            "warp" => "Warp",
            "kimi" => "Kimi",
            "longcat" => "LongCat",
            "minimax" => "MiniMax",
            "moonshot" => "Moonshot",
            "amp" => "Amp",
            "augment" => "Augment",
            "factory" => "Factory",
            "jetbrains" => "JetBrains AI",
            "kilo" => "Kilo",
            "kiro" => "Kiro",
            "ollama" => "Ollama",
            "opencode" => "OpenCode",
            "opencodego" => "OpenCode Go",
            "opencodex" => "OpenCodex",
            "synthetic" => "Synthetic",
            "vertexai" => "Vertex AI",
            "abacus" => "Abacus",
            _ => {
                let mut chars = raw_id.chars();
                return match chars.next() {
                    Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
                    None => String::new(),
                };
            }
        }
        .to_string()
    }

    pub fn select_overview(
        overview: Option<&QuotaOverview>,
        enabled: bool,
        now: i64,
    ) -> Option<QuotaOverview> {
        let ov = overview?;
        if enabled && now - ov.updated_at <= CODEXBAR_OVERVIEW_STALE_MS {
            Some(ov.clone())
        } else {
            None
        }
    }

    pub fn parse_usage(json: &str, exit_code: i32) -> Result<Vec<QuotaProvider>, String> {
        let doc: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
        let arr = doc
            .as_array()
            .ok_or_else(|| "Expected a CodexBar provider array".to_string())?;
        let mut providers = Vec::new();
        let mut seen = HashSet::new();

        for item in arr {
            let Some(raw_id) = item
                .get("provider")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if raw_id.eq_ignore_ascii_case("cli") {
                continue;
            }
            let id = raw_id.to_ascii_lowercase();
            if !seen.insert(id.clone()) {
                continue;
            }
            let name = Self::display_name(raw_id);
            let usage = item.get("usage");
            let item_pace = item.get("pace");
            let err_val = item.get("error");
            let mut message = err_val
                .and_then(|e| {
                    e.as_str()
                        .map(str::to_string)
                        .or_else(|| e.get("message").and_then(|m| m.as_str()).map(str::to_string))
                });
            if err_val.is_some_and(|e| e.is_object()) && message.is_none() {
                message = Some("CodexBar provider unavailable".to_string());
            }

            let labels = item.get("rateWindowLabels");
            let mut limits = Vec::new();
            let mut add_window =
                |win: Option<&Value>, label: &str, pace: Option<&Value>| {
                    let Some(w) = win.filter(|v| v.is_object()) else {
                        return;
                    };
                    if w.get("isSyntheticPlaceholder").and_then(|v| v.as_bool()) == Some(true) {
                        return;
                    }
                    let Some(pct) = json_num(w, "usedPercent") else {
                        return;
                    };
                    let pct = pct.max(0.0);
                    let minutes = json_num(w, "windowMinutes");
                    let title = labels
                        .and_then(|l| l.get(label))
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            if matches!(label, "primary" | "secondary" | "tertiary") {
                                match minutes {
                                    Some(m) if (m - 300.0).abs() < 1e-9 => "5-hour session".to_string(),
                                    Some(m) if (m - 10080.0).abs() < 1e-9 => "Weekly".to_string(),
                                    Some(m) if m > 0.0 => format_hours_label(m / 60.0),
                                    _ => match label {
                                        "primary" => "Primary limit".to_string(),
                                        "secondary" => "Secondary limit".to_string(),
                                        _ => "Additional limit".to_string(),
                                    },
                                }
                            } else {
                                label.to_string()
                            }
                        });
                    let reset_desc = w
                        .get("resetDescription")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let window_sec = minutes
                        .filter(|&m| m > 0.0 && m <= 525_600.0)
                        .map(|m| (m * 60.0) as i64);
                    let severity = severity_for(pct);
                    limits.push(QuotaLimit {
                        label: title,
                        percent: pct,
                        resets_at: w.get("resetsAt").and_then(|v| v.as_str()).and_then(iso_ms),
                        window_sec,
                        severity: severity.to_string(),
                        reset_description: reset_desc,
                        delta_percent: pace.and_then(|p| json_num(p, "deltaPercent")),
                        expected_percent: pace.and_then(|p| json_num(p, "expectedUsedPercent")),
                        pace_on_track: pace
                            .and_then(|p| p.get("willLastToReset"))
                            .and_then(|v| v.as_bool()),
                    });
                };

            add_window(
                usage.and_then(|u| u.get("primary")),
                "primary",
                item_pace.and_then(|p| p.get("primary")),
            );
            add_window(
                usage.and_then(|u| u.get("secondary")),
                "secondary",
                item_pace.and_then(|p| p.get("secondary")),
            );
            add_window(
                usage.and_then(|u| u.get("tertiary")),
                "tertiary",
                item_pace.and_then(|p| p.get("tertiary")),
            );
            if let Some(extra_arr) = usage
                .and_then(|u| u.get("extraRateWindows"))
                .and_then(|v| v.as_array())
            {
                for w in extra_arr {
                    let title = w
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Additional limit");
                    add_window(w.get("window"), title, None);
                }
            }

            let plan = usage
                .and_then(|u| u.get("loginMethod"))
                .and_then(|v| v.as_str())
                .or_else(|| {
                    usage
                        .and_then(|u| u.get("planObservation"))
                        .and_then(|p| p.get("rawPlan"))
                        .and_then(|v| v.as_str())
                })
                .unwrap_or(&name)
                .to_string();
            let credits = item
                .get("credits")
                .and_then(|c| json_num(c, "remaining"))
                .map(|c| format!("Credits: {}", format_decimal_2(c)));
            let updated_at = usage
                .and_then(|u| u.get("updatedAt"))
                .and_then(|v| v.as_str())
                .and_then(iso_ms)
                .or_else(|| {
                    item.get("updatedAt")
                        .and_then(|v| v.as_str())
                        .and_then(iso_ms)
                })
                .unwrap_or_else(now_unix_ms);
            let final_err = message.or_else(|| {
                limits
                    .is_empty()
                    .then(|| "CodexBar returned no measured limits".to_string())
            });
            providers.push(QuotaProvider {
                id,
                name,
                plan,
                limits,
                extra: credits,
                updated_at: Some(updated_at),
                error: final_err,
                codex: None,
                source: "codexbar".to_string(),
            });
        }
        if exit_code != 0 && providers.is_empty() {
            return Err(format!("CodexBar exited with code {}", exit_code));
        }
        Ok(providers)
    }

    pub fn parse_cost(
        json: &str,
        exit_code: i32,
        reference_date: Option<NaiveDate>,
    ) -> Result<Option<QuotaOverview>, String> {
        let doc: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
        let arr = doc
            .as_array()
            .ok_or_else(|| "Expected a CodexBar cost array".to_string())?;

        let mut items: Vec<(&Value, String, String)> = Vec::new();
        let mut min_window: Option<i32> = None;

        for item in arr {
            let Some(raw_id) = item
                .get("provider")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if raw_id.eq_ignore_ascii_case("cli") {
                continue;
            }
            let id = raw_id.to_ascii_lowercase();
            items.push((item, raw_id.to_string(), id));

            let totals = item.get("totals");
            let daily = item.get("daily");
            let has_data = json_num(item, "last30DaysCostUSD")
                .or_else(|| totals.and_then(|t| json_num(t, "totalCost")))
                .unwrap_or(0.0)
                > 0.0
                || json_num(item, "last30DaysTokens")
                    .or_else(|| totals.and_then(|t| json_num(t, "totalTokens")))
                    .unwrap_or(0.0)
                    > 0.0
                || daily.and_then(|d| d.as_array()).is_some_and(|a| !a.is_empty());
            if !has_data {
                continue;
            }
            let item_win = item
                .get("historyDays")
                .and_then(|v| v.as_f64())
                .filter(|&hd| hd.is_finite() && hd >= 1.0)
                .map(|hd| (hd as i32).min(30))
                .unwrap_or(30);
            min_window = Some(min_window.map_or(item_win, |cur| cur.min(item_win)));
        }

        let window_days = min_window.unwrap_or(30);
        let mut subs: Vec<QuotaSubscriptionCost> = Vec::new();
        let mut models: HashMap<(String, String, String), QuotaTopModelCost> = HashMap::new();

        for (item, raw_id, id) in items {
            let name = Self::display_name(&raw_id);
            let currency = item
                .get("currencyCode")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_uppercase)
                .unwrap_or_else(|| "USD".to_string());
            let totals = item.get("totals");
            let mut parsed_daily: Vec<(NaiveDate, f64, i64, Option<&Value>)> = Vec::new();
            if let Some(daily_arr) = item.get("daily").and_then(|v| v.as_array()) {
                for d in daily_arr {
                    if let Some(ds) = d.get("date").and_then(|v| v.as_str()) {
                        if let Ok(date) = NaiveDate::parse_from_str(ds, "%Y-%m-%d") {
                            let cost = json_num(d, "totalCost").unwrap_or(0.0);
                            let toks = json_num(d, "totalTokens").unwrap_or(0.0) as i64;
                            parsed_daily.push((date, cost, toks, d.get("modelBreakdowns")));
                        }
                    }
                }
            }
            let anchor = reference_date
                .or_else(|| {
                    item.get("updatedAt")
                        .and_then(|v| v.as_str())
                        .and_then(iso_ms)
                        .and_then(|ms| DateTime::from_timestamp_millis(ms).map(|dt| dt.date_naive()))
                })
                .or_else(|| parsed_daily.iter().map(|x| x.0).max())
                .unwrap_or_else(|| Utc::now().date_naive());
            let window_start = anchor - ChronoDuration::days((window_days - 1) as i64);
            let filtered: Vec<_> = parsed_daily
                .into_iter()
                .filter(|(d, _, _, _)| *d >= window_start && *d <= anchor)
                .collect();
            let has_filtered = !filtered.is_empty();

            let mut daily_cost = 0.0;
            let mut daily_tokens = 0i64;
            let mut item_models = Vec::new();
            for (_, dc, dt, bdowns) in &filtered {
                daily_cost += dc;
                daily_tokens += dt;
                if let Some(arr) = bdowns.and_then(|v| v.as_array()) {
                    for m in arr {
                        let Some(m_name) = m
                            .get("modelName")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        else {
                            continue;
                        };
                        let mc = json_num(m, "cost").unwrap_or(0.0).max(0.0);
                        let mt = (json_num(m, "totalTokens").unwrap_or(0.0) as i64).max(0);
                        item_models.push((m_name.to_string(), mc, mt));
                    }
                }
            }

            let hist_days = item
                .get("historyDays")
                .and_then(|v| v.as_f64())
                .filter(|&h| h.is_finite() && h >= 1.0)
                .map(|h| h as i32);

            let (raw_cost, raw_tok) = if hist_days == Some(window_days)
                || (hist_days.is_none() && window_days == 30)
            {
                let rc = json_num(item, "last30DaysCostUSD")
                    .or_else(|| totals.and_then(|t| json_num(t, "totalCost")))
                    .or_else(|| has_filtered.then_some(daily_cost));
                let rt = json_num(item, "last30DaysTokens")
                    .or_else(|| totals.and_then(|t| json_num(t, "totalTokens")))
                    .map(|t| t as i64)
                    .or_else(|| has_filtered.then_some(daily_tokens));
                (rc, rt)
            } else if hist_days.is_some_and(|h| h > 30) && window_days == 30 {
                let rc = json_num(item, "last30DaysCostUSD")
                    .or_else(|| has_filtered.then_some(daily_cost));
                let rt = json_num(item, "last30DaysTokens")
                    .map(|t| t as i64)
                    .or_else(|| has_filtered.then_some(daily_tokens));
                (rc, rt)
            } else {
                if !has_filtered {
                    continue;
                }
                (Some(daily_cost), Some(daily_tokens))
            };

            if raw_cost.is_none() && raw_tok.is_none() {
                continue;
            }
            let cost = raw_cost.unwrap_or(0.0).max(0.0);
            let tok = raw_tok.unwrap_or(0).max(0);
            if cost <= 0.0 && tok <= 0 && !has_filtered {
                continue;
            }
            let sess_cost = json_num(item, "sessionCostUSD").unwrap_or(0.0).max(0.0);
            let sess_tok = (json_num(item, "sessionTokens").unwrap_or(0.0) as i64).max(0);
            subs.push(QuotaSubscriptionCost {
                id: id.clone(),
                name: name.clone(),
                tokens: tok,
                cost,
                currency_code: currency.clone(),
                session_cost: sess_cost,
                session_tokens: sess_tok,
            });
            for (m_name, mc, mt) in item_models {
                let key = (id.clone(), m_name.to_ascii_lowercase(), currency.clone());
                let entry = models.entry(key).or_insert_with(|| QuotaTopModelCost {
                    model_name: m_name,
                    provider_id: id.clone(),
                    provider_name: name.clone(),
                    cost: 0.0,
                    tokens: 0,
                    currency_code: currency.clone(),
                });
                entry.cost += mc;
                entry.tokens += mt;
            }
        }

        if subs.is_empty() {
            if exit_code != 0 {
                return Err(format!("CodexBar cost exited with code {}", exit_code));
            }
            return Ok(None);
        }

        let mut curr_stats: HashMap<String, (usize, f64)> = HashMap::new();
        for s in &subs {
            let e = curr_stats
                .entry(s.currency_code.to_ascii_uppercase())
                .or_insert((0, 0.0));
            e.0 += 1;
            e.1 += s.cost;
        }
        let overview_currency = curr_stats
            .into_iter()
            .max_by(|(ca, (cnt_a, cost_a)), (cb, (cnt_b, cost_b))| {
                cnt_a
                    .cmp(cnt_b)
                    .then_with(|| (ca == "USD").cmp(&(cb == "USD")))
                    .then_with(|| cost_a.partial_cmp(cost_b).unwrap_or(std::cmp::Ordering::Equal))
            })
            .map(|(c, _)| c)
            .unwrap_or_else(|| "USD".to_string());

        let total_cost: f64 = subs
            .iter()
            .filter(|s| s.currency_code.eq_ignore_ascii_case(&overview_currency))
            .map(|s| s.cost)
            .sum();
        let total_tokens: i64 = subs
            .iter()
            .filter(|s| s.currency_code.eq_ignore_ascii_case(&overview_currency))
            .map(|s| s.tokens)
            .sum();
        subs.sort_by(|a, b| {
            b.currency_code
                .eq_ignore_ascii_case(&overview_currency)
                .cmp(&a.currency_code.eq_ignore_ascii_case(&overview_currency))
                .then_with(|| {
                    b.cost
                        .partial_cmp(&a.cost)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| b.tokens.cmp(&a.tokens))
        });

        let mut top_models: Vec<QuotaTopModelCost> = models
            .into_values()
            .filter(|m| m.currency_code.eq_ignore_ascii_case(&overview_currency))
            .collect();
        top_models.sort_by(|a, b| {
            b.cost
                .partial_cmp(&a.cost)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.tokens.cmp(&a.tokens))
        });
        top_models.truncate(6);

        Ok(Some(QuotaOverview {
            total_tokens,
            total_cost,
            currency_code: overview_currency,
            window_days,
            provider_count: subs.len(),
            updated_at: now_unix_ms(),
            subscriptions: subs,
            top_models,
        }))
    }

    pub fn held_reading(previous: Option<&QuotaProvider>, now: i64) -> Option<QuotaProvider> {
        let p = previous?;
        if p.error.is_some() || p.limits.is_empty() {
            return None;
        }
        let at = p.updated_at?;
        if now - at > CODEXBAR_LAST_GOOD_HOLD_MS {
            return None;
        }
        let limits: Vec<QuotaLimit> = p
            .limits
            .iter()
            .filter(|l| l.resets_at.is_none_or(|r| r > now))
            .cloned()
            .collect();
        if limits.is_empty() {
            return None;
        }
        let mut out = p.clone();
        out.limits = limits;
        Some(out)
    }

    pub fn merge(
        previous: &[QuotaProvider],
        latest: Vec<QuotaProvider>,
        now: i64,
    ) -> Vec<QuotaProvider> {
        let mut out = Vec::with_capacity(latest.len());
        for p in &latest {
            let old = previous.iter().find(|o| o.id == p.id);
            if p.error.is_none() && !p.limits.is_empty() {
                out.push(p.clone());
                continue;
            }
            if let Some(held) = Self::held_reading(old, now) {
                out.push(held);
                continue;
            }
            if p.limits.is_empty() {
                if let Some(mut o) = old.cloned() {
                    o.error = Some(
                        p.error
                            .clone()
                            .unwrap_or_else(|| "CodexBar returned no data".to_string()),
                    );
                    out.push(o);
                    continue;
                }
            }
            out.push(p.clone());
        }
        for old in previous {
            if !latest.iter().any(|p| p.id == old.id) {
                let mut missing = old.clone();
                missing.limits.clear();
                missing.error = Some("CodexBar omitted this provider".to_string());
                out.push(missing);
            }
        }
        out
    }

    pub fn select(
        local: Option<QuotaProvider>,
        external: Option<QuotaProvider>,
        now: i64,
    ) -> Option<QuotaProvider> {
        let codex_usage = local.as_ref().and_then(|l| l.codex.clone());
        if let Some(mut ext) = external.clone() {
            if ext.error.is_none()
                && !ext.limits.is_empty()
                && ext.updated_at.is_some_and(|u| now - u <= CODEXBAR_FRESH_EXTERNAL_MS)
            {
                ext.codex = codex_usage;
                return Some(ext);
            }
        }
        if let Some(loc) = local.clone() {
            if loc.error.is_none() && !loc.limits.is_empty() {
                return Some(loc);
            }
        }
        if let Some(mut held) = Self::held_reading(external.as_ref(), now) {
            held.codex = codex_usage;
            return Some(held);
        }
        if let Some(mut ext) = external {
            if ext.error.is_none() {
                ext.error = Some("CodexBar data is stale".to_string());
            }
            ext.codex = codex_usage;
            return Some(ext);
        }
        local
    }
}

// ---- Codex live RPC

pub struct CodexQuota;

impl CodexQuota {
    pub fn find() -> Option<PathBuf> {
        find_tool("codex")
    }

    pub async fn read_async(path: &Path) -> Result<QuotaProvider, String> {
        let mut child = Command::new(path)
            .arg("app-server")
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("Could not start Codex app-server: {}", e))?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "missing stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "missing stdout".to_string())?;
        let mut reader = BufReader::new(stdout).lines();

        let fut = async {
            let init = json!({
                "id": 1,
                "method": "initialize",
                "params": {
                    "clientInfo": {
                        "name": "hyperdeck",
                        "title": "HyperDeck",
                        "version": hyperdeck_core::paths::VERSION,
                    }
                }
            });
            stdin
                .write_all(format!("{}\n", init).as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            stdin.flush().await.map_err(|e| e.to_string())?;
            Self::read_response(&mut reader, 1).await?;

            stdin
                .write_all(format!("{}\n", json!({ "method": "initialized" })).as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            let read_req = json!({
                "id": 2,
                "method": "account/rateLimits/read",
                "params": { "excludeResetCreditDetails": true, "supportsLunaReserve": false }
            });
            stdin
                .write_all(format!("{}\n", read_req).as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            stdin.flush().await.map_err(|e| e.to_string())?;
            let res = Self::read_response(&mut reader, 2).await?;
            Self::parse(&res, now_unix_ms())
        };

        let out = tokio::time::timeout(Duration::from_secs(15), fut).await;
        let _ = child.kill().await;
        let _ = child.wait().await;
        match out {
            Ok(res) => res,
            Err(_) => Err("Codex quota request timed out".to_string()),
        }
    }

    async fn read_response(
        lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        expected_id: i64,
    ) -> Result<Value, String> {
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(root) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if root.get("method").is_some() {
                continue;
            }
            if root.get("id").and_then(|v| v.as_i64()) != Some(expected_id) {
                continue;
            }
            let has_err = root
                .get("error")
                .is_some_and(|e| !e.is_null());
            if has_err {
                return Err(format!(
                    "Codex app-server rejected {}",
                    if expected_id == 1 {
                        "initialize"
                    } else {
                        "account/rateLimits/read"
                    }
                ));
            }
            if let Some(res) = root.get("result") {
                if !res.is_object() {
                    return Err("Codex app-server returned an invalid result".to_string());
                }
                return Ok(res.clone());
            }
        }
        Err("Codex app-server exited before returning quota".to_string())
    }

    pub fn parse(result: &Value, now: i64) -> Result<QuotaProvider, String> {
        let rate = result
            .get("rateLimitsByLimitId")
            .and_then(|m| m.get("codex"))
            .filter(|v| v.is_object())
            .or_else(|| result.get("rateLimits").filter(|v| v.is_object()))
            .ok_or_else(|| "Codex returned no measured quota limits".to_string())?;

        let mut limits = Vec::new();
        for key in ["primary", "secondary"] {
            let Some(w) = rate.get(key).filter(|v| v.is_object()) else {
                continue;
            };
            let Some(pct) = json_num(w, "usedPercent") else {
                continue;
            };
            let pct = pct.max(0.0);
            let mins = json_num(w, "windowDurationMins");
            let label = match mins {
                Some(m) if (m - 300.0).abs() < 1e-9 => "5-hour".to_string(),
                Some(m) if (m - 10080.0).abs() < 1e-9 => "Weekly".to_string(),
                Some(m) if m >= 1440.0 => format!("{}-day", format_decimal_1(m / 1440.0)),
                Some(m) if m > 0.0 => format!("{}-hour", format_decimal_1(m / 60.0)),
                _ => key.to_string(),
            };
            let resets_at = json_num(w, "resetsAt")
                .filter(|&r| (0.0..=253_402_300_799.0).contains(&r))
                .map(|r| (r * 1000.0) as i64);
            let window_sec = mins
                .filter(|&m| m > 0.0 && m <= 525_600.0)
                .map(|m| (m * 60.0) as i64);
            limits.push(QuotaLimit::simple(
                label,
                pct,
                resets_at,
                window_sec,
                severity_for(pct),
            ));
        }
        if limits.is_empty() {
            return Err("Codex returned no measured quota limits".to_string());
        }
        let credits = rate.get("credits");
        let mut extra = if credits
            .and_then(|c| c.get("unlimited"))
            .and_then(|v| v.as_bool())
            == Some(true)
        {
            Some("Credits: unlimited".to_string())
        } else if credits
            .and_then(|c| c.get("hasCredits"))
            .and_then(|v| v.as_bool())
            == Some(false)
        {
            Some("Credits not enabled".to_string())
        } else {
            credits
                .and_then(|c| c.get("balance"))
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| v.is_finite())
                .map(|v| format!("Credits: {}", format_thousands_2(v)))
        };
        let reached = limits.iter().any(|l| l.percent >= 100.0)
            || rate
                .get("rateLimitReachedType")
                .is_some_and(|v| v.is_string())
            || rate
                .get("spendControlReached")
                .and_then(|v| v.as_bool())
                == Some(true)
            || result
                .get("ordinaryUsageAllowed")
                .and_then(|v| v.as_bool())
                == Some(false);
        if reached {
            extra = Some(match extra {
                Some(x) => format!("Limit reached · {}", x),
                None => "Limit reached".to_string(),
            });
        }
        let plan_raw = rate
            .get("planType")
            .and_then(|v| v.as_str())
            .map(|s| s.replace('_', " "))
            .unwrap_or_default();
        let plan = capitalize_first(plan_raw.trim(), "Codex");

        Ok(QuotaProvider {
            id: "codex".to_string(),
            name: "Codex".to_string(),
            plan,
            limits,
            extra,
            updated_at: Some(now),
            error: None,
            codex: None,
            source: "codex-app-server".to_string(),
        })
    }
}

// ---- Grok Quota

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrokAuthKind {
    None,
    Expired,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrokSignIn {
    pub token: String,
    pub plan_fallback: String,
}

#[derive(Debug, Clone)]
pub struct GrokReading {
    pub percent: Option<f64>,
    pub resets_at: Option<i64>,
    pub window_sec: Option<i64>,
    pub label: String,
    pub tier: Option<String>,
    pub extra: Option<String>,
    pub has_prepaid: bool,
}

pub struct GrokQuota;

impl GrokQuota {
    pub fn default_auth_path() -> PathBuf {
        crate::sessions::SessionMonitor::grok_home().join("auth.json")
    }

    pub fn read_auth(json: &str, now_ms: i64) -> (GrokAuthKind, Option<GrokSignIn>) {
        let Ok(Value::Object(root)) = serde_json::from_str::<Value>(json) else {
            return (GrokAuthKind::None, None);
        };
        let mut preferred: Option<GrokSignIn> = None;
        let mut legacy: Option<GrokSignIn> = None;
        let mut expired = false;
        for (k, v) in root {
            if !v.is_object() {
                continue;
            }
            let where_rank = if k.starts_with("https://auth.x.ai::") {
                1
            } else if k == "https://accounts.x.ai/sign-in" {
                2
            } else {
                0
            };
            if where_rank == 0 {
                continue;
            }
            let Some(token) = v.get("key").and_then(|x| x.as_str()).filter(|s| !s.is_empty())
            else {
                continue;
            };
            if token.starts_with("xai-")
                || token.to_ascii_lowercase().contains("cookie:")
                || token.contains(';')
            {
                continue;
            }
            let Some(exp) = v
                .get("expires_at")
                .or_else(|| v.get("expiresAt"))
                .and_then(|x| x.as_str())
                .and_then(iso_ms)
            else {
                continue;
            };
            if exp - now_ms < 60_000 {
                expired = true;
                continue;
            }
            let mode = v
                .get("auth_mode")
                .or_else(|| v.get("authMode"))
                .and_then(|x| x.as_str());
            let plan = if mode.is_some_and(|m| m.eq_ignore_ascii_case("oidc")) {
                "SuperGrok".to_string()
            } else {
                mode.map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Grok")
                    .to_string()
            };
            let si = GrokSignIn {
                token: token.to_string(),
                plan_fallback: plan,
            };
            if where_rank == 1 && preferred.is_none() {
                preferred = Some(si);
            } else if where_rank == 2 && legacy.is_none() {
                legacy = Some(si);
            }
        }
        if let Some(chosen) = preferred.or(legacy) {
            (GrokAuthKind::Ready, Some(chosen))
        } else if expired {
            (GrokAuthKind::Expired, None)
        } else {
            (GrokAuthKind::None, None)
        }
    }

    pub fn parse_credits(json: &str, now_ms: i64) -> Option<GrokReading> {
        let root: Value = serde_json::from_str(json).ok()?;
        let config = root.get("config")?.as_object()?;
        let cfg_val = Value::Object(config.clone());
        let raw = json_num(&cfg_val, "creditUsagePercent");
        let mut percent = raw;
        if percent.is_none() {
            if let (Some(cap), Some(used)) = (
                config
                    .get("onDemandCap")
                    .and_then(|v| json_num(v, "val"))
                    .filter(|&c| c > 0.0),
                config.get("onDemandUsed").and_then(|v| json_num(v, "val")),
            ) {
                percent = Some(used / cap * 100.0);
            }
        }

        let current = config.get("currentPeriod");
        let current_end = current
            .and_then(|c| c.get("end"))
            .and_then(|v| v.as_str())
            .and_then(iso_ms);
        let end = current_end.or_else(|| {
            config
                .get("billingPeriodEnd")
                .and_then(|v| v.as_str())
                .and_then(iso_ms)
        });
        let start = if current_end.is_none() {
            config
                .get("billingPeriodStart")
                .and_then(|v| v.as_str())
                .and_then(iso_ms)
        } else {
            current
                .and_then(|c| c.get("start"))
                .and_then(|v| v.as_str())
                .and_then(iso_ms)
        };
        let window_sec = match (start, end) {
            (Some(s), Some(e)) if e > s && s <= now_ms => {
                let mins = (e - s) / 60_000;
                (mins > 0).then_some(mins * 60)
            }
            _ => None,
        };

        let prepaid = Self::prepaid_usd(config.get("prepaidBalance"));
        if percent.is_none() && end.is_none() && prepaid.is_none() {
            return None;
        }
        let tier = Self::plan_name(
            config
                .get("subscriptionTier")
                .or_else(|| config.get("subscription_tier"))
                .or_else(|| root.get("subscriptionTier"))
                .or_else(|| root.get("subscription_tier"))
                .and_then(|v| v.as_str()),
        );
        let products = raw
            .map(|rep| Self::products(config.get("productUsage"), rep))
            .unwrap_or_default();
        let mut parts = Vec::new();
        if !products.is_empty() {
            let p_str: Vec<String> = products
                .iter()
                .map(|(n, p)| format!("{} {}%", n, format_decimal_1(*p)))
                .collect();
            parts.push(p_str.join(" · "));
        }
        if let Some(usd) = prepaid {
            parts.push(format!("Prepaid ${:.2}", usd));
        }
        let extra = (!parts.is_empty()).then(|| parts.join(" · "));
        Some(GrokReading {
            percent: percent.map(|p| p.clamp(0.0, 100.0)),
            resets_at: end,
            window_sec,
            label: Self::window_label(window_sec).to_string(),
            tier,
            extra,
            has_prepaid: prepaid.is_some(),
        })
    }

    pub fn parse_settings_plan(json: &str) -> Option<String> {
        let root: Value = serde_json::from_str(json).ok()?;
        Self::plan_name(
            root.get("subscription_tier_display")
                .or_else(|| root.get("subscriptionTierDisplay"))
                .and_then(|v| v.as_str()),
        )
    }

    pub fn plan_name(raw: Option<&str>) -> Option<String> {
        let raw = raw?.trim();
        if raw.is_empty() {
            return None;
        }
        let compact: String = raw
            .chars()
            .filter(|c| c.is_alphabetic())
            .flat_map(|c| c.to_lowercase())
            .collect();
        Some(match compact.as_str() {
            "supergrokheavy" | "heavy" => "SuperGrok Heavy".to_string(),
            "supergrok" => "SuperGrok".to_string(),
            _ => raw.to_string(),
        })
    }

    pub fn window_label(window_sec: Option<i64>) -> &'static str {
        let Some(sec) = window_sec.filter(|&s| s > 0) else {
            return "Credits";
        };
        let days = sec as f64 / 86400.0;
        if (6.0..=8.0).contains(&days) {
            "Weekly"
        } else if (27.0..=32.0).contains(&days) {
            "Monthly"
        } else {
            "Credits"
        }
    }

    fn prepaid_usd(balance: Option<&Value>) -> Option<f64> {
        let obj = balance?.as_object()?;
        let Some(val) = obj.get("val") else {
            return obj.is_empty().then_some(0.0);
        };
        let cents = match val {
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Some(i)
                } else {
                    n.as_f64()
                        .filter(|&d| d.is_finite() && d >= 0.0 && (d - d.round()).abs() < 0.001)
                        .map(|d| d.round() as i64)
                }
            }
            Value::String(s) => s.parse::<i64>().ok(),
            _ => None,
        };
        cents.filter(|&c| c >= 0).map(|c| c as f64 / 100.0)
    }

    fn products(array: Option<&Value>, raw_percent: f64) -> Vec<(String, f64)> {
        let Some(arr) = array.and_then(|v| v.as_array()) else {
            return Vec::new();
        };
        let mut all = Vec::new();
        for item in arr {
            let Some(name) = item
                .get("product")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Vec::new();
            };
            let Some(pct) = json_num(item, "usagePercent").filter(|&p| p >= 0.0) else {
                return Vec::new();
            };
            let mapped = match name {
                "GrokBuild" => "Grok Build",
                "GrokChat" => "Grok Chat",
                "GrokImagine" => "Grok Imagine",
                "GrokAppBuilder" => "Grok App Builder",
                other => other,
            };
            all.push((mapped.to_string(), pct));
        }
        let sum: f64 = all.iter().map(|x| x.1).sum();
        if (sum - raw_percent).abs() > 1.0 {
            return Vec::new();
        }
        all.retain(|x| x.1 > 0.0);
        all.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        all
    }
}

// ---- Antigravity Quota

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AntigravityEndpoint {
    pub port: u16,
    pub csrf_token: String,
    pub scheme: String,
    pub host: String,
}

impl AntigravityEndpoint {
    pub fn base_url(&self) -> String {
        format!("{}://{}:{}", self.scheme, self.host, self.port)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AntigravityCliOutcome {
    Ok,
    AuthRequired,
    Unavailable,
}

pub struct AntigravityQuota;

impl AntigravityQuota {
    pub fn find_cli() -> Option<PathBuf> {
        if let Some(p) = find_tool("agy") {
            return Some(p);
        }
        let candidate = home_dir().join(".gemini/bin/agy");
        candidate.is_file().then_some(candidate)
    }

    pub fn is_auth_prompt(text: Option<&str>, allow_json: bool) -> bool {
        let Some(t) = text.filter(|s| !s.trim().is_empty()) else {
            return false;
        };
        if !allow_json && t.trim_start().starts_with('{') {
            return false;
        }
        let low = t.to_ascii_lowercase();
        low.contains("authentication required")
            || low.contains("please visit the url to log in")
            || low.contains("waiting for authentication")
            || low.contains("paste the authorization code")
    }

    pub fn parse_endpoint_from_cmdline(cmd: &str) -> Option<(u16, String)> {
        if cmd.trim().is_empty() {
            return None;
        }
        let hub_port = Self::flag(cmd, &["hub-port", "hub_port", "port"]);
        let csrf = if hub_port.is_none() {
            Self::flag(cmd, &["extension_server_csrf_token", "csrf_token", "csrfToken"])
        } else {
            Self::flag(cmd, &["csrf_token", "csrfToken"])
        }?;
        let port_str = hub_port.or_else(|| Self::flag(cmd, &["extension_server_port"]))?;
        let port: u16 = port_str.parse().ok().filter(|&p| p > 0)?;
        (!csrf.trim().is_empty()).then_some((port, csrf))
    }

    pub fn parse_https_server_from_cmdline(cmd: &str) -> Option<(u16, String)> {
        if cmd.trim().is_empty() {
            return None;
        }
        let csrf = Self::flag(cmd, &["csrf_token", "csrfToken", "extension_server_csrf_token"])?;
        let port_str = Self::flag(cmd, &["https_server_port", "https-server-port"])?;
        let port: u16 = port_str.parse().ok()?;
        (!csrf.trim().is_empty()).then_some((port, csrf))
    }

    fn flag(cmd: &str, names: &[&str]) -> Option<String> {
        for target in names {
            let mut found: Option<String> = None;
            for caps in AGY_FLAG_RE.captures_iter(cmd) {
                if caps["name"].eq_ignore_ascii_case(target) {
                    let end = caps.get(0).map(|m| m.end()).unwrap_or(cmd.len());
                    if end < cmd.len() && !cmd[end..].starts_with(char::is_whitespace) {
                        continue;
                    }
                    if let Some(m) = caps.name("double").or_else(|| caps.name("single")) {
                        found = Some(m.as_str().to_string());
                    } else if let Some(m) = caps.name("bare") {
                        let s = m.as_str();
                        if !s.starts_with("--") {
                            found = Some(s.to_string());
                        }
                    }
                }
            }
            if found.is_some() {
                return found;
            }
        }
        None
    }

    pub fn find_endpoints() -> Vec<AntigravityEndpoint> {
        let mut named: HashSet<(String, u16)> = HashSet::new();
        let mut out = Vec::new();
        let mut dynamic: Vec<(i32, String)> = Vec::new();

        for (pid, cmd) in list_process_cmdlines(&AGY_PROCESS_NAMES) {
            let is_agy = cmd.to_ascii_lowercase().contains("antigravity")
                || cmd.split_whitespace().next().is_some_and(|exe| {
                    Path::new(exe)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case("agy"))
                });
            if !is_agy {
                continue;
            }
            if let Some((port, csrf)) = Self::parse_endpoint_from_cmdline(&cmd) {
                named.insert(("127.0.0.1".to_string(), port));
                out.push(AntigravityEndpoint {
                    port,
                    csrf_token: csrf,
                    scheme: "http".to_string(),
                    host: "127.0.0.1".to_string(),
                });
            }
            if let Some((port, csrf)) = Self::parse_https_server_from_cmdline(&cmd) {
                if port > 0 {
                    named.insert(("127.0.0.1".to_string(), port));
                    out.push(AntigravityEndpoint {
                        port,
                        csrf_token: csrf,
                        scheme: "https".to_string(),
                        host: "127.0.0.1".to_string(),
                    });
                } else if pid > 0 {
                    dynamic.push((pid, csrf));
                }
            }
        }

        for (pid, csrf) in dynamic {
            for (host, port) in Self::listening_ports_macos(pid) {
                if !named.contains(&(host.clone(), port)) {
                    out.push(AntigravityEndpoint {
                        port,
                        csrf_token: csrf.clone(),
                        scheme: "https".to_string(),
                        host,
                    });
                }
            }
        }
        out
    }

    fn listening_ports_macos(pid: i32) -> Vec<(String, u16)> {
        let lsof = find_tool("lsof")
            .or_else(|| {
                let p = PathBuf::from("/usr/sbin/lsof");
                p.is_file().then_some(p)
            });
        let Some(lsof_path) = lsof else {
            return Vec::new();
        };
        let pid_str = pid.to_string();
        let Some(output) = run_tool_blocking(
            &lsof_path.to_string_lossy(),
            &["-nP", "-a", "-p", &pid_str, "-iTCP", "-sTCP:LISTEN", "-Ftn"],
            Duration::from_secs(2),
        ) else {
            return Vec::new();
        };
        Self::parse_lsof_names(&output)
    }

    pub fn parse_lsof_names(output: &str) -> Vec<(String, u16)> {
        let mut out = Vec::new();
        let mut sock_type: Option<&str> = None;
        for raw in output.lines() {
            let line = raw.trim_end_matches('\r');
            if line.starts_with('p') || line.starts_with('f') {
                sock_type = None;
                continue;
            }
            if let Some(rest) = line.strip_prefix('t') {
                sock_type = Some(rest);
                continue;
            }
            let Some(name) = line.strip_prefix('n') else {
                continue;
            };
            if name.contains("->") {
                continue;
            }
            let Some(colon) = name.rfind(':') else {
                continue;
            };
            let host_raw = name[..colon].trim_matches(|c| c == '[' || c == ']');
            let Ok(port) = name[colon + 1..].parse::<u16>() else {
                continue;
            };
            if port == 0 {
                continue;
            }
            let host_opt = if host_raw == "*" {
                Some(if sock_type == Some("IPv6") {
                    "[::1]".to_string()
                } else {
                    "127.0.0.1".to_string()
                })
            } else if host_raw.eq_ignore_ascii_case("localhost") {
                Some("127.0.0.1".to_string())
            } else if let Ok(ip) = host_raw.parse::<IpAddr>() {
                let plain = match ip {
                    IpAddr::V6(v6) => v6
                        .to_ipv4_mapped()
                        .map(IpAddr::V4)
                        .unwrap_or(IpAddr::V6(v6)),
                    v4 => v4,
                };
                if plain.is_loopback() || plain.is_unspecified() {
                    let target = match plain {
                        IpAddr::V4(v4) if v4.is_unspecified() => "127.0.0.1".to_string(),
                        IpAddr::V6(v6) if v6.is_unspecified() => "[::1]".to_string(),
                        IpAddr::V6(v6) => format!("[{}]", v6),
                        IpAddr::V4(v4) => v4.to_string(),
                    };
                    Some(target)
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(h) = host_opt {
                if !out.contains(&(h.clone(), port)) {
                    out.push((h, port));
                }
            }
        }
        out.sort_by_key(|(h, p)| (*p, h.starts_with('[')));
        out.truncate(8);
        out
    }

    pub fn parse_plan(root: &Value) -> Option<String> {
        let u = root
            .get("userStatus")
            .filter(|v| v.is_object())
            .unwrap_or(root);
        let name = u
            .get("planStatus")
            .and_then(|p| p.get("planInfo"))
            .and_then(|pi| pi.get("planName"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                u.get("userTier")
                    .and_then(|t| t.get("name"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
            });
        name.map(str::to_string)
    }

    pub fn parse_limits(root: &Value) -> Vec<QuotaLimit> {
        let mut resp = root
            .get("response")
            .filter(|v| v.is_object())
            .unwrap_or(root);
        if let Some(cmd) = root.get("command") {
            if root.get("status").and_then(|v| v.as_str()) != Some("SUCCESS")
                || cmd.get("name").and_then(|v| v.as_str()) != Some("usage")
            {
                return Vec::new();
            }
            if let Some(data) = cmd.get("data") {
                resp = data;
            } else {
                return Vec::new();
            }
        }
        let Some(groups) = resp.get("groups").and_then(|v| v.as_array()) else {
            return Vec::new();
        };
        let group_count = groups.len();
        let mut list = Vec::new();
        for g in groups {
            let gname = g
                .get("displayName")
                .or_else(|| g.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let low = gname.to_ascii_lowercase();
            let prefix = if low.contains("gemini") {
                "Gemini"
            } else if low.contains("claude") || low.contains("gpt") {
                "Claude/GPT"
            } else {
                gname
            };
            let Some(buckets) = g.get("buckets").and_then(|v| v.as_array()) else {
                continue;
            };
            for b in buckets {
                let bid = b
                    .get("bucketId")
                    .or_else(|| b.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let win = b.get("window").and_then(|v| v.as_str()).unwrap_or("");
                let is_5h = win == "5h" || bid.to_ascii_lowercase().contains("5h");
                let is_weekly = win == "weekly" || bid.to_ascii_lowercase().contains("weekly");
                let (label, window_sec) = if is_5h {
                    (
                        if group_count > 1 {
                            format!("5-hour ({})", prefix)
                        } else {
                            "5-hour session".to_string()
                        },
                        Some(5 * 3600),
                    )
                } else if is_weekly {
                    (
                        if group_count > 1 {
                            format!("Weekly ({})", prefix)
                        } else {
                            "Weekly".to_string()
                        },
                        Some(7 * 86400),
                    )
                } else {
                    (
                        b.get("displayName")
                            .or_else(|| b.get("name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or(bid)
                            .to_string(),
                        None,
                    )
                };
                let frac = b
                    .get("remaining")
                    .and_then(|r| json_num(r, "remainingFraction"))
                    .or_else(|| json_num(b, "remainingFraction"))
                    .or_else(|| json_num(b, "remaining_fraction"));
                let Some(rem) = frac.filter(|&r| (0.0..=1.0).contains(&r)) else {
                    continue;
                };
                let used_pct = ((1.0 - rem) * 100.0 * 10.0).round() / 10.0;
                let resets_at = b
                    .get("resetTime")
                    .or_else(|| b.get("reset_time"))
                    .and_then(|v| v.as_str())
                    .and_then(iso_ms);
                list.push(QuotaLimit::simple(
                    label,
                    used_pct,
                    resets_at,
                    window_sec,
                    severity_for(used_pct),
                ));
            }
        }
        list.sort_by_key(|l| {
            let low = l.label.to_ascii_lowercase();
            let grp = if low.contains("claude") || low.contains("gpt") {
                1
            } else {
                0
            };
            (grp, l.window_sec.unwrap_or(i64::MAX))
        });
        list
    }

    pub fn parse_legacy_limits(root: &Value) -> Vec<QuotaLimit> {
        let Some(models) = root
            .get("userStatus")
            .and_then(|u| u.get("cascadeModelConfigData"))
            .and_then(|c| c.get("clientModelConfigs"))
            .and_then(|v| v.as_array())
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for m in models {
            let Some(label) = m
                .get("label")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            else {
                continue;
            };
            let Some(quota) = m.get("quotaInfo") else {
                continue;
            };
            let Some(rem) = json_num(quota, "remainingFraction").filter(|&r| (0.0..=1.0).contains(&r))
            else {
                continue;
            };
            let pct = ((1.0 - rem) * 100.0 * 10.0).round() / 10.0;
            out.push(QuotaLimit::simple(
                label,
                pct,
                quota
                    .get("resetTime")
                    .and_then(|v| v.as_str())
                    .and_then(iso_ms),
                None,
                severity_for(pct),
            ));
        }
        out
    }

    pub async fn read_endpoints(
        http: &reqwest::Client,
        loopback_https: &reqwest::Client,
        endpoints: &[AntigravityEndpoint],
    ) -> Option<QuotaProvider> {
        for ep in endpoints.iter().take(8) {
            if ep.scheme != "http" && ep.scheme != "https" {
                continue;
            }
            let host_clean = ep.host.trim_matches(|c| c == '[' || c == ']');
            let is_loopback = host_clean.eq_ignore_ascii_case("localhost")
                || host_clean
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback());
            if ep.scheme == "https" && !is_loopback {
                continue;
            }
            let client = if ep.scheme == "https" {
                loopback_https
            } else {
                http
            };
            let base = ep.base_url();
            let post = |method: &'static str| {
                let url = format!("{}/exa.language_server_pb.LanguageServerService/{}", base, method);
                let csrf = ep.csrf_token.clone();
                async move {
                    let res = tokio::time::timeout(
                        Duration::from_secs(3),
                        client
                            .post(&url)
                            .header("X-Codeium-Csrf-Token", &csrf)
                            .header("Connect-Protocol-Version", "1")
                            .header("Content-Type", "application/json")
                            .body("{}")
                            .send(),
                    )
                    .await
                    .ok()?
                    .ok()?;
                    if !res.status().is_success() {
                        return None;
                    }
                    res.json::<Value>().await.ok()
                }
            };
            let summary = post("RetrieveUserQuotaSummary").await;
            let mut limits = summary
                .as_ref()
                .map(Self::parse_limits)
                .unwrap_or_default();
            let status = post("GetUserStatus").await;
            let plan = status.as_ref().and_then(Self::parse_plan);
            if let Some(ref st) = status {
                if limits.is_empty() {
                    limits = Self::parse_legacy_limits(st);
                }
            }
            if !limits.is_empty() {
                return Some(QuotaProvider::local(
                    "antigravity",
                    "Antigravity",
                    plan.unwrap_or_else(|| "Antigravity".to_string()),
                    limits,
                    None,
                    Some(now_unix_ms()),
                    None,
                ));
            }
        }
        None
    }

    pub async fn read_cli_outcome(cli: &Path) -> (AntigravityCliOutcome, Option<QuotaProvider>) {
        let cli_str = cli.to_string_lossy().into_owned();
        let env = [
            ("AGY_CLI_DISABLE_AUTO_UPDATE", Some("true")),
            ("BROWSER", Some("false")),
            ("SSH_CONNECTION", Some("127.0.0.1 1 127.0.0.1 22")),
            ("SSH_CLIENT", Some("127.0.0.1 1 22")),
        ];
        let Ok(ver) = run_tool(&cli_str, &["--version"], Duration::from_secs(3), Some(""), &env).await else {
            return (AntigravityCliOutcome::Unavailable, None);
        };
        if Self::is_auth_prompt(Some(&ver.output), false)
            || Self::is_auth_prompt(Some(&ver.error), true)
        {
            return (AntigravityCliOutcome::AuthRequired, None);
        }
        if ver.exit_code != 0 || !Self::version_at_least(ver.output.trim(), (1, 1, 11)) {
            return (AntigravityCliOutcome::Unavailable, None);
        }

        let Ok(res) = run_tool(
            &cli_str,
            &["-p", "/usage", "--output-format", "json", "--print-timeout", "15s"],
            Duration::from_secs(20),
            Some(""),
            &env,
        )
        .await
        else {
            return (AntigravityCliOutcome::Unavailable, None);
        };
        if Self::is_auth_prompt(Some(&res.output), false)
            || Self::is_auth_prompt(Some(&res.error), true)
        {
            return (AntigravityCliOutcome::AuthRequired, None);
        }
        if res.exit_code != 0 {
            let outcome = if Self::is_auth_prompt(Some(&res.output), true)
                || Self::is_auth_prompt(Some(&res.error), true)
            {
                AntigravityCliOutcome::AuthRequired
            } else {
                AntigravityCliOutcome::Unavailable
            };
            return (outcome, None);
        }
        if res.output.len() > (1 << 20) {
            return (AntigravityCliOutcome::Unavailable, None);
        }
        let Ok(doc) = serde_json::from_str::<Value>(&res.output) else {
            return (AntigravityCliOutcome::Unavailable, None);
        };
        let ok_status = doc.get("status").and_then(|v| v.as_str()) == Some("SUCCESS");
        let ok_cmd = doc
            .get("command")
            .and_then(|c| c.get("name"))
            .and_then(|v| v.as_str())
            == Some("usage");
        if !ok_status || !ok_cmd {
            let outcome = if !ok_status && Self::is_auth_prompt(Some(&res.output), true) {
                AntigravityCliOutcome::AuthRequired
            } else {
                AntigravityCliOutcome::Unavailable
            };
            return (outcome, None);
        }
        let limits = Self::parse_limits(&doc);
        if limits.is_empty() {
            (AntigravityCliOutcome::Unavailable, None)
        } else {
            (
                AntigravityCliOutcome::Ok,
                Some(QuotaProvider::local(
                    "antigravity",
                    "Antigravity",
                    "Antigravity",
                    limits,
                    None,
                    Some(now_unix_ms()),
                    None,
                )),
            )
        }
    }

    fn version_at_least(raw: &str, min: (u32, u32, u32)) -> bool {
        let s = raw.trim().trim_start_matches('v');
        let mut parts = s.split('.');
        let a = parts.next().and_then(|x| x.parse::<u32>().ok()).unwrap_or(0);
        let b = parts.next().and_then(|x| x.parse::<u32>().ok()).unwrap_or(0);
        let c = parts
            .next()
            .and_then(|x| x.split('-').next())
            .and_then(|x| x.parse::<u32>().ok())
            .unwrap_or(0);
        (a, b, c) >= min
    }
}

// ---- Claude Quota state & shared schedule

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeSchedule {
    next_at: i64,
    failures: i32,
    error: Option<String>,
    #[serde(default)]
    refused: Option<String>,
    #[serde(default)]
    refused_at: i64,
}

#[derive(Default)]
struct ClaudeQuotaState {
    provider: Option<QuotaProvider>,
    next_at: i64,
    failures: i32,
    offline: i32,
    refused: Option<String>,
    refused_at: i64,
    awaiting_token: bool,
    creds_read_at: i64,
    unreadable: i32,
    keychain_state: Option<String>,
    creds_path: PathBuf,
    cache_path: PathBuf,
    allow_keychain: bool,
}

impl ClaudeQuotaState {
    fn schedule_path(&self) -> PathBuf {
        let dir = self.cache_path.parent().unwrap_or_else(|| Path::new("."));
        let stem = self
            .cache_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("claude-quota");
        dir.join(format!("{}-schedule.json", stem))
    }

    fn load_cache(&mut self, now_ms: i64) {
        if self.provider.is_some() {
            return;
        }
        self.provider = self.read_cache(now_ms);
    }

    fn read_cache(&self, now_ms: i64) -> Option<QuotaProvider> {
        let text = std::fs::read_to_string(&self.cache_path).ok()?;
        let mut cached: QuotaProvider = serde_json::from_str(&text).ok()?;
        if cached.id != "claude" || cached.limits.is_empty() {
            return None;
        }
        let at = cached.updated_at?;
        if now_ms - at > CLAUDE_CACHE_MAX_AGE_MS {
            return None;
        }
        cached.error = None;
        Some(cached)
    }

    fn save_cache(&self, reading: &QuotaProvider) {
        if let Ok(json) = serde_json::to_string_pretty(reading) {
            let _ = write_private_atomic(&self.cache_path, json.as_bytes());
        }
    }

    fn read_schedule(&self) -> Option<ClaudeSchedule> {
        let text = std::fs::read_to_string(self.schedule_path()).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn save_schedule(&self, sched: &ClaudeSchedule) {
        if let Ok(json) = serde_json::to_string_pretty(sched) {
            let _ = write_private_atomic(&self.schedule_path(), json.as_bytes());
        }
    }

    fn keep(&self, plan: &str, err: impl Into<String>) -> QuotaProvider {
        let msg = err.into();
        if let Some(mut prev) = self.provider.clone().filter(|p| !p.limits.is_empty()) {
            prev.plan = plan.to_string();
            prev.error = Some(msg);
            prev
        } else {
            QuotaProvider::local("claude", "Claude", plan, Vec::new(), None, None, Some(msg))
        }
    }
}

#[derive(Default)]
struct GrokState {
    provider: Option<QuotaProvider>,
    next_at: i64,
    failures: i32,
    offline: i32,
    refused: Option<String>,
    refused_at: i64,
    plan: Option<String>,
    plan_print: Option<String>,
    plan_at: i64,
}

impl GrokState {
    fn keep(&self, plan: &str, err: impl Into<String>) -> QuotaProvider {
        let msg = err.into();
        if let Some(mut prev) = self.provider.clone().filter(|p| !p.limits.is_empty()) {
            prev.plan = plan.to_string();
            prev.error = Some(msg);
            prev
        } else {
            QuotaProvider::local("grok", "Grok", plan, Vec::new(), None, None, Some(msg))
        }
    }
}

pub struct QuotaMonitor {
    config: ConfigStore,
    wake: WakeSignal,
    http: reqwest::Client,
    loopback_https: reqwest::Client,
    local_dir: PathBuf,
    codex_sessions_root: PathBuf,
    grok_auth_path: PathBuf,
    claude: Mutex<ClaudeQuotaState>,
    extra_claude: Mutex<HashMap<String, ClaudeQuotaState>>,
    extra_claude_view: RwLock<Vec<QuotaProvider>>,
    codex: RwLock<Option<QuotaProvider>>,
    codex_live: RwLock<Option<QuotaProvider>>,
    codex_live_error: RwLock<Option<String>>,
    grok: Mutex<GrokState>,
    antigravity: RwLock<Option<QuotaProvider>>,
    agy_next_at: AtomicI64,
    agy_cli_failed_at: AtomicI64,
    agy_needs_signin: Mutex<bool>,
    external: RwLock<Vec<QuotaProvider>>,
    overview: RwLock<Option<QuotaOverview>>,
    shutdown: Arc<Notify>,
}

impl QuotaMonitor {
    pub fn new(config: ConfigStore, wake: WakeSignal, local_dir: PathBuf) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .user_agent(format!("HyperDeck/{}", hyperdeck_core::paths::VERSION))
            .build()
            .expect("quota http client");
        let loopback_https = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .danger_accept_invalid_certs(true)
            .timeout(Duration::from_secs(10))
            .user_agent(format!("HyperDeck/{}", hyperdeck_core::paths::VERSION))
            .build()
            .expect("quota loopback https client");

        let home = home_dir();
        let default_creds = home.join(".claude/.credentials.json");
        let default_cache = local_dir.join("claude-quota.json");

        Arc::new(Self {
            config,
            wake,
            http,
            loopback_https,
            local_dir,
            codex_sessions_root: home.join(".codex/sessions"),
            grok_auth_path: GrokQuota::default_auth_path(),
            claude: Mutex::new(ClaudeQuotaState {
                creds_path: default_creds,
                cache_path: default_cache,
                allow_keychain: cfg!(target_os = "macos"),
                ..Default::default()
            }),
            extra_claude: Mutex::new(HashMap::new()),
            extra_claude_view: RwLock::new(Vec::new()),
            codex: RwLock::new(None),
            codex_live: RwLock::new(None),
            codex_live_error: RwLock::new(None),
            grok: Mutex::new(GrokState::default()),
            antigravity: RwLock::new(None),
            agy_next_at: AtomicI64::new(0),
            agy_cli_failed_at: AtomicI64::new(0),
            agy_needs_signin: Mutex::new(false),
            external: RwLock::new(Vec::new()),
            overview: RwLock::new(None),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    pub fn snapshot(&self) -> Vec<QuotaProvider> {
        self.snapshot_at(now_unix_ms())
    }

    pub fn snapshot_at(&self, now: i64) -> Vec<QuotaProvider> {
        let external = self.external.read().unwrap().clone();
        let claude_loc = self.claude.lock().unwrap().provider.clone();
        let grok_loc = self.grok.lock().unwrap().provider.clone();
        let agy_loc = self.antigravity.read().unwrap().clone();

        let ext_of = |id: &str| external.iter().find(|p| p.id == id).cloned();

        let mut list = Vec::new();
        for id in ["claude", "codex", "antigravity", "grok"] {
            let item = match id {
                "codex" => self.codex_snapshot(now, ext_of("codex")),
                "claude" => CodexBar::select(claude_loc.clone(), ext_of("claude"), now),
                "grok" => Self::grok_select(grok_loc.clone(), ext_of("grok"), now),
                _ => CodexBar::select(agy_loc.clone(), ext_of("antigravity"), now),
            };
            if let Some(p) = item {
                list.push(p);
            }
        }
        list.extend(self.extra_claude_view.read().unwrap().clone());
        for p in external {
            if !matches!(p.id.as_str(), "claude" | "codex" | "antigravity" | "grok") {
                if let Some(sel) = CodexBar::select(None, Some(p), now) {
                    list.push(sel);
                }
            }
        }
        list.into_iter().map(|p| Self::rolled(p, now)).collect()
    }

    pub fn overview(&self) -> Option<QuotaOverview> {
        let ov = self.overview.read().unwrap().clone();
        CodexBar::select_overview(
            ov.as_ref(),
            self.config.get().show_quota_overview(),
            now_unix_ms(),
        )
    }

    fn grok_select(
        local: Option<QuotaProvider>,
        external: Option<QuotaProvider>,
        now: i64,
    ) -> Option<QuotaProvider> {
        let fresh_ext = external.as_ref().is_some_and(|e| {
            e.error.is_none()
                && !e.limits.is_empty()
                && e.updated_at.is_some_and(|u| now - u <= CODEXBAR_FRESH_EXTERNAL_MS)
        });
        if !fresh_ext {
            if let Some(ref l) = local {
                if l.error.is_none() && l.limits.is_empty() && l.extra.is_some() {
                    return Some(l.clone());
                }
            }
        }
        CodexBar::select(local, external, now)
    }

    fn rolled(mut p: QuotaProvider, now: i64) -> QuotaProvider {
        if !p.limits.iter().any(|l| l.resets_at.is_some_and(|r| r <= now)) {
            return p;
        }
        for l in &mut p.limits {
            if l.resets_at.is_some_and(|r| r <= now) {
                l.percent = 0.0;
                l.resets_at = None;
                l.severity = "normal".to_string();
                l.reset_description = None;
                l.delta_percent = None;
                l.expected_percent = None;
                l.pace_on_track = None;
            }
        }
        const REACHED: &str = "Limit reached";
        if p.source != "codex-app-server"
            && !p.limits.iter().any(|l| l.percent >= 100.0)
        {
            if let Some(ref x) = p.extra {
                if let Some(rest) = x.strip_prefix(REACHED) {
                    let tail = rest.trim_start_matches([' ', '·']);
                    p.extra = if tail.is_empty() {
                        None
                    } else {
                        Some(tail.to_string())
                    };
                }
            }
        }
        p
    }

    fn codex_snapshot(&self, now: i64, external: Option<QuotaProvider>) -> Option<QuotaProvider> {
        let local = self.codex.read().unwrap().clone();
        let cfg = self.config.get().codex_bar;
        let live_on = cfg.codex_live_quota && cfg.providers.iter().any(|p| p == "codex");
        if !live_on {
            return CodexBar::select(local, external, now);
        }
        let live = self.codex_live.read().unwrap().clone();
        let fresh = live.as_ref().is_some_and(|l| {
            l.error.is_none()
                && !l.limits.is_empty()
                && l.updated_at.is_some_and(|at| now - at <= CODEX_LIVE_STALE_MS)
        });
        let direct = if fresh {
            let mut l = live.clone().unwrap();
            l.codex = local.as_ref().and_then(|x| x.codex.clone());
            Some(l)
        } else {
            local
        };
        let selected = CodexBar::select(direct, external, now);
        if selected
            .as_ref()
            .is_some_and(|s| matches!(s.source.as_str(), "codex-app-server" | "codexbar"))
        {
            return selected;
        }
        let err = self
            .codex_live_error
            .read()
            .unwrap()
            .clone()
            .or_else(|| (live.is_some() && !fresh).then(|| "Live Codex quota is stale".to_string()));
        match (err, selected) {
            (None, sel) => sel,
            (Some(e), Some(mut sel)) if !sel.limits.is_empty() => {
                sel.error = Some(format!("{}; showing local session snapshot", e));
                Some(sel)
            }
            (Some(e), Some(mut sel)) => {
                sel.error = Some(e);
                Some(sel)
            }
            (Some(e), None) => Some(QuotaProvider::local(
                "codex",
                "Codex",
                "Codex",
                Vec::new(),
                None,
                None,
                Some(e),
            )),
        }
    }

    pub fn spawn(self: Arc<Self>) -> Vec<tokio::task::JoinHandle<()>> {
        let s1 = self.clone();
        let h1 = tokio::spawn(async move { s1.run_usage_loop().await });
        let s2 = self.clone();
        let h2 = tokio::spawn(async move { s2.run_overview_loop().await });
        let s3 = self.clone();
        let h3 = tokio::spawn(async move { s3.run_codex_live_loop().await });
        vec![h1, h2, h3]
    }

    async fn run_usage_loop(&self) {
        {
            let mut cl = self.claude.lock().unwrap();
            cl.load_cache(now_unix_ms());
        }
        let mut wakes = self.wake.count();
        let mut next_codexbar_ms: i64 = 0;

        loop {
            let now_mono = mono_ms();
            if self.wake.count() != wakes {
                wakes = self.wake.count();
                next_codexbar_ms = 0;
                self.agy_next_at.store(0, Ordering::Release);
                let failed_at = self.agy_cli_failed_at.load(Ordering::Acquire);
                if failed_at > 0 && now_mono - failed_at >= AGY_CLI_REFRESH_COOLDOWN_MS {
                    self.agy_cli_failed_at.store(0, Ordering::Release);
                }
            }

            if now_mono >= next_codexbar_ms {
                if let Some(cb_path) = find_tool("codexbar") {
                    match run_tool(
                        &cb_path.to_string_lossy(),
                        &["usage", "--json"],
                        Duration::from_secs(25),
                        None,
                        &[],
                    )
                    .await
                    {
                        Ok(res) => match CodexBar::parse_usage(&res.output, res.exit_code) {
                            Ok(latest) => {
                                let prev = self.external.read().unwrap().clone();
                                *self.external.write().unwrap() =
                                    CodexBar::merge(&prev, latest, now_unix_ms());
                                next_codexbar_ms = mono_ms() + 180_000;
                            }
                            Err(_) => {
                                let mut ext = self.external.write().unwrap();
                                for p in ext.iter_mut() {
                                    if p.limits.is_empty() {
                                        p.error = Some("CodexBar refresh failed".to_string());
                                    }
                                }
                                next_codexbar_ms = mono_ms() + 60_000;
                            }
                        },
                        Err(_) => {
                            next_codexbar_ms = mono_ms() + 60_000;
                        }
                    }
                } else {
                    let mut ext = self.external.write().unwrap();
                    for p in ext.iter_mut() {
                        p.error = Some("CodexBar is not installed".to_string());
                    }
                    next_codexbar_ms = mono_ms() + 180_000;
                }
            }

            self.codex_tick();

            if !self.config.get().show_antigravity_quota() {
                self.reset_antigravity();
            } else if mono_ms() >= self.agy_next_at.load(Ordering::Acquire) {
                let ok = self.refresh_antigravity().await;
                self.agy_next_at
                    .store(mono_ms() + if ok { 60_000 } else { 30_000 }, Ordering::Release);
            }

            self.claude_tick_all().await;
            self.grok_tick().await;

            if self.wake.count() != wakes {
                continue;
            }
            let until_cb = (next_codexbar_ms - mono_ms()).max(0).min(30_000) as u64;
            tokio::select! {
                _ = self.shutdown.notified() => break,
                _ = self.wake.delay(Duration::from_millis(until_cb)) => {}
            }
        }
    }

    async fn run_overview_loop(&self) {
        let mut next = 0i64;
        let mut wakes = self.wake.count();
        loop {
            if !self.config.get().show_quota_overview() {
                *self.overview.write().unwrap() = None;
                next = 0;
            } else if mono_ms() >= next || self.wake.count() != wakes {
                wakes = self.wake.count();
                let mut ok = false;
                if let Some(cb) = find_tool("codexbar") {
                    if let Ok(res) = run_tool(
                        &cb.to_string_lossy(),
                        &["cost", "--days", "30", "--format", "json"],
                        Duration::from_secs(25),
                        None,
                        &[],
                    )
                    .await
                    {
                        if let Ok(Some(ov)) = CodexBar::parse_cost(&res.output, res.exit_code, None)
                        {
                            *self.overview.write().unwrap() = Some(ov);
                            ok = true;
                        }
                    }
                }
                if !ok {
                    let now = now_unix_ms();
                    let mut ov = self.overview.write().unwrap();
                    if ov
                        .as_ref()
                        .is_some_and(|old| now - old.updated_at > CODEXBAR_OVERVIEW_STALE_MS)
                    {
                        *ov = None;
                    }
                }
                next = mono_ms() + if ok { 1_200_000 } else { 300_000 };
            }
            tokio::select! {
                _ = self.shutdown.notified() => break,
                _ = self.wake.delay(Duration::from_secs(5)) => {}
            }
        }
    }

    async fn run_codex_live_loop(&self) {
        let mut next = 0i64;
        let mut failures = 0i32;
        let mut wakes = self.wake.count();
        loop {
            let cfg = self.config.get().codex_bar;
            let enabled = cfg.codex_live_quota && cfg.providers.iter().any(|p| p == "codex");
            if !enabled {
                *self.codex_live.write().unwrap() = None;
                *self.codex_live_error.write().unwrap() = None;
                failures = 0;
                next = 0;
            } else if mono_ms() >= next || self.wake.count() != wakes {
                wakes = self.wake.count();
                let now = now_unix_ms();
                let ext = self
                    .external
                    .read()
                    .unwrap()
                    .iter()
                    .find(|p| p.id == "codex")
                    .cloned();
                let fresh_ext = ext.as_ref().is_some_and(|e| {
                    e.error.is_none()
                        && !e.limits.is_empty()
                        && e.updated_at.is_some_and(|u| now - u <= 600_000)
                });
                if fresh_ext {
                    *self.codex_live_error.write().unwrap() = None;
                    failures = 0;
                    next = mono_ms() + 60_000;
                } else if let Some(path) = CodexQuota::find() {
                    match CodexQuota::read_async(&path).await {
                        Ok(p) => {
                            *self.codex_live.write().unwrap() = Some(p);
                            *self.codex_live_error.write().unwrap() = None;
                            failures = 0;
                            next = mono_ms() + CODEX_LIVE_INTERVAL_MS;
                        }
                        Err(e) => {
                            tracing::debug!("codex live quota: {}", e);
                            *self.codex_live.write().unwrap() = None;
                            *self.codex_live_error.write().unwrap() =
                                Some("Live Codex quota unavailable".to_string());
                            failures += 1;
                            let backoff =
                                (120_000i64 << (failures - 1).clamp(0, 4)).min(1_800_000);
                            next = mono_ms() + backoff;
                        }
                    }
                } else {
                    *self.codex_live.write().unwrap() = None;
                    *self.codex_live_error.write().unwrap() =
                        Some("Codex CLI is not installed".to_string());
                    failures += 1;
                    let backoff = (120_000i64 << (failures - 1).clamp(0, 4)).min(1_800_000);
                    next = mono_ms() + backoff;
                }
            }
            tokio::select! {
                _ = self.shutdown.notified() => break,
                _ = self.wake.delay(Duration::from_secs(5)) => {}
            }
        }
    }

    fn reset_antigravity(&self) {
        *self.antigravity.write().unwrap() = None;
        self.agy_next_at.store(0, Ordering::Release);
        self.agy_cli_failed_at.store(0, Ordering::Release);
        *self.agy_needs_signin.lock().unwrap() = false;
    }

    async fn refresh_antigravity(&self) -> bool {
        let eps = AntigravityQuota::find_endpoints();
        if !eps.is_empty() {
            if let Some(p) =
                AntigravityQuota::read_endpoints(&self.http, &self.loopback_https, &eps).await
            {
                *self.antigravity.write().unwrap() = Some(p);
                self.agy_cli_failed_at.store(0, Ordering::Release);
                *self.agy_needs_signin.lock().unwrap() = false;
                return true;
            }
        }
        let cli = AntigravityQuota::find_cli();
        if let Some(ref cli_path) = cli {
            let failed_at = self.agy_cli_failed_at.load(Ordering::Acquire);
            if failed_at == 0 || mono_ms() - failed_at >= AGY_CLI_RETRY_MS {
                let (outcome, provider) = AntigravityQuota::read_cli_outcome(cli_path).await;
                if outcome == AntigravityCliOutcome::Ok {
                    if let Some(p) = provider {
                        *self.antigravity.write().unwrap() = Some(p);
                        self.agy_cli_failed_at.store(0, Ordering::Release);
                        *self.agy_needs_signin.lock().unwrap() = false;
                        return true;
                    }
                }
                self.agy_cli_failed_at.store(mono_ms(), Ordering::Release);
                *self.agy_needs_signin.lock().unwrap() =
                    outcome == AntigravityCliOutcome::AuthRequired;
            }
        } else {
            self.agy_cli_failed_at.store(0, Ordering::Release);
            *self.agy_needs_signin.lock().unwrap() = false;
        }

        if eps.is_empty() && cli.is_none() {
            let mut agy = self.antigravity.write().unwrap();
            *agy = agy
                .take()
                .filter(|p| !p.limits.is_empty())
                .map(|mut p| {
                    p.error = Some("Antigravity process not running".to_string());
                    p
                });
            return false;
        }
        let err = if *self.agy_needs_signin.lock().unwrap() {
            "Not signed in to Antigravity CLI"
        } else {
            "Could not read local Antigravity quotas"
        };
        let mut agy = self.antigravity.write().unwrap();
        *agy = match agy.take() {
            Some(mut p) if !p.limits.is_empty() => {
                p.error = Some(err.to_string());
                Some(p)
            }
            _ => Some(QuotaProvider::local(
                "antigravity",
                "Antigravity",
                "Antigravity",
                Vec::new(),
                None,
                None,
                Some(err.to_string()),
            )),
        };
        false
    }

    // ---- Claude OAuth usage

    async fn claude_tick_all(&self) {
        let now = now_unix_ms();
        let mut state = self.claude.lock().unwrap().clone_state();
        self.tick_one_claude(&mut state, now).await;
        *self.claude.lock().unwrap() = state;

        let dirs = self.config.get().claude.extra_credential_dirs;
        let mut view = Vec::new();
        let mut keep = HashSet::new();
        for d in dirs {
            let key = ClaudeCredentialDir::key_of(&d.full_path());
            keep.insert(key.clone());
            let mut st = {
                let mut map = self.extra_claude.lock().unwrap();
                map.entry(key.clone())
                    .or_insert_with(|| {
                        let mut s = ClaudeQuotaState {
                            creds_path: PathBuf::from(d.full_path()).join(".credentials.json"),
                            cache_path: self
                                .local_dir
                                .join(format!("claude-quota-{}.json", fingerprint(&key))),
                            allow_keychain: false,
                            ..Default::default()
                        };
                        s.load_cache(now_unix_ms());
                        s
                    })
                    .clone_state()
            };
            self.tick_one_claude(&mut st, now_unix_ms()).await;
            let mut p = st.provider.clone().unwrap_or_else(|| {
                QuotaProvider::local(
                    "claude",
                    "Claude",
                    "",
                    Vec::new(),
                    None,
                    None,
                    Some("No Claude Code sign-in in this folder".to_string()),
                )
            });
            p.id = format!("claude@{}", d.label);
            p.name = format!("Claude · {}", d.label);
            view.push(p);
            self.extra_claude.lock().unwrap().insert(key, st);
        }
        self.extra_claude
            .lock()
            .unwrap()
            .retain(|k, _| keep.contains(k));
        *self.extra_claude_view.write().unwrap() = view;
    }

    async fn tick_one_claude(&self, st: &mut ClaudeQuotaState, now_ms: i64) {
        if st.next_at - now_ms > CLAUDE_MAX_WAIT_MS {
            st.next_at = now_ms + CLAUDE_MAX_WAIT_MS;
        }
        if st.creds_read_at > now_ms {
            st.creds_read_at = 0;
        }
        let due = if st.awaiting_token {
            now_ms - st.creds_read_at >= CLAUDE_TOKEN_RECHECK_MS
        } else {
            now_ms >= st.next_at
        };
        if !due {
            return;
        }
        st.creds_read_at = now_ms;
        let started = Instant::now();

        let mut json = if st.creds_path.is_file() {
            match std::fs::read_to_string(&st.creds_path) {
                Ok(t) => Some(t),
                Err(_) => return,
            }
        } else {
            None
        };

        let mut from_keychain = false;
        let need_kc = json.is_none()
            || Self::sign_in_expiry(json.as_deref())
                .is_none_or(|exp| exp > 0 && exp - now_ms < CLAUDE_TOKEN_MARGIN_MS);
        if st.allow_keychain && need_kc {
            let kc = Self::read_macos_keychain();
            let kc_state = Self::keychain_state(kc.as_deref());
            if st.keychain_state.as_deref() != Some(&kc_state) {
                tracing::info!("claude quota: Claude Code's Keychain item: {}", kc_state);
                st.keychain_state = Some(kc_state);
            }
            let picked = Self::pick_credentials(json.clone(), kc.clone());
            from_keychain = picked.is_some() && picked == kc && kc != json;
            json = picked;
        }

        let Some(json_str) = json.filter(|s| !s.is_empty()) else {
            st.provider = None;
            st.awaiting_token = false;
            st.next_at = now_ms + CLAUDE_HEALTHY_MS;
            return;
        };

        let (plan, token, expires) = match serde_json::from_str::<Value>(&json_str) {
            Ok(doc) => {
                st.unreadable = 0;
                let Some(oauth) = doc.get("claudeAiOauth").and_then(|v| v.as_object()) else {
                    let msg = if from_keychain {
                        "Claude Code's Keychain item has no claude.ai sign-in; run claude to sign in"
                    } else {
                        "Not signed in to Claude Code"
                    };
                    st.provider = Some(st.keep("Claude", msg));
                    st.awaiting_token = true;
                    return;
                };
                let plan = Self::claude_plan_label(
                    oauth.get("subscriptionType").and_then(|v| v.as_str()),
                    oauth.get("rateLimitTier").and_then(|v| v.as_str()),
                );
                let token = oauth
                    .get("accessToken")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let exp = oauth.get("expiresAt").and_then(|v| v.as_i64()).unwrap_or(0);
                (plan, token, exp)
            }
            Err(_) => {
                st.unreadable += 1;
                if st.unreadable < 2 {
                    return;
                }
                let plan = st
                    .provider
                    .as_ref()
                    .map(|p| p.plan.as_str())
                    .unwrap_or("Claude");
                st.provider = Some(st.keep(plan, "The Claude Code sign-in file can't be read"));
                st.awaiting_token = true;
                return;
            }
        };

        let print = if token.is_empty() {
            String::new()
        } else {
            fingerprint(&token)
        };
        let wait_reason = if token.is_empty() {
            Some("No Claude Code sign-in here; Claude Desktop doesn't share its own. Run claude to sign in")
        } else if expires > 0 && expires - now_ms < CLAUDE_TOKEN_MARGIN_MS {
            Some("Token expired; it will refresh when Claude Code runs")
        } else if st.refused.as_deref() == Some(print.as_str())
            && now_ms - st.refused_at >= 0
            && now_ms - st.refused_at < CLAUDE_REFUSED_RETRY_MS
        {
            Some("Anthropic did not accept the sign-in; it will refresh when Claude Code runs")
        } else {
            None
        };
        st.awaiting_token = wait_reason.is_some();
        if let Some(msg) = wait_reason {
            st.provider = Some(st.keep(&plan, msg));
            return;
        }
        if now_ms < st.next_at {
            return;
        }
        if Self::adopt_shared_claude(st, &plan, &print, now_ms) || now_ms < st.next_at {
            return;
        }

        let (kind, retry_after) = self.fetch_claude(st, &plan, &token, now_ms).await;
        let answered_ms = now_ms + started.elapsed().as_millis() as i64;
        let mut next = match kind {
            FetchKind::Ok => {
                st.failures = 0;
                st.offline = 0;
                now_ms + CLAUDE_HEALTHY_MS
            }
            FetchKind::Refused => {
                st.refused = Some(print.clone());
                st.refused_at = now_ms;
                st.awaiting_token = true;
                now_ms + CLAUDE_TOKEN_RECHECK_MS
            }
            FetchKind::Offline if st.offline <= CLAUDE_OFFLINE_RETRIES => {
                now_ms + CLAUDE_OFFLINE_RETRY_MS
            }
            FetchKind::Unrecognized => {
                st.offline = 0;
                st.failures += 1;
                now_ms + CLAUDE_UNRECOGNIZED_MS.max(Self::claude_delay_ms(st.failures, None))
            }
            _ => {
                if kind != FetchKind::Offline {
                    st.offline = 0;
                }
                st.failures += 1;
                let base = if retry_after.is_none() {
                    now_ms
                } else {
                    answered_ms
                };
                let nxt = base + Self::claude_delay_ms(st.failures, retry_after);
                if kind == FetchKind::Limited {
                    if let Some(dt) = DateTime::from_timestamp_millis(nxt) {
                        let local = dt.with_timezone(&Local);
                        st.provider = Some(st.keep(
                            &plan,
                            format!(
                                "Anthropic is limiting quota checks; trying again at {}",
                                local.format("%H:%M")
                            ),
                        ));
                    }
                }
                nxt
            }
        };

        let mut error = st.provider.as_ref().and_then(|p| p.error.clone());
        let (mut refused, mut refused_at) = (st.refused.clone(), st.refused_at);
        if let Some(other) = st.read_schedule() {
            if other.next_at > next && other.next_at - answered_ms <= CLAUDE_MAX_WAIT_MS {
                next = other.next_at;
                error = other.error.or(error);
            }
            if let Some(theirs) = other.refused {
                if (Some(theirs.as_str()) != refused.as_deref() || other.refused_at > refused_at)
                    && answered_ms - other.refused_at >= 0
                    && answered_ms - other.refused_at < CLAUDE_REFUSED_RETRY_MS
                    && !(kind == FetchKind::Ok && theirs == print)
                {
                    refused = Some(theirs);
                    refused_at = other.refused_at;
                }
            }
        }
        st.next_at = next;
        st.save_schedule(&ClaudeSchedule {
            next_at: next,
            failures: st.failures,
            error,
            refused,
            refused_at,
        });
    }

    async fn fetch_claude(
        &self,
        st: &mut ClaudeQuotaState,
        plan: &str,
        token: &str,
        now_ms: i64,
    ) -> (FetchKind, Option<Duration>) {
        let res = match self
            .http
            .get("https://api.anthropic.com/api/oauth/usage")
            .bearer_auth(token)
            .header("anthropic-beta", "oauth-2025-04-20")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("claude quota: {}", e);
                st.offline += 1;
                if st.offline > CLAUDE_OFFLINE_RETRIES
                    || st.provider.as_ref().is_none_or(|p| p.limits.is_empty())
                {
                    st.provider = Some(st.keep(plan, format!("Could not reach Anthropic: {}", e)));
                }
                return (FetchKind::Offline, None);
            }
        };
        st.offline = 0;
        let status = res.status().as_u16();
        let retry_after = parse_retry_after(res.headers().get(reqwest::header::RETRY_AFTER));
        if status == 429 || status == 503 {
            return (
                FetchKind::Limited,
                Some(retry_after.unwrap_or(Duration::from_secs(300))),
            );
        }
        if status == 401 {
            st.provider = Some(st.keep(
                plan,
                "Anthropic did not accept the sign-in; it will refresh when Claude Code runs",
            ));
            return (FetchKind::Refused, None);
        }
        if !res.status().is_success() {
            st.provider = Some(st.keep(plan, format!("Could not fetch quota (HTTP {})", status)));
            return (FetchKind::Failed, None);
        }
        let body = res.text().await.unwrap_or_default();
        let (limits, extra) = match serde_json::from_str::<Value>(&body) {
            Ok(doc) if doc.is_object() => {
                (Self::parse_claude_limits(&doc), Self::claude_extra(&doc))
            }
            _ => (Vec::new(), None),
        };
        if limits.is_empty() {
            st.provider = Some(st.keep(
                plan,
                "Anthropic sent a quota reply this version doesn't recognize",
            ));
            return (FetchKind::Unrecognized, None);
        }
        let p = QuotaProvider::local("claude", "Claude", plan, limits, extra, Some(now_ms), None);
        st.save_cache(&p);
        st.provider = Some(p);
        (FetchKind::Ok, None)
    }

    fn adopt_shared_claude(
        st: &mut ClaudeQuotaState,
        plan: &str,
        print: &str,
        now_ms: i64,
    ) -> bool {
        if let Some(mut cached) = st.read_cache(now_ms) {
            if let Some(at) = cached.updated_at {
                let prev_at = st.provider.as_ref().and_then(|p| p.updated_at).unwrap_or(0);
                if at > prev_at && at <= now_ms {
                    cached.plan = plan.to_string();
                    st.provider = Some(cached);
                }
            }
        }
        if let Some(updated) = st.provider.as_ref().and_then(|p| p.updated_at) {
            if updated <= now_ms && now_ms - updated < CLAUDE_HEALTHY_MS {
                st.next_at = st.next_at.max(updated + CLAUDE_HEALTHY_MS);
            }
        }
        let Some(shared) = st.read_schedule() else {
            return false;
        };
        if let Some(refused) = shared.refused {
            if refused == print
                && now_ms - shared.refused_at >= 0
                && now_ms - shared.refused_at < CLAUDE_REFUSED_RETRY_MS
            {
                st.refused = Some(refused);
                st.refused_at = shared.refused_at;
                st.awaiting_token = true;
                st.provider = Some(st.keep(
                    plan,
                    "Anthropic did not accept the sign-in; it will refresh when Claude Code runs",
                ));
                return true;
            }
        }
        if shared.next_at - now_ms > CLAUDE_MAX_WAIT_MS
            || now_ms - shared.next_at > CLAUDE_MAX_WAIT_MS
        {
            return false;
        }
        st.failures = st.failures.max(shared.failures);
        if shared.next_at <= now_ms {
            return false;
        }
        st.next_at = st.next_at.max(shared.next_at);
        if let Some(err) = shared.error.filter(|s| !s.is_empty()) {
            st.provider = Some(st.keep(plan, err));
        }
        false
    }

    pub fn parse_claude_limits(root: &Value) -> Vec<QuotaLimit> {
        let mut list = Vec::new();
        if let Some(limits) = root.get("limits").and_then(|v| v.as_array()) {
            for l in limits {
                let kind = l.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                let model = l
                    .get("scope")
                    .and_then(|s| s.get("model"))
                    .and_then(|m| m.get("display_name"))
                    .and_then(|v| v.as_str());
                let (label, window) = match kind {
                    "session" => ("5-hour session".to_string(), 5 * 3600),
                    "weekly_all" => ("Weekly".to_string(), 7 * 86400),
                    "weekly_scoped" => (
                        format!("Weekly · {}", model.unwrap_or("model")),
                        7 * 86400,
                    ),
                    other => (
                        if other.is_empty() {
                            "Limit".to_string()
                        } else {
                            other.to_string()
                        },
                        0,
                    ),
                };
                list.push(QuotaLimit::simple(
                    label,
                    json_num(l, "percent").unwrap_or(0.0),
                    l.get("resets_at").and_then(|v| v.as_str()).and_then(iso_ms),
                    (window > 0).then_some(window),
                    l.get("severity")
                        .and_then(|v| v.as_str())
                        .unwrap_or("normal"),
                ));
            }
        }
        if list.is_empty() {
            for (key, label, window) in [
                ("five_hour", "5-hour session", 18000i64),
                ("seven_day", "Weekly", 604800i64),
            ] {
                if let Some(o) = root.get(key).filter(|v| v.is_object()) {
                    list.push(QuotaLimit::simple(
                        label,
                        json_num(o, "utilization").unwrap_or(0.0),
                        o.get("resets_at").and_then(|v| v.as_str()).and_then(iso_ms),
                        Some(window),
                        "normal",
                    ));
                }
            }
        }
        list
    }

    fn claude_extra(root: &Value) -> Option<String> {
        let x = root.get("extra_usage").filter(|v| v.is_object())?;
        if x.get("is_enabled").and_then(|v| v.as_bool()) == Some(true) {
            let pct = json_num(x, "utilization").unwrap_or(0.0);
            Some(format!("Extra usage on · {:.0}%", pct))
        } else {
            None
        }
    }

    pub fn claude_plan_label(sub: Option<&str>, tier: Option<&str>) -> String {
        let s = match sub {
            Some("team") => "Team",
            Some("max") => "Max",
            Some("pro") => "Pro",
            Some("enterprise") => "Enterprise",
            Some(other) => other,
            None => "",
        };
        if let Some(m) = tier.and_then(|t| MAX_TIER_RE.captures(t)) {
            let combined = format!("{} · Max {}", s, &m[1]);
            combined.trim_matches(|c| c == ' ' || c == '·').to_string()
        } else if s.is_empty() {
            "Claude".to_string()
        } else {
            s.to_string()
        }
    }

    fn claude_delay_ms(failures: i32, retry_after: Option<Duration>) -> i64 {
        let backoff_min = (2.0_f64.powi(failures.clamp(1, 10) - 1)).min(15.0);
        let backoff_ms = (backoff_min * 60_000.0) as i64;
        match retry_after {
            Some(wait) => {
                let clamped = (wait.as_secs_f64().clamp(0.0, 3600.0) + 5.0) * 1000.0;
                (clamped as i64).max(backoff_ms)
            }
            None => backoff_ms,
        }
    }

    pub fn sign_in_expiry(json: Option<&str>) -> Option<i64> {
        let doc: Value = serde_json::from_str(json?).ok()?;
        let o = doc.get("claudeAiOauth")?.as_object()?;
        if o.get("accessToken")
            .and_then(|v| v.as_str())
            .is_none_or(|s| s.is_empty())
        {
            return None;
        }
        Some(o.get("expiresAt").and_then(|v| v.as_i64()).unwrap_or(0))
    }

    pub fn pick_credentials(file: Option<String>, keychain: Option<String>) -> Option<String> {
        let file_exp = Self::sign_in_expiry(file.as_deref());
        let kc_exp = Self::sign_in_expiry(keychain.as_deref());
        match (file_exp, kc_exp) {
            (_, None) => {
                let file_empty = file.as_deref().is_none_or(|s| s.is_empty());
                let kc_is_obj = keychain
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .is_some_and(|v| v.is_object());
                if file_empty && kc_is_obj {
                    keychain
                } else {
                    file
                }
            }
            (None, Some(_)) => keychain,
            (Some(0), Some(_)) => file,
            (Some(fe), Some(ke)) => {
                if ke == 0 || ke > fe {
                    keychain
                } else {
                    file
                }
            }
        }
    }

    pub fn keychain_state(json: Option<&str>) -> String {
        let Some(text) = json.filter(|s| !s.is_empty()) else {
            return "no Claude Code-credentials item, or the security tool failed or timed out"
                .to_string();
        };
        let Ok(doc) = serde_json::from_str::<Value>(text) else {
            return "the item is not JSON".to_string();
        };
        let Some(root) = doc.as_object() else {
            return "the item is not a JSON object".to_string();
        };
        let Some(o) = root.get("claudeAiOauth").and_then(|v| v.as_object()) else {
            let keys: Vec<String> = root
                .keys()
                .take(10)
                .map(|k| k.chars().filter(|c| !c.is_control()).take(40).collect())
                .collect();
            return format!(
                "no claudeAiOauth sign-in; top-level keys: {}",
                if keys.is_empty() {
                    "none".to_string()
                } else {
                    keys.join(", ")
                }
            );
        };
        if o.get("accessToken")
            .and_then(|v| v.as_str())
            .is_none_or(|s| s.is_empty())
        {
            "claudeAiOauth without an access token".to_string()
        } else {
            "a claude.ai sign-in".to_string()
        }
    }

    fn read_macos_keychain() -> Option<String> {
        run_tool_blocking(
            "/usr/bin/security",
            &["find-generic-password", "-s", "Claude Code-credentials", "-w"],
            Duration::from_secs(3),
        )
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    }

    // ---- Grok usage tick

    async fn grok_tick(&self) {
        let now_ms = now_unix_ms();
        let started = Instant::now();
        if !self.config.get().show_grok_quota() {
            self.grok.lock().unwrap().provider = None;
            return;
        }
        {
            let mut g = self.grok.lock().unwrap();
            if g.next_at - now_ms > GROK_MAX_WAIT_MS {
                g.next_at = now_ms + GROK_MAX_WAIT_MS;
            }
            if now_ms < g.next_at {
                return;
            }
        }

        let json = if self.grok_auth_path.is_file() {
            match std::fs::read_to_string(&self.grok_auth_path) {
                Ok(t) => t,
                Err(_) => return,
            }
        } else {
            String::new()
        };
        if json.trim().is_empty() {
            let mut g = self.grok.lock().unwrap();
            g.provider = None;
            g.next_at = now_ms + GROK_HEALTHY_MS;
            return;
        }
        let (kind, sign_in) = GrokQuota::read_auth(&json, now_ms);
        let Some(sign_in) = sign_in.filter(|_| kind == GrokAuthKind::Ready) else {
            let mut g = self.grok.lock().unwrap();
            let plan = g
                .provider
                .as_ref()
                .map(|p| p.plan.clone())
                .unwrap_or_else(|| "Grok".to_string());
            let msg = if kind == GrokAuthKind::Expired {
                "Token expired; it will refresh when Grok runs"
            } else {
                "Not signed in to Grok"
            };
            g.provider = Some(g.keep(&plan, msg));
            g.next_at = now_ms + GROK_TOKEN_RECHECK_MS;
            return;
        };

        let print = fingerprint(&sign_in.token);
        {
            let mut g = self.grok.lock().unwrap();
            if g.refused.as_deref() == Some(print.as_str())
                && now_ms - g.refused_at >= 0
                && now_ms - g.refused_at < GROK_REFUSED_RETRY_MS
            {
                g.provider = Some(g.keep(
                    &sign_in.plan_fallback,
                    "Grok did not accept the sign-in; it will refresh when Grok runs",
                ));
                g.next_at = now_ms + GROK_TOKEN_RECHECK_MS;
                return;
            }
        }

        let (res_kind, retry_after) = self.fetch_grok(&sign_in, now_ms).await;
        let answered_ms = now_ms + started.elapsed().as_millis() as i64;
        let mut g = self.grok.lock().unwrap();
        let next = match res_kind {
            FetchKind::Ok => {
                g.failures = 0;
                g.offline = 0;
                now_ms + GROK_HEALTHY_MS
            }
            FetchKind::Refused => {
                g.refused = Some(print);
                g.refused_at = now_ms;
                now_ms + GROK_TOKEN_RECHECK_MS
            }
            FetchKind::Offline if g.offline <= GROK_OFFLINE_RETRIES => {
                now_ms + GROK_OFFLINE_RETRY_MS
            }
            FetchKind::Unrecognized => now_ms + GROK_UNRECOGNIZED_MS,
            FetchKind::Limited => {
                let wait_ms = retry_after
                    .unwrap_or(Duration::from_secs(300))
                    .as_millis()
                    .clamp(0, 3_600_000) as i64;
                let nxt = answered_ms + wait_ms;
                if let Some(dt) = DateTime::from_timestamp_millis(nxt) {
                    let local = dt.with_timezone(&Local);
                    g.provider = Some(g.keep(
                        &sign_in.plan_fallback,
                        format!(
                            "Grok is limiting quota checks; trying again at {}",
                            local.format("%H:%M")
                        ),
                    ));
                }
                nxt
            }
            _ => {
                if res_kind != FetchKind::Offline {
                    g.offline = 0;
                }
                g.failures += 1;
                let mins = (2.0_f64.powi(g.failures.clamp(1, 10) - 1)).min(15.0);
                now_ms + (mins * 60_000.0) as i64
            }
        };
        g.next_at = next;
    }

    async fn fetch_grok(
        &self,
        sign_in: &GrokSignIn,
        now_ms: i64,
    ) -> (FetchKind, Option<Duration>) {
        let res = match self
            .http
            .get(GROK_BILLING_URL)
            .bearer_auth(&sign_in.token)
            .header("x-xai-token-auth", "xai-grok-cli")
            .header("Accept", "application/json")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let mut g = self.grok.lock().unwrap();
                g.offline += 1;
                if g.offline > GROK_OFFLINE_RETRIES
                    || g.provider.as_ref().is_none_or(|p| p.limits.is_empty())
                {
                    g.provider = Some(
                        g.keep(&sign_in.plan_fallback, format!("Could not reach Grok: {}", e)),
                    );
                }
                return (FetchKind::Offline, None);
            }
        };
        self.grok.lock().unwrap().offline = 0;
        let status = res.status().as_u16();
        let retry_after = parse_retry_after(res.headers().get(reqwest::header::RETRY_AFTER));
        if status == 429 || status == 503 {
            return (
                FetchKind::Limited,
                Some(retry_after.unwrap_or(Duration::from_secs(300))),
            );
        }
        if status == 401 {
            let mut g = self.grok.lock().unwrap();
            g.provider = Some(g.keep(
                &sign_in.plan_fallback,
                "Grok did not accept the sign-in; it will refresh when Grok runs",
            ));
            return (FetchKind::Refused, None);
        }
        if !res.status().is_success() {
            let mut g = self.grok.lock().unwrap();
            g.provider = Some(g.keep(
                &sign_in.plan_fallback,
                format!("Could not fetch quota (HTTP {})", status),
            ));
            return (FetchKind::Failed, None);
        }
        let body = res.text().await.unwrap_or_default();
        let Some(credits) = GrokQuota::parse_credits(&body, now_ms) else {
            let mut g = self.grok.lock().unwrap();
            g.provider = Some(g.keep(
                &sign_in.plan_fallback,
                "Grok sent a quota reply this version doesn't recognize",
            ));
            return (FetchKind::Unrecognized, None);
        };
        let plan = self
            .grok_plan(&sign_in.token, now_ms)
            .await
            .or(credits.tier)
            .unwrap_or_else(|| sign_in.plan_fallback.clone());
        let mut limits = Vec::new();
        if let Some(pct) = credits.percent {
            limits.push(QuotaLimit::simple(
                credits.label,
                pct,
                credits.resets_at,
                credits.window_sec,
                "normal",
            ));
        }
        let err = (limits.is_empty() && !credits.has_prepaid)
            .then(|| "Grok did not report a usage percent".to_string());
        self.grok.lock().unwrap().provider = Some(QuotaProvider::local(
            "grok",
            "Grok",
            plan,
            limits,
            credits.extra,
            Some(now_ms),
            err,
        ));
        (FetchKind::Ok, None)
    }

    async fn grok_plan(&self, token: &str, now_ms: i64) -> Option<String> {
        let print = fingerprint(token);
        {
            let g = self.grok.lock().unwrap();
            if g.plan.is_some()
                && g.plan_print.as_deref() == Some(&print)
                && now_ms - g.plan_at >= 0
                && now_ms - g.plan_at < GROK_PLAN_CACHE_MS
            {
                return g.plan.clone();
            }
        }
        if !self.config.get().show_grok_quota() {
            let g = self.grok.lock().unwrap();
            return if g.plan_print.as_deref() == Some(&print) {
                g.plan.clone()
            } else {
                None
            };
        }
        let fetched = tokio::time::timeout(
            Duration::from_secs(2),
            self.http
                .get(GROK_SETTINGS_URL)
                .bearer_auth(token)
                .header("x-xai-token-auth", "xai-grok-cli")
                .header("Accept", "application/json")
                .send(),
        )
        .await
        .ok()
        .and_then(|r| r.ok())
        .filter(|r| r.status().is_success());
        let plan = match fetched {
            Some(r) => r
                .text()
                .await
                .ok()
                .and_then(|b| GrokQuota::parse_settings_plan(&b)),
            None => None,
        };
        let mut g = self.grok.lock().unwrap();
        if let Some(ref p) = plan {
            g.plan = Some(p.clone());
            g.plan_print = Some(print);
            g.plan_at = now_ms;
            Some(p.clone())
        } else if g.plan_print.as_deref() == Some(&print) {
            g.plan.clone()
        } else {
            None
        }
    }

    // ---- Codex local rollout fallback

    fn codex_tick(&self) {
        let next = self.read_codex();
        *self.codex.write().unwrap() = next;
    }

    fn read_codex(&self) -> Option<QuotaProvider> {
        if !self.codex_sessions_root.is_dir() {
            return None;
        }
        let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
        collect_rollout_files(&self.codex_sessions_root, &mut files);
        files.sort_by(|a, b| b.0.cmp(&a.0));
        for (mtime, path) in files.into_iter().take(5) {
            let Some(line) = Self::last_line_with(&path, "\"rate_limits\"") else {
                continue;
            };
            let Ok(doc) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(rl) = doc
                .get("payload")
                .and_then(|p| p.get("rate_limits"))
                .filter(|v| v.is_object())
            else {
                continue;
            };
            let mut limits = Vec::new();
            let mtime_ms = mtime
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or_else(|_| now_unix_ms());
            for key in ["primary", "secondary"] {
                let Some(w) = rl.get(key).filter(|v| v.is_object()) else {
                    continue;
                };
                let mins = json_num(w, "window_minutes").unwrap_or(0.0) as i64;
                let label = match mins {
                    300 => "5-hour".to_string(),
                    10080 => "Weekly".to_string(),
                    m if m >= 1440 => format!("{}-day", m / 1440),
                    m if m > 0 => format!("{}-hour", m / 60),
                    _ => key.to_string(),
                };
                let resets = w
                    .get("resets_at")
                    .and_then(|v| v.as_i64())
                    .map(|ra| ra * 1000)
                    .or_else(|| {
                        json_num(w, "resets_in_seconds")
                            .map(|rs| mtime_ms + (rs * 1000.0) as i64)
                    });
                let pct = json_num(w, "used_percent").unwrap_or(0.0);
                limits.push(QuotaLimit::simple(
                    label,
                    pct,
                    resets,
                    (mins > 0).then_some(mins * 60),
                    severity_for(pct),
                ));
            }
            let mut extra = None;
            if let Some(cr) = rl.get("credits").filter(|v| v.is_object()) {
                if cr.get("unlimited").and_then(|v| v.as_bool()) == Some(true) {
                    extra = Some("Credits: unlimited".to_string());
                } else if cr.get("has_credits").and_then(|v| v.as_bool()) == Some(true) {
                    if let Some(bal) = cr
                        .get("balance")
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse::<f64>().ok())
                    {
                        extra = Some(format!("Credits: {}", format_thousands_0(bal)));
                    }
                } else if cr.get("has_credits").and_then(|v| v.as_bool()) == Some(false) {
                    extra = Some("Credits not enabled".to_string());
                }
            }
            let reached = limits.iter().any(|l| l.percent >= 100.0)
                || rl
                    .get("rate_limit_reached_type")
                    .is_some_and(|v| v.is_string())
                || rl
                    .get("spend_control_reached")
                    .and_then(|v| v.as_bool())
                    == Some(true);
            if reached {
                extra = Some(match extra {
                    Some(x) => format!("Limit reached · {}", x),
                    None => "Limit reached".to_string(),
                });
            }
            let plan = rl
                .get("plan_type")
                .and_then(|v| v.as_str())
                .map(|pt| capitalize_first(pt, "Codex"))
                .unwrap_or_else(|| "Codex".to_string());
            let usage = Self::read_codex_usage(&path, mtime_ms);
            return Some(QuotaProvider {
                id: "codex".to_string(),
                name: "Codex".to_string(),
                plan,
                limits,
                extra,
                updated_at: Some(mtime_ms),
                error: None,
                codex: usage,
                source: "local".to_string(),
            });
        }
        Some(QuotaProvider::local(
            "codex",
            "Codex",
            "Codex",
            Vec::new(),
            None,
            None,
            Some("No quota data in recent sessions".to_string()),
        ))
    }

    fn read_codex_usage(path: &Path, fallback_ms: i64) -> Option<CodexUsage> {
        let mut f = File::open(path).ok()?;
        let len = f.metadata().ok()?.len();
        let take = len.min(1 << 20);
        f.seek(SeekFrom::Start(len - take)).ok()?;
        let mut buf = vec![0u8; take as usize];
        f.read_exact(&mut buf).ok()?;
        let text = String::from_utf8_lossy(&buf);
        let skip = if len > take { 1 } else { 0 };
        let lines: Vec<&str> = text.lines().skip(skip).collect();

        let mut model: Option<String> = None;
        let mut effort: Option<String> = None;
        let mut info: Option<Value> = None;
        let mut updated_at = fallback_ms;

        for line in lines.into_iter().rev() {
            if info.is_some() && model.is_some() {
                break;
            }
            if !line.contains("\"token_count\"") && !line.contains("\"turn_context\"") {
                continue;
            }
            let Ok(root) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(payload) = root.get("payload") else {
                continue;
            };
            if info.is_none()
                && payload.get("type").and_then(|v| v.as_str()) == Some("token_count")
            {
                if let Some(ti) = payload.get("info").filter(|v| v.is_object()) {
                    info = Some(ti.clone());
                    if let Some(ts) = root
                        .get("timestamp")
                        .and_then(|v| v.as_str())
                        .and_then(iso_ms)
                    {
                        updated_at = ts;
                    }
                }
            }
            if model.is_none() && root.get("type").and_then(|v| v.as_str()) == Some("turn_context") {
                model = payload
                    .get("model")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                effort = payload
                    .get("effort")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
            }
        }
        if info.is_none() && model.is_none() {
            return None;
        }
        let tok = info.as_ref();
        let total = tok.and_then(|i| i.get("total_token_usage"));
        let last = tok.and_then(|i| i.get("last_token_usage"));
        Some(CodexUsage {
            model,
            effort,
            total_input: total.and_then(|t| t.get("input_tokens")).and_then(|v| v.as_i64()),
            total_cached: total
                .and_then(|t| t.get("cached_input_tokens"))
                .and_then(|v| v.as_i64()),
            total_output: total
                .and_then(|t| t.get("output_tokens"))
                .and_then(|v| v.as_i64()),
            total_reasoning: total
                .and_then(|t| t.get("reasoning_output_tokens"))
                .and_then(|v| v.as_i64()),
            total_tokens: total.and_then(|t| t.get("total_tokens")).and_then(|v| v.as_i64()),
            last_input: last.and_then(|l| l.get("input_tokens")).and_then(|v| v.as_i64()),
            last_output: last.and_then(|l| l.get("output_tokens")).and_then(|v| v.as_i64()),
            context_window: tok
                .and_then(|i| i.get("model_context_window"))
                .and_then(|v| v.as_i64()),
            updated_at,
        })
    }

    fn last_line_with(path: &Path, needle: &str) -> Option<String> {
        let mut f = File::open(path).ok()?;
        let len = f.metadata().ok()?.len();
        let take = len.min(1 << 20);
        f.seek(SeekFrom::Start(len - take)).ok()?;
        let mut buf = vec![0u8; take as usize];
        f.read_exact(&mut buf).ok()?;
        let text = String::from_utf8_lossy(&buf);
        let skip = if len > take { 1 } else { 0 };
        let lines: Vec<&str> = text.lines().skip(skip).collect();
        for line in lines.into_iter().rev() {
            let clean = line.strip_prefix('\u{FEFF}').unwrap_or(line);
            if !clean.contains(needle) || !clean.contains("\"primary\"") {
                continue;
            }
            if serde_json::from_str::<Value>(clean).is_ok() {
                return Some(clean.to_string());
            }
        }
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FetchKind {
    Ok,
    Limited,
    Refused,
    Offline,
    Unrecognized,
    Failed,
}

impl ClaudeQuotaState {
    fn clone_state(&self) -> Self {
        Self {
            provider: self.provider.clone(),
            next_at: self.next_at,
            failures: self.failures,
            offline: self.offline,
            refused: self.refused.clone(),
            refused_at: self.refused_at,
            awaiting_token: self.awaiting_token,
            creds_read_at: self.creds_read_at,
            unreadable: self.unreadable,
            keychain_state: self.keychain_state.clone(),
            creds_path: self.creds_path.clone(),
            cache_path: self.cache_path.clone(),
            allow_keychain: self.allow_keychain,
        }
    }
}

fn mono_ms() -> i64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_millis() as i64
}

fn fingerprint(token: &str) -> String {
    let d = Sha256::digest(token.as_bytes());
    let mut hex = String::with_capacity(16);
    for b in &d[..8] {
        hex.push_str(&format!("{:02X}", b));
    }
    hex
}

fn severity_for(pct: f64) -> &'static str {
    if pct >= 95.0 {
        "critical"
    } else if pct >= 80.0 {
        "warning"
    } else {
        "normal"
    }
}

fn json_num(v: &Value, key: &str) -> Option<f64> {
    v.get(key)
        .and_then(|x| x.as_f64())
        .filter(|n| n.is_finite())
}

fn iso_ms(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp_millis())
}

fn format_hours_label(h: f64) -> String {
    let s = format_decimal_1(h);
    format!("{}-hour", s)
}

fn format_decimal_1(v: f64) -> String {
    let r = (v * 10.0).round() / 10.0;
    if (r - r.round()).abs() < 1e-9 {
        format!("{:.0}", r)
    } else {
        format!("{:.1}", r)
    }
}

fn format_decimal_2(v: f64) -> String {
    let r = (v * 100.0).round() / 100.0;
    let s = format!("{:.2}", r);
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn format_thousands_0(v: f64) -> String {
    let n = v.round() as i64;
    let neg = n < 0;
    let digits = n.abs().to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if neg {
        out.push('-');
    }
    out.chars().rev().collect()
}

fn format_thousands_2(v: f64) -> String {
    let r = (v * 100.0).round() / 100.0;
    let int_part = r.trunc() as i64;
    let frac = (r - r.trunc()).abs();
    let base = format_thousands_0(int_part as f64);
    if frac < 1e-9 {
        base
    } else {
        let f_str = format!("{:.2}", frac);
        let tail = f_str
            .trim_start_matches('0')
            .trim_end_matches('0')
            .trim_end_matches('.');
        format!("{}{}", base, tail)
    }
}

fn capitalize_first(s: &str, fallback: &str) -> String {
    if s.is_empty() {
        return fallback.to_string();
    }
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
        None => fallback.to_string(),
    }
}

fn parse_retry_after(header: Option<&reqwest::header::HeaderValue>) -> Option<Duration> {
    let s = header?.to_str().ok()?.trim();
    if let Ok(secs) = s.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(s) {
        let left = dt.timestamp_millis() - now_unix_ms();
        return Some(if left > 0 {
            Duration::from_millis(left as u64)
        } else {
            Duration::ZERO
        });
    }
    None
}

fn collect_rollout_files(dir: &Path, out: &mut Vec<(SystemTime, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in entries.flatten() {
        let p = ent.path();
        if p.is_dir() {
            collect_rollout_files(&p, out);
        } else if p.is_file() {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with("rollout-") && name.ends_with(".jsonl") {
                if let Ok(m) = ent.metadata().and_then(|m| m.modified()) {
                    out.push((m, p));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_keychain_and_limits_and_schedule_work() {
        let file = Some(r#"{"claudeAiOauth":{"accessToken":"old","expiresAt":1000}}"#.to_string());
        let kc = Some(r#"{"claudeAiOauth":{"accessToken":"new","expiresAt":9000}}"#.to_string());
        assert_eq!(QuotaMonitor::pick_credentials(file, kc.clone()), kc);
        assert_eq!(
            QuotaMonitor::claude_plan_label(Some("max"), Some("default_claude_max_5x")),
            "Max · Max 5x"
        );
        let usage = json!({
            "five_hour": { "utilization": 42.5, "resets_at": "2026-12-01T18:00:00Z" },
            "seven_day": { "utilization": 85.0, "resets_at": "2026-12-07T00:00:00Z" },
            "extra_usage": { "is_enabled": true, "utilization": 12 }
        });
        let limits = QuotaMonitor::parse_claude_limits(&usage);
        assert_eq!(limits.len(), 2);
        assert_eq!(limits[0].label, "5-hour session");
        assert_eq!(limits[0].percent, 42.5);
    }

    #[test]
    fn codexbar_usage_cost_and_selection_work() {
        let json = r#"[{
            "provider": "cursor",
            "usage": {
                "primary": { "usedPercent": 60, "windowMinutes": 10080, "resetsAt": "2026-12-07T00:00:00Z" },
                "loginMethod": "Pro",
                "updatedAt": "2026-12-01T15:00:00Z"
            },
            "pace": { "primary": { "deltaPercent": 5.5, "expectedUsedPercent": 54.5, "willLastToReset": true } }
        }]"#;
        let parsed = CodexBar::parse_usage(json, 0).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "Cursor");
        assert_eq!(parsed[0].limits[0].label, "Weekly");
        assert_eq!(parsed[0].limits[0].delta_percent, Some(5.5));

        let cost_json = r#"[{
            "provider": "claude",
            "currencyCode": "USD",
            "last30DaysCostUSD": 12.5,
            "last30DaysTokens": 500000,
            "daily": [{"date":"2026-12-01","totalCost":12.5,"totalTokens":500000,"modelBreakdowns":[{"modelName":"claude-opus-4-6","cost":12.5,"totalTokens":500000}]}]
        }]"#;
        let ov = CodexBar::parse_cost(
            cost_json,
            0,
            Some(NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ov.total_cost, 12.5);
        assert_eq!(ov.top_models[0].model_name, "claude-opus-4-6");
    }

    #[test]
    fn grok_auth_credits_and_antigravity_parsers() {
        let now = 1_700_000_000_000i64;
        let auth_json = r#"{
            "https://auth.x.ai::u1": { "key": "tok123", "expires_at": "2099-01-01T00:00:00Z", "auth_mode": "oidc" },
            "https://accounts.x.ai/sign-in": { "key": "xai-bad", "expires_at": "2099-01-01T00:00:00Z" }
        }"#;
        let (kind, si) = GrokQuota::read_auth(auth_json, now);
        assert_eq!(kind, GrokAuthKind::Ready);
        assert_eq!(si.unwrap().plan_fallback, "SuperGrok");

        let credits_json = r#"{
            "config": {
                "creditUsagePercent": 35.0,
                "subscriptionTier": "supergrok_heavy",
                "currentPeriod": { "start": "2023-11-01T00:00:00Z", "end": "2023-12-01T00:00:00Z" },
                "prepaidBalance": { "val": 1250 },
                "productUsage": [{ "product": "GrokBuild", "usagePercent": 35.0 }]
            }
        }"#;
        let reading = GrokQuota::parse_credits(credits_json, now).unwrap();
        assert_eq!(reading.label, "Monthly");
        assert_eq!(reading.tier.as_deref(), Some("SuperGrok Heavy"));
        assert_eq!(
            reading.extra.as_deref(),
            Some("Grok Build 35% · Prepaid $12.50")
        );

        let ep = AntigravityQuota::parse_https_server_from_cmdline(
            "/app/language_server_macos --https_server_port=0 --csrf_token=secret123",
        )
        .unwrap();
        assert_eq!(ep, (0, "secret123".to_string()));
        let ports = AntigravityQuota::parse_lsof_names("p123\nf4\ntIPv4\nn127.0.0.1:54321\n");
        assert_eq!(ports, vec![("127.0.0.1".to_string(), 54321)]);

        let agy_summary = json!({
            "groups": [{
                "displayName": "Gemini Pro",
                "buckets": [{ "window": "5h", "remaining": { "remainingFraction": 0.25 }, "resetTime": "2099-01-01T00:00:00Z" }]
            }]
        });
        let agy_limits = AntigravityQuota::parse_limits(&agy_summary);
        assert_eq!(agy_limits.len(), 1);
        assert_eq!(agy_limits[0].percent, 75.0);
    }

    #[test]
    fn codex_app_server_parse_and_rolled_window() {
        let res = json!({
            "rateLimitsByLimitId": {
                "codex": {
                    "planType": "pro",
                    "primary": { "usedPercent": 22.0, "windowDurationMins": 300, "resetsAt": 1900000000.0 },
                    "credits": { "hasCredits": true, "balance": "1200" }
                }
            }
        });
        let parsed = CodexQuota::parse(&res, 1000).unwrap();
        assert_eq!(parsed.plan, "Pro");
        assert_eq!(parsed.limits[0].label, "5-hour");
        assert_eq!(parsed.extra.as_deref(), Some("Credits: 1,200"));

        let mut p = QuotaProvider::local(
            "claude",
            "Claude",
            "Max",
            vec![QuotaLimit::simple("5-hour session", 100.0, Some(500), Some(18000), "critical")],
            Some("Limit reached · Extra usage on · 10%".to_string()),
            Some(400),
            None,
        );
        p = QuotaMonitor::rolled(p, 1000);
        assert_eq!(p.limits[0].percent, 0.0);
        assert_eq!(p.limits[0].severity, "normal");
        assert_eq!(p.extra.as_deref(), Some("Extra usage on · 10%"));
    }
}
