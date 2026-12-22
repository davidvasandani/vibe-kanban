pub mod history;
mod interrupt;
pub mod queue;
pub mod review;

use axum::{
    Extension, Json, Router,
    extract::{Query, State},
    middleware::from_fn_with_state,
    response::Json as ResponseJson,
    routing::{get, post},
};
use db::models::{
    coding_agent_turn::CodingAgentTurn,
    execution_process::{ExecutionProcess, ExecutionProcessRunReason, FollowUpResult},
    requests::UpdateSession,
    scratch::{DraftFollowUpData, Scratch, ScratchType},
    session::{CreateSession, Session, SessionError},
    workspace::{Workspace, WorkspaceCreationStatus, WorkspaceError},
    workspace_repo::WorkspaceRepo,
};
use deployment::Deployment;
use executors::{
    actions::{
        ExecutorAction, ExecutorActionType, coding_agent_follow_up::CodingAgentFollowUpRequest,
    },
    profile::ExecutorConfig,
};
use serde::Deserialize;
use services::services::container::{ContainerError, ContainerService, with_session_admission};
use ts_rs::TS;
use utils::response::ApiResponse;
use uuid::Uuid;

use crate::{
    DeploymentImpl, error::ApiError, middleware::load_session_middleware,
    routes::workspaces::execution::RunScriptError,
};

#[derive(Debug, Deserialize)]
pub struct SessionQuery {
    pub workspace_id: Uuid,
}

#[derive(Debug, Deserialize, TS)]
pub struct CreateSessionRequest {
    pub workspace_id: Uuid,
    pub executor: Option<String>,
    pub name: Option<String>,
}

pub async fn get_sessions(
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<SessionQuery>,
) -> Result<ResponseJson<ApiResponse<Vec<Session>>>, ApiError> {
    let pool = &deployment.db().pool;
    let sessions = Session::find_by_workspace_id(pool, query.workspace_id).await?;
    Ok(ResponseJson(ApiResponse::success(sessions)))
}

pub async fn get_session(
    Extension(session): Extension<Session>,
) -> Result<ResponseJson<ApiResponse<Session>>, ApiError> {
    Ok(ResponseJson(ApiResponse::success(session)))
}

/// Last N normalized messages for the session's most recent coding-agent
/// turn. Resolves "latest execution" the same way the UI would: the newest
/// non-soft-deleted `CodingAgent` execution process, not setup/dev-server/
/// background-helper runs.
pub async fn get_session_messages(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
    Query(query): Query<crate::routes::execution_processes::RecentMessagesQuery>,
) -> Result<
    ResponseJson<ApiResponse<crate::routes::execution_processes::RecentMessagesResponse>>,
    ApiError,
> {
    let pool = &deployment.db().pool;
    let execution_process = ExecutionProcess::find_by_session_id(pool, session.id, false)
        .await?
        .into_iter()
        .rev()
        .find(|process| process.run_reason == ExecutionProcessRunReason::CodingAgent)
        .ok_or(ApiError::ExecutionProcess(
            db::models::execution_process::ExecutionProcessError::ExecutionProcessNotFound,
        ))?;

    let selection = query.selection();
    let roles = crate::routes::execution_processes::parse_roles(query.roles.as_deref());
    let response = crate::routes::execution_processes::build_recent_messages_response(
        &deployment,
        &execution_process,
        selection,
        roles.as_ref(),
    )
    .await;
    Ok(ResponseJson(ApiResponse::success(response)))
}

