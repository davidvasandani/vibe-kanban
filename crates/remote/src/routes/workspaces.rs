use api_types::{
    DeleteWorkspaceRequest, ListIssueWorkspacesResponse, UpdateWorkspaceRequest, Workspace,
};
use axum::{
    Json, Router,
    extract::{Extension, Path, State},
    http::StatusCode,
    routing::{delete, get, head, post},
};
use serde::Deserialize;
use tracing::instrument;
use uuid::Uuid;

use super::{
    error::{ErrorResponse, db_error},
    organization_members::{ensure_issue_access, ensure_project_access},
};
use crate::{
    AppState,
    auth::RequestContext,
    db::{
        issues::IssueRepository,
        workspaces::{CreateWorkspaceParams, WorkspaceRepository},
    },
};

#[derive(Debug, Deserialize)]
struct CreateWorkspaceRequest {
    pub project_id: Uuid,
    pub local_workspace_id: Option<Uuid>,
    pub issue_id: Option<Uuid>,
    pub name: Option<String>,
    pub archived: Option<bool>,
    pub files_changed: Option<i32>,
    pub lines_added: Option<i32>,
    pub lines_removed: Option<i32>,
}

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/workspaces",
            post(create_workspace)
                .patch(update_workspace)
                .delete(delete_workspace),
        )
        .route("/workspaces/{workspace_id}", delete(unlink_workspace))
        .route(
            "/workspaces/by-local-id/{local_workspace_id}/archive-intent",
            get(get_archive_intent),
        )
        .route(
            "/workspaces/{local_workspace_id}/sync_issue_status_from_local_merge",
            post(sync_issue_status_from_local_merge),
        )
        .route(
            "/workspaces/by-local-id/{local_workspace_id}",
            get(get_workspace_by_local_id),
        )
        .route(
            "/workspaces/by-issue/{issue_id}",
            get(list_workspaces_by_issue),
        )
        .route(
            "/workspaces/exists/{local_workspace_id}",
            head(workspace_exists),
        )
}

#[instrument(
    name = "workspaces.create_workspace",
    skip(state, ctx, payload),
    fields(project_id = %payload.project_id, user_id = %ctx.user.id)
)]
async fn create_workspace(
    State(state): State<AppState>,
    Extension(ctx): Extension<RequestContext>,
    Json(payload): Json<CreateWorkspaceRequest>,
) -> Result<Json<Workspace>, ErrorResponse> {
    ensure_project_access(state.pool(), ctx.user.id, payload.project_id).await?;

    let workspace = WorkspaceRepository::create(
        state.pool(),
        CreateWorkspaceParams {
            project_id: payload.project_id,
            owner_user_id: ctx.user.id,
            local_workspace_id: payload.local_workspace_id,
            issue_id: payload.issue_id,
            name: payload.name,
            archived: payload.archived,
            files_changed: payload.files_changed,
            lines_added: payload.lines_added,
            lines_removed: payload.lines_removed,
        },
    )
    .await
    .map_err(|error| {
        tracing::error!(?error, "failed to create workspace");
        db_error(error, "failed to create workspace")
    })?;

    if let Some(issue_id) = payload.issue_id {
        if let Err(error) =
            IssueRepository::sync_issue_from_workspace_created(state.pool(), issue_id, ctx.user.id)
                .await
        {
            tracing::warn!(?error, "failed to sync issue from workspace creation");
        }

        if let Some(analytics) = state.analytics() {
            analytics.track(
                ctx.user.id,
                "workspace_created_from_issue",
                serde_json::json!({
                    "workspace_id": workspace.id,
                    "project_id": workspace.project_id,
                    "issue_id": issue_id,
                }),
            );
        }
    }

    Ok(Json(workspace))
}

#[instrument(
    name = "workspaces.update_workspace",
    skip(state, ctx, payload),
    fields(local_workspace_id = %payload.local_workspace_id, user_id = %ctx.user.id)
)]
async fn update_workspace(
    State(state): State<AppState>,
    Extension(ctx): Extension<RequestContext>,
    Json(payload): Json<UpdateWorkspaceRequest>,
) -> Result<Json<Workspace>, ErrorResponse> {
    let workspace = WorkspaceRepository::find_by_local_id(state.pool(), payload.local_workspace_id)
        .await
        .map_err(|error| {
            tracing::error!(?error, local_workspace_id = %payload.local_workspace_id, "failed to find workspace");
            ErrorResponse::new(StatusCode::INTERNAL_SERVER_ERROR, "failed to find workspace")
        })?
        .ok_or_else(|| ErrorResponse::new(StatusCode::NOT_FOUND, "workspace not found"))?;

    ensure_project_access(state.pool(), ctx.user.id, workspace.project_id).await?;

    let updated = WorkspaceRepository::update(
        state.pool(),
        workspace.id,
        payload.name,
        payload.archived,
        payload.files_changed,
        payload.lines_added,
        payload.lines_removed,
    )
    .await
    .map_err(|error| {
        tracing::error!(?error, "failed to update workspace");
        ErrorResponse::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to update workspace",
        )
    })?;

    Ok(Json(updated))
}

