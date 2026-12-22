use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::Duration,
};

use axum::{
    Extension, Json, Router, extract::State, middleware::from_fn_with_state,
    response::Json as ResponseJson, routing::get,
};
use db::models::{
    execution_process::{ExecutionProcess, ExecutionProcessRunReason, ExecutionProcessStatus},
    scratch::DraftFollowUpData,
    session::Session,
};
use deployment::Deployment;
use executors::{
    actions::ExecutorActionType,
    mcp_recovery::{McpRecoveryResult, McpRecoveryScope, McpRecoveryStatus, McpRestartDisposition},
    profile::ExecutorConfig,
};
use serde::{Deserialize, Serialize};
use services::services::{
    container::{ContainerService, with_session_admission},
    queued_message::{QueueStatus, QueuedMessage, QueuedMessageService, RestartAdmission},
};
use ts_rs::TS;
use utils::response::ApiResponse;

use crate::{DeploymentImpl, error::ApiError, middleware::load_session_middleware};

/// Request body for queueing a follow-up message
#[derive(Debug, Deserialize, TS)]
struct QueueMessageRequest {
    pub message: String,
    pub executor_config: ExecutorConfig,
}

#[derive(Debug, Deserialize, TS)]
struct QueueMcpRestartRequest {
    pub message: String,
    pub executor_config: ExecutorConfig,
    pub confirmed_running_restart: bool,
}

#[derive(Debug, Serialize, TS)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum QueueMcpRestartResult {
    ConfirmationRequired,
    Queued,
    Started,
}

static ACTIVE_MCP_SESSION_RESTARTS: LazyLock<Mutex<HashMap<uuid::Uuid, uuid::Uuid>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct ActiveSessionRestartGuard {
    session_id: uuid::Uuid,
    token: uuid::Uuid,
    active: bool,
}

