use std::path::PathBuf;

use api_types::{PullRequestStatus, UpsertPullRequestRequest};
use axum::{
    Extension, Json, Router,
    extract::{Query, State},
    response::Json as ResponseJson,
    routing::{get, post},
};
use db::models::{
    coding_agent_turn::CodingAgentTurn,
    execution_process::{ExecutionProcess, ExecutionProcessRunReason},
    merge::{Merge, MergeStatus},
    pull_request::PullRequest,
    repo::{Repo, RepoError},
    session::{CreateSession, Session},
    workspace::{CreateWorkspace, Workspace, WorkspaceError},
    workspace_repo::{CreateWorkspaceRepo, WorkspaceRepo},
};
use deployment::Deployment;
use executors::actions::{
    ExecutorAction, ExecutorActionType, coding_agent_follow_up::CodingAgentFollowUpRequest,
    coding_agent_initial::CodingAgentInitialRequest,
};
use git::{GitCliError, GitRemote, GitServiceError};
use git_host::{
    CreatePrRequest, GitHostError, GitHostProvider, GitHostService, MergeGate, MergeMethod,
    MergeOutcome, PrChecks, PrReference, PrState, ProviderKind, UnifiedPrComment, UpdatePrFields,
    github::GhCli, merge_gate, parse_pr_reference, same_repo,
};
use serde::{Deserialize, Serialize};
use services::services::{
    admin_merge::AdminMergePolicy, config::DEFAULT_PR_DESCRIPTION_PROMPT,
    container::ContainerService, github_credentials, remote_sync,
};
use ts_rs::TS;
use utils::response::ApiResponse;
use uuid::Uuid;
use workspace_manager::{RepoWorkspaceInput, WorkspaceManager};

use crate::{DeploymentImpl, error::ApiError};

#[derive(Debug, Deserialize, Serialize, TS)]
pub struct CreatePrApiRequest {
    pub title: String,
    pub body: Option<String>,
    pub target_branch: Option<String>,
    pub draft: Option<bool>,
    pub repo_id: Uuid,
    #[serde(default)]
    pub auto_generate_description: bool,
    /// Local branch to open a side PR from; absent means the workspace branch.
    /// A side PR is not recorded as the workspace's PR (default PR targeting
    /// and archival stay on the workspace branch), so the workspace branch
    /// itself is refused here.
    #[serde(default)]
    #[ts(optional)]
    pub head: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(tag = "type", rename_all = "snake_case")]
pub enum PrError {
    CliNotInstalled { provider: ProviderKind },
    CliNotLoggedIn { provider: ProviderKind },
    GitCliNotLoggedIn,
    GitCliNotInstalled,
    TargetBranchNotFound { branch: String },
    InvalidHeadBranch { branch: String, reason: String },
    UnsupportedProvider,
}

impl PrError {
    /// Human-readable reason. MCP callers only see `message`, never the typed
    /// `error_data`, so every PR route error must carry one.
    pub fn message(&self) -> String {
        match self {
            PrError::CliNotInstalled { provider } => {
                format!("{provider} CLI is not installed on the Vibe Kanban host")
            }
            PrError::CliNotLoggedIn { provider } => {
                format!("{provider} CLI is not authenticated on the Vibe Kanban host")
            }
            PrError::GitCliNotLoggedIn => {
                "git push failed: the Vibe Kanban host is not authenticated to the remote"
                    .to_string()
            }
            PrError::GitCliNotInstalled => "git is not installed on the Vibe Kanban host".into(),
            PrError::TargetBranchNotFound { branch } => {
                format!("Target branch '{branch}' does not exist on the remote")
            }
            PrError::InvalidHeadBranch { branch, reason } => {
                format!("Head branch '{branch}' cannot be used: {reason}")
            }
            PrError::UnsupportedProvider => {
                "The repository's hosting provider is not supported for pull requests".into()
            }
        }
    }
}

/// Check a caller-chosen head branch before anything is pushed. `remotes` are
/// the checkout's remote names: `origin/x` names a remote-tracking ref, which
/// cannot be pushed as a branch.
fn validate_head(
    head: &str,
    base: &str,
    remotes: &[String],
    name_is_valid: impl Fn(&str) -> bool,
) -> Result<(), String> {
    if head.is_empty() || !name_is_valid(head) {
        return Err("not a valid branch name".into());
    }
    if let Some(remote) = remotes
        .iter()
        .find(|remote| head.starts_with(&format!("{remote}/")))
    {
        return Err(format!(
            "it names a branch on remote '{remote}'; pass the local branch name"
        ));
    }
    if head == base {
        return Err("it is the base branch".into());
    }
    Ok(())
}

fn pr_error<T>(error: PrError) -> ApiResponse<T, PrError> {
    let message = error.message();
    ApiResponse::error_with_data_and_message(error, &message)
}

/// A git authentication failure, keeping the typed `GitCliNotLoggedIn` for the
/// UI but with a message naming the owner and credential source (the git
/// layer attributes it), instead of the generic "host not authenticated".
fn git_credential_error<T>(what: &str, detail: &str) -> ApiResponse<T, PrError> {
    ApiResponse::error_with_data_and_message(
        PrError::GitCliNotLoggedIn,
        &format!("{what}: {detail}"),
    )
}

#[derive(Debug, Serialize, TS)]
pub struct AttachPrResponse {
    pub pr_attached: bool,
    pub pr_url: Option<String>,
    pub pr_number: Option<i64>,
    pub pr_status: Option<MergeStatus>,
}

#[derive(Debug, Deserialize, Serialize, TS)]
pub struct AttachExistingPrRequest {
    pub repo_id: Uuid,
}

#[derive(Debug, Serialize, TS)]
pub struct PrCommentsResponse {
    pub comments: Vec<UnifiedPrComment>,
}

#[derive(Debug, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(tag = "type", rename_all = "snake_case")]
pub enum GetPrCommentsError {
    NoPrAttached,
    CliNotInstalled { provider: ProviderKind },
    CliNotLoggedIn { provider: ProviderKind },
}

#[derive(Debug, Deserialize, TS)]
pub struct GetPrCommentsQuery {
    pub repo_id: Uuid,
}

