//! Pure decision logic for discovering pull requests opened outside the app.
//!
//! Nothing here performs I/O. A PR attaches to a workspace only on an exact
//! identity match; any doubt means "do not attach".

use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
    path::Path,
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use db::models::pr_discovery::RepoLookup;
use git::GitService;
use git_host::{PrDiscovery, PrDiscoveryCandidate};
use utils::github_credentials::parse_github_repo;
use uuid::Uuid;

/// Minimum time between lookups for one workspace.
pub const DISCOVERY_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Most workspaces started per monitor tick.
pub const DISCOVERY_BATCH: usize = 8;
/// Most provider calls (repositories) per monitor tick, across workspaces. A
/// workspace with more repositories than this finishes over several ticks.
pub const DISCOVERY_REPO_BUDGET: usize = 8;

#[derive(Debug, Clone)]
pub enum Selection {
    /// Exactly one matching PR.
    Attach(PrDiscoveryCandidate),
    /// No candidate matched.
    None,
    /// More than one matched; nothing is ranked or attached.
    Ambiguous(usize),
    /// Exactly one matched and it is already tracked: its state may need a
    /// refresh, but no row is added.
    Tracked(PrDiscoveryCandidate),
}

/// Identity of a lookup: `owner/repo` of the base repository (lowercased) and
/// the exact head branch.
pub fn identity(base_owner: &str, base_repo: &str, branch: &str) -> (String, String) {
    (
        format!("{base_owner}/{base_repo}").to_ascii_lowercase(),
        branch.to_string(),
    )
}

/// Choose the PR for `branch`.
///
/// * the lookup ran on github.com and the PR URL belongs to the looked-up repo,
/// * the head repository equals `expected_head_repo` (`owner/name`, ASCII
///   case-insensitive), so fork PRs with the same branch name are skipped,
/// * the head branch equals `branch` exactly,
/// * the PR was created at or after the workspace (stale or reused branches),
/// * URLs in `known_urls` (already tracked for this workspace and repo) are
///   reported as `Tracked` only after resolving ambiguity across all matching
///   PRs, so a tracked side PR never hides the workspace PR.
///
/// Missing identity (no head repo, no creation time) is never guessed.
pub fn select_candidate(
    lookup: &PrDiscovery,
    expected_head_repo: &str,
    branch: &str,
    workspace_created_at: DateTime<Utc>,
    known_urls: &HashSet<String>,
) -> Selection {
    if !lookup.host.eq_ignore_ascii_case("github.com") {
        return Selection::None;
    }
    let mut seen = HashSet::new();
    let mut matches: Vec<&PrDiscoveryCandidate> = Vec::new();
    for candidate in &lookup.candidates {
        let pr = &candidate.pr;
        if pr.head_branch.is_empty() || pr.head_branch != branch {
            continue;
        }
        let Some(head_repo) = candidate.head_repo.as_deref() else {
            continue;
        };
        if !head_repo.eq_ignore_ascii_case(expected_head_repo) {
            continue;
        }
        let Some(created_at) = candidate.created_at else {
            continue;
        };
        if created_at < workspace_created_at {
            continue;
        }
        let in_lookup_repo = parse_github_repo(&pr.url).is_some_and(|r| {
            r.owner.eq_ignore_ascii_case(&lookup.owner) && r.repo.eq_ignore_ascii_case(&lookup.repo)
        });
        if !in_lookup_repo || !seen.insert(pr.url.clone()) {
            continue;
        }
        matches.push(candidate);
    }
    match matches.len() {
        0 => Selection::None,
        1 if known_urls.contains(&matches[0].pr.url) => Selection::Tracked(matches[0].clone()),
        1 => Selection::Attach(matches[0].clone()),
        n => Selection::Ambiguous(n),
    }
}

/// Indices of keys that occur exactly once. A key shared by two or more
/// entries (duplicate registrations, or two workspaces on one branch) is
/// dropped so a PR can never attach to both.
pub fn unique_identities<K: Hash + Eq>(keys: &[K]) -> Vec<usize> {
    let mut counts: HashMap<&K, usize> = HashMap::new();
    for key in keys {
        *counts.entry(key).or_default() += 1;
    }
    keys.iter()
        .enumerate()
        .filter(|(_, key)| counts[key] == 1)
        .map(|(i, _)| i)
        .collect()
}

