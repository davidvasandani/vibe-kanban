//! Release-gated Done.
//!
//! An issue whose pull requests target the repository this deployment is
//! released from reaches Done when a *live* release contains every such PR,
//! not when the PRs merge. This task is the "live" signal:
//!
//! 1. At startup it reads the running binary's own `release.json` (the
//!    immutable `build-<id>/release.json` next to `build-<id>/bin/remote`) and
//!    marks that repository as gated (`release_tracked_repositories`). Without
//!    an identity it clears the table, so gating is off and merges complete
//!    issues as before.
//! 2. It waits a settle period longer than the deployer's health gate. A
//!    release that is rolled back is restarted before then and never marks
//!    anything released.
//! 3. Then, every poll interval, it checks each merged-but-unreleased PR of
//!    that repository against GitHub compare (merge commit is an ancestor of
//!    the release commit), records it in `pull_request_releases`, and
//!    re-runs the merge rule for its issues in the same transaction, which
//!    moves them to Done and archives their workspaces.

pub mod identity;

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    time::{Duration, Instant},
};

use serde_json::Value;
use sqlx::PgPool;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use uuid::Uuid;

use self::identity::{
    ReleaseIdentity, compare_status_includes, github_pr_number_from_url, is_full_sha,
};
use crate::db::{issues::IssueRepository, releases::ReleaseRepository};

const DEFAULT_SETTLE: Duration = Duration::from_secs(600);
const DEFAULT_POLL: Duration = Duration::from_secs(300);
const DEFAULT_API_BASE: &str = "https://api.github.com";

#[derive(Debug, Clone)]
pub struct ReleaseTrackingConfig {
    pub enabled: bool,
    pub manifest_path: Option<PathBuf>,
    pub repository_override: Option<String>,
    pub sha_override: Option<String>,
    pub settle: Duration,
    pub poll: Duration,
    pub github_token: Option<String>,
    pub github_api_base: String,
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_secs(key: &str, default: Duration) -> Duration {
    env_nonempty(key)
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(default)
}

/// `build-<id>/bin/remote` → `build-<id>/release.json`. `current_exe` is
/// canonicalized so the `current` symlink resolves to this process's own
/// release, not whatever `current` points at later.
fn default_manifest_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    Some(exe.parent()?.parent()?.join("release.json"))
}

impl ReleaseTrackingConfig {
    pub fn from_env() -> Self {
        let enabled = !matches!(
            env_nonempty("VK_RELEASE_TRACKING")
                .map(|v| v.to_ascii_lowercase())
                .as_deref(),
            Some("0" | "false" | "off" | "no")
        );
        Self {
            enabled,
            manifest_path: env_nonempty("VK_RELEASE_MANIFEST")
                .map(PathBuf::from)
                .or_else(default_manifest_path),
            repository_override: env_nonempty("VK_RELEASE_REPOSITORY"),
            sha_override: env_nonempty("VK_RELEASE_SHA"),
            settle: env_secs("VK_RELEASE_SETTLE_SECS", DEFAULT_SETTLE),
            poll: env_secs("VK_RELEASE_POLL_SECS", DEFAULT_POLL).max(Duration::from_secs(10)),
            github_token: env_nonempty("VK_RELEASE_GITHUB_TOKEN"),
            github_api_base: env_nonempty("VK_RELEASE_GITHUB_API_BASE")
                .unwrap_or_else(|| DEFAULT_API_BASE.to_string())
                .trim_end_matches('/')
                .to_string(),
        }
    }

    /// The release identity, or `None` when tracking is disabled or the
    /// identity is missing/partial.
    pub fn identity(&self) -> Option<ReleaseIdentity> {
        if !self.enabled {
            return None;
        }
        let manifest: Option<Value> = self
            .manifest_path
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|raw| serde_json::from_str(&raw).ok());
        ReleaseIdentity::resolve(
            self.repository_override.as_deref(),
            self.sha_override.as_deref(),
            manifest.as_ref(),
        )
    }
}

