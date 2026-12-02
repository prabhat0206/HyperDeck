use hyperdeck_core::config::{AgentConfig, ClaudeConfig, ClaudeCredentialDir, ConfigStore, WorkBuddyConfig};
use hyperdeck_core::jsonc::parse_jsonc_value;
use hyperdeck_core::paths::{now_unix_ms, write_private_atomic};
use hyperdeck_core::traits::IdleSecondsProvider;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::approvals::{Approval, ApprovalOption, ApprovalStore, CancelToken};
use crate::claude_transcript::WorkBuddyNames;
use crate::sessions::SessionMonitor;
use crate::tool_process::home_dir;

pub const MAX_QUESTION_DETAIL: usize = 3000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeHookTarget {
    pub label: Option<String>,
    pub path: String,
    pub exists: bool,
    pub installed: bool,
    pub wsl: bool,
    pub running: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CursorHookPathStatus {
    pub path: String,
    pub installed: bool,
    pub complete: bool,
    pub running: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CursorHookStatus {
    pub installed: bool,
    pub paths: Vec<CursorHookPathStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PiHookTarget {
    pub label: String,
    pub path: String,
    pub exists: bool,
    pub installed: bool,
}

pub struct ClaudeHook;

impl ClaudeHook {
    pub const ENDPOINT: &'static str = "/api/hooks/claude/permission";
    pub const CONTINUED_ENDPOINT: &'static str = "/api/hooks/claude/continued";
    pub const STOP_ENDPOINT: &'static str = "/api/hooks/claude/stop";
    pub const CONTINUED_EVENTS: [&'static str; 3] = ["PostToolUse", "Stop", "UserPromptSubmit"];
    pub const REPLY_TITLE: &'static str = "Claude finished: reply";

    pub fn settings_path() -> PathBuf {
        home_dir().join(".claude/settings.json")
    }

    pub fn continued(input: &Value, approvals: &ApprovalStore) -> usize {
        let Some(obj) = input.as_object() else {
            return 0;
        };
        let session = obj
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if session.is_empty() {
            return 0;
        }
        let event = obj
            .get("hook_event_name")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if event == "Stop" {
            return approvals.withdraw("Claude Code", session, None, None, Some(Self::REPLY_TITLE));
        }
        if event != "PostToolUse" {
            return approvals.withdraw("Claude Code", session, None, None, None);
        }
        let tool = obj
            .get("tool_name")
            .and_then(|v| v.as_str())
            .unwrap_or("a tool");
        let ti = obj
            .get("tool_input")
            .filter(|v| v.is_object())
            .unwrap_or(&Value::Null);
        let detail = if tool == "AskUserQuestion" {
            Self::question_detail(ti)
        } else {
            Self::detail(tool, ti)
        };
        approvals.withdraw(
            "Claude Code",
            session,
            Some(&Self::tool_title(tool)),
            Some(&detail),
            None,
        )
    }

    pub async fn handle_stop(
        input: &Value,
        cfg: &ConfigStore,
        approvals: &Arc<ApprovalStore>,
        sessions: Option<&SessionMonitor>,
        idle: &dyn IdleSecondsProvider,
        cancel: CancelToken,
    ) -> Option<Value> {
        let c = cfg.get().claude;
        if !c.reply_on_stop {
            return None;
        }
        if c.only_when_away && idle.idle_seconds() < 60.0 {
            approvals.skipped(
                "Claude Code",
                "the computer is in use (Only when I am away)",
            );
            return None;
        }
        let reply = Self::ask_reply(input, &c, approvals, sessions, cancel).await?;
        Some(json!({ "decision": "block", "reason": reply }))
    }

    async fn ask_reply(
        input: &Value,
        c: &ClaudeConfig,
        approvals: &Arc<ApprovalStore>,
        sessions: Option<&SessionMonitor>,
        cancel: CancelToken,
    ) -> Option<String> {
        let obj = input.as_object()?;
        let session_id = obj.get("session_id").and_then(|v| v.as_str())?;
        if session_id.is_empty() {
            return None;
        }
        let cwd = obj
            .get("cwd")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let claude_sid = format!("claude:{}", session_id);
        let session = sessions.and_then(|s| {
            s.snapshot()
                .into_iter()
                .find(|x| x.id == claude_sid)
        });
        let project = session
            .map(|s| s.name)
            .unwrap_or_else(|| Self::project_name(cwd, None));
        let now = now_unix_ms();
        let last = if c.share_conversation {
            obj.get("last_assistant_message")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        let detail = match last {
            Some(text) => truncate_chars_ellipsis(text, 3000),
            None => "Claude Code finished its turn. Type what it should do next, or let this card go.".to_string(),
        };
        let timeout_ms = (c.timeout_sec.clamp(10, 3600) as i64) * 1000;
        let mut a = Approval::permission(
            ApprovalStore::new_id(),
            "Claude Code".to_string(),
            session_id.to_string(),
            project,
            cap_tail_cwd(cwd, 1000),
            Self::REPLY_TITLE.to_string(),
            detail,
            None,
            now,
            now + timeout_ms,
            false,
        );
        a.kind = "question".to_string();
        a.custom = true;
        a.reply = true;
        let answer = approvals.ask_async(a, cancel).await?;
        (!answer.is_empty()).then_some(answer)
    }

    pub async fn handle(
        input: &Value,
        cfg: &ConfigStore,
        approvals: &Arc<ApprovalStore>,
        sessions: &SessionMonitor,
        idle: &dyn IdleSecondsProvider,
        cancel: CancelToken,
    ) -> Option<Value> {
        Self::handle_permission(
            input,
            cfg,
            approvals,
            sessions,
            idle,
            cancel,
            "Claude Code",
            Some("claude:"),
            true,
            None,
            true,
        )
        .await
    }

    pub async fn handle_workbuddy(
        input: &Value,
        cfg: &ConfigStore,
        approvals: &Arc<ApprovalStore>,
        sessions: &SessionMonitor,
        idle: &dyn IdleSecondsProvider,
        cancel: CancelToken,
    ) -> Option<Value> {
        let settings = cfg.get();
        if !WorkBuddyHook::allowed(&settings) {
            approvals.skipped(
                "WorkBuddy",
                "No enabled AI sessions widget allows WorkBuddy phone approvals",
            );
            return None;
        }
        let ans = Self::handle_permission(
            input,
            cfg,
            approvals,
            sessions,
            idle,
            cancel,
            "WorkBuddy",
            Some("workbuddy:"),
            true,
            Some(&settings.work_buddy),
            false,
        )
        .await;
        if ans.is_some() && WorkBuddyHook::allowed(&cfg.get()) {
            ans
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn handle_permission(
        input: &Value,
        cfg: &ConfigStore,
        approvals: &Arc<ApprovalStore>,
        sessions: &SessionMonitor,
        idle: &dyn IdleSecondsProvider,
        cancel: CancelToken,
        source: &str,
        session_prefix: Option<&str>,
        allow_questions: bool,
        work_buddy: Option<&WorkBuddyConfig>,
        answer_questions: bool,
    ) -> Option<Value> {
        let c = cfg.get().claude;
        let phone_on = work_buddy.map(|w| w.phone_approvals).unwrap_or(c.phone_approvals);
        if !phone_on {
            approvals.skipped(source, "Ask on the phone is off");
            return None;
        }
        let away_only = work_buddy.map(|w| w.only_when_away).unwrap_or(c.only_when_away);
        if away_only && idle.idle_seconds() < 60.0 {
            approvals.skipped(source, "the computer is in use (Only when I am away)");
            return None;
        }

        if answer_questions
            && c.answer_questions
            && input.is_object()
            && input.get("tool_name").and_then(|v| v.as_str()) == Some("AskUserQuestion")
        {
            if let Some(ti) = input.get("tool_input") {
                match Self::answerable_question(ti) {
                    None => {
                        approvals.skipped(
                            source,
                            "the question is not one single-choice question of the known shape, so the phone shows it as text",
                        );
                    }
                    Some((q_text, opts)) => {
                        let answer = Self::ask_question(
                            input,
                            cfg,
                            approvals,
                            sessions,
                            cancel,
                            source,
                            session_prefix,
                            &opts,
                            c.typed_answers,
                        )
                        .await?;
                        let now_c = cfg.get().claude;
                        if !now_c.phone_approvals
                            || !now_c.answer_questions
                            || (!now_c.typed_answers
                                && !opts.iter().any(|o| o.value == answer))
                        {
                            approvals.skipped(
                                source,
                                "a switch for answers on the phone was turned off while the card waited; the answer is dropped",
                            );
                            return None;
                        }
                        return Some(json!({
                            "hookSpecificOutput": {
                                "hookEventName": "PermissionRequest",
                                "decision": {
                                    "behavior": "allow",
                                    "updatedInput": Self::answered_input(ti, &q_text, &answer),
                                }
                            }
                        }));
                    }
                }
            }
        }

        let wb_timeout = work_buddy.map(|w| w.timeout_sec);
        let decision = Self::decide(
            input,
            cfg,
            approvals,
            sessions,
            cancel,
            source,
            session_prefix,
            allow_questions,
            wb_timeout,
        )
        .await?;

        let dec_obj = if decision == "allow" || decision == "always" {
            json!({ "behavior": "allow" })
        } else {
            json!({ "behavior": "deny", "message": "Denied from the HyperDeck panel." })
        };
        Some(json!({
            "hookSpecificOutput": {
                "hookEventName": "PermissionRequest",
                "decision": dec_obj,
            }
        }))
    }

    pub fn is_high_risk(tool: &str) -> bool {
        !matches!(
            tool,
            "Read"
                | "Glob"
                | "Grep"
                | "LS"
                | "WebFetch"
                | "WebSearch"
                | "TodoWrite"
                | "AskUserQuestion"
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn decide(
        input: &Value,
        cfg: &ConfigStore,
        approvals: &Arc<ApprovalStore>,
        sessions: &SessionMonitor,
        cancel: CancelToken,
        source: &str,
        session_prefix: Option<&str>,
        allow_questions: bool,
        timeout_sec: Option<i32>,
    ) -> Option<String> {
        let a = Self::card(
            input,
            cfg,
            sessions,
            source,
            session_prefix,
            allow_questions,
            timeout_sec,
            None,
            false,
        )?;
        let decision = approvals.ask_async(a, cancel).await?;
        matches!(decision.as_str(), "allow" | "always" | "deny").then_some(decision)
    }

    #[allow(clippy::too_many_arguments)]
    async fn ask_question(
        input: &Value,
        cfg: &ConfigStore,
        approvals: &Arc<ApprovalStore>,
        sessions: &SessionMonitor,
        cancel: CancelToken,
        source: &str,
        session_prefix: Option<&str>,
        choices: &[ApprovalOption],
        typed: bool,
    ) -> Option<String> {
        let a = Self::card(
            input,
            cfg,
            sessions,
            source,
            session_prefix,
            true,
            None,
            Some(choices.to_vec()),
            typed,
        )?;
        let answer = approvals.ask_async(a, cancel).await?;
        (!answer.is_empty()).then_some(answer)
    }

    pub fn answerable_question(ti: &Value) -> Option<(String, Vec<ApprovalOption>)> {
        const MAX_OPTIONS: usize = 10;
        const MAX_LABEL: usize = 200;
        const MAX_DESC: usize = 1000;

        let obj = ti.as_object()?;
        if !only_keys(obj, &["questions"]) {
            return None;
        }
        let qs = obj.get("questions")?.as_array()?;
        if qs.len() != 1 {
            return None;
        }
        let q = qs[0].as_object()?;
        if !only_keys(q, &["question", "header", "options", "multiSelect"]) {
            return None;
        }
        let text = q.get("question")?.as_str().filter(|s| !s.is_empty())?;
        if let Some(h) = q.get("header") {
            if !h.is_string() {
                return None;
            }
        }
        if let Some(m) = q.get("multiSelect") {
            if m != &Value::Bool(false) {
                return None;
            }
        }
        let os = q.get("options")?.as_array()?;
        if os.is_empty() || os.len() > MAX_OPTIONS {
            return None;
        }
        let mut options: Vec<ApprovalOption> = Vec::with_capacity(os.len());
        for o in os {
            let oo = o.as_object()?;
            if !only_keys(oo, &["label", "description"]) {
                return None;
            }
            let label = oo
                .get("label")?
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= MAX_LABEL)?;
            if options.iter().any(|x| x.value == label) {
                return None;
            }
            let desc = if let Some(d) = oo.get("description") {
                let ds = d.as_str()?;
                if ds.len() > MAX_DESC {
                    return None;
                }
                (!ds.is_empty()).then(|| ds.to_string())
            } else {
                None
            };
            options.push(ApprovalOption {
                value: label.to_string(),
                label: label.to_string(),
                description: desc,
            });
        }
        if Self::question_detail(ti).chars().count() > MAX_QUESTION_DETAIL {
            return None;
        }
        Some((text.to_string(), options))
    }

    pub fn answered_input(ti: &Value, question: &str, answer: &str) -> Value {
        let mut map = ti.as_object().cloned().unwrap_or_default();
        let mut answers = Map::new();
        answers.insert(question.to_string(), Value::String(answer.to_string()));
        map.insert("answers".to_string(), Value::Object(answers));
        Value::Object(map)
    }

    #[allow(clippy::too_many_arguments)]
    fn card(
        input: &Value,
        cfg: &ConfigStore,
        sessions: &SessionMonitor,
        source: &str,
        session_prefix: Option<&str>,
        allow_questions: bool,
        timeout_sec: Option<i32>,
        choices: Option<Vec<ApprovalOption>>,
        typed: bool,
    ) -> Option<Approval> {
        let obj = input.as_object()?;
        let c = cfg.get().claude;
        let tool = obj
            .get("tool_name")
            .and_then(|v| v.as_str())
            .unwrap_or("a tool");
        let ti = obj
            .get("tool_input")
            .filter(|v| v.is_object())
            .unwrap_or(&Value::Null);
        let cwd = obj
            .get("cwd")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let session_id = obj
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let session = session_prefix.and_then(|pref| {
            let full_id = format!("{}{}", pref, session_id);
            sessions.snapshot().into_iter().find(|s| s.id == full_id)
        });
        let project = session
            .map(|s| s.name)
            .unwrap_or_else(|| Self::project_name(cwd, None));
        let now = now_unix_ms();
        let question = allow_questions && tool == "AskUserQuestion";
        let detail = if question {
            Self::question_detail(ti)
        } else {
            Self::detail(tool, ti)
        };
        let description = ti
            .as_object()
            .and_then(|m| m.get("description"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let timeout_ms = (timeout_sec.unwrap_or(c.timeout_sec).clamp(10, 3600) as i64) * 1000;
        let mut a = Approval::permission(
            ApprovalStore::new_id(),
            source.to_string(),
            session_id.to_string(),
            project,
            cap_tail_cwd(cwd, 1000),
            Self::tool_title(tool),
            detail,
            description,
            now,
            now + timeout_ms,
            !question && Self::is_high_risk(tool),
        );
        if question {
            a.kind = "question".to_string();
            a.custom = choices.is_some() && typed;
            a.options = choices;
        }
        Some(a)
    }

    pub fn project_name(cwd: &str, home_override: Option<&Path>) -> String {
        if let Some(n) = WorkBuddyNames::lookup(Some(cwd), home_override) {
            return n;
        }
        Path::new(cwd.trim_end_matches(['\\', '/']))
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    }

    pub fn tool_title(tool: &str) -> String {
        match tool {
            "Bash" => "Run a command".to_string(),
            "Edit" | "MultiEdit" => "Edit a file".to_string(),
            "Write" => "Write a file".to_string(),
            "NotebookEdit" => "Edit a notebook".to_string(),
            "WebFetch" => "Fetch a web page".to_string(),
            "WebSearch" => "Search the web".to_string(),
            "Read" => "Read a file".to_string(),
            "AskUserQuestion" => "Claude has a question".to_string(),
            t if t.starts_with("mcp__") => {
                format!("Use {}", t[5..].replace("__", " › "))
            }
            t => format!("Use {}", t),
        }
    }

    fn detail(tool: &str, ti: &Value) -> String {
        let Some(obj) = ti.as_object() else {
            return String::new();
        };
        let str_k = |k: &str| obj.get(k).and_then(|v| v.as_str());
        let file = str_k("file_path")
            .or_else(|| str_k("notebook_path"))
            .or_else(|| str_k("path"));
        let mut s: Option<String> = match tool {
            "Bash" => str_k("command").map(str::to_string),
            "Edit" | "MultiEdit" | "Read" | "NotebookEdit" => file.map(str::to_string),
            "Write" => file.map(|f| format!("{}\n\n{}", f, head_lines(str_k("content").unwrap_or(""), 12))),
            "WebFetch" => str_k("url").map(str::to_string),
            "WebSearch" => str_k("query").map(str::to_string),
            _ => None,
        };
        if matches!(tool, "Edit" | "MultiEdit") {
            if let Some(ref mut cur) = s {
                if let Some(added) = Self::new_text(obj).filter(|x| !x.is_empty()) {
                    cur.push_str("\n\n");
                    cur.push_str(&head_lines(&added, 12));
                }
            }
        }
        let final_str = s.unwrap_or_else(|| {
            serde_json::to_string_pretty(ti).unwrap_or_default()
        });
        truncate_chars_ellipsis(&final_str, 3000)
    }

    fn new_text(obj: &Map<String, Value>) -> Option<String> {
        let mut added = Vec::new();
        for k in ["new_string", "newText"] {
            if let Some(s) = obj.get(k).and_then(|v| v.as_str()) {
                added.push(s.to_string());
            }
        }
        if let Some(edits) = obj.get("edits").and_then(|v| v.as_array()) {
            for e in edits {
                if let Some(eo) = e.as_object() {
                    for k in ["newText", "new_string"] {
                        if let Some(s) = eo.get(k).and_then(|v| v.as_str()) {
                            added.push(s.to_string());
                        }
                    }
                }
            }
        }
        (!added.is_empty()).then(|| added.join("\n\n"))
    }

    pub fn question_detail(ti: &Value) -> String {
        let mut out = String::new();
        if let Some(qs) = ti.get("questions").and_then(|v| v.as_array()) {
            for q in qs {
                let Some(qo) = q.as_object() else {
                    continue;
                };
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                if let Some(h) = qo.get("header").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    out.push_str(h);
                    out.push_str(": ");
                }
                out.push_str(qo.get("question").and_then(|v| v.as_str()).unwrap_or(""));
                if qo.get("multiSelect") == Some(&Value::Bool(true)) {
                    out.push_str("  (more than one can be picked)");
                }
                if let Some(os) = qo.get("options").and_then(|v| v.as_array()) {
                    for o in os {
                        let Some(oo) = o.as_object() else {
                            continue;
                        };
                        let Some(label) = oo
                            .get("label")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        else {
                            continue;
                        };
                        out.push_str("\n  • ");
                        out.push_str(label);
                        if let Some(d) = oo
                            .get("description")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            out.push_str(" — ");
                            out.push_str(d);
                        }
                    }
                }
            }
        }
        if out.is_empty() {
            out = "Claude is asking something; answer it in the terminal on your PC.".to_string();
        }
        truncate_chars_ellipsis(&out, MAX_QUESTION_DETAIL)
    }

    // ---- Install / Remove / Status

    fn hook_command(port: u16, endpoint: &str) -> String {
        format!(
            "curl -s --noproxy 127.0.0.1 --max-time 3600 -X POST http://127.0.0.1:{}{} -H \"Content-Type: application/json\" --data-binary \"@-\"",
            port, endpoint
        )
    }

    pub fn is_ours(hook: &Value, endpoint: &str) -> bool {
        let Some(cmd) = hook.get("command").and_then(|v| v.as_str()) else {
            return false;
        };
        const HOST_PREFIX: &str = "127.0.0.1:";
        let mut search_from = 0;
        while let Some(rel) = cmd[search_from..].find(HOST_PREFIX) {
            let pos = search_from + rel;
            let digits_start = pos + HOST_PREFIX.len();
            let mut i = digits_start;
            while i < cmd.len() && cmd.as_bytes()[i].is_ascii_digit() {
                i += 1;
            }
            if i > digits_start && cmd[i..].starts_with(endpoint) {
                let after = i + endpoint.len();
                if after == cmd.len() || !is_path_char(cmd.as_bytes()[after] as char) {
                    return true;
                }
            }
            search_from = digits_start;
        }
        false
    }

    fn configure_event(hooks: &mut Map<String, Value>, ev: &str, endpoint: &str, install: bool, hook: Value) {
        if let Some(node) = hooks.get(ev) {
            if !node.is_array() {
                return;
            }
        }
        let mut groups = hooks
            .get(ev)
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        groups.retain_mut(|g| {
            let Some(go) = g.as_object_mut() else {
                return true;
            };
            let Some(hs) = go.get_mut("hooks").and_then(|v| v.as_array_mut()) else {
                return true;
            };
            hs.retain(|h| !Self::is_ours(h, endpoint));
            !hs.is_empty()
        });
        if install {
            let group = if ev == "PostToolUse" {
                json!({ "matcher": "*", "hooks": [hook] })
            } else {
                json!({ "hooks": [hook] })
            };
            groups.push(group);
        }
        if groups.is_empty() {
            hooks.remove(ev);
        } else {
            hooks.insert(ev.to_string(), Value::Array(groups));
        }
    }

    pub fn all_targets(c: &ClaudeConfig) -> Vec<ClaudeHookTarget> {
        Self::targets(&c.extra_credential_dirs, Some(&Self::settings_path()))
    }

    pub fn targets(
        extra: &[ClaudeCredentialDir],
        default_path: Option<&Path>,
    ) -> Vec<ClaudeHookTarget> {
        let main = default_path
            .map(Path::to_path_buf)
            .unwrap_or_else(Self::settings_path);
        let main_str = main.to_string_lossy().into_owned();
        let mut list = vec![ClaudeHookTarget {
            label: None,
            path: main_str,
            exists: true,
            installed: Self::installed(&main, Self::ENDPOINT),
            wsl: false,
            running: true,
        }];
        let mut seen = HashSet::new();
        if let Some(parent) = main.parent() {
            seen.insert(ClaudeCredentialDir::key_of(&parent.to_string_lossy()));
        }
        for d in extra {
            let full = d.full_path();
            if full.trim().is_empty() {
                continue;
            }
            let key = ClaudeCredentialDir::key_of(&full);
            if !seen.insert(key) {
                continue;
            }
            let dir = PathBuf::from(&full);
            let exists = dir.is_dir();
            let path = dir.join("settings.json");
            let inst = exists && Self::installed(&path, Self::ENDPOINT);
            list.push(ClaudeHookTarget {
                label: Some(d.label.clone()),
                path: path.to_string_lossy().into_owned(),
                exists,
                installed: inst,
                wsl: false,
                running: true,
            });
        }
        list
    }

    pub fn installed(path: &Path, endpoint: &str) -> bool {
        let Ok(text) = std::fs::read_to_string(path) else {
            return false;
        };
        let Ok(Value::Object(root)) = parse_jsonc_value(&text) else {
            return false;
        };
        let Some(Value::Object(hooks)) = root.get("hooks") else {
            return false;
        };
        if !Self::has_hook(hooks, "PermissionRequest", endpoint) {
            return false;
        }
        if endpoint == Self::ENDPOINT {
            for ev in Self::CONTINUED_EVENTS {
                match hooks.get(ev) {
                    Some(v) if !v.is_array() && !v.is_null() => {}
                    _ => {
                        if !Self::has_hook(hooks, ev, Self::CONTINUED_ENDPOINT) {
                            return false;
                        }
                    }
                }
            }
            match hooks.get("Stop") {
                Some(v) if !v.is_array() && !v.is_null() => {}
                _ => {
                    if !Self::has_hook(hooks, "Stop", Self::STOP_ENDPOINT) {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn has_hook(hooks: &Map<String, Value>, ev: &str, endpoint: &str) -> bool {
        let Some(Value::Array(groups)) = hooks.get(ev) else {
            return false;
        };
        groups.iter().any(|g| {
            g.get("hooks")
                .and_then(|v| v.as_array())
                .is_some_and(|hs| hs.iter().any(|h| Self::is_ours(h, endpoint)))
        })
    }

    pub fn configure_all(install: bool, port: u16, c: &ClaudeConfig) -> Option<String> {
        let paths: Vec<PathBuf> = Self::targets(&c.extra_credential_dirs, Some(&Self::settings_path()))
            .into_iter()
            .filter(|t| t.exists)
            .map(|t| PathBuf::from(t.path))
            .collect();
        paths
            .into_iter()
            .filter_map(|p| Self::configure(install, port, c.timeout_sec, &p, Self::ENDPOINT))
            .next()
    }

    pub fn configure(
        install: bool,
        port: u16,
        timeout_sec: i32,
        path: &Path,
        endpoint: &str,
    ) -> Option<String> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => Some(t),
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound =>
            {
                None
            }
            Err(e) => return Some(e.to_string()),
        };

        if !install && text.as_deref().is_none_or(|t| t.trim().is_empty()) {
            return None;
        }

        let mut root = if let Some(ref raw) = text {
            if raw.trim().is_empty() {
                Map::new()
            } else {
                let parsed = match parse_jsonc_value(raw) {
                    Ok(Value::Object(m)) => m,
                    Ok(_) => return Some("settings.json is not a JSON object".to_string()),
                    Err(e) => return Some(e.to_string()),
                };
                if !install && Self::well_formed(&parsed) && !Self::has_ours(&parsed, endpoint) {
                    return None;
                }
                let bak = PathBuf::from(format!("{}.hyperdeck.bak", path.display()));
                if let Err(e) = write_private_atomic(&bak, raw.as_bytes()) {
                    return Some(e.to_string());
                }
                parsed
            }
        } else {
            Map::new()
        };

        let mut hooks = match root.get("hooks") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(m)) => m.clone(),
            Some(_) => return Some("\"hooks\" in settings.json is not a JSON object".to_string()),
        };
        let mut groups = match hooks.get("PermissionRequest") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) => a.clone(),
            Some(_) => {
                return Some("\"hooks.PermissionRequest\" in settings.json is not a list".to_string())
            }
        };

        groups.retain_mut(|g| {
            let Some(go) = g.as_object_mut() else {
                return true;
            };
            let Some(hs) = go.get_mut("hooks").and_then(|v| v.as_array_mut()) else {
                return true;
            };
            hs.retain(|h| !Self::is_ours(h, endpoint));
            !hs.is_empty()
        });
        if install {
            groups.push(json!({
                "matcher": "*",
                "hooks": [{
                    "type": "command",
                    "command": Self::hook_command(port, endpoint),
                    "timeout": timeout_sec.clamp(10, 3600) + 15,
                }]
            }));
        }
        if groups.is_empty() {
            hooks.remove("PermissionRequest");
        } else {
            hooks.insert("PermissionRequest".to_string(), Value::Array(groups));
        }

        if endpoint == Self::ENDPOINT {
            for ev in Self::CONTINUED_EVENTS {
                let cmd = format!(
                    "{} || exit 0",
                    Self::hook_command(port, Self::CONTINUED_ENDPOINT)
                        .replace("--max-time 3600", "--max-time 3")
                );
                Self::configure_event(
                    &mut hooks,
                    ev,
                    Self::CONTINUED_ENDPOINT,
                    install,
                    json!({
                        "type": "command",
                        "command": cmd,
                        "timeout": 10,
                    }),
                );
            }
            let stop_cmd = format!("{} || exit 0", Self::hook_command(port, Self::STOP_ENDPOINT));
            Self::configure_event(
                &mut hooks,
                "Stop",
                Self::STOP_ENDPOINT,
                install,
                json!({
                    "type": "command",
                    "command": stop_cmd,
                    "timeout": timeout_sec.clamp(10, 3600) + 15,
                }),
            );
        }

        if hooks.is_empty() {
            root.remove("hooks");
        } else {
            root.insert("hooks".to_string(), Value::Object(hooks));
        }

        let json_str = match serde_json::to_string_pretty(&Value::Object(root)) {
            Ok(s) => s,
            Err(e) => return Some(e.to_string()),
        };
        if let Err(e) = write_private_atomic(path, json_str.as_bytes()) {
            return Some(e.to_string());
        }
        None
    }

    fn well_formed(root: &Map<String, Value>) -> bool {
        match root.get("hooks") {
            None | Some(Value::Null) => true,
            Some(Value::Object(h)) => matches!(
                h.get("PermissionRequest"),
                None | Some(Value::Null) | Some(Value::Array(_))
            ),
            Some(_) => false,
        }
    }

    fn has_ours(root: &Map<String, Value>, endpoint: &str) -> bool {
        let Some(Value::Object(hooks)) = root.get("hooks") else {
            return false;
        };
        let endpoints: &[&str] = if endpoint == Self::ENDPOINT {
            &[Self::ENDPOINT, Self::CONTINUED_ENDPOINT, Self::STOP_ENDPOINT]
        } else {
            &[endpoint]
        };
        hooks.values().any(|ev| {
            ev.as_array().is_some_and(|groups| {
                groups.iter().any(|g| {
                    g.get("hooks").and_then(|v| v.as_array()).is_some_and(|hs| {
                        hs.iter()
                            .any(|h| endpoints.iter().any(|e| Self::is_ours(h, e)))
                    })
                })
            })
        })
    }
}

pub struct WorkBuddyHook;

static WORKBUDDY_CACHE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);

impl WorkBuddyHook {
    pub const ENDPOINT: &'static str = "/api/hooks/workbuddy/permission";

    pub fn settings_path() -> PathBuf {
        home_dir().join(".workbuddy/settings.json")
    }

    pub fn allowed(cfg: &AgentConfig) -> bool {
        cfg.work_buddy.phone_approvals
            && cfg
                .widgets(true)
                .into_iter()
                .any(|w| w.widget_type == "sessions" && w.opt_bool("workBuddyApprovals") == Some(true))
    }

    pub fn installed() -> bool {
        ClaudeHook::installed(&Self::settings_path(), Self::ENDPOINT)
    }

    pub fn installed_cached() -> bool {
        let mut guard = WORKBUDDY_CACHE.lock().unwrap();
        if let Some((at, val)) = *guard {
            if at.elapsed().as_millis() < 5000 {
                return val;
            }
        }
        let val = Self::installed();
        *guard = Some((Instant::now(), val));
        val
    }

    pub fn forget_cached() {
        *WORKBUDDY_CACHE.lock().unwrap() = None;
    }

    pub fn configure(install: bool, port: u16, timeout_sec: i32) -> Option<String> {
        let err = ClaudeHook::configure(
            install,
            port,
            timeout_sec,
            &Self::settings_path(),
            Self::ENDPOINT,
        );
        Self::forget_cached();
        err
    }
}

pub struct CodexHook;

impl CodexHook {
    pub const ENDPOINT: &'static str = "/api/hooks/codex/permission";

    pub fn hooks_path() -> PathBuf {
        let codex_home = std::env::var("CODEX_HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".codex"));
        codex_home.join("hooks.json")
    }

    pub async fn handle(
        input: &Value,
        cfg: &ConfigStore,
        approvals: &Arc<ApprovalStore>,
        sessions: &SessionMonitor,
        idle: &dyn IdleSecondsProvider,
        cancel: CancelToken,
    ) -> Option<Value> {
        ClaudeHook::handle_permission(
            input,
            cfg,
            approvals,
            sessions,
            idle,
            cancel,
            "Codex",
            None,
            false,
            None,
            false,
        )
        .await
    }

    pub fn installed() -> bool {
        ClaudeHook::installed(&Self::hooks_path(), Self::ENDPOINT)
    }

    pub fn configure(install: bool, port: u16, timeout_sec: i32) -> Option<String> {
        ClaudeHook::configure(install, port, timeout_sec, &Self::hooks_path(), Self::ENDPOINT)
    }
}

pub struct CursorHook;

impl CursorHook {
    pub const ENDPOINT: &'static str = "/api/hooks/cursor/permission";
    pub const EVENTS: [&'static str; 2] = ["beforeShellExecution", "beforeMCPExecution"];

    pub fn hooks_path() -> PathBuf {
        home_dir().join(".cursor/hooks.json")
    }

    pub async fn handle(
        input: &Value,
        cfg: &ConfigStore,
        approvals: &Arc<ApprovalStore>,
        sessions: &SessionMonitor,
        cancel: CancelToken,
    ) -> Option<Value> {
        if !cfg.get().cursor.phone_approvals {
            return None;
        }
        let request = Self::to_permission_request(input)?;
        let decision = ClaudeHook::decide(
            &request,
            cfg,
            approvals,
            sessions,
            cancel,
            "Cursor",
            Some("cursor:"),
            false,
            None,
        )
        .await;
        Self::output(decision.as_deref())
    }

    pub fn output(decision: Option<&str>) -> Option<Value> {
        match decision? {
            "allow" | "always" => Some(json!({ "permission": "allow" })),
            "deny" => Some(json!({
                "permission": "deny",
                "user_message": "Denied from the HyperDeck panel.",
                "agent_message": "The user denied this from the HyperDeck panel on their phone.",
            })),
            _ => None,
        }
    }

    pub fn to_permission_request(input: &Value) -> Option<Value> {
        let obj = input.as_object()?;
        let cwd = obj
            .get("cwd")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                obj.get("workspace_roots")
                    .and_then(|v| v.as_array())
                    .and_then(|a| a.first())
                    .and_then(|v| v.as_str())
            })
            .unwrap_or("");
        let conv = obj
            .get("conversation_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let mut req = Map::new();
        req.insert("cwd".to_string(), Value::String(cwd.to_string()));
        req.insert("session_id".to_string(), Value::String(conv.to_string()));

        match obj.get("hook_event_name").and_then(|v| v.as_str()) {
            Some("beforeShellExecution") => {
                let cmd = obj.get("command").and_then(|v| v.as_str()).filter(|s| !s.is_empty())?;
                req.insert("tool_name".to_string(), Value::String("Bash".to_string()));
                req.insert("tool_input".to_string(), json!({ "command": cmd }));
            }
            Some("beforeMCPExecution") => {
                let server = obj
                    .get("mcp_server_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("mcp");
                let tool = obj
                    .get("tool_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool");
                req.insert(
                    "tool_name".to_string(),
                    Value::String(format!("mcp__{}__{}", server, tool)),
                );
                req.insert("tool_input".to_string(), Self::tool_input(obj));
            }
            _ => return None,
        }
        Some(Value::Object(req))
    }

    fn tool_input(obj: &Map<String, Value>) -> Value {
        let Some(ti) = obj.get("tool_input") else {
            return json!({});
        };
        if ti.is_object() {
            return ti.clone();
        }
        if let Some(s) = ti.as_str() {
            if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(s) {
                return Value::Object(m);
            }
            return json!({ "input": s });
        }
        json!({})
    }

    pub fn status(_watch_wsl: bool) -> CursorHookStatus {
        let path = Self::hooks_path();
        let n = Self::count(&path);
        CursorHookStatus {
            installed: n > 0,
            paths: vec![CursorHookPathStatus {
                path: path.to_string_lossy().into_owned(),
                installed: n > 0,
                complete: n == Self::EVENTS.len(),
                running: true,
            }],
        }
    }

    pub fn installed(path: &Path) -> bool {
        Self::count(path) == Self::EVENTS.len()
    }

    fn count(path: &Path) -> usize {
        let Ok(text) = std::fs::read_to_string(path) else {
            return 0;
        };
        let Ok(Value::Object(root)) = parse_jsonc_value(&text) else {
            return 0;
        };
        let Some(Value::Object(hooks)) = root.get("hooks") else {
            return 0;
        };
        Self::EVENTS
            .iter()
            .filter(|&&ev| {
                hooks
                    .get(ev)
                    .and_then(|v| v.as_array())
                    .is_some_and(|list| list.iter().any(Self::is_ours))
            })
            .count()
    }

    pub fn is_ours(hook: &Value) -> bool {
        ClaudeHook::is_ours(hook, Self::ENDPOINT)
    }

    fn hook_command(port: u16) -> String {
        format!(
            "curl -s --noproxy 127.0.0.1 --max-time 3600 -X POST http://127.0.0.1:{}{} -H \"Content-Type: application/json\" --data-binary \"@-\" || true",
            port,
            Self::ENDPOINT
        )
    }

    pub fn configure_all(install: bool, port: u16, timeout_sec: i32, _watch_wsl: bool) -> Option<String> {
        Self::configure(install, port, timeout_sec, &Self::hooks_path())
    }

    pub fn configure(install: bool, port: u16, timeout_sec: i32, path: &Path) -> Option<String> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Some(e.to_string()),
        };
        if !install && text.as_deref().is_some_and(|t| t.trim().is_empty()) {
            return None;
        }
        if !install && text.is_none() {
            return None;
        }
        let mut root = if let Some(ref raw) = text {
            if raw.trim().is_empty() {
                Map::new()
            } else {
                let parsed = match parse_jsonc_value(raw) {
                    Ok(Value::Object(m)) => m,
                    Ok(_) => return Some("hooks.json is not a JSON object".to_string()),
                    Err(e) => return Some(e.to_string()),
                };
                let well_formed = match parsed.get("hooks") {
                    None | Some(Value::Null) => true,
                    Some(Value::Object(wf)) => Self::EVENTS
                        .iter()
                        .all(|ev| matches!(wf.get(*ev), None | Some(Value::Null) | Some(Value::Array(_)))),
                    Some(_) => false,
                };
                let has_ours = parsed.get("hooks").and_then(|v| v.as_object()).is_some_and(|hs| {
                    hs.values().any(|v| {
                        v.as_array()
                            .is_some_and(|l| l.iter().any(Self::is_ours))
                    })
                });
                if !install && well_formed && !has_ours {
                    return None;
                }
                let bak = PathBuf::from(format!("{}.hyperdeck.bak", path.display()));
                if let Err(e) = write_private_atomic(&bak, raw.as_bytes()) {
                    return Some(e.to_string());
                }
                parsed
            }
        } else {
            Map::new()
        };

        let mut hooks = match root.get("hooks") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(m)) => m.clone(),
            Some(_) => return Some("\"hooks\" in hooks.json is not a JSON object".to_string()),
        };

        for ev in Self::EVENTS {
            let mut list = match hooks.get(ev) {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(a)) => a.clone(),
                Some(_) => return Some(format!("\"hooks.{}\" in hooks.json is not a list", ev)),
            };
            list.retain(|h| !Self::is_ours(h));
            if install {
                list.push(json!({
                    "command": Self::hook_command(port),
                    "timeout": timeout_sec.clamp(10, 3600) + 15,
                }));
            }
            if list.is_empty() {
                hooks.remove(ev);
            } else {
                hooks.insert(ev.to_string(), Value::Array(list));
            }
        }

        if hooks.is_empty() {
            root.remove("hooks");
        } else {
            root.insert("hooks".to_string(), Value::Object(hooks));
            if !root.contains_key("version") || root.get("version").is_some_and(|v| v.is_null()) {
                root.insert("version".to_string(), json!(1));
            }
        }

        let json_str = match serde_json::to_string_pretty(&Value::Object(root)) {
            Ok(s) => s,
            Err(e) => return Some(e.to_string()),
        };
        if let Err(e) = write_private_atomic(path, json_str.as_bytes()) {
            return Some(e.to_string());
        }
        None
    }
}

pub struct PiHook;

impl PiHook {
    pub const ENDPOINT: &'static str = "/api/hooks/pi/permission";
    pub const FILE_NAME: &'static str = "hyperdeck-approvals.ts";
    pub const LEGACY_DESKBOX_FILE_NAME: &'static str = "deskbox-approvals.ts";
    pub const LEGACY_FILE_NAME: &'static str = "phonebox-approvals.ts";
    pub const MARKER: &'static str = "// hyperdeck:pi-approvals";
    pub const LEGACY_DESKBOX_MARKER: &'static str = "// deskbox:pi-approvals";
    pub const LEGACY_MARKER: &'static str = "// phonebox:pi-approvals";
    pub const PI_SOURCE: &'static str = "Pi";
    pub const GENTLE_SHELL_SOURCE: &'static str = "Gentle Shell";

    pub fn targets(pi_agent_dir: Option<&Path>, gentle_shell_dir: Option<&Path>) -> Vec<PiHookTarget> {
        let env_pi = std::env::var("PI_CODING_AGENT_DIR").ok();
        let pi = pi_agent_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| SessionMonitor::pi_agent_dir(env_pi.as_deref()));
        let shell = gentle_shell_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home_dir().join(".gentle-shell/agent"));

        let pi_clean = pi.to_string_lossy().trim_end_matches('/').to_string();
        let shell_clean = shell.to_string_lossy().trim_end_matches('/').to_string();

        let make_target = |label: &str, dir: &Path| -> PiHookTarget {
            let ext_dir = dir.join("extensions");
            let p = ext_dir.join(Self::FILE_NAME);
            let legacy_deskbox_p = ext_dir.join(Self::LEGACY_DESKBOX_FILE_NAME);
            let legacy_p = ext_dir.join(Self::LEGACY_FILE_NAME);
            let exists = dir.is_dir();
            let inst = exists
                && (Self::installed(&p)
                    || Self::installed(&legacy_deskbox_p)
                    || Self::installed(&legacy_p));
            PiHookTarget {
                label: label.to_string(),
                path: p.to_string_lossy().into_owned(),
                exists,
                installed: inst,
            }
        };

        if pi_clean.eq_ignore_ascii_case(&shell_clean) {
            vec![make_target(Self::GENTLE_SHELL_SOURCE, &shell)]
        } else {
            vec![
                make_target(Self::PI_SOURCE, &pi),
                make_target(Self::GENTLE_SHELL_SOURCE, &shell),
            ]
        }
    }

    pub fn installed(path: &Path) -> bool {
        let Ok(text) = std::fs::read_to_string(path) else {
            return false;
        };
        (text.contains(Self::MARKER)
            || text.contains(Self::LEGACY_DESKBOX_MARKER)
            || text.contains(Self::LEGACY_MARKER))
            && text.contains(Self::ENDPOINT)
    }

    pub fn configure_all(
        install: bool,
        port: u16,
        timeout_sec: i32,
        pi_agent_dir: Option<&Path>,
        gentle_shell_dir: Option<&Path>,
    ) -> Option<String> {
        let targets = Self::targets(pi_agent_dir, gentle_shell_dir);
        if install && targets.iter().all(|t| !t.exists) {
            let looked: Vec<String> = targets
                .iter()
                .filter_map(|t| {
                    Path::new(&t.path)
                        .parent()
                        .and_then(|p| p.parent())
                        .map(|p| p.to_string_lossy().into_owned())
                })
                .collect();
            return Some(format!(
                "No agent folder to install into: looked in {}",
                looked.join(" and ")
            ));
        }
        let mut first_err: Option<String> = None;
        for t in targets.into_iter().filter(|t| t.exists) {
            if let Some(e) = Self::configure(install, port, timeout_sec, Path::new(&t.path), &t.label) {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        first_err
    }

    pub fn configure(
        install: bool,
        port: u16,
        timeout_sec: i32,
        path: &Path,
        source: &str,
    ) -> Option<String> {
        let legacy_paths: Vec<PathBuf> = [Self::LEGACY_DESKBOX_FILE_NAME, Self::LEGACY_FILE_NAME]
            .into_iter()
            .filter_map(|name| path.parent().map(|d| d.join(name)))
            .collect();
        if !install {
            if Self::installed(path) {
                if let Err(e) = std::fs::remove_file(path) {
                    return Some(e.to_string());
                }
            }
            for lp in &legacy_paths {
                if lp != path && Self::installed(lp) {
                    if let Err(e) = std::fs::remove_file(lp) {
                        return Some(e.to_string());
                    }
                }
            }
            return None;
        }
        if path.exists() && !Self::installed(path) {
            return Some(format!(
                "{} is not HyperDeck's extension; move it away to install the hook",
                path.display()
            ));
        }
        let Some(parent) = path.parent() else {
            return Some("invalid extension path".to_string());
        };
        if let Err(e) = std::fs::create_dir_all(parent) {
            return Some(e.to_string());
        }
        let tmp = parent.join(format!(".{}.tmp", Self::FILE_NAME));
        let text = Self::extension_text(port, timeout_sec, source);
        if let Err(e) = write_private_atomic(&tmp, text.as_bytes()) {
            let _ = std::fs::remove_file(&tmp);
            return Some(e.to_string());
        }
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Some(e.to_string());
        }
        for lp in &legacy_paths {
            if lp != path && Self::installed(lp) {
                let _ = std::fs::remove_file(lp);
            }
        }
        None
    }

    pub fn extension_text(port: u16, timeout_sec: i32, source: &str) -> String {
        let timeout_s = timeout_sec.clamp(10, 3600) + 5;
        format!(
            r#"{marker}
// HyperDeck: ask on the phone before {source} runs a tool that changes something on this computer.
// Installed from HyperDeck's settings page; "Remove hook" there deletes this file.
//
// Fail-open: HyperDeck closed, no phone, or no answer in time, and the tool call goes ahead as usual.
const HYPERDECK_ENDPOINT = "http://127.0.0.1:{port}{endpoint}";
const HYPERDECK_SOURCE = "{source}";
const HYPERDECK_TIMEOUT_MS = {timeout_s} * 1000;
// Pi's own tool names, mapped to the names the phone card shows. Reading is left alone.
const HYPERDECK_TOOLS: Record<string, string> = {{ bash: "Bash", write: "Write", edit: "Edit" }};
// only the names above are dangerous: a name that merely exists on every object (toString, constructor) is not
// node:http rather than fetch: fetch goes through HTTP_PROXY when the runtime honours it, and a proxy must never see
// the command, the path or the file content this request carries. A loopback connection is made directly.
import http from "node:http";

function askHyperDeck(body: string, signal: AbortSignal): Promise<any> {{
  return new Promise((resolve, reject) => {{
    // host, port and path spelled out with a private Agent: no proxy is consulted, whatever the environment says
    const target = new URL(HYPERDECK_ENDPOINT);
    const req = http.request({{
      host: target.hostname,
      port: target.port,
      path: target.pathname,
      method: "POST",
      headers: {{ "content-type": "application/json", "content-length": Buffer.byteLength(body) }},
      agent: new http.Agent(),
      signal,
    }}, (res) => {{
      let raw = "";
      res.setEncoding("utf8");
      res.on("data", (chunk) => {{ raw += chunk; }});
      res.on("end", () => {{ try {{ resolve(JSON.parse(raw)); }} catch (e) {{ reject(e); }} }});
      // an answer cut off mid-body is not an answer: settle now, so the tool call goes ahead instead of waiting
      res.on("close", () => {{ if (!res.complete) reject(new Error("the answer was cut off")); }});
      res.on("error", reject);
    }});
    req.on("error", reject);
    req.end(body);
  }});
}}

export default function (pi: any) {{
  // Pi passes the call's context too: Esc in Pi aborts it, and the phone's card goes with the call
  pi.on("tool_call", async (event: any, ctx: any) => {{
    const tool = Object.hasOwn(HYPERDECK_TOOLS, event.toolName) ? HYPERDECK_TOOLS[event.toolName] : undefined;
    if (!tool) return;
    let answer: any;
    try {{
      const aborted = AbortSignal.any([AbortSignal.timeout(HYPERDECK_TIMEOUT_MS), ctx?.signal].filter(Boolean));
      const body = await askHyperDeck(JSON.stringify({{
        hook_event_name: "PermissionRequest",
        source: HYPERDECK_SOURCE,
        session_id: "",
        cwd: process.cwd(),
        tool_name: tool,
        tool_input: event.input,
      }}), aborted);
      // HyperDeck answers Pi in Pi's own shape: only a Deny comes back as {{ block: true }}
      answer = body?.block === true ? body : undefined;
    }} catch {{
      return; // no answer of any kind: the call goes on
    }}
    if (answer) return {{ block: true, reason: answer.reason ?? "Denied from the HyperDeck panel." }};
  }});
}}
"#,
            marker = Self::MARKER,
            source = source,
            port = port,
            endpoint = Self::ENDPOINT,
            timeout_s = timeout_s
        )
    }

    pub async fn handle(
        input: &Value,
        cfg: &ConfigStore,
        approvals: &Arc<ApprovalStore>,
        sessions: &SessionMonitor,
        cancel: CancelToken,
    ) -> Option<Value> {
        let obj = input.as_object()?;
        let source = if obj.get("source").and_then(|v| v.as_str()) == Some(Self::GENTLE_SHELL_SOURCE)
        {
            Self::GENTLE_SHELL_SOURCE
        } else {
            Self::PI_SOURCE
        };
        let c = cfg.get();
        let on = if source == Self::GENTLE_SHELL_SOURCE {
            c.gentle_shell.phone_approvals
        } else {
            c.pi.phone_approvals
        };
        if !on {
            approvals.skipped(source, "Ask on the phone is off");
            return None;
        }
        let decision = ClaudeHook::decide(
            input,
            cfg,
            approvals,
            sessions,
            cancel,
            source,
            None,
            false,
            Some(c.claude.timeout_sec),
        )
        .await;
        if decision.as_deref() == Some("deny") {
            Some(json!({ "block": true, "reason": "Denied from the HyperDeck panel." }))
        } else {
            None
        }
    }
}

fn only_keys(obj: &Map<String, Value>, allowed: &[&str]) -> bool {
    obj.keys().all(|k| allowed.contains(&k.as_str()))
}

fn is_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '~' | '%')
}