#[instrument(
    name = "workspaces.sync_issue_status_from_local_merge",
    skip(state, ctx),
    fields(local_workspace_id = %local_workspace_id, user_id = %ctx.user.id)
)]
async fn sync_issue_status_from_local_merge(
    State(state): State<AppState>,
    Extension(ctx): Extension<RequestContext>,
    Path(local_workspace_id): Path<Uuid>,
) -> Result<StatusCode, ErrorResponse> {
    let workspace = WorkspaceRepository::find_by_local_id(state.pool(), local_workspace_id)
        .await
        .map_err(|error| {
            tracing::error!(?error, local_workspace_id = %local_workspace_id, "failed to find workspace");
            ErrorResponse::new(StatusCode::INTERNAL_SERVER_ERROR, "failed to find workspace")
        })?
        .ok_or_else(|| ErrorResponse::new(StatusCode::NOT_FOUND, "workspace not found"))?;

    ensure_project_access(state.pool(), ctx.user.id, workspace.project_id).await?;

    let Some(issue_id) = workspace.issue_id else {
        return Ok(StatusCode::NO_CONTENT);
    };

    // A transaction, so the issue lock taken by the merge rule holds until
    // the status write commits (a concurrent cancel cannot slip between).
    let mut tx = state.pool().begin().await.map_err(|error| {
        tracing::error!(?error, "failed to begin transaction");
        ErrorResponse::new(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
    })?;

    IssueRepository::sync_status_from_local_workspace_merge(&mut tx, issue_id)
        .await
        .map_err(|error| {
            tracing::error!(?error, issue_id = %issue_id, "failed to sync issue status");
            ErrorResponse::new(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
        })?;

    tx.commit().await.map_err(|error| {
        tracing::error!(?error, "failed to commit transaction");
        ErrorResponse::new(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
    })?;

    Ok(StatusCode::NO_CONTENT)
}

#[instrument(
    name = "workspaces.delete_workspace",
    skip(state, ctx, payload),
    fields(local_workspace_id = %payload.local_workspace_id, user_id = %ctx.user.id)
)]
async fn delete_workspace(
    State(state): State<AppState>,
    Extension(ctx): Extension<RequestContext>,
    Json(payload): Json<DeleteWorkspaceRequest>,
) -> Result<StatusCode, ErrorResponse> {
    let workspace = WorkspaceRepository::find_by_local_id(state.pool(), payload.local_workspace_id)
        .await
        .map_err(|error| {
            tracing::error!(?error, "failed to find workspace");
            ErrorResponse::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to find workspace",
            )
        })?
        .ok_or_else(|| ErrorResponse::new(StatusCode::NOT_FOUND, "workspace not found"))?;

    ensure_project_access(state.pool(), ctx.user.id, workspace.project_id).await?;

    WorkspaceRepository::delete_by_local_id(state.pool(), payload.local_workspace_id)
        .await
        .map_err(|error| {
            tracing::error!(?error, "failed to delete workspace");
            ErrorResponse::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to delete workspace",
            )
        })?;

    Ok(StatusCode::NO_CONTENT)
}

#[instrument(
    name = "workspaces.unlink_workspace",
    skip(state, ctx),
    fields(workspace_id = %workspace_id, user_id = %ctx.user.id)
)]
async fn unlink_workspace(
    State(state): State<AppState>,
    Extension(ctx): Extension<RequestContext>,
    Path(workspace_id): Path<Uuid>,
) -> Result<StatusCode, ErrorResponse> {
    let workspace = WorkspaceRepository::find_by_id(state.pool(), workspace_id)
        .await
        .map_err(|error| {
            tracing::error!(?error, "failed to find workspace");
            ErrorResponse::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to find workspace",
            )
        })?
        .ok_or_else(|| ErrorResponse::new(StatusCode::NOT_FOUND, "workspace not found"))?;

    ensure_project_access(state.pool(), ctx.user.id, workspace.project_id).await?;

    WorkspaceRepository::delete(state.pool(), workspace_id)
        .await
        .map_err(|error| {
            tracing::error!(?error, "failed to delete workspace");
            ErrorResponse::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to delete workspace",
            )
        })?;

    Ok(StatusCode::NO_CONTENT)
}

