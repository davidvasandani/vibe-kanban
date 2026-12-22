//! Cheap change detector for a workspace's worktrees.
//!
//! A full `git status` over NFS costs seconds; a handful of `stat` calls costs
//! milliseconds. The fingerprint records `(mtime, size)` of the files whose
//! change would alter the workspace's diff stats:
//!
//! - the worktree's gitdir `index` and `HEAD` (stage, commit, branch switch),
//! - the checked-out branch's ref (loose file) and `packed-refs`,
//! - the diff target's refs (`refs/heads/<t>`, `refs/remotes/<t>`, `refs/remotes/origin/<t>`),
//!   so a fetch that moves the target changes the fingerprint,
//! - the worktree root directory (a file created or deleted at the top level).
//!
//! Known limitation: an in-place edit of a tracked file outside Vibe Kanban that
//! creates or deletes nothing and does not touch the index is not seen; it is
//! picked up by the safety TTL or when the workspace is opened.

use std::{
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use utils::worktree_linkage::read_git_pointer;

/// `(mtime in ns since the epoch, size)` of one watched path; `None` if absent.
pub type Stamp = Option<(u64, u64)>;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Fingerprint(pub Vec<Stamp>);

const STAMPS_PER_REPO: usize = 11;

impl Fingerprint {
    /// A successful automatic commit changes the index and current branch
    /// ref. Keep every other pre-scan stamp so an intervening target move
    /// or external file creation is still detected on the next check.
    pub fn note_commits(&mut self, after: &Self, committed: &[bool]) {
        if self.0.len() != after.0.len() || self.0.len() != committed.len() * STAMPS_PER_REPO + 1 {
            return;
        }
        for (i, changed) in committed.iter().enumerate() {
            if *changed {
                let start = i * STAMPS_PER_REPO;
                self.0[start + 1] = after.0[start + 1]; // index
                self.0[start + 3] = after.0[start + 3]; // branch ref
            }
        }
    }
}

/// One worktree to fingerprint and the branch its diff is based against.
#[derive(Debug, Clone)]
pub struct RepoProbe {
    pub worktree: PathBuf,
    pub target_branch: String,
}

fn stamp(path: &Path) -> Stamp {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((mtime.as_nanos().try_into().ok()?, meta.len()))
}

/// Resolve `(gitdir, commondir)` of a worktree from its `.git` entry without
/// spawning git: `.git` is either the gitdir itself or a `gitdir: <path>` file.
pub fn resolve_git_dirs(worktree: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = worktree.join(".git");
    let meta = fs::metadata(&dot_git).ok()?;
    let gitdir = if meta.is_dir() {
        dot_git
    } else {
        let content = read_git_pointer(&dot_git).ok()?;
        let target = content.trim().strip_prefix("gitdir:")?.trim();
        let target = PathBuf::from(target);
        if target.is_absolute() {
            target
        } else {
            worktree.join(target)
        }
    };
    let common = match read_git_pointer(&gitdir.join("commondir")) {
        Ok(rel) => {
            let rel = PathBuf::from(rel.trim());
            if rel.is_absolute() {
                rel
            } else {
                gitdir.join(rel)
            }
        }
        Err(_) => gitdir.clone(),
    };
    Some((gitdir, common))
}

// Ignore rules and status settings can differ between service accounts
// even when all repository metadata lives on the same share. Compare the
// effective global values without spawning Git or sending file contents.
fn status_settings(config: &git2::Config, default_ignore: PathBuf) -> Stamp {
    let mut hash = DefaultHasher::new();
    let mut entries = config.entries(None).ok()?;
    while let Some(entry) = entries.next() {
        let entry = entry.ok()?;
        let name = entry.name()?;
        // A process-wide config cannot resolve repository-specific includes.
        if name.starts_with("includeif.") {
            return None;
        }
        if status_override(name) {
            name.hash(&mut hash);
            entry
                .has_value()
                .then(|| entry.value_bytes())
                .hash(&mut hash);
        }
    }
    let mut size = 0;
    for (key, default) in [
        (
            "core.attributesFile",
            default_ignore.with_file_name("attributes"),
        ),
        ("core.excludesFile", default_ignore),
    ] {
        let path = match config.get_path(key) {
            Ok(path) if path.is_absolute() => path,
            Err(e) if e.code() == git2::ErrorCode::NotFound => default,
            _ => return None,
        };
        match fs::metadata(&path) {
            Ok(meta) if meta.is_file() && meta.len() <= 1024 * 1024 => {
                let rules = fs::read(path).ok()?;
                key.hash(&mut hash);
                rules.hash(&mut hash);
                size += rules.len() as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ => return None,
        }
    }
    Some((hash.finish(), size))
}

// Git's command-line environment takes precedence over config files.
// Ignore credential routing and safe.directory, which are node-specific
// in the cluster. Do not include any raw environment values in evidence.
fn status_override(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    [
        "core.",
        "status.",
        "diff.",
        "filter.",
        "include.",
        "includeif.",
        "submodule.",
        "extensions.",
    ]
    .iter()
    .any(|key| lower.contains(key))
}

fn global_status_stamp() -> Stamp {
    if let Some(parameters) = std::env::var_os("GIT_CONFIG_PARAMETERS")
        && status_override(parameters.to_str()?)
    {
        return None;
    }
    if let Some(count) = std::env::var_os("GIT_CONFIG_COUNT") {
        let count = count.to_str()?.parse::<usize>().ok()?;
        if count > 1024
            || (0..count).any(|i| {
                std::env::var(format!("GIT_CONFIG_KEY_{i}"))
                    .map_or(true, |key| status_override(&key))
            })
        {
            return None;
        }
    }
    // libgit2's default config search doesn't honor these CLI overrides.
    if [
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_NOSYSTEM",
    ]
    .iter()
    .any(|name| std::env::var_os(name).is_some())
    {
        return None;
    }
    status_settings(
        &git2::Config::open_default().ok()?,
        dirs::config_dir()?.join("git/ignore"),
    )
}

/// Blocking: stat the watched paths of every probe. Never spawns git.
pub fn compute(probes: &[RepoProbe]) -> Fingerprint {
    let mut stamps = Vec::new();
    // Coordinator queries sort by display name. Worker dispatches use a
    // map keyed by directory. Always compare stamps in worktree order.
    let mut ordered: Vec<_> = probes.iter().collect();
    ordered.sort_by_key(|probe| &probe.worktree);
    for probe in ordered {
        stamps.push(stamp(&probe.worktree));
        let Some((gitdir, common)) = resolve_git_dirs(&probe.worktree) else {
            stamps.extend([None; STAMPS_PER_REPO - 1]);
            continue;
        };
        stamps.push(stamp(&gitdir.join("index")));
        stamps.push(stamp(&gitdir.join("HEAD")));
        let branch_ref = read_git_pointer(&gitdir.join("HEAD"))
            .ok()
            .and_then(|head| {
                head.trim()
                    .strip_prefix("ref:")
                    .map(|r| r.trim().to_string())
            });
        stamps.push(branch_ref.and_then(|name| stamp(&common.join(name))));
        stamps.push(stamp(&common.join("packed-refs")));
        // The target may be local (`main`), remote-qualified (`origin/main`,
        // `upstream/main`) or a bare name resolved against `origin`.
        let target = probe.target_branch.as_str();
        stamps.push(stamp(&common.join("refs/heads").join(target)));
        stamps.push(stamp(&common.join("refs/remotes").join(target)));
        stamps.push(stamp(&common.join("refs/remotes/origin").join(target)));
        // Completing a merge can advance the merge base without moving the target.
        stamps.push(stamp(&gitdir.join("MERGE_HEAD")));
        stamps.push(stamp(&common.join("config")));
        stamps.push(stamp(&gitdir.join("config.worktree")));
    }
    stamps.push(global_status_stamp());
    Fingerprint(stamps)
}

/// A worker may only vouch for commit eligibility with known status settings.
pub fn compute_for_worker(probes: &[RepoProbe]) -> Option<Fingerprint> {
    let fp = compute(probes);
    fp.0.last().copied().flatten()?;
    Some(fp)
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(["-c", "user.email=t@t", "-c", "user.name=t"])
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?}");
    }

    fn probe(dir: &Path) -> Vec<RepoProbe> {
        vec![RepoProbe {
            worktree: dir.to_path_buf(),
            target_branch: "main".into(),
        }]
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        fs::write(dir.path().join("a.txt"), "a").unwrap();
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-q", "-m", "init"]);
        dir
    }

    #[test]
    fn environment_override_check_allows_service_routing_only_for_unrelated_keys() {
        assert!(status_override("STATUS.showUntrackedFiles"));
        assert!(status_override("'core.excludesFile'='/private/rules'"));
        assert!(status_override("'includeIf.gitdir:/host/.path=x'"));
        assert!(!status_override("safe.directory"));
        assert!(!status_override(
            "'credential.https://github.com/org.helper='"
        ));
    }

    #[test]
    fn service_account_ignore_rules_and_status_settings_must_match() {
        let dir = tempfile::tempdir().unwrap();
        let ignore = dir.path().join("ignore");
        let config_path = dir.path().join("config");
        fs::write(&config_path, "").unwrap();
        let mut config = git2::Config::open(&config_path).unwrap();
        fs::write(&ignore, "*.log").unwrap();
        let first = status_settings(&config, ignore.clone()).unwrap();
        fs::write(&ignore, "*.tmp").unwrap();
        let second = status_settings(&config, ignore.clone()).unwrap();
        assert_ne!(first, second);
        config.set_bool("core.ignoreCase", true).unwrap();
        let case_insensitive = status_settings(&config, ignore.clone()).unwrap();
        assert_ne!(second, case_insensitive);
        config.set_str("status.showUntrackedFiles", "no").unwrap();
        assert_ne!(
            case_insensitive,
            status_settings(&config, ignore.clone()).unwrap()
        );
        config
            .set_str("includeIf.gitdir:/host/.path", "extra")
            .unwrap();
        assert!(status_settings(&config, ignore).is_none());
    }

    #[test]
    fn unchanged_worktree_has_a_stable_fingerprint() {
        let dir = repo();
        assert_eq!(compute(&probe(dir.path())), compute(&probe(dir.path())));
    }

    #[test]
    fn a_new_top_level_file_changes_the_fingerprint() {
        let dir = repo();
        let before = compute(&probe(dir.path()));
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(dir.path().join("new.txt"), "x").unwrap();
        assert_ne!(before, compute(&probe(dir.path())));
    }

    #[test]
    fn staging_or_committing_changes_the_fingerprint() {
        let dir = repo();
        fs::write(dir.path().join("a.txt"), "changed").unwrap();
        let before = compute(&probe(dir.path()));
        std::thread::sleep(std::time::Duration::from_millis(20));
        git(dir.path(), &["add", "."]);
        let staged = compute(&probe(dir.path()));
        assert_ne!(before, staged);
        std::thread::sleep(std::time::Duration::from_millis(20));
        git(dir.path(), &["commit", "-q", "-m", "c"]);
        assert_ne!(staged, compute(&probe(dir.path())));
    }

    #[test]
    fn a_linked_worktree_resolves_its_own_gitdir() {
        let dir = repo();
        let wt = tempfile::tempdir().unwrap();
        let path = wt.path().join("wt");
        git(
            dir.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat",
                path.to_str().unwrap(),
            ],
        );
        let (gitdir, common) = resolve_git_dirs(&path).unwrap();
        assert_ne!(gitdir, common);
        let before = compute(&probe(&path));
        std::thread::sleep(std::time::Duration::from_millis(20));
        git(&path, &["commit", "-q", "--allow-empty", "-m", "e"]);
        assert_ne!(before, compute(&probe(&path)));
    }

    #[test]
    fn commit_only_updates_its_own_stamps() {
        let dir = repo();
        git(dir.path(), &["switch", "-qc", "turn"]);
        fs::write(dir.path().join("a.txt"), "changed").unwrap();
        let probes = probe(dir.path());
        let mut baseline = compute(&probes);
        git(dir.path(), &["commit", "-qam", "auto"]);
        let after = compute(&probes);
        assert_ne!(baseline, after);
        baseline.note_commits(&after, &[true]);
        assert_eq!(baseline, after);
        fs::write(dir.path().join("external"), "external").unwrap();
        let changed = compute(&probes);
        baseline.note_commits(&changed, &[true]);
        assert_ne!(baseline, changed);
    }

    #[test]
    fn completing_a_merge_still_requires_a_fresh_comparison() {
        let dir = repo();
        let probes = probe(dir.path());
        let marker = dir.path().join(".git/MERGE_HEAD");
        fs::write(&marker, "other parent").unwrap();
        let mut before = compute(&probes);
        fs::remove_file(marker).unwrap();
        let after = compute(&probes);
        before.note_commits(&after, &[true]);
        assert_ne!(before, after);
    }

    #[test]
    fn a_missing_worktree_does_not_panic() {
        let fp = compute(&probe(Path::new("/nonexistent/worktree")));
        assert_eq!(fp.0.len(), STAMPS_PER_REPO + 1);
        assert!(fp.0[..STAMPS_PER_REPO].iter().all(Option::is_none));
    }
}