/// Start release tracking. Call once during server startup, **before** the
/// server accepts requests: registration (or clearing) of the tracked
/// repository is awaited here, so no PR merge can be judged against a stale
/// table. A write that keeps failing is a startup error rather than a server
/// that silently gates (or fails to gate) with nothing to release. Settling
/// and polling then run in the background.
pub async fn start_release_tracking(
    pool: PgPool,
    http: reqwest::Client,
) -> Result<Option<JoinHandle<()>>, ReleaseTrackingError> {
    let config = ReleaseTrackingConfig::from_env();
    let identity = config.identity();
    with_startup_retry(|| async {
        match &identity {
            Some(identity) => register(&pool, identity).await,
            None => ReleaseRepository::clear_tracked(&pool)
                .await
                .map(|_| ())
                .map_err(Into::into),
        }
    })
    .await?;

    let Some(identity) = identity else {
        info!(
            enabled = config.enabled,
            manifest = ?config.manifest_path,
            "Release tracking off: no release identity; merged PRs complete issues directly"
        );
        return Ok(None);
    };
    info!(
        repository = %identity.repository,
        sha = %identity.sha,
        settle_secs = config.settle.as_secs(),
        "Release tracking: waiting for release to settle before marking PRs released"
    );

    Ok(Some(tokio::spawn(async move {
        tokio::time::sleep(config.settle).await;
        if !mark_live_with_retry(&pool, &identity, config.poll).await {
            return;
        }

        let github = GitHubCompare {
            http,
            api_base: config.github_api_base.clone(),
            token: config.github_token.clone(),
        };
        let mut memo = PassMemo::default();
        loop {
            match run_pass(&pool, &github, &identity, &mut memo).await {
                Ok(0) => debug!("release tracking: nothing newly released"),
                Ok(count) => info!(count, sha = %identity.sha, "release tracking: PRs released"),
                Err(error) => warn!(?error, "release tracking: pass failed"),
            }
            tokio::time::sleep(config.poll).await;
        }
    })))
}

