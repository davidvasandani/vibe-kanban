use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use git2::{BranchType, DiffOptions, Error as GitError, Reference, Remote, Repository, Sort};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use ts_rs::TS;
use utils::diff::{Diff, DiffChangeKind};

mod cli;
mod commit_identity;
mod validation;
pub mod workspace_fingerprint;

use cli::{ChangeType, StatusDiffEntry, StatusDiffOptions};
pub use cli::{GitCli, GitCliError, StatusEntry, WorktreeStatus};
pub use commit_identity::WorktreeCommitIdentity;
pub use utils::{github_credentials::GitHubCredentials, path::ALWAYS_SKIP_DIRS};
pub use validation::is_valid_branch_prefix;

/// Statistics for a single file based on git history
#[derive(Clone, Debug)]
pub struct FileStat {
    /// Index in the commit history (0 = HEAD, 1 = parent of HEAD, ...)
    pub last_index: usize,
    /// Number of times this file was changed in recent commits
    pub commit_count: u32,
    /// Timestamp of the most recent change
    pub last_time: DateTime<Utc>,
}

#[derive(Debug, Error)]
pub enum GitServiceError {
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    GitCLI(#[from] GitCliError),
    #[error(transparent)]
    IoError(#[from] std::io::Error),
    #[error("Invalid repository: {0}")]
    InvalidRepository(String),
    #[error("Branch not found: {0}")]
    BranchNotFound(String),
    #[error("Merge conflicts: {message}")]
    MergeConflicts {
        message: String,
        conflicted_files: Vec<String>,
    },
    #[error("Branch already exists: {0}")]
    BranchAlreadyExists(String),
    #[error("Branches diverged: {0}")]
    BranchesDiverged(String),
    #[error("{0} has uncommitted changes: {1}")]
    WorktreeDirty(String, String),
    #[error("Rebase in progress; resolve or abort it before retrying")]
    RebaseInProgress,
}

fn local_ref_present(repo: &Repository, reference: &str) -> Result<bool, GitServiceError> {
    match repo.find_reference(reference) {
        Ok(_) => Ok(true),
        Err(error) if error.code() == git2::ErrorCode::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Return whether a parent ref blocks the entire directory prefix, or just
/// this candidate is occupied (including descendants in packed refs).
fn branch_conflict(repo: &Repository, candidate: &str) -> Result<(bool, bool), GitServiceError> {
    for (end, _) in candidate.match_indices('/') {
        if local_ref_present(repo, &format!("refs/heads/{}", &candidate[..end]))? {
            return Ok((true, true));
        }
    }
    let reference = format!("refs/heads/{candidate}");
    let occupied = local_ref_present(repo, &reference)?
        || repo.commondir().join(&reference).is_dir()
        || repo
            .references_glob(&format!("{reference}/*"))?
            .next()
            .transpose()?
            .is_some();
    Ok((occupied, false))
}

/// Service for managing Git operations in task execution workflows
#[derive(Clone)]
pub struct GitService {}

// Max inline diff size for UI (in bytes). Files larger than this will have
// their contents omitted from the diff stream to avoid UI crashes.
const MAX_INLINE_DIFF_BYTES: usize = 2 * 1024 * 1024; // ~2MB

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case")]
pub enum ConflictOp {
    Rebase,
    Merge,
    CherryPick,
    Revert,
}

#[derive(Debug, Serialize, TS)]
pub struct GitBranch {
    pub name: String,
    pub is_current: bool,
    pub is_remote: bool,
    #[ts(type = "Date")]
    pub last_commit_date: DateTime<Utc>,
}

/// Whether [`GitService::push_to_remote_if_needed`] pushed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOutcome {
    Pushed,
    AlreadyUpToDate,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct GitRemote {
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct HeadInfo {
    pub branch: String,
    pub oid: String,
}

/// Commits `origin/<target>` may be ahead of a workspace's base before the
/// workspace is flagged as stale to the agent working in it.
pub const STALE_BASE_WARN_THRESHOLD: usize = 50;

/// Where a workspace's base stands relative to `origin/<target>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseFreshness {
    pub base_commit: String,
    pub upstream_ref: String,
    pub commits_behind: Option<usize>,
}

impl BaseFreshness {
    pub fn is_stale(&self) -> bool {
        self.commits_behind
            .is_some_and(|behind| behind > STALE_BASE_WARN_THRESHOLD)
    }

    /// One line describing this base for `repo_name`, with a warning when stale.
    pub fn describe(&self, repo_name: &str) -> String {
        let short = &self.base_commit[..self.base_commit.len().min(8)];
        match self.commits_behind {
            None => format!(
                "- {repo_name}: based on {short} (no {} to compare with)",
                self.upstream_ref
            ),
            Some(0) => format!(
                "- {repo_name}: based on {short}, up to date with {}",
                self.upstream_ref
            ),
            Some(behind) if self.is_stale() => format!(
                "- WARNING {repo_name}: based on {short}, which is {behind} commits behind {}. \
                 Fetch and rebase onto {} before reading or changing code.",
                self.upstream_ref, self.upstream_ref
            ),
            Some(behind) => format!(
                "- {repo_name}: based on {short}, {behind} commits behind {}",
                self.upstream_ref
            ),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Commit(git2::Oid);

impl Commit {
    pub fn new(id: git2::Oid) -> Self {
        Self(id)
    }
    pub fn as_oid(&self) -> git2::Oid {
        self.0
    }
}

impl std::fmt::Display for Commit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct WorktreeResetOptions {
    pub perform_reset: bool,
    pub force_when_dirty: bool,
    pub is_dirty: bool,
    pub log_skip_when_dirty: bool,
}

impl WorktreeResetOptions {
    pub fn new(
        perform_reset: bool,
        force_when_dirty: bool,
        is_dirty: bool,
        log_skip_when_dirty: bool,
    ) -> Self {
        Self {
            perform_reset,
            force_when_dirty,
            is_dirty,
            log_skip_when_dirty,
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct WorktreeResetOutcome {
    pub needed: bool,
    pub applied: bool,
}

impl Default for GitService {
    fn default() -> Self {
        Self::new()
    }
}

impl GitService {
    /// Create a new GitService for the given repository path
    pub fn new() -> Self {
        Self {}
    }

    pub fn is_branch_name_valid(&self, name: &str) -> bool {
        git2::Branch::name_is_valid(name).unwrap_or(false)
    }

    /// Open the repository
    pub(crate) fn open_repo(&self, repo_path: &Path) -> Result<Repository, GitServiceError> {
        Repository::open(repo_path).map_err(GitServiceError::from)
    }

    /// Returns whether a path can be opened as a git repository.
    pub fn is_repo_openable(&self, repo_path: &Path) -> bool {
        Repository::open(repo_path).is_ok()
    }

    /// Returns the `.git` directory (or worktree gitdir) for the given repo path.
    pub fn get_git_dir(&self, repo_path: &Path) -> Result<PathBuf, GitServiceError> {
        let repo = self.open_repo(repo_path)?;
        Ok(repo.path().to_path_buf())
    }

    /// Returns the common directory (shared `.git` dir across worktrees).
    pub fn get_common_dir(&self, repo_path: &Path) -> Result<PathBuf, GitServiceError> {
        let repo = self.open_repo(repo_path)?;
        Ok(repo.commondir().to_path_buf())
    }

    /// Checks if a named worktree is valid/registered in the repository.
    pub fn validate_worktree(
        &self,
        repo_path: &Path,
        worktree_name: &str,
    ) -> Result<bool, GitServiceError> {
        let repo = self.open_repo(repo_path)?;
        Ok(repo.find_worktree(worktree_name).is_ok())
    }

    /// Create a new local branch pointing at the tip of `base_branch_name`.
    pub fn create_branch(
        &self,
        repo_path: &Path,
        new_branch_name: &str,
        base_branch_name: &str,
    ) -> Result<(), GitServiceError> {
        let repo = self.open_repo(repo_path)?;
        let commit = Self::resolve_base_commit(&repo, base_branch_name)?;
        if let Err(error) = repo.branch(new_branch_name, &commit, false) {
            if error.code() == git2::ErrorCode::Exists
                || (Reference::is_valid_name(&format!("refs/heads/{new_branch_name}"))
                    && branch_conflict(&repo, new_branch_name).is_ok_and(|(occupied, _)| occupied))
            {
                return Err(GitServiceError::BranchAlreadyExists(
                    new_branch_name.to_owned(),
                ));
            }
            return Err(error.into());
        }
        Ok(())
    }

    /// The commit a new workspace branch should start from for `base_branch_name`.
    ///
    /// A bare local name (`main`) resolves to the local head, unless the
    /// repository's `origin/<name>` remote-tracking ref is strictly ahead of
    /// it, in which case the remote tip wins. A local base head can fall
    /// behind and be impossible to fast-forward (for example because a
    /// worktree has it checked out), and a workspace must never start from
    /// that stale commit when a fresher one is already fetched. A diverged or
    /// ahead local head is left alone: it holds commits `origin` lacks.
    fn resolve_base_commit<'r>(
        repo: &'r Repository,
        base_branch_name: &str,
    ) -> Result<git2::Commit<'r>, GitServiceError> {
        let base = Self::find_branch(repo, base_branch_name)?;
        let is_local = base.get().is_branch();
        let local = base.get().peel_to_commit()?;
        if !is_local {
            return Ok(local);
        }
        let Ok(remote) =
            repo.find_branch(&format!("origin/{base_branch_name}"), BranchType::Remote)
        else {
            return Ok(local);
        };
        let Ok(remote) = remote.get().peel_to_commit() else {
            return Ok(local);
        };
        if remote.id() != local.id() && repo.graph_descendant_of(remote.id(), local.id())? {
            return Ok(remote);
        }
        Ok(local)
    }

    /// Record which commit a worktree is based on and how far `origin/<target>`
    /// has moved past it, so a stale base is visible to whoever starts work.
    ///
    /// `commits_behind` is `None` when there is no `origin/<target>` to compare
    /// with (a local-only repository, or a target that is not on origin).
    pub fn base_freshness(
        &self,
        worktree_path: &Path,
        target_branch: &str,
    ) -> Result<BaseFreshness, GitServiceError> {
        let repo = self.open_repo(worktree_path)?;
        let head = repo.head()?.peel_to_commit()?;
        let name = target_branch
            .strip_prefix("origin/")
            .unwrap_or(target_branch);
        let upstream_ref = format!("origin/{name}");
        let commits_behind = match repo.find_branch(&upstream_ref, BranchType::Remote) {
            Ok(remote) => {
                let tip = remote.get().peel_to_commit()?;
                let mut walk = repo.revwalk()?;
                walk.push(tip.id())?;
                walk.hide(head.id())?;
                Some(walk.count())
            }
            Err(_) => None,
        };
        Ok(BaseFreshness {
            base_commit: head.id().to_string(),
            upstream_ref,
            commits_behind,
        })
    }

    /// Pin the commit identity of the linked worktree at `worktree_path` (see
    /// [`WorktreeCommitIdentity`]), or remove a previously pinned one when
    /// `identity` is `None`. Writes only the worktree's own config, never the
    /// repository's shared one beyond enabling `extensions.worktreeConfig`.
    pub fn apply_worktree_commit_identity(
        &self,
        worktree_path: &Path,
        identity: Option<&WorktreeCommitIdentity>,
    ) -> Result<(), GitServiceError> {
        commit_identity::apply(worktree_path, identity)
    }

    /// Ensure local (repo-scoped) identity exists for CLI commits.
    /// Sets user.name/email only if missing in the repo config.
    fn ensure_cli_commit_identity(&self, repo_path: &Path) -> Result<(), GitServiceError> {
        let repo = self.open_repo(repo_path)?;
        let cfg = repo.config()?;
        let has_name = cfg.get_string("user.name").is_ok();
        let has_email = cfg.get_string("user.email").is_ok();
        if !(has_name && has_email) {
            let mut cfg = repo.config()?;
            cfg.set_str("user.name", "Vibe Kanban")?;
            cfg.set_str("user.email", "noreply@vibekanban.com")?;
        }
        Ok(())
    }

    /// Get a signature for libgit2 commits with a safe fallback identity.
    fn signature_with_fallback<'a>(
        &self,
        repo: &'a Repository,
    ) -> Result<git2::Signature<'a>, GitServiceError> {
        match repo.signature() {
            Ok(sig) => Ok(sig),
            Err(_) => git2::Signature::now("Vibe Kanban", "noreply@vibekanban.com")
                .map_err(GitServiceError::from),
        }
    }

    fn default_remote(
        &self,
        repo: &Repository,
        repo_path: &Path,
    ) -> Result<GitRemote, GitServiceError> {
        let mut remotes = GitCli::new().list_remotes(repo_path)?;

        // Check for pushDefault config
        if let Ok(config) = repo.config()
            && let Ok(default_name) = config.get_string("remote.pushDefault")
            && let Some(idx) = remotes.iter().position(|(name, _)| name == &default_name)
        {
            let (name, url) = remotes.swap_remove(idx);
            return Ok(GitRemote { name, url });
        }

        // Fall back to first remote
        remotes
            .into_iter()
            .next()
            .map(|(name, url)| GitRemote { name, url })
            .ok_or_else(|| GitServiceError::InvalidRepository("No remotes configured".to_string()))
    }

    /// Initialize a new git repository with a main branch and initial commit
    pub fn initialize_repo_with_main_branch(
        &self,
        repo_path: &Path,
    ) -> Result<(), GitServiceError> {
        // Create directory if it doesn't exist
        if !repo_path.exists() {
            std::fs::create_dir_all(repo_path)?;
        }

        // Initialize git repository with main branch
        let repo = Repository::init_opts(
            repo_path,
            git2::RepositoryInitOptions::new()
                .initial_head("main")
                .mkdir(true),
        )?;

        // Create initial commit
        self.create_initial_commit(&repo)?;

        Ok(())
    }

    fn create_initial_commit(&self, repo: &Repository) -> Result<(), GitServiceError> {
        let signature = self.signature_with_fallback(repo)?;

        let tree_id = {
            let tree_builder = repo.treebuilder(None)?;
            tree_builder.write()?
        };
        let tree = repo.find_tree(tree_id)?;

        // Create initial commit on main branch
        let _commit_id = repo.commit(
            Some("refs/heads/main"),
            &signature,
            &signature,
            "Initial commit",
            &tree,
            &[],
        )?;

        // Set HEAD to point to main branch
        repo.set_head("refs/heads/main")?;

        Ok(())
    }

    pub fn commit(&self, path: &Path, message: &str) -> Result<bool, GitServiceError> {
        // Use Git CLI to respect sparse-checkout semantics for staging and commit
        let git = GitCli::new();
        let has_changes = git
            .has_changes(path)
            .map_err(|e| GitServiceError::InvalidRepository(format!("git status failed: {e}")))?;
        if !has_changes {
            tracing::debug!("No changes to commit!");
            return Ok(false);
        }

        self.commit_prechecked(path, message)
    }

    /// Stage and commit a worktree already identified as dirty by Git status.
    pub fn commit_prechecked(&self, path: &Path, message: &str) -> Result<bool, GitServiceError> {
        let git = GitCli::new();
        git.add_all(path)
            .map_err(|e| GitServiceError::InvalidRepository(format!("git add failed: {e}")))?;
        // Only ensure identity once we know we're about to commit
        self.ensure_cli_commit_identity(path)?;
        git.commit(path, message)
            .map_err(|e| GitServiceError::InvalidRepository(format!("git commit failed: {e}")))?;
        Ok(true)
    }

    /// Get worktree diffs against a base commit
    pub fn get_diffs(
        &self,
        worktree_path: &Path,
        base_commit: &Commit,
        path_filter: Option<&[&str]>,
    ) -> Result<Vec<Diff>, GitServiceError> {
        let mut diffs = Vec::new();
        self.visit_diffs(worktree_path, base_commit, path_filter, None, |diff| {
            diffs.push(diff)
        })?;
        Ok(diffs)
    }

    /// Visit each diff separately so stats-only callers retain no file
    /// contents. Return whether this worktree is eligible for auto-commit.
    pub fn visit_diffs(
        &self,
        worktree_path: &Path,
        base_commit: &Commit,
        path_filter: Option<&[&str]>,
        deadline: Option<std::time::Instant>,
        mut visit: impl FnMut(Diff),
    ) -> Result<bool, GitServiceError> {
        // Use Git CLI to compute diff vs base to avoid sparse false deletions
        let repo = Repository::open(worktree_path)?;
        if deadline.is_some()
            && repo
                .workdir()
                .and_then(|p| p.canonicalize().ok())
                .as_deref()
                != Some(worktree_path)
        {
            return Err(GitServiceError::InvalidRepository(
                "redirected worktree".into(),
            ));
        }
        let base_tree = repo
            .find_commit(base_commit.as_oid())?
            .tree()
            .map_err(|e| {
                GitServiceError::InvalidRepository(format!("Failed to find base commit tree: {e}"))
            })?;

        let git = GitCli::for_diff(deadline);
        let cli_opts = StatusDiffOptions {
            path_filter: path_filter.map(|fs| fs.iter().map(|s| s.to_string()).collect()),
        };
        let (entries, dirty) = git
            .diff_status_with_changes(worktree_path, base_commit, cli_opts)
            .map_err(|e| GitServiceError::InvalidRepository(format!("git diff failed: {e}")))?;
        for entry in entries {
            if deadline.is_some_and(|end| std::time::Instant::now() >= end) {
                return Err(GitCliError::CommandFailed("diff deadline exceeded".into()).into());
            }
            visit(Self::status_entry_to_diff(&repo, &base_tree, entry));
        }
        Ok(dirty)
    }

    /// Returns file paths that differ from base commit, without loading content.
    /// Much cheaper than `get_diffs` — skips content loading (`status_entry_to_diff`),
    /// only runs git name-status commands to get the file list.
    pub fn get_diff_file_paths(
        &self,
        worktree_path: &Path,
        base_commit: &Commit,
    ) -> Result<HashSet<String>, GitServiceError> {
        let git = GitCli::new();
        let entries = git
            .diff_status(
                worktree_path,
                base_commit,
                cli::StatusDiffOptions { path_filter: None },
            )
            .map_err(|e| GitServiceError::InvalidRepository(format!("git diff failed: {e}")))?;
        Ok(entries.into_iter().map(|e| e.path).collect())
    }

    /// Extract file path from a Diff (for indexing and ConversationPatch)
    pub fn diff_path(diff: &Diff) -> String {
        diff.new_path
            .clone()
            .or_else(|| diff.old_path.clone())
            .unwrap_or_default()
    }

    /// Helper function to convert blob to string content
    fn blob_to_string(blob: &git2::Blob) -> Option<String> {
        if blob.is_binary() {
            None // Skip binary files
        } else {
            std::str::from_utf8(blob.content())
                .ok()
                .map(|s| s.to_string())
        }
    }

    /// Helper function to read file content from filesystem with safety guards
    fn read_file_to_string(repo: &Repository, rel_path: &Path) -> Option<String> {
        let workdir = repo.workdir()?;
        let abs_path = workdir.join(rel_path);

        // Git stores a symbolic link as the link text. Its target can be
        // outside the workspace (or a pipe), so never read through it.
        let kind = std::fs::symlink_metadata(&abs_path).ok()?.file_type();
        if kind.is_symlink() {
            return std::fs::read_link(&abs_path)
                .ok()?
                .into_os_string()
                .into_string()
                .ok();
        }
        if !kind.is_file() {
            return None;
        }
        let bytes = match std::fs::read(&abs_path) {
            Ok(bytes) => bytes,
            Err(e) => {
                tracing::debug!("Failed to read file from filesystem: {:?}: {}", abs_path, e);
                return None;
            }
        };

        // Size guard - skip files larger than UI inline threshold
        if bytes.len() > MAX_INLINE_DIFF_BYTES {
            tracing::debug!(
                "Skipping large file ({}KB): {:?}",
                bytes.len() / 1024,
                abs_path
            );
            return None;
        }

        // Binary guard - skip files containing null bytes
        if bytes.contains(&0) {
            tracing::debug!("Skipping binary file: {:?}", abs_path);
            return None;
        }

        // UTF-8 validation
        match String::from_utf8(bytes) {
            Ok(content) => Some(content),
            Err(e) => {
                tracing::debug!("File is not valid UTF-8: {:?}: {}", abs_path, e);
                None
            }
        }
    }

    /// Create Diff entries from git_cli::StatusDiffEntry
    /// New Diff format is flattened with change kind, paths, and optional contents.
    fn status_entry_to_diff(repo: &Repository, base_tree: &git2::Tree, e: StatusDiffEntry) -> Diff {
        // Map ChangeType to DiffChangeKind
        let mut change = match e.change {
            ChangeType::Added => DiffChangeKind::Added,
            ChangeType::Deleted => DiffChangeKind::Deleted,
            ChangeType::Modified => DiffChangeKind::Modified,
            ChangeType::Renamed => DiffChangeKind::Renamed,
            ChangeType::Copied => DiffChangeKind::Copied,
            // Treat type changes and unmerged as modified for now
            ChangeType::TypeChanged | ChangeType::Unmerged => DiffChangeKind::Modified,
            ChangeType::Unknown(_) => DiffChangeKind::Modified,
        };

        // Determine old/new paths based on change
        let (old_path_opt, new_path_opt): (Option<String>, Option<String>) = match e.change {
            ChangeType::Added => (None, Some(e.path.clone())),
            ChangeType::Deleted => (Some(e.old_path.unwrap_or(e.path.clone())), None),
            ChangeType::Modified | ChangeType::TypeChanged | ChangeType::Unmerged => (
                Some(e.old_path.unwrap_or(e.path.clone())),
                Some(e.path.clone()),
            ),
            ChangeType::Renamed | ChangeType::Copied => (e.old_path.clone(), Some(e.path.clone())),
            ChangeType::Unknown(_) => (e.old_path.clone(), Some(e.path.clone())),
        };

        // Decide if we should omit content by size (either side)
        let mut content_omitted = false;
        // Old side (from base tree)
        if let Some(ref oldp) = old_path_opt {
            let rel = std::path::Path::new(oldp);
            if let Ok(entry) = base_tree.get_path(rel)
                && entry.kind() == Some(git2::ObjectType::Blob)
                && let Ok(blob) = repo.find_blob(entry.id())
                && !blob.is_binary()
                && blob.size() > MAX_INLINE_DIFF_BYTES
            {
                content_omitted = true;
            }
        }
        // New side (from filesystem)
        if let Some(ref newp) = new_path_opt
            && let Some(workdir) = repo.workdir()
        {
            let abs = workdir.join(newp);
            if let Ok(md) = std::fs::symlink_metadata(&abs)
                && (md.len() as usize) > MAX_INLINE_DIFF_BYTES
            {
                content_omitted = true;
            }
        }

        // Load contents only if not omitted
        let (old_content, new_content) = if content_omitted {
            (None, None)
        } else {
            // Load old content from base tree if possible
            let old_content = if let Some(ref oldp) = old_path_opt {
                let rel = std::path::Path::new(oldp);
                match base_tree.get_path(rel) {
                    Ok(entry) if entry.kind() == Some(git2::ObjectType::Blob) => repo
                        .find_blob(entry.id())
                        .ok()
                        .and_then(|b| Self::blob_to_string(&b)),
                    _ => None,
                }
            } else {
                None
            };

            // Load new content from filesystem (worktree) when available
            let new_content = if let Some(ref newp) = new_path_opt {
                let rel = std::path::Path::new(newp);
                Self::read_file_to_string(repo, rel)
            } else {
                None
            };
            (old_content, new_content)
        };

        // If reported as Modified but content is identical, treat as a permission-only change
        if matches!(change, DiffChangeKind::Modified)
            && old_content.is_some()
            && new_content.is_some()
            && old_content == new_content
        {
            change = DiffChangeKind::PermissionChange;
        }

        // Compute line stats from available content
        let (additions, deletions) = match (&old_content, &new_content) {
            (Some(old), Some(new)) => {
                let (adds, dels) = compute_line_change_counts(old, new);
                (Some(adds), Some(dels))
            }
            (Some(old), None) => {
                // File deleted - all lines are deletions
                (Some(0), Some(old.lines().count()))
            }
            (None, Some(new)) => {
                // File added - all lines are additions
                (Some(new.lines().count()), Some(0))
            }
            (None, None) => (None, None),
        };

        Diff {
            change,
            old_path: old_path_opt,
            new_path: new_path_opt,
            old_content,
            new_content,
            content_omitted,
            additions,
            deletions,
            repo_id: None,
        }
    }

    /// Find where a branch is currently checked out
    fn find_checkout_path_for_branch(
        &self,
        repo_path: &Path,
        branch_name: &str,
    ) -> Result<Option<std::path::PathBuf>, GitServiceError> {
        let git_cli = GitCli::new();
        let worktrees = git_cli.list_worktrees(repo_path).map_err(|e| {
            GitServiceError::InvalidRepository(format!("git worktree list failed: {e}"))
        })?;

        for worktree in worktrees {
            if let Some(ref branch) = worktree.branch
                && branch == branch_name
            {
                return Ok(Some(std::path::PathBuf::from(worktree.path)));
            }
        }
        Ok(None)
    }

    /// Merge changes from a task branch into the base branch.
    pub fn merge_changes(
        &self,
        base_worktree_path: &Path,
        task_worktree_path: &Path,
        task_branch_name: &str,
        base_branch_name: &str,
        commit_message: &str,
    ) -> Result<String, GitServiceError> {
        self.merge_changes_pinned(
            base_worktree_path,
            task_worktree_path,
            task_branch_name,
            base_branch_name,
            commit_message,
            None,
        )
    }

    /// For a pinned merge: the value to compare-and-swap the base repository's
    /// task branch from. `Some(Some(observed))` when it is the pinned tip or an
    /// ancestor of it (a courtesy copy that lagged — moving it to the squash
    /// keeps later mirror pushes fast-forward), `Some(None)` when it does not
    /// exist, `None` when it points elsewhere (moved on: leave it).
    ///
    /// Also `None` when the branch is checked out anywhere in the base
    /// repository (an operator's checkout of the courtesy copy): moving a
    /// checked-out ref under its worktree would make its files read as local
    /// changes against the new tip.
    fn squash_cas_base(
        &self,
        base_worktree_path: &Path,
        repo: &Repository,
        branch: &str,
        pinned: &str,
    ) -> Option<Option<git2::Oid>> {
        let pinned = git2::Oid::from_str(pinned).ok()?;
        if !matches!(
            self.find_checkout_path_for_branch(base_worktree_path, branch),
            Ok(None)
        ) {
            return None;
        }
        let refname = format!("refs/heads/{branch}");
        match repo.refname_to_id(&refname) {
            Ok(observed) if observed == pinned => Some(Some(observed)),
            Ok(observed) => repo
                .graph_descendant_of(pinned, observed)
                .ok()
                .filter(|is| *is)
                .map(|_| Some(observed)),
            Err(e) if e.code() == git2::ErrorCode::NotFound => Some(None),
            Err(_) => None,
        }
    }

    /// After a pinned merge whose authoritative branch has moved to `new_tip`:
    /// move `branch` in `base_path` (a courtesy copy) there too, from a value
    /// it is verified to hold — the pinned tip or an ancestor of it (a copy
    /// that lagged) — and only if no worktree has it checked out. Returns
    /// whether it moved.
    pub fn advance_lagging_copy(
        &self,
        base_path: &Path,
        branch: &str,
        pinned: &str,
        new_tip: &str,
    ) -> Result<bool, GitServiceError> {
        let repo = self.open_repo(base_path)?;
        let refname = format!("refs/heads/{branch}");
        let new_tip = git2::Oid::from_str(new_tip)?;
        match self.squash_cas_base(base_path, &repo, branch, pinned) {
            Some(Some(observed)) => {
                repo.reference_matching(
                    &refname,
                    new_tip,
                    true,
                    observed,
                    "Follow the workspace branch after squash merge",
                )?;
                Ok(true)
            }
            Some(None) => {
                repo.reference(
                    &refname,
                    new_tip,
                    false,
                    "Follow the workspace branch after squash merge",
                )?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// [`Self::merge_changes`] that merges exactly `expected_task_tip` (when
    /// given) rather than whatever `task_branch_name` points at by the time it
    /// is read: the divergence check and the squash both use that commit, and
    /// the task branch is moved only if it is still at it (a conditional ref
    /// update), so a commit landing mid-merge is never silently dropped.
    pub fn merge_changes_pinned(
        &self,
        base_worktree_path: &Path,
        task_worktree_path: &Path,
        task_branch_name: &str,
        base_branch_name: &str,
        commit_message: &str,
        expected_task_tip: Option<&str>,
    ) -> Result<String, GitServiceError> {
        // Open the repositories
        let task_repo = self.open_repo(task_worktree_path)?;
        let base_repo = self.open_repo(base_worktree_path)?;

        // Check if base branch is ahead of task branch - this indicates the base has moved
        // ahead since the task was created, which should block the merge
        let task_behind = match expected_task_tip {
            Some(tip) => {
                let tip = git2::Oid::from_str(tip)?;
                let base = Self::find_branch(&base_repo, base_branch_name)?;
                let base_oid = base
                    .get()
                    .target()
                    .ok_or_else(|| GitServiceError::BranchNotFound(base_branch_name.to_string()))?;
                base_repo.graph_ahead_behind(tip, base_oid)?.1
            }
            None => {
                self.get_branch_status(base_worktree_path, task_branch_name, base_branch_name)?
                    .1
            }
        };
        let merge_source = expected_task_tip.unwrap_or(task_branch_name);

        if task_behind > 0 {
            return Err(GitServiceError::BranchesDiverged(format!(
                "Cannot merge: base branch '{base_branch_name}' is {task_behind} commits ahead of task branch '{task_branch_name}'. The base branch has moved forward since the task was created.",
            )));
        }

        // Check where base branch is checked out (if anywhere)
        match self.find_checkout_path_for_branch(base_worktree_path, base_branch_name)? {
            Some(base_checkout_path) => {
                // base branch is checked out somewhere - use CLI merge
                let git_cli = GitCli::new();

                // Safety check: base branch has no staged changes
                if git_cli
                    .has_staged_changes(&base_checkout_path)
                    .map_err(|e| {
                        GitServiceError::InvalidRepository(format!("git diff --cached failed: {e}"))
                    })?
                {
                    return Err(GitServiceError::WorktreeDirty(
                        base_branch_name.to_string(),
                        "staged changes present".to_string(),
                    ));
                }

                // Use CLI merge in base context
                self.ensure_cli_commit_identity(&base_checkout_path)?;
                let sha = git_cli
                    .merge_squash_commit(
                        &base_checkout_path,
                        base_branch_name,
                        merge_source,
                        commit_message,
                    )
                    .map_err(|e| {
                        GitServiceError::InvalidRepository(format!("CLI merge failed: {e}"))
                    })?;

                // Update task branch ref for continuity — only from the pinned
                // tip, so a commit that landed meanwhile is not overwritten.
                let task_refname = format!("refs/heads/{task_branch_name}");
                match expected_task_tip {
                    // Pinned (a clustered workspace): the task branch here is
                    // only a courtesy copy. It is moved by the caller with
                    // `advance_lagging_copy`, after the authoritative branch
                    // has moved — never before, or a commit that landed
                    // meanwhile would leave the copy off the real history.
                    Some(_) => {}
                    None => {
                        git_cli
                            .update_ref(base_worktree_path, &task_refname, &sha)
                            .map_err(|e| {
                                GitServiceError::InvalidRepository(format!(
                                    "git update-ref failed: {e}"
                                ))
                            })?;
                    }
                }

                Ok(sha)
            }
            None => {
                // base branch not checked out anywhere - use libgit2 pure ref operations.
                // Pinned, the task worktree may belong to a different
                // repository (a clustered workspace's shared store) whose copy
                // of the base branch is not the registered one: then read the
                // base from, and write the squash into, the base repository,
                // which the caller has already given the pinned commit.
                let merge_repo = if expected_task_tip.is_some() {
                    &base_repo
                } else {
                    &task_repo
                };
                let base_branch = Self::find_branch(merge_repo, base_branch_name)?;

                // Resolve commits
                let base_commit = base_branch.get().peel_to_commit()?;
                let task_commit = match expected_task_tip {
                    Some(tip) => merge_repo.find_commit(git2::Oid::from_str(tip)?)?,
                    None => Self::find_branch(&task_repo, task_branch_name)?
                        .get()
                        .peel_to_commit()?,
                };

                // Create the squash commit in-memory (no checkout) and update the base branch ref
                let signature = self.signature_with_fallback(merge_repo)?;
                let squash_commit_id = self.perform_squash_merge(
                    merge_repo,
                    &base_commit,
                    &task_commit,
                    &signature,
                    commit_message,
                    base_branch_name,
                )?;

                // Update the task branch to the new squash commit so follow-up
                // work can continue from the merged state without conflicts.
                let task_refname = format!("refs/heads/{task_branch_name}");
                match expected_task_tip {
                    // Pinned (a clustered workspace): the task branch here is
                    // only a courtesy copy. It is moved by the caller with
                    // `advance_lagging_copy`, after the authoritative branch
                    // has moved — never before, or a commit that landed
                    // meanwhile would leave the copy off the real history.
                    Some(_) => {}
                    None => {
                        base_repo.reference(
                            &task_refname,
                            squash_commit_id,
                            true,
                            "Reset task branch after squash merge",
                        )?;
                    }
                }

                Ok(squash_commit_id.to_string())
            }
        }
    }
    fn get_branch_status_inner(
        &self,
        repo: &Repository,
        branch_ref: &Reference,
        base_branch_ref: &Reference,
    ) -> Result<(usize, usize), GitServiceError> {
        let (a, b) = repo.graph_ahead_behind(
            branch_ref.target().ok_or(GitServiceError::BranchNotFound(
                "Branch not found".to_string(),
            ))?,
            base_branch_ref
                .target()
                .ok_or(GitServiceError::BranchNotFound(
                    "Branch not found".to_string(),
                ))?,
        )?;
        Ok((a, b))
    }

    pub fn get_branch_status(
        &self,
        repo_path: &Path,
        branch_name: &str,
        base_branch_name: &str,
    ) -> Result<(usize, usize), GitServiceError> {
        let repo = Repository::open(repo_path)?;
        let branch = Self::find_branch(&repo, branch_name)?;
        let base_branch = Self::find_branch(&repo, base_branch_name)?;
        self.get_branch_status_inner(
            &repo,
            &branch.into_reference(),
            &base_branch.into_reference(),
        )
    }

    pub fn get_base_commit(
        &self,
        repo_path: &Path,
        branch_name: &str,
        base_branch_name: &str,
    ) -> Result<Commit, GitServiceError> {
        let repo = Repository::open(repo_path)?;
        let branch = Self::find_branch(&repo, branch_name)?;
        let base_branch = Self::find_branch(&repo, base_branch_name)?;
        // Find the common ancestor (merge base)
        let oid = repo
            .merge_base(
                branch.get().peel_to_commit()?.id(),
                base_branch.get().peel_to_commit()?.id(),
            )
            .map_err(GitServiceError::from)?;
        Ok(Commit::new(oid))
    }

    /// The commit a workspace diff is measured against: the merge-base of the
    /// worktree's current HEAD and the resolved target branch.
    ///
    /// Unlike [`Self::get_base_commit`] this does not use the recorded
    /// workspace branch (agents may switch the worktree to another branch), and
    /// the target prefers `origin/<target>` when it is strictly ahead of a
    /// stale local head (see `resolve_base_commit`).
    pub fn get_diff_base_commit(
        &self,
        worktree_path: &Path,
        target_branch: &str,
    ) -> Result<Commit, GitServiceError> {
        let repo = self.open_repo(worktree_path)?;
        let head = repo.head()?.peel_to_commit()?;
        let target = match Self::resolve_base_commit(&repo, target_branch) {
            Ok(commit) => commit,
            // A worktree clone may only carry `origin/<target>`.
            Err(GitServiceError::BranchNotFound(_)) if !target_branch.starts_with("origin/") => {
                Self::resolve_base_commit(&repo, &format!("origin/{target_branch}"))?
            }
            Err(e) => return Err(e),
        };
        let oid = repo
            .merge_base(head.id(), target.id())
            .map_err(GitServiceError::from)?;
        Ok(Commit::new(oid))
    }

    pub fn get_remote_branch_status(
        &self,
        repo_path: &Path,
        branch_name: &str,
        base_branch_name: Option<&str>,
        credentials: &GitHubCredentials,
    ) -> Result<(usize, usize), GitServiceError> {
        let repo = Repository::open(repo_path)?;
        let branch_ref = Self::find_branch(&repo, branch_name)?.into_reference();
        // base branch is either given or upstream of branch_name
        let base_branch_ref = if let Some(bn) = base_branch_name {
            Self::find_branch(&repo, bn)?
        } else {
            repo.find_branch(branch_name, BranchType::Local)?
                .upstream()?
        }
        .into_reference();
        let remote = self.get_remote_from_branch_ref(&repo, &base_branch_ref)?;
        self.fetch_all_from_remote(&repo, &remote, credentials)?;
        // Re-resolve after fetching: the reference read above still holds the
        // pre-fetch target, which would compare against the stale tip.
        let base_name = base_branch_ref.name().map(str::to_string);
        let base_branch_ref = match base_name {
            Some(name) => repo.find_reference(&name)?,
            None => base_branch_ref,
        };
        self.get_branch_status_inner(&repo, &branch_ref, &base_branch_ref)
    }

    pub fn is_worktree_clean(&self, worktree_path: &Path) -> Result<bool, GitServiceError> {
        let repo = self.open_repo(worktree_path)?;
        match self.check_worktree_clean(&repo) {
            Ok(()) => Ok(true),
            Err(GitServiceError::WorktreeDirty(_, _)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Check if the worktree is clean (no uncommitted changes to tracked files)
    fn check_worktree_clean(&self, repo: &Repository) -> Result<(), GitServiceError> {
        let mut status_options = git2::StatusOptions::new();
        status_options
            .include_untracked(false) // Don't include untracked files
            .include_ignored(false); // Don't include ignored files

        let statuses = repo.statuses(Some(&mut status_options))?;

        if !statuses.is_empty() {
            let mut dirty_files = Vec::new();
            for entry in statuses.iter() {
                let status = entry.status();
                // Only consider files that are actually tracked and modified
                if status.intersects(
                    git2::Status::INDEX_MODIFIED
                        | git2::Status::INDEX_NEW
                        | git2::Status::INDEX_DELETED
                        | git2::Status::INDEX_RENAMED
                        | git2::Status::INDEX_TYPECHANGE
                        | git2::Status::WT_MODIFIED
                        | git2::Status::WT_DELETED
                        | git2::Status::WT_RENAMED
                        | git2::Status::WT_TYPECHANGE,
                ) && let Some(path) = entry.path()
                {
                    dirty_files.push(path.to_string());
                }
            }

            if !dirty_files.is_empty() {
                let branch_name = repo
                    .head()
                    .ok()
                    .and_then(|h| h.shorthand().map(|s| s.to_string()))
                    .unwrap_or_else(|| "unknown branch".to_string());
                return Err(GitServiceError::WorktreeDirty(
                    branch_name,
                    dirty_files.join(", "),
                ));
            }
        }

        Ok(())
    }

    /// Get the HEAD commit OID for a repo/worktree. Returns None if HEAD is unborn.
    pub fn get_head_commit(&self, repo_path: &Path) -> Option<Commit> {
        let repo = self.open_repo(repo_path).ok()?;
        let head = repo.head().ok()?;
        head.target().map(Commit::new)
    }

    /// Returns true if HEAD's first parent is `expected_parent_oid` (i.e., HEAD is a simple commit on top of it).
    pub fn is_head_child_of(&self, repo_path: &Path, expected_parent_oid: git2::Oid) -> bool {
        let check = || -> Option<bool> {
            let repo = self.open_repo(repo_path).ok()?;
            let oid = repo.head().ok()?.target()?;
            let parent = repo.find_commit(oid).ok()?.parent(0).ok()?;
            Some(parent.id() == expected_parent_oid)
        };
        check().unwrap_or(false)
    }

    /// Get current HEAD information including branch name and commit OID
    pub fn get_head_info(&self, repo_path: &Path) -> Result<HeadInfo, GitServiceError> {
        let repo = self.open_repo(repo_path)?;
        let head = repo.head()?;

        let branch = if let Some(branch_name) = head.shorthand() {
            branch_name.to_string()
        } else {
            "HEAD".to_string()
        };

        let oid = if let Some(target_oid) = head.target() {
            target_oid.to_string()
        } else {
            // Handle case where HEAD exists but has no target (empty repo)
            return Err(GitServiceError::InvalidRepository(
                "Repository HEAD has no target commit".to_string(),
            ));
        };

        Ok(HeadInfo { branch, oid })
    }

    pub fn get_current_branch(&self, repo_path: &Path) -> Result<String, GitServiceError> {
        Ok(self.get_head_info(repo_path)?.branch)
    }

    /// Get the commit OID (as hex string) for a given branch without modifying HEAD
    pub fn get_branch_oid(
        &self,
        repo_path: &Path,
        branch_name: &str,
    ) -> Result<String, GitServiceError> {
        let repo = self.open_repo(repo_path)?;
        let branch = Self::find_branch(&repo, branch_name)?;
        let oid = branch.get().peel_to_commit()?.id().to_string();
        Ok(oid)
    }

    pub fn get_fork_point(
        &self,
        worktree_path: &Path,
        target_branch: &str,
        task_branch: &str,
    ) -> Result<String, GitServiceError> {
        let git = GitCli::new();
        Ok(git.merge_base(worktree_path, target_branch, task_branch)?)
    }

    /// Return the full worktree status including all entries
    pub fn get_worktree_status(
        &self,
        worktree_path: &Path,
    ) -> Result<WorktreeStatus, GitServiceError> {
        let cli = GitCli::new();
        cli.get_worktree_status(worktree_path)
            .map_err(|e| GitServiceError::InvalidRepository(format!("git status failed: {e}")))
    }

    /// Return (uncommitted_tracked_changes, untracked_files) counts in worktree
    pub fn get_worktree_change_counts(
        &self,
        worktree_path: &Path,
    ) -> Result<(usize, usize), GitServiceError> {
        let st = self.get_worktree_status(worktree_path)?;
        Ok((st.uncommitted_tracked, st.untracked))
    }

    /// Evaluate whether any action is needed to reset to `target_commit_oid` and
    /// optionally perform the actions.
    pub fn reconcile_worktree_to_commit(
        &self,
        worktree_path: &Path,
        target_commit_oid: &str,
        options: WorktreeResetOptions,
    ) -> WorktreeResetOutcome {
        let WorktreeResetOptions {
            perform_reset,
            force_when_dirty,
            is_dirty,
            log_skip_when_dirty,
        } = options;

        let head_oid = self.get_head_info(worktree_path).ok().map(|h| h.oid);
        let mut outcome = WorktreeResetOutcome::default();

        if head_oid.as_deref() != Some(target_commit_oid) || is_dirty {
            outcome.needed = true;

            if perform_reset {
                if is_dirty && !force_when_dirty {
                    if log_skip_when_dirty {
                        tracing::warn!("Worktree dirty; skipping reset as not forced");
                    }
                } else {
                    if is_dirty {
                        // force_when_dirty is set: reset --hard + clean -fd will
                        // discard uncommitted work. Surface it so the loss is not
                        // silent (full UI surfacing tracked in VAS-104).
                        tracing::warn!(
                            "Force-resetting dirty worktree {} to {}; uncommitted changes will be discarded",
                            worktree_path.display(),
                            target_commit_oid
                        );
                    }
                    if let Err(e) = self.reset_worktree_to_commit(
                        worktree_path,
                        target_commit_oid,
                        force_when_dirty,
                    ) {
                        tracing::error!("Failed to reset worktree: {}", e);
                    } else {
                        outcome.applied = true;
                    }
                }
            }
        }

        outcome
    }

    /// Reset the given worktree to the specified commit SHA.
    /// If `force` is false and the worktree is dirty, returns WorktreeDirty error.
    pub fn reset_worktree_to_commit(
        &self,
        worktree_path: &Path,
        commit_sha: &str,
        force: bool,
    ) -> Result<(), GitServiceError> {
        let repo = self.open_repo(worktree_path)?;
        if !force {
            // Avoid clobbering uncommitted changes unless explicitly forced
            self.check_worktree_clean(&repo)?;
        }
        let cli = GitCli::new();
        cli.git(worktree_path, ["reset", "--hard", commit_sha])
            .map_err(|e| {
                GitServiceError::InvalidRepository(format!("git reset --hard failed: {e}"))
            })?;
        if force {
            cli.git(worktree_path, ["clean", "-fd"]).map_err(|e| {
                GitServiceError::InvalidRepository(format!("git clean -fd failed: {e}"))
            })?;
        }
        // Reapply sparse-checkout if configured (non-fatal)
        let _ = cli.git(worktree_path, ["sparse-checkout", "reapply"]);
        Ok(())
    }

    /// Add a worktree for a branch, optionally creating the branch
    pub fn add_worktree(
        &self,
        repo_path: &Path,
        worktree_path: &Path,
        branch: &str,
        create_branch: bool,
    ) -> Result<(), GitServiceError> {
        let git = GitCli::new();
        git.worktree_add(repo_path, worktree_path, branch, create_branch)
            .map_err(|e| GitServiceError::InvalidRepository(e.to_string()))?;
        Ok(())
    }

    /// Remove a worktree
    pub fn remove_worktree(
        &self,
        repo_path: &Path,
        worktree_path: &Path,
        force: bool,
    ) -> Result<(), GitServiceError> {
        let git = GitCli::new();
        git.worktree_remove(repo_path, worktree_path, force)
            .map_err(|e| GitServiceError::InvalidRepository(e.to_string()))?;
        Ok(())
    }

    /// Move a worktree to a new location
    pub fn move_worktree(
        &self,
        repo_path: &Path,
        old_path: &Path,
        new_path: &Path,
    ) -> Result<(), GitServiceError> {
        let git = GitCli::new();
        git.worktree_move(repo_path, old_path, new_path)
            .map_err(|e| GitServiceError::InvalidRepository(e.to_string()))?;
        Ok(())
    }

    pub fn prune_worktrees(&self, repo_path: &Path) -> Result<(), GitServiceError> {
        let git = GitCli::new();
        git.worktree_prune(repo_path)
            .map_err(|e| GitServiceError::InvalidRepository(e.to_string()))?;
        Ok(())
    }

    /// Repair a worktree's administrative linkage in place (non-destructive).
    ///
    /// Reconnects a worktree whose git admin files drifted out of sync with the
    /// repository WITHOUT deleting and recreating the working directory, so
    /// untracked files (e.g. `node_modules`) and uncommitted changes survive.
    pub fn repair_worktree(
        &self,
        repo_path: &Path,
        worktree_path: &Path,
    ) -> Result<(), GitServiceError> {
        let git = GitCli::new();
        // Attempt both repair directions independently — one can succeed when
        // the other can't, so neither should short-circuit the other:
        // - from the main repo, naming the worktree: fixes the repo-side
        //   `gitdir` pointer (and the worktree's `.git` file) when the repo can
        //   resolve the worktree.
        // - from within the worktree: fixes the worktree's `.git` file (and the
        //   repo-side admin files) when only the worktree side is resolvable.
        let from_repo = git.worktree_repair(repo_path, &[worktree_path]);
        let from_worktree = git.worktree_repair(worktree_path, &[]);
        match (from_repo, from_worktree) {
            // At least one direction repaired successfully.
            (Ok(()), _) | (_, Ok(())) => Ok(()),
            // Both failed — surface the repo-side error (the primary attempt).
            (Err(e), Err(_)) => Err(GitServiceError::InvalidRepository(e.to_string())),
        }
    }

    pub fn delete_branch(
        &self,
        repo_path: &Path,
        branch_name: &str,
    ) -> Result<(), GitServiceError> {
        let git = GitCli::new();
        git.delete_branch(repo_path, branch_name)
            .map_err(|e| GitServiceError::InvalidRepository(e.to_string()))?;
        Ok(())
    }

    pub fn get_all_branches(&self, repo_path: &Path) -> Result<Vec<GitBranch>, GitServiceError> {
        let repo = Repository::open(repo_path)?;
        let current_branch = self.get_current_branch(repo_path).unwrap_or_default();
        let mut branches = Vec::new();

        // Helper function to get last commit date for a branch
        let get_last_commit_date = |branch: &git2::Branch| -> Result<DateTime<Utc>, git2::Error> {
            if let Some(target) = branch.get().target()
                && let Ok(commit) = repo.find_commit(target)
            {
                let timestamp = commit.time().seconds();
                return Ok(DateTime::from_timestamp(timestamp, 0).unwrap_or_else(Utc::now));
            }
            Ok(Utc::now()) // Default to now if we can't get the commit date
        };

        // Get local branches
        let local_branches = repo.branches(Some(BranchType::Local))?;
        for branch_result in local_branches {
            let (branch, _) = branch_result?;
            if let Some(name) = branch.name()? {
                let last_commit_date = get_last_commit_date(&branch)?;
                branches.push(GitBranch {
                    name: name.to_string(),
                    is_current: name == current_branch,
                    is_remote: false,
                    last_commit_date,
                });
            }
        }

        // Get remote branches
        let remote_branches = repo.branches(Some(BranchType::Remote))?;
        for branch_result in remote_branches {
            let (branch, _) = branch_result?;
            if let Some(name) = branch.name()? {
                // Skip remote HEAD references
                if !name.ends_with("/HEAD") {
                    let last_commit_date = get_last_commit_date(&branch)?;
                    branches.push(GitBranch {
                        name: name.to_string(),
                        is_current: false,
                        is_remote: true,
                        last_commit_date,
                    });
                }
            }
        }

        // Sort branches: current first, then by most recent commit date
        branches.sort_by(|a, b| {
            if a.is_current && !b.is_current {
                std::cmp::Ordering::Less
            } else if !a.is_current && b.is_current {
                std::cmp::Ordering::Greater
            } else {
                // Sort by most recent commit date (newest first)
                b.last_commit_date.cmp(&a.last_commit_date)
            }
        });

        Ok(branches)
    }

    /// Perform a squash merge of task branch into base branch, but fail on conflicts
    fn perform_squash_merge(
        &self,
        repo: &Repository,
        base_commit: &git2::Commit,
        task_commit: &git2::Commit,
        signature: &git2::Signature,
        commit_message: &str,
        base_branch_name: &str,
    ) -> Result<git2::Oid, GitServiceError> {
        // In-memory merge to detect conflicts without touching the working tree
        let mut merge_opts = git2::MergeOptions::new();
        // Safety and correctness options
        merge_opts.find_renames(true); // improve rename handling
        merge_opts.fail_on_conflict(true); // bail out instead of generating conflicted index
        let mut index = repo.merge_commits(base_commit, task_commit, Some(&merge_opts))?;

        // If there are conflicts, return an error
        if index.has_conflicts() {
            return Err(GitServiceError::MergeConflicts {
                message: "Merge failed due to conflicts. Please resolve conflicts manually."
                    .to_string(),
                conflicted_files: vec![],
            });
        }

        // Write the merged tree back to the repository
        let tree_id = index.write_tree_to(repo)?;
        let tree = repo.find_tree(tree_id)?;

        // Create a squash commit: use merged tree with base_commit as sole parent
        let squash_commit_id = repo.commit(
            None,           // Don't update any reference yet
            signature,      // Author
            signature,      // Committer
            commit_message, // Custom message
            &tree,          // Merged tree content
            &[base_commit], // Single parent: base branch commit
        )?;

        // Update the base branch reference to point to the new commit
        let refname = format!("refs/heads/{base_branch_name}");
        repo.reference(&refname, squash_commit_id, true, "Squash merge")?;

        Ok(squash_commit_id)
    }

    /// Rebase a worktree branch onto a new base
    pub fn rebase_branch(
        &self,
        repo_path: &Path,
        worktree_path: &Path,
        new_base_branch: &str,
        old_base_branch: &str,
        task_branch: &str,
        credentials: &GitHubCredentials,
    ) -> Result<String, GitServiceError> {
        let worktree_repo = Repository::open(worktree_path)?;
        let main_repo = self.open_repo(repo_path)?;

        // Safety guard: never operate on a dirty worktree. This preserves any
        // uncommitted changes to tracked files by failing fast instead of
        // resetting or cherry-picking over them. Untracked files are allowed.
        self.check_worktree_clean(&worktree_repo)?;

        // If a rebase is already in progress, refuse to proceed instead of
        // aborting (which might destroy user changes mid-rebase).
        let git = GitCli::new();
        if git.is_rebase_in_progress(worktree_path).unwrap_or(false) {
            return Err(GitServiceError::RebaseInProgress);
        }

        // Get the target base branch reference
        let nbr = Self::find_branch(&main_repo, new_base_branch)?.into_reference();
        // If the target base is remote, update it first so CLI sees latest
        if nbr.is_remote() {
            self.fetch_branch_from_remote(&main_repo, &nbr, credentials)?;
        }

        // Ensure identity for any commits produced by rebase
        self.ensure_cli_commit_identity(worktree_path)?;
        // Use git CLI rebase to carry out the operation safely
        match git.rebase_onto(worktree_path, new_base_branch, old_base_branch, task_branch) {
            Ok(()) => {}
            Err(GitCliError::RebaseInProgress) => {
                return Err(GitServiceError::RebaseInProgress);
            }
            Err(GitCliError::CommandFailed(stderr)) => {
                // If the CLI indicates conflicts, return a concise, actionable error.
                let looks_like_conflict = stderr.contains("could not apply")
                    || stderr.contains("CONFLICT")
                    || stderr.to_lowercase().contains("resolve all conflicts");
                if looks_like_conflict {
                    // Determine current attempt branch name for clarity
                    let attempt_branch = worktree_repo
                        .head()
                        .ok()
                        .and_then(|h| h.shorthand().map(|s| s.to_string()))
                        .unwrap_or_else(|| "(unknown)".to_string());
                    // List conflicted files (best-effort)
                    let conflicted_files =
                        git.get_conflicted_files(worktree_path).unwrap_or_default();
                    let files_part = if conflicted_files.is_empty() {
                        "".to_string()
                    } else {
                        let mut sample = conflicted_files.clone();
                        let total = sample.len();
                        sample.truncate(10);
                        let list = sample.join(", ");
                        if total > sample.len() {
                            format!(
                                " Conflicted files (showing {} of {}): {}.",
                                sample.len(),
                                total,
                                list
                            )
                        } else {
                            format!(" Conflicted files: {list}.")
                        }
                    };
                    let msg = format!(
                        "Rebase encountered merge conflicts while rebasing '{attempt_branch}' onto '{new_base_branch}'.{files_part} Resolve conflicts and then continue or abort."
                    );
                    return Err(GitServiceError::MergeConflicts {
                        message: msg,
                        conflicted_files,
                    });
                }
                return Err(GitServiceError::InvalidRepository(format!(
                    "Rebase failed: {}",
                    stderr.lines().next().unwrap_or("")
                )));
            }
            Err(e) => {
                return Err(GitServiceError::InvalidRepository(format!(
                    "git rebase failed: {e}"
                )));
            }
        }

        // Return resulting HEAD commit
        let final_commit = worktree_repo.head()?.peel_to_commit()?;
        Ok(final_commit.id().to_string())
    }

    /// Returns true if the branch is a remote-tracking branch (not local).
    pub fn is_remote_branch(
        &self,
        repo_path: &Path,
        branch_name: &str,
    ) -> Result<bool, GitServiceError> {
        let repo = self.open_repo(repo_path)?;
        match repo.find_branch(branch_name, BranchType::Local) {
            Ok(_) => Ok(false),
            Err(_) => match repo.find_branch(branch_name, BranchType::Remote) {
                Ok(_) => Ok(true),
                Err(_) => Err(GitServiceError::BranchNotFound(branch_name.to_string())),
            },
        }
    }

    pub fn check_branch_exists(
        &self,
        repo_path: &Path,
        branch_name: &str,
    ) -> Result<bool, GitServiceError> {
        let repo = self.open_repo(repo_path)?;
        match repo.find_branch(branch_name, BranchType::Local) {
            Ok(_) => Ok(true),
            Err(_) => match repo.find_branch(branch_name, BranchType::Remote) {
                Ok(_) => Ok(true),
                Err(_) => Ok(false),
            },
        }
    }

    /// Whether `branch_name` is a local branch (`refs/heads/<name>`); unlike
    /// [`Self::check_branch_exists`], a remote-tracking branch does not count.
    pub fn local_branch_exists(
        &self,
        repo_path: &Path,
        branch_name: &str,
    ) -> Result<bool, GitServiceError> {
        let repo = self.open_repo(repo_path)?;
        Ok(repo.find_branch(branch_name, BranchType::Local).is_ok())
    }

    /// Pick one unused local branch across every repository in a new workspace.
    pub fn available_workspace_branch(
        &self,
        paths: &[PathBuf],
        original: &str,
        suffix: &str,
    ) -> Result<String, GitServiceError> {
        let repos = paths
            .iter()
            .map(|path| self.open_repo(path))
            .collect::<Result<Vec<_>, _>>()?;
        let mut candidate = original.to_owned();
        let mut attempt = 0u64;
        let mut fallback = original.to_owned();
        loop {
            let mut occupied = false;
            for repo in &repos {
                let (blocked, parent) = branch_conflict(repo, &candidate)?;
                if blocked {
                    if parent {
                        fallback = "workspace".to_string();
                    }
                    occupied = true;
                    break;
                }
            }
            if !occupied {
                return Ok(candidate);
            }
            attempt += 1;
            candidate = format!("{fallback}-{suffix}-{attempt}");
        }
    }

    pub fn rename_local_branch(
        &self,
        worktree_path: &Path,
        old_branch_name: &str,
        new_branch_name: &str,
    ) -> Result<(), GitServiceError> {
        let repo = self.open_repo(worktree_path)?;

        let mut branch = repo
            .find_branch(old_branch_name, BranchType::Local)
            .map_err(|_| GitServiceError::BranchNotFound(old_branch_name.to_string()))?;

        branch.rename(new_branch_name, false)?;

        repo.set_head(&format!("refs/heads/{new_branch_name}"))?;

        Ok(())
    }

    /// Return true if a rebase is currently in progress in this worktree.
    pub fn is_rebase_in_progress(&self, worktree_path: &Path) -> Result<bool, GitServiceError> {
        let git = GitCli::new();
        git.is_rebase_in_progress(worktree_path).map_err(|e| {
            GitServiceError::InvalidRepository(format!("git rebase state check failed: {e}"))
        })
    }

    pub fn detect_conflict_op(
        &self,
        worktree_path: &Path,
    ) -> Result<Option<ConflictOp>, GitServiceError> {
        let git = GitCli::new();
        if git.is_rebase_in_progress(worktree_path).unwrap_or(false) {
            return Ok(Some(ConflictOp::Rebase));
        }
        if git.is_merge_in_progress(worktree_path).unwrap_or(false) {
            return Ok(Some(ConflictOp::Merge));
        }
        if git
            .is_cherry_pick_in_progress(worktree_path)
            .unwrap_or(false)
        {
            return Ok(Some(ConflictOp::CherryPick));
        }
        if git.is_revert_in_progress(worktree_path).unwrap_or(false) {
            return Ok(Some(ConflictOp::Revert));
        }
        Ok(None)
    }

    /// List conflicted (unmerged) files in the worktree.
    pub fn get_conflicted_files(
        &self,
        worktree_path: &Path,
    ) -> Result<Vec<String>, GitServiceError> {
        let git = GitCli::new();
        git.get_conflicted_files(worktree_path).map_err(|e| {
            GitServiceError::InvalidRepository(format!("git diff for conflicts failed: {e}"))
        })
    }

    /// Abort an in-progress rebase in this worktree (no-op if none).
    pub fn abort_rebase(&self, worktree_path: &Path) -> Result<(), GitServiceError> {
        let git = GitCli::new();
        git.abort_rebase(worktree_path).map_err(|e| {
            GitServiceError::InvalidRepository(format!("git rebase --abort failed: {e}"))
        })
    }

    /// Continue an in-progress rebase. Fails if there are unresolved conflicts.
    pub fn continue_rebase(&self, worktree_path: &Path) -> Result<(), GitServiceError> {
        let git = GitCli::new();
        git.continue_rebase(worktree_path).map_err(|e| {
            GitServiceError::InvalidRepository(format!("git rebase --continue failed: {e}"))
        })
    }

    pub fn abort_conflicts(&self, worktree_path: &Path) -> Result<(), GitServiceError> {
        let git = GitCli::new();
        if git.is_rebase_in_progress(worktree_path).unwrap_or(false) {
            // If there are no conflicted files, prefer `git rebase --quit` to clean up metadata
            let has_conflicts = !self
                .get_conflicted_files(worktree_path)
                .unwrap_or_default()
                .is_empty();
            if has_conflicts {
                return self.abort_rebase(worktree_path);
            } else {
                return git.quit_rebase(worktree_path).map_err(|e| {
                    GitServiceError::InvalidRepository(format!("git rebase --quit failed: {e}"))
                });
            }
        }
        if git.is_merge_in_progress(worktree_path).unwrap_or(false) {
            return git.abort_merge(worktree_path).map_err(|e| {
                GitServiceError::InvalidRepository(format!("git merge --abort failed: {e}"))
            });
        }
        if git
            .is_cherry_pick_in_progress(worktree_path)
            .unwrap_or(false)
        {
            return git.abort_cherry_pick(worktree_path).map_err(|e| {
                GitServiceError::InvalidRepository(format!("git cherry-pick --abort failed: {e}"))
            });
        }
        if git.is_revert_in_progress(worktree_path).unwrap_or(false) {
            return git.abort_revert(worktree_path).map_err(|e| {
                GitServiceError::InvalidRepository(format!("git revert --abort failed: {e}"))
            });
        }
        Ok(())
    }

    pub(crate) fn find_branch<'a>(
        repo: &'a Repository,
        branch_name: &str,
    ) -> Result<git2::Branch<'a>, GitServiceError> {
        // Try to find the branch as a local branch first
        match repo.find_branch(branch_name, BranchType::Local) {
            Ok(branch) => Ok(branch),
            Err(_) => {
                // If not found, try to find it as a remote branch
                match repo.find_branch(branch_name, BranchType::Remote) {
                    Ok(branch) => Ok(branch),
                    Err(_) => Err(GitServiceError::BranchNotFound(branch_name.to_string())),
                }
            }
        }
    }

    pub fn get_remote_from_branch_name(
        &self,
        repo_path: &Path,
        branch_name: &str,
    ) -> Result<GitRemote, GitServiceError> {
        let repo = Repository::open(repo_path)?;
        let branch_ref = Self::find_branch(&repo, branch_name)?.into_reference();
        let remote = self.get_remote_from_branch_ref(&repo, &branch_ref)?;
        let name = remote.name().map(|name| name.to_string()).ok_or_else(|| {
            GitServiceError::InvalidRepository(format!(
                "Remote for branch '{branch_name}' has no name"
            ))
        })?;
        // libgit2 reports the `insteadOf`-rewritten URL; prefer the configured
        // one so credential selection still sees the GitHub owner.
        let url = GitCli::new()
            .configured_remote_url(repo_path, &name)
            .or_else(|| remote.url().map(|url| url.to_string()))
            .ok_or_else(|| {
                GitServiceError::InvalidRepository(format!(
                    "Remote for branch '{branch_name}' has no URL"
                ))
            })?;
        Ok(GitRemote { name, url })
    }

    pub fn get_remote_url(
        &self,
        repo_path: &Path,
        remote_name: &str,
    ) -> Result<String, GitServiceError> {
        let cli = GitCli::new();
        cli.get_remote_url(repo_path, remote_name)
            .map_err(GitServiceError::from)
    }

    pub fn get_default_remote(&self, repo_path: &Path) -> Result<GitRemote, GitServiceError> {
        let repo = self.open_repo(repo_path)?;
        self.default_remote(&repo, repo_path)
    }

    pub fn list_remotes(&self, repo_path: &Path) -> Result<Vec<GitRemote>, GitServiceError> {
        let cli = GitCli::new();
        let remotes = cli.list_remotes(repo_path)?;

        Ok(remotes
            .into_iter()
            .map(|(name, url)| GitRemote { name, url })
            .collect())
    }

    pub fn check_remote_branch_exists(
        &self,
        repo_path: &Path,
        remote_url: &str,
        branch_name: &str,
        credentials: &GitHubCredentials,
    ) -> Result<bool, GitServiceError> {
        let git_cli = GitCli::new();
        git_cli
            .check_remote_branch_exists_with(repo_path, remote_url, branch_name, credentials)
            .map_err(GitServiceError::from)
    }

    /// Fetch a single branch from `remote_url`, creating (or updating) a
    /// *local* branch `refs/heads/<branch_name>` with that content.
    ///
    /// Unlike `fetch_branch_from_remote`, this does not require the branch to
    /// already have a local `Reference` — it is for a branch that exists on
    /// the remote but has never been fetched into this checkout at all.
    /// Landing it as a local branch (rather than a remote-tracking ref under
    /// `refs/remotes/<remote>/`) matters: callers re-check
    /// [`Self::check_branch_exists`] with the same bare `branch_name` they
    /// started with, and that check (like `git worktree add`) resolves a bare
    /// name against `refs/heads/`, not `refs/remotes/<remote>/<name>`.
    pub fn fetch_remote_branch(
        &self,
        repo_path: &Path,
        remote_url: &str,
        branch_name: &str,
        credentials: &GitHubCredentials,
    ) -> Result<(), GitServiceError> {
        let git_cli = GitCli::new();
        let refspec = format!("+refs/heads/{branch_name}:refs/heads/{branch_name}");
        if let Err(e) =
            git_cli.fetch_with_refspec_with(repo_path, remote_url, &refspec, credentials)
        {
            tracing::error!("Fetch branch '{}' from remote failed: {}", branch_name, e);
            return Err(e.into());
        }
        Ok(())
    }

    pub fn resolve_remote_for_branch(
        &self,
        repo_path: &Path,
        branch_name: &str,
    ) -> Result<GitRemote, GitServiceError> {
        self.get_remote_from_branch_name(repo_path, branch_name)
            .or_else(|_| self.get_default_remote(repo_path))
    }

    fn get_remote_from_branch_ref<'a>(
        &self,
        repo: &'a Repository,
        branch_ref: &Reference,
    ) -> Result<Remote<'a>, GitServiceError> {
        let branch_name = branch_ref
            .name()
            .map(|name| name.to_string())
            .ok_or_else(|| GitServiceError::InvalidRepository("Invalid branch ref".into()))?;
        let remote_name_buf = repo.branch_remote_name(&branch_name)?;

        let remote_name = str::from_utf8(&remote_name_buf)
            .map_err(|e| {
                GitServiceError::InvalidRepository(format!(
                    "Invalid remote name for branch {branch_name}: {e}"
                ))
            })?
            .to_string();
        repo.find_remote(&remote_name).map_err(|_| {
            GitServiceError::InvalidRepository(format!(
                "Remote '{remote_name}' for branch '{branch_name}' not found"
            ))
        })
    }

    pub fn push_to_remote(
        &self,
        worktree_path: &Path,
        branch_name: &str,
        force: bool,
        credentials: &GitHubCredentials,
    ) -> Result<(), GitServiceError> {
        let repo = Repository::open(worktree_path)?;
        // Uncommitted edits only matter for the branch they sit on: pushing
        // another committed branch (a side PR's head) leaves them untouched.
        if Self::is_checked_out(&repo, branch_name) {
            self.check_worktree_clean(&repo)?;
        }

        // Get the remote
        let remote = self.default_remote(&repo, worktree_path)?;

        let git_cli = GitCli::new();
        if let Err(e) =
            git_cli.push_with(worktree_path, &remote.url, branch_name, force, credentials)
        {
            tracing::error!("Push to remote failed: {}", e);
            return Err(e.into());
        }

        Self::record_pushed_branch(&repo, &remote, branch_name)
    }

    /// Push `branch_name` unless the remote branch already points at its local
    /// tip, read directly from the remote (a local `origin/<branch>` may be
    /// stale). Skipping matters when the branch was pushed by the agent: a
    /// server-side push problem must not block opening a PR that needs no
    /// push. When skipped, the tracking ref and upstream are recorded as a
    /// push would have, and the clean-worktree check (which only protects a
    /// push) does not apply.
    pub fn push_to_remote_if_needed(
        &self,
        worktree_path: &Path,
        branch_name: &str,
        credentials: &GitHubCredentials,
    ) -> Result<PushOutcome, GitServiceError> {
        let repo = Repository::open(worktree_path)?;
        let remote = self.default_remote(&repo, worktree_path)?;
        let local = Self::find_branch(&repo, branch_name)?
            .get()
            .target()
            .map(|oid| oid.to_string());
        let cli = GitCli::new();
        // The read must hit the push destination; with a `pushInsteadOf`
        // sending pushes elsewhere, the shortcut is not safe.
        let remote_tip =
            match cli.push_and_fetch_resolve_alike(worktree_path, &remote.url, credentials) {
                Ok(true) => {
                    cli.remote_branch_oid(worktree_path, &remote.url, branch_name, credentials)
                }
                Ok(false) => Ok(None),
                Err(error) => Err(error),
            };
        match (local, remote_tip) {
            (Some(local), Ok(Some(remote_tip))) if local == remote_tip => {
                tracing::info!(
                    branch = branch_name,
                    remote = %remote.name,
                    "Remote branch already at local HEAD; skipping push"
                );
                Self::record_pushed_branch(&repo, &remote, branch_name)?;
                Ok(PushOutcome::AlreadyUpToDate)
            }
            // An unreadable remote falls through to the push, which reports
            // the failure with the same credential attribution.
            _ => {
                self.push_to_remote(worktree_path, branch_name, false, credentials)?;
                Ok(PushOutcome::Pushed)
            }
        }
    }

    /// Whether `branch_name` is the branch checked out in this worktree. An
    /// unreadable or detached HEAD counts as checked out, so the clean check
    /// still applies when in doubt.
    fn is_checked_out(repo: &Repository, branch_name: &str) -> bool {
        match repo.head() {
            Ok(head) if head.is_branch() => head.shorthand() == Some(branch_name),
            _ => true,
        }
    }

    /// Record what a push of `branch_name` to `remote` leaves behind: the
    /// remote-tracking ref at the local tip, and the upstream.
    fn record_pushed_branch(
        repo: &Repository,
        remote: &GitRemote,
        branch_name: &str,
    ) -> Result<(), GitServiceError> {
        let mut branch = Self::find_branch(repo, branch_name)?;
        if !branch.get().is_remote() {
            if let Some(branch_target) = branch.get().target() {
                let remote_ref = format!("refs/remotes/{}/{branch_name}", remote.name);
                repo.reference(
                    &remote_ref,
                    branch_target,
                    true,
                    "update remote tracking branch",
                )?;
            }
            branch.set_upstream(Some(&format!("{}/{branch_name}", remote.name)))?;
        }

        Ok(())
    }

    /// Fetch from remote repository using native git authentication
    fn fetch_from_remote(
        &self,
        repo: &Repository,
        remote: &Remote,
        refspec: &str,
        credentials: &GitHubCredentials,
    ) -> Result<(), GitServiceError> {
        let git_cli = GitCli::new();
        // The configured URL, not libgit2's `insteadOf`-rewritten one (see
        // `GitCli::list_remotes`).
        let remote_url = remote
            .name()
            .and_then(|name| git_cli.configured_remote_url(repo.path(), name))
            .or_else(|| remote.url().map(str::to_string))
            .ok_or_else(|| GitServiceError::InvalidRepository("Remote has no URL".to_string()))?;

        if let Err(e) =
            git_cli.fetch_with_refspec_with(repo.path(), &remote_url, refspec, credentials)
        {
            tracing::error!("Fetch from GitHub failed: {}", e);
            return Err(e.into());
        }
        Ok(())
    }

    /// Fetch from remote repository using native git authentication
    fn fetch_branch_from_remote(
        &self,
        repo: &Repository,
        branch: &Reference,
        credentials: &GitHubCredentials,
    ) -> Result<(), GitServiceError> {
        let remote = self.get_remote_from_branch_ref(repo, branch)?;
        let default_remote = self.default_remote(repo, repo.path())?;
        let remote_name = remote.name().unwrap_or(&default_remote.name);
        let dest_ref = branch
            .name()
            .ok_or_else(|| GitServiceError::InvalidRepository("Invalid branch ref".into()))?;
        let remote_prefix = format!("refs/remotes/{remote_name}/");
        let src_ref = dest_ref.replacen(&remote_prefix, "refs/heads/", 1);
        let refspec = format!("+{src_ref}:{dest_ref}");
        self.fetch_from_remote(repo, &remote, &refspec, credentials)
    }

    /// Fetch from remote repository using native git authentication
    fn fetch_all_from_remote(
        &self,
        repo: &Repository,
        remote: &Remote,
        credentials: &GitHubCredentials,
    ) -> Result<(), GitServiceError> {
        let default_remote = self.default_remote(repo, repo.path())?;
        let remote_name = remote.name().unwrap_or(&default_remote.name);
        let refspec = format!("+refs/heads/*:refs/remotes/{remote_name}/*");
        self.fetch_from_remote(repo, remote, &refspec, credentials)
    }

    /// Clone a repository to the specified directory
    #[cfg(feature = "cloud")]
    pub fn clone_repository(
        clone_url: &str,
        target_path: &Path,
        token: Option<&str>,
    ) -> Result<Repository, GitServiceError> {
        use git2::{Cred, FetchOptions, RemoteCallbacks};

        if let Some(parent) = target_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Set up callbacks for authentication if token is provided
        let mut callbacks = RemoteCallbacks::new();
        if let Some(token) = token {
            callbacks.credentials(|_url, username_from_url, _allowed_types| {
                Cred::userpass_plaintext(username_from_url.unwrap_or("git"), token)
            });
        } else {
            // Fallback to SSH agent and key file authentication
            callbacks.credentials(|_url, username_from_url, _| {
                // Try SSH agent first
                if let Some(username) = username_from_url
                    && let Ok(cred) = Cred::ssh_key_from_agent(username)
                {
                    return Ok(cred);
                }

                // Fallback to key file (~/.ssh/id_rsa)
                let home = dirs::home_dir()
                    .ok_or_else(|| git2::Error::from_str("Could not find home directory"))?;
                let key_path = home.join(".ssh").join("id_rsa");
                Cred::ssh_key(username_from_url.unwrap_or("git"), None, &key_path, None)
            });
        }

        // Set up fetch options with our callbacks
        let mut fetch_opts = FetchOptions::new();
        fetch_opts.remote_callbacks(callbacks);

        // Create a repository builder with fetch options
        let mut builder = git2::build::RepoBuilder::new();
        builder.fetch_options(fetch_opts);

        let repo = builder.clone(clone_url, target_path)?;

        tracing::info!(
            "Successfully cloned repository from {} to {}",
            clone_url,
            target_path.display()
        );

        Ok(repo)
    }

    /// Collect file statistics from recent commits for ranking purposes
    pub fn collect_recent_file_stats(
        &self,
        repo_path: &Path,
        commit_limit: usize,
    ) -> Result<HashMap<String, FileStat>, GitServiceError> {
        let repo = self.open_repo(repo_path)?;
        let mut stats: HashMap<String, FileStat> = HashMap::new();

        // Set up revision walk from HEAD
        let mut revwalk = repo.revwalk()?;
        revwalk.push_head()?;
        revwalk.set_sorting(Sort::TIME)?;

        // Iterate through recent commits
        for (commit_index, oid_result) in revwalk.take(commit_limit).enumerate() {
            let oid = oid_result?;
            let commit = repo.find_commit(oid)?;

            // Get commit timestamp
            let commit_time = {
                let time = commit.time();
                DateTime::from_timestamp(time.seconds(), 0).unwrap_or_else(Utc::now)
            };

            // Get the commit tree
            let commit_tree = commit.tree()?;

            // For the first commit (no parent), diff against empty tree
            let parent_tree = if commit.parent_count() == 0 {
                None
            } else {
                Some(commit.parent(0)?.tree()?)
            };

            // Create diff between parent and current commit
            let diff = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&commit_tree), None)?;

            // Process each changed file in this commit
            diff.foreach(
                &mut |delta, _progress| {
                    // Get the file path - prefer new file path, fall back to old
                    if let Some(path) = delta.new_file().path().or_else(|| delta.old_file().path())
                    {
                        let path_str = path.to_string_lossy().to_string();

                        // Update or insert file stats
                        let stat = stats.entry(path_str).or_insert(FileStat {
                            last_index: commit_index,
                            commit_count: 0,
                            last_time: commit_time,
                        });

                        // Increment commit count
                        stat.commit_count += 1;

                        // Keep the most recent change (smallest index)
                        if commit_index < stat.last_index {
                            stat.last_index = commit_index;
                            stat.last_time = commit_time;
                        }
                    }

                    true // Continue iteration
                },
                None, // No binary callback
                None, // No hunk callback
                None, // No line callback
            )?;
        }

        Ok(stats)
    }
}

/// Compute addition/deletion counts between two text snapshots using libgit2.
pub fn compute_line_change_counts(old: &str, new: &str) -> (usize, usize) {
    fn ensure_newline(s: &str) -> std::borrow::Cow<'_, str> {
        if s.ends_with('\n') {
            std::borrow::Cow::Borrowed(s)
        } else {
            let mut owned = s.to_owned();
            owned.push('\n');
            std::borrow::Cow::Owned(owned)
        }
    }

    let old = ensure_newline(old);
    let new = ensure_newline(new);

    let mut opts = DiffOptions::new();
    opts.context_lines(0);

    match git2::Patch::from_buffers(old.as_bytes(), None, new.as_bytes(), None, Some(&mut opts))
        .and_then(|patch| patch.line_stats())
    {
        Ok((_, adds, dels)) => (adds, dels),
        Err(e) => {
            tracing::error!("git2 diff failed: {}", e);
            (0, 0)
        }
    }
}
