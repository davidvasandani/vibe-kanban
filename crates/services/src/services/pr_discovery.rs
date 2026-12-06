//! Pure decision logic for discovering pull requests opened outside the app.
//!
//! Nothing here performs I/O. A PR attaches to a workspace only on an exact
//! identity match; any doubt means "do not attach".

use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use git_host::{PrDiscovery, PrDiscoveryCandidate};
use utils::github_credentials::parse_github_repo;

/// Minimum time between lookups for one workspace.
pub const DISCOVERY_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Most workspaces looked up per monitor tick.
pub const DISCOVERY_BATCH: usize = 8;

#[derive(Debug, Clone)]
pub enum Selection {
    /// Exactly one matching PR.
    Attach(PrDiscoveryCandidate),
    /// No candidate matched.
    None,
    /// More than one matched; nothing is ranked or attached.
    Ambiguous(usize),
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
///   skipped only after resolving ambiguity across all matching PRs.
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
        1 if known_urls.contains(&matches[0].pr.url) => Selection::None,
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
        // Only the tracked one exists: nothing new.
        assert!(matches!(
            select(vec![cand(1, MergeStatus::Open)], &[tracked.as_str()]),
            Selection::None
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
}