/// Keys due for a lookup: never checked, or last checked at least `interval`
/// ago. Never-checked first, then least recently checked; at most `batch`.
/// Ties keep input order, so every key is eventually reached.
pub fn due_for_discovery<K: Hash + Eq + Clone>(
    keys: &[K],
    last_checked: &HashMap<K, Instant>,
    now: Instant,
    interval: Duration,
    batch: usize,
) -> Vec<K> {
    let mut due: Vec<(Option<Instant>, &K)> = keys
        .iter()
        .filter_map(|key| match last_checked.get(key) {
            None => Some((None, key)),
            Some(at) if now.saturating_duration_since(*at) >= interval => Some((Some(*at), key)),
            Some(_) => None,
        })
        .collect();
    due.sort_by_key(|(at, _)| *at); // None sorts first; sort is stable
    due.into_iter()
        .take(batch)
        .map(|(_, k)| k.clone())
        .collect()
}

/// Remote identity of one workspace repo: where to look, and which head
/// repository a matching PR must come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub lookup_url: String,
    /// `owner/name` of the workspace branch's push remote.
    pub head_repo: String,
    /// `(base owner/repo lowercased, branch)`.
    pub identity: (String, String),
}

/// What the repository's git configuration says about discovery.
#[derive(Debug, Clone)]
pub enum Resolution {
    Target(ResolvedTarget),
    /// No GitHub remote exists (other provider, or a local-only checkout), so
    /// the repo can never hold a discoverable PR.
    Unsupported,
    /// Git could not be read, or the configuration is ambiguous.
    Indeterminate,
}

type GitHubRemote = (String, utils::github_credentials::GitHubRepoRef);

/// The single distinct GitHub remote among `remotes`: `Ok(None)` if there is
/// none, `Err` if two or more differ (never guessed between).
fn single_github_remote(remotes: &[git::GitRemote]) -> Result<Option<GitHubRemote>, ()> {
    let mut found: Vec<GitHubRemote> = Vec::new();
    for remote in remotes {
        if let Some(repo) = parse_github_repo(&remote.url) {
            let same = |other: &GitHubRemote| {
                other.1.owner.eq_ignore_ascii_case(&repo.owner)
                    && other.1.repo.eq_ignore_ascii_case(&repo.repo)
            };
            if !found.iter().any(same) {
                found.push((remote.url.clone(), repo));
            }
        }
    }
    match found.len() {
        0 => Ok(None),
        1 => Ok(found.pop()),
        _ => Err(()),
    }
}

/// The remote named by the `branch.<b>.remote` tracking config, else `origin`
/// (or the only remote). Never `remote.pushDefault`: that names where work is
/// pushed, not where the base branch lives.
fn tracking_or_default_remote(
    path: &Path,
    branch: &str,
    remotes: &[git::GitRemote],
) -> Result<Option<String>, ()> {
    let tracking = git_config(path, &format!("branch.{branch}.remote"))?.filter(|name| name != ".");
    Ok(tracking.or_else(|| match remotes {
        [only] => Some(only.name.clone()),
        _ => remotes
            .iter()
            .find(|r| r.name == "origin")
            .map(|r| r.name.clone()),
    }))
}

/// Where to look up PRs targeting `branch`: its own remote if that is a
/// github.com remote. A shared checkout or mirror often has a local-path
/// `origin`; then the single distinct GitHub remote among the others is used.
fn github_remote(
    path: &Path,
    branch: &str,
    remotes: &[git::GitRemote],
) -> Result<Option<GitHubRemote>, ()> {
    if let Some(name) = tracking_or_default_remote(path, branch, remotes)?
        && let Some(remote) = remotes.iter().find(|r| r.name == name)
        && let Some(repo) = parse_github_repo(&remote.url)
    {
        return Ok(Some((remote.url.clone(), repo)));
    }
    single_github_remote(remotes)
}

