use std::collections::HashMap;

use axum::{Json, extract::State, response::Json as ResponseJson};
use chrono::{DateTime, Duration, Utc};
use db::models::{
    coding_agent_turn::CodingAgentTurn,
    execution_process::{ExecutionProcess, ExecutionProcessStatus},
    merge::MergeStatus,
    pull_request::PullRequest,
    worker_node::WorkerNode,
    workspace::{Workspace, WorkspacePlacement, WorkspacePlacementState},
};
use deployment::Deployment;
use serde::{Deserialize, Serialize};
use services::services::{
    pr_poll::{idle_after, last_workspace_activity},
    workspace_diff_stats::{WORKSPACE_DIFF_STATS, refresh_work},
};
use ts_rs::TS;
use utils::response::ApiResponse;
use uuid::Uuid;

use crate::{DeploymentImpl, error::ApiError};

/// Skip bulk `git status` for workspaces whose last real activity is older than this.
/// Filesystem mtime is not used: the worktree poller keeps those timestamps fresh.
fn git_status_idle_after() -> Duration {
    idle_after()
}

/// Request for fetching workspace summaries
#[derive(Debug, Deserialize, Serialize, TS)]
pub struct WorkspaceSummaryRequest {
    pub archived: bool,
}

/// Summary info for a single workspace
#[derive(Debug, Serialize, TS)]
pub struct WorkspaceSummary {
    pub workspace_id: Uuid,
    /// Session ID of the latest execution process
    pub latest_session_id: Option<Uuid>,
    /// Is a tool approval currently pending?
    pub has_pending_approval: bool,
    /// The diff counts below may be out of date: a refresh is queued or running.
    pub stats_stale: bool,
    /// Number of files with changes
    pub files_changed: Option<usize>,
    /// Total lines added across all files
    pub lines_added: Option<usize>,
    /// Total lines removed across all files
    pub lines_removed: Option<usize>,
    /// When the latest execution process completed
    #[ts(optional)]
    pub latest_process_completed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Status of the latest execution process
    pub latest_process_status: Option<ExecutionProcessStatus>,
    /// Is a dev server currently running?
    pub has_running_dev_server: bool,
    /// Is a periodic poller loop currently running (including between ticks)?
    pub has_running_poller: bool,
    /// Does this workspace have unseen coding agent turns?
    pub has_unseen_turns: bool,
    /// PR status for this workspace (if any PR exists)
    pub pr_status: Option<MergeStatus>,
    /// PR number for this workspace (if any PR exists)
    pub pr_number: Option<i64>,
    /// PR URL for this workspace (if any PR exists)
    pub pr_url: Option<String>,
    pub affinity: WorkspaceAffinitySummary,
}