pub async fn create_session(
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<CreateSessionRequest>,
) -> Result<ResponseJson<ApiResponse<Session>>, ApiError> {
    let pool = &deployment.db().pool;

    // Verify workspace exists
    let workspace = Workspace::find_by_id(pool, payload.workspace_id)
        .await?
        .ok_or(ApiError::Workspace(WorkspaceError::ValidationError(
            "Workspace not found".to_string(),
        )))?;

    // A workspace whose worktree/first session never finished materializing
    // must not silently accept another session: that session would reference
    // a container that doesn't exist, failing confusingly much later.
    match workspace.creation_status {
        WorkspaceCreationStatus::Ready => {}
        WorkspaceCreationStatus::Failed => {
            let detail = workspace
                .creation_error
                .unwrap_or_else(|| "no error was recorded".to_string());
            return Err(ApiError::Workspace(WorkspaceError::ValidationError(
                format!("Workspace creation failed: {detail}"),
            )));
        }
        WorkspaceCreationStatus::Queued | WorkspaceCreationStatus::Running => {
            return Err(ApiError::Workspace(WorkspaceError::ValidationError(
                "Workspace is still being created; retry shortly".to_string(),
            )));
        }
    }

    let session = Session::create(
        pool,
        &CreateSession {
            executor: payload.executor,
            name: payload.name,
        },
        Uuid::new_v4(),
        payload.workspace_id,
    )
    .await?;

    Ok(ResponseJson(ApiResponse::success(session)))
}

pub async fn update_session(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<UpdateSession>,
) -> Result<ResponseJson<ApiResponse<Session>>, ApiError> {
    let pool = &deployment.db().pool;

    Session::update(pool, session.id, request.name.as_deref()).await?;

    let updated = Session::find_by_id(pool, session.id)
        .await?
        .ok_or(ApiError::Session(SessionError::NotFound))?;

    Ok(ResponseJson(ApiResponse::success(updated)))
}

#[derive(Debug, Deserialize, TS)]
pub struct CreateFollowUpAttempt {
    pub prompt: String,
    pub executor_config: ExecutorConfig,
    pub retry_process_id: Option<Uuid>,
    pub force_when_dirty: Option<bool>,
    pub perform_git_reset: Option<bool>,
}

#[derive(Debug, Deserialize, TS)]
pub struct ResetProcessRequest {
    pub process_id: Uuid,
    pub force_when_dirty: Option<bool>,
    pub perform_git_reset: Option<bool>,
}

pub async fn follow_up(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<CreateFollowUpAttempt>,
) -> Result<ResponseJson<ApiResponse<FollowUpResult>>, ApiError> {
    with_session_admission(
        session.id,
        follow_up_inner(
            session,
            deployment,
            payload,
            FollowUpMode::QueueIfBusy,
            None,
        ),
    )
    .await
}

pub async fn follow_up_now(
    session: Session,
    deployment: DeploymentImpl,
    payload: CreateFollowUpAttempt,
) -> Result<ResponseJson<ApiResponse<FollowUpResult>>, ApiError> {
    with_session_admission(
        session.id,
        follow_up_inner(session, deployment, payload, FollowUpMode::Immediate, None),
    )
    .await
}

async fn validate_executor(
    pool: &sqlx::SqlitePool,
    session: &Session,
    config: &ExecutorConfig,
) -> Result<(), ApiError> {
    // Validate executor matches session if session has prior executions
    let expected_executor: Option<String> =
        ExecutionProcess::latest_executor_profile_for_session(pool, session.id)
            .await?
            .map(|profile| profile.executor.to_string())
            .or_else(|| session.executor.clone());

    if let Some(expected) = expected_executor {
        let actual = config.profile_id().executor.to_string();
        if expected != actual {
            return Err(ApiError::Session(SessionError::ExecutorMismatch {
                expected,
                actual,
            }));
        }
    }

    Ok(())
}

enum FollowUpMode {
    QueueIfBusy,
    Immediate,
    Interrupt,
}

