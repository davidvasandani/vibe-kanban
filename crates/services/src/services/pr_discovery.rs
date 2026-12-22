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
use db::models::{
    merge::MergeStatus,
    pr_discovery::{DiscoveredPr, RepoLookup},
};
use git::GitService;
use git_host::{PrDiscovery, PrDiscoveryCandidate};
use utils::github_credentials::parse_github_repo;

/// Minimum time between lookups for one workspace.
pub const DISCOVERY_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Most workspaces started per monitor tick.
pub const DISCOVERY_BATCH: usize = 8;
/// Provider lookups in flight at once for one workspace.
pub const DISCOVERY_CONCURRENCY: usize = 4;
/// A hung provider CLI must not stall discovery for every other workspace.
pub const DISCOVERY_LOOKUP_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Clone)]
pub enum Selection {
    /// Exactly one matching PR.
    Attach(PrDiscoveryCandidate),
    /// No candidate matched.
    None,
    /// More than one matched, so ownership is uncertain and nothing is ranked
    /// or attached. `open` says whether any of them is actually open: that is a
    /// real sibling PR, whereas all-closed/merged candidates are only history.
    Ambiguous { count: usize, open: bool },
    /// Exactly one matched and it is already tracked: its state may need a
    /// refresh, but no row is added.
    Tracked(PrDiscoveryCandidate),
}

