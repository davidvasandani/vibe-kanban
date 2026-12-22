//! Why we prefer the Git CLI here
//!
//! - Safer working-tree semantics: the `git` CLI refuses to clobber uncommitted
//!   tracked changes and untracked files during checkout/merge/rebase unless you
//!   explicitly force it. libgit2 does not enforce those protections by default,
//!   which means callers must re‑implement a lot of safety checks to avoid data loss.
//! - Sparse‑checkout correctness: the CLI natively respects sparse‑checkout.
//!   libgit2 does not yet support sparse‑checkout semantics the same way, which
//!   led to incorrect diffs and staging in our workflows.
//! - Cross‑platform stability: we observed libgit2 corrupt repositories shared
//!   between WSL and Windows in scenarios where the `git` CLI did not. Delegating
//!   working‑tree mutations to the CLI has proven more reliable in practice.
//!
//! Given these reasons, this module centralizes destructive or working‑tree‑
//! touching operations (rebase, merge, checkout, add/commit, etc.) through the
//! `git` CLI, while keeping libgit2 for read‑only graph queries and credentialed
//! network operations when useful.
use std::{
    ffi::{OsStr, OsString},
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
};

use thiserror::Error;
use utils::{
    github_credentials::{
        CredentialSelection, GitHubCredentials, looks_like_git_auth_failure, parse_github_repo,
    },
    path::ALWAYS_SKIP_DIRS,
    shell::resolve_executable_path_blocking,
};

use super::Commit;

/// Whether `git --version` has succeeded in this process. Held across the
/// probe so concurrent first callers probe once.
static GIT_AVAILABLE: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
/// Number of `git --version` probes run (observed by tests).
static GIT_PROBES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn probe_git() -> Result<(), GitCliError> {
    use utils::command_ext::NoWindowExt;
    GIT_PROBES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let git = resolve_executable_path_blocking("git").ok_or(GitCliError::NotAvailable)?;
    let out = Command::new(&git)
        .arg("--version")
        .no_window()
        .output()
        .map_err(|_| GitCliError::NotAvailable)?;
    if out.status.success() {
        Ok(())
    } else {
        Err(GitCliError::NotAvailable)
    }
}

fn forget_git_available() {
    *GIT_AVAILABLE.lock().unwrap_or_else(|e| e.into_inner()) = false;
}

#[derive(Debug, Error)]
pub enum GitCliError {
    #[error("git executable not found or not runnable")]
    NotAvailable,
    #[error("git command failed: {0}")]
    CommandFailed(String),
    #[error("authentication failed: {0}")]
    AuthFailed(String),
    #[error("push rejected: {0}")]
    PushRejected(String),
    /// The target owner's configured org token could not be read; the
    /// command was not run.
    #[error("{0}")]
    CredentialUnavailable(String),
    #[error("rebase in progress in this worktree")]
    RebaseInProgress,
}

#[derive(Clone, Default)]
pub struct GitCli {
    deadline: Option<std::time::Instant>,
}

/// Parsed change type from `git diff --name-status` output
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeType {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
    Unmerged,
    Unknown(String),
}

/// One entry from a status diff (name-status + paths)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusDiffEntry {
    pub change: ChangeType,
    pub path: String,
    pub old_path: Option<String>,
}

/// Parsed worktree entry from `git worktree list --porcelain`
#[derive(Debug, Clone)]
pub struct WorktreeEntry {
    pub path: String,
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct StatusDiffOptions {
    pub path_filter: Option<Vec<String>>, // pathspecs to limit diff
}

/// Timed-out `git_within` children not yet exited, per repository path.
static STUCK_COMMANDS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, usize>>,
> = std::sync::LazyLock::new(Default::default);

fn stuck_commands_adjust(repo_path: &Path, delta: isize) {
    let mut stuck = STUCK_COMMANDS.lock().unwrap_or_else(|e| e.into_inner());
    let count = stuck.entry(repo_path.to_path_buf()).or_default();
    *count = count.saturating_add_signed(delta);
    if *count == 0 {
        stuck.remove(repo_path);
    }
}

impl GitCli {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn for_diff(deadline: Option<std::time::Instant>) -> Self {
        Self { deadline }
    }

    /// Run `git -C <repo> worktree add <path> <branch>` (optionally creating the branch with -b)
    pub fn worktree_add(
        &self,
        repo_path: &Path,
        worktree_path: &Path,
        branch: &str,
        create_branch: bool,
    ) -> Result<(), GitCliError> {
        self.ensure_available()?;

        let mut args: Vec<OsString> = vec!["worktree".into(), "add".into()];
        if create_branch {
            args.push("-b".into());
            args.push(OsString::from(branch));
        }
        args.push(worktree_path.as_os_str().into());
        args.push(OsString::from(branch));
        self.git(repo_path, args)?;

        // Good practice: reapply sparse-checkout in the new worktree to ensure materialization matches
        // Non-fatal if it fails or not configured.
        let _ = self.git(worktree_path, ["sparse-checkout", "reapply"]);

        Ok(())
    }

    /// Run `git -C <repo> worktree remove <path>`
    pub fn worktree_remove(
        &self,
        repo_path: &Path,
        worktree_path: &Path,
        force: bool,
    ) -> Result<(), GitCliError> {
        self.ensure_available()?;
        let mut args: Vec<OsString> = vec!["worktree".into(), "remove".into()];
        if force {
            args.push("--force".into());
        }
        args.push(worktree_path.as_os_str().into());
        self.git(repo_path, args)?;
        Ok(())
    }

    /// Run `git -C <repo> worktree move <old_path> <new_path>`
    pub fn worktree_move(
        &self,
        repo_path: &Path,
        old_path: &Path,
        new_path: &Path,
    ) -> Result<(), GitCliError> {
        self.ensure_available()?;
        self.git(
            repo_path,
            [
                "worktree",
                "move",
                old_path.to_str().ok_or_else(|| {
                    GitCliError::CommandFailed("Invalid old worktree path".to_string())
                })?,
                new_path.to_str().ok_or_else(|| {
                    GitCliError::CommandFailed("Invalid new worktree path".to_string())
                })?,
            ],
        )?;
        Ok(())
    }

    /// Prune stale worktree metadata
    pub fn worktree_prune(&self, repo_path: &Path) -> Result<(), GitCliError> {
        self.git(repo_path, ["worktree", "prune"])?;
        Ok(())
    }

    /// Run `git -C <repo> worktree repair [<path>...]` to reconnect the two-way
    /// links between a worktree and its repository (the worktree's `.git` file
    /// and the repo's `gitdir` pointer). This only rewrites administrative files
    /// and never touches working-tree content, so it preserves untracked files
    /// (e.g. `node_modules`) and uncommitted changes.
    pub fn worktree_repair(
        &self,
        repo_path: &Path,
        worktree_paths: &[&Path],
    ) -> Result<(), GitCliError> {
        self.ensure_available()?;
        let mut args: Vec<OsString> = vec!["worktree".into(), "repair".into()];
        for p in worktree_paths {
            args.push(p.as_os_str().into());
        }
        self.git(repo_path, args)?;
        Ok(())
    }