#[derive(Debug, Clone, Serialize, TS)]
pub struct WorkspaceAffinitySummary {
    pub kind: WorkspaceAffinityKind,
    pub placement_state: WorkspacePlacementState,
    pub worker_node_id: Option<Uuid>,
    pub worker_hostname: Option<String>,
    pub requested_worker_node_id: Option<Uuid>,
    pub requested_worker_hostname: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[ts(use_ts_enum)]
pub enum WorkspaceAffinityKind {
    Local,
    Automatic,
    Worker,
    Unassigned,
}

fn affinity_kind(placement: Option<&WorkspacePlacement>) -> WorkspaceAffinityKind {
    let Some(placement) = placement else {
        return WorkspaceAffinityKind::Local;
    };
    if placement.placement_state == WorkspacePlacementState::Local {
        WorkspaceAffinityKind::Local
    } else if placement.requested_worker_node_id.is_some() {
        WorkspaceAffinityKind::Worker
    } else if placement.worker_node_id.is_some() {
        WorkspaceAffinityKind::Automatic
    } else {
        WorkspaceAffinityKind::Unassigned
    }
}

/// Response containing summaries for requested workspaces
#[derive(Debug, Serialize, TS)]
pub struct WorkspaceSummaryResponse {
    pub summaries: Vec<WorkspaceSummary>,
}

#[derive(Debug, Clone, Default, Serialize, TS)]
pub struct DiffStats {
    pub files_changed: usize,
    pub lines_added: usize,
    pub lines_removed: usize,
}

fn should_skip_idle_git_status(last_activity: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now.signed_duration_since(last_activity) > git_status_idle_after()
}

/// Fetch summary information for workspaces filtered by archived status.
/// This endpoint returns data that cannot be efficiently included in the streaming endpoint.
#[axum::debug_handler]
pub async fn get_workspace_summaries(
    State(deployment): State<DeploymentImpl>,
    Json(request): Json<WorkspaceSummaryRequest>,
) -> Result<ResponseJson<ApiResponse<WorkspaceSummaryResponse>>, ApiError> {
    let pool = &deployment.db().pool;
    let archived = request.archived;

    // 1. Fetch all workspaces with the given archived status
    let workspaces: Vec<Workspace> = Workspace::find_all_with_status(pool, Some(archived), None)
        .await?
        .into_iter()
        .map(|ws| ws.workspace)
        .collect();

    if workspaces.is_empty() {
        return Ok(ResponseJson(ApiResponse::success(
            WorkspaceSummaryResponse { summaries: vec![] },
        )));
    }

    // 2. Fetch latest process info for workspaces with this archived status
    let latest_processes = ExecutionProcess::find_latest_for_workspaces(pool, archived).await?;

    // 3. Check which workspaces have running dev servers
    let dev_server_workspaces =
        ExecutionProcess::find_workspaces_with_running_dev_servers(pool, archived).await?;

    let poller_workspaces =
        ExecutionProcess::find_workspaces_with_running_pollers(pool, archived).await?;

    // 4. Check pending approvals for running processes
    let running_ep_ids: Vec<_> = latest_processes
        .values()
        .filter(|info| info.status == ExecutionProcessStatus::Running)
        .map(|info| info.execution_process_id)
        .collect();
    let pending_approval_eps = deployment
        .approvals()
        .get_pending_execution_process_ids(&running_ep_ids);

    // 5. Check which workspaces have unseen coding agent turns
    let unseen_workspaces = CodingAgentTurn::find_workspaces_with_unseen(pool, archived).await?;

    // 6. Get PR status for each workspace
    let pr_statuses = PullRequest::get_latest_for_workspaces(pool, archived).await?;

    // 7. Resolve placement for every row with two bulk reads (never N+1).
    let placements: HashMap<Uuid, WorkspacePlacement> =
        WorkspacePlacement::find_all_by_archived(pool, archived)
            .await?
            .into_iter()
            .map(|placement| (placement.workspace_id, placement))
            .collect();
    let worker_hostnames: HashMap<Uuid, String> = WorkerNode::fetch_all(pool)
        .await?
        .into_iter()
        .map(|worker| (worker.id, worker.hostname))
        .collect();

    // 8. Diff stats: never computed in this request. Each workspace reads the
    // process-wide cache (last known stats plus a stale flag) and the policy in
    // `workspace_diff_stats::decide` queues any refresh on the bounded
    // background queue. Workspaces idle > 14 days or without a container are
    // not refreshed; a failed or never-run refresh never keeps a row "stale".
    let now = Utc::now();
    let mut diff_stats: HashMap<Uuid, (DiffStats, bool)> = HashMap::new();
    let mut stale_ids: std::collections::HashSet<Uuid> = std::collections::HashSet::new();
    for ws in &workspaces {
        let latest = latest_processes.get(&ws.id);
        let skip_idle =
            should_skip_idle_git_status(last_workspace_activity(ws.updated_at, latest, now), now);
        if ws.container_ref.is_none() || skip_idle {
            continue;
        }
        let running = latest.is_some_and(|info| info.status == ExecutionProcessStatus::Running);
        let snapshot = WORKSPACE_DIFF_STATS.plan_for_request(ws.id, running, || {
            refresh_work(
                deployment.db().pool.clone(),
                deployment.git().clone(),
                ws.clone(),
            )
        });
        if snapshot.stale {
            stale_ids.insert(ws.id);
        }
        if let Some(stats) = snapshot.stats {
            diff_stats.insert(
                ws.id,
                (
                    DiffStats {
                        files_changed: stats.files_changed,
                        lines_added: stats.lines_added,
                        lines_removed: stats.lines_removed,
                    },
                    snapshot.stale,
                ),
            );
        }
    }

    // 9. Assemble response
    let summaries: Vec<WorkspaceSummary> = workspaces
        .iter()
        .map(|ws| {
            let id = ws.id;
            let latest = latest_processes.get(&id);
            let has_pending = latest
                .map(|p| pending_approval_eps.contains(&p.execution_process_id))
                .unwrap_or(false);
            let stats = diff_stats.get(&id).map(|(stats, _)| stats);
            let placement = placements.get(&id);
            let placement_state = placement
                .map(|placement| placement.placement_state)
                .unwrap_or(WorkspacePlacementState::Local);
            let worker_node_id = placement.and_then(|placement| placement.worker_node_id);
            let requested_worker_node_id =
                placement.and_then(|placement| placement.requested_worker_node_id);
            let kind = affinity_kind(placement);

            WorkspaceSummary {
                workspace_id: id,
                latest_session_id: latest.map(|p| p.session_id),
                has_pending_approval: has_pending,
                stats_stale: stale_ids.contains(&id),
                files_changed: stats.map(|s| s.files_changed),
                lines_added: stats.map(|s| s.lines_added),
                lines_removed: stats.map(|s| s.lines_removed),
                latest_process_completed_at: latest.and_then(|p| p.completed_at),
                latest_process_status: latest.map(|p| p.status.clone()),
                has_running_dev_server: dev_server_workspaces.contains(&id),
                has_running_poller: poller_workspaces.contains(&id),
                has_unseen_turns: unseen_workspaces.contains(&id),
                pr_status: pr_statuses.get(&id).map(|pr| pr.pr_status.clone()),
                pr_number: pr_statuses.get(&id).map(|pr| pr.pr_number),
                pr_url: pr_statuses.get(&id).map(|pr| pr.pr_url.clone()),
                affinity: WorkspaceAffinitySummary {
                    kind,
                    placement_state,
                    worker_node_id,
                    worker_hostname: worker_node_id
                        .and_then(|worker_id| worker_hostnames.get(&worker_id).cloned()),
                    requested_worker_node_id,
                    requested_worker_hostname: requested_worker_node_id
                        .and_then(|worker_id| worker_hostnames.get(&worker_id).cloned()),
                },
            }
        })
        .collect();

    Ok(ResponseJson(ApiResponse::success(
        WorkspaceSummaryResponse { summaries },
    )))
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone, Utc};
    use db::models::{
        execution_process::{ExecutionProcessStatus, LatestProcessInfo},
        workspace::{WorkspacePlacement, WorkspacePlacementState},
    };
    use uuid::Uuid;