#[instrument(
    name = "workspaces.get_workspace_by_local_id",
    skip(state, ctx),
    fields(local_workspace_id = %local_workspace_id, user_id = %ctx.user.id)
)]
async fn get_workspace_by_local_id(
    State(state): State<AppState>,
    Extension(ctx): Extension<RequestContext>,
    Path(local_workspace_id): Path<Uuid>,
) -> Result<Json<Workspace>, ErrorResponse> {
    let workspace = WorkspaceRepository::find_by_local_id(state.pool(), local_workspace_id)
        .await
        .map_err(|error| {
            tracing::error!(?error, "failed to find workspace");
            ErrorResponse::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to find workspace",
            )
        })?
        .ok_or_else(|| ErrorResponse::new(StatusCode::NOT_FOUND, "workspace not found"))?;

    ensure_project_access(state.pool(), ctx.user.id, workspace.project_id).await?;

    Ok(Json(workspace))
}

/// Workspaces linked to an issue, for routing issue comments to sessions.
/// Read-only; gated by issue access like the comments it routes.
#[instrument(
    name = "workspaces.list_workspaces_by_issue",
    skip(state, ctx),
    fields(issue_id = %issue_id, user_id = %ctx.user.id)
)]
async fn list_workspaces_by_issue(
    State(state): State<AppState>,
    Extension(ctx): Extension<RequestContext>,
    Path(issue_id): Path<Uuid>,
) -> Result<Json<ListIssueWorkspacesResponse>, ErrorResponse> {
    ensure_issue_access(state.pool(), ctx.user.id, issue_id).await?;

    let failed = |error| {
        tracing::error!(?error, %issue_id, "failed to list issue workspaces");
        ErrorResponse::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to list workspaces linked to issue",
        )
    };
    let workspaces = WorkspaceRepository::list_active_by_issue_id(state.pool(), issue_id)
        .await
        .map_err(failed)?;
    let total = WorkspaceRepository::count_by_issue_id(state.pool(), issue_id)
        .await
        .map_err(failed)?;
    let archived_count = (total - workspaces.len() as i64).max(0);

    Ok(Json(ListIssueWorkspacesResponse {
        workspaces,
        archived_count,
    }))
}

#[instrument(
    name = "workspaces.workspace_exists",
    skip(state, _ctx),
    fields(local_workspace_id = %local_workspace_id)
)]
async fn workspace_exists(
    State(state): State<AppState>,
    Extension(_ctx): Extension<RequestContext>,
    Path(local_workspace_id): Path<Uuid>,
) -> Result<StatusCode, ErrorResponse> {
    let exists = WorkspaceRepository::exists_by_local_id(state.pool(), local_workspace_id)
        .await
        .map_err(|error| {
            tracing::error!(?error, "failed to check workspace existence");
            ErrorResponse::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to check workspace",
            )
        })?;

    if exists {
        Ok(StatusCode::OK)
    } else {
        Err(ErrorResponse::new(
            StatusCode::NOT_FOUND,
            "workspace not found",
        ))
    }
}

/// Read stable archive provenance under the same project authorization as the workspace.
async fn get_archive_intent(
    State(state): State<AppState>,
    Extension(ctx): Extension<RequestContext>,
    Path(local_workspace_id): Path<Uuid>,
) -> Result<Json<Option<serde_json::Value>>, ErrorResponse> {
    let workspace = WorkspaceRepository::find_by_local_id(state.pool(), local_workspace_id)
        .await
        .map_err(|e| db_error(e, "failed to find workspace"))?
        .ok_or_else(|| ErrorResponse::new(StatusCode::NOT_FOUND, "workspace not found"))?;
    ensure_project_access(state.pool(), ctx.user.id, workspace.project_id).await?;
    let event: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('trigger_key', e.trigger_key, 'rule', e.rule, 'triggered_at', e.triggered_at) FROM workspace_archive_events e JOIN workspaces w ON w.id = e.workspace_id WHERE w.id = $1 AND w.archived")
        .bind(workspace.id).fetch_optional(state.pool()).await
        .map_err(|e| db_error(e, "failed to read archive intent"))?;
    Ok(Json(event))
}