fn head_lines(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.split('\n').collect();
    let taken = all.iter().take(lines).copied().collect::<Vec<&str>>().join("\n");
    if all.len() > lines {
        format!("{}\n… ({} more lines)", taken, all.len() - lines)
    } else {
        taken
    }
}

fn truncate_chars_ellipsis(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((idx, _)) => format!("{}…", &s[..idx]),
        None => s.to_string(),
    }
}

fn cap_tail_cwd(s: &str, max: usize) -> String {
    let count = s.chars().count();
    if count <= max {
        return s.to_string();
    }
    let skip = count - (max - 1);
    let idx = s.char_indices().nth(skip).map(|(i, _)| i).unwrap_or(0);
    format!("…{}", &s[idx..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperdeck_core::push::PushStore;

    struct FixedIdle(f64);
    impl IdleSecondsProvider for FixedIdle {
        fn idle_seconds(&self) -> f64 {
            self.0
        }
    }

    #[test]
    fn claude_cursor_pi_install_remove_preserve_foreign_hooks() {
        let dir = std::env::temp_dir().join(format!("pb_hooks_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Claude settings.json with existing custom hook + trailing comma
        let claude_path = dir.join("claude_settings.json");
        std::fs::write(
            &claude_path,
            r#"{
                "env": { "FOO": "bar" },
                "hooks": {
                    "PermissionRequest": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "echo user-hook" }] }],
                }
            }"#,
        )
        .unwrap();
        assert!(!ClaudeHook::installed(&claude_path, ClaudeHook::ENDPOINT));
        assert_eq!(
            ClaudeHook::configure(true, 8765, 90, &claude_path, ClaudeHook::ENDPOINT),
            None
        );
        assert!(ClaudeHook::installed(&claude_path, ClaudeHook::ENDPOINT));
        let txt = std::fs::read_to_string(&claude_path).unwrap();
        assert!(txt.contains("echo user-hook"));
        assert!(txt.contains("/api/hooks/claude/continued"));
        assert!(txt.contains("/api/hooks/claude/stop"));

        assert_eq!(
            ClaudeHook::configure(false, 8765, 90, &claude_path, ClaudeHook::ENDPOINT),
            None
        );
        assert!(!ClaudeHook::installed(&claude_path, ClaudeHook::ENDPOINT));
        let after_rm = std::fs::read_to_string(&claude_path).unwrap();
        assert!(after_rm.contains("echo user-hook"));
        assert!(!after_rm.contains("127.0.0.1:8765/api/hooks/claude"));

        // 2. Cursor hooks.json install adds version:1 and removes cleanly
        let cursor_path = dir.join("cursor_hooks.json");
        assert_eq!(CursorHook::configure(true, 8765, 90, &cursor_path), None);
        assert!(CursorHook::installed(&cursor_path));
        let c_txt = std::fs::read_to_string(&cursor_path).unwrap();
        assert!(c_txt.contains("\"version\": 1"));
        assert_eq!(CursorHook::configure(false, 8765, 90, &cursor_path), None);
        assert!(!CursorHook::installed(&cursor_path));

        // 3. Pi / Gentle Shell extension targets & foreign file guard
        let pi_dir = dir.join("pi_agent");
        let gs_dir = dir.join("gs_agent");
        std::fs::create_dir_all(&pi_dir).unwrap();
        std::fs::create_dir_all(&gs_dir).unwrap();
        assert_eq!(
            PiHook::configure_all(true, 8765, 90, Some(&pi_dir), Some(&gs_dir)),
            None
        );
        let pi_ext = pi_dir.join("extensions").join(PiHook::FILE_NAME);
        let gs_ext = gs_dir.join("extensions").join(PiHook::FILE_NAME);
        assert!(PiHook::installed(&pi_ext));
        assert!(PiHook::installed(&gs_ext));
        assert!(std::fs::read_to_string(&gs_ext)
            .unwrap()
            .contains("HYPERDECK_SOURCE = \"Gentle Shell\""));
        assert_eq!(
            PiHook::configure_all(false, 8765, 90, Some(&pi_dir), Some(&gs_dir)),
            None
        );
        assert!(!pi_ext.exists());
        assert!(!gs_ext.exists());

        // Foreign extension refuses overwrite
        std::fs::create_dir_all(pi_ext.parent().unwrap()).unwrap();
        std::fs::write(&pi_ext, "// user extension").unwrap();
        assert!(PiHook::configure(true, 8765, 90, &pi_ext, PiHook::PI_SOURCE).is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn claude_ask_question_and_continued_and_cursor_handle() {
        let dir = std::env::temp_dir().join(format!("pb_hooks_async_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        std::fs::write(
            &cfg_path,
            r#"{"claude":{"phoneApprovals":true,"answerQuestions":true,"typedAnswers":true,"timeoutSec":30},"cursor":{"phoneApprovals":true}}"#,
        )
        .unwrap();
        let cfg = ConfigStore::new(cfg_path);
        let push = PushStore::new(dir.join("data.json"));
        let approvals = ApprovalStore::new(push);
        approvals.set_phone_connected_for_test(Some(true));
        let sessions = SessionMonitor::new(cfg.clone());
        let idle = FixedIdle(120.0);

        // AskUserQuestion answered via phone
        let req = json!({
            "session_id": "s1",
            "cwd": "/tmp/myproj",
            "tool_name": "AskUserQuestion",
            "tool_input": {
                "questions": [{
                    "header": "Choice",
                    "question": "Pick one",
                    "multiSelect": false,
                    "options": [
                        { "label": "Alpha", "description": "First" },
                        { "label": "Beta" }
                    ]
                }]
            }
        });
        let a2 = approvals.clone();
        let c2 = cfg.clone();
        let s2 = sessions.clone();
        let r2 = req.clone();
        let h = tokio::spawn(async move {
            ClaudeHook::handle(&r2, &c2, &a2, &s2, &idle, CancelToken::new()).await
        });
        for _ in 0..50 {
            if !approvals.snapshot().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let id = approvals.snapshot()[0].id.clone();
        assert!(approvals.decide(&id, "answer", Some("Alpha")));
        let resp = h.await.unwrap().unwrap();
        assert_eq!(
            resp["hookSpecificOutput"]["decision"]["updatedInput"]["answers"]["Pick one"],
            "Alpha"
        );

        // Cursor deny output
        let cur_in = json!({
            "hook_event_name": "beforeShellExecution",
            "conversation_id": "conv1",
            "cwd": "/tmp/app",
            "command": "rm -rf /"
        });
        let a3 = approvals.clone();
        let c3 = cfg.clone();
        let s3 = sessions.clone();
        let hc = tokio::spawn(async move {
            CursorHook::handle(&cur_in, &c3, &a3, &s3, CancelToken::new()).await
        });
        for _ in 0..50 {
            if !approvals.snapshot().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let cid = approvals.snapshot()[0].id.clone();
        assert!(approvals.decide(&cid, "deny", None));
        let cur_resp = hc.await.unwrap().unwrap();
        assert_eq!(cur_resp["permission"], "deny");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