    use super::{
        WorkspaceAffinityKind, affinity_kind, last_workspace_activity, should_skip_idle_git_status,
    };

    fn placement(
        state: WorkspacePlacementState,
        worker_node_id: Option<Uuid>,
        requested_worker_node_id: Option<Uuid>,
    ) -> WorkspacePlacement {
        WorkspacePlacement {
            workspace_id: Uuid::new_v4(),
            worker_node_id,
            placement_state: state,
            placed_at: None,
            placement_reason: None,
            requested_worker_node_id,
            placement_constraints: None,
        }
    }

    fn latest_process(
        status: ExecutionProcessStatus,
        completed_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> LatestProcessInfo {
        LatestProcessInfo {
            workspace_id: Uuid::new_v4(),
            execution_process_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            status,
            completed_at,
        }
    }

    #[test]
    fn classifies_local_automatic_explicit_and_unassigned_affinity() {
        let worker_id = Uuid::new_v4();
        assert_eq!(affinity_kind(None), WorkspaceAffinityKind::Local);
        assert_eq!(
            affinity_kind(Some(&placement(
                WorkspacePlacementState::Ready,
                Some(worker_id),
                None,
            ))),
            WorkspaceAffinityKind::Automatic
        );
        assert_eq!(
            affinity_kind(Some(&placement(
                WorkspacePlacementState::Ready,
                Some(worker_id),
                Some(worker_id),
            ))),
            WorkspaceAffinityKind::Worker
        );
        assert_eq!(
            affinity_kind(Some(&placement(
                WorkspacePlacementState::Failed,
                None,
                None,
            ))),
            WorkspaceAffinityKind::Unassigned
        );
    }

    #[test]
    fn skips_git_status_when_last_process_completed_over_14_days_ago() {
        let now = Utc.with_ymd_and_hms(2026, 8, 15, 21, 0, 0).unwrap();
        let completed = now - Duration::days(15);
        // Even a recently-touched workspace.updated_at is ignored when a process exists.
        let updated_at = now - Duration::hours(1);
        let latest = latest_process(ExecutionProcessStatus::Completed, Some(completed));
        let last = last_workspace_activity(updated_at, Some(&latest), now);
        assert_eq!(last, completed);
        assert!(should_skip_idle_git_status(last, now));
    }

    #[test]
    fn does_not_skip_git_status_when_last_process_completed_within_14_days() {
        let now = Utc.with_ymd_and_hms(2026, 8, 15, 21, 0, 0).unwrap();
        let completed = now - Duration::days(14);
        let updated_at = now - Duration::days(30);
        let latest = latest_process(ExecutionProcessStatus::Completed, Some(completed));
        let last = last_workspace_activity(updated_at, Some(&latest), now);
        assert!(!should_skip_idle_git_status(last, now));
    }

    #[test]
    fn does_not_skip_git_status_while_latest_process_is_running() {
        let now = Utc.with_ymd_and_hms(2026, 8, 15, 21, 0, 0).unwrap();
        let updated_at = now - Duration::days(40);
        let latest = latest_process(ExecutionProcessStatus::Running, None);
        let last = last_workspace_activity(updated_at, Some(&latest), now);
        assert_eq!(last, now);
        assert!(!should_skip_idle_git_status(last, now));
    }

    #[test]
    fn falls_back_to_workspace_updated_at_when_no_process() {
        let now = Utc.with_ymd_and_hms(2026, 8, 15, 21, 0, 0).unwrap();
        let stale = now - Duration::days(15);
        let recent = now - Duration::days(2);
        assert!(should_skip_idle_git_status(
            last_workspace_activity(stale, None, now),
            now
        ));
        assert!(!should_skip_idle_git_status(
            last_workspace_activity(recent, None, now),
            now
        ));
    }
}
