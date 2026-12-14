//! Read-only App for the colocated PR monitor. It has no review organization,
//! callback, comment permissions or dependency on the review database.
use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

use axum::http::{HeaderMap, StatusCode};
use chrono::Utc;
use secrecy::ExposeSecret;
use serde::Deserialize;
use serde_json::Value;
use tokio::{
    fs,
    sync::{Mutex, Notify},
};
use tracing::{info, warn};
use utils::pr_webhook::Feed;
use uuid::Uuid;

use super::{GitHubAppService, verify_webhook_signature};

#[derive(Deserialize)]
pub(super) struct Installation {
    pub id: i64,
    account: super::service::InstallationAccount,
    suspended_at: Option<String>,
    repository_selection: String,
    permissions: HashMap<String, String>,
    events: Vec<String>,
}

// A personally owned App must allow installation by other accounts for org
// coverage. Do not enumerate repositories or forward events for other tenants.
fn allowed(owner: &str) -> bool {
    std::env::var("VK_PR_WEBHOOK_OWNERS").is_ok_and(|owners| {
        owners
            .split(',')
            .any(|item| !owner.is_empty() && item.trim().eq_ignore_ascii_case(owner))
    })
}

impl Installation {
    pub fn allowed_owner(&self) -> bool {
        allowed(&self.account.login)
    }

    pub fn covers_prs(&self) -> bool {
        self.suspended_at.is_none()
            && self.repository_selection == "selected"
            && self
                .permissions
                .get("pull_requests")
                .is_some_and(|p| p == "read")
            && self.permissions.iter().all(|(name, level)| {
                matches!(name.as_str(), "pull_requests" | "metadata") && level == "read"
            })
            && self.events.iter().any(|e| e == "pull_request")
    }
}

pub(crate) struct Monitor {
    path: PathBuf,
    app: Arc<GitHubAppService>,
    feed: Mutex<Feed>,
    refresh: Notify,
}

enum Event {
    Refresh,
    Check(Uuid, String),
    Ignore,
}

fn event(secret: &[u8], headers: &HeaderMap, body: &[u8]) -> Result<Event, StatusCode> {
    let header = |name: &'static str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
    };
    if secret.is_empty() || !verify_webhook_signature(secret, header("x-hub-signature-256"), body) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    match header("x-github-event") {
        "installation" | "installation_repositories" => {
            let data: Value = serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)?;
            Ok(
                if data
                    .pointer("/installation/account/login")
                    .and_then(Value::as_str)
                    .is_some_and(allowed)
                {
                    Event::Refresh
                } else {
                    Event::Ignore
                },
            )
        }
        "pull_request" => {
            let data: Value = serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)?;
            match data["action"].as_str() {
                Some("closed" | "reopened") => (),
                Some("edited") if data.pointer("/changes/base/ref").is_some() => (),
                _ => return Ok(Event::Ignore),
            }
            let id = header("x-github-delivery")
                .parse()
                .map_err(|_| StatusCode::BAD_REQUEST)?;
            let url = data["pull_request"]["html_url"]
                .as_str()
                .filter(|s| s.starts_with("https://github.com/") && s.len() <= 512)
                .ok_or(StatusCode::BAD_REQUEST)?;
            Ok(Event::Check(id, url.to_owned()))
        }
        _ => Ok(Event::Ignore),
    }
}

impl Monitor {
    pub fn start(path: PathBuf, app: Arc<GitHubAppService>) -> Arc<Self> {
        // Preserve the replay window on service restarts, never revive stale coverage.
        let mut feed = Feed::default();
        if let Ok(bytes) = std::fs::read(&path)
            && let Ok(previous) = serde_json::from_slice::<Feed>(&bytes)
        {
            feed.deliveries = previous.deliveries;
            feed.repositories = previous.repositories;
        }
        let monitor = Arc::new(Self {
            path,
            app,
            feed: Mutex::new(feed),
            refresh: Notify::new(),
        });
        tokio::spawn(monitor.clone().run());
        monitor
    }

