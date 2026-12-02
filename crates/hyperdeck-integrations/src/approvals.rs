use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_core::push::PushStore;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, watch};

static PHONE_LAST_SEEN_MS: AtomicI64 = AtomicI64::new(0);

#[derive(Clone)]
pub struct CancelToken {
    tx: Arc<watch::Sender<bool>>,
    rx: watch::Receiver<bool>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            tx: Arc::new(tx),
            rx,
        }
    }

    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    pub async fn cancelled(&self) {
        let mut rx = self.rx.clone();
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                break;
            }
        }
    }
}

pub struct CancelOnDrop(pub CancelToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalOption {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Approval {
    pub id: String,
    pub source: String,
    pub session: String,
    pub project: String,
    pub cwd: String,
    pub tool: String,
    pub detail: String,
    pub description: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
    pub kind: String,
    pub options: Option<Vec<ApprovalOption>>,
    pub custom: bool,
    pub always: bool,
    pub always_not_before: i64,
    pub always_pattern: Option<String>,
    pub high_risk: bool,
    pub reply: bool,
}

impl Approval {
    #[allow(clippy::too_many_arguments)]
    pub fn permission(
        id: String,
        source: String,
        session: String,
        project: String,
        cwd: String,
        tool: String,
        detail: String,
        description: Option<String>,
        created_at: i64,
        expires_at: i64,
        high_risk: bool,
    ) -> Self {
        Self {
            id,
            source,
            session,
            project,
            cwd,
            tool,
            detail,
            description,
            created_at,
            expires_at,
            kind: "permission".to_string(),
            options: None,
            custom: false,
            always: false,
            always_not_before: 0,
            always_pattern: None,
            high_risk,
            reply: false,
        }
    }
}

struct PendingApproval {
    approval: Approval,
    settled: AtomicBool,
    result: Mutex<Option<Option<String>>>,
    notify: Notify,
}

impl PendingApproval {
    fn new(approval: Approval) -> Self {
        Self {
            approval,
            settled: AtomicBool::new(false),
            result: Mutex::new(None),
            notify: Notify::new(),
        }
    }

    fn try_set(&self, val: Option<String>) -> bool {
        let mut guard = self.result.lock().unwrap();
        if guard.is_some() {
            return false;
        }
        *guard = Some(val);
        self.settled.store(true, Ordering::Release);
        drop(guard);
        self.notify.notify_waiters();
        true
    }

    async fn wait_settled(&self) {
        loop {
            let notified = self.notify.notified();
            if self.settled.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    fn take_outcome(&self) -> Option<String> {
        self.result.lock().unwrap().clone().flatten()
    }
}

pub struct PendingAskGuard {
    store: Arc<ApprovalStore>,
    id: String,
    timeout_ms: u64,
    pending: Arc<PendingApproval>,
}

impl PendingAskGuard {
    pub async fn wait(self, cancel: CancelToken) -> Option<String> {
        let pending = self.pending.clone();
        let timeout_ms = self.timeout_ms;
        tokio::select! {
            _ = pending.wait_settled() => {}
            _ = cancel.cancelled() => {
                pending.try_set(None);
            }
            _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => {
                pending.try_set(None);
            }
        }
        pending.try_set(None);
        pending.take_outcome()
    }
}

impl Drop for PendingAskGuard {
    fn drop(&mut self) {
        self.pending.try_set(None);
        {
            let mut guard = self.store.pending.lock().unwrap();
            if let Some(cur) = guard.get(&self.id) {
                if Arc::ptr_eq(cur, &self.pending) {
                    guard.remove(&self.id);
                }
            }
        }
        self.store
            .push
            .emit("approval-done", Some(json!({ "id": self.id })));
    }
}

pub struct ApprovalStore {
    push: PushStore,
    pending: Mutex<HashMap<String, Arc<PendingApproval>>>,
    clock_override_ms: Option<Arc<AtomicI64>>,
    phone_connected_override: Mutex<Option<bool>>,
}

impl ApprovalStore {
    pub fn new(push: PushStore) -> Arc<Self> {
        Arc::new(Self {
            push,
            pending: Mutex::new(HashMap::new()),
            clock_override_ms: None,
            phone_connected_override: Mutex::new(None),
        })
    }

    pub fn with_test_clock(push: PushStore, clock_ms: Arc<AtomicI64>) -> Arc<Self> {
        Arc::new(Self {
            push,
            pending: Mutex::new(HashMap::new()),
            clock_override_ms: Some(clock_ms),
            phone_connected_override: Mutex::new(None),
        })
    }

    pub fn set_phone_connected_for_test(&self, val: Option<bool>) {
        *self.phone_connected_override.lock().unwrap() = val;
    }

    pub fn record_phone_seen(now_ms: i64) {
        PHONE_LAST_SEEN_MS.store(now_ms, Ordering::Release);
    }

    pub fn phone_connected_global() -> bool {
        let seen = PHONE_LAST_SEEN_MS.load(Ordering::Acquire);
        seen > 0 && now_unix_ms() - seen < 5000
    }

    pub fn is_phone_connected(&self) -> bool {
        if let Some(ov) = *self.phone_connected_override.lock().unwrap() {
            return ov;
        }
        Self::phone_connected_global()
    }

    pub fn agent_now(&self) -> i64 {
        match &self.clock_override_ms {
            Some(c) => c.load(Ordering::Acquire),
            None => now_unix_ms(),
        }
    }

    pub fn new_id() -> String {
        let mut bytes = [0u8; 6];
        rand::thread_rng().fill_bytes(&mut bytes);
        let mut out = String::with_capacity(12);
        for b in bytes {
            out.push_str(&format!("{:02x}", b));
        }
        out
    }

    pub fn skipped(&self, source: &str, reason: &str) {
        tracing::info!("{} permission prompt left to the computer: {}", source, reason);
    }

    pub fn snapshot(&self) -> Vec<Approval> {
        let now = self.agent_now();
        let guard = self.pending.lock().unwrap();
        let mut items: Vec<Approval> = guard
            .values()
            .map(|p| &p.approval)
            .filter(|a| a.expires_at > now)
            .cloned()
            .collect();
        items.sort_by_key(|a| a.created_at);
        items
    }

    pub fn begin_ask(self: &Arc<Self>, a: Approval) -> Option<PendingAskGuard> {
        if !self.is_phone_connected() {
            let seen = PHONE_LAST_SEEN_MS.load(Ordering::Acquire);
            if seen == 0 {
                self.skipped(&a.source, "the phone has not been seen since the agent started");
            } else {
                let ago = (now_unix_ms() - seen).max(0) / 1000;
                self.skipped(
                    &a.source,
                    &format!("the phone was last seen {} s ago", ago),
                );
            }
            return None;
        }
        let now = self.agent_now();
        if a.expires_at <= now {
            return None;
        }
        let id = a.id.clone();
        let tool = a.tool.clone();
        let project = a.project.clone();
        let timeout_ms = (a.expires_at - now).max(0) as u64;
        let pending = Arc::new(PendingApproval::new(a));
        {
            self.pending
                .lock()
                .unwrap()
                .insert(id.clone(), pending.clone());
        }
        self.push.emit("approval", Some(json!({ "id": id })));
        tracing::info!("approval {}: {} in {} sent to the phone", id, tool, project);
        Some(PendingAskGuard {
            store: self.clone(),
            id,
            timeout_ms,
            pending,
        })
    }

    pub async fn ask_async(self: &Arc<Self>, a: Approval, cancel: CancelToken) -> Option<String> {
        let guard = self.begin_ask(a)?;
        guard.wait(cancel).await
    }

    pub fn decide(&self, id: &str, decision: &str, value: Option<&str>) -> bool {
        let Some(p) = self.pending.lock().unwrap().get(id).cloned() else {
            return false;
        };
        let a = &p.approval;
        let now = self.agent_now();
        if a.expires_at <= now {
            return false;
        }
        if a.kind == "question" && a.reply && decision == "skip" {
            if !p.try_set(None) {
                return false;
            }
            tracing::info!("approval {}: {} from the phone", id, decision);
            return true;
        }
        let result: Option<String> = if a.kind == "question" {
            let raw = value.unwrap_or("");
            let opts = a.options.as_deref().unwrap_or(&[]);
            if decision == "skip" && opts.is_empty() && !a.custom {
                Some("skip".to_string())
            } else if decision == "answer" && !raw.is_empty() {
                if let Some(hit) = opts.iter().find(|o| o.value == raw) {
                    Some(hit.value.clone())
                } else if a.custom {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(cap_chars(trimmed, 500))
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            match decision {
                "allow" | "deny" => Some(decision.to_string()),
                "always" if a.always && now >= a.always_not_before => Some("always".to_string()),
                _ => None,
            }
        };

        let Some(res) = result else {
            tracing::debug!(
                "approval {}: refused {} (not an answer this card takes)",
                id,
                decision
            );
            return false;
        };
        if !p.try_set(Some(res)) {
            return false;
        }
        tracing::info!("approval {}: {} from the phone", id, decision);
        true
    }

    pub fn withdraw(
        &self,
        source: &str,
        session: &str,
        tool: Option<&str>,
        detail: Option<&str>,
        except_tool: Option<&str>,
    ) -> usize {
        let items: Vec<Arc<PendingApproval>> = {
            self.pending.lock().unwrap().values().cloned().collect()
        };
        let mut n = 0usize;
        for p in items {
            let a = &p.approval;
            if a.source != source || a.session != session {
                continue;
            }
            if let Some(t) = tool {
                if a.tool != t || a.detail != detail.unwrap_or("") {
                    continue;
                }
            }
            if let Some(ex) = except_tool {
                if a.tool == ex {
                    continue;
                }
            }
            if p.try_set(None) {
                n += 1;
                tracing::info!(
                    "approval {}: answered on the computer, removed from the phone",
                    a.id
                );
            }
        }
        n
    }
}

fn cap_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((idx, _)) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_store() -> (std::path::PathBuf, Arc<ApprovalStore>, Arc<AtomicI64>) {
        let dir = std::env::temp_dir().join(format!("pb_appr_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let push = PushStore::new(dir.join("data.json"));
        let clock = Arc::new(AtomicI64::new(10_000));
        let store = ApprovalStore::with_test_clock(push, clock.clone());
        store.set_phone_connected_for_test(Some(true));
        (dir, store, clock)
    }

    #[tokio::test]
    async fn ask_decide_always_countdown_and_withdraw_work() {
        let (dir, store, clock) = test_store();

        // Permission card with alwaysNotBefore at 15_000
        let mut a = Approval::permission(
            "id1".into(),
            "OpenCode".into(),
            "sess1".into(),
            "proj".into(),
            "/tmp/proj".into(),
            "Run a command".into(),
            "ls -la".into(),
            None,
            10_000,
            60_000,
            true,
        );
        a.always = true;
        a.always_not_before = 15_000;
        a.always_pattern = Some("ls *".into());

        let s2 = store.clone();
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let task = tokio::spawn(async move { s2.ask_async(a, c2).await });

        // Wait until registered in snapshot
        for _ in 0..50 {
            if !store.snapshot().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(store.snapshot().len(), 1);

        // "always" before always_not_before is rejected
        assert!(!store.decide("id1", "always", None));
        clock.store(15_000, Ordering::Release);
        assert!(store.decide("id1", "always", None));
        assert_eq!(task.await.unwrap().as_deref(), Some("always"));

        // Reply card with "skip" settles to None (Done)
        let mut reply = Approval::permission(
            "id2".into(),
            "Claude Code".into(),
            "s2".into(),
            "proj".into(),
            "/tmp".into(),
            "Claude finished: reply".into(),
            "Done.".into(),
            None,
            15_000,
            60_000,
            false,
        );
        reply.kind = "question".into();
        reply.custom = true;
        reply.reply = true;

        let s3 = store.clone();
        let t3 = tokio::spawn(async move { s3.ask_async(reply, CancelToken::new()).await });
        for _ in 0..50 {
            if !store.snapshot().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(store.decide("id2", "skip", None));
        assert_eq!(t3.await.unwrap(), None);

        // Withdraw removes matching card except_tool guard
        let a3 = Approval::permission(
            "id3".into(),
            "Claude Code".into(),
            "s3".into(),
            "proj".into(),
            "/tmp".into(),
            "Run a command".into(),
            "echo hi".into(),
            None,
            15_000,
            60_000,
            true,
        );
        let s4 = store.clone();
        let t4 = tokio::spawn(async move { s4.ask_async(a3, CancelToken::new()).await });
        for _ in 0..50 {
            if !store.snapshot().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            store.withdraw("Claude Code", "s3", Some("Run a command"), Some("echo hi"), None),
            1
        );
        assert_eq!(t4.await.unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn question_choice_matching_and_custom_typing() {
        let (dir, store, _) = test_store();
        let mut q = Approval::permission(
            "q1".into(),
            "Claude Code".into(),
            "s".into(),
            "p".into(),
            "/tmp".into(),
            "Claude has a question".into(),
            "Pick one".into(),
            None,
            10_000,
            60_000,
            false,
        );
        q.kind = "question".into();
        q.custom = true;
        q.options = Some(vec![ApprovalOption {
            value: "optA ".into(),
            label: "optA ".into(),
            description: None,
        }]);

        let s2 = store.clone();
        let t = tokio::spawn(async move { s2.ask_async(q, CancelToken::new()).await });
        for _ in 0..50 {
            if !store.snapshot().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Blank custom is refused
        assert!(!store.decide("q1", "answer", Some("   ")));
        // Exact option match preserves whitespace
        assert!(store.decide("q1", "answer", Some("optA ")));
        assert_eq!(t.await.unwrap().as_deref(), Some("optA "));

        // Custom typed answer capped at 500 chars
        let mut q2 = Approval::permission(
            "q2".into(),
            "Claude Code".into(),
            "s".into(),
            "p".into(),
            "/tmp".into(),
            "Claude has a question".into(),
            "Type".into(),
            None,
            10_000,
            60_000,
            false,
        );
        q2.kind = "question".into();
        q2.custom = true;
        let s3 = store.clone();
        let t2 = tokio::spawn(async move { s3.ask_async(q2, CancelToken::new()).await });
        for _ in 0..50 {
            if !store.snapshot().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let long = format!("  {}  ", "a".repeat(600));
        assert!(store.decide("q2", "answer", Some(&long)));
        assert_eq!(t2.await.unwrap().unwrap().len(), 500);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
