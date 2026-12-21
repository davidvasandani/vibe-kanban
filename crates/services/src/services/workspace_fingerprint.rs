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
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use db::models::{workspace::Workspace, workspace_repo::WorkspaceRepo};
use sqlx::SqlitePool;

/// `(mtime in ns since the epoch, size)` of one watched path; `None` if absent.
type Stamp = Option<(u128, u64)>;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Fingerprint(Vec<Stamp>);

impl Fingerprint {
    /// A distinct fingerprint per `n`, for cache tests.
    #[cfg(test)]
    pub fn for_test(n: usize) -> Self {
        Self(vec![Some((n as u128, n as u64))])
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
    Some((mtime.as_nanos(), meta.len()))
}

/// Resolve `(gitdir, commondir)` of a worktree from its `.git` entry without
/// spawning git: `.git` is either the gitdir itself or a `gitdir: <path>` file.
fn resolve_git_dirs(worktree: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = worktree.join(".git");
    let meta = fs::metadata(&dot_git).ok()?;
    let gitdir = if meta.is_dir() {
        dot_git
    } else {
        let content = fs::read_to_string(&dot_git).ok()?;
        let target = content.trim().strip_prefix("gitdir:")?.trim();
        let target = PathBuf::from(target);
        if target.is_absolute() {
            target
        } else {
            worktree.join(target)
        }
    };
    let common = match fs::read_to_string(gitdir.join("commondir")) {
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

/// Blocking: stat the watched paths of every probe. Never spawns git.
pub fn compute(probes: &[RepoProbe]) -> Fingerprint {
    let mut stamps = Vec::new();
    for probe in probes {
        stamps.push(stamp(&probe.worktree));
        let Some((gitdir, common)) = resolve_git_dirs(&probe.worktree) else {
            stamps.push(None);
            continue;
        };
        stamps.push(stamp(&gitdir.join("index")));
        stamps.push(stamp(&gitdir.join("HEAD")));
        let branch_ref = fs::read_to_string(gitdir.join("HEAD"))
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
    }
    Fingerprint(stamps)
}

/// Fingerprint every repo worktree of a workspace (blocking work runs off the
/// async workers). `None` if the workspace has no container or repos.
pub async fn compute_for_workspace(
    pool: &SqlitePool,
    workspace: &Workspace,
) -> Option<Fingerprint> {
    let container_ref = workspace.container_ref.as_ref()?;
    let repos = WorkspaceRepo::find_repos_with_target_branch_for_workspace(pool, workspace.id)
        .await
        .ok()?;
    let probes: Vec<RepoProbe> = repos
        .into_iter()
        .map(|repo| RepoProbe {
            worktree: PathBuf::from(container_ref).join(&repo.repo.name),
            target_branch: repo.target_branch,
        })
        .collect();
    tokio::task::spawn_blocking(move || compute(&probes))
        .await
        .ok()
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
    fn a_missing_worktree_does_not_panic() {
        let fp = compute(&probe(Path::new("/nonexistent/worktree")));
        assert!(fp.0.iter().all(Option::is_none));
    }
}