async fn follow_up_inner(
    session: Session,
    deployment: DeploymentImpl,
    payload: CreateFollowUpAttempt,
    mode: FollowUpMode,
    restart: Option<&mut services::services::queued_message::RestartAdmission<'_>>,
) -> Result<ResponseJson<ApiResponse<FollowUpResult>>, ApiError> {
    let pool = &deployment.db().pool;

    interrupt::ensure_available(session.id)?;
    // Load workspace from session
    let workspace = Workspace::find_by_id(pool, session.workspace_id)
        .await?
        .ok_or(ApiError::Workspace(WorkspaceError::ValidationError(
            "Workspace not found".to_string(),
        )))?;

    tracing::info!("{:?}", workspace);

    let executor_profile_id = payload.executor_config.profile_id();

    validate_executor(pool, &session, &payload.executor_config).await?;

    let running =
        ExecutionProcess::has_running_non_persistent_for_session(pool, session.id).await?;
    if running
        || deployment
            .container()
            .session_turn_unsettled(session.id)
            .await?
    {
        if !matches!(mode, FollowUpMode::QueueIfBusy) || payload.retry_process_id.is_some() {
            return Err(ContainerError::SessionBusy(session.id).into());
        }
        if !deployment.queued_message_service().queue_message_if_empty(
            session.id,
            DraftFollowUpData {
                message: payload.prompt,
                executor_config: payload.executor_config,
            },
        ) {
            return Err(ApiError::Conflict("This session already has a queued follow-up. Edit or cancel that queued message before submitting another.".into()));
        }
        return Ok(ResponseJson(ApiResponse::success(FollowUpResult::Queued {
            queued: true,
        })));
    }
    deployment
        .container()
        .ensure_container_exists(&workspace)
        .await?;

    if session.executor.is_none() {
        Session::update_executor(pool, session.id, &executor_profile_id.executor.to_string())
            .await?;
    }

    if let Some(proc_id) = payload.retry_process_id {
        let force_when_dirty = payload.force_when_dirty.unwrap_or(false);
        let perform_git_reset = payload.perform_git_reset.unwrap_or(true);
        deployment
            .container()
            .reset_session_to_process(session.id, proc_id, perform_git_reset, force_when_dirty)
            .await?;
    }

    let latest_session_info = CodingAgentTurn::find_latest_session_info(pool, session.id).await?;

    let prompt = payload.prompt;

    let repos = WorkspaceRepo::find_repos_for_workspace(pool, workspace.id).await?;
    let cleanup_action = deployment.container().cleanup_actions_for_repos(&repos);

    let working_dir = session
        .agent_working_dir
        .as_ref()
        .filter(|dir| !dir.is_empty())
        .cloned();

    let action_type = if let Some(info) = latest_session_info {
        let is_reset = payload.retry_process_id.is_some();
        ExecutorActionType::CodingAgentFollowUpRequest(CodingAgentFollowUpRequest {
            prompt: prompt.clone(),
            session_id: info.session_id,
            reset_to_message_id: if is_reset { info.message_id } else { None },
            executor_config: payload.executor_config.clone(),
            working_dir: working_dir.clone(),
        })
    } else {
        ExecutorActionType::CodingAgentInitialRequest(
            executors::actions::coding_agent_initial::CodingAgentInitialRequest {
                prompt,
                executor_config: payload.executor_config.clone(),
                working_dir,
            },
        )
    };

    let action = ExecutorAction::new(action_type, cleanup_action.map(Box::new));

    let execution_process = deployment
        .container()
        .start_execution_with_restart_admission(
            &workspace,
            &session,
            &action,
            &ExecutionProcessRunReason::CodingAgent,
            Uuid::new_v4(),
            restart,
        )
        .await?;

    // Clear the draft follow-up scratch on successful spawn
    // This ensures the scratch is wiped even if the user navigates away quickly
    // An interrupt owns its own conditional cleanup using the submitted revision.
    if !matches!(mode, FollowUpMode::Interrupt)
        && let Err(e) = Scratch::delete(pool, session.id, &ScratchType::DraftFollowUp).await
    {
        // Log but don't fail the request - scratch deletion is best-effort
        tracing::debug!(
            "Failed to delete draft follow-up scratch for session {}: {}",
            session.id,
            e
        );
    }

    Ok(ResponseJson(ApiResponse::success(FollowUpResult::Started(
        Box::new(execution_process),
    ))))
}

