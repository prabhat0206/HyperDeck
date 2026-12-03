#![cfg(target_os = "macos")]

use crate::input::{KeySender, MacKeyboard};
use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::helpers::find_panel_widget;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

pub const DICTATION_MAX_CHARS: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DictationTarget {
    Type,
    OpenClaw {
        session_key: Option<String>,
        speak_reply: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedDictation {
    pub text: String,
    pub target: DictationTarget,
    pub press_enter: bool,
}

pub struct Dictation {
    cfg: ConfigStore,
    typing: Arc<Semaphore>,
}

impl Dictation {
    pub fn new(cfg: ConfigStore) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            typing: Arc::new(Semaphore::new(1)),
        })
    }

    pub fn clean(raw: Option<&str>) -> String {
        let mapped: String = raw
            .unwrap_or("")
            .chars()
            .map(|ch| {
                if ch.is_control() || ch == '\u{2028}' || ch == '\u{2029}' {
                    ' '
                } else {
                    ch
                }
            })
            .collect();
        let line = mapped.split_whitespace().collect::<Vec<_>>().join(" ");
        line.chars().take(DICTATION_MAX_CHARS).collect()
    }

    pub fn prepare(
        &self,
        device_id: Option<&str>,
        widget: Option<&str>,
        text: Option<&str>,
    ) -> Result<PreparedDictation, (u16, String)> {
        let cfg_now = self.cfg.get();
        let w = find_panel_widget(&cfg_now, device_id, widget, "dictate");
        if w.as_ref().and_then(|x| x.opt_bool("control")) != Some(true) {
            return Err((
                403,
                "dictation is off: turn on \"Allow dictation from the phone\" in the dictation widget's settings".to_string(),
            ));
        }
        let raw = text.unwrap_or("");
        if raw.chars().count() > DICTATION_MAX_CHARS * 2 {
            return Err((413, "the text is too long".to_string()));
        }
        let line = Self::clean(Some(raw));
        if line.is_empty() {
            return Err((400, "nothing to dictate".to_string()));
        }
        let target_kind = w
            .as_ref()
            .and_then(|x| x.opt_str("target"))
            .map(str::trim)
            .unwrap_or("type");
        let target = if target_kind.eq_ignore_ascii_case("openclaw") {
            let session_key = w
                .as_ref()
                .and_then(|x| x.opt_str("sessionKey"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let speak_reply = w
                .as_ref()
                .and_then(|x| x.opt_bool("speakReply"))
                .unwrap_or(true);
            DictationTarget::OpenClaw {
                session_key,
                speak_reply,
            }
        } else {
            DictationTarget::Type
        };
        let press_enter = w.as_ref().and_then(|x| x.opt_bool("enter")) == Some(true);
        Ok(PreparedDictation {
            text: line,
            target,
            press_enter,
        })
    }

    pub async fn type_text_async(
        self: &Arc<Self>,
        device_id: Option<&str>,
        widget: Option<&str>,
        line: String,
        press_enter: bool,
    ) -> (u16, Option<String>) {
        let Ok(permit) = tokio::time::timeout(Duration::from_secs(2), self.typing.clone().acquire_owned()).await
        else {
            return (429, Some("still typing the previous text".to_string()));
        };
        let Ok(_permit) = permit else {
            return (500, Some("the text could not be typed".to_string()));
        };

        let cfg_after = self.cfg.get();
        let w_after = find_panel_widget(&cfg_after, device_id, widget, "dictate");
        if w_after.as_ref().and_then(|x| x.opt_bool("control")) != Some(true) {
            return (403, Some("typing was turned off".to_string()));
        }
        let to_type = if press_enter {
            line
        } else {
            format!("{} ", line)
        };

        let typed = tokio::task::spawn_blocking(move || -> Result<(), String> {
            MacKeyboard::type_text(&to_type)?;
            if press_enter {
                KeySender::send_combo(&["enter".to_string()])?;
            }
            Ok(())
        })
        .await;

        match typed {
            Ok(Ok(())) => (200, None),
            Ok(Err(_)) => {
                tracing::warn!("dictation: typing failed");
                (500, Some("the computer refused the typing".to_string()))
            }
            Err(_) => (500, Some("the text could not be typed".to_string())),
        }
    }

    pub async fn type_async(
        self: &Arc<Self>,
        device_id: Option<&str>,
        widget: Option<&str>,
        text: Option<&str>,
    ) -> (u16, Option<String>) {
        match self.prepare(device_id, widget, text) {
            Ok(prep) => {
                self.type_text_async(device_id, widget, prep.text, prep.press_enter)
                    .await
            }
            Err((st, msg)) => (st, Some(msg)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_strips_control_chars_and_bounds_length() {
        assert_eq!(
            Dictation::clean(Some("hello\r\nworld\t\u{2028}  test")),
            "hello world test"
        );
        let huge = "x".repeat(1500);
        assert_eq!(Dictation::clean(Some(&huge)).chars().count(), 1000);
    }
}
