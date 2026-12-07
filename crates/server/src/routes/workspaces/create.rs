use std::collections::HashMap;

use axum::{Json, extract::State, response::Json as ResponseJson};
use chrono::Utc;
use db::models::{
    repo::Repo,
    requests::{
        CreateAndStartWorkspaceRequest, CreateAndStartWorkspaceResponse, CreateWorkspaceApiRequest,
        LinkedIssueInfo, WorkspaceRepoInput,
    },
    worker_node::WorkerNode,
    workspace::{CreateWorkspace, Workspace, WorkspacePlacement},
    workspace_creation_progress::{WorkspaceCreationPhase, WorkspaceCreationProgress},
};
use deployment::Deployment;
use executors::profile::ExecutorConfig;
use services::services::{container::ContainerService, github_credentials};
use utils::response::ApiResponse;
use uuid::Uuid;

use crate::{
    DeploymentImpl,
    error::ApiError,
    routes::workspaces::attachments::{
        ImportedIssueAttachment, import_issue_attachments_from_remote,
    },
};

pub(crate) async fn create_workspace_record(
    deployment: &DeploymentImpl,
    name: Option<String>,
) -> Result<Workspace, ApiError> {
    create_workspace_record_with_id(deployment, name, Uuid::new_v4(), false).await
}

async fn create_workspace_record_with_id(
    deployment: &DeploymentImpl,
    name: Option<String>,
    workspace_id: Uuid,
    queued: bool,
) -> Result<Workspace, ApiError> {
    let branch_label = name
        .as_deref()
        .filter(|branch_label| !branch_label.is_empty())
        .unwrap_or("workspace");
    let mut git_branch_name = deployment
        .container()
        .git_branch_from_workspace(&workspace_id, branch_label)
        .await;

    // Reserve the generated name before another creation can observe it as
    // available. Worktrees may be provisioned much later on a worker.
    let mut tx = deployment.db().pool.begin_with("BEGIN IMMEDIATE").await?;
    if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM workspaces WHERE branch = ?)")
        .bind(&git_branch_name)
        .fetch_one(&mut *tx)
        .await?
    {
        git_branch_name = format!("{git_branch_name}-{}", workspace_id.simple());
    }
    let workspace = Workspace::create(
        &mut *tx,
        &CreateWorkspace {
            branch: git_branch_name,
            name: name.filter(|workspace_name| !workspace_name.is_empty()),
        },
        workspace_id,
    )
    .await?;

    if queued && !Workspace::queue_creation(&mut *tx, workspace_id).await? {
        return Err(ApiError::Conflict(format!(
            "Workspace creation {workspace_id} could not be queued"
        )));
    }
    tx.commit().await?;
    Ok(workspace)
}

pub async fn create_workspace(
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<CreateWorkspaceApiRequest>,
) -> Result<ResponseJson<ApiResponse<Workspace>>, ApiError> {
    let workspace = create_workspace_record(&deployment, payload.name).await?;

    deployment
        .track_if_analytics_allowed(
            "workspace_created",
            serde_json::json!({
                "workspace_id": workspace.id.to_string(),
            }),
        )
        .await;

    Ok(ResponseJson(ApiResponse::success(workspace)))
}