/// Identity of a lookup: the base repository `owner/repo` and the head
/// repository `owner/name` (both lowercased) and the exact head branch. Two
/// workspaces conflict only when one PR could belong to either.
pub fn identity(base: &str, head_repo: &str, branch: &str) -> (String, String) {
    (
        format!("{base}<-{head_repo}").to_ascii_lowercase(),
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
        // A PR already tracked here stays visible whenever it was opened
        // (it was linked on purpose), so a reopen is never missed.
        if created_at < workspace_created_at && !known_urls.contains(&pr.url) {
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
        count => Selection::Ambiguous {
            count,
            open: matches
                .iter()
                .any(|c| matches!(c.pr.status, MergeStatus::Open)),
        },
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

/// A repo of a workspace that is no longer active (archived, worktree
/// removed), kept only to answer "could this PR have been its?".
#[derive(Debug, Clone)]
pub struct Historical {
    pub branch: String,
    pub resolution: Resolution,
    /// Last moment the workspace could have opened a PR (its last update).
    pub ended_at: DateTime<Utc>,
}

/// Indices of repos that may attach a PR: a resolved target whose identity no
/// other repo shares, and whose branch name no unreadable repo might share.
/// `branches[i]` and `created_at[i]` are repo `i`'s workspace branch and
/// creation time.
///
/// Ownership is wider than archive eligibility: an archived workspace on the
/// same identity (or an unreadable repo on the same branch) still counts when
/// its lifetime overlaps the repo's workspace, i.e. it ended at or after the
/// workspace was created. A PR opened then passes the creation-time filter of
/// both, and archiving one must not hand the PR to the other. One that ended
/// before the workspace existed cannot have opened a PR the workspace would
/// match, so a reused branch name does not block for good.
pub fn attachable(
    branches: &[&str],
    created_at: &[DateTime<Utc>],
    resolved: &[Resolution],
    history: &[Historical],
) -> HashSet<usize> {
    let keys: Vec<(String, String)> = resolved
        .iter()
        .map(|r| match r {
            Resolution::Target(t) => t.identity.clone(),
            _ => (String::new(), String::new()),
        })
        .collect();
    let unreadable: HashSet<&str> = branches
        .iter()
        .zip(resolved)
        .filter(|(_, r)| matches!(r, Resolution::Indeterminate))
        .map(|(branch, _)| *branch)
        .collect();
    let shared_with_history = |i: usize| {
        history.iter().any(|h| {
            h.branch == branches[i]
                // `updated_at` can be stored to the second, so allow one.
                && h.ended_at + chrono::Duration::seconds(1) >= created_at[i]
                && match (&h.resolution, &resolved[i]) {
                    (Resolution::Indeterminate, _) => true,
                    (Resolution::Target(t), Resolution::Target(mine)) => {
                        t.identity == mine.identity
                    }
                    _ => false,
                }
        })
    };
    unique_identities(&keys)
        .into_iter()
        .filter(|i| matches!(resolved[*i], Resolution::Target(_)))
        .filter(|i| !unreadable.contains(branches[*i]))
        .filter(|i| !shared_with_history(*i))
        .collect()
}

/// What a provider lookup means for one repo, given whether it may attach.
///
/// Where ownership is shared (`may_attach == false`) nothing is attached, but
/// an open PR is still a live sibling and anything else is history. That holds
/// for a tracked PR too: a locally closed one can reopen between polls.
pub fn lookup_from_selection(selection: Selection, may_attach: bool) -> RepoLookup {
    let sibling = |open: bool| {
        if open {
            RepoLookup::OpenSibling
        } else {
            RepoLookup::NoMatch
        }
    };
    let discovered = |candidate: PrDiscoveryCandidate| DiscoveredPr {
        number: candidate.pr.number,
        url: candidate.pr.url,
        status: candidate.pr.status,
        merged_at: candidate.pr.merged_at,
        merge_commit_sha: candidate.pr.merge_commit_sha,
        base_branch: candidate.pr.base_branch,
    };
    match selection {
        Selection::None => RepoLookup::NoMatch,
        Selection::Attach(candidate) if may_attach => RepoLookup::Attach(discovered(candidate)),
        Selection::Tracked(candidate) if may_attach => RepoLookup::Tracked(discovered(candidate)),
        Selection::Attach(candidate) | Selection::Tracked(candidate) => {
            sibling(matches!(candidate.pr.status, MergeStatus::Open))
        }
        // Ownership is uncertain, so nothing attaches. Only an open candidate
        // is a real sibling PR; closed or merged ones are history.
        Selection::Ambiguous { open, .. } => sibling(open),
    }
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
    /// See `identity`.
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
    config: &ConfigSnapshot,
    branch: &str,
    remotes: &[git::GitRemote],
) -> Option<String> {
    let tracking = config
        .get(&format!("branch.{branch}.remote"))
        .filter(|name| name != ".");
    tracking.or_else(|| match remotes {
        [only] => Some(only.name.clone()),
        _ => remotes
            .iter()
            .find(|r| r.name == "origin")
            .map(|r| r.name.clone()),
    })
}

/// Where to look up PRs targeting `branch`: its own remote if that is a
/// github.com remote. A shared checkout or mirror often has a local-path
/// `origin`; then the single distinct GitHub remote among the others is used.
fn github_remote(
    git: &GitService,
    path: &Path,
    config: &ConfigSnapshot,
    branch: &str,
    remotes: &[git::GitRemote],
) -> Result<Option<GitHubRemote>, ()> {
    // A remote-tracking target such as `upstream/main` names its remote itself;
    // a local branch names it through its tracking configuration.
    // When git cannot resolve the ref (a pruned remote-tracking ref), the
    // remote the name starts with is still the one it names.
    // A local branch of that name (`release/main` beside a remote `release`)
    // is not a remote-tracking name: it follows its tracking configuration.
    let named = if let Ok(remote) = git.get_remote_from_branch_name(path, branch) {
        Some(remote)
    } else {
        let local = std::process::Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["show-ref", "--verify", "--quiet"])
            .arg(format!("refs/heads/{branch}"))
            .output()
            .map_err(|_| ())?;
        match local.status.code() {
            Some(0) => None,
            Some(1) => {
                let mut matching = remotes.iter().filter(|remote| {
                    branch
                        .strip_prefix(remote.name.as_str())
                        .is_some_and(|suffix| suffix.starts_with('/'))
                });
                let first = matching.next().cloned();
                if matching.next().is_some() {
                    return Err(());
                }
                first
            }
            _ => return Err(()),
        }
    };
    if let Some(remote) = named {
        if let Some(repo) = parse_github_repo(&remote.url) {
            return Ok(Some((remote.url, repo)));
        }
        if is_hosted_url(&remote.url) {
            return Ok(None);
        }
        return single_github_remote(remotes);
    }
    if let Some(name) = tracking_or_default_remote(config, branch, remotes)
        && let Some(remote) = remotes.iter().find(|r| r.name == name)
    {
        if let Some(repo) = parse_github_repo(&remote.url) {
            return Ok(Some((remote.url.clone(), repo)));
        }
        // The base lives on another host (GitLab, GHE): it is not a GitHub
        // base, and an unrelated GitHub remote must not stand in for it. Only
        // a local-path remote (a mirror) falls through to the GitHub remote.
        if is_hosted_url(&remote.url) {
            return Ok(None);
        }
    }
    single_github_remote(remotes)
}

/// Whether `url` points at a remote host (`scheme://` or scp-like
/// `user@host:path`), as opposed to a local path.
fn is_hosted_url(url: &str) -> bool {
    if let Some((scheme, _)) = url.split_once("://") {
        return scheme != "file";
    }
    // scp-like `[user@]host:path`; a single letter is a drive, not a host.
    url.split_once(':')
        .is_some_and(|(host, _)| host.len() > 1 && !host.contains('/'))
}

/// Git matches the section and variable name case-insensitively but the
/// subsection exactly, so lowercase those two ends of `section.sub.var`.
fn normalize_key(key: &str) -> String {
    let (head, tail) = match key.split_once('.') {
        Some((section, rest)) => (section.to_ascii_lowercase(), rest),
        None => return key.to_ascii_lowercase(),
    };
    match tail.rsplit_once('.') {
        Some((sub, var)) => format!("{head}.{sub}.{}", var.to_ascii_lowercase()),
        None => format!("{head}.{}", tail.to_ascii_lowercase()),
    }
}

/// Every git configuration entry of a checkout, read with one
/// `git config --list -z` (all scopes, includes followed) so resolving a branch
/// does not spawn a process per key.
#[derive(Debug, Default)]
struct ConfigSnapshot {
    entries: HashMap<String, Vec<String>>,
}

impl ConfigSnapshot {
    /// `Err` when git cannot be read.
    fn read(path: &Path) -> Result<Self, ()> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["config", "--list", "-z"])
            .output()
            .map_err(|_| ())?;
        if !out.status.success() {
            return Err(());
        }
        Ok(Self::parse(&String::from_utf8_lossy(&out.stdout)))
    }

    /// `-z` output: `key\nvalue\0` per entry; a valueless key has no newline.
    fn parse(listing: &str) -> Self {
        let mut entries: HashMap<String, Vec<String>> = HashMap::new();
        for entry in listing.split('\0').filter(|e| !e.is_empty()) {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
            entries
                .entry(normalize_key(key))
                .or_default()
                .push(value.to_string());
        }
        Self { entries }
    }

    /// The value `git config --get` prints: the last one, `None` when unset
    /// or empty.
    fn get(&self, key: &str) -> Option<String> {
        self.entries
            .get(&normalize_key(key))
            .and_then(|values| values.last())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }

    /// How many values `key` has (`git config --get-all`).
    fn count(&self, key: &str) -> usize {
        self.entries.get(&normalize_key(key)).map_or(0, Vec::len)
    }
}

