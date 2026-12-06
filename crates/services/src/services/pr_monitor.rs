use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use api_types::{PullRequestStatus, UpdatePullRequestApiRequest, UpsertPullRequestRequest};
use chrono::Utc;
use db::{
    DBService,
    models::{
        merge::MergeStatus,
        pr_discovery::{self, DiscoveredPr, EligibleRepo, RepoDiscovery, RepoLookup},
        pull_request::PullRequest,
        workspace::{Workspace, WorkspaceError},
    },
};
use git_host::{GitHostError, GitHostProvider, GitHostService};
use serde_json::json;
use sqlx::error::Error as SqlxError;
use thiserror::Error;
use tokio::{sync::Notify, time::interval};
use tracing::{debug, error, info, warn};

use crate::services::{
    analytics::AnalyticsContext,
    container::ContainerService,
    github_credentials,
    pr_discovery::{
        DISCOVERY_BATCH, DISCOVERY_INTERVAL, Selection, due_for_discovery, identity,
        select_candidate, unique_identities,
    },
    remote_client::{RemoteClient, RemoteClientError},
    remote_sync,
};

#[derive(Debug, Error)]
enum PrMonitorError {
    #[error(transparent)]
    GitHostError(#[from] GitHostError),
    #[error(transparent)]
    WorkspaceError(#[from] WorkspaceError),
    #[error(transparent)]
    Sqlx(#[from] SqlxError),
}

impl PrMonitorError {
    fn is_environmental(&self) -> bool {
        matches!(
            self,
            PrMonitorError::GitHostError(
                GitHostError::CliNotInstalled { .. } | GitHostError::NotAGitRepository(_)
            )
        )
    }
}

/// Service to monitor PRs and update task status when they are merged
pub struct PrMonitorService<C: ContainerService> {
    db: DBService,
    poll_interval: Duration,
    analytics: Option<AnalyticsContext>,
    container: C,
    remote_client: Option<RemoteClient>,
    sync_notify: Arc<Notify>,
    /// Last discovery lookup per workspace (memory only; rebuilt after restart).
    discovery_checked: Mutex<HashMap<uuid::Uuid, Instant>>,
}

impl<C: ContainerService + Send + Sync + 'static> PrMonitorService<C> {
    pub async fn spawn(
        db: DBService,
        analytics: Option<AnalyticsContext>,
        container: C,
        remote_client: Option<RemoteClient>,
        sync_notify: Arc<Notify>,
    ) -> tokio::task::JoinHandle<()> {
        let service = Self {
            db,
            poll_interval: Duration::from_secs(60),
            analytics,
            container,
            remote_client,
            sync_notify,
            discovery_checked: Mutex::new(HashMap::new()),
        };
        tokio::spawn(async move {
            service.start().await;
        })
    }

    async fn start(&self) {
        info!(
            "Starting PR monitoring service with interval {:?}",
            self.poll_interval
        );

        let mut interval = interval(self.poll_interval);

        loop {
            tokio::select! {
                _ = interval.tick() => {
                    if let Err(e) = self.discover_external_prs().await {
                        error!("Error discovering external PRs: {}", e);
                    }
                    if let Err(e) = self.check_all_open_prs().await {
                        error!("Error checking open PRs: {}", e);
                    }
                }
                _ = self.sync_notify.notified() => {
                    debug!("PR sync triggered externally");
                }
            }
            self.sync_pending_to_remote().await;
            match Workspace::pending_archive_workspaces(&self.db.pool).await {
                Ok(ids) => {
                    for id in ids {
                        // A remote operator may have withdrawn this event while
                        // local activity held it. Never replay stale remote intent.
                        let events = match Workspace::archive_provenance(&self.db.pool, id).await {
                            Ok(events) => events,
                            Err(error) => {
                                warn!(%id, ?error, "Failed to read archive provenance");
                                continue;
                            }
                        };
                        let remote_events: Vec<_> = events
                            .iter()
                            .filter(|event| {
                                !event.acknowledged && is_remote_archive_rule(&event.rule)
                            })
                            .collect();
                        let mut allow_remote_intents = false;
                        if !remote_events.is_empty()
                            && let Some(client) = &self.remote_client
                        {
                            match client.get_workspace_archive_intent(id).await {
                                Ok(current) => {
                                    // Register a replacement before retiring its predecessor,
                                    // so the workspace remains in the durable retry set.
                                    allow_remote_intents = match &current {
                                        Some(event) => match Workspace::record_archive_intent(
                                            &self.db.pool,
                                            id,
                                            &event.trigger_key,
                                            &event.rule,
                                            event.triggered_at,
                                        )
                                        .await
                                        {
                                            Ok(()) => true,
                                            Err(error) => {
                                                warn!(%id, ?error, "Failed to persist replacement archive intent");
                                                false
                                            }
                                        },
                                        None => true,
                                    };
                                    if allow_remote_intents {
                                        let current_key = current
                                            .as_ref()
                                            .map(|event| event.trigger_key.as_str());
                                        for event in remote_events {
                                            if current_key != Some(event.trigger_key.as_str())
                                                && let Err(error) =
                                                    Workspace::acknowledge_archive_intent(
                                                        &self.db.pool,
                                                        id,
                                                        &event.trigger_key,
                                                    )
                                                    .await
                                            {
                                                warn!(%id, ?error, "Failed to withdraw archive intent");
                                                allow_remote_intents = false;
                                            }
                                        }
                                    }
                                }
                                Err(error) => {
                                    warn!(%id, ?error, "Remote archive validation deferred; local intents remain eligible")
                                }
                            }
                        }
                        if let Err(error) = self
                            .container
                            .archive_workspace_with_remote_intents(id, allow_remote_intents)
                            .await
                        {
                            warn!(%id, ?error, "Deferred automatic archive failed");
                        }
                    }
                }
                Err(error) => warn!(?error, "Failed to read deferred archive intents"),
            }
        }
    }

    /// Check all open PRs for updates
    async fn check_all_open_prs(&self) -> Result<(), PrMonitorError> {
        let open_prs = PullRequest::get_open(&self.db.pool).await?;

        if open_prs.is_empty() {
            debug!("No open PRs to check");
            return Ok(());
        }

        info!("Checking {} open PRs", open_prs.len());
        for pr in &open_prs {
            if let Err(e) = self.check_open_pr(pr).await {
                if e.is_environmental() {
                    warn!(
                        "Skipping PR #{} due to environmental error: {}",
                        pr.pr_number, e
                    );
                } else {
                    error!("Error checking PR #{}: {}", pr.pr_number, e);
                }
            }
        }

        Ok(())
    }

    /// Check the status of a single open PR and handle state changes.
    async fn check_open_pr(&self, pr: &PullRequest) -> Result<(), PrMonitorError> {
        let credentials =
            github_credentials::resolve_for_urls(&self.db.pool, [pr.pr_url.as_str()]).await;
        let git_host = GitHostService::from_url_with_credentials(&pr.pr_url, credentials)?;
        let status = git_host.get_pr_status(&pr.pr_url).await?;

        debug!(
            "PR #{} status: {:?} (was open)",
            pr.pr_number, status.status
        );

        if matches!(&status.status, MergeStatus::Open) {
            return Ok(());
        }

        let merged_at = if matches!(&status.status, MergeStatus::Merged) {
            Some(status.merged_at.unwrap_or_else(Utc::now))
        } else {
            None
        };

        PullRequest::update_status(
            &self.db.pool,
            &pr.pr_url,
            &status.status,
            merged_at,
            status.merge_commit_sha.clone(),
        )
        .await?;

        // If this is a workspace PR and it was merged, try to archive
        if matches!(&status.status, MergeStatus::Merged)
            && let Some(workspace_id) = pr.workspace_id
        {
            self.try_archive_workspace(
                workspace_id,
                pr.pr_number,
                &pr.pr_url,
                merged_at.unwrap_or_else(Utc::now),
            )
            .await?;
        }

        info!("PR #{} status changed to {:?}", pr.pr_number, status.status);

        Ok(())
    }

    /// Archive workspace if all its PRs are merged/closed
    async fn try_archive_workspace(
        &self,
        workspace_id: uuid::Uuid,
        pr_number: i64,
        pr_url: &str,
        merged_at: chrono::DateTime<Utc>,
    ) -> Result<(), PrMonitorError> {
        let Some(workspace) = Workspace::find_by_id(&self.db.pool, workspace_id).await? else {
            return Ok(());
        };

        let open_pr_count =
            PullRequest::count_open_for_workspace(&self.db.pool, workspace_id).await?;

        if open_pr_count == 0 {
            Workspace::record_archive_intent(
                &self.db.pool,
                workspace_id,
                &format!("pr:{pr_url}"),
                "pr_merged",
                merged_at,
            )
            .await?;
            self.archive_after_merge(workspace.id, pr_number).await;
        } else {
            info!(
                "PR #{} was merged, leaving workspace {} active with {} open PR(s)",
                pr_number, workspace.id, open_pr_count
            );
        }

        Ok(())
    }

    /// Shared tail once a merge intent is durable: archive and report.
    async fn archive_after_merge(&self, workspace_id: uuid::Uuid, pr_number: i64) {
        info!(
            "PR #{} was merged, archiving workspace {}",
            pr_number, workspace_id
        );
        if let Err(e) = self
            .container
            .archive_workspace_automatically(workspace_id)
            .await
        {
            error!("Failed to archive workspace {}: {}", workspace_id, e);
        }

        if let Some(analytics) = &self.analytics {
            analytics.analytics_service.track_event(
                &analytics.user_id,
                "pr_merged",
                Some(json!({
                    "workspace_id": workspace_id.to_string(),
                })),
            );
        }
    }

    /// Find PRs opened outside the app for active workspaces and track them.
    async fn discover_external_prs(&self) -> Result<(), PrMonitorError> {
        let eligible = pr_discovery::eligible_repos(&self.db.pool).await?;
        if eligible.is_empty() {
            self.discovery_checked.lock().unwrap().clear();
            return Ok(());
        }
        let git = self.container.git();

        // Resolve every repo's identity first so shared identities are never
        // looked up. A repo whose identity cannot be resolved stays `Unknown`.
        let resolved: Vec<Option<ResolvedTarget>> = eligible
            .iter()
            .map(|repo| resolve_target(git, repo))
            .collect();
        let keys: Vec<(String, String)> = resolved
            .iter()
            .map(|t| match t {
                Some(t) => t.identity.clone(),
                None => (String::new(), String::new()),
            })
            .collect();
        let mut usable: HashSet<usize> = unique_identities(&keys).into_iter().collect();
        usable.retain(|i| resolved[*i].is_some());
        for (i, repo) in eligible.iter().enumerate() {
            if resolved[i].is_some() && !usable.contains(&i) {
                warn!(
                    workspace_id = %repo.workspace_id,
                    repo_id = %repo.repo_id,
                    branch = %repo.workspace_branch,
                    "Skipping PR discovery: branch identity is shared by several workspace repos"
                );
            }
        }

        // Due workspaces, least recently checked first, bounded per tick.
        let mut workspace_ids: Vec<uuid::Uuid> = Vec::new();
        for repo in &eligible {
            if !workspace_ids.contains(&repo.workspace_id) {
                workspace_ids.push(repo.workspace_id);
            }
        }
        let due: Vec<uuid::Uuid> = {
            let mut checked = self.discovery_checked.lock().unwrap();
            checked.retain(|id, _| workspace_ids.contains(id));
            let now = Instant::now();
            let due = due_for_discovery(
                &workspace_ids,
                &checked,
                now,
                DISCOVERY_INTERVAL,
                DISCOVERY_BATCH,
            );
            for id in &due {
                checked.insert(*id, now);
            }
            due
        };

        for workspace_id in due {
            if let Err(e) = self
                .discover_workspace(workspace_id, &eligible, &resolved, &usable)
                .await
            {
                if e.is_environmental() {
                    warn!(%workspace_id, "PR discovery skipped: {e}");
                } else {
                    error!(%workspace_id, "PR discovery failed: {e}");
                }
            }
        }
        Ok(())
    }

    async fn discover_workspace(
        &self,
        workspace_id: uuid::Uuid,
        eligible: &[EligibleRepo],
        resolved: &[Option<ResolvedTarget>],
        usable: &HashSet<usize>,
    ) -> Result<(), PrMonitorError> {
        let git = self.container.git();
        let mut items = Vec::new();
        for (i, repo) in eligible.iter().enumerate() {
            if repo.workspace_id != workspace_id {
                continue;
            }
            let mut item = RepoDiscovery {
                repo_id: repo.repo_id,
                target_branch: repo.target_branch.clone(),
                lookup: RepoLookup::Unknown,
            };
            if let (true, Some(target)) = (usable.contains(&i), &resolved[i]) {
                match self.lookup_repo(git, repo, target).await {
                    Ok(lookup) => item.lookup = lookup,
                    Err(e) if e.is_environmental() => warn!(
                        %workspace_id, repo_id = %repo.repo_id,
                        "PR discovery lookup skipped: {e}"
                    ),
                    Err(e) => warn!(
                        %workspace_id, repo_id = %repo.repo_id,
                        "PR discovery lookup failed: {e}"
                    ),
                }
            }
            items.push(item);
        }

        let report = pr_discovery::apply_discoveries(&self.db.pool, workspace_id, &items).await?;
        if report.inserted > 0 {
            info!(%workspace_id, count = report.inserted, "Tracked externally opened PRs");
        }
        if let Some(intent) = report.merge_intents.first() {
            self.archive_after_merge(workspace_id, intent.pr_number)
                .await;
        }
        Ok(())
    }

    async fn lookup_repo(
        &self,
        git: &git::GitService,
        repo: &EligibleRepo,
        target: &ResolvedTarget,
    ) -> Result<RepoLookup, PrMonitorError> {
        let repo_path = std::path::Path::new(&repo.repo_path);
        // Credentials follow the repository's owners, resolved per request.
        let credentials = github_credentials::resolve_for_repo(&self.db.pool, git, repo_path).await;
        let git_host = GitHostService::from_url_with_credentials(&target.lookup_url, credentials)?;
        let discovery = git_host
            .discover_prs_for_branch(repo_path, &target.lookup_url, &repo.workspace_branch)
            .await?;
        let known: HashSet<String> = PullRequest::find_by_workspace_and_repo_id(
            &self.db.pool,
            repo.workspace_id,
            repo.repo_id,
        )
        .await?
        .into_iter()
        .map(|pr| pr.pr_url)
        .collect();
        Ok(
            match select_candidate(
                &discovery,
                &target.head_repo,
                &repo.workspace_branch,
                repo.workspace_created_at,
                &known,
            ) {
                Selection::Attach(candidate) => RepoLookup::Attach(DiscoveredPr {
                    number: candidate.pr.number,
                    url: candidate.pr.url,
                    status: candidate.pr.status,
                    merged_at: candidate.pr.merged_at,
                    merge_commit_sha: candidate.pr.merge_commit_sha,
                }),
                Selection::None => RepoLookup::NoMatch,
                Selection::Ambiguous(n) => {
                    warn!(
                        workspace_id = %repo.workspace_id, repo_id = %repo.repo_id,
                        matches = n,
                        "Several PRs match this workspace branch; not attaching any"
                    );
                    RepoLookup::Unknown
                }
            },
        )
    }

    /// Sync pending PR status changes to remote server.
    async fn sync_pending_to_remote(&self) {
        if let Some(client) = &self.remote_client {
            sync_pending_rows(&self.db.pool, client).await;
        }
    }
}

/// Registers pending rows on the remote. Open and closed rows go before merged
/// rows, and a workspace whose open/closed row could not be synced keeps its
/// merged rows pending, so the remote never sees a merge without its siblings.
async fn sync_pending_rows(pool: &sqlx::SqlitePool, client: &RemoteClient) {
    let mut pending = match PullRequest::get_pending_sync(pool).await {
        Ok(prs) => prs,
        Err(e) => {
            error!("Failed to query pending sync PRs: {}", e);
            return;
        }
    };

    if pending.is_empty() {
        return;
    }

    debug!("Syncing {} pending PRs to remote", pending.len());

    // Stable sort: merged rows last.
    pending.sort_by_key(|pr| matches!(pr.pr_status, MergeStatus::Merged));
    let mut deferred_workspaces = std::collections::HashSet::new();

    for pr in &pending {
        let is_merged = matches!(pr.pr_status, MergeStatus::Merged);
        if is_merged
            && pr
                .workspace_id
                .is_some_and(|id| deferred_workspaces.contains(&id))
        {
            debug!(
                "Deferring merged PR #{} until its sibling PRs reach the remote",
                pr.pr_number
            );
            continue;
        }
        let pr_api_status = match &pr.pr_status {
            MergeStatus::Open => PullRequestStatus::Open,
            MergeStatus::Merged => PullRequestStatus::Merged,
            MergeStatus::Closed => PullRequestStatus::Closed,
            MergeStatus::Unknown => continue,
        };

        let request = UpdatePullRequestApiRequest {
            url: pr.pr_url.clone(),
            status: Some(pr_api_status),
            merged_at: pr.merged_at.map(Some),
            merge_commit_sha: pr.merge_commit_sha.clone().map(Some),
        };

        let mut settled = false;
        match client.update_pull_request(request).await {
            Ok(_) => settled = true,
            Err(RemoteClientError::Http { status: 404, .. }) => {
                if let Some(workspace_id) = pr.workspace_id {
                    let request = UpsertPullRequestRequest {
                        url: pr.pr_url.clone(),
                        number: pr.pr_number as i32,
                        status: pr_api_status,
                        merged_at: pr.merged_at,
                        merge_commit_sha: pr.merge_commit_sha.clone(),
                        target_branch_name: pr.target_branch_name.clone(),
                        local_workspace_id: workspace_id,
                    };
                    match remote_sync::try_sync_pr_to_remote(client, request).await {
                        outcome if outcome.is_settled() => settled = true,
                        remote_sync::SyncOutcome::AuthRequired => {
                            debug!("PR sync sweep stopped: not authenticated");
                            return;
                        }
                        _ => {}
                    }
                } else {
                    warn!(
                        "PR #{} not found on remote and has no workspace, removing local record",
                        pr.pr_number
                    );
                    if let Err(e) = PullRequest::delete(pool, &pr.id).await {
                        error!("Failed to delete orphaned local PR: {}", e);
                    }
                    continue;
                }
            }
            Err(RemoteClientError::Auth) => {
                debug!("PR sync sweep stopped: not authenticated");
                return;
            }
            Err(e) => {
                error!(
                    "Failed to sync PR #{} status to remote: {}",
                    pr.pr_number, e
                );
            }
        }

        if settled {
            if let Err(e) = PullRequest::mark_synced(pool, &pr.id).await {
                error!("Failed to mark PR #{} as synced: {}", pr.pr_number, e);
            }
        } else if !is_merged && let Some(id) = pr.workspace_id {
            deferred_workspaces.insert(id);
        }
    }
}

/// Remote identity of one workspace repo: where to look, and which head
/// repository a matching PR must come from.
struct ResolvedTarget {
    lookup_url: String,
    /// `owner/name` of the workspace branch's push remote.
    head_repo: String,
    /// `(base owner/repo lowercased, branch)`.
    identity: (String, String),
}

fn resolve_target(git: &git::GitService, repo: &EligibleRepo) -> Option<ResolvedTarget> {
    let path = std::path::Path::new(&repo.repo_path);
    let lookup = git
        .resolve_remote_for_branch(path, &repo.target_branch)
        .ok()?;
    let push = git
        .resolve_remote_for_branch(path, &repo.workspace_branch)
        .ok()?;
    let base = utils::github_credentials::parse_github_repo(&lookup.url)?;
    let head = utils::github_credentials::parse_github_repo(&push.url)?;
    Some(ResolvedTarget {
        identity: identity(&base.owner, &base.repo, &repo.workspace_branch),
        head_repo: format!("{}/{}", head.owner, head.repo),
        lookup_url: lookup.url,
    })
}

fn is_remote_archive_rule(rule: &str) -> bool {
    rule.starts_with("issue_") || rule.starts_with("remote_") || rule == "legacy_remote_archive"
}

#[cfg(test)]
mod archive_rule_tests {
    #[test]
    fn only_remote_events_need_remote_revalidation() {
        for rule in [
            "issue_done",
            "issue_cancelled",
            "remote_archive",
            "legacy_remote_archive",
        ] {
            assert!(super::is_remote_archive_rule(rule));
        }
        for rule in [
            "pr_merged",
            "local_merge",
            "manual_archive",
            "legacy_archive_unknown",
        ] {
            assert!(!super::is_remote_archive_rule(rule));
        }
    }
}

#[cfg(test)]
mod sweep_tests {
    use std::sync::{Arc, Mutex};

    use db::models::{merge::MergeStatus, pull_request::PullRequest};
    use sqlx::SqlitePool;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use uuid::Uuid;

    use super::sync_pending_rows;
    use crate::services::{
        auth::AuthContext, oauth_credentials::OAuthCredentials, remote_client::RemoteClient,
    };

    type Log = Arc<Mutex<Vec<String>>>;

    /// Serves forever; `respond(method, path)` picks the status code.
    async fn fake_remote(
        respond: impl Fn(&str, &str) -> u16 + Send + Sync + 'static,
    ) -> (String, Log) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let log: Log = Arc::default();
        let seen = log.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buf = [0; 4096];
                loop {
                    let n = stream.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..end]).to_string();
                        let len = headers
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if request.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                let text = String::from_utf8_lossy(&request).to_string();
                let mut parts = text.split_whitespace();
                let (method, path) = (
                    parts.next().unwrap_or("").to_string(),
                    parts.next().unwrap_or("").to_string(),
                );
                let body = text.split_once("\r\n\r\n").map(|x| x.1).unwrap_or("");
                seen.lock().unwrap().push(format!("{method} {path} {body}"));
                let status = respond(&method, &path);
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            }
        });
        (format!("http://{address}"), log)
    }

    fn client(url: &str) -> (RemoteClient, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let auth = AuthContext::new(
            Arc::new(OAuthCredentials::new(dir.path().join("credentials"))),
            Default::default(),
        );
        (RemoteClient::new(url, auth, true).unwrap(), dir)
    }

    async fn pool() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        pool
    }

    async fn row(pool: &SqlitePool, ws: Uuid, n: i64, status: MergeStatus) -> PullRequest {
        let repo = Uuid::new_v4();
        let url = format!("https://github.com/o/r/pull/{n}");
        let pr = PullRequest::create_for_workspace(pool, ws, repo, "main", n, &url)
            .await
            .unwrap();
        PullRequest::update_status(pool, &url, &status, None, None)
            .await
            .unwrap();
        pr
    }

    async fn pending(pool: &SqlitePool) -> usize {
        PullRequest::get_pending_sync(pool).await.unwrap().len()
    }

    #[tokio::test]
    async fn failed_first_upsert_stays_pending_then_settles() {
        let pool = pool().await;
        let ws = Uuid::new_v4();
        row(&pool, ws, 1, MergeStatus::Open).await;
        let put_status = Arc::new(std::sync::atomic::AtomicU16::new(500));
        let ps = put_status.clone();
        let (url, _log) = fake_remote(move |method, _| match method {
            "PATCH" => 404,
            "PUT" => ps.load(std::sync::atomic::Ordering::SeqCst),
            _ => 200, // HEAD workspace exists
        })
        .await;
        let (client, _dir) = client(&url);
        sync_pending_rows(&pool, &client).await;
        assert_eq!(pending(&pool).await, 1, "a 500 upsert must stay pending");
        put_status.store(200, std::sync::atomic::Ordering::SeqCst);
        sync_pending_rows(&pool, &client).await;
        assert_eq!(pending(&pool).await, 0);
    }

    #[tokio::test]
    async fn workspace_absent_on_remote_is_marked_synced() {
        let pool = pool().await;
        row(&pool, Uuid::new_v4(), 2, MergeStatus::Open).await;
        let (url, _log) = fake_remote(|method, _| {
            if method == "PATCH" || method == "HEAD" {
                404
            } else {
                200
            }
        })
        .await;
        let (client, _dir) = client(&url);
        sync_pending_rows(&pool, &client).await;
        assert_eq!(pending(&pool).await, 0);
    }

    #[tokio::test]
    async fn merged_row_waits_for_failed_sibling() {
        let pool = pool().await;
        let ws = Uuid::new_v4();
        row(&pool, ws, 3, MergeStatus::Merged).await;
        row(&pool, ws, 4, MergeStatus::Open).await;
        let (url, log) = fake_remote(|method, _| if method == "PATCH" { 500 } else { 200 }).await;
        let (client, _dir) = client(&url);
        sync_pending_rows(&pool, &client).await;
        assert_eq!(pending(&pool).await, 2);
        let log = log.lock().unwrap();
        assert!(
            log.iter().all(|l| !l.contains("pull/3")),
            "merged row must not be sent: {log:?}"
        );
        assert!(log.iter().any(|l| l.contains("pull/4")));
    }

    #[tokio::test]
    async fn open_rows_are_sent_before_merged_rows() {
        let pool = pool().await;
        let ws = Uuid::new_v4();
        row(&pool, ws, 5, MergeStatus::Merged).await;
        row(&pool, ws, 6, MergeStatus::Open).await;
        let (url, log) = fake_remote(|method, _| if method == "PATCH" { 404 } else { 200 }).await;
        let (client, _dir) = client(&url);
        sync_pending_rows(&pool, &client).await;
        assert_eq!(pending(&pool).await, 0);
        let log = log.lock().unwrap();
        let open = log.iter().position(|l| l.contains("pull/6")).unwrap();
        let merged = log.iter().position(|l| l.contains("pull/5")).unwrap();
        assert!(open < merged, "{log:?}");
    }
}
