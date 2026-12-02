use chrono::DateTime;
use hyperdeck_core::paths::now_unix_ms;
use hyperdeck_core::push::WakeSignal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Notify;

use crate::tool_process::{find_tool, run_tool};

const GH_QUERY: &str = r#"query {
  viewer {
    login
    pullRequests(states: OPEN, first: 8, orderBy: {field: UPDATED_AT, direction: DESC}) {
      nodes {
        number title isDraft reviewDecision updatedAt
        repository { nameWithOwner }
        commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }
      }
    }
  }
  search(query: "is:pr is:open archived:false review-requested:@me", type: ISSUE, first: 8) {
    nodes {
      ... on PullRequest { number title isDraft updatedAt author { login } repository { nameWithOwner } }
    }
  }
}"#;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GhPr {
    pub repo: String,
    pub number: i32,
    pub title: String,
    pub author: Option<String>,
    pub draft: bool,
    pub review: Option<String>,
    pub ci: Option<String>,
    pub updated: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GhSnapshot {
    pub user: Option<String>,
    pub notifications: usize,
    pub review_requests: Vec<GhPr>,
    pub my_prs: Vec<GhPr>,
    pub updated_at: Option<i64>,
    pub error: Option<String>,
}

pub struct GitHubMonitor {
    snap: RwLock<Option<GhSnapshot>>,
    wake: WakeSignal,
    shutdown: Arc<Notify>,
}

impl GitHubMonitor {
    pub fn new(wake: WakeSignal) -> Arc<Self> {
        Arc::new(Self {
            snap: RwLock::new(None),
            wake,
            shutdown: Arc::new(Notify::new()),
        })
    }

    pub fn stop(&self) {
        self.shutdown.notify_waiters();
    }

    pub fn snapshot(&self) -> Option<GhSnapshot> {
        self.snap.read().unwrap().clone()
    }

