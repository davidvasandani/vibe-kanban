use api_types::CreateWorkspaceRequest;
use axum::{
    Extension, Json, Router,
    extract::{Path as AxumPath, State},
    middleware::from_fn_with_state,
    response::Json as ResponseJson,
    routing::{delete, post},
};
use db::models::workspace::Workspace;
use deployment::Deployment;
use serde::Deserialize;
use services::services::{diff_stream, remote_client::RemoteClientError};
use utils::response::ApiResponse;
use uuid::Uuid;

use crate::{DeploymentImpl, error::ApiError, middleware::load_workspace_middleware};

#[derive(Debug, Deserialize)]
pub struct LinkWorkspaceRequest {
    pub project_id: Uuid,
    pub issue_id: Uuid,
}

pub async fn link_workspace(
    Extension(workspace): Extension<Workspace>,
    State(deployment): State<DeploymentImpl>,
    Json(payload): Json<LinkWorkspaceRequest>,
) -> Result<ResponseJson<ApiResponse<()>>, ApiError> {
    let client = deployment.remote_client()?;

    // Pending before the remote workspace exists, so a crash between the two
    // steps still re-registers on restart; reset again once it does exist.
    super::pr::register_with_monitor(&deployment, workspace.id, false).await;

    let stats =
        diff_stream::compute_diff_stats(&deployment.db().pool, deployment.git(), &workspace).await;

    client
        .create_workspace(CreateWorkspaceRequest {
            project_id: payload.project_id,
            local_workspace_id: workspace.id,
            issue_id: payload.issue_id,
            name: workspace.name.clone(),
            archived: Some(workspace.archived),
            files_changed: stats.as_ref().map(|s| s.files_changed as i32),
            lines_added: stats.as_ref().map(|s| s.lines_added as i32),
            lines_removed: stats.as_ref().map(|s| s.lines_removed as i32),
        })
        .await?;

    // Mirror the link locally so org env var resolution on the spawn path can
    // find the remote project without a remote round-trip.
    if let Err(e) = Workspace::set_remote_project_id(
        &deployment.db().pool,
        workspace.id,
        Some(payload.project_id),
    )
    .await
    {
        tracing::warn!(
            "Failed to record remote project {} on workspace {}: {}",
            payload.project_id,
            workspace.id,
            e
        );
    }

    // Linking (or relinking) re-registers every PR row on the new issue, even
    // rows already synced. The monitor does the sending.
    super::pr::register_with_monitor(&deployment, workspace.id, true).await;

    Ok(ResponseJson(ApiResponse::success(())))
}

pub async fn unlink_workspace(
    AxumPath(workspace_id): AxumPath<uuid::Uuid>,
    State(deployment): State<DeploymentImpl>,
) -> Result<ResponseJson<ApiResponse<()>>, ApiError> {
    let client = deployment.remote_client()?;

    let result = match client.delete_workspace(workspace_id).await {
        Ok(()) => Ok(ResponseJson(ApiResponse::success(()))),
        Err(RemoteClientError::Http { status: 404, .. }) => {
            Ok(ResponseJson(ApiResponse::success(())))
        }
        Err(e) => Err(e.into()),
    };

    if result.is_ok()
        && let Err(e) =
            Workspace::set_remote_project_id(&deployment.db().pool, workspace_id, None).await
    {
        tracing::warn!(
            "Failed to clear remote project on workspace {}: {}",
            workspace_id,
            e
        );
    }

    result
}

pub fn router(deployment: &DeploymentImpl) -> Router<DeploymentImpl> {
    let post_router = Router::new()
        .route("/", post(link_workspace))
        .layer(from_fn_with_state(
            deployment.clone(),
            load_workspace_middleware,
        ));

    let delete_router = Router::new().route("/", delete(unlink_workspace));

    post_router.merge(delete_router)
}