fn normalize_prompt(prompt: &str) -> Option<String> {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn escape_markdown_label(label: &str) -> String {
    let mut escaped = String::with_capacity(label.len());
    for ch in label.chars() {
        if matches!(ch, '[' | ']' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn build_workspace_attachment_markdown(
    file: &ImportedIssueAttachment,
    label: &str,
    uses_image_markdown: bool,
) -> String {
    let path = format!(".vibe-attachments/{}", file.file.file_path);
    let normalized_label = if label.trim().is_empty() {
        file.file.original_name.as_str()
    } else {
        label
    };
    let escaped_label = escape_markdown_label(normalized_label);

    if uses_image_markdown {
        format!("![{}]({})", escaped_label, path)
    } else {
        format!("[{}]({})", escaped_label, path)
    }
}

struct ParsedAttachmentMarkdown<'a> {
    attachment_id: Uuid,
    label: &'a str,
    uses_image_markdown: bool,
    end: usize,
}

fn find_unescaped_char(haystack: &str, target: char) -> Option<usize> {
    let mut escaped = false;

    for (index, ch) in haystack.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }

        if ch == '\\' {
            escaped = true;
            continue;
        }

        if ch == target {
            return Some(index);
        }
    }

    None
}

fn parse_attachment_markdown_at(
    prompt: &str,
    start: usize,
) -> Option<ParsedAttachmentMarkdown<'_>> {
    let rest = prompt.get(start..)?;
    let (uses_image_markdown, label_start_offset) = if rest.starts_with("![") {
        (true, 2)
    } else if rest.starts_with('[') {
        (false, 1)
    } else {
        return None;
    };

    let label_rest = rest.get(label_start_offset..)?;
    let label_end_offset = find_unescaped_char(label_rest, ']')?;
    let label = &label_rest[..label_end_offset];

    let after_label = label_rest.get(label_end_offset + 1..)?;
    let attachment_prefix = "(attachment://";
    if !after_label.starts_with(attachment_prefix) {
        return None;
    }

    let attachment_id_start =
        start + label_start_offset + label_end_offset + 1 + attachment_prefix.len();
    let attachment_id_rest = prompt.get(attachment_id_start..)?;
    let attachment_id_end_offset = attachment_id_rest.find(')')?;
    let attachment_id = Uuid::parse_str(&attachment_id_rest[..attachment_id_end_offset]).ok()?;

    Some(ParsedAttachmentMarkdown {
        attachment_id,
        label,
        uses_image_markdown,
        end: attachment_id_start + attachment_id_end_offset + 1,
    })
}

fn rewrite_imported_issue_attachments_markdown(
    prompt: &str,
    imported_attachments: &[ImportedIssueAttachment],
) -> String {
    if imported_attachments.is_empty() {
        return prompt.to_string();
    }

    let imported_by_attachment_id = imported_attachments
        .iter()
        .map(|attachment| (attachment.attachment_id, attachment))
        .collect::<HashMap<_, _>>();
    let mut rewritten = String::with_capacity(prompt.len());
    let mut index = 0;

    while index < prompt.len() {
        if let Some(parsed) = parse_attachment_markdown_at(prompt, index)
            && let Some(attachment) = imported_by_attachment_id.get(&parsed.attachment_id)
        {
            rewritten.push_str(&build_workspace_attachment_markdown(
                attachment,
                parsed.label,
                parsed.uses_image_markdown,
            ));
            index = parsed.end;
            continue;
        }

        let Some(ch) = prompt[index..].chars().next() else {
            break;
        };
        rewritten.push(ch);
        index += ch.len_utf8();
    }

    rewritten
}

/// Prepend a project's freeform context briefing to the workspace prompt.
/// Empty/whitespace-only context returns the prompt unchanged (no header, no
/// blank block) so behavior is identical to when no context is set.
fn compose_prompt_with_project_context(context: &str, prompt: &str) -> String {
    let trimmed = context.trim();
    if trimmed.is_empty() {
        prompt.to_string()
    } else {
        format!("# Project context\n\n{trimmed}\n\n---\n\n{prompt}")
    }
}

const CREATION_STATUS_WRITE_ATTEMPTS: usize = 10;