    /// Clone `source` into `destination` as a bare repository.
    ///
    /// `destination` must not exist. Callers that publish onto shared storage
    /// clone into a staging path and rename the result into place, so a
    /// half-written repository is never observable as a usable one.
    pub fn clone_bare(&self, source: &Path, destination: &Path) -> Result<(), GitCliError> {
        self.ensure_available()?;
        let parent = destination.parent().unwrap_or(Path::new("."));
        let args: Vec<OsString> = vec![
            // Applied as a clone-time `-c`, not afterwards: the objects, refs
            // and directories git creates *during* the clone take their modes
            // from this setting, and setting it later would leave every one of
            // them at the cloning process's umask. A store another node's
            // account has to write into cannot be fixed up after the fact
            // without walking the whole tree.
            "-c".into(),
            "core.sharedRepository=group".into(),
            "clone".into(),
            "--bare".into(),
            source.as_os_str().into(),
            destination.as_os_str().into(),
        ];
        self.git(parent, args)?;
        Ok(())
    }

    /// Set a repository-local config value.
    pub fn set_config(&self, repo_path: &Path, key: &str, value: &str) -> Result<(), GitCliError> {
        self.git(repo_path, ["config", key, value])?;
        Ok(())
    }

    /// Add a remote, or update its URL when it already exists.
    pub fn set_remote_url(
        &self,
        repo_path: &Path,
        name: &str,
        url: &str,
    ) -> Result<(), GitCliError> {
        if self
            .git(repo_path, ["remote", "set-url", name, url])
            .is_err()
        {
            self.git(repo_path, ["remote", "add", name, url])?;
        }
        Ok(())
    }

