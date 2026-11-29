use api_types::{CreateIssueCommentRequest, CreateIssueRequest};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, State},
    routing::post,
};
use chrono::{DateTime, Utc};
use db::models::{
    repo::Repo,
    requests::{CreateAndStartWorkspaceRequest, LinkedIssueInfo, WorkspaceRepoInput},
    workspace::{Workspace, WorkspaceCreationStatus, WorkspaceError},
};
use deployment::Deployment;
use executors::profile::ExecutorConfig;
use serde::{Deserialize, Serialize};
use services::services::remote_client::RemoteClientError;
use ts_rs::TS;
use utils::response::ApiResponse;
use uuid::Uuid;

use crate::{
    DeploymentImpl,
    error::ApiError,
    error_remediation::{compose_block, resolve_variant},
    routes::workspaces::{create::start_workspace_with_id, links},
};

pub fn router() -> Router<DeploymentImpl> {
    Router::new()
        .route("/force-refresh", post(report))
        .layer(DefaultBodyLimit::max(2048))
}

#[derive(Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ForceRefreshView {
    Project,
    Issue,
    Workspace,
    Settings,
    Other,
}

#[derive(Deserialize, Serialize, TS)]
#[serde(deny_unknown_fields)]
pub struct ForceRefreshIncident {
    id: Uuid,
    captured_at: DateTime<Utc>,
    view: ForceRefreshView,
    context_id: Option<Uuid>,
    build: Option<String>,
    online: bool,
    mobile: bool,
    standalone: bool,
    uptime_seconds: u32,
    server_connected: bool,
    local_offset_minutes: i16,
}

#[derive(Serialize, TS)]
pub struct ForceRefreshReceipt {
    issue: String,
    workspace_linked: bool,
}

async fn report(
    State(deployment): State<DeploymentImpl>,
    Json(incident): Json<ForceRefreshIncident>,
) -> Result<Json<ApiResponse<ForceRefreshReceipt>>, ApiError> {
    if std::env::var("VK_FORCE_REFRESH_INVESTIGATIONS").as_deref() != Ok("1") {
        return Err(ApiError::Forbidden(
            "The host administrator has not enabled refresh investigations".into(),
        ));
    }
    if let Some(build) = incident.build.as_deref()
        && (!(7..=40).contains(&build.len()) || !build.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err("Invalid browser build revision".into());
    }
    // Delivery continues if navigation or a transient network failure closes the request.
    let receipt = tokio::spawn(deliver(deployment, incident))
        .await
        .map_err(|_| ApiError::BadGateway("Refresh reporting was interrupted".into()))??;
    Ok(Json(ApiResponse::success(receipt)))
}

