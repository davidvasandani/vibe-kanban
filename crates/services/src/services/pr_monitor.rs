use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use api_types::{PullRequestStatus, UpdatePullRequestApiRequest, UpsertPullRequestRequest};
use chrono::Utc;
use db::{
    DBService,
    models::{
        merge::MergeStatus,
        pr_discovery::{self, EligibleRepo, RepoDiscovery, RepoLookup},
        pull_request::{OpenPullRequest, PullRequest},
        workspace::{Workspace, WorkspaceError},
    },
};
use futures::future;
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
        DISCOVERY_BATCH, DISCOVERY_CONCURRENCY, DISCOVERY_INTERVAL, DISCOVERY_LOOKUP_TIMEOUT,
        Historical, Resolution, ResolvedTarget, Selection, attachable, due_for_discovery,
        lookup_from_selection, resolve_target, select_candidate,
    },
    pr_poll::{self, Admit, AuthNegativeCache, PollTier, RateBudget},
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

/// How soon a PR whose check failed (transiently) is tried again, at the
/// earliest; the slow tiers do not wait out their whole interval for it.
const FAILED_CHECK_RETRY: Duration = Duration::from_secs(5 * 60);

/// Service to monitor PRs and update task status when they are merged
pub struct PrMonitorService<C: ContainerService> {
    db: DBService,
    poll_interval: Duration,
    analytics: Option<AnalyticsContext>,
    container: C,
    remote_client: Option<RemoteClient>,
    sync_notify: Arc<Notify>,
    /// Last completed discovery per workspace (memory only; rebuilt after restart).
    discovery_checked: Mutex<HashMap<uuid::Uuid, Instant>>,
    /// Workspaces whose last lookup was incomplete: due again after
    /// `DISCOVERY_INTERVAL` whatever their tier, so a failed lookup is not
    /// pushed out to a quiet workspace's longer interval.
    discovery_retry: Mutex<HashSet<uuid::Uuid>>,
    /// Last status check per PR URL (memory only: a restart checks every PR
    /// once, in batches).
    pr_checked: Mutex<HashMap<String, Instant>>,
    /// Remaining GitHub allowance, shared by the status pass and discovery so
    /// neither spends the other's share.
    budget: RateBudget,
    /// Owners and repositories whose credential never works until it changes.
    rejected: AuthNegativeCache,
    /// The owner-token generation the budget was learned under.
    budget_generation: std::sync::atomic::AtomicU64,
    /// Repos whose lookup was skipped by policy (rejected credential, spent
    /// allowance) rather than failed; they do not make a workspace "incomplete".
    discovery_blocked: Mutex<HashSet<uuid::Uuid>>,
    /// Set for the rest of a discovery tick once GitHub refused a call.
    discovery_stopped: AtomicBool,
}