/// One value of `git config --get`: `Ok(None)` when unset, `Err` when git
/// cannot be read.
fn git_config(path: &Path, key: &str) -> Result<Option<String>, ()> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["config", "--get", key])
        .output()
        .map_err(|_| ())?;
    match out.status.code() {
        Some(0) => Ok(
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|v| !v.is_empty()),
        ),
        Some(1) => Ok(None),
        _ => Err(()),
    }
}

/// The repository `branch` is pushed to, resolved the way `git push` does:
/// `branch.<b>.pushRemote`, then `remote.pushDefault`, then the tracking
/// remote `branch.<b>.remote`, then `origin` (or the only remote).
///
/// A remote with its own `pushurl` may push anywhere, so it is ambiguous. An
/// explicit choice (pushRemote / pushDefault) that is not a GitHub remote is
/// ambiguous too; only an implicit one falls back to the single GitHub remote
/// of a mirror checkout. Ambiguity is `Err`: the repo is skipped, not guessed.
fn github_push_remote(
    path: &Path,
    branch: &str,
    remotes: &[git::GitRemote],
) -> Result<Option<GitHubRemote>, ()> {
    let explicit = match git_config(path, &format!("branch.{branch}.pushRemote"))? {
        Some(name) => Some(name),
        None => git_config(path, "remote.pushDefault")?,
    };
    let chosen = match explicit {
        Some(name) => Some((name, true)),
        None => tracking_or_default_remote(path, branch, remotes)?.map(|name| (name, false)),
    };
    let found = match chosen {
        Some((name, explicit)) => {
            let Some(remote) = remotes.iter().find(|r| r.name == name) else {
                return Err(()); // names a URL or a missing remote
            };
            match parse_github_repo(&remote.url) {
                Some(repo) => Some((name, (remote.url.clone(), repo))),
                None if explicit => return Err(()),
                None => single_github_remote(remotes)?.map(|found| {
                    let name = remotes
                        .iter()
                        .find(|r| r.url == found.0)
                        .map_or(name, |r| r.name.clone());
                    (name, found)
                }),
            }
        }
        None => single_github_remote(remotes)?.map(|found| {
            let name = remotes
                .iter()
                .find(|r| r.url == found.0)
                .map_or_else(String::new, |r| r.name.clone());
            (name, found)
        }),
    };
    let Some((name, found)) = found else {
        return Ok(None);
    };
    if git_config(path, &format!("remote.{name}.pushurl"))?.is_some() {
        return Err(());
    }
    Ok(Some(found))
}

/// Resolve where to look for `workspace_branch`'s PR from the real git
/// configuration of the checkout at `path`.
pub fn resolve_target(
    git: &GitService,
    path: &Path,
    target_branch: &str,
    workspace_branch: &str,
) -> Resolution {
    let Ok(remotes) = git.list_remotes(path) else {
        return Resolution::Indeterminate;
    };
    let lookup = github_remote(path, target_branch, &remotes);
    let push = github_push_remote(path, workspace_branch, &remotes);
    match (lookup, push) {
        (Ok(Some((lookup_url, base))), Ok(Some((_, head)))) => Resolution::Target(ResolvedTarget {
            identity: identity(&base.owner, &base.repo, workspace_branch),
            head_repo: format!("{}/{}", head.owner, head.repo),
            lookup_url,
        }),
        (Ok(None), Ok(None)) => Resolution::Unsupported,
        _ => Resolution::Indeterminate,
    }
}

/// Lookups gathered for workspaces whose repositories are visited over several
/// ticks.
///
/// A result is kept together with the exact target it was made for and is
/// reused only while the repo still resolves to that same, uniquely owned
/// target (`get`). A scan expires when it makes no progress for `max_age`, not
/// when it started, so a workspace with many repositories still finishes.
#[derive(Debug, Default)]
pub struct ScanBook {
    scans: HashMap<Uuid, Scan>,
}

#[derive(Debug)]
struct Scan {
    last_progress: Instant,
    results: HashMap<Uuid, (ResolvedTarget, RepoLookup)>,
}

impl ScanBook {
    /// Forget workspaces that are no longer eligible.
    pub fn retain(&mut self, keep: &[Uuid]) {
        self.scans.retain(|id, _| keep.contains(id));
    }