/// The repository `branch` is pushed to, resolved the way `git push` does:
/// `branch.<b>.pushRemote`, then `remote.pushDefault`, then the tracking
/// remote `branch.<b>.remote`, then `origin` (or the only remote).
///
/// A remote with its own `pushurl` pushes to those URLs (as git reports them,
/// rewrite rules applied): the head repository when they name one GitHub
/// repository, ambiguous otherwise. An explicit choice (pushRemote / pushDefault) that is not a GitHub remote is
/// ambiguous too; only an implicit one falls back to the single GitHub remote
/// of a mirror checkout. Ambiguity is `Err`: the repo is skipped, not guessed.
fn github_push_remote(
    path: &Path,
    config: &ConfigSnapshot,
    branch: &str,
    remotes: &[git::GitRemote],
) -> Result<Option<GitHubRemote>, ()> {
    let explicit = config
        .get(&format!("branch.{branch}.pushRemote"))
        .or_else(|| config.get("remote.pushDefault"));
    let chosen = match explicit {
        Some(name) => Some((name, true)),
        None => tracking_or_default_remote(config, branch, remotes).map(|name| (name, false)),
    };
    // The remote git pushes to, if it has push URLs of its own, decides the
    // head repository whatever its fetch URL is (a local mirror, another
    // host): a fallback to some other GitHub remote would name the wrong one.
    if let Some((name, _)) = &chosen
        && let Some(pushed) = explicit_push_repo(path, config, name)?
    {
        return Ok(Some(pushed));
    }
    let found = match chosen {
        Some((name, explicit)) => {
            let Some(remote) = remotes.iter().find(|r| r.name == name) else {
                return Err(()); // names a URL or a missing remote
            };
            match parse_github_repo(&remote.url) {
                Some(repo) => Some(((remote.url.clone(), repo), false)),
                // Another host's remote is a real, different destination: only
                // an implicit local-path remote (a mirror) falls back.
                None if explicit
                    || (is_hosted_url(&remote.url) && single_github_remote(remotes)?.is_some()) =>
                {
                    return Err(());
                }
                None => single_github_remote(remotes)?.map(|found| (found, true)),
            }
        }
        None => single_github_remote(remotes)?.map(|found| (found, true)),
    };
    let Some((found, fallback)) = found else {
        return Ok(None);
    };
    if !fallback {
        return Ok(Some(found));
    }
    // The fallback stands for every remote that fetches from this repository,
    // and any of them may be the one pushed to, each perhaps with push URLs of
    // its own: the head repository is known only when they all agree.
    let mut destinations: Vec<git::GitRemote> = Vec::new();
    for remote in remotes {
        let Some(fetch) = parse_github_repo(&remote.url) else {
            continue;
        };
        if !(fetch.owner.eq_ignore_ascii_case(&found.1.owner)
            && fetch.repo.eq_ignore_ascii_case(&found.1.repo))
        {
            continue;
        }
        match explicit_push_repo(path, config, &remote.name)? {
            Some((url, _)) => destinations.push(git::GitRemote {
                name: remote.name.clone(),
                url,
            }),
            None => destinations.push(remote.clone()),
        }
    }
    Ok(Some(single_github_remote(&destinations)?.unwrap_or(found)))
}

/// The single GitHub repository that `remote.<name>.pushurl` URLs name:
/// `Ok(None)` when the remote has no push URL, `Err` when they differ or any
/// is not a GitHub URL (the destination is then ambiguous).
fn explicit_push_repo(
    path: &Path,
    config: &ConfigSnapshot,
    name: &str,
) -> Result<Option<GitHubRemote>, ()> {
    // Several fetch URLs are pushed to all of them, like push URLs.
    let own_urls = config.get(&format!("remote.{name}.pushurl")).is_some()
        || config.count(&format!("remote.{name}.url")) > 1;
    if !own_urls {
        return Ok(None);
    }
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["remote", "get-url", "--push", "--all", name])
        .output()
        .map_err(|_| ())?;
    if !out.status.success() {
        return Err(());
    }
    let urls: Vec<git::GitRemote> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(|url| git::GitRemote {
            name: name.to_string(),
            url: url.to_string(),
        })
        .collect();
    let unparsed = urls
        .iter()
        .filter(|remote| parse_github_repo(&remote.url).is_none())
        .count();
    if urls.is_empty() || unparsed > 0 {
        return Err(());
    }
    single_github_remote(&urls)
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
    let Ok(config) = ConfigSnapshot::read(path) else {
        return Resolution::Indeterminate;
    };
    let lookup = github_remote(git, path, &config, target_branch, &remotes);
    let push = github_push_remote(path, &config, workspace_branch, &remotes);
    match (lookup, push) {
        (Ok(Some((lookup_url, base))), Ok(Some((_, head)))) => {
            let head_repo = format!("{}/{}", head.owner, head.repo);
            Resolution::Target(ResolvedTarget {
                identity: identity(
                    &format!("{}/{}", base.owner, base.repo),
                    &head_repo,
                    workspace_branch,
                ),
                head_repo,
                lookup_url,
            })
        }
        (Ok(None), _) => Resolution::Unsupported,
        _ => Resolution::Indeterminate,
    }
}

