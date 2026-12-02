use crate::home_assistant::HomeAssistant;
use hyperdeck_core::config::{AgentConfig, ChargeConfig, ConfigStore, HomeAssistantConfig};
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_core::push::PushStore;
use hyperdeck_core::state::{BatteryTracker, PhoneBatteryReport};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, Notify};

const RETRY_MS: i64 = 10 * 60_000;
const SILENT_MS: i64 = 10 * 60_000;

pub type RunShortcutFn = Arc<dyn Fn(&AgentConfig, &str) -> Result<(), String> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct HaTarget {
    entity: Option<String>,
    url: Option<String>,
    token: Option<String>,
}

impl HaTarget {
    fn from_cfg(cfg: &AgentConfig) -> Self {
        Self {
            entity: cfg.charge.entity.clone(),
            url: cfg.home_assistant.url.clone(),
            token: cfg.home_assistant.token.clone(),
        }
    }

    fn same_supply(a: Option<&Self>, b: &Self) -> bool {
        a.is_some_and(|x| x.entity == b.entity && x.url == b.url)
    }

    fn recovery_target(&self, current: &Self) -> Self {
        if self.url == current.url {
            if let Some(ref tok) = current.token {
                return Self {
                    entity: self.entity.clone(),
                    url: self.url.clone(),
                    token: Some(tok.clone()),
                };
            }
        }
        self.clone()
    }
}

#[derive(Default)]
struct GuardState {
    last: Option<String>,
    last_at: i64,
    error: Option<String>,
    off_ha: Option<HaTarget>,
}

pub struct ChargeGuard {
    config: ConfigStore,
    ha: Arc<HomeAssistant>,
    battery: Arc<BatteryTracker>,
    #[allow(dead_code)]
    push: PushStore,
    run_shortcut: RunShortcutFn,
    state: Mutex<GuardState>,
    switch_gate: AsyncMutex<()>,
    shutdown: Arc<Notify>,
}

impl ChargeGuard {
    pub fn new(
        config: ConfigStore,
        ha: Arc<HomeAssistant>,
        battery: Arc<BatteryTracker>,
        push: PushStore,
        run_shortcut: RunShortcutFn,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            ha,
            battery,
            push,
            run_shortcut,
            state: Mutex::new(GuardState::default()),
            switch_gate: AsyncMutex::new(()),
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    pub fn status(&self) -> Value {
        let report = self.battery.last_report();
        let st = self.state.lock().unwrap();
        json!({
            "phone": report,
            "power": st.last,
            "switchedAt": if st.last_at == 0 { None } else { Some(st.last_at) },
            "error": st.error,
        })
    }

    pub fn decide(
        c: &ChargeConfig,
        r: Option<&PhoneBatteryReport>,
        now: i64,
        last: Option<&str>,
        last_at: i64,
    ) -> Option<&'static str> {
        let Some(r) = r else {
            return (last == Some("off")).then_some("on");
        };
        let age = now - r.at;
        if !(0..=SILENT_MS).contains(&age) {
            return (last == Some("off")).then_some("on");
        }
        let retry = now - last_at > RETRY_MS;
        if r.level >= c.max && r.plugged && (last != Some("off") || retry) {
            return Some("off");
        }
        if r.level <= c.min && !r.plugged && (last != Some("on") || retry) {
            return Some("on");
        }
        None
    }

