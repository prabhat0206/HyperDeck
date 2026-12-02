use chrono::DateTime;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::tool_process::home_dir;

pub const TAIL_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_LINE_CHARS: usize = 2 * 1024 * 1024;
pub const MAX_MESSAGES: usize = 30;
pub const MAX_STEPS: usize = 12;
pub const MAX_TEXT_CHARS: usize = 4000;
pub const MAX_CACHED_FILES: usize = 8;
pub const CACHE_IDLE_SECS: u64 = 60;

static SESSION_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9-]{8,64}$").unwrap());
static SYSTEM_REMINDER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<system-reminder>.*?</system-reminder>").unwrap());

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConversationMessage {
    pub role: String,
    pub text: String,
    pub at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConversationStep {
    pub tool: String,
    pub detail: Option<String>,
    pub at: i64,
    pub running: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ConversationView {
    pub messages: Vec<ConversationMessage>,
    pub steps: Vec<ConversationStep>,
}

#[derive(Clone)]
struct CacheEntry {
    length: u64,
    written: Option<SystemTime>,
    view: ConversationView,
    used: Instant,
}

static TRANSCRIPT_CACHE: LazyLock<Mutex<HashMap<PathBuf, CacheEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub struct ClaudeTranscript;

impl ClaudeTranscript {
    pub fn is_cached(path: &Path) -> bool {
        TRANSCRIPT_CACHE.lock().unwrap().contains_key(path)
    }

    pub fn trim<'a, I>(running_ids: I, enabled: bool)
    where
        I: IntoIterator<Item = &'a str>,
    {
        let mut cache = TRANSCRIPT_CACHE.lock().unwrap();
        if cache.is_empty() {
            return;
        }
        let ids: HashSet<&str> = if enabled {
            running_ids.into_iter().collect()
        } else {
            HashSet::new()
        };
        let now = Instant::now();
        cache.retain(|path, entry| {
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            ids.contains(stem)
                && now.duration_since(entry.used) <= Duration::from_secs(CACHE_IDLE_SECS)
        });
    }

    pub fn find_file(
        session_id: &str,
        home_override: Option<&Path>,
        claude_dir: Option<&Path>,
    ) -> Option<PathBuf> {
        if !SESSION_ID_RE.is_match(session_id) {
            return None;
        }
        let base = match claude_dir {
            Some(d) => d.to_path_buf(),
            None => match home_override {
                Some(h) => h.join(".claude"),
                None => home_dir().join(".claude"),
            },
        };
        let projects = base.join("projects");
        let entries = std::fs::read_dir(&projects).ok()?;
        for entry in entries.flatten() {
            let path = entry.path().join(format!("{}.jsonl", session_id));
            if path.is_file() {
                return Some(path);
            }
        }
        None
    }

    pub fn for_phone(
        enabled: bool,
        running: &[crate::sessions::AgentSession],
        id: &str,
        claude_dir: Option<&Path>,
    ) -> Value {
        let ids: Vec<&str> = running
            .iter()
            .filter(|s| s.tool == "claude")
            .filter_map(|s| s.id.strip_prefix("claude:"))
            .collect();
        Self::trim(ids, enabled);
        if !enabled {
            return json!({ "enabled": false });
        }
        let live = running.iter().any(|s| s.id == id && s.tool == "claude");
        let file = if live {
            id.strip_prefix("claude:")
                .and_then(|sid| Self::find_file(sid, None, claude_dir))
        } else {
            None
        };
        let view = file
            .as_deref()
            .map(Self::read)
            .unwrap_or_default();
        json!({
            "enabled": true,
            "messages": view.messages,
            "steps": view.steps,
        })
    }

    pub fn read(path: &Path) -> ConversationView {
        let Ok(meta) = std::fs::metadata(path) else {
            return ConversationView::default();
        };
        if !meta.is_file() {
            return ConversationView::default();
        }
        let len = meta.len();
        let written = meta.modified().ok();
        {
            let mut cache = TRANSCRIPT_CACHE.lock().unwrap();
            if let Some(hit) = cache.get_mut(path) {
                if hit.length == len && hit.written == written {
                    hit.used = Instant::now();
                    return hit.view.clone();
                }
            }
        }
        let Ok(mut f) = File::open(path) else {
            return ConversationView::default();
        };
        let start = len.saturating_sub(TAIL_BYTES as u64);
        if f.seek(SeekFrom::Start(start)).is_err() {
            return ConversationView::default();
        }
        let want = (len - start) as usize;
        let mut buf = Vec::with_capacity(want);
        if f.take(want as u64).read_to_end(&mut buf).is_err() {
            return ConversationView::default();
        }
        let text = String::from_utf8_lossy(&buf);
        let skip = if start > 0 { 1 } else { 0 };
        let view = Self::parse(text.lines().skip(skip));

        let mut cache = TRANSCRIPT_CACHE.lock().unwrap();
        cache.insert(
            path.to_path_buf(),
            CacheEntry {
                length: len,
                written,
                view: view.clone(),
                used: Instant::now(),
            },
        );
        while cache.len() > MAX_CACHED_FILES {
            if let Some(oldest) = cache
                .iter()
                .filter(|(k, _)| *k != path)
                .min_by_key(|(_, v)| v.used)
                .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest);
            } else {
                break;
            }
        }
        view
    }

    pub fn parse<'a, I>(lines: I) -> ConversationView
    where
        I: IntoIterator<Item = &'a str>,
    {
        let mut messages: Vec<ConversationMessage> = Vec::new();
        let mut steps: Vec<(String, String, Option<String>, i64)> = Vec::new();
        let mut pending: HashSet<String> = HashSet::new();

        fn push_user(
            messages: &mut Vec<ConversationMessage>,
            pending: &mut HashSet<String>,
            text: Option<&str>,
            at: i64,
        ) {
            let Some(cleaned) = ClaudeTranscript::clean(text) else {
                return;
            };
            messages.push(ConversationMessage {
                role: "user".to_string(),
                text: cleaned,
                at,
            });
            pending.clear();
        }

        for line in lines {
            if line.is_empty() || line.len() > MAX_LINE_CHARS {
                continue;
            }
            if !line.contains("\"user\"") && !line.contains("\"assistant\"") {
                continue;
            }
            let Ok(rec) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let rec_type = rec.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if rec_type != "user" && rec_type != "assistant" {
                continue;
            }
            if rec.get("isSidechain").and_then(|v| v.as_bool()) == Some(true) {
                continue;
            }
            let Some(msg) = rec.get("message").and_then(|v| v.as_object()) else {
                continue;
            };
            let Some(content) = msg.get("content") else {
                continue;
            };
            let at = rec
                .get("timestamp")
                .and_then(|v| v.as_str())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.timestamp_millis())
                .unwrap_or(0);
            let is_meta = rec.get("isMeta").and_then(|v| v.as_bool()) == Some(true);

            if let Some(s) = content.as_str() {
                if rec_type == "user" && !is_meta {
                    push_user(&mut messages, &mut pending, Some(s), at);
                }
                continue;
            }
            let Some(blocks) = content.as_array() else {
                continue;
            };
            for block in blocks {
                let btype = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
                match btype {
                    "text" if rec_type == "user" && !is_meta => {
                        push_user(
                            &mut messages,
                            &mut pending,
                            block.get("text").and_then(|v| v.as_str()),
                            at,
                        );
                    }
                    "text" if rec_type == "assistant" => {
                        if let Some(cleaned) = Self::clean(block.get("text").and_then(|v| v.as_str())) {
                            if let Some(last) = messages.last_mut().filter(|m| m.role == "assistant") {
                                let combined = format!("{}\n\n{}", last.text, cleaned);
                                last.text = Self::limit(&combined);
                            } else {
                                messages.push(ConversationMessage {
                                    role: "assistant".to_string(),
                                    text: Self::limit(&cleaned),
                                    at,
                                });
                            }
                        }
                    }
                    "image" if rec_type == "user" && !is_meta => {
                        push_user(&mut messages, &mut pending, Some("[image]"), at);
                    }
                    "tool_use" if rec_type == "assistant" => {
                        if let Some(tool) = block
                            .get("name")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            let id = block
                                .get("id")
                                .and_then(|v| v.as_str())
                                .map(str::to_string)
                                .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
                            let detail = Self::detail(tool, block.get("input"));
                            steps.push((id.clone(), tool.to_string(), detail, at));
                            pending.insert(id);
                        }
                    }
                    "tool_result" if rec_type == "user" => {
                        if let Some(done) = block.get("tool_use_id").and_then(|v| v.as_str()) {
                            pending.remove(done);
                        }
                    }
                    _ => {}
                }
            }
        }

        let msg_skip = messages.len().saturating_sub(MAX_MESSAGES);
        let step_skip = steps.len().saturating_sub(MAX_STEPS);
        ConversationView {
            messages: messages.into_iter().skip(msg_skip).collect(),
            steps: steps
                .into_iter()
                .skip(step_skip)
                .map(|(id, tool, detail, at)| ConversationStep {
                    tool,
                    detail,
                    at,
                    running: pending.contains(&id),
                })
                .collect(),
        }
    }

    fn clean(text: Option<&str>) -> Option<String> {
        let raw = text?.trim();
        if raw.is_empty() {
            return None;
        }
        let stripped = SYSTEM_REMINDER_RE.replace_all(raw, "");
        let t = stripped.trim();
        if t.is_empty()
            || t.starts_with("<local-command")
            || t.starts_with("<command-")
            || t.starts_with("<task-notification")
            || t.starts_with("[Request interrupted")
        {
            return None;
        }
        Some(Self::limit(t))
    }

    fn limit(text: &str) -> String {
        if text.chars().count() > MAX_TEXT_CHARS {
            let prefix: String = text.chars().take(MAX_TEXT_CHARS).collect();
            format!("{}…", prefix)
        } else {
            text.to_string()
        }
    }

    pub fn detail(tool: &str, input: Option<&Value>) -> Option<String> {
        let obj = input?.as_object()?;
        match tool {
            "Edit" | "MultiEdit" | "Write" | "Read" | "NotebookEdit" => {
                let file = obj
                    .get("file_path")
                    .and_then(|v| v.as_str())
                    .or_else(|| obj.get("notebook_path").and_then(|v| v.as_str()))?;
                let trimmed = file.trim_end_matches(['\\', '/']);
                let base = Path::new(trimmed).file_name()?.to_str()?;
                (!base.is_empty()).then(|| base.to_string())
            }
            "Bash" => Self::program(obj.get("command").and_then(|v| v.as_str())),
            "WebFetch" => {
                let raw = obj.get("url").and_then(|v| v.as_str())?;
                let parsed = url::Url::parse(raw).ok()?;
                parsed.host_str().map(str::to_string)
            }
            _ => None,
        }
    }

    pub fn program(command: Option<&str>) -> Option<String> {
        let command = command?;
        if command.trim().is_empty() {
            return None;
        }
        const SKIPPED: [&str; 15] = [
            "cd", "export", "set", "unset", "source", "for", "if", "while", "do", "then", "else",
            "time", "sudo", "env", "rtk",
        ];
        const SKIP_SEGMENT: [&str; 8] =
            ["cd", "export", "set", "unset", "source", "for", "if", "while"];

        let mut segments: Vec<Vec<(String, bool, usize)>> = vec![Vec::new()];
        let mut text = String::new();
        let mut plain = true;
        let mut prefix = 0usize;
        let mut in_word = false;
        let mut quote: Option<char> = None;

        let taint = |plain: &mut bool, prefix: &mut usize, text: &str| {
            if *plain {
                *prefix = text.chars().count();
                *plain = false;
            }
        };
        let end_word = |in_word: &mut bool,
                        text: &mut String,
                        plain: &mut bool,
                        prefix: &mut usize,
                        segments: &mut Vec<Vec<(String, bool, usize)>>| {
            if *in_word {
                let p = if *plain {
                    text.chars().count()
                } else {
                    *prefix
                };
                segments.last_mut().unwrap().push((std::mem::take(text), *plain, p));
            }
            text.clear();
            *plain = true;
            *prefix = 0;
            *in_word = false;
        };

        let chars: Vec<char> = command.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' && i + 1 < chars.len() {
                    i += 1;
                    text.push(chars[i]);
                } else if q == '"'
                    && (c == '`'
                        || (c == '$'
                            && i + 1 < chars.len()
                            && matches!(chars[i + 1], '(' | '{')))
                {
                    return None;
                } else {
                    text.push(c);
                }
                i += 1;
                continue;
            }
            match c {
                '\'' | '"' => {
                    taint(&mut plain, &mut prefix, &text);
                    quote = Some(c);
                    in_word = true;
                }
                '\\' => {
                    taint(&mut plain, &mut prefix, &text);
                    in_word = true;
                    if i + 1 < chars.len() {
                        i += 1;
                        text.push(chars[i]);
                    }
                }
                '`' => return None,
                '$' if i + 1 < chars.len() && matches!(chars[i + 1], '(' | '{') => return None,
                '$' => {
                    taint(&mut plain, &mut prefix, &text);
                    in_word = true;
                    text.push(c);
                }
                '(' if in_word && text.ends_with('=') => return None,
                ' ' | '\t' | '(' | ')' | '{' | '}' => {
                    end_word(&mut in_word, &mut text, &mut plain, &mut prefix, &mut segments);
                }
                ';' | '&' | '|' | '\n' => {
                    end_word(&mut in_word, &mut text, &mut plain, &mut prefix, &mut segments);
                    if !segments.last().unwrap().is_empty() {
                        segments.push(Vec::new());
                    }
                }
                _ => {
                    text.push(c);
                    in_word = true;
                }
            }
            i += 1;
        }
        if quote.is_some() {
            return None;
        }
        end_word(&mut in_word, &mut text, &mut plain, &mut prefix, &mut segments);

        for segment in segments {
            for (word, is_plain, plain_prefix) in segment {
                if is_assignment(&word, plain_prefix) {
                    continue;
                }
                if SKIPPED.contains(&word.as_str()) {
                    if SKIP_SEGMENT.contains(&word.as_str()) {
                        break;
                    }
                    continue;
                }
                if word.starts_with('-') {
                    return None;
                }
                if !is_plain
                    || word.is_empty()
                    || word.chars().count() > 40
                    || !word
                        .chars()
                        .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.' | '/'))
                {
                    return None;
                }
                let base = Path::new(&word)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&word);
                return Some(base.to_string());
            }
        }
        None
    }
}