    async fn run(self: Arc<Self>) {
        loop {
            // Do network I/O outside the feed lock. A change during a scan
            // leaves a Notify permit for another complete scan.
            let inventory =
                tokio::time::timeout(Duration::from_secs(90), self.app.covered_repositories())
                    .await;
            {
                let mut feed = self.feed.lock().await;
                match inventory {
                    Ok(Ok(repos)) => {
                        info!(repositories = repos.len(), "Refreshed PR webhook coverage");
                        feed.repositories = repos;
                        feed.refreshed_at = Some(Utc::now());
                    }
                    _ => {
                        warn!("GitHub App inventory failed, reverting to tiered PR polling");
                        // Keep the safety checks for closed and archived rows.
                        // Stale inventory can never slow the activity tiers.
                        feed.refreshed_at = None;
                    }
                }
                if let Err(error) = self.publish(&feed).await {
                    warn!(%error,"Cannot publish PR webhook coverage");
                }
            }
            tokio::select! {
                _ = self.refresh.notified() => (),
                _ = tokio::time::sleep(Duration::from_secs(600)) => (),
            }
        }
    }

    // One writer under the feed mutex. Readers always get a complete snapshot.
    async fn publish(&self, feed: &Feed) -> std::io::Result<()> {
        let temp = self.path.with_extension("tmp");
        fs::write(&temp, serde_json::to_vec(feed)?).await?;
        fs::rename(temp, &self.path).await
    }

    pub async fn receive(&self, headers: &HeaderMap, body: &[u8]) -> StatusCode {
        match event(
            self.app.webhook_secret().expose_secret().as_bytes(),
            headers,
            body,
        ) {
            Err(status) => return status,
            Ok(Event::Refresh) => self.refresh.notify_one(),
            Ok(Event::Check(id, url)) => {
                if !url
                    .trim_start_matches("https://github.com/")
                    .split('/')
                    .next()
                    .is_some_and(allowed)
                {
                    return StatusCode::OK;
                }
                let mut feed = self.feed.lock().await;
                let mut next = feed.clone();
                if next.record(id, url) {
                    if let Err(error) = self.publish(&next).await {
                        warn!(%error,"Cannot publish GitHub PR notification");
                        return StatusCode::SERVICE_UNAVAILABLE;
                    }
                    *feed = next;
                }
            }
            Ok(Event::Ignore) => (),
        }
        StatusCode::OK
    }
}

#[cfg(test)]
mod tests {
    use hmac::{Hmac, Mac};
    use serde_json::json;
    use sha2::Sha256;

    use super::*;

    #[test]
    fn verifies_before_parsing_and_filters_actions() {
        let mut headers = HeaderMap::new();
        assert!(matches!(
            event(b"key", &headers, b"invalid"),
            Err(StatusCode::UNAUTHORIZED)
        ));
        assert!(matches!(
            event(b"", &headers, b"{}"),
            Err(StatusCode::UNAUTHORIZED)
        ));
        headers.insert("x-github-event", "pull_request".parse().unwrap());
        let id = Uuid::new_v4();
        headers.insert("x-github-delivery", id.to_string().parse().unwrap());
        for (action, changes, expected) in [
            ("closed", json!({}), true),
            ("reopened", json!({}), true),
            ("edited", json!({"base":{"ref":{"from":"main"}}}), true),
            ("edited", json!({"title":{"from":"a"}}), false),
            ("opened", json!({}), false),
        ] {
            let body = json!({
                "action":action, "changes":changes,
                "pull_request":{"html_url":"https://github.com/o/r/pull/1"}
            })
            .to_string();
            let mut mac = Hmac::<Sha256>::new_from_slice(b"key").unwrap();
            mac.update(body.as_bytes());
            headers.insert(
                "x-hub-signature-256",
                format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
                    .parse()
                    .unwrap(),
            );
            assert!(matches!(
                event(b"key", &headers, b"{}"),
                Err(StatusCode::UNAUTHORIZED)
            ));
            assert_eq!(
                matches!(event(b"key",&headers,body.as_bytes()),Ok(Event::Check(actual,_)) if actual==id),
                expected
            );
        }
    }

    #[test]
    fn requires_active_selected_installation_with_pr_events() {
        let mut i: Installation = serde_json::from_value(json!({
            "id": 1, "account": {"id": 42, "login": "o", "type":"Organization"},
            "repository_selection": "selected", "permissions": {"pull_requests":"read"},
            "events":["pull_request"]
        }))
        .unwrap();
        assert!(i.covers_prs());
        i.suspended_at = Some("now".into());
        assert!(!i.covers_prs());
        i.suspended_at = None;
        i.events.clear();
        assert!(!i.covers_prs());
    }
}