pub async fn reset_process(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<ResetProcessRequest>,
) -> Result<ResponseJson<ApiResponse<()>>, ApiError> {
    let force_when_dirty = payload.force_when_dirty.unwrap_or(false);
    let perform_git_reset = payload.perform_git_reset.unwrap_or(true);

    deployment
        .container()
        .reset_session_to_process(
            session.id,
            payload.process_id,
            perform_git_reset,
            force_when_dirty,
        )
        .await?;

    Ok(ResponseJson(ApiResponse::success(())))
}

// Setup and review prepare their actions outside admission. Check again at
// launch so neither can take the gap between an interrupt's stop and send.
async fn start_if_idle(
    deployment: &DeploymentImpl,
    workspace: &Workspace,
    session: &Session,
    action: &ExecutorAction,
    reason: ExecutionProcessRunReason,
) -> Result<ExecutionProcess, ApiError> {
    with_session_admission(session.id, async {
        interrupt::ensure_available(session.id)?;
        if ExecutionProcess::has_running_non_persistent_processes_for_workspace(
            &deployment.db().pool,
            workspace.id,
        )
        .await?
            || deployment
                .container()
                .session_turn_unsettled(session.id)
                .await?
        {
            return Err(ContainerError::SessionBusy(session.id).into());
        }
        Ok(deployment
            .container()
            .start_execution(workspace, session, action, &reason)
            .await?)
    })
    .await
}

pub async fn run_setup_script(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
) -> Result<ResponseJson<ApiResponse<ExecutionProcess, RunScriptError>>, ApiError> {
    let pool = &deployment.db().pool;

    let workspace = Workspace::find_by_id(pool, session.workspace_id)
        .await?
        .ok_or(ApiError::Workspace(WorkspaceError::ValidationError(
            "Workspace not found".to_string(),
        )))?;

    if ExecutionProcess::has_running_non_persistent_processes_for_workspace(pool, workspace.id)
        .await?
    {
        return Ok(ResponseJson(ApiResponse::error_with_data(
            RunScriptError::ProcessAlreadyRunning,
        )));
    }

    deployment
        .container()
        .ensure_container_exists(&workspace)
        .await?;

    let repos = WorkspaceRepo::find_repos_for_workspace(pool, workspace.id).await?;
    let executor_action = match deployment.container().setup_actions_for_repos(&repos) {
        Some(action) => action,
        None => {
            return Ok(ResponseJson(ApiResponse::error_with_data(
                RunScriptError::NoScriptConfigured,
            )));
        }
    };

    let execution_process = start_if_idle(
        &deployment,
        &workspace,
        &session,
        &executor_action,
        ExecutionProcessRunReason::SetupScript,
    )
    .await?;

    deployment
        .track_if_analytics_allowed(
            "setup_script_executed",
            serde_json::json!({
                "workspace_id": workspace.id.to_string(),
            }),
        )
        .await;

    Ok(ResponseJson(ApiResponse::success(execution_process)))
}

pub fn router(deployment: &DeploymentImpl) -> Router<DeploymentImpl> {
    let session_id_router = Router::new()
        .route("/", get(get_session).put(update_session))
        .route("/messages", get(get_session_messages))
        .route("/history", get(history::get_session_history))
        .route("/follow-up", post(follow_up))
        .route("/interrupt", post(interrupt::interrupt))
        .route("/reset", post(reset_process))
        .route("/setup", post(run_setup_script))
        .route("/review", post(review::start_review))
        .layer(from_fn_with_state(
            deployment.clone(),
            load_session_middleware,
        ));

    let sessions_router = Router::new()
        .route("/", get(get_sessions).post(create_session))
        .nest("/{session_id}", session_id_router)
        .nest("/{session_id}/queue", queue::router(deployment));

    Router::new().nest("/sessions", sessions_router)
}