fn is_assignment(word: &str, plain_prefix: usize) -> bool {
    let Some(eq_byte) = word.find('=') else {
        return false;
    };
    let eq_chars = word[..eq_byte].chars().count();
    let first = word.chars().next();
    eq_chars > 0
        && eq_chars < plain_prefix
        && first.is_some_and(|c| !c.is_ascii_digit())
        && word[..eq_byte]
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_')
}

// ---- WorkBuddy workspace display names

struct WorkBuddyNamesCache {
    stamp: String,
    cached_file: Option<PathBuf>,
    names: HashMap<String, String>,
}

static WORKBUDDY_NAMES: LazyLock<Mutex<WorkBuddyNamesCache>> = LazyLock::new(|| {
    Mutex::new(WorkBuddyNamesCache {
        stamp: String::new(),
        cached_file: None,
        names: HashMap::new(),
    })
});

pub struct WorkBuddyNames;

impl WorkBuddyNames {
    pub fn normalize(path: &str) -> String {
        path.replace('\\', "/").trim_end_matches('/').to_lowercase()
    }

    pub fn lookup(cwd: Option<&str>, home_override: Option<&Path>) -> Option<String> {
        let cwd = cwd?.trim();
        if cwd.is_empty() {
            return None;
        }
        let map = Self::load(home_override);
        map.get(&Self::normalize(cwd))
            .filter(|s| !s.is_empty())
            .cloned()
    }