async fn deliver(
    deployment: DeploymentImpl,
    incident: ForceRefreshIncident,
) -> Result<ForceRefreshReceipt, ApiError> {
    // A concurrent retry must observe the completed remote link before deciding to create it.
    static LOCKS: [tokio::sync::Mutex<()>; 32] = [const { tokio::sync::Mutex::const_new(()) }; 32];
    let _guard = LOCKS[usize::from(incident.id.as_bytes()[0]) % LOCKS.len()]
        .lock()
        .await;
    let client = deployment.remote_client()?;
    let pool = &deployment.db().pool;
    let (workspace_id, accepted, linked) = reserve_workspace(pool, incident.id).await?;
    if accepted || linked {
        let issue = client.get_issue(incident.id).await?;
        validate_issue_marker(&issue.extension_metadata, incident.id)
            .map_err(ApiError::Conflict)?;
        let mut workspace_linked = linked;
        if let Some(workspace) = Workspace::find_by_id(pool, workspace_id).await? {
            if workspace.creation_status == WorkspaceCreationStatus::Failed {
                record_setup_failure(&deployment, workspace.id).await;
            }
            if !linked {
                link_investigation(&deployment, workspace, issue.project_id, issue.id).await?;
                workspace_linked = true;
            }
        }
        return Ok(ForceRefreshReceipt {
            issue: issue.simple_id,
            workspace_linked,
        });
    }
    let config = deployment
        .config()
        .read()
        .await
        .auto_error_remediation
        .clone();
    let project_id = if let Some(id) = config.project_id {
        id
    } else {
        let mut matches = Vec::new();
        for org in client.list_organizations().await?.organizations {
            for project in client.list_remote_projects(org.id).await?.projects {
                if project.name.eq_ignore_ascii_case("Vibe Kanban") {
                    matches.push(project.id);
                }
            }
        }
        match matches.as_slice() {
            [id] => *id,
            _ => {
                return Err(
                    "Set the Vibe Kanban maintenance project in remediation settings".into(),
                );
            }
        }
    };
    let repositories = if config.repo_ids.is_empty() {
        let mut matches = Repo::list_all(pool)
            .await?
            .into_iter()
            .filter(|r| r.name.eq_ignore_ascii_case("vibe-kanban"));
        match (matches.next(), matches.next()) {
            (Some(repo), None) => vec![repo],
            _ => {
                return Err(
                    "Set the Vibe Kanban service repository in remediation settings".into(),
                );
            }
        }
    } else {
        Repo::find_by_ids(pool, &config.repo_ids).await?
    };
    if repositories.is_empty()
        || (!config.repo_ids.is_empty() && repositories.len() != config.repo_ids.len())
    {
        return Err("A configured remediation repository is unavailable".into());
    }

    let marker = serde_json::json!({"force_refresh_incident": incident.id});
    let title = "Investigate a forced browser refresh";
    let pipeline = compose_block(&config.pipeline_ids, &config.merge_stage_ids)
        .map_err(ApiError::BadRequest)?;
    let prompt = format!(
        "Investigate and fix the VK condition that required the user to force-refresh. Correlate the incident time and view with connection and request logs. Verify the underlying fix.\n\nBrowser observations\n\n```json\n{}\n```\n\n{pipeline}",
        serde_json::to_string_pretty(&incident).expect("typed incident serializes")
    );
    let issue = match client.get_issue(incident.id).await {
        Ok(issue) => issue,
        Err(RemoteClientError::Http { status: 404, .. }) => {
            let status_id = client
                .list_project_statuses(project_id)
                .await?
                .project_statuses
                .into_iter()
                .filter(|s| !s.hidden)
                .min_by_key(|s| s.sort_order)
                .ok_or("No visible status for the maintenance project")?
                .id;
            client
                .create_issue(&CreateIssueRequest {
                    id: Some(incident.id),
                    project_id,
                    status_id,
                    title: title.into(),
                    description: Some(prompt.clone()),
                    priority: None,
                    start_date: None,
                    target_date: None,
                    completed_at: None,
                    sort_order: 0.0,
                    parent_issue_id: None,
                    parent_issue_sort_order: None,
                    extension_metadata: marker.clone(),
                })
                .await?
                .data
        }
        Err(err) => return Err(err.into()),
    };
    validate_issue_marker(&issue.extension_metadata, incident.id).map_err(ApiError::Conflict)?;
    if issue.project_id != project_id {
        return Err("Refresh incident ID belongs to another issue".into());
    }
    let workspace = {
        let (variant, _) = resolve_variant(&config);
        let started = async {
            let mut repos = Vec::with_capacity(repositories.len());
            for repo in repositories {
                let branches = deployment.git().get_all_branches(&repo.path)?;
                let target = match repo.default_target_branch.as_deref() {
                    Some(name) => branches
                        .iter()
                        .find(|branch| branch.name == name)
                        .ok_or("The configured investigation branch does not exist")?,
                    None => ["origin/main", "origin/master", "main", "master"]
                        .into_iter()
                        .find_map(|name| branches.iter().find(|branch| branch.name == name))
                        .ok_or("Set an explicit target branch for the investigation repository")?,
                };
                repos.push(WorkspaceRepoInput {
                    repo_id: repo.id,
                    target_branch: target.name.clone(),
                });
            }
            start_workspace_with_id(
                deployment.clone(),
                CreateAndStartWorkspaceRequest {
                    parent_session_id: None,
                    name: Some(title.into()),
                    repos,
                    linked_issue: Some(LinkedIssueInfo {
                        remote_project_id: project_id,
                        issue_id: issue.id,
                    }),
                    executor_config: ExecutorConfig {
                        executor: config.executor,
                        variant,
                        model_id: config.model_id,
                        agent_id: None,
                        reasoning_id: None,
                        permission_policy: None,
                    },
                    prompt,
                    attachment_ids: None,
                    run_on_coordinator: false,
                    requested_worker_node_id: None,
                },
                workspace_id,
            )
            .await
        }
        .await;
        match started {
            Ok(result) => result.0.into_data().map(|data| data.workspace),
            Err(ApiError::Workspace(WorkspaceError::Database(error)))
                if error
                    .as_database_error()
                    .is_some_and(|err| err.message() == "force_refresh_launch_budget") =>
            {
                return Err(launch_budget_error());
            }
            Err(error) if !matches!(error, ApiError::BadRequest(_) | ApiError::GitService(_)) => {
                return Err(error);
            }
            Err(error) => {
                tracing::warn!(%error, issue_id = %issue.id, "Refresh investigation workspace was not accepted");
                // The failure receipt names the issue, so the user can recover from it.
                // A stable comment ID prevents repeated delivery from adding the same note.
                if let Err(comment_error) = client.create_issue_comment(&CreateIssueCommentRequest {
                    id: Some(incident.id),
                    issue_id: issue.id,
                    message: "VK filed this refresh report, but could not queue the investigation workspace. Check repository and executor settings, then start a workspace from this issue.".into(),
                    parent_id: None,
                }).await {
                    tracing::warn!(%comment_error, issue_id = %issue.id, "Could not record workspace start failure");
                }
                None
            }
        }
    };
    let workspace_linked = if let Some(workspace) = workspace {
        link_investigation(&deployment, workspace, project_id, issue.id).await?;
        true
    } else {
        false
    };
    Ok(ForceRefreshReceipt {
        issue: issue.simple_id,
        workspace_linked,
    })
}