impl ActiveSessionRestartGuard {
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for ActiveSessionRestartGuard {
    fn drop(&mut self) {
        if self.active {
            let mut active = ACTIVE_MCP_SESSION_RESTARTS
                .lock()
                .expect("MCP session restart lock poisoned");
            if active.get(&self.session_id) == Some(&self.token) {
                active.remove(&self.session_id);
            }
        }
    }
}

pub async fn supersede_mcp_session_restart(session_id: uuid::Uuid, deployment: &DeploymentImpl) {
    ACTIVE_MCP_SESSION_RESTARTS
        .lock()
        .expect("MCP session restart lock poisoned")
        .remove(&session_id);
    if deployment
        .queued_message_service()
        .has_mcp_restart(session_id)
    {
        deployment
            .queued_message_service()
            .supersede_mcp_restart(session_id);
    }
    deployment
        .container()
        .clear_mcp_restart_tracking(session_id)
        .await;
}

pub(super) fn has_active_mcp_session_restart(session_id: uuid::Uuid) -> bool {
    ACTIVE_MCP_SESSION_RESTARTS
        .lock()
        .expect("MCP session restart lock poisoned")
        .contains_key(&session_id)
}

struct RestartReservationGuard {
    service: QueuedMessageService,
    session_id: uuid::Uuid,
    reservation: uuid::Uuid,
    active: bool,
}

impl RestartReservationGuard {
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for RestartReservationGuard {
    fn drop(&mut self) {
        if self.active {
            self.service
                .cancel_mcp_restart(self.session_id, self.reservation);
        }
    }
}

async fn queue_mcp_restart_impl(
    session: &Session,
    deployment: &DeploymentImpl,
    payload: QueueMcpRestartRequest,
    existing_tracking_generation: Option<u64>,
) -> Result<QueueMcpRestartResult, ApiError> {
    let was_running =
        db::models::execution_process::ExecutionProcess::has_running_coding_agent_for_session(
            &deployment.db().pool,
            session.id,
        )
        .await?;
    if was_running && !payload.confirmed_running_restart {
        return Ok(QueueMcpRestartResult::ConfirmationRequired);
    }

    let data = DraftFollowUpData {
        message: payload.message,
        executor_config: payload.executor_config,
    };
    // A reservation is deliberately invisible to finalization until the second
    // authoritative running-state check completes.
    let reservation = services::services::container::with_session_admission(session.id, async {
        super::interrupt::ensure_available(session.id)?;
        Ok::<_, ApiError>(
            deployment
                .queued_message_service()
                .reserve_mcp_restart(session.id, data),
        )
    })
    .await?;
    let mut reservation_guard = RestartReservationGuard {
        service: deployment.queued_message_service().clone(),
        session_id: session.id,
        reservation,
        active: true,
    };

    let running_result =
        db::models::execution_process::ExecutionProcess::has_running_coding_agent_for_session(
            &deployment.db().pool,
            session.id,
        )
        .await;
    let running = match running_result {
        Ok(running) => running,
        Err(error) => {
            deployment
                .queued_message_service()
                .cancel_mcp_restart(session.id, reservation);
            reservation_guard.disarm();
            return Err(error.into());
        }
    };
    if running && !payload.confirmed_running_restart {
        return Ok(QueueMcpRestartResult::ConfirmationRequired);
    }
    let tracking_generation = if let Some(generation) = existing_tracking_generation {
        generation
    } else {
        deployment
            .container()
            .prepare_mcp_restart(session.workspace_id, session.id)
            .await?
            .generation
    };
    let queued = if running {
        let queued_at = deployment
            .queued_message_service()
            .commit_mcp_restart(session.id, reservation);
        reservation_guard.disarm();
        let still_running_result =
            db::models::execution_process::ExecutionProcess::has_running_coding_agent_for_session(
                &deployment.db().pool,
                session.id,
            )
            .await;
        if matches!(still_running_result, Ok(true)) {
            return Ok(QueueMcpRestartResult::Queued);
        }
        if let Err(error) = still_running_result {
            tracing::warn!(
                session_id = %session.id,
                %error,
                "Could not recheck agent state after committing restart; request handler retains ownership"
            );
        }
        queued_at.and_then(|queued_at| {
            deployment
                .queued_message_service()
                .take_committed_mcp_restart(session.id, queued_at)
        })
    } else {
        let queued = deployment
            .queued_message_service()
            .take_mcp_restart(session.id, reservation);
        reservation_guard.disarm();
        queued
    };

    let Some(queued) = queued else {
        // Finalization claimed this exact message and owns starting it.
        return Ok(QueueMcpRestartResult::Queued);
    };

    // After the claim, a disconnect must not drop user input between removal
    // from the queue and execution creation (or restoration on failure).
    let deferred = queued.restart_agent
        && deployment
            .queued_message_service()
            .is_mcp_restart_start_blocked(session.id);
    let session = session.clone();
    let deployment = deployment.clone();
    let launch = tokio::spawn(async move {
        let queue = deployment.queued_message_service();
        let result = if deferred && !queue.wait_for_mcp_restart_start(&queued).await {
            Err(ApiError::Conflict("Workspace restart was cancelled".into()))
        } else {
            start_restart_message(&session, &deployment, queued).await
        };
        if result.is_err() {
            deployment
                .container()
                .fail_mcp_restart_generation(session.id, tracking_generation)
                .await;
        }
        result
    });
    if deferred {
        return Ok(QueueMcpRestartResult::Queued);
    }
    launch.await.map_err(std::io::Error::other)??;
    Ok(QueueMcpRestartResult::Started)
}

async fn start_restart_message(
    session: &Session,
    deployment: &DeploymentImpl,
    queued: QueuedMessage,
) -> Result<(), ApiError> {
    deployment
        .container()
        .reap_warm_process_for_mcp_restart(session.id)
        .await;
    with_session_admission(session.id, async {
        let mut admission = RestartAdmission {
            queue: deployment.queued_message_service(),
            message: &queued,
            created: false,
        };
        let result = super::follow_up_inner(
            session.clone(),
            deployment.clone(),
            super::CreateFollowUpAttempt {
                prompt: queued.data.message.clone(),
                executor_config: queued.data.executor_config.clone(),
                retry_process_id: None,
                force_when_dirty: None,
                perform_git_reset: None,
            },
            super::FollowUpMode::Immediate,
            Some(&mut admission),
        )
        .await;
        admission.finish();
        result.map(|_| ())
    })
    .await
}

/// After workspace teardown a turn that never dispatched has no exit monitor
/// to consume its continuation. Yield to any monitor that still owns the turn.
pub(crate) async fn resume_unclaimed_workspace_restart(
    session: &Session,
    deployment: &DeploymentImpl,
) -> Result<(), ApiError> {
    let queue = deployment.queued_message_service();
    if !queue.has_mcp_restart(session.id) {
        return Ok(());
    }
    with_session_admission(session.id, async {
        if deployment
            .container()
            .session_turn_unsettled(session.id)
            .await?
        {
            return Ok(());
        }
        if ExecutionProcess::has_running_non_persistent_for_session(
            &deployment.db().pool,
            session.id,
        )
        .await?
        {
            return Err(ApiError::Conflict(
                "A running execution without a monitor still blocks restart".into(),
            ));
        }
        let Some(queued) = queue.take_workspace_mcp_restart(session.id) else {
            return Ok(());
        };
        if !queue.wait_for_mcp_restart_start(&queued).await {
            return Err(ApiError::Conflict("Workspace restart was cancelled".into()));
        }
        start_restart_message(session, deployment, queued).await
    })
    .await
}

async fn queue_mcp_restart(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<QueueMcpRestartRequest>,
) -> Result<ResponseJson<ApiResponse<QueueMcpRestartResult>>, ApiError> {
    let result = match queue_mcp_restart_impl(&session, &deployment, payload, None).await {
        Ok(result) => result,
        Err(error) => {
            deployment
                .container()
                .clear_mcp_restart_tracking(session.id)
                .await;
            return Err(error);
        }
    };
    Ok(ResponseJson(ApiResponse::success(result)))
}

fn executor_config(process: &ExecutionProcess) -> Result<ExecutorConfig, String> {
    let action = process.executor_action().map_err(|error| {
        format!(
            "Could not read executor configuration for {}: {error}",
            process.id
        )
    })?;
    match action.typ() {
        ExecutorActionType::CodingAgentInitialRequest(request) => {
            Ok(request.executor_config.clone())
        }
        ExecutorActionType::CodingAgentFollowUpRequest(request) => {
            Ok(request.executor_config.clone())
        }
        ExecutorActionType::ReviewRequest(request) => Ok(request.executor_config.clone()),
        _ => Err(format!(
            "Execution {} is not a resumable coding-agent task",
            process.id
        )),
    }
}

pub async fn restart_mcp_session(
    session: &Session,
    deployment: &DeploymentImpl,
) -> Result<McpRecoveryResult, ApiError> {
    let restart_token = uuid::Uuid::new_v4();
    let already_active = {
        let mut active = ACTIVE_MCP_SESSION_RESTARTS
            .lock()
            .expect("MCP session restart lock poisoned");
        if let std::collections::hash_map::Entry::Vacant(entry) = active.entry(session.id) {
            entry.insert(restart_token);
            false
        } else {
            true
        }
    };
    if already_active
        && let Some(current) = deployment
            .container()
            .mcp_refresh_status(session.workspace_id, session.id)
            .await?
    {
        return Ok(McpRecoveryResult {
            generation: current.generation,
            scope: McpRecoveryScope::Session,
            workspace_id: session.workspace_id,
            session_id: Some(session.id),
            status: McpRecoveryStatus::InProgress,
            disposition: McpRestartDisposition::AlreadyInProgress,
            requested_at: current.requested_at,
            completed_at: None,
            executor: session
                .executor
                .clone()
                .unwrap_or_else(|| "unknown".to_string()),
            servers: current.servers,
            error: current.error,
        });
    }
    if already_active {
        return Err(ApiError::Conflict(
            "An MCP session restart is already in progress".to_string(),
        ));
    }
    let mut active_guard = ActiveSessionRestartGuard {
        session_id: session.id,
        token: restart_token,
        active: true,
    };
    let executions =
        ExecutionProcess::find_by_session_id(&deployment.db().pool, session.id, false).await?;
    if executions.iter().any(|process| {
        process.run_reason == ExecutionProcessRunReason::CodingAgent
            && process.status == ExecutionProcessStatus::Indeterminate
    }) {
        return Err(ApiError::Conflict(
            "Session has an indeterminate coding-agent execution; use restart_workspace to reconcile it before starting a replacement"
                .into(),
        ));
    }
    let latest = executions
        .into_iter()
        .rev()
        .find(|process| process.run_reason == ExecutionProcessRunReason::CodingAgent)
        .ok_or_else(|| {
            ApiError::Conflict("Session has no coding-agent execution to restart".into())
        })?;
    let config = executor_config(&latest).map_err(ApiError::Conflict)?;
    let executor = config.executor.to_string();
    let tracking = deployment
        .container()
        .prepare_mcp_restart(session.workspace_id, session.id)
        .await?;
    let result = match queue_mcp_restart_impl(
        session,
        deployment,
        QueueMcpRestartRequest {
            message: "Continue the existing task after restarting the agent process. Re-check MCP availability before relying on MCP tools.".to_string(),
            executor_config: config,
            // Calling the restart endpoint is itself the explicit confirmation.
            confirmed_running_restart: true,
        },
        Some(tracking.generation),
    )
    .await
    {
        Ok(result) => result,
        Err(error) => {
            deployment
                .container()
                .fail_mcp_restart_generation(session.id, tracking.generation)
                .await;
            return Err(error);
        }
    };
    let disposition = match result {
        QueueMcpRestartResult::Queued => McpRestartDisposition::Queued,
        QueueMcpRestartResult::Started => McpRestartDisposition::Started,
        QueueMcpRestartResult::ConfirmationRequired => {
            unreachable!("restart endpoint supplies explicit running-turn confirmation")
        }
    };
    let servers = tracking.servers;
    let cleanup_deployment = deployment.clone();
    let cleanup_session = session.clone();
    let cleanup_token = restart_token;
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if cleanup_deployment
                .queued_message_service()
                .has_mcp_restart(cleanup_session.id)
            {
                continue;
            }
            let terminal = cleanup_deployment
                .container()
                .mcp_refresh_status(cleanup_session.workspace_id, cleanup_session.id)
                .await
                .ok()
                .flatten()
                .is_some_and(|state| {
                    !matches!(
                        state.status,
                        executors::mcp_refresh::McpRefreshStatus::PendingNextTurn
                            | executors::mcp_refresh::McpRefreshStatus::Busy
                    )
                });
            if terminal
                || cleanup_deployment
                    .container()
                    .mcp_refresh_status(cleanup_session.workspace_id, cleanup_session.id)
                    .await
                    .ok()
                    .flatten()
                    .is_none()
            {
                break;
            }
        }
        let mut active = ACTIVE_MCP_SESSION_RESTARTS
            .lock()
            .expect("MCP session restart lock poisoned");
        if active.get(&cleanup_session.id) == Some(&cleanup_token) {
            active.remove(&cleanup_session.id);
        }
    });
    active_guard.disarm();
    Ok(McpRecoveryResult {
        generation: tracking.generation,
        scope: McpRecoveryScope::Session,
        workspace_id: session.workspace_id,
        session_id: Some(session.id),
        status: McpRecoveryStatus::Accepted,
        disposition,
        requested_at: tracking.requested_at,
        completed_at: None,
        executor,
        servers,
        error: None,
    })
}