    fn load(home_override: Option<&Path>) -> HashMap<String, String> {
        let home = home_override
            .map(Path::to_path_buf)
            .unwrap_or_else(home_dir);
        let file = home.join(".workbuddy").join("workspace-display-names.json");
        let meta = std::fs::metadata(&file).ok();
        let stamp = match &meta {
            Some(m) => {
                let ticks = hyperdeck_core::paths::file_mtime_dotnet_ticks(&file).unwrap_or(0);
                format!("{}|{}|{}", file.display(), ticks, m.len())
            }
            None => format!("{}|-", file.display()),
        };

        let mut guard = WORKBUDDY_NAMES.lock().unwrap();
        if guard.stamp == stamp {
            return guard.names.clone();
        }
        let (settled, names) = Self::read(&file);
        if !settled {
            return if guard.cached_file.as_deref() == Some(file.as_path()) {
                guard.names.clone()
            } else {
                HashMap::new()
            };
        }
        guard.cached_file = Some(file);
        guard.stamp = stamp;
        guard.names = names.clone();
        names
    }

    fn read(file: &Path) -> (bool, HashMap<String, String>) {
        let text = match std::fs::read_to_string(file) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (true, HashMap::new()),
            Err(_) => return (false, HashMap::new()),
        };
        let Ok(val) = serde_json::from_str::<Value>(&text) else {
            return (false, HashMap::new());
        };
        let Some(workspaces) = val.get("workspaces").and_then(|v| v.as_object()) else {
            return (true, HashMap::new());
        };
        let mut names = HashMap::new();
        for (k, v) in workspaces {
            let Some(obj) = v.as_object() else { continue };
            let Some(name) = obj
                .get("displayName")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            names.insert(Self::normalize(k), name.to_string());
            if let Some(p) = obj
                .get("path")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
            {
                names.insert(Self::normalize(p), name.to_string());
            }
        }
        (true, names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_parser_handles_wrappers_assignments_and_rejects_substitutions() {
        assert_eq!(
            ClaudeTranscript::program(Some("cd /foo && FOO=bar sudo cargo test --all")).as_deref(),
            Some("cargo")
        );
        assert_eq!(
            ClaudeTranscript::program(Some("echo \"a && rm -rf /\"")).as_deref(),
            Some("echo")
        );
        assert_eq!(ClaudeTranscript::program(Some("echo $(whoami)")), None);
        assert_eq!(ClaudeTranscript::program(Some("echo `id`")), None);
        assert_eq!(ClaudeTranscript::program(Some("\"unclosed")), None);
        assert_eq!(ClaudeTranscript::program(Some("VAR=(a b)")), None);
    }

    #[test]
    fn transcript_parse_merges_assistant_and_tracks_running_tools() {
        let lines = vec![
            r#"{"type":"user","timestamp":"2026-01-01T00:00:00Z","message":{"content":"<system-reminder>hi</system-reminder>Check tests"}}"#,
            r#"{"type":"assistant","timestamp":"2026-01-01T00:00:01Z","message":{"content":[{"type":"text","text":"Part 1"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo test"}}]}}"#,
            r#"{"type":"user","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"t1"}]}}"#,
            r#"{"type":"assistant","timestamp":"2026-01-01T00:00:03Z","message":{"content":[{"type":"text","text":"Part 2"},{"type":"tool_use","id":"t2","name":"Read","input":{"file_path":"/tmp/foo/bar.rs"}}]}}"#,
        ];
        let view = ClaudeTranscript::parse(lines);
        assert_eq!(view.messages.len(), 2);
        assert_eq!(view.messages[0].text, "Check tests");
        assert_eq!(view.messages[1].text, "Part 1\n\nPart 2");
        assert_eq!(view.steps.len(), 2);
        assert!(!view.steps[0].running);
        assert_eq!(view.steps[0].detail.as_deref(), Some("cargo"));
        assert!(view.steps[1].running);
        assert_eq!(view.steps[1].detail.as_deref(), Some("bar.rs"));
    }

    #[test]
    fn workbuddy_names_reads_workspace_display_names() {
        let dir = std::env::temp_dir().join(format!("pb_wb_names_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(".workbuddy")).unwrap();
        std::fs::write(
            dir.join(".workbuddy").join("workspace-display-names.json"),
            r#"{"workspaces":{"/tmp/ws1":{"displayName":"Quarterly Report","path":"/tmp/ws1/"}}}"#,
        )
        .unwrap();
        assert_eq!(
            WorkBuddyNames::lookup(Some("/tmp/ws1/"), Some(&dir)).as_deref(),
            Some("Quarterly Report")
        );
        assert_eq!(WorkBuddyNames::lookup(Some("/tmp/other"), Some(&dir)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