async fn with_startup_retry<F, Fut>(mut attempt: F) -> Result<(), ReleaseTrackingError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), ReleaseTrackingError>>,
{
    let mut delay = Duration::from_millis(500);
    for remaining in (0..5).rev() {
        match attempt().await {
            Ok(()) => return Ok(()),
            Err(error) if remaining > 0 => {
                warn!(
                    ?error,
                    retry_ms = delay.as_millis() as u64,
                    "release tracking: startup write failed"
                );
                tokio::time::sleep(delay).await;
                delay *= 2;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("the last attempt returns")
}

/// Mark the release live, retrying transient database errors with capped
/// backoff. Returns false only when a newer release has taken over the row.
async fn mark_live_with_retry(pool: &PgPool, identity: &ReleaseIdentity, cap: Duration) -> bool {
    let mut backoff = Duration::from_secs(5);
    loop {
        match ReleaseRepository::mark_live(pool, &identity.repository, &identity.sha).await {
            Ok(true) => {
                info!(sha = %identity.sha, "Release tracking: release is live");
                return true;
            }
            Ok(false) => {
                info!(sha = %identity.sha, "Release tracking: superseded before going live");
                return false;
            }
            Err(error) => {
                warn!(
                    ?error,
                    retry_secs = backoff.as_secs(),
                    "release tracking: failed to mark release live"
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(cap);
            }
        }
    }
}

async fn register(pool: &PgPool, identity: &ReleaseIdentity) -> Result<(), ReleaseTrackingError> {
    let mut tx = pool.begin().await?;
    ReleaseRepository::replace_tracked(&mut tx, &identity.repository, &identity.sha).await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum ReleaseTrackingError {
    #[error(transparent)]
    Release(#[from] crate::db::releases::ReleaseError),
    #[error(transparent)]
    Issue(#[from] crate::db::issues::IssueError),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("github: {0}")]
    GitHub(String),
    #[error("github rate limit reached")]
    RateLimited,
}

/// What earlier passes learned, so the GitHub quota goes to PRs that can
/// still change state.
#[derive(Default)]
struct PassMemo {
    /// (PR, compared merge sha) found not contained in this release. The
    /// release sha is fixed for the process, so that answer is final unless
    /// the PR's merge sha is corrected, which changes the key.
    not_in_release: HashSet<(Uuid, String)>,
    /// PRs whose lookup failed or whose commit GitHub did not know; retried
    /// after `DEFER` so they cannot starve the PRs behind them.
    retry_after: HashMap<Uuid, Instant>,
    /// Merge shas fetched from GitHub for PRs stored without one.
    resolved_sha: HashMap<Uuid, String>,
}

const DEFER: Duration = Duration::from_secs(30 * 60);

impl PassMemo {
    fn defer(&mut self, id: Uuid) {
        self.retry_after.insert(id, Instant::now() + DEFER);
    }
}

/// One pass: verify every pending PR, record and apply the released ones.
/// A failure on one PR is logged and retried next pass; it never aborts the
/// others.
///
/// Pending PRs are checked newest first, since those are the ones a fresh
/// release is likely to contain.
async fn run_pass(
    pool: &PgPool,
    github: &GitHubCompare,
    identity: &ReleaseIdentity,
    memo: &mut PassMemo,
) -> Result<usize, ReleaseTrackingError> {
    let pending = ReleaseRepository::list_unreleased_merged(pool, &identity.repository).await?;
    let now = Instant::now();
    memo.retry_after.retain(|_, at| *at > now);
    let pending: Vec<_> = pending
        .into_iter()
        .filter(|pr| !memo.retry_after.contains_key(&pr.id))
        .filter(|pr| {
            pr.merge_commit_sha
                .as_ref()
                .is_none_or(|sha| !memo.not_in_release.contains(&(pr.id, sha.clone())))
        })
        .collect();
    let mut released = 0;
    for pr in pending {
        let stored = pr
            .merge_commit_sha
            .clone()
            // Only a full commit sha is evidence; compare would also accept a
            // branch or tag name. Anything else is resolved from the PR.
            .map(|sha| sha.trim().to_ascii_lowercase())
            .filter(|sha| is_full_sha(sha))
            .or_else(|| memo.resolved_sha.get(&pr.id).cloned());
        let merge_sha = match stored {
            Some(sha) => sha,
            // The URL is what matched the tracked repository, so it, not the
            // separately stored number, identifies the PR to look up.
            None => match github
                .merge_commit_sha(
                    &identity.repository,
                    github_pr_number_from_url(&pr.url).unwrap_or(i64::from(pr.number)),
                )
                .await
            {
                Ok(Some(sha)) if is_full_sha(&sha) => {
                    let sha = sha.to_ascii_lowercase();
                    memo.resolved_sha.insert(pr.id, sha.clone());
                    sha
                }
                Ok(Some(_)) => {
                    memo.defer(pr.id);
                    continue;
                }
                Ok(None) => {
                    debug!(url = %pr.url, "release tracking: merge commit not known yet");
                    memo.defer(pr.id);
                    continue;
                }
                Err(ReleaseTrackingError::RateLimited) => {
                    warn!("release tracking: GitHub rate limit reached; resuming next pass");
                    break;
                }
                Err(error) => {
                    warn!(url = %pr.url, %error, "release tracking: PR lookup failed");
                    memo.defer(pr.id);
                    continue;
                }
            },
        };
        if memo.not_in_release.contains(&(pr.id, merge_sha.clone())) {
            continue;
        }
        match github
            .contains(&identity.repository, &merge_sha, &identity.sha)
            .await
        {
            Ok(Some(true)) => {
                match apply_release(pool, pr.id, &identity.sha, Some(&merge_sha)).await {
                    Ok(_) => released += 1,
                    Err(error) => warn!(url = %pr.url, ?error, "release tracking: apply failed"),
                }
            }
            Ok(Some(false)) => {
                debug!(url = %pr.url, "release tracking: not in this release");
                memo.not_in_release.insert((pr.id, merge_sha));
            }
            Ok(None) => {
                debug!(url = %pr.url, "release tracking: commit unknown to GitHub");
                memo.defer(pr.id);
            }
            Err(ReleaseTrackingError::RateLimited) => {
                warn!("release tracking: GitHub rate limit reached; resuming next pass");
                break;
            }
            Err(error) => {
                warn!(url = %pr.url, %error, "release tracking: compare failed");
                memo.defer(pr.id);
            }
        }
    }
    // Sweep every held issue, not only those linked to PRs released in this
    // pass: a PR can be linked to an issue concurrently with its release
    // being recorded, and then neither side completes that issue.
    for issue_id in ReleaseRepository::held_issue_ids(pool).await? {
        if let Err(error) = complete_held_issue(pool, issue_id).await {
            warn!(%issue_id, ?error, "release tracking: held issue re-check failed");
        }
    }
    Ok(released)
}

/// Record that `release_sha` contains the PR, then re-evaluate its held
/// issues one transaction each. One issue lock per transaction means this
/// can never form a lock cycle with a PR update locking several issues; a
/// crash between the steps is covered by the held-issue sweep, because holds
/// persist until an issue is decided. Returns the issues re-evaluated.
pub async fn apply_release(
    pool: &PgPool,
    pull_request_id: Uuid,
    release_sha: &str,
    verified_merge_sha: Option<&str>,
) -> Result<Vec<Uuid>, ReleaseTrackingError> {
    if !ReleaseRepository::mark_released(pool, pull_request_id, release_sha, verified_merge_sha)
        .await?
    {
        return Ok(Vec::new());
    }
    let issues = ReleaseRepository::issue_ids_for_pull_request(pool, pull_request_id).await?;
    for issue_id in &issues {
        complete_held_issue(pool, *issue_id).await?;
    }
    Ok(issues)
}

async fn complete_held_issue(pool: &PgPool, issue_id: Uuid) -> Result<(), ReleaseTrackingError> {
    let mut tx = pool.begin().await?;
    IssueRepository::sync_status_after_release(&mut tx, issue_id).await?;
    tx.commit().await?;
    Ok(())
}

struct GitHubCompare {
    http: reqwest::Client,
    api_base: String,
    token: Option<String>,
}

impl GitHubCompare {
    async fn get_json(&self, url: &str) -> Result<Option<Value>, ReleaseTrackingError> {
        let mut request = self
            .http
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let response = request
            .send()
            .await
            .map_err(|e| ReleaseTrackingError::GitHub(e.to_string()))?;
        let status = response.status();
        // 404: unknown commit or PR. Not an error worth retrying loudly, and
        // never evidence of containment.
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        // 403 is also a permission failure; only a 429 or an exhausted
        // quota header stops the pass, anything else defers just this PR.
        let quota_exhausted = response
            .headers()
            .get("x-ratelimit-remaining")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim() == "0");
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || (status == reqwest::StatusCode::FORBIDDEN && quota_exhausted)
        {
            return Err(ReleaseTrackingError::RateLimited);
        }
        if !status.is_success() {
            return Err(ReleaseTrackingError::GitHub(format!(
                "HTTP {status} for {url}"
            )));
        }
        response
            .json::<Value>()
            .await
            .map(Some)
            .map_err(|e| ReleaseTrackingError::GitHub(e.to_string()))
    }

    /// The merge commit of a merged PR; `None` unless GitHub reports the PR
    /// as merged.
    async fn merge_commit_sha(
        &self,
        repository: &str,
        number: i64,
    ) -> Result<Option<String>, ReleaseTrackingError> {
        let url = format!("{}/repos/{repository}/pulls/{number}", self.api_base);
        Ok(self.get_json(&url).await?.and_then(|body| {
            if body.get("merged").and_then(Value::as_bool) != Some(true) {
                return None;
            }
            body.get("merge_commit_sha")
                .and_then(Value::as_str)
                .map(str::to_string)
        }))
    }

    /// Is `merge_sha` the release commit or one of its ancestors? `None`
    /// when GitHub does not know the commit (404): not evidence either way.
    async fn contains(
        &self,
        repository: &str,
        merge_sha: &str,
        release_sha: &str,
    ) -> Result<Option<bool>, ReleaseTrackingError> {
        let url = format!(
            "{}/repos/{repository}/compare/{merge_sha}...{release_sha}?per_page=1",
            self.api_base
        );
        Ok(self.get_json(&url).await?.map(|body| {
            body.get("status")
                .and_then(Value::as_str)
                .is_some_and(compare_status_includes)
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(manifest: Option<PathBuf>, enabled: bool) -> ReleaseTrackingConfig {
        ReleaseTrackingConfig {
            enabled,
            manifest_path: manifest,
            repository_override: None,
            sha_override: None,
            settle: DEFAULT_SETTLE,
            poll: DEFAULT_POLL,
            github_token: None,
            github_api_base: DEFAULT_API_BASE.into(),
        }
    }

    #[test]
    fn identity_from_manifest_file_and_disable_switch() {
        let dir = std::env::temp_dir().join(format!("vk-release-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("release.json");
        std::fs::write(
            &path,
            r#"{"sha":"6968dda71ebf9f2e091d23844e5f2cfab288c616","build_id":"x",
                "run_url":"https://github.com/davidvasandani/vibe-kanban/actions/runs/1"}"#,
        )
        .unwrap();

        let identity = config(Some(path.clone()), true).identity().unwrap();
        assert_eq!(identity.repository, "davidvasandani/vibe-kanban");
        // Disabled tracking ignores a valid manifest.
        assert_eq!(config(Some(path), false).identity(), None);
        // Missing manifest (e.g. `cargo run`) means no tracking.
        assert_eq!(config(Some(dir.join("absent.json")), true).identity(), None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
