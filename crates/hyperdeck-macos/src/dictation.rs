#![cfg(target_os = "macos")]

use crate::input::{KeySender, MacKeyboard};
use hyperdeck_core::config::ConfigStore;
use hyperdeck_core::helpers::find_panel_widget;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

pub const DICTATION_MAX_CHARS: usize = 1000;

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

    pub async fn type_async(
        self: &Arc<Self>,
        device_id: Option<&str>,
        widget: Option<&str>,
        text: Option<&str>,
    ) -> (u16, Option<String>) {
        let cfg_now = self.cfg.get();
        let w = find_panel_widget(&cfg_now, device_id, widget, "dictate");
        if w.as_ref().and_then(|x| x.opt_bool("control")) != Some(true) {
            return (
                403,
                Some("typing is off: turn on \"Type the text on the computer\" in the dictation widget's settings".to_string()),
            );
        }
        let raw = text.unwrap_or("");
        if raw.chars().count() > DICTATION_MAX_CHARS * 2 {
            return (413, Some("the text is too long".to_string()));
        }
        let line = Self::clean(Some(raw));
        if line.is_empty() {
            return (400, Some("nothing to type".to_string()));
        }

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
        let press_enter = w_after.as_ref().and_then(|x| x.opt_bool("enter")) == Some(true);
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