    pub fn clear(&mut self) {
        self.scans.clear();
    }

    /// Drop one workspace's partial scan, for a fresh start.
    pub fn discard(&mut self, workspace: Uuid) {
        self.scans.remove(&workspace);
    }

    /// Workspaces with an unfinished scan that is still making progress,
    /// oldest progress first.
    pub fn in_progress(&mut self, now: Instant, max_age: Duration) -> Vec<Uuid> {
        self.scans
            .retain(|_, s| now.saturating_duration_since(s.last_progress) < max_age);
        let mut open: Vec<(Instant, Uuid)> = self
            .scans
            .iter()
            .map(|(id, s)| (s.last_progress, *id))
            .collect();
        open.sort();
        open.into_iter().map(|(_, id)| id).collect()
    }

    /// The earlier lookup of `repo`, if it was made for exactly `target`.
    pub fn get(&self, workspace: Uuid, repo: Uuid, target: &ResolvedTarget) -> Option<&RepoLookup> {
        let (made_for, lookup) = self.scans.get(&workspace)?.results.get(&repo)?;
        (made_for == target).then_some(lookup)
    }

    pub fn record(
        &mut self,
        workspace: Uuid,
        repo: Uuid,
        target: ResolvedTarget,
        lookup: RepoLookup,
        now: Instant,
    ) {
        let scan = self.scans.entry(workspace).or_insert_with(|| Scan {
            last_progress: now,
            results: HashMap::new(),
        });
        scan.last_progress = now;
        scan.results.insert(repo, (target, lookup));
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use db::models::merge::MergeStatus;
    use git_host::PullRequestDetail;

    use super::*;

    fn ws_time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 10, 0, 0, 0).unwrap()
    }

    fn cand(n: i64, status: MergeStatus) -> PrDiscoveryCandidate {
        PrDiscoveryCandidate {
            pr: PullRequestDetail {
                number: n,
                url: format!("https://github.com/Org/Repo/pull/{n}"),
                status,
                merged_at: None,
                merge_commit_sha: None,
                title: "t".into(),
                base_branch: "main".into(),
                head_branch: "feat".into(),
            },
            head_repo: Some("org/repo".into()),
            created_at: Some(ws_time() + chrono::Duration::hours(1)),
        }
    }

    fn lookup(candidates: Vec<PrDiscoveryCandidate>) -> PrDiscovery {
        PrDiscovery {
            host: "github.com".into(),
            owner: "Org".into(),
            repo: "Repo".into(),
            candidates,
        }
    }

    fn select(candidates: Vec<PrDiscoveryCandidate>, known: &[&str]) -> Selection {
        let known = known.iter().map(|s| s.to_string()).collect();
        select_candidate(&lookup(candidates), "ORG/repo", "feat", ws_time(), &known)
    }

    #[test]
    fn single_match_attaches_case_insensitive_repo() {
        for status in [MergeStatus::Open, MergeStatus::Merged, MergeStatus::Closed] {
            assert!(matches!(
                select(vec![cand(1, status)], &[]),
                Selection::Attach(_)
            ));
        }
    }

    #[test]
    fn any_two_matches_are_ambiguous_in_every_state_mix() {
        let states = [MergeStatus::Open, MergeStatus::Merged, MergeStatus::Closed];
        for a in &states {
            for b in &states {
                let sel = select(vec![cand(1, a.clone()), cand(2, b.clone())], &[]);
                assert!(matches!(sel, Selection::Ambiguous(2)));
            }
        }
    }

    #[test]
    fn duplicate_url_counts_once() {
        let sel = select(
            vec![cand(1, MergeStatus::Open), cand(1, MergeStatus::Open)],
            &[],
        );
        assert!(matches!(sel, Selection::Attach(_)));
    }

    #[test]
    fn stale_pr_is_rejected_and_newer_attaches() {
        let mut stale = cand(1, MergeStatus::Merged);
        stale.created_at = Some(ws_time() - chrono::Duration::days(400));
        assert!(matches!(select(vec![stale.clone()], &[]), Selection::None));
        let sel = select(vec![stale, cand(2, MergeStatus::Open)], &[]);
        assert!(matches!(sel, Selection::Attach(c) if c.pr.number == 2));
    }

    #[test]
    fn missing_or_wrong_identity_is_skipped() {
        let mut no_repo = cand(1, MergeStatus::Open);
        no_repo.head_repo = None;
        let mut no_time = cand(2, MergeStatus::Open);
        no_time.created_at = None;
        let mut fork = cand(3, MergeStatus::Open);
        fork.head_repo = Some("someone/repo".into());
        let mut other_branch = cand(4, MergeStatus::Open);
        other_branch.pr.head_branch = "feat2".into();
        let mut case_branch = cand(5, MergeStatus::Open);
        case_branch.pr.head_branch = "Feat".into();
        let mut empty_branch = cand(6, MergeStatus::Open);
        empty_branch.pr.head_branch = String::new();
        let mut other_repo_url = cand(7, MergeStatus::Open);
        other_repo_url.pr.url = "https://github.com/Org/Other/pull/7".into();
        let sel = select(
            vec![
                no_repo,
                no_time,
                fork,
                other_branch,
                case_branch,
                empty_branch,
                other_repo_url,
            ],
            &[],
        );
        assert!(matches!(sel, Selection::None));
    }

    #[test]
    fn non_github_host_is_skipped() {
        let mut l = lookup(vec![cand(1, MergeStatus::Open)]);
        l.host = "ghe.example.com".into();
        let sel = select_candidate(&l, "org/repo", "feat", ws_time(), &HashSet::new());
        assert!(matches!(sel, Selection::None));
    }

    #[test]
    fn tracked_side_pr_does_not_hide_workspace_pr() {
        let tracked = cand(1, MergeStatus::Open).pr.url;
        let mut side = cand(1, MergeStatus::Open);
        side.pr.head_branch = "side".into();
        assert!(matches!(
            select(
                vec![cand(1, MergeStatus::Open), cand(2, MergeStatus::Merged)],
                &[tracked.as_str()]
            ),
            Selection::Ambiguous(2)
        ));
        let sel = select(vec![side, cand(2, MergeStatus::Open)], &[tracked.as_str()]);
        assert!(matches!(sel, Selection::Attach(c) if c.pr.number == 2));
        // Only the tracked one exists: nothing new to attach, state may refresh.
        assert!(matches!(
            select(vec![cand(1, MergeStatus::Open)], &[tracked.as_str()]),
            Selection::Tracked(c) if c.pr.number == 1
        ));
    }

    #[test]
    fn shared_identities_are_dropped() {
        let keys = vec![("a", "x"), ("b", "y"), ("a", "x"), ("c", "z")];
        assert_eq!(unique_identities(&keys), vec![1, 3]);
    }

    #[test]
    fn batch_rotation_reaches_every_key() {
        let keys: Vec<u32> = (0..20).collect();
        let mut last = HashMap::new();
        let start = Instant::now();
        let mut now = start;
        let mut reached = HashSet::new();
        for _ in 0..3 {
            let due = due_for_discovery(&keys, &last, now, DISCOVERY_INTERVAL, DISCOVERY_BATCH);
            assert!(due.len() <= DISCOVERY_BATCH);
            for k in due {
                reached.insert(k);
                last.insert(k, now);
            }
            now += Duration::from_secs(60);
        }
        assert_eq!(reached.len(), 20);
        // Nothing is due again until the interval passes; then oldest first.
        let due = due_for_discovery(&keys, &last, now, DISCOVERY_INTERVAL, DISCOVERY_BATCH);
        assert!(due.is_empty());
        now += DISCOVERY_INTERVAL;
        let due = due_for_discovery(&keys, &last, now, DISCOVERY_INTERVAL, DISCOVERY_BATCH);
        assert_eq!(due, (0..8).collect::<Vec<u32>>());
    }

    // ---- Remote resolution from real git configuration ----

    fn git_in(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// A checkout with `main` and `feat` branches and the given `(name, url)` remotes.
    fn checkout(remotes: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        git_in(p, &["init", "-q", "-b", "main"]);
        git_in(p, &["config", "user.email", "t@example.com"]);
        git_in(p, &["config", "user.name", "t"]);
        git_in(p, &["commit", "-q", "--allow-empty", "-m", "init"]);
        git_in(p, &["branch", "feat"]);
        for (name, url) in remotes {
            git_in(p, &["remote", "add", name, url]);
        }
        dir
    }

    fn resolve(dir: &tempfile::TempDir) -> Resolution {
        resolve_target(&GitService::new(), dir.path(), "main", "feat")
    }

    #[test]
    fn github_origin_resolves_to_a_target() {
        for url in [
            "https://github.com/Org/Repo.git",
            "git@github.com:Org/Repo.git",
            "ssh://git@github.com/Org/Repo",
        ] {
            let dir = checkout(&[("origin", url)]);
            let Resolution::Target(t) = resolve(&dir) else {
                panic!("{url} should resolve");
            };
            assert_eq!(t.identity, ("org/repo".into(), "feat".into()));
            assert_eq!(t.head_repo, "Org/Repo");
            assert_eq!(t.lookup_url, url);
        }
    }

    #[test]
    fn push_default_picks_the_remote_like_pr_creation_does() {
        // Without origin or pushDefault the push destination is a guess, so skip.
        let dir = checkout(&[
            ("upstream", "https://github.com/Org/Repo.git"),
            ("fork", "https://github.com/me/Repo.git"),
        ]);
        assert!(matches!(resolve(&dir), Resolution::Indeterminate));
        git_in(dir.path(), &["config", "remote.pushDefault", "upstream"]);
        // The base still has no single answer until the target branch names one.
        assert!(matches!(resolve(&dir), Resolution::Indeterminate));
        git_in(dir.path(), &["config", "branch.main.remote", "upstream"]);
        let Resolution::Target(t) = resolve(&dir) else {
            panic!("should resolve");
        };
        assert_eq!(t.identity.0, "org/repo");
        assert_eq!(t.head_repo, "Org/Repo");
    }

    #[test]
    fn shared_checkout_with_local_origin_uses_the_single_github_remote() {
        let dir = checkout(&[
            ("origin", "/srv/shared/repositories/abc"),
            ("github", "https://github.com/Org/Repo.git"),
        ]);
        let Resolution::Target(t) = resolve(&dir) else {
            panic!("mirror checkout should resolve through its GitHub remote");
        };
        assert_eq!(t.identity.0, "org/repo");
        assert_eq!(t.lookup_url, "https://github.com/Org/Repo.git");
    }

    #[test]
    fn local_only_or_other_provider_is_unsupported_not_indeterminate() {
        for remotes in [
            vec![],
            vec![("origin", "/srv/src/homelab")],
            vec![("origin", "https://gitlab.com/o/r.git")],
            vec![("origin", "https://ghe.example.com/o/r.git")],
        ] {
            let dir = checkout(&remotes);
            assert!(
                matches!(resolve(&dir), Resolution::Unsupported),
                "{remotes:?}"
            );
        }
    }

    #[test]
    fn unreadable_or_ambiguous_configuration_is_indeterminate() {
        let missing = std::path::Path::new("/nonexistent/vk-65aa");
        assert!(matches!(
            resolve_target(&GitService::new(), missing, "main", "feat"),
            Resolution::Indeterminate
        ));
        let dir = checkout(&[
            ("a-local", "/srv/src/homelab"),
            ("b", "https://github.com/Org/A.git"),
            ("c", "https://github.com/Org/B.git"),
        ]);
        assert!(matches!(resolve(&dir), Resolution::Indeterminate));
    }

    #[test]
    fn two_checkouts_of_one_branch_share_an_identity() {
        let a = checkout(&[("origin", "https://github.com/Org/Repo.git")]);
        let b = checkout(&[("origin", "git@github.com:org/repo.git")]);
        let keys: Vec<_> = [&a, &b]
            .iter()
            .map(|d| match resolve(d) {
                Resolution::Target(t) => t.identity,
                other => panic!("{other:?}"),
            })
            .collect();
        assert!(unique_identities(&keys).is_empty());
    }

    // ---- Push destination ----

    fn target_of(dir: &tempfile::TempDir) -> ResolvedTarget {
        match resolve(dir) {
            Resolution::Target(t) => t,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn branch_push_remote_beats_push_default_and_tracking() {
        let dir = checkout(&[
            ("origin", "https://github.com/Org/Repo.git"),
            ("fork", "https://github.com/me/Repo.git"),
            ("other", "https://github.com/x/Repo.git"),
        ]);
        git_in(dir.path(), &["config", "branch.feat.remote", "origin"]);
        // The base follows the target branch's own remote.
        git_in(dir.path(), &["config", "branch.main.remote", "origin"]);
        // Tracking remote alone: base lookup and head agree.
        assert_eq!(target_of(&dir).head_repo, "Org/Repo");
        git_in(dir.path(), &["config", "remote.pushDefault", "other"]);
        assert_eq!(target_of(&dir).head_repo, "x/Repo");
        git_in(dir.path(), &["config", "branch.feat.pushRemote", "fork"]);
        let t = target_of(&dir);
        assert_eq!(t.head_repo, "me/Repo");
        // The base lookup still follows the target branch, not the push.
        assert_eq!(t.identity, ("org/repo".into(), "feat".into()));
        assert_eq!(t.lookup_url, "https://github.com/Org/Repo.git");
    }

    #[test]
    fn push_url_or_unusable_explicit_remote_is_ambiguous() {
        let dir = checkout(&[("origin", "https://github.com/Org/Repo.git")]);
        git_in(
            dir.path(),
            &[
                "config",
                "remote.origin.pushurl",
                "git@github.com:me/Repo.git",
            ],
        );
        assert!(matches!(resolve(&dir), Resolution::Indeterminate));
        let dir = checkout(&[("origin", "https://github.com/Org/Repo.git")]);
        git_in(dir.path(), &["config", "branch.feat.pushRemote", "missing"]);
        assert!(matches!(resolve(&dir), Resolution::Indeterminate));
        let dir = checkout(&[
            ("origin", "https://github.com/Org/Repo.git"),
            ("mirror", "/srv/mirror"),
        ]);
        git_in(dir.path(), &["config", "remote.pushDefault", "mirror"]);
        assert!(matches!(resolve(&dir), Resolution::Indeterminate));
    }

    // ---- Scan book ----

    fn target(owner: &str) -> ResolvedTarget {
        ResolvedTarget {
            lookup_url: format!("https://github.com/{owner}/r.git"),
            head_repo: format!("{owner}/r"),
            identity: (format!("{owner}/r"), "feat".into()),
        }
    }

    #[test]
    fn scan_book_reuses_a_result_only_for_the_same_target() {
        let (ws, r1) = (Uuid::new_v4(), Uuid::new_v4());
        let mut book = ScanBook::default();
        book.record(ws, r1, target("a"), RepoLookup::NoMatch, Instant::now());
        assert!(book.get(ws, r1, &target("a")).is_some());
        // The remote changed, or the identity moved: look up again.
        assert!(book.get(ws, r1, &target("b")).is_none());
        book.discard(ws);
        assert!(book.get(ws, r1, &target("a")).is_none());
    }

    #[test]
    fn scan_expires_on_missing_progress_not_on_age() {
        let (ws, r1) = (Uuid::new_v4(), Uuid::new_v4());
        let start = Instant::now();
        let mut book = ScanBook::default();
        book.record(ws, r1, target("a"), RepoLookup::NoMatch, start);
        // A scan that keeps progressing outlives the interval many times over.
        let mut now = start;
        for _ in 0..12 {
            now += Duration::from_secs(60);
            assert_eq!(book.in_progress(now, DISCOVERY_INTERVAL), vec![ws]);
            book.record(ws, Uuid::new_v4(), target("a"), RepoLookup::NoMatch, now);
        }
        assert!(now.duration_since(start) > DISCOVERY_INTERVAL);
        // One that stalls for the whole interval is dropped.
        now += DISCOVERY_INTERVAL;
        assert!(book.in_progress(now, DISCOVERY_INTERVAL).is_empty());
        assert!(book.get(ws, r1, &target("a")).is_none());
    }
}
