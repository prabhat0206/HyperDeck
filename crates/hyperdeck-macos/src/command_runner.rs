#![cfg(target_os = "macos")]

use hyperdeck_core::config::{ConfigStore, WidgetConfig};
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_core::traits::CommandResult;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

const MAX_OUTPUT_CHARS: usize = 4000;
const CAPTURE_CAP_BYTES: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(20);

pub struct CommandRunner {
    cfg: ConfigStore,
    results: Arc<Mutex<HashMap<String, CommandResult>>>,
    running: Arc<Mutex<HashMap<String, ()>>>,
}

impl CommandRunner {
    pub fn new(cfg: ConfigStore) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            results: Arc::new(Mutex::new(HashMap::new())),
            running: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn get(self: &Arc<Self>, page_id: &str, widget_id: &str, force: bool) -> Option<CommandResult> {
        let w = self.find_widget(page_id, widget_id)?;
        let command = resolve_command(&w);
        let interval = w.opt_i64("interval").unwrap_or(30).clamp(5, 86400);
        let prefix = format!("{}/{}:", page_id, widget_id);
        let key = format!("{}{}", prefix, hash_str(&command));
        let live_key = self
            .find_widget(page_id, widget_id)
            .map(|cur| format!("{}{}", prefix, hash_str(&resolve_command(&cur))));

        {
            let mut results = self.results.lock().unwrap();
            results.retain(|k, _| {
                !k.starts_with(&prefix) || k == &key || live_key.as_ref() == Some(k)
            });
        }

        let cached = self.results.lock().unwrap().get(&key).cloned();
        let now = now_unix_ms();
        let stale = match &cached {
            None => true,
            Some(c) => now - c.at < 0 || now - c.at >= interval * 1000,
        };

        if (stale || force) && !command.trim().is_empty() {
            let can_start = {
                let mut r = self.running.lock().unwrap();
                if r.contains_key(&key) {
                    false
                } else {
                    r.insert(key.clone(), ());
                    true
                }
            };
            if can_start {
                let runner = self.clone();
                let p_id = page_id.to_string();
                let w_id = widget_id.to_string();
                let cmd_str = command.clone();
                let key_clone = key.clone();
                tokio::spawn(async move {
                    if runner.still_current(&p_id, &w_id, &cmd_str) {
                        let res = run_shell_command(&cmd_str).await;
                        if runner.still_current(&p_id, &w_id, &cmd_str) {
                            runner.results.lock().unwrap().insert(key_clone.clone(), res);
                        }
                    }
                    runner.running.lock().unwrap().remove(&key_clone);
                });
            }
        }

        let is_running = self.running.lock().unwrap().contains_key(&key);
        match cached {
            None => Some(CommandResult {
                output: if command.trim().is_empty() {
                    "(no command)".to_string()
                } else {
                    String::new()
                },
                at: 0,
                ok: true,
                running: is_running,
                duration_ms: 0.0,
            }),
            Some(mut c) => {
                c.running = is_running;
                Some(c)
            }
        }
    }

    fn still_current(&self, page_id: &str, widget_id: &str, command: &str) -> bool {
        self.find_widget(page_id, widget_id)
            .is_some_and(|w| resolve_command(&w) == command)
    }

    fn find_widget(&self, page_id: &str, widget_id: &str) -> Option<WidgetConfig> {
        let cfg = self.cfg.get();
        let page = cfg.pages.iter().find(|p| p.enabled && p.id == page_id)?;
        page.widgets
            .as_deref()?
            .iter()
            .find(|w| w.id == widget_id && w.widget_type == "command")
            .cloned()
    }
}

fn resolve_command(w: &WidgetConfig) -> String {
    if let Some(u) = w.opt_str("commandUnix").filter(|s| !s.trim().is_empty()) {
        return u.to_string();
    }
    w.opt_str("command").unwrap_or("").to_string()
}

fn hash_str(s: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

pub fn truncate_output(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let prefix: String = s.chars().take(max_chars).collect();
        format!("{}…", prefix)
    }
}

async fn pump_capped<R: tokio::io::AsyncRead + Unpin>(mut reader: R) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    while let Ok(n) = reader.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        if buf.len() < CAPTURE_CAP_BYTES {
            let take = n.min(CAPTURE_CAP_BYTES - buf.len());
            buf.extend_from_slice(&chunk[..take]);
        }
    }
    // Trim incomplete trailing UTF-8 sequence if capped
    while !buf.is_empty() && std::str::from_utf8(&buf).is_err() {
        let len = buf.len();
        let trim_start = len.saturating_sub(4);
        if std::str::from_utf8(&buf[..trim_start]).is_ok() {
            while !buf.is_empty() && std::str::from_utf8(&buf).is_err() {
                buf.pop();
            }
            break;
        }
        buf.pop();
    }
    String::from_utf8_lossy(&buf).into_owned()
}

async fn run_shell_command(command: &str) -> CommandResult {
    let started = Instant::now();
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let mut cmd = Command::new("/bin/zsh");
    cmd.args(["-lc", command])
        .current_dir(if std::path::Path::new(&home).is_dir() {
            &home
        } else {
            "/tmp"
        })
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("command widget failed: {}", e);
            return CommandResult {
                output: e.to_string(),
                at: now_unix_ms(),
                ok: false,
                running: false,
                duration_ms: started.elapsed().as_secs_f64() * 1000.0,
            };
        }
    };

    let stdout_handle = child
        .stdout
        .take()
        .map(|s| tokio::spawn(pump_capped(s)));
    let stderr_handle = child
        .stderr
        .take()
        .map(|s| tokio::spawn(pump_capped(s)));

    let status = match tokio::time::timeout(TIMEOUT, child.wait()).await {
        Ok(Ok(st)) => st,
        Ok(Err(e)) => {
            return CommandResult {
                output: e.to_string(),
                at: now_unix_ms(),
                ok: false,
                running: false,
                duration_ms: started.elapsed().as_secs_f64() * 1000.0,
            };
        }
        Err(_) => {
            let _ = child.kill().await;
            return CommandResult {
                output: format!("timed out after {} s", TIMEOUT.as_secs()),
                at: now_unix_ms(),
                ok: false,
                running: false,
                duration_ms: started.elapsed().as_secs_f64() * 1000.0,
            };
        }
    };

    let stdout_str = match stdout_handle {
        Some(h) => tokio::time::timeout(Duration::from_secs(1), h)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default(),
        None => String::new(),
    };
    let stderr_str = match stderr_handle {
        Some(h) => tokio::time::timeout(Duration::from_secs(1), h)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default(),
        None => String::new(),
    };

    let mut output = stdout_str.trim_end().to_string();
    let err_trimmed = stderr_str.trim();
    if output.is_empty() && !err_trimmed.is_empty() {
        output = err_trimmed.to_string();
    }
    output = truncate_output(&output, MAX_OUTPUT_CHARS);

    CommandResult {
        output,
        at: now_unix_ms(),
        ok: status.success(),
        running: false,
        duration_ms: started.elapsed().as_secs_f64() * 1000.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_long_output_safely() {
        let s = "a".repeat(4005);
        let t = truncate_output(&s, 4000);
        assert_eq!(t.chars().count(), 4001);
        assert!(t.ends_with('…'));
    }
}