async fn claim_creation_with_retry(
    deployment: &DeploymentImpl,
    workspace_id: Uuid,
) -> Result<bool, sqlx::Error> {
    for attempt in 1..=CREATION_STATUS_WRITE_ATTEMPTS {
        match Workspace::claim_creation(&deployment.db().pool, workspace_id).await {
            Ok(claimed) => return Ok(claimed),
            Err(error) if attempt < CREATION_STATUS_WRITE_ATTEMPTS => {
                tracing::warn!(
                    "Workspace creation {} claim attempt {} failed: {}",
                    workspace_id,
                    attempt,
                    error
                );
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}

async fn finish_creation_with_retry(
    deployment: &DeploymentImpl,
    workspace_id: Uuid,
) -> Result<bool, sqlx::Error> {
    for attempt in 1..=CREATION_STATUS_WRITE_ATTEMPTS {
        match Workspace::finish_creation(&deployment.db().pool, workspace_id).await {
            Ok(finished) => return Ok(finished),
            Err(error) if attempt < CREATION_STATUS_WRITE_ATTEMPTS => {
                tracing::warn!(
                    "Workspace creation {} completion attempt {} failed: {}",
                    workspace_id,
                    attempt,
                    error
                );
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}

async fn fail_creation_with_retry(
    deployment: &DeploymentImpl,
    workspace_id: Uuid,
    message: &str,
) -> Result<bool, sqlx::Error> {
    for attempt in 1..=CREATION_STATUS_WRITE_ATTEMPTS {
        match Workspace::fail_creation(&deployment.db().pool, workspace_id, message).await {
            Ok(failed) => {
                if failed {
                    crate::routes::force_refresh::record_setup_failure(deployment, workspace_id)
                        .await;
                }
                return Ok(failed);
            }
            Err(error) if attempt < CREATION_STATUS_WRITE_ATTEMPTS => {
                tracing::warn!(
                    "Workspace creation {} failure-write attempt {} failed: {}",
                    workspace_id,
                    attempt,
                    error
                );
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}

#[allow(clippy::too_many_arguments)]
async fn run_create_and_start_workspace(
    deployment: DeploymentImpl,
    workspace: Workspace,
    repos: Vec<WorkspaceRepoInput>,
    linked_issue: Option<LinkedIssueInfo>,
    executor_config: ExecutorConfig,
    mut workspace_prompt: String,
    attachment_ids: Option<Vec<Uuid>>,
    placement_intent: PlacementIntent,
) -> Result<(), ApiError> {
    if let Some(child) = &linked_issue
        && db::models::background_subtask::BackgroundSubtask::for_issue(
            &deployment.db().pool,
            child.issue_id,
        )
        .await?
        .is_some_and(|row| row.child_workspace_id == workspace.id)
    {
        crate::background_subtasks::link_child(&deployment, &workspace, child).await?;
        workspace_prompt.push_str("\n\nThis is a tracked Vibe Kanban background subtask. Complete the assigned work in this turn and summarize results, limitations and any commit IDs. Your turn outcome is delivered automatically to the parent session. Do not send a separate parent notification or delegate further background subtasks. Your checkout is independent of the parent's.");
    }

    WorkspaceCreationProgress::report(
        &deployment.db().pool,
        workspace.id,
        WorkspaceCreationPhase::Repositories,
    )
    .await;
    let mut managed_workspace = deployment
        .workspace_manager()
        .load_managed_workspace(workspace)
        .await?;

    for repo in &repos {
        let repo_row = Repo::find_by_id(&deployment.db().pool, repo.repo_id)
            .await?
            .ok_or(db::models::repo::RepoError::NotFound)?;
        let credentials = github_credentials::resolve_for_repo(
            &deployment.db().pool,
            deployment.git(),
            &repo_row.path,
        )
        .await;
        managed_workspace
            .add_repository(repo, deployment.git(), &credentials)
            .await
            .map_err(ApiError::from)?;
    }

    WorkspaceCreationProgress::report(
        &deployment.db().pool,
        managed_workspace.workspace.id,
        WorkspaceCreationPhase::Context,
    )
    .await;
    if let Some(ids) = &attachment_ids {
        managed_workspace.associate_attachments(ids).await?;
    }

    // Record the remote project link before the first execution spawns: the
    // remote workspace row is only created by the frontend's follow-up link
    // call, so org env var resolution for the initial session depends on this
    // local record.
    if let Some(linked_issue) = &linked_issue
        && let Err(e) = Workspace::set_remote_project_id(
            &deployment.db().pool,
            managed_workspace.workspace.id,
            Some(linked_issue.remote_project_id),
        )
        .await
    {
        tracing::warn!(
            "Failed to record remote project {} on workspace {}: {}",
            linked_issue.remote_project_id,
            managed_workspace.workspace.id,
            e
        );
    }

    if let Some(linked_issue) = &linked_issue
        && let Ok(client) = deployment.remote_client()
    {
        match import_issue_attachments_from_remote(
            &client,
            deployment.file(),
            linked_issue.issue_id,
        )
        .await
        {
            Ok(imported_attachments) if !imported_attachments.is_empty() => {
                let imported_ids = imported_attachments
                    .iter()
                    .map(|imported| imported.file.id)
                    .collect::<Vec<_>>();

                if let Err(e) = managed_workspace.associate_attachments(&imported_ids).await {
                    tracing::warn!("Failed to associate imported files with workspace: {}", e);
                }

                workspace_prompt = rewrite_imported_issue_attachments_markdown(
                    &workspace_prompt,
                    &imported_attachments,
                );

                tracing::info!(
                    "Imported {} files from issue {}",
                    imported_ids.len(),
                    linked_issue.issue_id
                );
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(
                    "Failed to import issue attachments for issue {}: {}",
                    linked_issue.issue_id,
                    e
                );
            }
        }

        let context_fetch = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.get_remote_project(linked_issue.remote_project_id),
        )
        .await;
        match context_fetch {
            Ok(Ok(project)) => {
                workspace_prompt =
                    compose_prompt_with_project_context(&project.context, &workspace_prompt);
            }
            Ok(Err(e)) => tracing::warn!(
                "Failed to fetch project context for {}: {}",
                linked_issue.remote_project_id,
                e
            ),
            Err(_) => tracing::warn!(
                "Timed out fetching project context for {}",
                linked_issue.remote_project_id
            ),
        }
    }

    let mut workspace = managed_workspace.workspace;
    let shared_paths = if deployment.cluster_config().enabled
        && placement_intent != PlacementIntent::Coordinator
    {
        Some(workspace_manager::SharedWorkspacePaths::new(
            deployment.cluster_config().shared_root.clone(),
        )?)
    } else {
        None
    };
    let original = workspace.branch.clone();
    let workspace_id = workspace.id;
    let selected = tokio::task::spawn_blocking(move || -> Result<_, git::GitServiceError> {
        let mut paths = Vec::new();
        for entry in managed_workspace.repos {
            paths.push(entry.repo.path);
            if let Some(shared) = &shared_paths {
                let store = shared.repository_dir(entry.repo.id);
                if store.try_exists()? {
                    paths.push(store);
                }
            }
        }
        git::GitService::new().available_workspace_branch(
            &paths,
            &original,
            &workspace_id.simple().to_string(),
        )
    })
    .await
    .map_err(std::io::Error::other)??;
    if workspace.branch != selected {
        Workspace::update_branch_name(&deployment.db().pool, workspace.id, &selected).await?;
        workspace.branch = selected;
    }

    WorkspaceCreationProgress::report(
        &deployment.db().pool,
        workspace.id,
        WorkspaceCreationPhase::Placement,
    )
    .await;
    if deployment.cluster_config().enabled && placement_intent != PlacementIntent::Coordinator {
        let workers = WorkerNode::fetch_all(&deployment.db().pool).await?;
        let executor_profile = executor_config.profile_id().to_string();
        let requested_worker_node_id = placement_intent.requested_worker_node_id();
        let selected = deployment
            .worker_scheduler()
            .select(
                &workers,
                &executor_profile,
                requested_worker_node_id,
                Utc::now(),
            )
            .map_err(|error| ApiError::BadRequest(error.to_string()))?;
        let reserved = WorkspacePlacement::reserve(
            &deployment.db().pool,
            workspace.id,
            selected.id,
            requested_worker_node_id,
            None,
            Some(if requested_worker_node_id.is_some() {
                "manual worker selection"
            } else {
                "automatic scheduler selection"
            }),
        )
        .await?;
        if !reserved {
            return Err(ApiError::BadRequest(
                "Workspace placement was already assigned or could not be reserved".into(),
            ));
        }
    }
    tracing::info!("Created workspace {}", workspace.id);

    deployment
        .container()
        .start_workspace(&workspace, executor_config.clone(), workspace_prompt)
        .await?;

    WorkspaceCreationProgress::report(
        &deployment.db().pool,
        workspace.id,
        WorkspaceCreationPhase::Finalizing,
    )
    .await;
    deployment
        .track_if_analytics_allowed(
            "workspace_created_and_started",
            serde_json::json!({
                "executor": &executor_config.executor,
                "variant": &executor_config.variant,
                "workspace_id": workspace.id.to_string(),
            }),
        )
        .await;

    Ok(())
}

pub async fn create_and_start_workspace(
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<CreateAndStartWorkspaceRequest>,
) -> Result<ResponseJson<ApiResponse<CreateAndStartWorkspaceResponse>>, ApiError> {
    start_workspace_with_id(deployment, payload, Uuid::new_v4()).await
}

pub(crate) async fn start_workspace_with_id(
    deployment: DeploymentImpl,
    payload: CreateAndStartWorkspaceRequest,
    workspace_id: Uuid,
) -> Result<ResponseJson<ApiResponse<CreateAndStartWorkspaceResponse>>, ApiError> {
    let CreateAndStartWorkspaceRequest {
        parent_session_id,
        name,
        repos,
        linked_issue,
        executor_config,
        prompt,
        attachment_ids,
        run_on_coordinator,
        requested_worker_node_id,
    } = payload;

    let placement_intent = PlacementIntent::resolve(run_on_coordinator, requested_worker_node_id)?;

    let workspace_prompt = normalize_prompt(&prompt).ok_or_else(|| {
        ApiError::BadRequest(
            "A workspace prompt is required. Provide a non-empty `prompt`.".to_string(),
        )
    })?;

    if repos.is_empty() {
        return Err(ApiError::BadRequest(
            "At least one repository is required".to_string(),
        ));
    }

    let _registration_guard = if parent_session_id.is_some() {
        Some(crate::background_subtasks::REGISTRATION_LOCK.lock().await)
    } else {
        None
    };
    let parent = if let Some(session_id) = parent_session_id {
        let child = linked_issue.as_ref().ok_or_else(|| {
            ApiError::BadRequest("Background subtasks require a linked child issue".into())
        })?;
        if let Some(existing) = db::models::background_subtask::BackgroundSubtask::for_issue(
            &deployment.db().pool,
            child.issue_id,
        )
        .await?
        {
            if existing.parent_session_id != session_id {
                return Err(ApiError::Conflict(
                    "Child is already owned by another parent session".into(),
                ));
            }
            let workspace =
                Workspace::find_by_id(&deployment.db().pool, existing.child_workspace_id)
                    .await?
                    .ok_or_else(|| {
                        ApiError::Conflict(
                            "The accepted child workspace was deleted; create a new child issue"
                                .into(),
                        )
                    })?;
            return Ok(ResponseJson(ApiResponse::success(
                CreateAndStartWorkspaceResponse { workspace },
            )));
        }
        Some(crate::background_subtasks::validate(&deployment, session_id, child).await?)
    } else {
        None
    };

    let workspace = create_workspace_record_with_id(&deployment, name, workspace_id, true).await?;
    let workspace = Workspace::find_by_id(&deployment.db().pool, workspace.id)
        .await?
        .ok_or(db::models::workspace::WorkspaceError::WorkspaceNotFound)?;
    if let (Some((parent, parent_issue_id, hop_count)), Some(child)) = (&parent, &linked_issue) {
        let subscription = crate::background_subtasks::subscription(
            child,
            &workspace,
            parent,
            *parent_issue_id,
            *hop_count,
        );
        if !subscription.register(&deployment.db().pool).await? {
            let _ = Workspace::fail_creation(
                &deployment.db().pool,
                workspace.id,
                "Subtask limit reached or nested delegation refused",
            )
            .await;
            return Err(ApiError::Conflict(
                "Subtask limit reached: five pending per parent, twenty starts per hour globally, and no nested delegation"
                    .into(),
            ));
        }
    }
    let accepted_workspace = workspace.clone();
    let background_deployment = deployment.clone();
    tokio::spawn(async move {
        let workspace_id = workspace.id;
        match claim_creation_with_retry(&background_deployment, workspace_id).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!("Workspace creation {} was already claimed", workspace_id);
                return;
            }
            Err(error) => {
                tracing::error!(
                    "Failed to claim workspace creation {}: {}",
                    workspace_id,
                    error
                );
                let message = format!(
                    "Workspace creation could not start: {error}. Create a new workspace to try again."
                );
                let _ =
                    fail_creation_with_retry(&background_deployment, workspace_id, &message).await;
                return;
            }
        }

        match run_create_and_start_workspace(
            background_deployment.clone(),
            workspace,
            repos,
            linked_issue,
            executor_config,
            workspace_prompt,
            attachment_ids,
            placement_intent,
        )
        .await
        {
            Ok(()) => {
                match finish_creation_with_retry(&background_deployment, workspace_id).await {
                    Ok(true) => {}
                    Ok(false) => tracing::warn!(
                        "Workspace creation {} was terminal before completion was recorded",
                        workspace_id
                    ),
                    Err(error) => {
                        tracing::error!(
                            "Failed to mark workspace creation {} ready: {}",
                            workspace_id,
                            error
                        );
                        let _ = fail_creation_with_retry(
                            &background_deployment,
                            workspace_id,
                            "Workspace creation completed, but its status could not be saved. Create a new workspace to avoid duplicate work.",
                        )
                        .await;
                    }
                }
            }
            Err(error) => {
                tracing::error!("Workspace creation {} failed: {}", workspace_id, error);
                let message = error.to_string();
                if let Err(status_error) =
                    fail_creation_with_retry(&background_deployment, workspace_id, &message).await
                {
                    tracing::error!(
                        "Failed to record workspace creation {} failure: {}",
                        workspace_id,
                        status_error
                    );
                }
            }
        }
    });

    Ok(ResponseJson(ApiResponse::success(
        CreateAndStartWorkspaceResponse {
            workspace: accepted_workspace,
        },
    )))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlacementIntent {
    Automatic,
    Coordinator,
    Worker(Uuid),
}

impl PlacementIntent {
    #[allow(clippy::result_large_err)]
    fn resolve(
        run_on_coordinator: bool,
        requested_worker_node_id: Option<Uuid>,
    ) -> Result<Self, ApiError> {
        match (run_on_coordinator, requested_worker_node_id) {
            (true, Some(_)) => Err(ApiError::BadRequest(
                "run_on_coordinator cannot be combined with requested_worker_node_id".into(),
            )),
            (true, None) => Ok(Self::Coordinator),
            (false, Some(worker_node_id)) => Ok(Self::Worker(worker_node_id)),
            (false, None) => Ok(Self::Automatic),
        }
    }

    fn requested_worker_node_id(self) -> Option<Uuid> {
        match self {
            Self::Worker(worker_node_id) => Some(worker_node_id),
            Self::Automatic | Self::Coordinator => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use db::models::file::File;
    use uuid::Uuid;

    use super::{
        ImportedIssueAttachment, PlacementIntent, compose_prompt_with_project_context,
        rewrite_imported_issue_attachments_markdown,
    };

    #[test]
    fn placement_intent_distinguishes_all_valid_choices() {
        let worker_id = Uuid::new_v4();

        assert_eq!(
            PlacementIntent::resolve(false, None).unwrap(),
            PlacementIntent::Automatic
        );
        assert_eq!(
            PlacementIntent::resolve(true, None).unwrap(),
            PlacementIntent::Coordinator
        );
        assert_eq!(
            PlacementIntent::resolve(false, Some(worker_id)).unwrap(),
            PlacementIntent::Worker(worker_id)
        );
    }

    #[test]
    fn placement_intent_rejects_coordinator_with_worker() {
        let error = PlacementIntent::resolve(true, Some(Uuid::new_v4())).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("run_on_coordinator cannot be combined")
        );
    }

    #[test]
    fn project_context_empty_leaves_prompt_unchanged() {
        assert_eq!(
            compose_prompt_with_project_context("", "do the thing"),
            "do the thing"
        );
        assert_eq!(
            compose_prompt_with_project_context("   \n\t ", "do the thing"),
            "do the thing"
        );
    }

    #[test]
    fn project_context_nonempty_is_prepended_and_labelled() {
        let out = compose_prompt_with_project_context("  homelab monorepo  ", "fix the bug");
        assert_eq!(
            out,
            "# Project context\n\nhomelab monorepo\n\n---\n\nfix the bug"
        );
        // The task prompt is preserved verbatim after the briefing.
        assert!(out.ends_with("fix the bug"));
        assert!(out.starts_with("# Project context"));
    }

    fn imported_file(
        attachment_id: Uuid,
        original_name: &str,
        file_path: &str,
        mime_type: Option<&str>,
    ) -> ImportedIssueAttachment {
        ImportedIssueAttachment {
            attachment_id,
            file: File {
                id: Uuid::new_v4(),
                file_path: file_path.to_string(),
                original_name: original_name.to_string(),
                mime_type: mime_type.map(str::to_string),
                size_bytes: 123,
                hash: "hash".to_string(),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            },
        }
    }

    #[test]
    fn rewrites_imported_non_image_attachment_links() {
        let attachment_id = Uuid::new_v4();
        let prompt = format!("[proposal.pdf](attachment://{})", attachment_id);
        let imported = vec![imported_file(
            attachment_id,
            "proposal.pdf",
            "abc_proposal.pdf",
            Some("application/pdf"),
        )];

        let rewritten = rewrite_imported_issue_attachments_markdown(&prompt, &imported);

        assert_eq!(
            rewritten,
            "[proposal.pdf](.vibe-attachments/abc_proposal.pdf)"
        );
    }

    #[test]
    fn preserves_authored_image_markdown_for_imported_images() {
        let attachment_id = Uuid::new_v4();
        let prompt = format!("![diagram.png](attachment://{})", attachment_id);
        let imported = vec![imported_file(
            attachment_id,
            "diagram.png",
            "xyz_diagram.png",
            Some("image/png"),
        )];

        let rewritten = rewrite_imported_issue_attachments_markdown(&prompt, &imported);

        assert_eq!(
            rewritten,
            "![diagram.png](.vibe-attachments/xyz_diagram.png)"
        );
    }

    #[test]
    fn preserves_authored_link_markdown_for_imported_images() {
        let attachment_id = Uuid::new_v4();
        let prompt = format!("[diagram.png](attachment://{})", attachment_id);
        let imported = vec![imported_file(
            attachment_id,
            "diagram.png",
            "xyz_diagram.png",
            Some("image/png"),
        )];

        let rewritten = rewrite_imported_issue_attachments_markdown(&prompt, &imported);

        assert_eq!(
            rewritten,
            "[diagram.png](.vibe-attachments/xyz_diagram.png)"
        );
    }

    #[test]
    fn preserves_authored_image_markdown_for_imported_non_images() {
        let attachment_id = Uuid::new_v4();
        let prompt = format!("![proposal.pdf](attachment://{})", attachment_id);
        let imported = vec![imported_file(
            attachment_id,
            "proposal.pdf",
            "abc_proposal.pdf",
            Some("application/pdf"),
        )];

        let rewritten = rewrite_imported_issue_attachments_markdown(&prompt, &imported);

        assert_eq!(
            rewritten,
            "![proposal.pdf](.vibe-attachments/abc_proposal.pdf)"
        );
    }

    #[test]
    fn leaves_unknown_attachment_references_unchanged() {
        let prompt = format!("[proposal.pdf](attachment://{})", Uuid::new_v4());
        let imported = vec![imported_file(
            Uuid::new_v4(),
            "proposal.pdf",
            "abc_proposal.pdf",
            Some("application/pdf"),
        )];

        let rewritten = rewrite_imported_issue_attachments_markdown(&prompt, &imported);

        assert_eq!(rewritten, prompt);
    }

    #[test]
    fn rewrites_multiple_attachments_and_leaves_other_links_alone() {
        let image_attachment_id = Uuid::new_v4();
        let file_attachment_id = Uuid::new_v4();
        let prompt = format!(
            "See [doc.pdf](attachment://{}) and ![shot.png](attachment://{}). https://example.com",
            file_attachment_id, image_attachment_id
        );
        let imported = vec![
            imported_file(
                file_attachment_id,
                "doc.pdf",
                "doc_file.pdf",
                Some("application/pdf"),
            ),
            imported_file(
                image_attachment_id,
                "shot.png",
                "shot_file.png",
                Some("image/png"),
            ),
        ];

        let rewritten = rewrite_imported_issue_attachments_markdown(&prompt, &imported);

        assert_eq!(
            rewritten,
            "See [doc.pdf](.vibe-attachments/doc_file.pdf) and ![shot.png](.vibe-attachments/shot_file.png). https://example.com"
        );
    }
}