async fn trigger_pr_description_follow_up(
    deployment: &DeploymentImpl,
    workspace: &Workspace,
    pr_number: i64,
    pr_url: &str,
) -> Result<(), ApiError> {
    // Get the custom prompt from config, or use default
    let config = deployment.config().read().await;
    let prompt_template = config
        .pr_auto_description_prompt
        .as_deref()
        .unwrap_or(DEFAULT_PR_DESCRIPTION_PROMPT);

    // Replace placeholders in prompt
    let prompt = prompt_template
        .replace("{pr_number}", &pr_number.to_string())
        .replace("{pr_url}", pr_url);

    drop(config); // Release the lock before async operations

    // Get or create a session for this follow-up
    let session =
        match Session::find_latest_by_workspace_id(&deployment.db().pool, workspace.id).await? {
            Some(s) => s,
            None => {
                Session::create(
                    &deployment.db().pool,
                    &CreateSession {
                        executor: None,
                        name: None,
                    },
                    Uuid::new_v4(),
                    workspace.id,
                )
                .await?
            }
        };

    // Get executor profile from the latest coding agent process in this session
    let Some(executor_profile_id) =
        ExecutionProcess::latest_executor_profile_for_session(&deployment.db().pool, session.id)
            .await?
    else {
        tracing::warn!(
            "No executor profile found for session {}, skipping PR description follow-up",
            session.id
        );
        return Ok(());
    };

    // Get latest agent turn if one exists (for coding agent continuity)
    let latest_session_info =
        CodingAgentTurn::find_latest_session_info(&deployment.db().pool, session.id).await?;

    let working_dir = session
        .agent_working_dir
        .as_ref()
        .filter(|dir| !dir.is_empty())
        .cloned();

    // Build the action type (follow-up if session exists, otherwise initial)
    let action_type = if let Some(info) = latest_session_info {
        ExecutorActionType::CodingAgentFollowUpRequest(CodingAgentFollowUpRequest {
            prompt,
            session_id: info.session_id,
            reset_to_message_id: None,
            executor_config: executors::profile::ExecutorConfig::from(executor_profile_id.clone()),
            working_dir: working_dir.clone(),
        })
    } else {
        ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
            prompt,
            executor_config: executors::profile::ExecutorConfig::from(executor_profile_id.clone()),
            working_dir,
        })
    };

    let action = ExecutorAction::new(action_type, None);

    deployment
        .container()
        .start_execution(
            workspace,
            &session,
            &action,
            &ExecutionProcessRunReason::CodingAgent,
        )
        .await?;

    Ok(())
}