    pub fn set_snapshot_for_test(&self, snap: Option<GhSnapshot>) {
        *self.snap.write().unwrap() = snap;
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            tokio::select! {
                _ = self.shutdown.notified() => return,
                _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            }
            loop {
                let wakes = self.wake.count();
                match Self::fetch().await {
                    Ok(snap) => {
                        *self.snap.write().unwrap() = Some(snap);
                    }
                    Err(e) => {
                        tracing::debug!("github: {}", e);
                        let mut guard = self.snap.write().unwrap();
                        let next = match guard.take() {
                            Some(mut prev) => {
                                prev.error = Some(e);
                                prev
                            }
                            None => GhSnapshot {
                                user: None,
                                notifications: 0,
                                review_requests: Vec::new(),
                                my_prs: Vec::new(),
                                updated_at: None,
                                error: Some(e),
                            },
                        };
                        *guard = Some(next);
                    }
                }
                if self.wake.count() != wakes {
                    continue;
                }
                tokio::select! {
                    _ = self.shutdown.notified() => break,
                    _ = self.wake.delay(Duration::from_secs(180)) => {}
                }
            }
        })
    }

    async fn fetch() -> Result<GhSnapshot, String> {
        let gh = find_tool("gh")
            .ok_or_else(|| "gh CLI is not installed".to_string())?;
        let gh_str = gh.to_string_lossy().into_owned();
        let query_arg = format!("query={}", GH_QUERY);
        let gql_out = run_tool(
            &gh_str,
            &["api", "graphql", "-f", &query_arg],
            Duration::from_secs(20),
            None,
            &[],
        )
        .await
        .map_err(|e| e.to_string())?;
        if gql_out.exit_code != 0 {
            let first_line = gql_out
                .error
                .trim()
                .lines()
                .next()
                .unwrap_or("command failed");
            return Err(format!("gh: {}", first_line));
        }

        let notifications = match run_tool(
            &gh_str,
            &["api", "notifications?per_page=50"],
            Duration::from_secs(20),
            None,
            &[],
        )
        .await
        {
            Ok(res) if res.exit_code == 0 => serde_json::from_str::<Value>(&res.output)
                .ok()
                .and_then(|v| v.as_array().map(|a| a.len()))
                .unwrap_or(0),
            _ => 0,
        };

        Self::parse_graphql(&gql_out.output, notifications, now_unix_ms())
    }

    pub fn parse_graphql(
        json: &str,
        notifications: usize,
        updated_at: i64,
    ) -> Result<GhSnapshot, String> {
        let doc: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
        let data = doc.get("data").ok_or_else(|| "missing data".to_string())?;
        let viewer = data
            .get("viewer")
            .ok_or_else(|| "missing viewer".to_string())?;
        let user = viewer
            .get("login")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        let mine = viewer
            .get("pullRequests")
            .and_then(|p| p.get("nodes"))
            .and_then(|v| v.as_array())
            .map(|nodes| {
                nodes
                    .iter()
                    .filter_map(|n| {
                        let ci = n
                            .get("commits")
                            .and_then(|c| c.get("nodes"))
                            .and_then(|v| v.as_array())
                            .and_then(|arr| arr.first())
                            .and_then(|c| c.get("commit"))
                            .and_then(|c| c.get("statusCheckRollup"))
                            .and_then(|r| r.get("state"))
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        let review = n
                            .get("reviewDecision")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        Self::parse_pr(n, None, ci, review)
                    })
                    .collect()
            })
            .unwrap_or_default();

        let reviews = data
            .get("search")
            .and_then(|s| s.get("nodes"))
            .and_then(|v| v.as_array())
            .map(|nodes| {
                nodes
                    .iter()
                    .filter(|n| n.get("number").is_some())
                    .filter_map(|n| {
                        let author = n
                            .get("author")
                            .and_then(|a| a.get("login"))
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        Self::parse_pr(n, author, None, None)
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(GhSnapshot {
            user,
            notifications,
            review_requests: reviews,
            my_prs: mine,
            updated_at: Some(updated_at),
            error: None,
        })
    }

    fn parse_pr(
        n: &Value,
        author: Option<String>,
        ci: Option<String>,
        review: Option<String>,
    ) -> Option<GhPr> {
        let repo = n
            .get("repository")
            .and_then(|r| r.get("nameWithOwner"))
            .and_then(|v| v.as_str())?
            .to_string();
        let number = n.get("number").and_then(|v| v.as_i64())? as i32;
        let title = n
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let draft = n.get("isDraft").and_then(|v| v.as_bool()) == Some(true);
        let updated = n
            .get("updatedAt")
            .and_then(|v| v.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.timestamp_millis())
            .unwrap_or(0);
        Some(GhPr {
            repo,
            number,
            title,
            author,
            draft,
            review,
            ci,
            updated,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_graphql_parses_prs_and_review_requests() {
        let raw = r#"{
            "data": {
                "viewer": {
                    "login": "octocat",
                    "pullRequests": {
                        "nodes": [{
                            "number": 42,
                            "title": "Add Rust agent",
                            "isDraft": false,
                            "reviewDecision": "APPROVED",
                            "updatedAt": "2026-01-02T03:04:05Z",
                            "repository": { "nameWithOwner": "org/repo" },
                            "commits": { "nodes": [{ "commit": { "statusCheckRollup": { "state": "SUCCESS" } } }] }
                        }]
                    }
                },
                "search": {
                    "nodes": [{
                        "number": 99,
                        "title": "Review me",
                        "isDraft": true,
                        "updatedAt": "2026-01-03T00:00:00Z",
                        "author": { "login": "alice" },
                        "repository": { "nameWithOwner": "org/other" }
                    }]
                }
            }
        }"#;
        let snap = GitHubMonitor::parse_graphql(raw, 3, 123456).unwrap();
        assert_eq!(snap.user.as_deref(), Some("octocat"));
        assert_eq!(snap.notifications, 3);
        assert_eq!(snap.my_prs.len(), 1);
        assert_eq!(snap.my_prs[0].ci.as_deref(), Some("SUCCESS"));
        assert_eq!(snap.review_requests.len(), 1);
        assert_eq!(snap.review_requests[0].author.as_deref(), Some("alice"));
        assert!(snap.review_requests[0].draft);
    }
}
