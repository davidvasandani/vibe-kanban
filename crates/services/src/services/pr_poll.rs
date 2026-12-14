//! Policy for how often, and whether, the PR monitor may ask GitHub.
//!
//! Everything here is pure (time is passed in), so the rules are unit tested
//! without a provider: which PRs are due (tiering by workspace activity), how
//! much allowance must be left for users and agents (rate budget), and which
//! owners never succeed until their token changes (auth negative cache).
//!
//! Archived workspaces are *not* skipped. A human can still merge their PR, and
//! the merge drives remote issue status, so they are checked a few times a day.

use std::{
    collections::HashMap,
    hash::Hash,
    sync::Mutex,
    time::{Duration, Instant},
};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use db::models::execution_process::{ExecutionProcessStatus, LatestProcessInfo};
use git_host::{GitHostError, GitHubCredentials, PrReference, RateLimit, parse_pr_reference};

/// Activity within this window keeps a workspace's PR on the fast cadence.
pub const ACTIVE_WINDOW: ChronoDuration = ChronoDuration::hours(48);

/// Workspaces without activity for this long are idle. The workspace summary
/// uses the same cutoff to skip bulk `git status`.
pub fn idle_after() -> ChronoDuration {
    ChronoDuration::days(14)
}

/// The most recent moment the workspace did something: a still-running process
/// is current activity; otherwise the last finished process, falling back to
/// `workspace.updated_at` (touched on editor open / workspace access, not
/// worktree mtime).
pub fn last_workspace_activity(
    workspace_updated_at: DateTime<Utc>,
    latest: Option<&LatestProcessInfo>,
    now: DateTime<Utc>,
) -> DateTime<Utc> {
    match latest {
        Some(info) if info.status == ExecutionProcessStatus::Running => now,
        Some(info) => info.completed_at.unwrap_or(workspace_updated_at),
        None => workspace_updated_at,
    }
}