pub async fn create_pr(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<CreatePrApiRequest>,
) -> Result<ResponseJson<ApiResponse<String, PrError>>, ApiError> {
    let pool = &deployment.db().pool;

    let workspace_repo =
        WorkspaceRepo::find_by_workspace_and_repo_id(pool, workspace.id, request.repo_id)
            .await?
            .ok_or(RepoError::NotFound)?;

    let repo = Repo::find_by_id(pool, workspace_repo.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    let repo_path = repo.path.clone();
    let target_branch = if let Some(branch) = request.target_branch {
        branch
    } else {
        workspace_repo.target_branch.clone()
    };

    let container_ref = deployment
        .container()
        .ensure_container_exists(&workspace)
        .await?;
    let workspace_path = PathBuf::from(&container_ref);
    let worktree_path = workspace_path.join(&repo.name);

    let git = deployment.git();
    // An explicit head opens a side PR. Naming the workspace branch is refused
    // so that "head was passed" always means "not tracked" to the caller.
    let side_head = request.head.as_deref().map(str::trim).map(str::to_owned);
    if side_head.as_deref() == Some(workspace.branch.as_str()) {
        return Ok(ResponseJson(pr_error(PrError::InvalidHeadBranch {
            branch: workspace.branch.clone(),
            reason: "it is the workspace branch; omit head to open the workspace's PR".into(),
        })));
    }
    let head_branch = side_head
        .clone()
        .unwrap_or_else(|| workspace.branch.clone());
    if let Some(head) = &side_head {
        let remotes: Vec<String> = git
            .list_remotes(&repo_path)
            .map(|remotes| remotes.into_iter().map(|remote| remote.name).collect())
            .unwrap_or_default();
        // The base as it will be named on the remote (`upstream/main` → `main`).
        let base = remotes
            .iter()
            .find_map(|remote| target_branch.strip_prefix(&format!("{remote}/")))
            .unwrap_or(&target_branch);
        let checked = validate_head(head, base, &remotes, |name| git.is_branch_name_valid(name))
            .and_then(|()| match git.local_branch_exists(&worktree_path, head) {
                Ok(true) => Ok(()),
                Ok(false) => {
                    Err("no local branch has this name; create and commit to it first".into())
                }
                Err(error) => Err(format!("could not read local branches: {error}")),
            });
        if let Err(reason) = checked {
            return Ok(ResponseJson(pr_error(PrError::InvalidHeadBranch {
                branch: head.clone(),
                reason,
            })));
        }
    }
    let push_remote = git.resolve_remote_for_branch(&repo_path, &head_branch)?;

    // Try to get the remote from the branch name (works for remote-tracking branches like "upstream/main").
    // Fall back to push_remote if the branch doesn't exist locally or isn't a remote-tracking branch.
    let (target_remote, base_branch) =
        match git.get_remote_from_branch_name(&repo_path, &target_branch) {
            Ok(remote) => {
                let branch = target_branch
                    .strip_prefix(&format!("{}/", remote.name))
                    .unwrap_or(&target_branch);
                (remote, branch.to_string())
            }
            Err(_) => (push_remote.clone(), target_branch.clone()),
        };

    // Every remote's owner, so the push remote, the base remote and any fork
    // each authenticate with their own org token.
    let credentials = github_credentials::resolve_for_repo(pool, git, &repo_path).await;

    match git.check_remote_branch_exists(&repo_path, &target_remote.url, &base_branch, &credentials)
    {
        Ok(false) => {
            return Ok(ResponseJson(pr_error(PrError::TargetBranchNotFound {
                branch: target_branch.clone(),
            })));
        }
        Err(GitServiceError::GitCLI(
            GitCliError::AuthFailed(detail) | GitCliError::CredentialUnavailable(detail),
        )) => {
            return Ok(ResponseJson(git_credential_error(
                "reading the target branch failed",
                &detail,
            )));
        }
        Err(GitServiceError::GitCLI(GitCliError::NotAvailable)) => {
            return Ok(ResponseJson(pr_error(PrError::GitCliNotInstalled)));
        }
        Err(e) => return Err(ApiError::GitService(e)),
        Ok(true) => {}
    }

    // Skips the push when the agent already pushed this commit, so a server
    // push problem cannot block opening the PR.
    if let Err(e) = git.push_to_remote_if_needed(&worktree_path, &head_branch, &credentials) {
        tracing::error!("Failed to push branch to remote: {}", e);
        match e {
            GitServiceError::GitCLI(
                GitCliError::AuthFailed(detail) | GitCliError::CredentialUnavailable(detail),
            ) => {
                return Ok(ResponseJson(git_credential_error(
                    "git push failed",
                    &detail,
                )));
            }
            GitServiceError::GitCLI(GitCliError::NotAvailable) => {
                return Ok(ResponseJson(pr_error(PrError::GitCliNotInstalled)));
            }
            _ => return Err(ApiError::GitService(e)),
        }
    }

    let git_host =
        match GitHostService::from_url_with_credentials(&target_remote.url, credentials.clone()) {
            Ok(host) => host,
            Err(GitHostError::UnsupportedProvider) => {
                return Ok(ResponseJson(pr_error(PrError::UnsupportedProvider)));
            }
            Err(GitHostError::CliNotInstalled { provider }) => {
                return Ok(ResponseJson(pr_error(PrError::CliNotInstalled {
                    provider,
                })));
            }
            Err(e) => return Err(ApiError::GitHost(e)),
        };

    let provider = git_host.provider_kind();

    // Create the PR
    let pr_request = CreatePrRequest {
        title: request.title.clone(),
        body: request.body.clone(),
        head_branch: head_branch.clone(),
        base_branch: base_branch.clone(),
        draft: request.draft,
        head_repo_url: Some(push_remote.url.clone()),
    };

    // Taken before the PR exists: a later local update is never acknowledged.
    let version = chrono::Utc::now();
    match git_host
        .create_pr(&repo_path, &target_remote.url, &pr_request)
        .await
    {
        Ok(pr_info) if side_head.is_some() => {
            // A side PR is deliberately not the workspace's PR: recording it
            // would make it the default for get_pr/merge_pr and let its merge
            // archive the workspace. Callers pass `pr` explicitly instead.
            tracing::info!(
                workspace_id = %workspace.id,
                head = %head_branch,
                url = %pr_info.url,
                "Opened a side PR (not recorded as the workspace PR)"
            );
            Ok(ResponseJson(ApiResponse::success(pr_info.url)))
        }
        Ok(pr_info) => {
            // Track the PR locally
            if let Err(e) = PullRequest::create_for_workspace(
                pool,
                workspace.id,
                workspace_repo.repo_id,
                &base_branch,
                pr_info.number,
                &pr_info.url,
            )
            .await
            {
                tracing::error!("Failed to create local PR record: {}", e);
            }

            if let Ok(client) = deployment.remote_client() {
                let request = UpsertPullRequestRequest {
                    url: pr_info.url.clone(),
                    number: pr_info.number as i32,
                    status: PullRequestStatus::Open,
                    merged_at: None,
                    merge_commit_sha: None,
                    target_branch_name: base_branch.clone(),
                    local_workspace_id: workspace.id,
                };
                let pool = pool.clone();
                tokio::spawn(async move {
                    remote_sync::sync_pr_to_remote(&pool, &client, request, version).await;
                });
            }

            // Auto-open PR in browser
            if let Err(e) = utils::browser::open_browser(&pr_info.url).await {
                tracing::warn!("Failed to open PR in browser: {}", e);
            }

            deployment
                .track_if_analytics_allowed(
                    "pr_created",
                    serde_json::json!({
                        "workspace_id": workspace.id.to_string(),
                        "provider": format!("{:?}", provider),
                    }),
                )
                .await;

            // Trigger auto-description follow-up if enabled
            if request.auto_generate_description
                && let Err(e) = trigger_pr_description_follow_up(
                    &deployment,
                    &workspace,
                    pr_info.number,
                    &pr_info.url,
                )
                .await
            {
                tracing::warn!(
                    "Failed to trigger PR description follow-up for attempt {}: {}",
                    workspace.id,
                    e
                );
            }

            Ok(ResponseJson(ApiResponse::success(pr_info.url)))
        }
        Err(e) => {
            tracing::error!(
                "Failed to create PR for attempt {} using {:?}: {}",
                workspace.id,
                provider,
                e
            );
            match &e {
                GitHostError::CliNotInstalled { provider } => {
                    Ok(ResponseJson(pr_error(PrError::CliNotInstalled {
                        provider: *provider,
                    })))
                }
                // The message names the owner and credential source.
                GitHostError::AuthFailed(detail) => {
                    Ok(ResponseJson(ApiResponse::error_with_data_and_message(
                        PrError::CliNotLoggedIn { provider },
                        &format!("Failed to create the pull request: {detail}"),
                    )))
                }
                // Provider refusals ("a pull request for branch … already
                // exists", validation errors) are the caller's to act on; an
                // opaque internal error would send an agent to `gh` instead.
                // The CLI's stderr never carries credentials.
                GitHostError::PullRequest(_)
                | GitHostError::InsufficientPermissions(_)
                | GitHostError::RepoNotFoundOrNoAccess(_)
                | GitHostError::UnexpectedOutput(_) => Ok(ResponseJson(ApiResponse::error(
                    &format!("Failed to create the pull request: {e}"),
                ))),
                _ => Err(ApiError::GitHost(e)),
            }
        }
    }
}

pub async fn attach_existing_pr(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<AttachExistingPrRequest>,
) -> Result<ResponseJson<ApiResponse<AttachPrResponse, PrError>>, ApiError> {
    let pool = &deployment.db().pool;

    let workspace_repo =
        WorkspaceRepo::find_by_workspace_and_repo_id(pool, workspace.id, request.repo_id)
            .await?
            .ok_or(RepoError::NotFound)?;

    let repo = Repo::find_by_id(pool, workspace_repo.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    // Check if PR already attached for this repo
    let merges = Merge::find_by_workspace_and_repo_id(pool, workspace.id, request.repo_id).await?;
    if let Some(Merge::Pr(pr_merge)) = merges.into_iter().next() {
        return Ok(ResponseJson(ApiResponse::success(AttachPrResponse {
            pr_attached: true,
            pr_url: Some(pr_merge.pr_info.url.clone()),
            pr_number: Some(pr_merge.pr_info.number),
            pr_status: Some(pr_merge.pr_info.status.clone()),
        })));
    }

    let git = deployment.git();
    let remote = git.resolve_remote_for_branch(&repo.path, &workspace_repo.target_branch)?;
    let credentials = github_credentials::resolve_for_repo(pool, git, &repo.path).await;

    let git_host = match GitHostService::from_url_with_credentials(&remote.url, credentials) {
        Ok(host) => host,
        Err(GitHostError::UnsupportedProvider) => {
            return Ok(ResponseJson(pr_error(PrError::UnsupportedProvider)));
        }
        Err(GitHostError::CliNotInstalled { provider }) => {
            return Ok(ResponseJson(pr_error(PrError::CliNotInstalled {
                provider,
            })));
        }
        Err(e) => return Err(ApiError::GitHost(e)),
    };

    let provider = git_host.provider_kind();

    // Taken before the provider is read: a later local update is never acknowledged.
    let version = chrono::Utc::now();
    // List all PRs for branch (open, closed, and merged)
    let prs = match git_host
        .list_prs_for_branch(&repo.path, &remote.url, &workspace.branch)
        .await
    {
        Ok(prs) => prs,
        Err(GitHostError::CliNotInstalled { provider }) => {
            return Ok(ResponseJson(pr_error(PrError::CliNotInstalled {
                provider,
            })));
        }
        Err(GitHostError::AuthFailed(detail)) => {
            return Ok(ResponseJson(ApiResponse::error_with_data_and_message(
                PrError::CliNotLoggedIn { provider },
                &detail,
            )));
        }
        Err(e) => return Err(ApiError::GitHost(e)),
    };

    // Take the first PR (prefer open, but also accept merged/closed)
    if let Some(pr_info) = prs.into_iter().next() {
        // Save PR info locally
        PullRequest::create_for_workspace(
            pool,
            workspace.id,
            workspace_repo.repo_id,
            &workspace_repo.target_branch,
            pr_info.number,
            &pr_info.url,
        )
        .await?;

        // Update status if not open
        if !matches!(pr_info.status, MergeStatus::Open) {
            let merged_at = if matches!(&pr_info.status, MergeStatus::Merged) {
                pr_info.merged_at
            } else {
                None
            };
            PullRequest::update_status(
                pool,
                &pr_info.url,
                &pr_info.status,
                merged_at,
                pr_info.merge_commit_sha.clone(),
            )
            .await?;
        }

        if let Ok(client) = deployment.remote_client() {
            let pr_status = match pr_info.status {
                MergeStatus::Open => PullRequestStatus::Open,
                MergeStatus::Merged => PullRequestStatus::Merged,
                MergeStatus::Closed => PullRequestStatus::Closed,
                MergeStatus::Unknown => PullRequestStatus::Open,
            };
            let request = UpsertPullRequestRequest {
                url: pr_info.url.clone(),
                number: pr_info.number as i32,
                status: pr_status,
                merged_at: matches!(pr_info.status, MergeStatus::Merged)
                    .then_some(pr_info.merged_at)
                    .flatten(),
                merge_commit_sha: pr_info.merge_commit_sha.clone(),
                target_branch_name: workspace_repo.target_branch.clone(),
                local_workspace_id: workspace.id,
            };
            let pool = pool.clone();
            tokio::spawn(async move {
                remote_sync::sync_pr_to_remote(&pool, &client, request, version).await;
            });
        }

        // If PR is merged, archive workspace
        if matches!(pr_info.status, MergeStatus::Merged) {
            let open_pr_count = PullRequest::count_open_for_workspace(pool, workspace.id).await?;

            if open_pr_count == 0 {
                Workspace::record_archive_intent(
                    pool,
                    workspace.id,
                    &format!("pr:{}", pr_info.url),
                    "pr_merged",
                    pr_info.merged_at.unwrap_or_else(chrono::Utc::now),
                )
                .await?;
                if let Err(e) = deployment
                    .container()
                    .archive_workspace_automatically(workspace.id)
                    .await
                {
                    tracing::error!("Failed to archive workspace {}: {}", workspace.id, e);
                }
            } else {
                tracing::info!(
                    "PR #{} was merged, leaving workspace {} active with {} open PR(s)",
                    pr_info.number,
                    workspace.id,
                    open_pr_count
                );
            }
        }

        Ok(ResponseJson(ApiResponse::success(AttachPrResponse {
            pr_attached: true,
            pr_url: Some(pr_info.url),
            pr_number: Some(pr_info.number),
            pr_status: Some(pr_info.status),
        })))
    } else {
        Ok(ResponseJson(ApiResponse::success(AttachPrResponse {
            pr_attached: false,
            pr_url: None,
            pr_number: None,
            pr_status: None,
        })))
    }
}

pub async fn get_pr_comments(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<GetPrCommentsQuery>,
) -> Result<ResponseJson<ApiResponse<PrCommentsResponse, GetPrCommentsError>>, ApiError> {
    let pool = &deployment.db().pool;

    // Look up the specific repo using the multi-repo pattern
    let workspace_repo =
        WorkspaceRepo::find_by_workspace_and_repo_id(pool, workspace.id, query.repo_id)
            .await?
            .ok_or(RepoError::NotFound)?;

    let repo = Repo::find_by_id(pool, workspace_repo.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    // Find the merge/PR for this specific repo
    let merges = Merge::find_by_workspace_and_repo_id(pool, workspace.id, query.repo_id).await?;

    // Ensure there's an attached PR for this repo
    let pr_info = match merges.into_iter().next() {
        Some(Merge::Pr(pr_merge)) => pr_merge.pr_info,
        _ => {
            return Ok(ResponseJson(ApiResponse::error_with_data(
                GetPrCommentsError::NoPrAttached,
            )));
        }
    };

    let git = deployment.git();
    let remote = git.resolve_remote_for_branch(&repo.path, &workspace_repo.target_branch)?;
    let credentials = github_credentials::resolve_for_repo(pool, git, &repo.path).await;

    let git_host = match GitHostService::from_url_with_credentials(&remote.url, credentials) {
        Ok(host) => host,
        Err(GitHostError::CliNotInstalled { provider }) => {
            return Ok(ResponseJson(ApiResponse::error_with_data(
                GetPrCommentsError::CliNotInstalled { provider },
            )));
        }
        Err(e) => return Err(ApiError::GitHost(e)),
    };

    let provider = git_host.provider_kind();

    match git_host
        .get_pr_comments(&repo.path, &remote.url, pr_info.number)
        .await
    {
        Ok(comments) => Ok(ResponseJson(ApiResponse::success(PrCommentsResponse {
            comments,
        }))),
        Err(e) => {
            tracing::error!(
                "Failed to fetch PR comments for attempt {}, PR #{}: {}",
                workspace.id,
                pr_info.number,
                e
            );
            match &e {
                GitHostError::CliNotInstalled { provider } => Ok(ResponseJson(
                    ApiResponse::error_with_data(GetPrCommentsError::CliNotInstalled {
                        provider: *provider,
                    }),
                )),
                GitHostError::AuthFailed(detail) => {
                    Ok(ResponseJson(ApiResponse::error_with_data_and_message(
                        GetPrCommentsError::CliNotLoggedIn { provider },
                        detail,
                    )))
                }
                _ => Err(ApiError::GitHost(e)),
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize, TS)]
pub struct CreateWorkspaceFromPrBody {
    pub repo_id: Uuid,
    pub pr_number: i64,
    pub pr_title: String,
    pub pr_url: String,
    pub head_branch: String,
    pub base_branch: String,
    pub run_setup: bool,
    pub remote_name: Option<String>,
}

#[derive(Debug, Serialize, TS)]
pub struct CreateWorkspaceFromPrResponse {
    pub workspace: Workspace,
}

#[derive(Debug, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(tag = "type", rename_all = "snake_case")]
pub enum CreateFromPrError {
    PrNotFound,
    BranchFetchFailed { message: String },
    CliNotInstalled { provider: ProviderKind },
    AuthFailed { message: String },
    UnsupportedProvider,
}

/// Best-effort cleanup of partially-created workspace resources.
/// Used when workspace creation from PR fails after DB records and filesystem
/// resources have already been created.
///
/// DB records are deleted synchronously (fast). Filesystem cleanup is spawned
/// as a background task to avoid blocking the error response.
async fn cleanup_failed_pr_workspace(pool: &sqlx::SqlitePool, workspace: &Workspace) {
    let workspace_id = workspace.id;

    // Gather data needed for background filesystem cleanup before deleting DB records
    let workspace_dir = workspace.container_ref.clone().map(PathBuf::from);
    let repositories = match WorkspaceRepo::find_repos_for_workspace(pool, workspace_id).await {
        Ok(repos) => repos,
        Err(e) => {
            tracing::warn!(
                "Failed to find repos for workspace {} during cleanup: {}",
                workspace_id,
                e
            );
            vec![]
        }
    };

    // Delete the workspace — FK CASCADE handles workspace_repos, sessions, merges, etc.
    if let Err(e) = Workspace::delete(pool, workspace_id).await {
        tracing::warn!(
            "Failed to delete workspace {} during cleanup: {}",
            workspace_id,
            e
        );
    }

    // Spawn background cleanup for filesystem resources (worktrees, workspace dir)
    if let Some(workspace_dir) = workspace_dir {
        // Resolved against the registered checkout, which is the only case this
        // path can reach: there is no container service in scope to read a
        // placement from. That is correct rather than a fallback — a clustered
        // workspace's worktrees are rolled back by `create_cluster_workspace`'s
        // own failure path, which knows the store they were created in.
        let cleanup_inputs: Vec<RepoWorkspaceInput> = repositories
            .into_iter()
            .map(|repo| RepoWorkspaceInput::new(repo, String::new()))
            .collect();
        tokio::spawn(async move {
            if let Err(e) =
                WorkspaceManager::cleanup_workspace(&workspace_dir, &cleanup_inputs).await
            {
                tracing::error!(
                    "Background cleanup failed for workspace {} at {}: {}",
                    workspace_id,
                    workspace_dir.display(),
                    e
                );
            }
        });
    }
}

#[axum::debug_handler]
pub async fn create_workspace_from_pr(
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<CreateWorkspaceFromPrBody>,
) -> Result<ResponseJson<ApiResponse<CreateWorkspaceFromPrResponse, CreateFromPrError>>, ApiError> {
    let pool = &deployment.db().pool;

    let repo = Repo::find_by_id(pool, payload.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;

    let remote = match payload.remote_name {
        Some(ref name) => GitRemote {
            url: deployment.git().get_remote_url(&repo.path, name)?,
            name: name.clone(),
        },
        None => deployment.git().get_default_remote(&repo.path)?,
    };

    // Use target branch initially - we'll switch to PR branch via gh pr checkout
    let target_branch_ref = format!("{}/{}", remote.name, payload.base_branch);

    // Create workspace with target branch initially
    let workspace_id = Uuid::new_v4();
    let mut workspace = Workspace::create(
        pool,
        &CreateWorkspace {
            branch: target_branch_ref.clone(),
            name: Some(payload.pr_title.clone()),
        },
        workspace_id,
    )
    .await?;

    WorkspaceRepo::create_many(
        pool,
        workspace.id,
        &[CreateWorkspaceRepo {
            repo_id: payload.repo_id,
            target_branch: target_branch_ref.clone(),
        }],
    )
    .await?;

    let container_ref = deployment
        .container()
        .ensure_container_exists(&workspace)
        .await?;

    // Update workspace with container_ref so start_execution can find it
    workspace.container_ref = Some(container_ref.clone());

    // Use gh pr checkout to fetch and switch to the PR branch
    // This handles SSH/HTTPS auth correctly regardless of fork URL format
    let worktree_path = PathBuf::from(&container_ref).join(&repo.name);
    let gh = GhCli::with_credentials(
        github_credentials::resolve_for_repo(pool, deployment.git(), &repo.path).await,
    );
    match gh.get_repo_info(&remote.url, &worktree_path) {
        Ok(repo_info) => {
            if let Err(e) = gh.pr_checkout(
                &worktree_path,
                &repo_info.owner,
                &repo_info.repo_name,
                payload.pr_number,
            ) {
                tracing::error!("Failed to checkout PR branch: {e}");
                cleanup_failed_pr_workspace(pool, &workspace).await;
                return Ok(ResponseJson(ApiResponse::error_with_data(
                    CreateFromPrError::BranchFetchFailed {
                        message: e.to_string(),
                    },
                )));
            }
            // Update workspace branch to the actual PR branch
            Workspace::update_branch_name(pool, workspace.id, &payload.head_branch).await?;
            workspace.branch = payload.head_branch.clone();
        }
        Err(e) => {
            tracing::error!(
                "Failed to get repo info for PR checkout (gh CLI may not be installed): {e}"
            );
            cleanup_failed_pr_workspace(pool, &workspace).await;
            return Ok(ResponseJson(ApiResponse::error_with_data(
                CreateFromPrError::BranchFetchFailed {
                    message: format!("Failed to get repository info: {e}"),
                },
            )));
        }
    }

    PullRequest::create_for_workspace(
        pool,
        workspace.id,
        payload.repo_id,
        &format!("{}/{}", remote.name, payload.base_branch),
        payload.pr_number,
        &payload.pr_url,
    )
    .await?;

    if payload.run_setup {
        let repos = WorkspaceRepo::find_repos_for_workspace(pool, workspace.id).await?;
        if let Some(setup_action) = deployment.container().setup_actions_for_repos(&repos) {
            let session = Session::create(
                pool,
                &CreateSession {
                    executor: None,
                    name: None,
                },
                Uuid::new_v4(),
                workspace.id,
            )
            .await?;

            if let Err(e) = deployment
                .container()
                .start_execution(
                    &workspace,
                    &session,
                    &setup_action,
                    &ExecutionProcessRunReason::SetupScript,
                )
                .await
            {
                tracing::error!("Failed to run setup script: {}", e);
            }
        }
    }

    deployment
        .track_if_analytics_allowed(
            "workspace_created_from_pr",
            serde_json::json!({
                "workspace_id": workspace.id.to_string(),
                "pr_number": payload.pr_number,
                "run_setup": payload.run_setup,
            }),
        )
        .await;

    tracing::info!(
        "Created workspace {} from PR #{}",
        workspace.id,
        payload.pr_number,
    );

    let workspace = Workspace::find_by_id(pool, workspace.id)
        .await?
        .ok_or(WorkspaceError::WorkspaceNotFound)?;

    Ok(ResponseJson(ApiResponse::success(
        CreateWorkspaceFromPrResponse { workspace },
    )))
}

// ---------------------------------------------------------------------------
// PR management routes behind the VK MCP `get_pr` / `list_pr_checks` /
// `merge_pr` / `update_pr` tools. Every error carries a message (MCP callers
// never see `error_data` alone).
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PrToolError {
    NoPrForWorkspace {
        branch: String,
    },
    PrNotInWorkspaceRepo {
        pr_repo: String,
        workspace_repo: String,
    },
    InvalidPrReference {
        detail: String,
    },
    UnsupportedProvider,
    CliNotInstalled {
        provider: ProviderKind,
    },
    CliNotLoggedIn {
        provider: ProviderKind,
        /// Names the owner and credential source (see
        /// `utils::github_credentials`).
        detail: String,
    },
    MergeRefused {
        reason: String,
        retryable: bool,
    },
    NothingToUpdate,
    GithubError {
        detail: String,
    },
}

impl PrToolError {
    pub fn message(&self) -> String {
        match self {
            PrToolError::NoPrForWorkspace { branch } => format!(
                "No pull request is recorded for this workspace repo and none exists for branch \
                 '{branch}'; create one with create_pr or pass pr"
            ),
            PrToolError::PrNotInWorkspaceRepo {
                pr_repo,
                workspace_repo,
            } => format!(
                "PR belongs to {pr_repo}, not this workspace repo ({workspace_repo}); PR tools \
                 only act on the workspace's own repository"
            ),
            PrToolError::InvalidPrReference { detail } => detail.clone(),
            PrToolError::UnsupportedProvider => {
                "The repository's hosting provider does not support PR management tools".into()
            }
            PrToolError::CliNotInstalled { provider } => {
                format!("{provider} CLI is not installed on the Vibe Kanban host")
            }
            PrToolError::CliNotLoggedIn { provider, detail } if detail.is_empty() => {
                format!("{provider} CLI is not authenticated on the Vibe Kanban host")
            }
            PrToolError::CliNotLoggedIn { provider, detail } => {
                format!("{provider} authentication failed: {detail}")
            }
            PrToolError::MergeRefused { reason, retryable } => {
                if *retryable {
                    format!("Merge refused (retry later): {reason}")
                } else {
                    format!("Merge refused: {reason}")
                }
            }
            PrToolError::NothingToUpdate => {
                "Nothing to update: pass title, body or ready_for_review".into()
            }
            PrToolError::GithubError { detail } => detail.clone(),
        }
    }

    fn from_git_host(error: GitHostError, provider: ProviderKind) -> Self {
        match error {
            GitHostError::UnsupportedProvider => PrToolError::UnsupportedProvider,
            GitHostError::CliNotInstalled { provider } => PrToolError::CliNotInstalled { provider },
            GitHostError::AuthFailed(detail) => PrToolError::CliNotLoggedIn { provider, detail },
            other => PrToolError::GithubError {
                detail: other.to_string(),
            },
        }
    }
}

type PrToolResponse<T> = Result<ResponseJson<ApiResponse<T, PrToolError>>, ApiError>;

fn pr_tool_error<T>(error: PrToolError) -> ResponseJson<ApiResponse<T, PrToolError>> {
    let message = error.message();
    ResponseJson(ApiResponse::error_with_data_and_message(error, &message))
}

/// Unwrap a `Result<_, PrToolError>` inside a `PrToolResponse` handler.
macro_rules! tool_try {
    ($expr:expr) => {
        match $expr {
            Ok(value) => value,
            Err(error) => return Ok(pr_tool_error(error)),
        }
    };
}

#[derive(Debug, Deserialize)]
pub struct PrTargetQuery {
    pub repo_id: Uuid,
    /// PR number, `#n`, or PR URL. Absent: the workspace's PR for this repo.
    pub pr: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MergePrApiRequest {
    pub repo_id: Uuid,
    pub pr: Option<String>,
    #[serde(default)]
    pub method: MergeMethod,
    #[serde(default)]
    pub delete_branch: bool,
    #[serde(default)]
    pub force: bool,
    /// Merge past GitHub's `blocked` verdict when the deployment's
    /// `VK_ADMIN_MERGE_ALLOW` lists the repository and PR author. Audited.
    #[serde(default)]
    pub admin: bool,
}

#[derive(Debug, Deserialize)]
pub struct UpdatePrApiRequest {
    pub repo_id: Uuid,
    pub pr: Option<String>,
    pub title: Option<String>,
    pub body: Option<String>,
    pub ready_for_review: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct PrStatusResponse {
    pub pr: PrState,
    pub checks: PrChecks,
}

struct PrTarget {
    repo_path: PathBuf,
    remote_url: String,
    number: i64,
    git_host: GitHostService,
    provider: ProviderKind,
}

/// Pick the PR a tool call acts on: an explicit reference (which must belong
/// to the workspace repo's remote), else the PR VK recorded for this
/// workspace + repo, else the PR for the workspace branch (open first).
async fn resolve_pr_target(
    deployment: &DeploymentImpl,
    workspace: &Workspace,
    repo_id: Uuid,
    pr: Option<&str>,
) -> Result<Result<PrTarget, PrToolError>, ApiError> {
    let pool = &deployment.db().pool;
    let workspace_repo = WorkspaceRepo::find_by_workspace_and_repo_id(pool, workspace.id, repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;
    let repo = Repo::find_by_id(pool, workspace_repo.repo_id)
        .await?
        .ok_or(RepoError::NotFound)?;
    let remote = deployment
        .git()
        .resolve_remote_for_branch(&repo.path, &workspace_repo.target_branch)?;
    // All remotes: an explicit PR URL may name any of them (see below).
    let credentials =
        github_credentials::resolve_for_repo(pool, deployment.git(), &repo.path).await;
    let git_host = match GitHostService::from_url_with_credentials(&remote.url, credentials.clone())
    {
        Ok(host) => host,
        Err(GitHostError::UnsupportedProvider) => return Ok(Err(PrToolError::UnsupportedProvider)),
        Err(GitHostError::CliNotInstalled { provider }) => {
            return Ok(Err(PrToolError::CliNotInstalled { provider }));
        }
        Err(e) => return Err(ApiError::GitHost(e)),
    };
    let provider = git_host.provider_kind();
    let host_error = |error| PrToolError::from_git_host(error, provider);

    // An explicit reference wins; otherwise the PR VK recorded for this
    // workspace + repo, by its URL so its repository is checked too — a PR
    // opened against another remote (e.g. an `upstream/main` base) must not
    // resolve to a same-numbered PR on this one.
    let explicit = pr.map(str::trim).filter(|pr| !pr.is_empty());
    let reference = match explicit {
        Some(reference) => Some(reference.to_string()),
        None => PullRequest::find_by_workspace_and_repo_id(pool, workspace.id, repo_id)
            .await?
            .into_iter()
            .next()
            .map(|recorded| recorded.pr_url),
    };

    // A URL names its repository, which may be any of this checkout's remotes
    // (a PR opened with an `upstream/main` base lives upstream). Act through
    // the remote that owns it; refuse repositories the checkout does not have.
    let (remote_url, git_host, number) = match reference {
        Some(reference) => match parse_pr_reference(&reference) {
            Err(error) => {
                return Ok(Err(PrToolError::InvalidPrReference {
                    detail: error.to_string(),
                }));
            }
            Ok(PrReference::Number(number)) => (remote.url, git_host, number),
            Ok(PrReference::Url {
                host,
                owner,
                repo: name,
                number,
            }) => {
                let mut candidates = vec![remote.url.clone()];
                if let Ok(remotes) = deployment.git().list_remotes(&repo.path) {
                    candidates.extend(
                        remotes
                            .into_iter()
                            .map(|remote| remote.url)
                            .filter(|url| *url != remote.url),
                    );
                }
                let mut workspace_repos = Vec::new();
                let mut owner_remote = None;
                for url in candidates {
                    let Ok(candidate_host) =
                        GitHostService::from_url_with_credentials(&url, credentials.clone())
                    else {
                        continue;
                    };
                    let (remote_host, remote_owner, remote_repo) =
                        match candidate_host.repo_identity(&repo.path, &url).await {
                            Ok(identity) => identity,
                            Err(error) if url == remote.url => {
                                return Ok(Err(host_error(error)));
                            }
                            Err(_) => continue,
                        };
                    // A same-named owner/repo on another host is a different
                    // repository: acting on it would hit this host's PR #n.
                    if host.eq_ignore_ascii_case(&remote_host)
                        && same_repo(&owner, &name, &remote_owner, &remote_repo)
                    {
                        owner_remote = Some((url, candidate_host));
                        break;
                    }
                    workspace_repos.push(format!("{remote_host}/{remote_owner}/{remote_repo}"));
                }
                match owner_remote {
                    Some((url, candidate_host)) => (url, candidate_host, number),
                    None => {
                        return Ok(Err(PrToolError::PrNotInWorkspaceRepo {
                            pr_repo: format!("{host}/{owner}/{name}"),
                            workspace_repo: workspace_repos.join(", "),
                        }));
                    }
                }
            }
        },
        None => {
            let prs = match git_host
                .list_prs_for_branch(&repo.path, &remote.url, &workspace.branch)
                .await
            {
                Ok(prs) => prs,
                Err(error) => return Ok(Err(host_error(error))),
            };
            match prs
                .iter()
                .find(|pr| matches!(pr.status, MergeStatus::Open))
                .or(prs.first())
            {
                Some(pr) => {
                    let number = pr.number;
                    (remote.url, git_host, number)
                }
                None => {
                    return Ok(Err(PrToolError::NoPrForWorkspace {
                        branch: workspace.branch.clone(),
                    }));
                }
            }
        }
    };

    Ok(Ok(PrTarget {
        repo_path: repo.path.clone(),
        remote_url,
        number,
        provider: git_host.provider_kind(),
        git_host,
    }))
}

impl PrTarget {
    async fn state(&self) -> Result<PrState, PrToolError> {
        self.git_host
            .get_pr_state(&self.repo_path, &self.remote_url, self.number)
            .await
            .map_err(|error| PrToolError::from_git_host(error, self.provider))
    }

    async fn checks(&self, head_sha: &str) -> Result<PrChecks, PrToolError> {
        self.git_host
            .list_pr_checks(&self.repo_path, &self.remote_url, head_sha)
            .await
            .map_err(|error| PrToolError::from_git_host(error, self.provider))
    }
}

pub async fn get_pr_status(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<PrTargetQuery>,
) -> PrToolResponse<PrStatusResponse> {
    let target = tool_try!(
        resolve_pr_target(&deployment, &workspace, query.repo_id, query.pr.as_deref()).await?
    );
    let pr = tool_try!(target.state().await);
    let checks = tool_try!(target.checks(&pr.head_sha).await);
    Ok(ResponseJson(ApiResponse::success(PrStatusResponse {
        pr,
        checks,
    })))
}

pub async fn get_pr_checks(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<PrTargetQuery>,
) -> PrToolResponse<PrChecks> {
    let target = tool_try!(
        resolve_pr_target(&deployment, &workspace, query.repo_id, query.pr.as_deref()).await?
    );
    let pr = tool_try!(target.state().await);
    let checks = tool_try!(target.checks(&pr.head_sha).await);
    Ok(ResponseJson(ApiResponse::success(checks)))
}

pub async fn merge_pr(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<MergePrApiRequest>,
) -> PrToolResponse<MergeOutcome> {
    let target = tool_try!(
        resolve_pr_target(
            &deployment,
            &workspace,
            request.repo_id,
            request.pr.as_deref()
        )
        .await?
    );
    let gate = match (request.admin, request.force) {
        (true, true) => {
            return Ok(pr_tool_error(PrToolError::MergeRefused {
                reason: "admin and force cannot be combined; admin is the narrower bypass".into(),
                retryable: false,
            }));
        }
        (true, false) => MergeGate::Admin,
        (false, true) => MergeGate::Force,
        (false, false) => MergeGate::Normal,
    };
    let pr = tool_try!(target.state().await);
    if gate == MergeGate::Admin {
        let allowed =
            AdminMergePolicy::from_env().allows(pr.base_repo.as_deref(), pr.author.as_deref());
        tracing::warn!(
            target: "audit",
            action = "admin_merge.requested",
            workspace_id = %workspace.id,
            repo = pr.base_repo.as_deref().unwrap_or(""),
            pr = pr.number,
            author = pr.author.as_deref().unwrap_or(""),
            head_sha = %pr.head_sha,
            merge_state = %pr.merge_state,
            allowed = allowed.is_ok(),
            "admin merge requested"
        );
        if let Err(reason) = allowed {
            return Ok(pr_tool_error(PrToolError::MergeRefused {
                reason: format!("admin merge not allowed: {reason}"),
                retryable: false,
            }));
        }
    }
    let checks = tool_try!(target.checks(&pr.head_sha).await);
    if let Err(refusal) = merge_gate(&pr, &checks, gate) {
        return Ok(pr_tool_error(PrToolError::MergeRefused {
            reason: refusal.reason,
            retryable: refusal.retryable,
        }));
    }
    // A fork PR's head branch lives in the fork: deleting `head_branch` in the
    // base repository would remove an unrelated same-named branch there.
    let delete_branch = request.delete_branch && pr.head_in_base_repo();
    let merged = target
        .git_host
        .merge_pr(
            &target.repo_path,
            &target.remote_url,
            target.number,
            request.method,
            &pr.head_sha,
            delete_branch.then_some(pr.head_branch.as_str()),
        )
        .await
        .map_err(|error| PrToolError::from_git_host(error, target.provider));
    if gate == MergeGate::Admin {
        let error = merged.as_ref().err().map(PrToolError::message);
        tracing::warn!(
            target: "audit",
            action = "admin_merge.completed",
            workspace_id = %workspace.id,
            repo = pr.base_repo.as_deref().unwrap_or(""),
            pr = pr.number,
            head_sha = %pr.head_sha,
            merged = merged.as_ref().is_ok_and(|outcome| outcome.merged),
            error = error.as_deref().unwrap_or(""),
            "admin merge finished"
        );
    }
    let mut outcome = tool_try!(merged);
    outcome.admin_bypass = gate == MergeGate::Admin && outcome.merged;
    if request.delete_branch && !delete_branch && outcome.merged {
        outcome.branch_deleted = Some(false);
        outcome.branch_delete_error = Some(format!(
            "not deleted: head branch '{}' lives in {}, not the base repository",
            pr.head_branch,
            pr.head_repo.as_deref().unwrap_or("a deleted fork")
        ));
    }
    // The local PR record is deliberately left for the PR monitor: it records
    // the merge *and* runs the post-merge handling (workspace archival), which
    // it skips for rows that are no longer open.
    Ok(ResponseJson(ApiResponse::success(outcome)))
}

pub async fn update_pr(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<UpdatePrApiRequest>,
) -> PrToolResponse<PrState> {
    let fields = UpdatePrFields {
        title: request.title,
        body: request.body,
        ready_for_review: request.ready_for_review,
    };
    if fields.is_empty() {
        return Ok(pr_tool_error(PrToolError::NothingToUpdate));
    }
    let target = tool_try!(
        resolve_pr_target(
            &deployment,
            &workspace,
            request.repo_id,
            request.pr.as_deref()
        )
        .await?
    );
    tool_try!(
        target
            .git_host
            .update_pr(
                &target.repo_path,
                &target.remote_url,
                target.number,
                &fields
            )
            .await
            .map_err(|error| PrToolError::from_git_host(error, target.provider))
    );
    let pr = tool_try!(target.state().await);
    Ok(ResponseJson(ApiResponse::success(pr)))
}

pub fn router() -> Router<DeploymentImpl> {
    Router::new()
        .route("/", post(create_pr))
        .route("/attach", post(attach_existing_pr))
        .route("/comments", get(get_pr_comments))
        .route("/status", get(get_pr_status))
        .route("/checks", get(get_pr_checks))
        .route("/merge", post(merge_pr))
        .route("/update", post(update_pr))
}

#[cfg(test)]
mod pr_tool_error_tests {
    use super::*;

    /// What crosses the boundary is the envelope `message`, so assert that.
    #[test]
    fn every_pr_tool_error_reaches_callers_with_a_message() {
        let errors = [
            PrToolError::NoPrForWorkspace {
                branch: "vk/x".into(),
            },
            PrToolError::PrNotInWorkspaceRepo {
                pr_repo: "a/b".into(),
                workspace_repo: "c/d".into(),
            },
            PrToolError::InvalidPrReference {
                detail: "bad".into(),
            },
            PrToolError::UnsupportedProvider,
            PrToolError::CliNotInstalled {
                provider: ProviderKind::GitHub,
            },
            PrToolError::CliNotLoggedIn {
                provider: ProviderKind::GitHub,
                detail: String::new(),
            },
            PrToolError::MergeRefused {
                reason: "checks are failing: lint".into(),
                retryable: false,
            },
            PrToolError::NothingToUpdate,
            PrToolError::GithubError {
                detail: "HTTP 409: Head branch was modified".into(),
            },
        ];
        for error in errors {
            let response = pr_tool_error::<()>(error).0;
            let json = serde_json::to_value(&response).unwrap();
            assert_eq!(json["success"], false);
            let message = json["message"].as_str().unwrap();
            assert!(!message.is_empty(), "{json}");
            assert!(json["error_data"]["type"].is_string(), "{json}");
        }
    }

    #[test]
    fn create_pr_errors_carry_messages() {
        let response = pr_error::<String>(PrError::TargetBranchNotFound {
            branch: "main".into(),
        });
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(
            json["message"],
            "Target branch 'main' does not exist on the remote"
        );
    }

    #[test]
    fn merge_request_defaults_are_squash_no_delete_no_force() {
        let request: MergePrApiRequest =
            serde_json::from_value(serde_json::json!({"repo_id": Uuid::nil()})).unwrap();
        assert_eq!(request.method, MergeMethod::Squash);
        assert!(!request.delete_branch);
        assert!(!request.force);
        assert!(!request.admin);
    }

    #[test]
    fn create_request_head_is_optional() {
        let request: CreatePrApiRequest =
            serde_json::from_value(serde_json::json!({"title": "t", "repo_id": Uuid::nil()}))
                .unwrap();
        assert_eq!(request.head, None);
        let request: CreatePrApiRequest = serde_json::from_value(
            serde_json::json!({"title": "t", "repo_id": Uuid::nil(), "head": "fix/x"}),
        )
        .unwrap();
        assert_eq!(request.head.as_deref(), Some("fix/x"));
    }

    #[test]
    fn side_heads_must_be_local_valid_and_not_the_base() {
        let remotes = vec!["origin".to_string(), "upstream".to_string()];
        let valid = |name: &str| git::GitService::new().is_branch_name_valid(name);
        assert_eq!(
            validate_head("fix/split-out", "main", &remotes, valid),
            Ok(())
        );
        // A branch that merely starts with a remote's name is fine.
        assert_eq!(
            validate_head("origination", "main", &remotes, valid),
            Ok(())
        );

        let invalid = validate_head("bad..name", "main", &remotes, valid).unwrap_err();
        assert!(invalid.contains("not a valid branch name"), "{invalid}");
        let remote = validate_head("upstream/fix", "main", &remotes, valid).unwrap_err();
        assert!(remote.contains("remote 'upstream'"), "{remote}");
        let base = validate_head("main", "main", &remotes, valid).unwrap_err();
        assert!(base.contains("base branch"), "{base}");

        let response = pr_error::<String>(PrError::InvalidHeadBranch {
            branch: "main".into(),
            reason: "it is the base branch".into(),
        });
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(
            json["message"],
            "Head branch 'main' cannot be used: it is the base branch"
        );
        assert_eq!(json["error_data"]["type"], "invalid_head_branch");
    }
}