async fn restart_mcp_session_route(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
) -> Result<ResponseJson<ApiResponse<McpRecoveryResult>>, ApiError> {
    let result = restart_mcp_session(&session, &deployment).await?;
    Ok(ResponseJson(ApiResponse::success(result)))
}

/// Queue a follow-up message to be executed when the current execution finishes
async fn queue_message(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<QueueMessageRequest>,
) -> Result<ResponseJson<ApiResponse<QueueStatus>>, ApiError> {
    services::services::container::with_session_admission(
        session.id,
        queue_message_admitted(session, deployment, payload),
    )
    .await
}

async fn queue_message_admitted(
    session: Session,
    deployment: DeploymentImpl,
    payload: QueueMessageRequest,
) -> Result<ResponseJson<ApiResponse<QueueStatus>>, ApiError> {
    super::interrupt::ensure_available(session.id)?;
    if !ExecutionProcess::has_running_non_persistent_for_session(&deployment.db().pool, session.id)
        .await?
        && !deployment
            .container()
            .session_turn_unsettled(session.id)
            .await?
        && !deployment
            .queued_message_service()
            .is_workspace_mcp_restart(session.id)
    {
        let _ = super::follow_up(
            Extension(session),
            State(deployment),
            Json(super::CreateFollowUpAttempt {
                prompt: payload.message,
                executor_config: payload.executor_config,
                retry_process_id: None,
                force_when_dirty: None,
                perform_git_reset: None,
            }),
        )
        .await?;
        return Ok(ResponseJson(ApiResponse::success(QueueStatus::Empty)));
    }
    let workspace_restart = deployment
        .queued_message_service()
        .is_workspace_mcp_restart(session.id);
    if !workspace_restart
        && (has_active_mcp_session_restart(session.id)
            || deployment
                .queued_message_service()
                .has_mcp_restart(session.id))
    {
        supersede_mcp_session_restart(session.id, &deployment).await;
    }
    let data = DraftFollowUpData {
        message: payload.message,
        executor_config: payload.executor_config,
    };

    let queued = deployment
        .queued_message_service()
        .queue_message(session.id, data);

    // Publish before activation can await remote I/O: finalization must be
    // able to claim this message if the current turn ends during that wait.
    deployment
        .container()
        .activate_workspace(session.workspace_id)
        .await?;

    deployment
        .track_if_analytics_allowed(
            "follow_up_queued",
            serde_json::json!({
                "session_id": session.id.to_string(),
                "workspace_id": session.workspace_id.to_string(),
            }),
        )
        .await;

    Ok(ResponseJson(ApiResponse::success(QueueStatus::Queued {
        message: queued,
    })))
}