/// Size and modification time of a file, `None` when it does not exist.
type FileStamp = Option<(u64, Option<std::time::SystemTime>)>;

fn stamp(path: &Path) -> FileStamp {
    std::fs::metadata(path)
        .ok()
        .map(|m| (m.len(), m.modified().ok()))
}

/// Everything a resolution reads, as cheap `stat`s (no process): git
/// configuration files, `packed-refs`, and whether the target ref exists as a
/// loose ref. Includes outside these files are not tracked.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fingerprint {
    files: Vec<FileStamp>,
    target_refs: [bool; 2],
}

/// The checkout's own git directory: `<path>/.git` itself, or the target of a
/// linked worktree's `.git` file (`gitdir: <dir>`).
fn checkout_git_dir(path: &Path) -> Option<std::path::PathBuf> {
    let dot_git = path.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let dir = Path::new(text.strip_prefix("gitdir:")?.trim());
    Some(if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        path.join(dir)
    })
}

impl Fingerprint {
    fn of(path: &Path, common_dir: &Path, target_branch: &str) -> Self {
        let mut files = vec![
            stamp(&common_dir.join("config")),
            stamp(&common_dir.join("config.worktree")),
            // With extensions.worktreeConfig a linked checkout reads its own.
            checkout_git_dir(path).and_then(|dir| stamp(&dir.join("config.worktree"))),
            stamp(&common_dir.join("packed-refs")),
        ];
        if let Some(home) = std::env::var_os("HOME") {
            files.push(stamp(&Path::new(&home).join(".gitconfig")));
            files.push(stamp(&Path::new(&home).join(".config/git/config")));
        }
        for var in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"] {
            if let Some(file) = std::env::var_os(var) {
                files.push(stamp(Path::new(&file)));
            }
        }
        files.push(stamp(Path::new("/etc/gitconfig")));
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            files.push(stamp(&Path::new(&xdg).join("git/config")));
        }
        Self {
            files,
            target_refs: [
                common_dir.join("refs/heads").join(target_branch).exists(),
                common_dir.join("refs/remotes").join(target_branch).exists(),
            ],
        }
    }
}

type CacheKey = (std::path::PathBuf, String, String);

/// Reuses a repo's `Resolution` until the git state it was derived from
/// changes. `Indeterminate` is never cached (it may be transient).
#[derive(Debug, Default)]
pub struct ResolutionCache {
    entries: std::sync::Mutex<HashMap<CacheKey, (Fingerprint, Resolution)>>,
    used: std::sync::Mutex<HashSet<CacheKey>>,
    computed: std::sync::atomic::AtomicUsize,
}