/// Like [`last_workspace_activity`] for rows read without a full process
/// record. `None` when there is no workspace at all.
pub fn activity_from_row(
    workspace_updated_at: Option<DateTime<Utc>>,
    latest_status: Option<ExecutionProcessStatus>,
    latest_completed_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let updated = workspace_updated_at?;
    Some(match latest_status {
        Some(ExecutionProcessStatus::Running) => now,
        Some(_) => latest_completed_at.unwrap_or(updated),
        None => updated,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PollTier {
    /// Running, or active in the last 48h.
    Active,
    /// Quiet for 48h to 14 days.
    Recent,
    /// Quiet for more than 14 days, or a PR without a workspace.
    Idle,
    /// Active GitHub App installation. Only affects tracked status checks.
    Webhook,
    /// The workspace is archived.
    Archived,
}

impl PollTier {
    /// How long a tracked PR may go unchecked.
    pub fn status_interval(self) -> Duration {
        match self {
            PollTier::Active => Duration::from_secs(60),
            PollTier::Recent => Duration::from_secs(10 * 60),
            PollTier::Idle | PollTier::Webhook => Duration::from_secs(60 * 60),
            PollTier::Archived => Duration::from_secs(6 * 60 * 60),
        }
    }

    /// How long a workspace may go without a PR discovery lookup. Discovery
    /// only covers non-archived workspaces; `Archived` is never due sooner than
    /// a status check would be.
    pub fn discovery_interval(self) -> Duration {
        match self {
            PollTier::Active => Duration::from_secs(5 * 60),
            PollTier::Recent => Duration::from_secs(30 * 60),
            PollTier::Idle | PollTier::Webhook | PollTier::Archived => {
                Duration::from_secs(2 * 60 * 60)
            }
        }
    }
}

/// Tier for a workspace. `last_activity` is `None` for a PR with no workspace,
/// which is treated as idle.
pub fn tier_for(
    archived: bool,
    last_activity: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> PollTier {
    if archived {
        return PollTier::Archived;
    }
    let Some(last) = last_activity else {
        return PollTier::Idle;
    };
    let quiet = now.signed_duration_since(last);
    if quiet <= ACTIVE_WINDOW {
        PollTier::Active
    } else if quiet <= idle_after() {
        PollTier::Recent
    } else {
        PollTier::Idle
    }
}

/// A check this much early still counts as due. The monitor ticks every 60s,
/// the same as the Active interval, and each pass stamps its own `now` after
/// its own query latency; without slack a few milliseconds of jitter would
/// skip every other tick.
pub const DUE_SLACK: Duration = Duration::from_secs(5);

/// Keys whose last check is older than their tier's interval (or that were
/// never checked), in input order.
pub fn due<K: Hash + Eq + Clone>(
    candidates: &[(K, PollTier)],
    checked: &HashMap<K, Instant>,
    now: Instant,
    interval: impl Fn(PollTier) -> Duration,
) -> Vec<K> {
    candidates
        .iter()
        .filter(|(key, tier)| {
            checked
                .get(key)
                .is_none_or(|at| now.saturating_duration_since(*at) + DUE_SLACK >= interval(*tier))
        })
        .map(|(key, _)| key.clone())
        .collect()
}

/// A last-checked stamp that makes a PR due again after `delay` instead of a
/// whole `interval`, for lookups that failed for a reason that may pass.
/// `None` when the interval is no longer than the delay (just leave it due).
pub fn retry_stamp(now: Instant, interval: Duration, delay: Duration) -> Option<Instant> {
    interval
        .checked_sub(delay)
        .filter(|elapsed| !elapsed.is_zero())
        .and_then(|elapsed| now.checked_sub(elapsed))
}

/// Below this share of the limit the monitor stops asking, so user-facing PR
/// actions and agents keep the rest.
pub const BUDGET_FLOOR_PERCENT: i64 = git_host::RATE_FLOOR_PERCENT;
/// Back-off when GitHub refuses a call without saying when it resets.
pub const DEFAULT_BACKOFF: ChronoDuration = ChronoDuration::minutes(5);
/// Limit assumed when a response did not report one.
const DEFAULT_LIMIT: i64 = 5000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admit {
    Go,
    /// Do not call GitHub for this credential before this time.
    Wait(DateTime<Utc>),
}

#[derive(Debug, Clone, Default)]
struct BudgetState {
    remaining: Option<i64>,
    limit: Option<i64>,
    reset_at: Option<DateTime<Utc>>,
    backoff_until: Option<DateTime<Utc>>,
}

/// Last known allowance per credential key (for example `github.com/acme`).
#[derive(Debug, Default)]
pub struct RateBudget {
    states: Mutex<HashMap<String, BudgetState>>,
}

impl RateBudget {
    /// Record what a response reported.
    pub fn observe(&self, key: &str, rate: RateLimit) {
        let mut states = self.states.lock().unwrap();
        let state = states.entry(key.to_owned()).or_default();
        state.remaining = Some(rate.remaining);
        state.limit = Some(rate.limit);
        state.reset_at = rate.reset_at;
    }

    /// GitHub refused a call for rate limit: back off until `reset_at`, or the
    /// default when it is unknown.
    pub fn rate_limited(&self, key: &str, reset_at: Option<DateTime<Utc>>, now: DateTime<Utc>) {
        let mut states = self.states.lock().unwrap();
        let state = states.entry(key.to_owned()).or_default();
        // The refusal rarely says when. The last response's reset is the
        // answer only if that response showed the allowance nearly spent; a
        // refusal with plenty left is a secondary limit, which that reset
        // says nothing about.
        let spent = match (state.remaining, state.limit) {
            (Some(remaining), Some(limit)) => RateLimit {
                limit,
                remaining,
                reset_at: state.reset_at,
            }
            .below_floor(),
            _ => false,
        };
        let until = reset_at
            .filter(|at| *at > now)
            .or(state.reset_at.filter(|at| spent && *at > now))
            .unwrap_or(now + DEFAULT_BACKOFF);
        state.backoff_until = Some(state.backoff_until.map_or(until, |old| old.max(until)));
    }

    /// Forget everything known (the credentials changed, so what was learned
    /// about the old ones says nothing about the new).
    pub fn clear(&self) {
        self.states.lock().unwrap().clear();
    }

    pub fn admit(&self, key: &str, now: DateTime<Utc>) -> Admit {
        let mut states = self.states.lock().unwrap();
        let Some(state) = states.get_mut(key) else {
            return Admit::Go;
        };
        if let Some(until) = state.backoff_until {
            if until > now {
                return Admit::Wait(until);
            }
            state.backoff_until = None;
        }
        // An allowance that has reset is no longer evidence of scarcity.
        if state.reset_at.is_some_and(|at| at <= now) {
            state.remaining = None;
            return Admit::Go;
        }
        if let (Some(remaining), Some(reset)) = (state.remaining, state.reset_at) {
            let known = RateLimit {
                limit: state.limit.unwrap_or(DEFAULT_LIMIT),
                remaining,
                reset_at: Some(reset),
            };
            if known.below_floor() {
                return Admit::Wait(reset);
            }
        }
        Admit::Go
    }
}

/// How long a cached rejection holds if the credentials never change.
pub const AUTH_BACKOFF: ChronoDuration = ChronoDuration::hours(6);

#[derive(Debug, Clone)]
struct AuthEntry {
    generation: u64,
    expires: DateTime<Utc>,
}

/// Owners (or repositories) whose credential is rejected or lacks access.
/// An entry stops holding when the credentials change (`generation`, bumped by
/// every Settings write to the owner tokens) or after [`AUTH_BACKOFF`].
#[derive(Debug, Default)]
pub struct AuthNegativeCache {
    entries: Mutex<HashMap<String, AuthEntry>>,
}

impl AuthNegativeCache {
    /// Remember a rejection. Returns `true` the first time (the caller logs
    /// then), `false` when it was already cached.
    pub fn record(&self, key: &str, generation: u64, now: DateTime<Utc>) -> bool {
        let mut entries = self.entries.lock().unwrap();
        let fresh = !entries
            .get(key)
            .is_some_and(|e| e.generation == generation && e.expires > now);
        if fresh {
            entries.insert(
                key.to_owned(),
                AuthEntry {
                    generation,
                    expires: now + AUTH_BACKOFF,
                },
            );
        }
        fresh
    }

    pub fn is_blocked(&self, key: &str, generation: u64, now: DateTime<Utc>) -> bool {
        let mut entries = self.entries.lock().unwrap();
        match entries.get(key) {
            Some(e) if e.generation == generation && e.expires > now => true,
            Some(_) => {
                entries.remove(key);
                false
            }
            None => false,
        }
    }
}

/// Negative-cache keys covering a PR URL: its owner and its repository.
pub fn auth_keys(pr_url: &str) -> Option<(String, String)> {
    match parse_pr_reference(pr_url) {
        Ok(PrReference::Url {
            host, owner, repo, ..
        }) => {
            let owner_key = format!("{host}/{owner}").to_ascii_lowercase();
            let repo_key = format!("{owner_key}/{repo}").to_ascii_lowercase();
            Some((owner_key, repo_key))
        }
        _ => None,
    }
}

/// The allowance a call spends, by the credential that will make it: an owner
/// with its own org token or App installation has its own; every other owner
/// shares the server's ambient login, so they share one budget.
pub fn credential_key(credentials: &GitHubCredentials, url: &str) -> String {
    match utils::github_credentials::parse_github_repo(url) {
        Some(target) if credentials.select_owner(Some(&target.owner)).is_org_token() => {
            format!("github.com/{}", target.owner).to_ascii_lowercase()
        }
        Some(_) => "ambient".to_owned(),
        // Another host or provider has an allowance of its own.
        None => budget_key(url),
    }
}

/// Whether the URL is on github.com, whose allowance the policy here protects.
/// Other providers (and Enterprise hosts) keep checking every tick, unthrottled.
pub fn is_github_com(url: &str) -> bool {
    utils::github_credentials::parse_github_repo(url).is_some()
}

/// Match by GitHub identity. Only the original stored URL ever reaches a provider.
pub fn github_pr(url: &str) -> Option<(String, i64)> {
    let PrReference::Url {
        host,
        owner,
        repo,
        number,
    } = parse_pr_reference(url).ok()?
    else {
        return None;
    };
    host.eq_ignore_ascii_case("github.com")
        .then(|| (format!("{owner}/{repo}").to_ascii_lowercase(), number))
}

/// Budget / negative-cache key for the owner of a github.com remote URL.
pub fn remote_owner_key(remote_url: &str) -> Option<String> {
    let target = utils::github_credentials::parse_github_repo(remote_url)?;
    Some(format!("github.com/{}", target.owner).to_ascii_lowercase())
}

/// Negative-cache key for a github.com remote's repository.
pub fn remote_repo_key(remote_url: &str) -> Option<String> {
    let target = utils::github_credentials::parse_github_repo(remote_url)?;
    Some(format!("github.com/{}/{}", target.owner, target.repo).to_ascii_lowercase())
}

/// The credential/budget key for a PR URL: its host and owner.
pub fn budget_key(pr_url: &str) -> String {
    // A URL that is not a PR URL of a known shape (another provider) gets its
    // own group: one provider and credential must never serve a different one.
    auth_keys(pr_url)
        .map(|(owner, _)| owner)
        .unwrap_or_else(|| format!("other/{pr_url}"))
}

/// Whether the failure comes from GitHub refusing the credential or access (as
/// opposed to a token that could not be read locally, which may pass).
pub fn is_permanent_auth_failure(error: &GitHostError) -> bool {
    match error {
        GitHostError::AuthFailed(message) => {
            !utils::github_credentials::is_unavailable_credential_message(message)
        }
        GitHostError::InsufficientPermissions(_) | GitHostError::RepoNotFoundOrNoAccess(_) => true,
        _ => false,
    }
}

/// The key to cache a failure under, if it is a permanent auth failure: a
/// rejected credential is the owner's; no access / not found is the
/// repository's (a deleted repo must not block its owner's others).
pub fn auth_failure_key(pr_url: &str, error: &GitHostError) -> Option<String> {
    let (owner, repo) = auth_keys(pr_url)?;
    match error {
        // A token that could not be read locally says nothing about GitHub's
        // view of it, and may be readable a minute later.
        GitHostError::AuthFailed(message)
            if utils::github_credentials::is_unavailable_credential_message(message) =>
        {
            None
        }
        GitHostError::AuthFailed(_) => Some(owner),
        GitHostError::InsufficientPermissions(_) | GitHostError::RepoNotFoundOrNoAccess(_) => {
            Some(repo)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use uuid::Uuid;

    use super::*;

    #[test]
    fn webhook_safety_pass_only_once_per_hour() {
        let start = Instant::now();
        let candidates = [("covered", PollTier::Webhook), ("active", PollTier::Active)];
        let checked = HashMap::from([("covered", start), ("active", start)]);
        for minute in 1..60 {
            assert_eq!(
                due(
                    &candidates,
                    &checked,
                    start + Duration::from_secs(minute * 60),
                    PollTier::status_interval
                ),
                ["active"]
            );
        }
        assert_eq!(
            due(
                &candidates,
                &checked,
                start + Duration::from_secs(3600),
                PollTier::status_interval
            ),
            ["covered", "active"]
        );
    }

    fn at(h: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 14, 12, 0, 0).unwrap() + ChronoDuration::hours(h)
    }

    fn process(
        status: ExecutionProcessStatus,
        completed: Option<DateTime<Utc>>,
    ) -> LatestProcessInfo {
        LatestProcessInfo {
            workspace_id: Uuid::nil(),
            execution_process_id: Uuid::nil(),
            session_id: Uuid::nil(),
            status,
            completed_at: completed,
        }
    }

    #[test]
    fn running_process_is_current_activity() {
        let now = at(0);
        let running = process(ExecutionProcessStatus::Running, None);
        assert_eq!(
            last_workspace_activity(now - ChronoDuration::days(90), Some(&running), now),
            now
        );
        let done = process(ExecutionProcessStatus::Completed, Some(at(-5)));
        assert_eq!(last_workspace_activity(at(-100), Some(&done), now), at(-5));
        assert_eq!(last_workspace_activity(at(-100), None, now), at(-100));
    }

    #[test]
    fn tiers_follow_activity() {
        let now = at(0);
        assert_eq!(tier_for(false, Some(now), now), PollTier::Active);
        assert_eq!(
            tier_for(false, Some(now - ChronoDuration::hours(47)), now),
            PollTier::Active
        );
        assert_eq!(
            tier_for(false, Some(now - ChronoDuration::hours(48)), now),
            PollTier::Active
        );
        assert_eq!(
            tier_for(false, Some(now - ChronoDuration::hours(49)), now),
            PollTier::Recent
        );
        assert_eq!(
            tier_for(false, Some(now - ChronoDuration::days(3)), now),
            PollTier::Recent
        );
        assert_eq!(
            tier_for(false, Some(now - ChronoDuration::days(14)), now),
            PollTier::Recent
        );
        assert_eq!(
            tier_for(false, Some(now - ChronoDuration::days(15)), now),
            PollTier::Idle
        );
        assert_eq!(tier_for(false, None, now), PollTier::Idle);
    }

    #[test]
    fn archived_wins_over_activity() {
        let now = at(0);
        assert_eq!(tier_for(true, Some(now), now), PollTier::Archived);
        assert_eq!(tier_for(true, None, now), PollTier::Archived);
    }

    #[test]
    fn intervals_are_ordered_and_archived_is_not_never() {
        assert_eq!(PollTier::Active.status_interval(), Duration::from_secs(60));
        assert!(PollTier::Recent.status_interval() > PollTier::Active.status_interval());
        assert!(PollTier::Idle.status_interval() > PollTier::Recent.status_interval());
        assert!(PollTier::Archived.status_interval() >= PollTier::Idle.status_interval());
        assert!(PollTier::Archived.status_interval() <= Duration::from_secs(24 * 60 * 60));
        assert!(PollTier::Idle.discovery_interval() > PollTier::Active.discovery_interval());
    }

    #[test]
    fn due_selects_by_tier_interval() {
        let start = Instant::now();
        let now = start + Duration::from_secs(3600);
        let candidates = vec![
            ("never", PollTier::Idle),
            ("active-fresh", PollTier::Active),
            ("active-stale", PollTier::Active),
            ("idle-fresh", PollTier::Idle),
            ("idle-stale", PollTier::Idle),
            ("archived", PollTier::Archived),
        ];
        let checked: HashMap<_, _> = [
            ("active-fresh", now - Duration::from_secs(30)),
            ("active-stale", now - Duration::from_secs(60)),
            ("idle-fresh", now - Duration::from_secs(3000)),
            ("idle-stale", now - Duration::from_secs(3600)),
            ("archived", now - Duration::from_secs(3600)),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            due(&candidates, &checked, now, PollTier::status_interval),
            vec!["never", "active-stale", "idle-stale"]
        );
    }

    #[test]
    fn tick_jitter_does_not_skip_an_active_check() {
        let now = Instant::now() + Duration::from_secs(600);
        let candidates = vec![("a", PollTier::Active)];
        let checked: HashMap<_, _> = [("a", now - Duration::from_millis(59_900))].into();
        assert_eq!(
            due(&candidates, &checked, now, PollTier::status_interval),
            vec!["a"]
        );
        let checked: HashMap<_, _> = [("a", now - Duration::from_secs(30))].into();
        assert!(due(&candidates, &checked, now, PollTier::status_interval).is_empty());
    }

    #[test]
    fn retry_stamps_make_a_check_due_after_the_delay() {
        let now = Instant::now() + Duration::from_secs(100_000);
        let delay = Duration::from_secs(300);
        // Long interval: stamped so that it is due after `delay`.
        let stamp = retry_stamp(now, PollTier::Archived.status_interval(), delay).unwrap();
        let candidates = vec![("a", PollTier::Archived)];
        let checked: HashMap<_, _> = [("a", stamp)].into();
        assert!(
            due(
                &candidates,
                &checked,
                now + delay - Duration::from_secs(20),
                PollTier::status_interval
            )
            .is_empty()
        );
        assert_eq!(
            due(
                &candidates,
                &checked,
                now + delay,
                PollTier::status_interval
            ),
            vec!["a"]
        );
        // Interval no longer than the delay: nothing to remember, due next tick.
        assert!(retry_stamp(now, PollTier::Active.status_interval(), delay).is_none());
    }

    fn rate(remaining: i64, reset: DateTime<Utc>) -> RateLimit {
        RateLimit {
            limit: 5000,
            remaining,
            reset_at: Some(reset),
        }
    }

    #[test]
    fn unknown_budget_is_admitted() {
        assert_eq!(
            RateBudget::default().admit("github.com/a", at(0)),
            Admit::Go
        );
    }

    #[test]
    fn floor_is_twenty_percent_of_the_limit() {
        let budget = RateBudget::default();
        budget.observe("k", rate(1000, at(1)));
        assert_eq!(
            budget.admit("k", at(0)),
            Admit::Go,
            "exactly 20% still goes"
        );
        budget.observe("k", rate(999, at(1)));
        assert_eq!(budget.admit("k", at(0)), Admit::Wait(at(1)));
    }

    #[test]
    fn budget_returns_after_the_reset() {
        let budget = RateBudget::default();
        budget.observe("k", rate(5, at(1)));
        assert_eq!(budget.admit("k", at(0)), Admit::Wait(at(1)));
        assert_eq!(budget.admit("k", at(1)), Admit::Go);
        assert_eq!(budget.admit("k", at(2)), Admit::Go);
    }

    #[test]
    fn clearing_forgets_an_exhausted_credential() {
        let budget = RateBudget::default();
        budget.observe("k", rate(0, at(5)));
        assert!(matches!(budget.admit("k", at(0)), Admit::Wait(_)));
        budget.clear();
        assert_eq!(budget.admit("k", at(0)), Admit::Go);
    }

    #[test]
    fn keys_are_independent() {
        let budget = RateBudget::default();
        budget.observe("a", rate(0, at(1)));
        assert_eq!(budget.admit("b", at(0)), Admit::Go);
        assert!(matches!(budget.admit("a", at(0)), Admit::Wait(_)));
    }

    #[test]
    fn a_refusal_backs_off_until_reset_or_five_minutes() {
        let budget = RateBudget::default();
        budget.rate_limited("k", Some(at(1)), at(0));
        assert_eq!(budget.admit("k", at(0)), Admit::Wait(at(1)));
        assert_eq!(budget.admit("k", at(1)), Admit::Go);

        // An earlier response already said when the allowance returns.
        let known = RateBudget::default();
        known.observe("k", rate(10, at(1)));
        known.rate_limited("k", None, at(0));
        assert_eq!(known.admit("k", at(0)), Admit::Wait(at(1)));
        // A refusal with plenty left is a secondary limit: the five-minute default.
        let secondary = RateBudget::default();
        secondary.observe("k", rate(4000, at(1)));
        secondary.rate_limited("k", None, at(0));
        assert_eq!(
            secondary.admit("k", at(0)),
            Admit::Wait(at(0) + DEFAULT_BACKOFF)
        );

        budget.rate_limited("u", None, at(0));
        assert_eq!(
            budget.admit("u", at(0)),
            Admit::Wait(at(0) + DEFAULT_BACKOFF)
        );
        // A reset time already in the past is not believed.
        budget.rate_limited("p", Some(at(-1)), at(0));
        assert_eq!(
            budget.admit("p", at(0)),
            Admit::Wait(at(0) + DEFAULT_BACKOFF)
        );
    }

    #[test]
    fn rejection_is_skipped_until_credentials_change() {
        let cache = AuthNegativeCache::default();
        assert!(!cache.is_blocked("github.com/acme", 1, at(0)));
        assert!(
            cache.record("github.com/acme", 1, at(0)),
            "first sighting logs"
        );
        assert!(
            !cache.record("github.com/acme", 1, at(1)),
            "later ones are silent"
        );
        assert!(cache.is_blocked("github.com/acme", 1, at(1)));
        // A Settings write bumps the generation: ask again.
        assert!(!cache.is_blocked("github.com/acme", 2, at(1)));
        assert!(cache.record("github.com/acme", 2, at(1)));
    }

    #[test]
    fn rejection_expires_after_the_long_backoff() {
        let cache = AuthNegativeCache::default();
        cache.record("k", 1, at(0));
        assert!(cache.is_blocked("k", 1, at(5)));
        assert!(!cache.is_blocked("k", 1, at(6)));
        assert!(cache.record("k", 1, at(6)), "a fresh rejection logs again");
    }

    #[test]
    fn owners_without_their_own_token_share_the_ambient_budget() {
        let credentials = GitHubCredentials::default();
        assert_eq!(
            credential_key(&credentials, "https://github.com/a/r/pull/1"),
            "ambient"
        );
        assert_eq!(
            credential_key(&credentials, "https://github.com/b/r/pull/1"),
            "ambient"
        );
        let azure = "https://dev.azure.com/org/p/_git/r/pullrequest/1";
        assert_eq!(
            credential_key(&credentials, azure),
            format!("other/{azure}"),
            "another provider never shares GitHub's allowance"
        );
        assert!(is_github_com("https://github.com/a/r/pull/1"));
        assert!(!is_github_com("https://ghe.example.com/a/r/pull/1"));
        assert!(!is_github_com(azure));
    }

    #[test]
    fn activity_rows_follow_the_summary_rules() {
        let now = at(0);
        assert_eq!(activity_from_row(None, None, None, now), None);
        assert_eq!(
            activity_from_row(
                Some(at(-9)),
                Some(ExecutionProcessStatus::Running),
                None,
                now
            ),
            Some(now)
        );
        assert_eq!(
            activity_from_row(
                Some(at(-9)),
                Some(ExecutionProcessStatus::Completed),
                Some(at(-2)),
                now
            ),
            Some(at(-2))
        );
        assert_eq!(
            activity_from_row(Some(at(-9)), None, None, now),
            Some(at(-9))
        );
    }

    #[test]
    fn remote_keys_name_owner_and_repo() {
        assert_eq!(
            remote_owner_key("git@github.com:Acme/Repo.git").as_deref(),
            Some("github.com/acme")
        );
        assert_eq!(
            remote_repo_key("https://github.com/Acme/Repo.git").as_deref(),
            Some("github.com/acme/repo")
        );
        assert_eq!(remote_owner_key("https://example.com/a/b"), None);
    }

    #[test]
    fn an_unreadable_token_is_not_a_rejection() {
        let url = "https://github.com/acme/r/pull/9";
        let unavailable = GitHostError::AuthFailed(
            "the acme org token is configured but unavailable (Settings): vault down".into(),
        );
        assert_eq!(auth_failure_key(url, &unavailable), None);
    }

    #[test]
    fn failures_key_on_owner_or_repository() {
        let url = "https://github.com/DavidVasandani/Teemay/pull/9";
        assert_eq!(
            auth_failure_key(url, &GitHostError::AuthFailed("x".into())).as_deref(),
            Some("github.com/davidvasandani")
        );
        assert_eq!(
            auth_failure_key(url, &GitHostError::RepoNotFoundOrNoAccess("x".into())).as_deref(),
            Some("github.com/davidvasandani/teemay")
        );
        assert_eq!(
            auth_failure_key(url, &GitHostError::InsufficientPermissions("x".into())).as_deref(),
            Some("github.com/davidvasandani/teemay")
        );
        assert_eq!(
            auth_failure_key(url, &GitHostError::PullRequest("x".into())),
            None
        );
        let (owner, repo) = auth_keys(url).unwrap();
        assert_eq!(owner, "github.com/davidvasandani");
        assert_eq!(repo, "github.com/davidvasandani/teemay");
        assert_eq!(budget_key(url), owner);
    }
}