impl<C: ContainerService + Send + Sync + 'static> PrMonitorService<C> {
    pub async fn spawn(
        db: DBService,
        analytics: Option<AnalyticsContext>,
        container: C,
        remote_client: Option<RemoteClient>,
        sync_notify: Arc<Notify>,
    ) -> tokio::task::JoinHandle<()> {
        let service = Arc::new(Self {
            db,
            poll_interval: Duration::from_secs(60),
            analytics,
            container,
            remote_client,
            sync_notify,
            discovery_checked: Mutex::new(HashMap::new()),
            discovery_retry: Mutex::new(HashSet::new()),
            pr_checked: Mutex::new(HashMap::new()),
            budget: RateBudget::default(),
            rejected: AuthNegativeCache::default(),
            budget_generation: std::sync::atomic::AtomicU64::new(github_credentials::generation()),
            discovery_blocked: Mutex::new(HashSet::new()),
            discovery_stopped: AtomicBool::new(false),
        });
        // Discovery is a separate single-flight loop: a slow lookup delays only
        // the next discovery, never tracked-PR polling or remote sync.
        let discovery = service.clone();
        tokio::spawn(async move {
            discovery.discovery_loop().await;
        });
        tokio::spawn(async move {
            service.start().await;
        })
    }

    async fn discovery_loop(&self) {
        let mut tick = interval(self.poll_interval);
        loop {
            tick.tick().await;
            if let Err(e) = self.discover_external_prs().await {
                error!("Error discovering external PRs: {}", e);
            }
        }
    }

    async fn start(&self) {
        info!(
            "Starting PR monitoring service with interval {:?}; open PRs are checked by activity tier",
            self.poll_interval
        );

        let mut interval = interval(self.poll_interval);

        loop {
            tokio::select! {
                _ = interval.tick() => {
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

    /// Forget what was learned about the allowance when the owner tokens
    /// changed: a replaced token is a fresh allowance.
    fn sync_budget_generation(&self) {
        let current = github_credentials::generation();
        if self.budget_generation.swap(current, Ordering::SeqCst) != current {
            self.budget.clear();
        }
    }

    /// Check the open PRs that are due.
    ///
    /// How often a PR is checked follows its workspace's activity (see
    /// `pr_poll`), so a pass asks about the few active PRs, not all of them.
    /// Due PRs are looked up in batches per owner, owners whose credential is
    /// known not to work are skipped, and nothing is asked while the allowance
    /// is below its floor. A rate-limit refusal ends the pass.
    async fn check_all_open_prs(&self) -> Result<(), PrMonitorError> {
        self.sync_budget_generation();
        let open_prs = PullRequest::get_open_with_activity(&self.db.pool).await?;

        if open_prs.is_empty() {
            debug!("No open PRs to check");
            return Ok(());
        }

        let now_utc = Utc::now();
        let now = Instant::now();
        let candidates: Vec<(String, PollTier)> = open_prs
            .iter()
            .map(|pr| (pr.pr_url.clone(), tier_of(pr, now_utc)))
            .collect();
        let tiers: HashMap<&str, PollTier> = candidates
            .iter()
            .map(|(url, tier)| (url.as_str(), *tier))
            .collect();
        let due_urls: HashSet<String> = {
            let mut checked = self.pr_checked.lock().unwrap();
            let open: HashSet<&String> = candidates.iter().map(|(url, _)| url).collect();
            checked.retain(|url, _| open.contains(url));
            pr_poll::due(&candidates, &checked, now, PollTier::status_interval)
                .into_iter()
                .collect()
        };
        if due_urls.is_empty() {
            debug!(open = open_prs.len(), "No open PRs due for a status check");
            return Ok(());
        }

        let generation = github_credentials::generation();
        let mut skipped_auth = 0usize;
        // Due PRs grouped by owner (one credential, one budget), in order.
        let mut groups: Vec<(String, Vec<&OpenPullRequest>)> = Vec::new();
        for pr in open_prs.iter().filter(|pr| due_urls.contains(&pr.pr_url)) {
            if let Some((owner, repo)) = pr_poll::auth_keys(&pr.pr_url)
                && (self.rejected.is_blocked(&owner, generation, now_utc)
                    || self.rejected.is_blocked(&repo, generation, now_utc))
            {
                skipped_auth += 1;
                continue;
            }
            let key = pr_poll::budget_key(&pr.pr_url);
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, prs)) => prs.push(pr),
                None => groups.push((key, vec![pr])),
            }
        }

        let (mut requested, mut skipped_budget) = (0usize, 0usize);
        let mut remaining_seen: Option<i64> = None;
        let mut github_stopped = false;
        for (owner, prs) in &groups {
            let urls: Vec<String> = prs.iter().map(|pr| pr.pr_url.clone()).collect();
            // A GitHub refusal ends GitHub's part of the pass; other
            // providers have allowances of their own and carry on.
            if github_stopped && pr_poll::is_github_com(&urls[0]) {
                skipped_budget += urls.len();
                continue;
            }
            let credentials = github_credentials::resolve_for_urls(
                &self.db.pool,
                urls.iter().map(String::as_str),
            )
            .await;
            // The allowance belongs to the credential, not the owner: owners
            // without their own token all spend the server login's.
            let key = pr_poll::credential_key(&credentials, &urls[0]);
            let key = &key;
            if let Admit::Wait(until) = self.budget.admit(key, now_utc) {
                debug!(%key, %owner, %until, "GitHub allowance low; not checking PRs");
                skipped_budget += prs.len();
                continue;
            }
            let git_host = match GitHostService::from_url_with_credentials(&urls[0], credentials) {
                Ok(host) => host,
                Err(e) => {
                    warn!(%owner, "Cannot check PRs: {e}");
                    continue;
                }
            };
            let outcome = git_host.get_pr_statuses(&urls).await;
            // Only what was actually asked counts; the rest stays due.
            requested += outcome.results.len();
            skipped_budget += urls.len().saturating_sub(outcome.results.len());
            if let Some(rate) = outcome.rate_limit {
                remaining_seen =
                    Some(remaining_seen.map_or(rate.remaining, |r| r.min(rate.remaining)));
                self.budget.observe(key, rate);
            }
            let by_url: HashMap<&str, &OpenPullRequest> =
                prs.iter().map(|pr| (pr.pr_url.as_str(), *pr)).collect();
            for (url, result) in outcome.results {
                let Some(pr) = by_url.get(url.as_str()) else {
                    continue;
                };
                let interval = tiers
                    .get(url.as_str())
                    .copied()
                    .unwrap_or(PollTier::Active)
                    .status_interval();
                // Stamp only what was settled. A lookup that failed for a
                // reason that may pass, or a status that could not be written,
                // is retried soon rather than after a whole tier interval.
                let stamp = match result {
                    Ok(status) => match self.apply_pr_status(pr, &status).await {
                        Ok(()) => Some(now),
                        Err(e) => {
                            error!("Error checking PR #{}: {}", pr.pr_number, e);
                            pr_poll::retry_stamp(now, interval, FAILED_CHECK_RETRY)
                        }
                    },
                    Err(e) => {
                        // A remembered rejection stays due: the negative cache
                        // alone suppresses it, so a token fix is seen at once.
                        if self.note_pr_error(pr, e, generation, now_utc) {
                            None
                        } else {
                            pr_poll::retry_stamp(now, interval, FAILED_CHECK_RETRY)
                        }
                    }
                };
                let mut checked = self.pr_checked.lock().unwrap();
                match stamp {
                    Some(at) => {
                        checked.insert(url, at);
                    }
                    None => {
                        checked.remove(&url);
                    }
                }
            }
            if let Some(GitHostError::RateLimited { reset_at, message }) = outcome.rate_limited {
                self.budget.rate_limited(key, reset_at, now_utc);
                warn!(
                    %message,
                    "GitHub rate limit hit; ending the PR status pass for GitHub until the allowance returns"
                );
                if pr_poll::is_github_com(&urls[0]) {
                    github_stopped = true;
                }
            }
        }

        info!(
            open = open_prs.len(),
            due = due_urls.len(),
            not_due = open_prs.len() - due_urls.len(),
            skipped_rejected = skipped_auth,
            skipped_budget,
            requested,
            remaining = remaining_seen,
            "PR status pass finished"
        );
        Ok(())
    }

    /// Record or log a failed lookup. A rejected credential or missing access
    /// is remembered (and logged once) so the next passes skip it.
    fn note_pr_error(
        &self,
        pr: &OpenPullRequest,
        error: GitHostError,
        generation: u64,
        now: chrono::DateTime<Utc>,
    ) -> bool {
        if let Some(key) = pr_poll::auth_failure_key(&pr.pr_url, &error) {
            if self.rejected.record(&key, generation, now) {
                warn!(
                    %key,
                    "GitHub rejected the credential or access for {key}: {error}. Not checking \
                     its PRs again until the owner token changes in Settings or {} hours pass",
                    pr_poll::AUTH_BACKOFF.num_hours()
                );
            }
            // Remembered: the next passes skip it until the credential changes.
            return true;
        }
        let error = PrMonitorError::GitHostError(error);
        if error.is_environmental() {
            warn!(
                "Skipping PR #{} due to environmental error: {}",
                pr.pr_number, error
            );
        } else {
            error!("Error checking PR #{}: {}", pr.pr_number, error);
        }
        false
    }

    /// Apply a looked-up status to a PR still recorded as open.
    async fn apply_pr_status(
        &self,
        pr: &OpenPullRequest,
        status: &git_host::PullRequestDetail,
    ) -> Result<(), PrMonitorError> {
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

        // A merge is recorded together with its archive hold, in one
        // statement. The discovery worker decides it later; nothing here waits
        // on a provider.
        if let Some(merged_at) = merged_at {
            PullRequest::record_merge(
                &self.db.pool,
                &pr.pr_url,
                merged_at,
                status.merge_commit_sha.clone(),
            )
            .await?;
        } else {
            PullRequest::update_status(
                &self.db.pool,
                &pr.pr_url,
                &status.status,
                None,
                status.merge_commit_sha.clone(),
            )
            .await?;
        }

        info!("PR #{} status changed to {:?}", pr.pr_number, status.status);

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

    /// Find PRs opened outside the app for active workspaces, track them, and
    /// decide held merges.
    ///
    /// Each tick looks up every repository of the workspaces due (a bounded
    /// batch on the interval, plus every workspace with a held merge, so a
    /// failed lookup is retried each tick) afresh, a few at a time, so a
    /// decision never rests on results from an earlier tick. A held merge in a
    /// workspace discovery cannot cover (archived, no worktree) has nothing
    /// to look up and is decided from what is recorded.
    async fn discover_external_prs(&self) -> Result<(), PrMonitorError> {
        self.discovery_stopped.store(false, Ordering::SeqCst);
        self.sync_budget_generation();
        let eligible = pr_discovery::eligible_repos(&self.db.pool).await?;
        // Taken before the inactive workspaces are read for ownership.
        let owners_before = pr_discovery::branch_owners(&self.db.pool).await?;
        let mut workspace_ids: Vec<uuid::Uuid> = Vec::new();
        for repo in &eligible {
            if !workspace_ids.contains(&repo.workspace_id) {
                workspace_ids.push(repo.workspace_id);
            }
        }
        let held = pr_discovery::held_workspaces(&self.db.pool).await?;
        for workspace_id in held.iter().filter(|id| !workspace_ids.contains(id)) {
            if let Err(e) = self.settle_without_lookup(*workspace_id).await {
                error!(%workspace_id, "Deciding held merge failed: {e}");
            }
        }
        let mut due: Vec<uuid::Uuid> = held
            .iter()
            .filter(|id| workspace_ids.contains(id))
            .copied()
            .collect();
        // Quiet workspaces are looked up less often than active ones.
        let tiers = if workspace_ids.iter().any(|id| !due.contains(id)) {
            self.discovery_tiers().await
        } else {
            HashMap::new()
        };
        {
            let mut checked = self.discovery_checked.lock().unwrap();
            checked.retain(|id, _| workspace_ids.contains(id));
            let mut retry = self.discovery_retry.lock().unwrap();
            retry.retain(|id| workspace_ids.contains(id));
            let now = Instant::now();
            let rest: Vec<uuid::Uuid> = workspace_ids
                .iter()
                .filter(|id| !due.contains(id))
                .filter(|id| {
                    let interval = if retry.contains(*id) {
                        DISCOVERY_INTERVAL
                    } else {
                        tiers
                            .get(id)
                            .copied()
                            .unwrap_or(PollTier::Active)
                            .discovery_interval()
                    };
                    checked
                        .get(id)
                        .is_none_or(|at| now.saturating_duration_since(*at) >= interval)
                })
                .copied()
                .collect();
            due.extend(due_for_discovery(
                &rest,
                &checked,
                Instant::now(),
                DISCOVERY_INTERVAL,
                DISCOVERY_BATCH,
            ));
        }
        if due.is_empty() {
            return Ok(());
        }

        let (resolved, usable) = self.resolve_all(&eligible).await;
        for workspace_id in due {
            // GitHub refused a call: the rest of the tick would be refused too.
            if self.discovery_stopped.load(Ordering::SeqCst) {
                break;
            }
            if let Err(e) = self
                .discover_workspace(workspace_id, &eligible, &resolved, &usable, &owners_before)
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

    /// Pace of each active workspace's discovery, from its activity.
    async fn discovery_tiers(&self) -> HashMap<uuid::Uuid, PollTier> {
        let now = Utc::now();
        match pr_discovery::workspace_activity(&self.db.pool).await {
            Ok(rows) => rows
                .into_iter()
                .map(|row| {
                    let activity = pr_poll::activity_from_row(
                        Some(row.updated_at),
                        row.latest_status,
                        row.latest_completed_at,
                        now,
                    );
                    (row.workspace_id, pr_poll::tier_for(false, activity, now))
                })
                .collect(),
            Err(e) => {
                warn!("Reading workspace activity for discovery pacing failed: {e}");
                HashMap::new()
            }
        }
    }

    /// Remote identity of every eligible repo, plus the indices that may
    /// attach a PR: those whose branch identity no other repo shares, so one PR
    /// can never attach to two workspaces. Reads git config, so it runs off the
    /// async threads.
    async fn resolve_all(&self, eligible: &[EligibleRepo]) -> (Vec<Resolution>, HashSet<usize>) {
        let git = self.container.git().clone();
        let for_resolve = eligible.to_vec();
        let resolved: Vec<Resolution> = tokio::task::spawn_blocking(move || {
            for_resolve
                .iter()
                .map(|repo| {
                    resolve_target(
                        &git,
                        std::path::Path::new(&repo.repo_path),
                        &repo.target_branch,
                        &repo.workspace_branch,
                    )
                })
                .collect()
        })
        .await
        .unwrap_or_else(|_| vec![Resolution::Indeterminate; eligible.len()]);
        // Inactive workspaces on the same branch names still count for
        // ownership (see `attachable`); a failed read is not a reason to
        // attach, so it leaves nothing usable.
        let history = match self.historical().await {
            Ok(history) => history,
            Err(e) => {
                error!("Reading historical workspaces failed, not attaching: {e}");
                return (resolved, HashSet::new());
            }
        };
        let branches: Vec<&str> = eligible
            .iter()
            .map(|repo| repo.workspace_branch.as_str())
            .collect();
        let created_at: Vec<_> = eligible
            .iter()
            .map(|repo| repo.workspace_created_at)
            .collect();
        let usable = attachable(&branches, &created_at, &resolved, &history);
        for (i, repo) in eligible.iter().enumerate() {
            if matches!(resolved[i], Resolution::Target(_)) && !usable.contains(&i) {
                warn!(
                    workspace_id = %repo.workspace_id,
                    repo_id = %repo.repo_id,
                    branch = %repo.workspace_branch,
                    "Branch identity is shared by several workspace repos: looking up read-only, never attaching"
                );
            }
        }
        (resolved, usable)
    }

    /// Inactive workspaces that share a branch name with an active one, with
    /// their remote identity.
    async fn historical(&self) -> Result<Vec<Historical>, SqlxError> {
        let repos = pr_discovery::historical_repos(&self.db.pool).await?;
        let git = self.container.git().clone();
        let resolutions: Vec<Resolution> = {
            let for_resolve = repos.clone();
            tokio::task::spawn_blocking(move || {
                for_resolve
                    .iter()
                    .map(|h| {
                        resolve_target(
                            &git,
                            std::path::Path::new(&h.repo.repo_path),
                            &h.repo.target_branch,
                            &h.repo.workspace_branch,
                        )
                    })
                    .collect()
            })
            .await
            .unwrap_or_else(|_| vec![Resolution::Indeterminate; repos.len()])
        };
        Ok(repos
            .into_iter()
            .zip(resolutions)
            .map(|(h, resolution)| Historical {
                branch: h.repo.workspace_branch,
                resolution,
                ended_at: h.ended_at,
            })
            .collect())
    }

    /// Look up every repo of the workspace (a few at a time) and apply the
    /// result, deciding the workspace's held merges.
    async fn discover_workspace(
        &self,
        workspace_id: uuid::Uuid,
        eligible: &[EligibleRepo],
        resolved: &[Resolution],
        usable: &HashSet<usize>,
        owners_before: &[(String, uuid::Uuid)],
    ) -> Result<(), PrMonitorError> {
        let git = self.container.git();
        // Taken before any provider read: only a merge held by now may be
        // decided by these lookups.
        let held = pr_discovery::held_urls(&self.db.pool, workspace_id).await?;

        let mine: Vec<usize> = (0..eligible.len())
            .filter(|&i| eligible[i].workspace_id == workspace_id)
            .collect();
        let mut items: Vec<RepoDiscovery> = Vec::with_capacity(mine.len());
        for chunk in mine.chunks(DISCOVERY_CONCURRENCY) {
            let lookups = chunk.iter().map(|&i| async move {
                match &resolved[i] {
                    Resolution::Unsupported => RepoLookup::Unsupported,
                    // A shared branch identity never attaches (several
                    // workspaces could own the PR) but is still looked up, so
                    // the lookup can answer the open-sibling question.
                    Resolution::Target(target) => {
                        self.lookup_or_unknown(git, &eligible[i], target, usable.contains(&i))
                            .await
                    }
                    Resolution::Indeterminate => RepoLookup::Unknown,
                }
            });
            for (&i, lookup) in chunk.iter().zip(future::join_all(lookups).await) {
                items.push(RepoDiscovery {
                    repo_id: eligible[i].repo_id,
                    lookup,
                });
            }
        }
        // The lookups ran for the branches read at the start of the tick. If
        // any branch of this workspace, or the set of workspaces on it, has
        // changed since (a rename), nothing from this lookup may be recorded.
        let current = pr_discovery::eligible_repos(&self.db.pool).await?;
        let owners = |repos: &[EligibleRepo], branch: &str| -> Vec<uuid::Uuid> {
            let mut ids: Vec<uuid::Uuid> = repos
                .iter()
                .filter(|r| r.workspace_branch == branch)
                .map(|r| r.workspace_id)
                .collect();
            ids.sort();
            ids.dedup();
            ids
        };
        // Inactive workspaces own PRs too: one that joined this branch and was
        // archived while the lookups ran is not among the eligible repos.
        let owners_now = pr_discovery::branch_owners(&self.db.pool).await?;
        let everyone = |all: &[(String, uuid::Uuid)], branch: &str| -> Vec<uuid::Uuid> {
            all.iter()
                .filter(|(b, _)| b == branch)
                .map(|(_, id)| *id)
                .collect()
        };
        if mine.iter().any(|&i| {
            let branch = eligible[i].workspace_branch.as_str();
            !owners(&current, branch).contains(&workspace_id)
                || owners(&current, branch) != owners(eligible, branch)
                || everyone(&owners_now, branch) != everyone(owners_before, branch)
        }) {
            self.discovery_checked.lock().unwrap().remove(&workspace_id);
            return Ok(());
        }
        // A workspace with an incomplete lookup is due again on the next tick,
        // but queues behind the workspaces already waiting, so a persistent
        // failure cannot crowd the batch.
        // A repo skipped by policy is not a failure to retry every minute: a
        // workspace waits its tier interval for its healthy siblings. (Held
        // merges are due every tick through `held_workspaces` regardless.)
        let blocked = self.discovery_blocked.lock().unwrap().clone();
        let complete = items.iter().all(|item| {
            !matches!(item.lookup, RepoLookup::Unknown) || blocked.contains(&item.repo_id)
        });
        {
            let mut retry = self.discovery_retry.lock().unwrap();
            if complete {
                retry.remove(&workspace_id);
            } else {
                retry.insert(workspace_id);
            }
        }
        let now = Instant::now();
        let checked_at = if complete {
            now
        } else {
            now.checked_sub(DISCOVERY_INTERVAL).unwrap_or(now)
        };
        self.discovery_checked
            .lock()
            .unwrap()
            .insert(workspace_id, checked_at);
        self.apply_and_archive(workspace_id, &items, &held).await
    }

    /// Decide a workspace's held merges when discovery has no repo to look up.
    async fn settle_without_lookup(&self, workspace_id: uuid::Uuid) -> Result<(), PrMonitorError> {
        let held = pr_discovery::held_urls(&self.db.pool, workspace_id).await?;
        self.apply_and_archive(workspace_id, &[], &held).await
    }

    /// Persist lookups and decisions in one transaction, then archive once for
    /// the merge intents it recorded. A crash between the two leaves the
    /// durable intent, which the monitor loop retries.
    async fn apply_and_archive(
        &self,
        workspace_id: uuid::Uuid,
        items: &[RepoDiscovery],
        held: &[String],
    ) -> Result<(), PrMonitorError> {
        let report =
            pr_discovery::apply_discoveries(&self.db.pool, workspace_id, items, held).await?;
        if report.inserted > 0 {
            info!(%workspace_id, count = report.inserted, "Tracked externally opened PRs");
        }
        if report.refreshed > 0 {
            info!(%workspace_id, count = report.refreshed, "Refreshed reopened or merged tracked PRs");
        }
        if let Some(intent) = report.merge_intents.first() {
            self.archive_after_merge(workspace_id, intent.pr_number)
                .await;
        }
        Ok(())
    }

    /// One repo's lookup; a failure is `Unknown` (it may hide an open PR),
    /// except a provider discovery does not support.
    async fn lookup_or_unknown(
        &self,
        git: &git::GitService,
        repo: &EligibleRepo,
        target: &ResolvedTarget,
        may_attach: bool,
    ) -> RepoLookup {
        if self.discovery_stopped.load(Ordering::SeqCst) {
            return RepoLookup::Unknown;
        }
        let now = Utc::now();
        let generation = github_credentials::generation();
        let owner_key = pr_poll::remote_owner_key(&target.lookup_url);
        let repo_key = pr_poll::remote_repo_key(&target.lookup_url);
        // A rejected credential or a spent allowance: nothing to ask, and no
        // log line either (the first one was already written).
        let rejected = [&owner_key, &repo_key]
            .into_iter()
            .flatten()
            .any(|key| self.rejected.is_blocked(key, generation, now));
        self.discovery_blocked.lock().unwrap().remove(&repo.repo_id);
        if rejected {
            self.discovery_blocked.lock().unwrap().insert(repo.repo_id);
            return RepoLookup::Unknown;
        }
        // Credentials follow the repository's owners, resolved per request; the
        // allowance is the credential's (see `pr_poll::credential_key`).
        let Ok(credentials) = tokio::time::timeout(
            DISCOVERY_LOOKUP_TIMEOUT,
            github_credentials::resolve_for_repo(
                &self.db.pool,
                git,
                std::path::Path::new(&repo.repo_path),
            ),
        )
        .await
        else {
            warn!(
                workspace_id = %repo.workspace_id, repo_id = %repo.repo_id,
                "PR discovery skipped: resolving credentials timed out"
            );
            return RepoLookup::Unknown;
        };
        let budget_key = pr_poll::credential_key(&credentials, &target.lookup_url);
        if matches!(self.budget.admit(&budget_key, now), Admit::Wait(_)) {
            self.discovery_blocked.lock().unwrap().insert(repo.repo_id);
            return RepoLookup::Unknown;
        }
        let lookup = tokio::time::timeout(
            DISCOVERY_LOOKUP_TIMEOUT,
            self.lookup_repo(repo, target, credentials, may_attach),
        )
        .await
        .unwrap_or_else(|_| {
            Err(PrMonitorError::GitHostError(GitHostError::Repository(
                "PR lookup timed out".into(),
            )))
        });
        match lookup {
            Ok(lookup) => lookup,
            Err(PrMonitorError::GitHostError(GitHostError::UnsupportedProvider)) => {
                RepoLookup::Unsupported
            }
            Err(PrMonitorError::GitHostError(GitHostError::RateLimited { reset_at, message })) => {
                self.budget.rate_limited(&budget_key, reset_at, now);
                if !self.discovery_stopped.swap(true, Ordering::SeqCst) {
                    warn!(%message, "GitHub rate limit hit; ending PR discovery for this tick");
                }
                RepoLookup::Unknown
            }
            Err(PrMonitorError::GitHostError(e))
                if owner_key.is_some() && pr_poll::is_permanent_auth_failure(&e) =>
            {
                let key = if matches!(e, GitHostError::AuthFailed(_)) {
                    owner_key
                } else {
                    repo_key
                };
                if let Some(key) = key
                    && self.rejected.record(&key, generation, now)
                {
                    warn!(
                        %key,
                        workspace_id = %repo.workspace_id,
                        "GitHub rejected the credential or access for {key}: {e}. Not looking up \
                         its PRs again until the owner token changes in Settings or {} hours pass",
                        pr_poll::AUTH_BACKOFF.num_hours()
                    );
                }
                RepoLookup::Unknown
            }
            Err(e) => {
                warn!(
                    workspace_id = %repo.workspace_id, repo_id = %repo.repo_id,
                    "PR discovery lookup {}: {e}",
                    if e.is_environmental() { "skipped" } else { "failed" }
                );
                RepoLookup::Unknown
            }
        }
    }

    async fn lookup_repo(
        &self,
        repo: &EligibleRepo,
        target: &ResolvedTarget,
        credentials: git_host::GitHubCredentials,
        may_attach: bool,
    ) -> Result<RepoLookup, PrMonitorError> {
        let repo_path = std::path::Path::new(&repo.repo_path);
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
        let selection = select_candidate(
            &discovery,
            &target.head_repo,
            &repo.workspace_branch,
            repo.workspace_created_at,
            &known,
        );
        if let Selection::Ambiguous { count, open } = &selection {
            warn!(
                workspace_id = %repo.workspace_id, repo_id = %repo.repo_id,
                matches = count, open,
                "Several PRs match this workspace branch; not attaching any"
            );
        }
        Ok(lookup_from_selection(selection, may_attach))
    }

    /// Sync pending PR status changes to remote server.
    async fn sync_pending_to_remote(&self) {
        if let Some(client) = &self.remote_client {
            sync_pending_rows(&self.db.pool, client).await;
        }
    }
}

fn tier_of(pr: &OpenPullRequest, now: chrono::DateTime<Utc>) -> PollTier {
    // Other providers keep their per-tick behaviour; the policy protects
    // github.com's allowance.
    if !pr_poll::is_github_com(&pr.pr_url) {
        return PollTier::Active;
    }
    pr_poll::tier_for(
        pr.workspace_archived.unwrap_or(false),
        pr_poll::activity_from_row(
            pr.workspace_updated_at,
            pr.latest_status.clone(),
            pr.latest_completed_at,
            now,
        ),
        now,
    )
}

/// Registers pending rows on the remote. Open and closed rows go before merged
/// rows, and a workspace whose open/closed row could not be synced keeps its
/// merged rows pending, so the remote never sees an evaluated merge without its
/// siblings. A merge sent without evaluation waits for open and closed rows no
/// longer, but an evaluated merge also waits for it.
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
    // Open and closed rows first, then merges sent unevaluated, then merges
    // the remote evaluates: an evaluated merge must find every earlier state
    // of its workspace already recorded.
    pending.sort_by_key(|pr| {
        (
            matches!(pr.pr_status, MergeStatus::Merged),
            matches!(pr.pr_status, MergeStatus::Merged) && !pr.skip_issue_sync,
        )
    });
    let mut deferred_workspaces: HashSet<uuid::Uuid> = HashSet::new();

    for pr in &pending {
        let is_merged = matches!(pr.pr_status, MergeStatus::Merged);
        // A merge sent unevaluated changes no issue, so its siblings' state
        // is irrelevant to it; waiting would hold it back behind a persistent
        // failure of a sibling's write.
        if is_merged
            && !pr.skip_issue_sync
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

        let skip = pr.skip_issue_sync;
        let request = UpdatePullRequestApiRequest {
            url: pr.pr_url.clone(),
            status: Some(pr_api_status),
            merged_at: pr.merged_at.map(Some),
            merge_commit_sha: pr.merge_commit_sha.clone().map(Some),
            skip_issue_sync: skip,
        };

        let upsert = |pr: &PullRequest, workspace_id: uuid::Uuid| UpsertPullRequestRequest {
            url: pr.pr_url.clone(),
            number: pr.pr_number as i32,
            status: pr_api_status,
            merged_at: pr.merged_at,
            merge_commit_sha: pr.merge_commit_sha.clone(),
            target_branch_name: pr.target_branch_name.clone(),
            local_workspace_id: workspace_id,
            skip_issue_sync: skip,
        };

        let mut settled = false;
        // A row never sent before registers through the workspace-scoped PUT,
        // which links it to this workspace's issue even when the same URL
        // already exists on the remote under another issue. Later updates use
        // PATCH, which keeps manual links and updates every linked issue.
        let first_sync = pr.synced_at.is_none();
        if let (true, Some(workspace_id)) = (first_sync, pr.workspace_id) {
            match remote_sync::try_sync_pr_to_remote(client, upsert(pr, workspace_id)).await {
                outcome if outcome.is_settled() => settled = true,
                remote_sync::SyncOutcome::AuthRequired => {
                    debug!("PR sync sweep stopped: not authenticated");
                    return;
                }
                _ => {}
            }
        } else {
            match client.update_pull_request(request).await {
                Ok(_) => settled = true,
                Err(RemoteClientError::Http { status: 404, .. }) => {
                    if let Some(workspace_id) = pr.workspace_id {
                        match remote_sync::try_sync_pr_to_remote(client, upsert(pr, workspace_id))
                            .await
                        {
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
        }

        if settled {
            if let Err(e) = PullRequest::mark_synced_by_url(pool, &pr.pr_url, pr.updated_at).await {
                error!("Failed to mark PR #{} as synced: {}", pr.pr_number, e);
            }
        } else if (!is_merged || pr.skip_issue_sync)
            && let Some(id) = pr.workspace_id
        {
            deferred_workspaces.insert(id);
        }
    }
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
                // A 200 PATCH must carry the mutation the client decodes.
                let payload = if status == 200 && method == "PATCH" {
                    r#"{"data":{"id":"00000000-0000-0000-0000-000000000001","url":"u","number":1,"status":"open","merged_at":null,"merge_commit_sha":null,"target_branch_name":"main","project_id":"00000000-0000-0000-0000-000000000002","issue_id":"00000000-0000-0000-0000-000000000003","workspace_id":null,"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"},"txid":1}"#
                } else {
                    ""
                };
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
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

    /// A row the remote already knows (registered once), then changed again.
    async fn registered_row(
        pool: &SqlitePool,
        ws: Uuid,
        n: i64,
        status: MergeStatus,
    ) -> PullRequest {
        let pr = row(pool, ws, n, MergeStatus::Open).await;
        PullRequest::mark_synced(pool, &pr.id).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        PullRequest::update_status(pool, &pr.pr_url, &status, None, None)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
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
        registered_row(&pool, ws, 3, MergeStatus::Merged).await;
        registered_row(&pool, ws, 4, MergeStatus::Open).await;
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
        registered_row(&pool, ws, 5, MergeStatus::Merged).await;
        registered_row(&pool, ws, 6, MergeStatus::Open).await;
        let (url, log) = fake_remote(|method, _| if method == "PATCH" { 404 } else { 200 }).await;
        let (client, _dir) = client(&url);
        sync_pending_rows(&pool, &client).await;
        assert_eq!(pending(&pool).await, 0);
        let log = log.lock().unwrap();
        let open = log.iter().position(|l| l.contains("pull/6")).unwrap();
        let merged = log.iter().position(|l| l.contains("pull/5")).unwrap();
        assert!(open < merged, "{log:?}");
    }

    #[tokio::test]
    async fn first_sync_registers_with_the_workspace_scoped_put() {
        let pool = pool().await;
        row(&pool, Uuid::new_v4(), 7, MergeStatus::Open).await;
        // PATCH would succeed (the URL exists under another issue), which is
        // exactly why it must not be the first call.
        let (url, log) = fake_remote(|_, _| 200).await;
        let (client, _dir) = client(&url);
        sync_pending_rows(&pool, &client).await;
        assert_eq!(pending(&pool).await, 0);
        let log = log.lock().unwrap();
        assert!(log.iter().any(|l| l.starts_with("PUT ")), "{log:?}");
        assert!(log.iter().all(|l| !l.starts_with("PATCH ")), "{log:?}");
    }

    #[tokio::test]
    async fn first_sync_failure_stays_first_sync_until_put_succeeds() {
        let pool = pool().await;
        row(&pool, Uuid::new_v4(), 8, MergeStatus::Open).await;
        let put_ok = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ok = put_ok.clone();
        let (url, log) = fake_remote(move |method, _| match method {
            "PUT" if !ok.load(std::sync::atomic::Ordering::SeqCst) => 503,
            _ => 200,
        })
        .await;
        let (client, _dir) = client(&url);
        sync_pending_rows(&pool, &client).await;
        sync_pending_rows(&pool, &client).await;
        assert_eq!(pending(&pool).await, 1);
        put_ok.store(true, std::sync::atomic::Ordering::SeqCst);
        sync_pending_rows(&pool, &client).await;
        assert_eq!(pending(&pool).await, 0);
        assert!(log.lock().unwrap().iter().all(|l| !l.starts_with("PATCH ")));
    }

    #[tokio::test]
    async fn later_update_uses_patch_to_keep_manual_links() {
        let pool = pool().await;
        registered_row(&pool, Uuid::new_v4(), 9, MergeStatus::Merged).await;
        let (url, log) = fake_remote(|_, _| 200).await;
        let (client, _dir) = client(&url);
        sync_pending_rows(&pool, &client).await;
        assert_eq!(pending(&pool).await, 0);
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].starts_with("PATCH "), "{log:?}");
    }

    #[tokio::test]
    async fn later_update_falls_back_to_put_when_remote_lost_the_row() {
        let pool = pool().await;
        registered_row(&pool, Uuid::new_v4(), 10, MergeStatus::Closed).await;
        let (url, log) = fake_remote(|method, _| if method == "PATCH" { 404 } else { 200 }).await;
        let (client, _dir) = client(&url);
        sync_pending_rows(&pool, &client).await;
        assert_eq!(pending(&pool).await, 0);
        assert!(log.lock().unwrap().iter().any(|l| l.starts_with("PUT ")));
    }

    /// Rows not acknowledged yet, held or not.
    async fn unsynced(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(1) FROM pull_requests WHERE synced_at < updated_at")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn held_count(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(1) FROM pull_requests WHERE archive_hold = 'pending'")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn set_hold(pool: &SqlitePool, pr: &PullRequest, hold: Option<&str>) {
        sqlx::query("UPDATE pull_requests SET archive_hold = ? WHERE id = ?")
            .bind(hold)
            .bind(&pr.id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// The `skip_issue_sync` flag of every request that mentions `needle`.
    fn skip_flags(log: &[String], needle: &str) -> Vec<bool> {
        log.iter()
            .filter(|l| l.contains(needle) && !l.contains("/exists"))
            .map(|l| l.contains("\"skip_issue_sync\":true"))
            .collect()
    }

    /// Decide the workspace's held merges as a discovery pass with nothing to
    /// look up would (no open PR anywhere, nothing unknown).
    async fn release_holds(pool: &SqlitePool, ws: Uuid, held: &[&PullRequest]) {
        let urls: Vec<String> = held.iter().map(|p| p.pr_url.clone()).collect();
        db::models::pr_discovery::apply_discoveries(pool, ws, &[], &urls)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn pending_hold_sends_merges_without_evaluating_then_again_evaluated_on_release() {
        let pool = pool().await;
        let ws = Uuid::new_v4();
        let merged = registered_row(&pool, ws, 11, MergeStatus::Merged).await;
        // A merged sibling without its own hold follows the pending one.
        registered_row(&pool, ws, 13, MergeStatus::Merged).await;
        let (url, log) = fake_remote(|_, _| 200).await;
        let (client, _dir) = client(&url);
        set_hold(&pool, &merged, Some("pending")).await;
        sync_pending_rows(&pool, &client).await;
        // The remote learns the true state now, with no issue side effects.
        assert_eq!(unsynced(&pool).await, 0);
        {
            let log = log.lock().unwrap();
            for n in ["pull/11", "pull/13"] {
                let flags = skip_flags(&log, n);
                assert!(
                    !flags.is_empty() && flags.iter().all(|f| *f),
                    "{n}: {log:?}"
                );
            }
        }
        // Clearing the hold (with its archive intent) makes the rows pending
        // again, to be sent evaluated.
        release_holds(&pool, ws, &[&merged]).await;
        assert_eq!(unsynced(&pool).await, 2);
        log.lock().unwrap().clear();
        sync_pending_rows(&pool, &client).await;
        assert_eq!(unsynced(&pool).await, 0);
        let log = log.lock().unwrap();
        for n in ["pull/11", "pull/13"] {
            let flags = skip_flags(&log, n);
            assert!(
                !flags.is_empty() && flags.iter().all(|f| !*f),
                "{n}: {log:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_acknowledgement_for_a_send_read_under_a_hold_cannot_consume_the_release() {
        let pool = pool().await;
        let ws = Uuid::new_v4();
        let merged = registered_row(&pool, ws, 11, MergeStatus::Merged).await;
        set_hold(&pool, &merged, Some("pending")).await;
        // The sweep reads the row (skip) and starts sending...
        let read = PullRequest::get_pending_sync(&pool).await.unwrap();
        assert!(read[0].skip_issue_sync);
        // ...the hold clears meanwhile...
        release_holds(&pool, ws, &[&merged]).await;
        // ...so the late acknowledgement must not mark the row done.
        PullRequest::mark_synced_by_url(&pool, &read[0].pr_url, read[0].updated_at)
            .await
            .unwrap();
        let again = PullRequest::get_pending_sync(&pool).await.unwrap();
        assert_eq!(again.len(), 1);
        assert!(!again[0].skip_issue_sync);
        // A send made under the new state is acknowledged.
        PullRequest::mark_synced_by_url(&pool, &again[0].pr_url, again[0].updated_at)
            .await
            .unwrap();
        assert_eq!(pending(&pool).await, 0);
    }

    #[tokio::test]
    async fn an_acknowledgement_cannot_consume_a_change_within_the_same_millisecond() {
        let pool = pool().await;
        let pr = row(&pool, Uuid::new_v4(), 22, MergeStatus::Closed).await;
        PullRequest::mark_synced(&pool, &pr.id).await.unwrap();
        let closed = chrono::Utc::now();
        let reopened = closed + chrono::Duration::microseconds(100);
        let set = |at: chrono::DateTime<chrono::Utc>, status: &'static str| {
            sqlx::query("UPDATE pull_requests SET updated_at = ?, pr_status = ? WHERE id = ?")
                .bind(at)
                .bind(status)
                .bind(pr.id.clone())
        };
        set(closed, "closed").execute(&pool).await.unwrap();
        // The closed row is sent; before it is acknowledged the PR reopens,
        // inside the same millisecond.
        set(reopened, "open").execute(&pool).await.unwrap();
        PullRequest::mark_synced_by_url(&pool, &pr.pr_url, closed)
            .await
            .unwrap();
        assert_eq!(pending(&pool).await, 1, "the reopen is still to be sent");
        PullRequest::mark_synced_by_url(&pool, &pr.pr_url, reopened)
            .await
            .unwrap();
        assert_eq!(pending(&pool).await, 0);
    }

    #[tokio::test]
    async fn a_new_pending_hold_makes_an_earlier_read_of_a_sibling_merge_stale() {
        let pool = pool().await;
        let ws = Uuid::new_v4();
        let first = registered_row(&pool, ws, 30, MergeStatus::Merged).await;
        let second = registered_row(&pool, ws, 31, MergeStatus::Open).await;
        // The sweep reads merge #30 (nothing pending, evaluated).
        let read = PullRequest::get_pending_sync(&pool).await.unwrap();
        let read_first = read.iter().find(|r| r.pr_url == first.pr_url).unwrap();
        assert!(!read_first.skip_issue_sync);
        // Meanwhile #31 merges and is recorded held, so #30 must now go out
        // unevaluated.
        PullRequest::record_merge(&pool, &second.pr_url, chrono::Utc::now(), None)
            .await
            .unwrap();
        PullRequest::mark_synced_by_url(&pool, &read_first.pr_url, read_first.updated_at)
            .await
            .unwrap();
        let after = PullRequest::get_pending_sync(&pool).await.unwrap();
        let again = after.iter().find(|r| r.pr_url == first.pr_url).unwrap();
        assert!(again.skip_issue_sync, "{after:?}");
    }

    #[tokio::test]
    async fn an_evaluated_merge_waits_for_an_unevaluated_one_that_failed() {
        let pool = pool().await;
        let ws = Uuid::new_v4();
        let held = registered_row(&pool, ws, 34, MergeStatus::Merged).await;
        registered_row(&pool, ws, 35, MergeStatus::Merged).await;
        set_hold(&pool, &held, Some("open_sibling")).await;
        // Merge #35 is sent evaluated only if #34 reached the remote first.
        // (The flag makes every row of the workspace skip while the hold
        // stands, so give #35 a later merge time to be evaluated.)
        sqlx::query("UPDATE pull_requests SET merged_at = ? WHERE pr_url LIKE '%/34'")
            .bind(chrono::Utc::now() - chrono::Duration::hours(1))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE pull_requests SET merged_at = ? WHERE pr_url LIKE '%/35'")
            .bind(chrono::Utc::now())
            .execute(&pool)
            .await
            .unwrap();
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let failing = fail.clone();
        let (url, log) = fake_remote(move |method, path| {
            let _ = path;
            if method == "PATCH" && failing.load(std::sync::atomic::Ordering::SeqCst) {
                500
            } else {
                200
            }
        })
        .await;
        let (client, _dir) = client(&url);
        sync_pending_rows(&pool, &client).await;
        {
            let log = log.lock().unwrap();
            assert!(log.iter().any(|l| l.contains("pull/34")), "{log:?}");
            assert!(log.iter().all(|l| !l.contains("pull/35")), "{log:?}");
        }
        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        sync_pending_rows(&pool, &client).await;
        assert_eq!(unsynced(&pool).await, 0);
    }

    #[tokio::test]
    async fn merge_sent_without_evaluation_does_not_wait_for_a_failing_sibling() {
        let pool = pool().await;
        let ws = Uuid::new_v4();
        let merged = registered_row(&pool, ws, 32, MergeStatus::Merged).await;
        registered_row(&pool, ws, 33, MergeStatus::Closed).await;
        set_hold(&pool, &merged, Some("pending")).await;
        let (url, log) = fake_remote(|method, _| if method == "PATCH" { 500 } else { 200 }).await;
        let (client, _dir) = client(&url);
        sync_pending_rows(&pool, &client).await;
        let log = log.lock().unwrap();
        assert!(log.iter().any(|l| l.contains("pull/33")), "{log:?}");
        assert!(log.iter().any(|l| l.contains("pull/32")), "{log:?}");
    }

    #[tokio::test]
    async fn pending_hold_becoming_open_sibling_stays_skipped_for_every_row() {
        let pool = pool().await;
        let ws = Uuid::new_v4();
        let merged = registered_row(&pool, ws, 11, MergeStatus::Merged).await;
        // (A linked open PR would release the hold; a closed one does not.)
        let open = registered_row(&pool, ws, 12, MergeStatus::Closed).await;
        set_hold(&pool, &merged, Some("pending")).await;
        let before = PullRequest::get_pending_sync(&pool).await.unwrap();
        let flag = |rows: &[db::models::pull_request::PendingPr], url: &str| {
            rows.iter()
                .find(|r| r.pr_url == url)
                .unwrap()
                .skip_issue_sync
        };
        // Only the merge is sent unevaluated while pending; the other row is not.
        assert!(flag(&before, &merged.pr_url));
        assert!(!flag(&before, &open.pr_url));
        // An unlinked open PR is confirmed: the hold is terminal and covers all.
        db::models::pr_discovery::apply_discoveries(
            &pool,
            ws,
            &[db::models::pr_discovery::RepoDiscovery {
                repo_id: Uuid::new_v4(),
                lookup: db::models::pr_discovery::RepoLookup::OpenSibling,
            }],
            std::slice::from_ref(&merged.pr_url),
        )
        .await
        .unwrap();
        let after = PullRequest::get_pending_sync(&pool).await.unwrap();
        assert!(flag(&after, &merged.pr_url) && flag(&after, &open.pr_url));
        // The open row's flag changed under it, so its earlier read is stale.
        PullRequest::mark_synced_by_url(
            &pool,
            &open.pr_url,
            before
                .iter()
                .find(|r| r.pr_url == open.pr_url)
                .unwrap()
                .updated_at,
        )
        .await
        .unwrap();
        assert_eq!(pending(&pool).await, 2);
    }

    #[tokio::test]
    async fn open_sibling_workspace_is_sent_without_reevaluating_its_issue() {
        let pool = pool().await;
        let ws = Uuid::new_v4();
        let merged = registered_row(&pool, ws, 11, MergeStatus::Merged).await;
        registered_row(&pool, ws, 13, MergeStatus::Merged).await;
        set_hold(&pool, &merged, Some("open_sibling")).await;
        let (url, log) = fake_remote(|_, _| 200).await;
        let (client, _dir) = client(&url);
        sync_pending_rows(&pool, &client).await;
        assert_eq!(unsynced(&pool).await, 0);
        let log = log.lock().unwrap();
        let skips = |needle: &str| {
            log.iter()
                .filter(|l| l.contains(needle) && !l.contains("/exists"))
                .map(|l| l.contains("\"skip_issue_sync\":true"))
                .collect::<Vec<_>>()
        };
        let held = skips("pull/11");
        assert!(!held.is_empty() && held.iter().all(|s| *s), "{log:?}");
        // The unlinked open PR concerns the whole workspace, so a retry of any
        // of its rows is also sent without re-evaluating the issue.
        let other = skips("pull/13");
        assert!(!other.is_empty() && other.iter().all(|s| *s), "{log:?}");
    }

    #[tokio::test]
    async fn link_reset_registers_a_synced_row_again_with_the_put() {
        let pool = pool().await;
        let ws = Uuid::new_v4();
        registered_row(&pool, ws, 20, MergeStatus::Open).await;
        sync_pending_rows(&pool, &client("http://127.0.0.1:9").0).await;
        PullRequest::reset_sync_for_workspace(&pool, ws)
            .await
            .unwrap();
        assert_eq!(pending(&pool).await, 1);
        let (url, log) = fake_remote(|_, _| 200).await;
        let (client, _dir) = client(&url);
        sync_pending_rows(&pool, &client).await;
        assert_eq!(pending(&pool).await, 0);
        assert!(log.lock().unwrap().iter().any(|l| l.starts_with("PUT ")));
    }

    #[tokio::test]
    async fn an_acknowledgement_that_started_before_a_reset_cannot_consume_it() {
        let pool = pool().await;
        let ws = Uuid::new_v4();
        let pr = row(&pool, ws, 21, MergeStatus::Open).await;
        let observed = PullRequest::find_by_url(&pool, &pr.pr_url)
            .await
            .unwrap()
            .unwrap()
            .updated_at;
        PullRequest::reset_sync_for_workspace(&pool, ws)
            .await
            .unwrap();
        PullRequest::mark_synced_by_url(&pool, &pr.pr_url, observed)
            .await
            .unwrap();
        assert_eq!(pending(&pool).await, 1);
        let row = PullRequest::find_by_url(&pool, &pr.pr_url)
            .await
            .unwrap()
            .unwrap();
        assert!(row.synced_at.is_none(), "still a first registration");
    }

    #[tokio::test]
    async fn hold_in_another_workspace_does_not_change_what_is_sent() {
        let pool = pool().await;
        let held = registered_row(&pool, Uuid::new_v4(), 14, MergeStatus::Merged).await;
        set_hold(&pool, &held, Some("pending")).await;
        registered_row(&pool, Uuid::new_v4(), 15, MergeStatus::Merged).await;
        let (url, log) = fake_remote(|_, _| 200).await;
        let (client, _dir) = client(&url);
        sync_pending_rows(&pool, &client).await;
        assert_eq!(unsynced(&pool).await, 0);
        let log = log.lock().unwrap();
        assert!(skip_flags(&log, "pull/14").iter().all(|f| *f), "{log:?}");
        let other = skip_flags(&log, "pull/15");
        assert!(!other.is_empty() && other.iter().all(|f| !*f), "{log:?}");
    }

    #[tokio::test]
    async fn record_merge_hold_survives_a_new_pool_and_is_sent_unevaluated() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("db.sqlite");
        let open = |file: &std::path::Path| {
            sqlx::sqlite::SqlitePoolOptions::new().connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(file)
                    .create_if_missing(true),
            )
        };
        let ws = Uuid::new_v4();
        let url = {
            let pool = open(&file).await.unwrap();
            sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
            let pr = registered_row(&pool, ws, 16, MergeStatus::Open).await;
            PullRequest::record_merge(&pool, &pr.pr_url, chrono::Utc::now(), None)
                .await
                .unwrap();
            pool.close().await;
            pr.pr_url
        };
        // "Restart": a new pool over the same file sees the hold: the merge is
        // sent, but never evaluated, and stays held for its decision.
        let pool = open(&file).await.unwrap();
        let (remote, log) = fake_remote(|_, _| 200).await;
        let (client, _dir) = client(&remote);
        sync_pending_rows(&pool, &client).await;
        {
            let log = log.lock().unwrap();
            let flags = skip_flags(&log, "pull/16");
            assert!(!flags.is_empty() && flags.iter().all(|f| *f), "{log:?}");
        }
        assert_eq!(held_count(&pool).await, 1);
        let row = PullRequest::find_by_url(&pool, &url)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(row.pr_status, MergeStatus::Merged));
    }

    #[tokio::test]
    async fn first_sync_of_a_merged_row_puts_then_patches_linked_issues() {
        let pool = pool().await;
        row(&pool, Uuid::new_v4(), 12, MergeStatus::Merged).await;
        let (url, log) = fake_remote(|_, _| 200).await;
        let (client, _dir) = client(&url);
        sync_pending_rows(&pool, &client).await;
        assert_eq!(pending(&pool).await, 0);
        let log = log.lock().unwrap();
        let put = log.iter().position(|l| l.starts_with("PUT ")).unwrap();
        let patch = log.iter().position(|l| l.starts_with("PATCH ")).unwrap();
        assert!(put < patch, "{log:?}");
    }
}