fn validate_issue_marker(metadata: &serde_json::Value, incident_id: Uuid) -> Result<(), String> {
    if metadata.get("force_refresh_incident") == Some(&serde_json::json!(incident_id)) {
        Ok(())
    } else {
        Err("Refresh incident ID belongs to another issue".into())
    }
}

async fn link_investigation(
    deployment: &DeploymentImpl,
    workspace: Workspace,
    project_id: Uuid,
    issue_id: Uuid,
) -> Result<(), ApiError> {
    let client = deployment.remote_client()?;
    match client.get_workspace_by_local_id(workspace.id).await {
        Ok(remote) if remote.issue_id == Some(issue_id) && remote.project_id == project_id => {}
        Ok(_) => {
            return Err(ApiError::Conflict(
                "Workspace is already linked to another issue".into(),
            ));
        }
        Err(RemoteClientError::Http { status: 404, .. }) => {
            let _ = links::link_workspace(
                Extension(workspace),
                State(deployment.clone()),
                Json(links::LinkWorkspaceRequest {
                    project_id,
                    issue_id,
                }),
            )
            .await?;
        }
        Err(err) => return Err(err.into()),
    }
    sqlx::query("UPDATE force_refresh_launches SET linked = 1 WHERE incident_id = ?")
        .bind(issue_id)
        .execute(&deployment.db().pool)
        .await?;
    Ok(())
}

pub(crate) async fn record_setup_failure(deployment: &DeploymentImpl, workspace_id: Uuid) {
    let result = async {
        let incident_id: Option<Uuid> =
            sqlx::query_scalar("SELECT incident_id FROM force_refresh_launches WHERE workspace_id = ?")
                .bind(workspace_id)
                .fetch_optional(&deployment.db().pool)
                .await?;
        if let Some(issue_id) = incident_id {
            let client = deployment.remote_client()?;
            let issue = client.get_issue(issue_id).await?;
            validate_issue_marker(&issue.extension_metadata, issue_id).map_err(ApiError::Conflict)?;
            client.create_issue_comment(&CreateIssueCommentRequest {
                id: Some(issue_id),
                issue_id,
                message: "VK queued the refresh investigation, but workspace setup failed. Open the workspace for the setup error, then start a new workspace from this issue when the cause is resolved.".into(),
                parent_id: None,
            }).await?;
        }
        Ok::<_, ApiError>(())
    }.await;
    if let Err(error) = result {
        tracing::warn!(%error, %workspace_id, "Could not record refresh investigation setup failure");
    }
}