    fn same_supply_settings(
        requested: &ChargeConfig,
        requested_url: Option<&str>,
        current: &AgentConfig,
    ) -> bool {
        requested.method == current.charge.method
            && requested.entity == current.charge.entity
            && requested.on_shortcut == current.charge.on_shortcut
            && requested.off_shortcut == current.charge.off_shortcut
            && (requested.method == "shortcuts"
                || requested_url == current.home_assistant.url.as_deref())
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            tokio::select! {
                _ = self.shutdown.notified() => return,
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            }
            loop {
                self.check().await;
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                }
            }
        })
    }

    async fn check(&self) {
        let _gate = self.switch_gate.lock().await;
        let cfg = self.config.get();
        let c = cfg.charge.clone();
        let target = HaTarget::from_cfg(&cfg);
        let off_ha = self.state.lock().unwrap().off_ha.clone();
        if let Some(ref owner) = off_ha {
            if !c.enabled
                || c.method == "shortcuts"
                || !HaTarget::same_supply(Some(owner), &target)
                || (owner.token.is_some() && target.token.is_none())
            {
                let recover = owner.recovery_target(&target);
                let dummy = ChargeConfig {
                    method: "ha".to_string(),
                    ..Default::default()
                };
                if self.switch_core(&dummy, "on", &recover).await.is_none()
                    && (c.method == "shortcuts" || !HaTarget::same_supply(Some(owner), &target))
                {
                    let mut st = self.state.lock().unwrap();
                    st.last = None;
                    st.last_at = 0;
                }
                return;
            }
        }
        if !c.enabled {
            let was_off = self.state.lock().unwrap().last.as_deref() == Some("off");
            if was_off {
                self.switch_core(&c, "on", &target).await;
            }
            return;
        }
        let now = now_unix_ms();
        let (last, last_at) = {
            let st = self.state.lock().unwrap();
            let l = if HaTarget::same_supply(st.off_ha.as_ref(), &target) {
                Some("off".to_string())
            } else {
                st.last.clone()
            };
            (l, st.last_at)
        };
        let report = self.battery.last_report();
        if let Some(action) = Self::decide(&c, report.as_ref(), now, last.as_deref(), last_at) {
            self.switch_core(&c, action, &target).await;
        }
    }

    pub async fn switch(&self, c: &ChargeConfig, action: &str) -> Option<String> {
        let requested_url = self.config.get().home_assistant.url.clone();
        let _gate = self.switch_gate.lock().await;
        let cfg = self.config.get();
        if !Self::same_supply_settings(c, requested_url.as_deref(), &cfg) {
            return Some("the power settings changed; test the new supply again".to_string());
        }
        let cur_charge = cfg.charge.clone();
        let target = HaTarget::from_cfg(&cfg);
        if action == "off" {
            let off_ha = self.state.lock().unwrap().off_ha.clone();
            if let Some(ref owner) = off_ha {
                if cur_charge.method == "shortcuts" || !HaTarget::same_supply(Some(owner), &target)
                {
                    let dummy = ChargeConfig {
                        method: "ha".to_string(),
                        ..Default::default()
                    };
                    if let Some(err) = self
                        .switch_core(&dummy, "on", &owner.recovery_target(&target))
                        .await
                    {
                        return Some(err);
                    }
                }
            }
        }
        self.switch_core(&cur_charge, action, &target).await
    }

    async fn switch_core(
        &self,
        c: &ChargeConfig,
        action: &str,
        target: &HaTarget,
    ) -> Option<String> {
        let error: Option<String>;
        let submitted: bool;
        if c.method == "shortcuts" {
            let id = if action == "on" {
                c.on_shortcut.as_deref()
            } else {
                c.off_shortcut.as_deref()
            };
            let cfg = self.config.get();
            submitted = id.is_some_and(|i| cfg.shortcuts.iter().any(|s| s.id == i));
            error = match id.map(str::trim).filter(|s| !s.is_empty()) {
                None => Some(format!("no shortcut set for power {}", action)),
                Some(sc_id) => (self.run_shortcut)(&cfg, sc_id).err(),
            };
        } else if target.entity.as_deref().is_none_or(|s| s.trim().is_empty()) {
            submitted = false;
            error = Some("no Home Assistant switch set".to_string());
        } else {
            let recovery = {
                let st = self.state.lock().unwrap();
                if action == "on" && HaTarget::same_supply(st.off_ha.as_ref(), target) {
                    st.off_ha.clone()
                } else {
                    None
                }
            };
            let ha_cfg = HomeAssistantConfig {
                url: target.url.clone(),
                token: target
                    .token
                    .clone()
                    .or_else(|| recovery.and_then(|r| r.token)),
            };
            let res = self
                .ha
                .switch(
                    target.entity.as_deref().unwrap_or(""),
                    action == "on",
                    Some(&ha_cfg),
                )
                .await;
            error = res.error;
            submitted = res.submitted;
            let mut st = self.state.lock().unwrap();
            if action == "off" && submitted {
                st.off_ha = Some(target.clone());
            }
            if action == "on"
                && error.is_none()
                && HaTarget::same_supply(st.off_ha.as_ref(), target)
            {
                st.off_ha = None;
            }
        }

        let level = self.battery.last_report().map(|r| r.level);
        {
            let mut st = self.state.lock().unwrap();
            if error.is_none() || (action == "off" && submitted) {
                st.last = Some(action.to_string());
            }
            st.last_at = now_unix_ms();
            st.error = error.clone();
        }
        if let Some(ref e) = error {
            tracing::warn!("charge guard: power {} failed: {}", action, e);
        } else {
            tracing::info!("charge guard: power {} (phone at {:?}%)", action, level);
        }
        error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charge_guard_decision_thresholds_and_silence_recovery() {
        let cfg = ChargeConfig {
            enabled: true,
            min: 50,
            max: 80,
            ..Default::default()
        };
        let now = 1_000_000_000i64;
        let high = PhoneBatteryReport {
            level: 85,
            plugged: true,
            temp: None,
            at: now - 1000,
            source: None,
            usb: None,
        };
        assert_eq!(ChargeGuard::decide(&cfg, Some(&high), now, None, 0), Some("off"));
        assert_eq!(
            ChargeGuard::decide(&cfg, Some(&high), now, Some("off"), now - 5000),
            None
        );

        let low = PhoneBatteryReport {
            level: 45,
            plugged: false,
            temp: None,
            at: now - 1000,
            source: None,
            usb: None,
        };
        assert_eq!(
            ChargeGuard::decide(&cfg, Some(&low), now, Some("off"), now - 5000),
            Some("on")
        );

        // Silent > 10 minutes recovers "off" -> "on"
        let stale = PhoneBatteryReport {
            level: 70,
            plugged: false,
            at: now - (SILENT_MS + 1000),
            temp: None,
            source: None,
            usb: None,
        };
        assert_eq!(
            ChargeGuard::decide(&cfg, Some(&stale), now, Some("off"), now - 5000),
            Some("on")
        );
    }
}