/// Cancel a queued follow-up message
async fn cancel_queued_message(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
) -> Result<ResponseJson<ApiResponse<QueueStatus>>, ApiError> {
    let queue = deployment.queued_message_service();
    let had_restart = queue
        .cancel_deferred_mcp_restart(session.id)
        .map_err(|message| ApiError::Conflict(message.into()))?
        || queue.has_mcp_restart(session.id);
    // Remove the entry before superseding the reservation. Otherwise the
    // synthetic continuation can disappear before cancellation sees its ID.
    queue.cancel_queued(session.id);
    if had_restart || has_active_mcp_session_restart(session.id) {
        supersede_mcp_session_restart(session.id, &deployment).await;
    }

    deployment
        .track_if_analytics_allowed(
            "follow_up_queue_cancelled",
            serde_json::json!({
                "session_id": session.id.to_string(),
                "workspace_id": session.workspace_id.to_string(),
            }),
        )
        .await;

    Ok(ResponseJson(ApiResponse::success(QueueStatus::Empty)))
}

/// Get the current queue status for a session's workspace
async fn get_queue_status(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
) -> Result<ResponseJson<ApiResponse<QueueStatus>>, ApiError> {
    let status = deployment.queued_message_service().get_status(session.id);

    Ok(ResponseJson(ApiResponse::success(status)))
}

pub(super) fn router(deployment: &DeploymentImpl) -> Router<DeploymentImpl> {
    Router::new()
        .route(
            "/",
            get(get_queue_status)
                .post(queue_message)
                .delete(cancel_queued_message),
        )
        .route("/mcp-restart", axum::routing::post(queue_mcp_restart))
        .route("/restart", axum::routing::post(restart_mcp_session_route))
        .layer(from_fn_with_state(
            deployment.clone(),
            load_session_middleware,
        ))
}