impl ResolutionCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cached equivalent of [`resolve_target`].
    pub fn resolve(
        &self,
        git: &GitService,
        path: &Path,
        target_branch: &str,
        workspace_branch: &str,
    ) -> Resolution {
        let compute = || {
            self.computed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            resolve_target(git, path, target_branch, workspace_branch)
        };
        let Ok(common_dir) = git.get_common_dir(path) else {
            return compute();
        };
        let key = (
            path.to_path_buf(),
            target_branch.to_string(),
            workspace_branch.to_string(),
        );
        let fingerprint = Fingerprint::of(path, &common_dir, target_branch);
        self.used
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone());
        if let Some((seen, resolution)) = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            && *seen == fingerprint
        {
            return resolution.clone();
        }
        let resolution = compute();
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(resolution, Resolution::Indeterminate) {
            entries.remove(&key);
        } else {
            entries.insert(key, (fingerprint, resolution.clone()));
        }
        resolution
    }

    /// Drop entries not used since the last call: a full discovery pass has
    /// resolved every live repo, so the rest belong to gone workspaces.
    pub fn end_pass(&self) {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|key, _| used.contains(key));
        used.clear();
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
                assert!(matches!(sel, Selection::Ambiguous { count: 2, .. }));
            }
        }
    }

    #[test]
    fn a_tracked_pr_is_seen_even_when_it_predates_the_workspace() {
        let mut old = cand(1, MergeStatus::Open);
        old.created_at = Some(ws_time() - chrono::Duration::days(1));
        assert!(matches!(select(vec![old.clone()], &[]), Selection::None));
        assert!(matches!(
            select(vec![old.clone()], &[old.pr.url.as_str()]),
            Selection::Tracked(_)
        ));
        // Ambiguity still counts only PRs that could be the workspace's.
        assert!(matches!(
            select(vec![old.clone(), cand(2, MergeStatus::Open)], &[]),
            Selection::Attach(_)
        ));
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
            Selection::Ambiguous { count: 2, .. }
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
    fn unreadable_repo_on_the_same_branch_blocks_attachment() {
        let target = |repo: &str| {
            Resolution::Target(ResolvedTarget {
                lookup_url: String::new(),
                head_repo: repo.into(),
                identity: (format!("{repo}<-{repo}"), "feat".into()),
            })
        };
        let resolved = [target("o/a"), Resolution::Indeterminate, target("o/b")];
        let branches = ["feat", "feat", "other"];
        let created = [ws_time(); 3];
        let ok = attachable(&branches, &created, &resolved, &[]);
        assert!(!ok.contains(&0), "may share the unreadable repo's branch");
        assert!(ok.contains(&2));
        assert!(attachable(&["feat"], &[ws_time()], &[target("o/a")], &[]).contains(&0));
    }

    fn target_for(repo: &str) -> Resolution {
        Resolution::Target(ResolvedTarget {
            lookup_url: String::new(),
            head_repo: repo.into(),
            identity: identity(repo, repo, "feat"),
        })
    }

    fn history(resolution: Resolution, ended_after_creation: i64) -> Historical {
        Historical {
            branch: "feat".into(),
            resolution,
            ended_at: ws_time() + chrono::Duration::minutes(ended_after_creation),
        }
    }

    /// Reviewer reproduction: two workspaces from separate clones with the
    /// same base, head repo and branch; the first is archived. A CLI PR opened
    /// while both existed must not go to the survivor.
    #[test]
    fn an_archived_workspace_on_the_same_identity_still_blocks_attachment() {
        let live = [target_for("o/a")];
        let archived_after = history(target_for("o/a"), 5);
        let ok = attachable(&["feat"], &[ws_time()], &live, &[archived_after]);
        assert!(ok.is_empty());
        // Nothing to look at: the survivor attaches.
        assert!(attachable(&["feat"], &[ws_time()], &live, &[]).contains(&0));
    }

    #[test]
    fn history_blocks_only_when_it_could_have_opened_the_pr() {
        let live = [target_for("o/a")];
        let created = [ws_time() + chrono::Duration::minutes(10)];
        let run = |h: Historical| attachable(&["feat"], &created, &live, &[h]);
        // Ended before the live workspace existed: a reused branch name.
        assert!(run(history(target_for("o/a"), 5)).contains(&0));
        // Ended within the stored second of its creation: still overlap.
        assert!(run(history(target_for("o/a"), 10)).is_empty());
        let mut truncated = history(target_for("o/a"), 10);
        truncated.ended_at =
            ws_time() + chrono::Duration::minutes(10) - chrono::Duration::milliseconds(900);
        assert!(run(truncated).is_empty());
        // Ended exactly when / after it was created: overlap.
        assert!(run(history(target_for("o/a"), 10)).is_empty());
        assert!(run(history(target_for("o/a"), 30)).is_empty());
        // Another identity (fork) or provider can never be the same PR.
        assert!(run(history(target_for("o/b"), 30)).contains(&0));
        assert!(run(history(Resolution::Unsupported, 30)).contains(&0));
        // An archived repo whose git cannot be read may share the identity.
        assert!(run(history(Resolution::Indeterminate, 30)).is_empty());
        // Another branch name is irrelevant.
        let mut other = history(target_for("o/a"), 30);
        other.branch = "other".into();
        assert!(run(other).contains(&0));
    }

    fn pr_cand(status: MergeStatus) -> PrDiscoveryCandidate {
        cand(1, status)
    }

    #[test]
    fn shared_ownership_still_reports_open_siblings_including_tracked_reopens() {
        let is = |l: RepoLookup| match l {
            RepoLookup::OpenSibling => "sibling",
            RepoLookup::NoMatch => "none",
            RepoLookup::Attach(_) => "attach",
            RepoLookup::Tracked(_) => "tracked",
            _ => "other",
        };
        for (selection, may_attach, expected) in [
            (
                Selection::Attach(pr_cand(MergeStatus::Open)),
                true,
                "attach",
            ),
            (
                Selection::Attach(pr_cand(MergeStatus::Open)),
                false,
                "sibling",
            ),
            (
                Selection::Attach(pr_cand(MergeStatus::Merged)),
                false,
                "none",
            ),
            (
                Selection::Tracked(pr_cand(MergeStatus::Open)),
                true,
                "tracked",
            ),
            // A locally closed PR reopened on GitHub: still a live sibling.
            (
                Selection::Tracked(pr_cand(MergeStatus::Open)),
                false,
                "sibling",
            ),
            (
                Selection::Tracked(pr_cand(MergeStatus::Closed)),
                false,
                "none",
            ),
            (Selection::None, true, "none"),
            (
                Selection::Ambiguous {
                    count: 2,
                    open: true,
                },
                true,
                "sibling",
            ),
            (
                Selection::Ambiguous {
                    count: 2,
                    open: false,
                },
                true,
                "none",
            ),
        ] {
            let label = format!("{selection:?} attach={may_attach}");
            assert_eq!(
                is(lookup_from_selection(selection, may_attach)),
                expected,
                "{label}"
            );
        }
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
            assert_eq!(t.identity, ("org/repo<-org/repo".into(), "feat".into()));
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
        assert_eq!(t.identity.0, "org/repo<-org/repo");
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
        assert_eq!(t.identity.0, "org/repo<-org/repo");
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
        assert_eq!(t.identity, ("org/repo<-me/repo".into(), "feat".into()));
        assert_eq!(t.lookup_url, "https://github.com/Org/Repo.git");
    }

    #[test]
    fn push_urls_name_the_head_repository_when_unique() {
        let dir = checkout(&[("origin", "https://github.com/Org/Repo.git")]);
        // The same URL as the fetch URL (reviewer reproduction): not ambiguous.
        git_in(
            dir.path(),
            &[
                "config",
                "remote.origin.pushurl",
                "https://github.com/Org/Repo.git",
            ],
        );
        assert_eq!(target_of(&dir).head_repo, "Org/Repo");
        // A different single destination is the head repository.
        git_in(
            dir.path(),
            &[
                "config",
                "remote.origin.pushurl",
                "git@github.com:me/Fork.git",
            ],
        );
        let t = target_of(&dir);
        assert_eq!(t.head_repo, "me/Fork");
        assert_eq!(t.identity, ("org/repo<-me/fork".into(), "feat".into()));
        // The same destination listed twice (any spelling) is still one.
        git_in(
            dir.path(),
            &[
                "config",
                "--add",
                "remote.origin.pushurl",
                "https://github.com/ME/fork",
            ],
        );
        assert_eq!(target_of(&dir).head_repo, "me/Fork");
        // Rewrite rules apply, as git applies them when pushing.
        git_in(
            dir.path(),
            &["config", "url.https://github.com/me/.insteadOf", "mine:"],
        );
        git_in(
            dir.path(),
            &[
                "config",
                "--replace-all",
                "remote.origin.pushurl",
                "mine:Fork.git",
            ],
        );
        assert_eq!(target_of(&dir).head_repo, "me/Fork");
    }

    #[test]
    fn push_urls_of_the_pushed_remote_beat_a_github_fallback_remote() {
        // origin is a local mirror pushing to a fork; the only GitHub fetch
        // remote is `upstream`. Git pushes to the fork, not to upstream.
        let dir = checkout(&[
            ("origin", "/srv/shared/repositories/abc"),
            ("upstream", "https://github.com/Org/Repo.git"),
        ]);
        git_in(
            dir.path(),
            &[
                "config",
                "remote.origin.pushurl",
                "git@github.com:me/Repo.git",
            ],
        );
        git_in(
            dir.path(),
            &["update-ref", "refs/remotes/upstream/main", "HEAD"],
        );
        let Resolution::Target(t) =
            resolve_target(&GitService::new(), dir.path(), "upstream/main", "feat")
        else {
            panic!("should resolve");
        };
        assert_eq!(t.head_repo, "me/Repo");
        assert_eq!(t.identity.0, "org/repo<-me/repo");
        assert_eq!(t.lookup_url, "https://github.com/Org/Repo.git");
    }

    #[test]
    fn mirror_fallback_is_ambiguous_when_remotes_sharing_a_fetch_url_push_elsewhere() {
        let dir = checkout(&[
            ("origin", "/srv/shared/repositories/abc"),
            ("fork-a", "https://github.com/Org/Repo.git"),
            ("fork-b", "https://github.com/Org/Repo.git"),
        ]);
        git_in(
            dir.path(),
            &[
                "config",
                "remote.fork-a.pushurl",
                "git@github.com:alice/Repo.git",
            ],
        );
        git_in(
            dir.path(),
            &[
                "config",
                "remote.fork-b.pushurl",
                "git@github.com:bob/Repo.git",
            ],
        );
        assert!(matches!(resolve(&dir), Resolution::Indeterminate));
        // Agreeing destinations are one repository again.
        git_in(
            dir.path(),
            &[
                "config",
                "remote.fork-b.pushurl",
                "git@github.com:ALICE/Repo.git",
            ],
        );
        assert_eq!(target_of(&dir).head_repo, "alice/Repo");
    }

    #[test]
    fn several_fetch_urls_are_several_push_destinations() {
        let dir = checkout(&[("origin", "https://github.com/Org/Repo.git")]);
        git_in(
            dir.path(),
            &[
                "config",
                "--add",
                "remote.origin.url",
                "https://github.com/me/Repo.git",
            ],
        );
        assert!(matches!(resolve(&dir), Resolution::Indeterminate));
    }

    #[test]
    fn an_unused_remote_does_not_make_an_explicit_push_remote_ambiguous() {
        let dir = checkout(&[
            ("origin", "https://github.com/Org/Repo.git"),
            ("upstream", "https://github.com/Org/Repo.git"),
        ]);
        git_in(dir.path(), &["config", "branch.feat.pushRemote", "origin"]);
        git_in(
            dir.path(),
            &[
                "config",
                "remote.upstream.pushurl",
                "git@github.com:me/Repo.git",
            ],
        );
        assert_eq!(target_of(&dir).head_repo, "Org/Repo");
    }

    #[test]
    fn a_pruned_remote_tracking_target_still_names_its_remote() {
        let dir = checkout(&[
            ("origin", "https://github.com/me/Repo.git"),
            ("upstream", "https://github.com/Org/Repo.git"),
        ]);
        // No refs/remotes/upstream/main: git cannot resolve it.
        let Resolution::Target(t) =
            resolve_target(&GitService::new(), dir.path(), "upstream/main", "feat")
        else {
            panic!("should resolve");
        };
        assert_eq!(t.lookup_url, "https://github.com/Org/Repo.git");
        assert_eq!(t.identity.0, "org/repo<-me/repo");
    }

    #[test]
    fn a_local_branch_named_like_a_remote_path_follows_its_tracking_config() {
        let dir = checkout(&[
            ("origin", "https://github.com/Org/Repo.git"),
            ("release", "https://github.com/other/Repo.git"),
        ]);
        git_in(dir.path(), &["branch", "release/main"]);
        git_in(
            dir.path(),
            &["config", "branch.release/main.remote", "origin"],
        );
        let Resolution::Target(t) =
            resolve_target(&GitService::new(), dir.path(), "release/main", "feat")
        else {
            panic!("should resolve");
        };
        assert_eq!(t.lookup_url, "https://github.com/Org/Repo.git");
    }

    #[test]
    fn a_pruned_target_names_a_remote_whose_name_contains_a_slash() {
        let dir = checkout(&[
            ("origin", "https://github.com/me/Repo.git"),
            ("team/upstream", "https://github.com/Org/Repo.git"),
        ]);
        let Resolution::Target(t) =
            resolve_target(&GitService::new(), dir.path(), "team/upstream/main", "feat")
        else {
            panic!("should resolve");
        };
        assert_eq!(t.lookup_url, "https://github.com/Org/Repo.git");
    }

    #[test]
    fn differing_or_foreign_push_urls_are_ambiguous() {
        let dir = checkout(&[("origin", "https://github.com/Org/Repo.git")]);
        git_in(
            dir.path(),
            &[
                "config",
                "remote.origin.pushurl",
                "git@github.com:me/Repo.git",
            ],
        );
        git_in(
            dir.path(),
            &[
                "config",
                "--add",
                "remote.origin.pushurl",
                "git@github.com:you/Repo.git",
            ],
        );
        assert!(matches!(resolve(&dir), Resolution::Indeterminate));
        // One of the destinations is not GitHub.
        git_in(
            dir.path(),
            &[
                "config",
                "--replace-all",
                "remote.origin.pushurl",
                "git@github.com:me/Repo.git",
            ],
        );
        git_in(
            dir.path(),
            &[
                "config",
                "--add",
                "remote.origin.pushurl",
                "https://gitlab.com/me/Repo.git",
            ],
        );
        assert!(matches!(resolve(&dir), Resolution::Indeterminate));
    }

    #[test]
    fn unusable_explicit_remote_is_ambiguous() {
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

    #[test]
    fn remote_tracking_target_resolves_against_its_named_remote() {
        // A fork checkout: origin is the fork, the base lives on `upstream`.
        let dir = checkout(&[
            ("origin", "https://github.com/me/Repo.git"),
            ("upstream", "https://github.com/Org/Repo.git"),
        ]);
        git_in(
            dir.path(),
            &["update-ref", "refs/remotes/upstream/main", "HEAD"],
        );
        let Resolution::Target(t) =
            resolve_target(&GitService::new(), dir.path(), "upstream/main", "feat")
        else {
            panic!("should resolve");
        };
        assert_eq!(t.lookup_url, "https://github.com/Org/Repo.git");
        assert_eq!(t.identity.0, "org/repo<-me/repo");
        assert_eq!(t.head_repo, "me/Repo");
    }

    #[test]
    fn same_branch_pushed_to_different_forks_is_not_a_conflict() {
        let a = identity("org/repo", "alice/repo", "feat");
        let b = identity("Org/Repo", "bob/repo", "feat");
        let c = identity("org/repo", "ALICE/repo", "feat");
        assert_eq!(unique_identities(&[a.clone(), b]), vec![0, 1]);
        assert!(unique_identities(&[a, c]).is_empty());
    }

    #[test]
    fn ambiguity_reports_whether_any_candidate_is_open() {
        let history = select(
            vec![cand(1, MergeStatus::Closed), cand(2, MergeStatus::Merged)],
            &[],
        );
        assert!(matches!(
            history,
            Selection::Ambiguous {
                count: 2,
                open: false
            }
        ));
        let live = select(
            vec![cand(1, MergeStatus::Closed), cand(2, MergeStatus::Open)],
            &[],
        );
        assert!(matches!(
            live,
            Selection::Ambiguous {
                count: 2,
                open: true
            }
        ));
    }

    #[test]
    fn hosted_non_github_base_is_not_replaced_by_a_github_push_remote() {
        let dir = checkout(&[
            ("origin", "https://gitlab.com/o/r.git"),
            ("fork", "https://github.com/me/Repo.git"),
        ]);
        git_in(dir.path(), &["config", "branch.feat.pushRemote", "fork"]);
        // Never a target, and settled: the base can never hold a discoverable
        // PR, so it must not hold a merge in another repo indefinitely.
        assert!(matches!(resolve(&dir), Resolution::Unsupported));
        git_in(dir.path(), &["config", "remote.pushDefault", "fork"]);
        assert!(matches!(resolve(&dir), Resolution::Unsupported));
        assert!(is_hosted_url("git@gitlab.com:o/r.git"));
        assert!(is_hosted_url("gitlab.com:o/r.git"));
        assert!(!is_hosted_url("/srv/shared/repositories/abc"));
        assert!(!is_hosted_url("file:///srv/x"));
    }

    #[test]
    fn hosted_non_github_remote_tracking_target_is_not_replaced_by_origin() {
        let dir = checkout(&[
            ("origin", "https://github.com/me/Repo.git"),
            ("upstream", "https://gitlab.com/o/r.git"),
        ]);
        git_in(
            dir.path(),
            &["update-ref", "refs/remotes/upstream/main", "HEAD"],
        );
        assert!(!matches!(
            resolve_target(&GitService::new(), dir.path(), "upstream/main", "feat"),
            Resolution::Target(_)
        ));
    }

    #[test]
    fn hosted_non_github_head_remote_is_not_replaced_by_a_github_remote() {
        let dir = checkout(&[
            ("origin", "https://gitlab.com/o/r.git"),
            ("gh", "https://github.com/Org/Repo.git"),
        ]);
        git_in(dir.path(), &["config", "branch.main.remote", "gh"]);
        assert!(matches!(resolve(&dir), Resolution::Indeterminate));
    }

    #[test]
    fn config_snapshot_parse_semantics() {
        let c = ConfigSnapshot::parse("a.b\nx\0a.b\ny\0empty.k\n\0bare\0");
        assert_eq!(c.get("a.b").as_deref(), Some("y"));
        assert_eq!(c.count("a.b"), 2);
        assert_eq!(c.get("empty.k"), None);
        assert_eq!(c.count("empty.k"), 1);
        assert_eq!(c.count("bare"), 1);
        assert_eq!(c.get("missing"), None);
        let c = ConfigSnapshot::parse("branch.Feat.pushremote\nfork\0remote.pushdefault\no\0");
        assert_eq!(c.get("branch.Feat.pushRemote").as_deref(), Some("fork"));
        assert_eq!(c.get("branch.feat.pushRemote"), None);
        assert_eq!(c.get("remote.pushDefault").as_deref(), Some("o"));
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    fn cache_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        run_git(
            dir.path(),
            &["remote", "add", "origin", "https://github.com/org/repo.git"],
        );
        dir
    }

    #[test]
    fn cache_reuses_until_config_or_target_ref_changes() {
        let dir = cache_repo();
        let git = GitService::new();
        let cache = ResolutionCache::new();
        let computed = || cache.computed.load(std::sync::atomic::Ordering::SeqCst);
        let first = cache.resolve(&git, dir.path(), "main", "feat");
        assert!(matches!(first, Resolution::Target(_)));
        assert_eq!(computed(), 1);
        for _ in 0..5 {
            cache.resolve(&git, dir.path(), "main", "feat");
        }
        assert_eq!(computed(), 1);

        // Editing config re-resolves and the result follows.
        run_git(
            dir.path(),
            &["remote", "add", "fork", "https://github.com/me/repo.git"],
        );
        run_git(dir.path(), &["config", "branch.feat.pushRemote", "fork"]);
        let Resolution::Target(t) = cache.resolve(&git, dir.path(), "main", "feat") else {
            panic!("target expected");
        };
        assert_eq!(computed(), 2);
        assert_eq!(t.head_repo, "me/repo");

        // The target ref appearing re-resolves.
        std::fs::create_dir_all(dir.path().join(".git/refs/remotes/origin")).unwrap();
        std::fs::write(
            dir.path().join(".git/refs/remotes/origin/main"),
            "0000000000000000000000000000000000000000\n",
        )
        .unwrap();
        cache.resolve(&git, dir.path(), "origin/main", "feat");
        assert_eq!(computed(), 3);
        std::fs::remove_file(dir.path().join(".git/refs/remotes/origin/main")).unwrap();
        cache.resolve(&git, dir.path(), "origin/main", "feat");
        assert_eq!(computed(), 4);
    }

    #[test]
    fn cache_sees_a_linked_worktrees_own_config() {
        let dir = cache_repo();
        run_git(
            dir.path(),
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "i",
            ],
        );
        let linked = dir.path().join("linked");
        run_git(
            dir.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat",
                linked.to_str().unwrap(),
            ],
        );
        run_git(dir.path(), &["config", "extensions.worktreeConfig", "true"]);
        run_git(
            dir.path(),
            &["remote", "add", "fork", "https://github.com/me/repo.git"],
        );
        let git = GitService::new();
        let cache = ResolutionCache::new();
        let computed = || cache.computed.load(std::sync::atomic::Ordering::SeqCst);
        cache.resolve(&git, &linked, "main", "feat");
        cache.resolve(&git, &linked, "main", "feat");
        assert_eq!(computed(), 1);
        run_git(
            &linked,
            &["config", "--worktree", "branch.feat.pushRemote", "fork"],
        );
        let Resolution::Target(t) = cache.resolve(&git, &linked, "main", "feat") else {
            panic!("target expected");
        };
        assert_eq!(computed(), 2);
        assert_eq!(t.head_repo, "me/repo");
    }

    #[test]
    fn end_pass_evicts_unused_entries() {
        let dir = cache_repo();
        let git = GitService::new();
        let cache = ResolutionCache::new();
        cache.resolve(&git, dir.path(), "main", "feat");
        cache.end_pass();
        cache.resolve(&git, dir.path(), "main", "feat"); // used this pass
        cache.end_pass();
        assert_eq!(cache.entries.lock().unwrap().len(), 1);
        cache.end_pass(); // nothing used
        assert!(cache.entries.lock().unwrap().is_empty());
    }
}
