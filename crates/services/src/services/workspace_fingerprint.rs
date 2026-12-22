//! Assemble workspace probes from coordinator-owned repository metadata.
use std::path::PathBuf;

use db::models::{workspace::Workspace, workspace_repo::WorkspaceRepo};
pub use git::workspace_fingerprint::{Fingerprint, RepoProbe, compute};
use sqlx::SqlitePool;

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