fn launch_budget_error() -> ApiError {
    ApiError::TooManyRequests("Refresh investigation budget reached. Retry in one hour.".into())
}

async fn reserve_workspace(
    pool: &sqlx::SqlitePool,
    incident_id: Uuid,
) -> Result<(Uuid, bool, bool), ApiError> {
    sqlx::query_as(
        "INSERT INTO force_refresh_launches (incident_id, workspace_id)
         SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM force_refresh_launches WHERE incident_id = ?1)
             OR (SELECT COUNT(*) FROM force_refresh_launches WHERE created_at > datetime('now', '-1 hour')) < 20
         ON CONFLICT (incident_id) DO UPDATE SET incident_id = excluded.incident_id
         RETURNING workspace_id, accepted, linked",
    )
    .bind(incident_id)
    .bind(Uuid::new_v4())
    .fetch_optional(pool)
    .await?
    .ok_or_else(launch_budget_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn launch_pool() -> sqlx::SqlitePool {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE workspaces (id BLOB PRIMARY KEY)")
            .execute(&pool)
            .await
            .unwrap();
        for migration in [
            include_str!("../../../db/migrations/20261129000000_force_refresh_launches.sql"),
            include_str!("../../../db/migrations/20261129000001_force_refresh_launch_budget.sql"),
        ] {
            sqlx::raw_sql(migration).execute(&pool).await.unwrap();
        }
        pool
    }

    #[tokio::test]
    async fn an_old_unaccepted_reservation_still_needs_launch_budget() {
        let pool = launch_pool().await;
        let incident = Uuid::new_v4();
        let (reserved, _, _) = reserve_workspace(&pool, incident).await.unwrap();
        sqlx::query("UPDATE force_refresh_launches SET created_at = datetime('now', '-2 hours')")
            .execute(&pool)
            .await
            .unwrap();

        for _ in 0..20 {
            let (id, _, _) = reserve_workspace(&pool, Uuid::new_v4()).await.unwrap();
            sqlx::query("INSERT INTO workspaces VALUES (?)")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
        let error = sqlx::query("INSERT INTO workspaces VALUES (?)")
            .bind(reserved)
            .execute(&pool)
            .await
            .unwrap_err();
        assert_eq!(
            error.as_database_error().unwrap().message(),
            "force_refresh_launch_budget"
        );
        assert_eq!(
            reserve_workspace(&pool, incident).await.unwrap(),
            (reserved, false, false)
        );

        sqlx::query("UPDATE force_refresh_launches SET accepted_at = datetime('now', '-2 hours')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO workspaces VALUES (?)")
            .bind(reserved)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            reserve_workspace(&pool, incident).await.unwrap(),
            (reserved, true, false)
        );
    }

    #[tokio::test]
    async fn duplicate_deliveries_reserve_one_workspace() {
        let pool = launch_pool().await;
        let incident = Uuid::new_v4();
        let (first, retry) = tokio::join!(
            reserve_workspace(&pool, incident),
            reserve_workspace(&pool, incident)
        );
        let first = first.unwrap();
        assert_eq!(retry.unwrap(), first);
        assert!(!first.1);
        sqlx::query("INSERT INTO workspaces (id) VALUES (?)")
            .bind(first.0)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM workspaces")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            reserve_workspace(&pool, incident).await.unwrap(),
            (first.0, true, false)
        );
        sqlx::query("UPDATE force_refresh_launches SET linked = 1 WHERE incident_id = ?")
            .bind(incident)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            reserve_workspace(&pool, incident).await.unwrap(),
            (first.0, true, true)
        );
        for _ in 1..20 {
            assert_ne!(
                reserve_workspace(&pool, Uuid::new_v4()).await.unwrap().0,
                first.0
            );
        }
        assert!(matches!(
            reserve_workspace(&pool, Uuid::new_v4()).await,
            Err(ApiError::TooManyRequests(_))
        ));
        assert_eq!(
            reserve_workspace(&pool, incident).await.unwrap(),
            (first.0, true, true)
        );
    }
}