    /// Whether `revision` names a commit whose object is actually present.
    ///
    /// `git rev-parse` happily echoes any well-formed 40-hex string whether or
    /// not the repository holds it, so it cannot answer this. `cat-file -e`
    /// dereferences the object and fails when it is missing — which is the
    /// difference between "this store has the workspace's commits" and "this
    /// store merely knows their names".
    pub fn commit_exists(&self, repo_path: &Path, revision: &str) -> Result<bool, GitCliError> {
        self.ensure_available()?;
        match self.git(
            repo_path,
            ["cat-file", "-e", &format!("{revision}^{{commit}}")],
        ) {
            Ok(_) => Ok(true),
            Err(GitCliError::CommandFailed(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Resolve a revision to its commit id, or `None` when it does not resolve.
    pub fn resolve_commit(
        &self,
        repo_path: &Path,
        revision: &str,
    ) -> Result<Option<String>, GitCliError> {
        self.ensure_available()?;
        match self.git(
            repo_path,
            ["rev-parse", "--verify", &format!("{revision}^{{commit}}")],
        ) {
            Ok(out) => {
                let oid = out.trim().to_string();
                if oid.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(oid))
                }
            }
            Err(GitCliError::CommandFailed(_)) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Return true if there are any changes in the working tree (staged or unstaged).
    pub fn has_changes(&self, worktree_path: &Path) -> Result<bool, GitCliError> {
        let out = self.git(
            worktree_path,
            ["--no-optional-locks", "status", "--porcelain"],
        )?;
        Ok(!out.is_empty())
    }

    /// Diff status vs a base branch using a temporary index (always includes untracked).
    /// Path filter limits the reported paths.
    pub fn diff_status(
        &self,
        worktree_path: &Path,
        base_commit: &Commit,
        opts: StatusDiffOptions,
    ) -> Result<Vec<StatusDiffEntry>, GitCliError> {
        self.diff_status_with_changes(worktree_path, base_commit, opts)
            .map(|(entries, _)| entries)
    }

    /// The real index's status also tells the caller whether to auto-commit.
    pub(crate) fn diff_status_with_changes(
        &self,
        worktree_path: &Path,
        base_commit: &Commit,
        opts: StatusDiffOptions,
    ) -> Result<(Vec<StatusDiffEntry>, bool), GitCliError> {
        // Create a temp index file
        let tmp_dir = tempfile::TempDir::new()
            .map_err(|e| GitCliError::CommandFailed(format!("temp dir create failed: {e}")))?;
        let tmp_index = tmp_dir.path().join("index");
        let envs = vec![(
            OsString::from("GIT_INDEX_FILE"),
            tmp_index.as_os_str().to_os_string(),
        )];

        // Use a temp index from HEAD to accurately track renames in untracked files
        let _ = self.git_with_env(worktree_path, ["read-tree", "HEAD"], &envs)?;

        // Stage changed and untracked files explicitly, which is faster than `git add -A` for large repos.
        // Use raw paths from `get_worktree_status` to avoid lossy UTF-8 conversions for odd filenames.
        let status = self.get_worktree_status(worktree_path)?;
        // Diff always includes untracked files. For the automatic commit
        // preflight respect status.showUntrackedFiles just as commit() does.
        let dirty = status.uncommitted_tracked != 0
            || (self.deadline.is_some()
                && status.untracked != 0
                && self.has_changes(worktree_path)?);
        let mut paths_to_add: Vec<Vec<u8>> = Vec::new();
        for entry in status.entries {
            paths_to_add.push(entry.path);
            if let Some(orig) = entry.orig_path {
                paths_to_add.push(orig);
            }
        }
        if !paths_to_add.is_empty() {
            paths_to_add.extend(
                Self::get_default_pathspec_excludes()
                    .iter()
                    .map(|s| s.as_encoded_bytes().to_vec()),
            );
            let mut input = Vec::new();
            for p in paths_to_add {
                input.extend_from_slice(&p);
                input.push(0);
            }
            let args = vec![
                OsString::from("add"),
                OsString::from("-A"),
                OsString::from("--pathspec-from-file=-"),
                OsString::from("--pathspec-file-nul"),
            ];
            self.git_with_stdin(worktree_path, args, Some(&envs), &input)?;
        }
        // git diff --cached
        let mut args: Vec<OsString> = vec![
            "-c".into(),
            "core.quotepath=false".into(),
            "diff".into(),
            "--cached".into(),
            "-M".into(),
            "--name-status".into(),
            OsString::from(base_commit.to_string()),
        ];
        args = Self::apply_pathspec_filter(args, opts.path_filter.as_ref());
        let out = self.git_with_env(worktree_path, args, &envs)?;
        Ok((Self::parse_name_status(&out), dirty))
    }

    /// Return `git status --porcelain` parsed into a structured summary
    pub fn get_worktree_status(&self, worktree_path: &Path) -> Result<WorktreeStatus, GitCliError> {
        // Using -z for NUL-separated output which correctly handles paths with special chars.
        // Format: XY<space>PATH<NUL>[ORIGPATH<NUL>] where ORIGPATH only present for R/C.
        let args = Self::apply_default_excludes(vec![
            "--no-optional-locks",
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=normal",
        ]);
        let out = self.git_impl(worktree_path, args, None, None)?;
        let mut entries = Vec::new();
        let mut uncommitted_tracked = 0usize;
        let mut untracked = 0usize;
        let mut parts = out.split(|b| *b == 0);
        while let Some(part) = parts.next() {
            if part.is_empty() || part.len() < 4 {
                continue;
            }
            let staged = part[0] as char;
            let unstaged = part[1] as char;
            let path = part[3..].to_vec();

            let mut orig_path = None;
            if (staged == 'R' || unstaged == 'R' || staged == 'C' || unstaged == 'C')
                && let Some(old_path) = parts.next()
                && !old_path.is_empty()
            {
                orig_path = Some(old_path.to_vec());
            }
            if staged == '?' && unstaged == '?' {
                untracked += 1;
                entries.push(StatusEntry {
                    staged,
                    unstaged,
                    path,
                    orig_path,
                    is_untracked: true,
                });
            } else {
                if staged != ' ' || unstaged != ' ' {
                    uncommitted_tracked += 1;
                }
                entries.push(StatusEntry {
                    staged,
                    unstaged,
                    path,
                    orig_path,
                    is_untracked: false,
                });
            }
        }
        Ok(WorktreeStatus {
            uncommitted_tracked,
            untracked,
            entries,
        })
    }

    /// Stage all changes in the working tree (respects sparse-checkout semantics).
    pub fn add_all(&self, worktree_path: &Path) -> Result<(), GitCliError> {
        self.git(
            worktree_path,
            Self::apply_default_excludes(vec!["add", "-A"]),
        )?;
        Ok(())
    }

    pub fn list_worktrees(&self, repo_path: &Path) -> Result<Vec<WorktreeEntry>, GitCliError> {
        let out = self.git(repo_path, ["worktree", "list", "--porcelain"])?;
        let mut entries = Vec::new();
        let mut current_path: Option<String> = None;
        let mut current_head: Option<String> = None;
        let mut current_branch: Option<String> = None;

        for line in out.lines() {
            let line = line.trim();

            if line.is_empty() {
                // End of current worktree entry, save it if we have required data
                if let (Some(path), Some(_head)) = (current_path.take(), current_head.take()) {
                    entries.push(WorktreeEntry {
                        path,
                        branch: current_branch.take(),
                    });
                }
            } else if let Some(path) = line.strip_prefix("worktree ") {
                current_path = Some(path.to_string());
            } else if let Some(head) = line.strip_prefix("HEAD ") {
                current_head = Some(head.to_string());
            } else if let Some(branch_ref) = line.strip_prefix("branch ") {
                // Extract branch name from refs/heads/branch-name
                current_branch = branch_ref
                    .strip_prefix("refs/heads/")
                    .map(|name| name.to_string());
            }
        }

        // Handle the last entry if no trailing empty line
        if let (Some(path), Some(_head)) = (current_path, current_head) {
            entries.push(WorktreeEntry {
                path,
                branch: current_branch,
            });
        }

        Ok(entries)
    }

    /// Commit staged changes with the given message.
    pub fn commit(&self, worktree_path: &Path, message: &str) -> Result<(), GitCliError> {
        self.git(worktree_path, ["commit", "-m", message])?;
        Ok(())
    }
    /// Fetch a branch to the given remote using native git authentication.
    ///
    /// One refspec per invocation, deliberately. `git fetch` is atomic across
    /// its refspecs: if any one of them is refused — notably
    /// `refusing to fetch into branch '<b>' checked out at ...`, which a
    /// repository with linked worktrees hits routinely — the whole command
    /// aborts and *nothing* is written, including the refspecs that would have
    /// succeeded. A caller mirroring several namespaces must therefore issue
    /// them separately and handle each failure on its own, or a refusal in one
    /// silently discards the others.
    pub fn fetch_with_refspec(
        &self,
        repo_path: &Path,
        remote_url: &str,
        refspec: &str,
    ) -> Result<(), GitCliError> {
        self.fetch_with_refspec_with(
            repo_path,
            remote_url,
            refspec,
            &GitHubCredentials::default(),
        )
    }

    /// [`Self::fetch_with_refspec`] authenticating a GitHub remote with its
    /// owner's org token from `credentials`.
    pub fn fetch_with_refspec_with(
        &self,
        repo_path: &Path,
        remote_url: &str,
        refspec: &str,
        credentials: &GitHubCredentials,
    ) -> Result<(), GitCliError> {
        self.git_network(repo_path, remote_url, credentials, false, |url| {
            vec![
                OsString::from("fetch"),
                OsString::from(url),
                OsString::from(refspec),
            ]
        })
        .map(|_| ())
    }

    /// Push a branch to the given remote using native git authentication.
    pub fn push(
        &self,
        repo_path: &Path,
        remote_url: &str,
        branch: &str,
        force: bool,
    ) -> Result<(), GitCliError> {
        self.push_with(
            repo_path,
            remote_url,
            branch,
            force,
            &GitHubCredentials::default(),
        )
    }

    /// [`Self::push`] authenticating a GitHub remote with its owner's org
    /// token from `credentials`.
    pub fn push_with(
        &self,
        repo_path: &Path,
        remote_url: &str,
        branch: &str,
        force: bool,
        credentials: &GitHubCredentials,
    ) -> Result<(), GitCliError> {
        let refspec = if force {
            format!("+refs/heads/{branch}:refs/heads/{branch}")
        } else {
            format!("refs/heads/{branch}:refs/heads/{branch}")
        };
        self.git_network(repo_path, remote_url, credentials, true, |url| {
            vec![
                OsString::from("push"),
                OsString::from(url),
                OsString::from(refspec),
            ]
        })
        .map(|_| ())
    }

    /// This directly queries the remote without fetching.
    pub fn check_remote_branch_exists(
        &self,
        repo_path: &Path,
        remote_url: &str,
        branch_name: &str,
    ) -> Result<bool, GitCliError> {
        self.check_remote_branch_exists_with(
            repo_path,
            remote_url,
            branch_name,
            &GitHubCredentials::default(),
        )
    }

    pub fn check_remote_branch_exists_with(
        &self,
        repo_path: &Path,
        remote_url: &str,
        branch_name: &str,
        credentials: &GitHubCredentials,
    ) -> Result<bool, GitCliError> {
        Ok(self
            .remote_branch_oid(repo_path, remote_url, branch_name, credentials)?
            .is_some())
    }

    /// Whether a push to `remote_url` and a read from it reach the same place
    /// once git applies `pushInsteadOf`/`insteadOf` rewrites (no network).
    pub fn push_and_fetch_resolve_alike(
        &self,
        repo_path: &Path,
        remote_url: &str,
        credentials: &GitHubCredentials,
    ) -> Result<bool, GitCliError> {
        let prepared = Self::prepare_network(&credentials.select_url(remote_url), remote_url)?;
        let (fetch, push) = self.effective_urls(repo_path, &prepared)?;
        Ok(fetch == push)
    }

    /// The URLs git would contact for a read and for a push of
    /// `prepared.url`, after `insteadOf`/`pushInsteadOf` rewrites.
    fn effective_urls(
        &self,
        repo_path: &Path,
        prepared: &PreparedNetwork,
    ) -> Result<(String, String), GitCliError> {
        let run = |args: Vec<OsString>| {
            self.git_impl_full(
                repo_path,
                args,
                Some(&prepared.envs),
                &prepared.removed,
                None,
            )
            .map(|output| String::from_utf8_lossy(&output).trim().to_string())
        };
        let fetch = run(vec![
            OsString::from("ls-remote"),
            OsString::from("--get-url"),
            OsString::from(&prepared.url),
        ])?;
        // `git remote get-url --push` only knows remotes from config files, so
        // apply git's rule directly: the longest matching `pushInsteadOf`
        // (the first of equally long ones) rewrites a push URL; with none,
        // pushes follow `insteadOf`, like reads.
        let rules = match run(vec![
            OsString::from("config"),
            OsString::from("--get-regexp"),
            OsString::from(r"^url\..*\.pushinsteadof$"),
        ]) {
            Ok(rules) => rules,
            // Exit 1 with no output: no such rules.
            Err(GitCliError::CommandFailed(_)) => String::new(),
            Err(error) => return Err(error),
        };
        let contacted = prepared.url.as_str();
        let mut push: Option<(usize, String)> = None;
        for line in rules.lines() {
            let Some((key, prefix)) = line.split_once(' ') else {
                continue;
            };
            let Some(base) = key
                .strip_prefix("url.")
                .and_then(|key| key.strip_suffix(".pushinsteadof"))
            else {
                continue;
            };
            if contacted.starts_with(prefix)
                && push.as_ref().is_none_or(|(len, _)| prefix.len() > *len)
            {
                push = Some((
                    prefix.len(),
                    format!("{base}{}", &contacted[prefix.len()..]),
                ));
            }
        }
        let push = push.map(|(_, push)| push).unwrap_or_else(|| fetch.clone());
        Ok((fetch, push))
    }

    /// The commit `refs/heads/<branch_name>` points at on the remote, read
    /// directly with `ls-remote` (no fetch); `None` when the branch is absent.
    pub fn remote_branch_oid(
        &self,
        repo_path: &Path,
        remote_url: &str,
        branch_name: &str,
        credentials: &GitHubCredentials,
    ) -> Result<Option<String>, GitCliError> {
        let refname = format!("refs/heads/{branch_name}");
        let output = self.git_network(repo_path, remote_url, credentials, false, |url| {
            vec![
                OsString::from("ls-remote"),
                OsString::from("--heads"),
                OsString::from(url),
                OsString::from(&refname),
            ]
        })?;
        Ok(output.lines().find_map(|line| {
            let (oid, name) = line.split_once('\t')?;
            (name.trim() == refname).then(|| oid.trim().to_string())
        }))
    }

    /// The URL and environment changes `selection` needs for one command.
    fn prepare_network(
        selection: &CredentialSelection,
        remote_url: &str,
    ) -> Result<PreparedNetwork, GitCliError> {
        // Collect the selection's environment changes from a scratch command
        // so they apply to exactly this invocation.
        let mut scratch = Command::new("git");
        let url = selection
            .apply_git(&mut scratch, remote_url)
            .map_err(GitCliError::CredentialUnavailable)?;
        let mut envs = vec![(OsString::from("GIT_TERMINAL_PROMPT"), OsString::from("0"))];
        let mut removed = Vec::new();
        for (key, value) in scratch.get_envs() {
            match value {
                Some(value) => envs.push((key.to_os_string(), value.to_os_string())),
                None => removed.push(key.to_os_string()),
            }
        }
        Ok(PreparedNetwork { url, envs, removed })
    }

    /// Run a command that contacts `remote_url` (`pushes`: it is a push). A
    /// GitHub remote whose owner has an org token in `credentials` gets that
    /// token for this one command (see `utils::github_credentials`); an
    /// unreadable configured token refuses to run; anything else uses git's
    /// existing authentication. Authentication failures name the owner and
    /// the credential source.
    fn git_network(
        &self,
        repo_path: &Path,
        remote_url: &str,
        credentials: &GitHubCredentials,
        pushes: bool,
        args: impl FnOnce(&str) -> Vec<OsString>,
    ) -> Result<String, GitCliError> {
        let selection = credentials.select_url(remote_url);
        let prepared = Self::prepare_network(&selection, remote_url)?;
        if selection.is_org_token() {
            // An inherited rewrite that git ranks above ours (an equally long
            // rule naming the full repository URL) would send the command past
            // the token, e.g. to SSH. Refuse rather than run as another identity.
            let (fetch, push) = self.effective_urls(repo_path, &prepared)?;
            let effective = if pushes { push } else { fetch };
            if effective != prepared.url {
                return Err(GitCliError::CredentialUnavailable(format!(
                    "the {} org token cannot be used: inherited git configuration rewrites {} to \
                     {effective} (a url.*.insteadOf or pushInsteadOf rule), which bypasses the \
                     token; remove that rule on the Vibe Kanban host",
                    selection.owner().unwrap_or("GitHub"),
                    prepared.url
                )));
            }
        }
        tracing::debug!(
            owner = selection.owner().unwrap_or("-"),
            source = selection.source_label(),
            "git network command"
        );
        match self.git_impl_full(
            repo_path,
            args(&prepared.url),
            Some(&prepared.envs),
            &prepared.removed,
            None,
        ) {
            Ok(output) => Ok(String::from_utf8_lossy(&output).to_string()),
            Err(GitCliError::CommandFailed(msg)) => Err(match self.classify_cli_error(msg) {
                GitCliError::AuthFailed(msg) => GitCliError::AuthFailed(selection.attribute(&msg)),
                other => other,
            }),
            Err(err) => Err(err),
        }
    }

    /// Delete a local branch from the repository (force delete).
    pub fn delete_branch(&self, repo_path: &Path, branch_name: &str) -> Result<(), GitCliError> {
        self.ensure_available()?;
        self.git(repo_path, ["branch", "-D", branch_name])?;
        Ok(())
    }

    pub fn get_remote_url(
        &self,
        repo_path: &Path,
        remote_name: &str,
    ) -> Result<String, GitCliError> {
        // `remote get-url` validates the remote and prints the rewritten URL;
        // report the configured one (see `list_remotes`).
        let output = self.git(repo_path, ["remote", "get-url", remote_name])?;
        Ok(self
            .configured_remote_url(repo_path, remote_name)
            .unwrap_or_else(|| output.trim().to_string()))
    }

    /// List all remotes with their URLs using `git remote -v`.
    /// Returns a Vec of (name, url) tuples, deduplicated (fetch/push show the same URL).
    /// List all remotes with their URLs, deduplicated, in `git remote -v`
    /// order (sorted by name). URLs are the *configured* ones: `git remote -v`
    /// and libgit2 print URLs already rewritten by `insteadOf`, and a rewrite to
    /// an SSH host alias would hide the GitHub owner whose credential applies.
    /// Git applies the same rewrites itself when a command contacts the URL.
    pub fn list_remotes(&self, repo_path: &Path) -> Result<Vec<(String, String)>, GitCliError> {
        let output = self.git(repo_path, ["remote", "-v"])?;
        let configured = self.configured_remote_urls(repo_path);
        let mut seen = std::collections::HashSet::new();
        let mut remotes = Vec::new();

        for line in output.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            // Format: "name\turl (fetch)" or "name\turl (push)"
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() >= 2 {
                let name = parts[0].to_string();
                // Remove the " (fetch)" or " (push)" suffix from URL
                let url = parts[1]
                    .strip_suffix(" (fetch)")
                    .or_else(|| parts[1].strip_suffix(" (push)"))
                    .unwrap_or(parts[1])
                    .to_string();

                if seen.insert(name.clone()) {
                    let url = configured.get(&name).cloned().unwrap_or(url);
                    remotes.push((name, url));
                }
            }
        }

        Ok(remotes)
    }

    /// The configured (pre-`insteadOf`) URL of remote `name`, if any.
    pub fn configured_remote_url(&self, repo_path: &Path, name: &str) -> Option<String> {
        self.configured_remote_urls(repo_path).remove(name)
    }

    /// First configured `remote.<name>.url` per remote, across every scope git
    /// reads (local, worktree, global, includes), kept only when it names a
    /// github.com repository. An alias such as `gh:owner/repo` (expanded by
    /// `insteadOf`) identifies nothing until rewritten, so the expanded URL
    /// stays authoritative for those.
    fn configured_remote_urls(
        &self,
        repo_path: &Path,
    ) -> std::collections::HashMap<String, String> {
        let mut urls = std::collections::HashMap::new();
        let Ok(output) = self.git(repo_path, ["config", "--get-regexp", r"^remote\..*\.url$"])
        else {
            return urls;
        };
        for line in output.lines() {
            let Some((key, url)) = line.trim().split_once(' ') else {
                continue;
            };
            if let Some(name) = key
                .strip_prefix("remote.")
                .and_then(|key| key.strip_suffix(".url"))
                && parse_github_repo(url.trim()).is_some()
            {
                urls.entry(name.to_string())
                    .or_insert_with(|| url.trim().to_string());
            }
        }
        urls
    }

    // Parse `git diff --name-status` output into structured entries.
    // Handles rename/copy scores like `R100` by matching the first letter.
    fn parse_name_status(output: &str) -> Vec<StatusDiffEntry> {
        let mut out = Vec::new();
        for line in output.lines() {
            let line = line.trim_end();
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split('\t');
            let code = parts.next().unwrap_or("");
            let change = match code.chars().next().unwrap_or('?') {
                'A' => ChangeType::Added,
                'M' => ChangeType::Modified,
                'D' => ChangeType::Deleted,
                'R' => ChangeType::Renamed,
                'C' => ChangeType::Copied,
                'T' => ChangeType::TypeChanged,
                'U' => ChangeType::Unmerged,
                other => ChangeType::Unknown(other.to_string()),
            };

            match change {
                ChangeType::Renamed | ChangeType::Copied => {
                    if let (Some(old), Some(newp)) = (parts.next(), parts.next()) {
                        out.push(StatusDiffEntry {
                            change,
                            path: newp.to_string(),
                            old_path: Some(old.to_string()),
                        });
                    }
                }
                _ => {
                    if let Some(p) = parts.next() {
                        out.push(StatusDiffEntry {
                            change,
                            path: p.to_string(),
                            old_path: None,
                        });
                    }
                }
            }
        }
        out
    }

    /// Whether `ancestor` is reachable from `descendant` — i.e. moving a ref at
    /// `ancestor` to `descendant` would be a fast-forward, discarding nothing.
    ///
    /// `merge-base --is-ancestor` exits 1 for "no" and 0 for "yes"; this crate's
    /// `git` wrapper reports a non-zero exit as `CommandFailed` regardless of
    /// which, so (as with [`Self::commit_exists`]) that case reads as `false`
    /// rather than an error. Callers must pass revisions already known to
    /// resolve in `repo_path` — this cannot distinguish "not an ancestor" from
    /// "no such revision".
    pub fn is_ancestor(
        &self,
        repo_path: &Path,
        ancestor: &str,
        descendant: &str,
    ) -> Result<bool, GitCliError> {
        match self.git(
            repo_path,
            ["merge-base", "--is-ancestor", ancestor, descendant],
        ) {
            Ok(_) => Ok(true),
            Err(GitCliError::CommandFailed(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Return the merge base commit sha of two refs in the given worktree.
    /// If `git merge-base --fork-point` fails, falls back to regular `merge-base`.
    pub fn merge_base(
        &self,
        worktree_path: &Path,
        a: &str,
        b: &str,
    ) -> Result<String, GitCliError> {
        let out = self
            .git(worktree_path, ["merge-base", "--fork-point", a, b])
            .unwrap_or(self.git(worktree_path, ["merge-base", a, b])?);
        Ok(out.trim().to_string())
    }

    /// Perform `git rebase --onto <new_base> <old_base>` on <task_branch> in `worktree_path`.
    pub fn rebase_onto(
        &self,
        worktree_path: &Path,
        new_base: &str,
        old_base: &str,
        task_branch: &str,
    ) -> Result<(), GitCliError> {
        // If a rebase is in progress, refuse to proceed. The caller can
        // choose to abort or continue; we avoid destructive actions here.
        if self.is_rebase_in_progress(worktree_path).unwrap_or(false) {
            return Err(GitCliError::RebaseInProgress);
        }
        // compute the merge base of task_branch from old_base
        let merge_base = self
            .merge_base(worktree_path, old_base, task_branch)
            .unwrap_or(old_base.to_string());

        self.git(
            worktree_path,
            ["rebase", "--onto", new_base, &merge_base, task_branch],
        )?;
        Ok(())
    }

    /// Return true if there is a rebase in progress in this worktree.
    /// We treat this as true when either of Git's rebase state directories exists:
    /// - rebase-merge (interactive rebase)
    /// - rebase-apply (am-based rebase)
    pub fn is_rebase_in_progress(&self, worktree_path: &Path) -> Result<bool, GitCliError> {
        let rebase_merge = self.git(worktree_path, ["rev-parse", "--git-path", "rebase-merge"])?;
        let rebase_apply = self.git(worktree_path, ["rev-parse", "--git-path", "rebase-apply"])?;
        let rm_exists = std::path::Path::new(rebase_merge.trim()).exists();
        let ra_exists = std::path::Path::new(rebase_apply.trim()).exists();
        Ok(rm_exists || ra_exists)
    }

    /// Return true if a merge is in progress (MERGE_HEAD exists).
    pub fn is_merge_in_progress(&self, worktree_path: &Path) -> Result<bool, GitCliError> {
        match self.git(worktree_path, ["rev-parse", "--verify", "MERGE_HEAD"]) {
            Ok(_) => Ok(true),
            Err(GitCliError::CommandFailed(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Return true if a cherry-pick is in progress (CHERRY_PICK_HEAD exists).
    pub fn is_cherry_pick_in_progress(&self, worktree_path: &Path) -> Result<bool, GitCliError> {
        match self.git(worktree_path, ["rev-parse", "--verify", "CHERRY_PICK_HEAD"]) {
            Ok(_) => Ok(true),
            Err(GitCliError::CommandFailed(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Return true if a revert is in progress (REVERT_HEAD exists).
    pub fn is_revert_in_progress(&self, worktree_path: &Path) -> Result<bool, GitCliError> {
        match self.git(worktree_path, ["rev-parse", "--verify", "REVERT_HEAD"]) {
            Ok(_) => Ok(true),
            Err(GitCliError::CommandFailed(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Abort an in-progress rebase in this worktree. If no rebase is in progress,
    /// this is a no-op and returns Ok(()).
    pub fn abort_rebase(&self, worktree_path: &Path) -> Result<(), GitCliError> {
        // If nothing to abort, return success
        if !self.is_rebase_in_progress(worktree_path)? {
            return Ok(());
        }
        // Best-effort: if `git rebase --abort` fails, surface the error message
        self.git(worktree_path, ["rebase", "--abort"]).map(|_| ())
    }

    /// Quit an in-progress rebase (cleanup metadata without modifying commits).
    /// If no rebase is in progress, it's a no-op.
    pub fn quit_rebase(&self, worktree_path: &Path) -> Result<(), GitCliError> {
        if !self.is_rebase_in_progress(worktree_path)? {
            return Ok(());
        }
        self.git(worktree_path, ["rebase", "--quit"]).map(|_| ())
    }

    /// Continue an in-progress rebase. Returns error if no rebase is in progress
    /// or if there are unresolved conflicts.
    pub fn continue_rebase(&self, worktree_path: &Path) -> Result<(), GitCliError> {
        if !self.is_rebase_in_progress(worktree_path)? {
            return Err(GitCliError::CommandFailed(
                "No rebase in progress".to_string(),
            ));
        }
        self.git(worktree_path, ["rebase", "--continue"])
            .map(|_| ())
    }

    /// Return true if there are staged changes (index differs from HEAD)
    pub fn has_staged_changes(&self, repo_path: &Path) -> Result<bool, GitCliError> {
        use utils::command_ext::NoWindowExt;
        // `git diff --cached --quiet` returns exit code 1 if there are differences
        let out =
            Command::new(resolve_executable_path_blocking("git").ok_or(GitCliError::NotAvailable)?)
                .arg("-C")
                .arg(repo_path)
                .arg("diff")
                .arg("--cached")
                .arg("--quiet")
                .no_window()
                .output()
                .map_err(|e| GitCliError::CommandFailed(e.to_string()))?;
        match out.status.code() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(GitCliError::CommandFailed(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            )),
        }
    }

    /// Checkout base branch, squash-merge from_branch, and commit with message. Returns new HEAD sha.
    pub fn merge_squash_commit(
        &self,
        repo_path: &Path,
        base_branch: &str,
        from_branch: &str,
        message: &str,
    ) -> Result<String, GitCliError> {
        self.git(repo_path, ["checkout", base_branch]).map(|_| ())?;
        self.git(repo_path, ["merge", "--squash", "--no-commit", from_branch])
            .map(|_| ())?;
        self.git(repo_path, ["commit", "-m", message]).map(|_| ())?;
        let sha = self
            .git(repo_path, ["rev-parse", "HEAD"])?
            .trim()
            .to_string();
        Ok(sha)
    }

    /// [`Self::git`] under a process-level deadline, for callers that must not
    /// wait on stalled storage: the command runs in its own process group,
    /// and at the deadline the whole group is killed (while the unreaped
    /// leader still pins the group id) and the call fails. Output pipes are
    /// drained on threads, so neither side can block on a full pipe, and the
    /// leader is reaped only after they close.
    pub fn git_within<I, S>(
        &self,
        repo_path: &Path,
        args: I,
        envs: Option<&[(OsString, OsString)]>,
        deadline: std::time::Duration,
    ) -> Result<String, GitCliError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.git_within_stdin(repo_path, args, envs, None, deadline)
    }

    /// [`Self::git_within`] that also feeds `stdin` (written on a thread, so a
    /// large input cannot deadlock against unread output).
    pub fn git_within_stdin<I, S>(
        &self,
        repo_path: &Path,
        args: I,
        envs: Option<&[(OsString, OsString)]>,
        stdin: Option<Vec<u8>>,
        deadline: std::time::Duration,
    ) -> Result<String, GitCliError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.git_bytes_within(repo_path, args, envs, stdin, deadline)
            .map(|out| String::from_utf8_lossy(&out).into_owned())
    }

    // Status uses NUL-separated raw paths, including non-UTF-8 filenames.
    fn git_bytes_within<I, S>(
        &self,
        repo_path: &Path,
        args: I,
        envs: Option<&[(OsString, OsString)]>,
        stdin: Option<Vec<u8>>,
        deadline: std::time::Duration,
    ) -> Result<Vec<u8>, GitCliError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        use std::{io::Read, sync::mpsc, time::Instant};

        // No `ensure_available` here: it runs an unbounded `git --version`.
        // Resolving the executable is enough; a broken git fails the command.
        let git = resolve_executable_path_blocking("git").ok_or(GitCliError::NotAvailable)?;
        let mut cmd = Command::new(&git);
        cmd.arg("-C").arg(repo_path);
        cmd.arg("-c").arg("core.hooksPath=/dev/null");
        for (k, v) in envs.unwrap_or_default() {
            cmd.env(k, v);
        }
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        cmd.args(args);
        cmd.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        use utils::command_ext::NoWindowExt;
        let mut child = cmd
            .no_window()
            .spawn()
            .map_err(|e| GitCliError::CommandFailed(e.to_string()))?;
        let pid = child.id();
        if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
            std::thread::spawn(move || {
                use std::io::Write;
                let _ = pipe.write_all(&input);
            });
        }
        let pipe = |mut reader: Box<dyn Read + Send>| {
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = reader.read_to_end(&mut buf);
                let _ = tx.send(buf);
            });
            rx
        };
        let stdout = child.stdout.take().map(|p| pipe(Box::new(p)));
        let stderr = child.stderr.take().map(|p| pipe(Box::new(p)));

        let until = Instant::now() + deadline;
        let collect = |rx: Option<mpsc::Receiver<Vec<u8>>>| -> Option<Vec<u8>> {
            match rx {
                None => Some(Vec::new()),
                Some(rx) => rx
                    .recv_timeout(until.saturating_duration_since(Instant::now()))
                    .ok(),
            }
        };
        let out = collect(stdout);
        let err = out.as_ref().and_then(|_| collect(stderr));
        let status = match (out.is_some() && err.is_some()).then_some(()) {
            Some(()) => loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Some(status),
                    Ok(None) if Instant::now() < until => {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    _ => break None,
                }
            },
            None => None,
        };
        let Some(status) = status else {
            #[cfg(unix)]
            utils::process::kill_process_group_now(pid);
            let _ = child.kill();
            // Reap on a thread: a child stuck in uninterruptible I/O dies only
            // when that I/O returns, and this caller must not wait for it.
            // Until it has, `has_stuck_command` reports this repository, so
            // pollers can skip it instead of piling up more stuck children.
            let key = repo_path.to_path_buf();
            stuck_commands_adjust(&key, 1);
            std::thread::spawn(move || {
                let _ = child.wait();
                // Helpers (`pack-objects`, …) may outlive the leader: keep the
                // fence until none of the group is still running (probing
                // only — never signalled after the leader is reaped).
                #[cfg(unix)]
                if let Ok(pgid) = i32::try_from(pid) {
                    while utils::process::process_group_has_running_members(pgid) {
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                }
                stuck_commands_adjust(&key, -1);
            });
            return Err(GitCliError::CommandFailed(format!(
                "git did not finish within {}s and was killed",
                deadline.as_secs()
            )));
        };
        let out = out.unwrap_or_default();
        if !status.success() {
            let err = String::from_utf8_lossy(&err.unwrap_or_default())
                .trim()
                .to_string();
            return Err(GitCliError::CommandFailed(if err.is_empty() {
                "Command failed with no output".to_string()
            } else {
                err
            }));
        }
        Ok(out)
    }

    /// Whether a [`Self::git_within`] command against `repo_path` timed out
    /// and has not exited yet (killed, but stuck in uninterruptible I/O).
    pub fn has_stuck_command(repo_path: &Path) -> bool {
        STUCK_COMMANDS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(repo_path)
            .is_some_and(|n| *n > 0)
    }

    /// [`Self::resolve_commit`] under a process-level deadline (see
    /// [`Self::git_within`]).
    pub fn resolve_commit_within(
        &self,
        repo_path: &Path,
        revision: &str,
        deadline: std::time::Duration,
    ) -> Result<Option<String>, GitCliError> {
        let out = self.git_within(
            repo_path,
            [
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{revision}^{{commit}}"),
            ],
            None,
            deadline,
        );
        match out {
            Ok(out) => {
                let oid = out.trim().to_string();
                Ok((!oid.is_empty()).then_some(oid))
            }
            // `--verify --quiet` fails with no output for a missing revision.
            Err(GitCliError::CommandFailed(msg)) if msg == "Command failed with no output" => {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Record the tree an index file describes as a commit under `refname`,
    /// so every blob it stages stays reachable (and safe from gc) after the
    /// index itself is moved out of git's view. Fails, writing nothing, for an
    /// index git cannot turn into a tree (e.g. one with unmerged entries).
    ///
    /// Every step runs under `deadline` (see [`Self::git_within`]).
    pub fn snapshot_index(
        &self,
        repo_path: &Path,
        index_file: &Path,
        refname: &str,
        message: &str,
        deadline: std::time::Duration,
    ) -> Result<String, GitCliError> {
        let env = [(
            OsString::from("GIT_INDEX_FILE"),
            index_file.as_os_str().to_os_string(),
        )];
        let tree = self.git_within(repo_path, ["write-tree"], Some(&env), deadline)?;
        let tree = tree.trim().to_string();
        let commit = self.git_within(
            repo_path,
            [
                "-c",
                "user.name=Vibe Kanban",
                "-c",
                "user.email=noreply@vibe-kanban.local",
                "commit-tree",
                &tree,
                "-m",
                message,
            ],
            None,
            deadline,
        )?;
        let commit = commit.trim().to_string();
        self.git_within(repo_path, ["update-ref", refname, &commit], None, deadline)?;
        Ok(commit)
    }

    /// Update a ref to a specific sha in the repo.
    pub fn update_ref(
        &self,
        repo_path: &Path,
        refname: &str,
        sha: &str,
    ) -> Result<(), GitCliError> {
        self.git(repo_path, ["update-ref", refname, sha])
            .map(|_| ())
    }

    pub fn abort_merge(&self, worktree_path: &Path) -> Result<(), GitCliError> {
        if !self.is_merge_in_progress(worktree_path)? {
            return Ok(());
        }
        self.git(worktree_path, ["merge", "--abort"]).map(|_| ())
    }

    pub fn abort_cherry_pick(&self, worktree_path: &Path) -> Result<(), GitCliError> {
        if !self.is_cherry_pick_in_progress(worktree_path)? {
            return Ok(());
        }
        self.git(worktree_path, ["cherry-pick", "--abort"])
            .map(|_| ())
    }

    pub fn abort_revert(&self, worktree_path: &Path) -> Result<(), GitCliError> {
        if !self.is_revert_in_progress(worktree_path)? {
            return Ok(());
        }
        self.git(worktree_path, ["revert", "--abort"]).map(|_| ())
    }

    /// List files currently in a conflicted (unmerged) state in the worktree.
    pub fn get_conflicted_files(&self, worktree_path: &Path) -> Result<Vec<String>, GitCliError> {
        // `--diff-filter=U` lists paths with unresolved conflicts
        let out = self.git(worktree_path, ["diff", "--name-only", "--diff-filter=U"])?;
        let mut files = Vec::new();
        for line in out.lines() {
            let p = line.trim();
            if !p.is_empty() {
                files.push(p.to_string());
            }
        }
        Ok(files)
    }
}

// Private methods
impl GitCli {
    fn classify_cli_error(&self, msg: String) -> GitCliError {
        let lower = msg.to_ascii_lowercase();
        if looks_like_git_auth_failure(&msg) {
            GitCliError::AuthFailed(msg)
        } else if lower.contains("non-fast-forward")
            || lower.contains("failed to push some refs")
            || lower.contains("fetch first")
            || lower.contains("updates were rejected because the tip")
        {
            GitCliError::PushRejected(msg)
        } else {
            GitCliError::CommandFailed(msg)
        }
    }

    /// Ensure `git` is available on PATH. The `git --version` probe runs once
    /// per process; a failed probe is retried, and a later spawn that fails
    /// with ENOENT forgets a cached success (see `git_impl_full`).
    fn ensure_available(&self) -> Result<(), GitCliError> {
        let mut available = GIT_AVAILABLE.lock().unwrap_or_else(|e| e.into_inner());
        if *available {
            return Ok(());
        }
        probe_git()?;
        *available = true;
        Ok(())
    }

    /// Run `git -C <repo_path> <args...>` and return stdout bytes on success.
    /// Prefer adding specific helpers (e.g. `get_worktree_status`, `diff_status`)
    /// instead of calling this directly, so all parsing and command choices are
    /// centralized here. This makes it easier to change the underlying commands
    /// without adjusting callers. Use this low-level method directly only in
    /// tests or when no dedicated helper exists yet.
    ///
    /// About `OsStr`/`OsString` usage:
    /// - `Command` and `Path` operate on `OsStr` to support non‑UTF‑8 paths and
    ///   arguments across platforms. Using `String` would force lossy conversion
    ///   or partial failures. This API accepts anything that implements
    ///   `AsRef<OsStr>` so typical call sites can still pass `&str` literals or
    ///   owned `String`s without friction.
    fn git_impl<I, S>(
        &self,
        repo_path: &Path,
        args: I,
        envs: Option<&[(OsString, OsString)]>,
        stdin: Option<&[u8]>,
    ) -> Result<Vec<u8>, GitCliError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        if let Some(deadline) = self.deadline {
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .ok_or_else(|| GitCliError::CommandFailed("diff deadline exceeded".into()))?;
            return self.git_bytes_within(
                repo_path,
                args,
                envs,
                stdin.map(<[u8]>::to_vec),
                remaining,
            );
        }
        self.git_impl_full(repo_path, args, envs, &[], stdin)
    }

    /// [`Self::git_impl`] that also removes `removed` from the inherited
    /// environment.
    fn git_impl_full<I, S>(
        &self,
        repo_path: &Path,
        args: I,
        envs: Option<&[(OsString, OsString)]>,
        removed: &[OsString],
        stdin: Option<&[u8]>,
    ) -> Result<Vec<u8>, GitCliError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.ensure_available()?;
        let git = resolve_executable_path_blocking("git").ok_or(GitCliError::NotAvailable)?;
        let mut cmd = Command::new(&git);
        cmd.arg("-C").arg(repo_path);
        // A repository's own hooks (e.g. a tool's postinstall writing lefthook
        // shims into the shared checkout's common git dir) must never be able
        // to break vk's own git plumbing. Every command run through here is vk
        // administering a worktree on the user's behalf, not an interactive
        // user session, so hooks never need to run.
        cmd.arg("-c").arg("core.hooksPath=/dev/null");

        if let Some(envs) = envs {
            for (k, v) in envs {
                cmd.env(k, v);
            }
        }
        for key in removed {
            cmd.env_remove(key);
        }

        let args: Vec<OsString> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();
        cmd.args(&args);

        if stdin.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }

        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        tracing::trace!(
            stdin = ?stdin.as_ref().map(|s| String::from_utf8_lossy(s)),
            repo = ?repo_path,
            "Running git command: {:?}",
            // Arguments only: `Command`'s Debug output includes environment
            // changes, which can carry a credential.
            args
        );

        use utils::command_ext::NoWindowExt;
        let mut child = cmd.no_window().spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                // git went away since it was probed: probe again next time.
                forget_git_available();
            }
            GitCliError::CommandFailed(e.to_string())
        })?;

        let stdin_write_result = if let Some(input) = stdin
            && let Some(mut child_stdin) = child.stdin.take()
        {
            Some(child_stdin.write_all(input))
        } else {
            None
        };

        let out = child
            .wait_with_output()
            .map_err(|e| GitCliError::CommandFailed(e.to_string()))?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let combined = match (stdout.is_empty(), stderr.is_empty()) {
                (true, true) => "Command failed with no output".to_string(),
                (false, false) => format!("--- stderr\n{stderr}\n--- stdout\n{stdout}"),
                (false, true) => format!("--- stderr\n{stdout}"),
                (true, false) => format!("--- stdout\n{stderr}"),
            };
            return Err(GitCliError::CommandFailed(combined));
        }
        if let Some(Err(e)) = stdin_write_result {
            return Err(GitCliError::CommandFailed(format!(
                "failed to write to git stdin: {e}"
            )));
        }
        Ok(out.stdout)
    }

    pub fn git<I, S>(&self, repo_path: &Path, args: I) -> Result<String, GitCliError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let out = self.git_impl(repo_path, args, None, None)?;
        Ok(String::from_utf8_lossy(&out).to_string())
    }

    fn git_with_env<I, S>(
        &self,
        repo_path: &Path,
        args: I,
        envs: &[(OsString, OsString)],
    ) -> Result<String, GitCliError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let out = self.git_impl(repo_path, args, Some(envs), None)?;
        Ok(String::from_utf8_lossy(&out).to_string())
    }

    /// Files added by `HEAD` (relative to its first parent, or the empty tree
    /// for a root commit) and their total size in bytes. Submodule entries are
    /// counted as files but contribute no bytes.
    ///
    /// Reads only the blobs the commit adds, never the whole tree. Beyond
    /// 8192 added blobs the byte count is a lower bound.
    pub fn head_commit_added_size(
        &self,
        worktree_path: &Path,
    ) -> Result<(usize, u64), GitCliError> {
        self.commit_added_size(worktree_path, "HEAD")
    }

    /// [`Self::head_commit_added_size`] for an explicit commit, within a
    /// total `budget`: every git call runs under the time left, and when the
    /// budget runs out mid-way the byte count so far is returned as a lower
    /// bound (it is a diagnostic, never worth waiting on stalled storage for).
    pub fn commit_added_size(
        &self,
        worktree_path: &Path,
        commit: &str,
    ) -> Result<(usize, u64), GitCliError> {
        self.commit_added_size_within(worktree_path, commit, std::time::Duration::from_secs(60))
    }

    pub fn commit_added_size_within(
        &self,
        worktree_path: &Path,
        commit: &str,
        budget: std::time::Duration,
    ) -> Result<(usize, u64), GitCliError> {
        use std::collections::HashSet;

        let until = std::time::Instant::now() + budget;
        let left = || until.saturating_duration_since(std::time::Instant::now());

        // Against the first parent (so a merge is measured too), or the empty
        // tree for a root commit. `-z`: `:<modes> <shas> A\0<path>\0`.
        let has_parent = self
            .git_within(
                worktree_path,
                ["rev-parse", "--verify", "--quiet", &format!("{commit}^1")],
                None,
                left(),
            )
            .is_ok();
        let mut args = vec!["diff-tree", "-r", "-z", "--no-commit-id", "--no-renames"];
        args.push("--diff-filter=A");
        let parent = format!("{commit}^1");
        if has_parent {
            args.extend([parent.as_str(), commit]);
        } else {
            args.extend(["--root", commit]);
        }
        let raw = self.git_within(worktree_path, args, None, left())?;
        let mut files = 0usize;
        let mut blobs: HashSet<&str> = HashSet::new();
        let mut fields = raw.split('\0');
        while let Some(meta) = fields.next() {
            let Some(meta) = meta.strip_prefix(':') else {
                continue;
            };
            let _path = fields.next();
            // `<old mode> <new mode> <old sha> <new sha> A`
            let parts: Vec<&str> = meta.split_whitespace().collect();
            if parts.len() < 4 {
                continue;
            }
            files += 1;
            if parts[1] != "160000" {
                blobs.insert(parts[3]);
            }
        }
        // Sizes of exactly those blobs. Input is fed on a thread, so batches
        // can be large without deadlocking. At most `MAX_SIZED_BLOBS` are
        // sized; past that (or once the budget is spent) the byte count is a
        // lower bound, and the file count alone crosses any sane threshold.
        const BATCH: usize = 2048;
        const MAX_SIZED_BLOBS: usize = 8192;
        let blobs: Vec<&str> = blobs.into_iter().take(MAX_SIZED_BLOBS).collect();
        let mut bytes = 0u64;
        for batch in blobs.chunks(BATCH) {
            if left().is_zero() {
                break;
            }
            let input = batch.join("\n") + "\n";
            let Ok(sizes) = self.git_within_stdin(
                worktree_path,
                ["cat-file", "--batch-check=%(objectsize)"],
                None,
                Some(input.into_bytes()),
                left(),
            ) else {
                break;
            };
            bytes += sizes
                .lines()
                .filter_map(|l| l.trim().parse::<u64>().ok())
                .sum::<u64>();
        }
        Ok((files, bytes))
    }

    fn git_with_stdin<I, S>(
        &self,
        repo_path: &Path,
        args: I,
        envs: Option<&[(OsString, OsString)]>,
        stdin: &[u8],
    ) -> Result<String, GitCliError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let out = self.git_impl(repo_path, args, envs, Some(stdin))?;
        Ok(String::from_utf8_lossy(&out).to_string())
    }

    fn apply_default_excludes<I, S>(args: I) -> Vec<OsString>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Self::apply_pathspec_filter(args, None)
    }

    fn apply_pathspec_filter<I, S>(args: I, pathspecs: Option<&Vec<String>>) -> Vec<OsString>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let filters = Self::build_pathspec_filter(pathspecs);
        let mut args = args
            .into_iter()
            .map(|s| s.as_ref().to_os_string())
            .collect::<Vec<_>>();
        if !filters.is_empty() {
            args.push("--".into());
            args.extend(filters);
        }
        args
    }

    fn build_pathspec_filter(pathspecs: Option<&Vec<String>>) -> Vec<OsString> {
        let mut filters = Vec::new();
        filters.extend(Self::get_default_pathspec_excludes());
        if let Some(pathspecs) = pathspecs {
            for p in pathspecs {
                if p.trim().is_empty() {
                    continue;
                }
                filters.push(OsString::from(p));
            }
        }
        filters
    }

    fn get_default_pathspec_excludes() -> Vec<OsString> {
        ALWAYS_SKIP_DIRS
            .iter()
            .map(|d| OsString::from(format!(":(glob,exclude)**/{d}/")))
            .collect()
    }
}
/// Parsed entry from `git status --porcelain`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusEntry {
    /// Single-letter staged status (column X) or '?' for untracked
    pub staged: char,
    /// Single-letter unstaged status (column Y) or '?' for untracked
    pub unstaged: char,
    /// Current path (raw bytes to avoid lossy UTF-8 conversion)
    pub path: Vec<u8>,
    /// Original path (for renames), raw bytes
    pub orig_path: Option<Vec<u8>>,
    /// True if this entry is untracked ("??")
    pub is_untracked: bool,
}

/// Summary + entries for a working tree status
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeStatus {
    pub uncommitted_tracked: usize,
    pub untracked: usize,
    pub entries: Vec<StatusEntry>,
}

/// What [`GitCli::prepare_network`] computed for one network command.
struct PreparedNetwork {
    url: String,
    envs: Vec<(OsString, OsString)>,
    removed: Vec<OsString>,
}

#[cfg(test)]
mod availability_tests {
    use std::sync::atomic::Ordering;

    use super::*;

    #[test]
    fn ensure_available_probes_git_once() {
        let cli = GitCli::new();
        for _ in 0..25 {
            cli.ensure_available().unwrap();
        }
        // Other tests in this process share the probe, so at most one probe
        // ever ran, however many calls were made.
        assert_eq!(GIT_PROBES.load(Ordering::SeqCst), 1);
    }
}
