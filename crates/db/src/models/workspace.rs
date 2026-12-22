use std::collections::HashMap;

use chrono::{DateTime, Utc};
use executors::actions::{ExecutorAction, ExecutorActionType};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool, Type, types::Json};
use thiserror::Error;
use ts_rs::TS;
use uuid::Uuid;

/// Maximum length for auto-generated workspace names (derived from first user prompt)
const WORKSPACE_NAME_MAX_LEN: usize = 60;

use super::{
    execution_process::ExecutorActionField,
    session::Session,
    workspace_repo::{RepoWithTargetBranch, WorkspaceRepo},
};

#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("Workspace not found")]
    WorkspaceNotFound,
    #[error("Validation error: {0}")]
    ValidationError(String),
    #[error("Branch not found: {0}")]
    BranchNotFound(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct ContainerInfo {
    pub workspace_id: Uuid,
}

#[derive(Debug)]
struct WorkspaceContainerRefRow {
    id: Uuid,
    container_ref: String,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize, TS)]
pub struct ArchiveIntent {
    pub workspace_id: Uuid,
    pub trigger_key: String,
    pub rule: String,
    pub triggered_at: DateTime<Utc>,
    pub archived_at: Option<DateTime<Utc>>,
    pub acknowledged: bool,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize, TS)]
pub struct Workspace {
    pub id: Uuid,
    pub task_id: Option<Uuid>,
    pub container_ref: Option<String>,
    pub branch: String,
    pub setup_completed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub archived: bool,
    pub pinned: bool,
    pub name: Option<String>,
    pub worktree_deleted: bool,
    /// Which numbered `## Pipeline` stage the execution agent last reported
    /// itself as starting (1-based), detected from a `VK-PIPELINE-STAGE: N`
    /// marker in the execution's raw log stream. `None` when no coding-agent
    /// execution has reported a stage yet for the current run.
    pub current_pipeline_stage: Option<i64>,
    /// SpecKit feature key: the workspace's branch, captured verbatim at first
    /// SpecKit provisioning. Artifacts live under `specs/<feature_key>/` in the
    /// spec-host repo. Once set it is never re-derived.
    pub speckit_feature_key: Option<String>,
    /// Which repo worktree hosts `specs/` + `.specify/` for this workspace's
    /// SpecKit artifacts. Persisted at first provisioning.
    pub speckit_host_repo_id: Option<Uuid>,
    pub creation_status: WorkspaceCreationStatus,
    pub creation_error: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Type, TS)]
#[sqlx(type_name = "workspace_creation_status", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
#[ts(use_ts_enum)]
pub enum WorkspaceCreationStatus {
    Queued,
    Running,
    Ready,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct WorkspaceWithStatus {
    #[serde(flatten)]
    #[ts(flatten)]
    pub workspace: Workspace,
    pub is_running: bool,
    pub is_errored: bool,
}

impl std::ops::Deref for WorkspaceWithStatus {
    type Target = Workspace;
    fn deref(&self) -> &Self::Target {
        &self.workspace
    }
}

#[derive(Debug, Deserialize, TS)]
pub struct CreateFollowUpAttempt {
    pub prompt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceContext {
    pub workspace: Workspace,
    pub workspace_repos: Vec<RepoWithTargetBranch>,
    pub orchestrator_session_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, TS)]
pub struct CreateWorkspace {
    pub branch: String,
    pub name: Option<String>,
}

/// An affinity claim that is not waiting on a source execution is abandoned
/// once it has not been updated for this long. The affinity route expires
/// such claims; heavy placement counts ignore them.
pub const AFFINITY_CLAIM_ABANDONED_MINUTES: i64 = 10;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Type, TS)]
#[sqlx(type_name = "workspace_placement_state", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
#[ts(use_ts_enum)]
pub enum WorkspacePlacementState {
    Local,
    Reserved,
    Provisioning,
    Ready,
    Failed,
    Cleaning,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize, TS)]
pub struct WorkspacePlacement {
    pub workspace_id: Uuid,
    pub worker_node_id: Option<Uuid>,
    pub placement_state: WorkspacePlacementState,
    pub placed_at: Option<DateTime<Utc>>,
    pub placement_reason: Option<String>,
    pub requested_worker_node_id: Option<Uuid>,
    #[ts(type = "unknown")]
    pub placement_constraints: Option<Json<serde_json::Value>>,
}

impl WorkspacePlacement {
    /// Local and pre-cluster workspaces use the registered repository.
    pub async fn uses_shared_store(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        Ok(Self::find(pool, workspace_id)
            .await?
            .is_some_and(|placement| match placement.placement_state {
                WorkspacePlacementState::Local => false,
                WorkspacePlacementState::Reserved
                | WorkspacePlacementState::Provisioning
                | WorkspacePlacementState::Ready
                | WorkspacePlacementState::Failed
                | WorkspacePlacementState::Cleaning => true,
            }))
    }

    pub async fn find_all_by_archived(
        pool: &SqlitePool,
        archived: bool,
    ) -> Result<Vec<Self>, sqlx::Error> {
        sqlx::query_as::<_, Self>(
            r#"
            SELECT id AS workspace_id, worker_node_id, placement_state,
                   placed_at, placement_reason, requested_worker_node_id,
                   placement_constraints
            FROM workspaces
            WHERE archived = ?
            "#,
        )
        .bind(archived)
        .fetch_all(pool)
        .await
    }

    pub async fn find(pool: &SqlitePool, workspace_id: Uuid) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as::<_, Self>(
            r#"
            SELECT id AS workspace_id, worker_node_id, placement_state,
                   placed_at, placement_reason, requested_worker_node_id,
                   placement_constraints
            FROM workspaces
            WHERE id = ?
            "#,
        )
        .bind(workspace_id)
        .fetch_optional(pool)
        .await
    }

    /// Heavy workspaces currently counted against each worker (VAS-1460).
    ///
    /// Claimed affinity migrations that the affinity route would expire as
    /// abandoned ([`AFFINITY_CLAIM_ABANDONED_MINUTES`]) are not counted;
    /// restart migrations awaiting recovery are counted until they commit.
    ///
    /// A workspace counts when it is not archived and its stored
    /// `placement_constraints` say `heavy`, and either
    /// - it is assigned to the worker in a live placement state and was placed
    ///   since `since`, has a running (or indeterminate) execution, or had an
    ///   execution start or finish since `since`; or
    /// - a claimed affinity migration is moving it to the worker. That target
    ///   is durable before the old execution is stopped, so a placement made
    ///   meanwhile already sees the incoming workspace.
    ///
    /// A workspace mid-migration counts on both workers, which errs toward
    /// headroom. `exclude` leaves out a workspace being re-placed so it does
    /// not count against itself.
    pub async fn heavy_counts_by_worker(
        pool: &SqlitePool,
        since: DateTime<Utc>,
        exclude: Option<Uuid>,
    ) -> Result<HashMap<Uuid, u32>, sqlx::Error> {
        // Stored timestamps use SQLite's `datetime()` text while the bound
        // value is RFC 3339; `julianday` compares both formats correctly.
        let rows: Vec<(Uuid, i64)> = sqlx::query_as(
            r#"
            SELECT worker_node_id, COUNT(DISTINCT workspace_id)
            FROM (
              SELECT w.id AS workspace_id, w.worker_node_id AS worker_node_id
              FROM workspaces w
              WHERE w.archived = FALSE
                AND w.worker_node_id IS NOT NULL
                AND w.placement_state IN ('reserved', 'provisioning', 'ready')
                AND json_extract(w.placement_constraints, '$.resource_class') = 'heavy'
                AND (?2 IS NULL OR w.id != ?2)
                AND (
                  julianday(w.placed_at) >= julianday(?1)
                  OR EXISTS (
                    SELECT 1
                    FROM sessions s
                    JOIN execution_processes ep ON ep.session_id = s.id
                    WHERE s.workspace_id = w.id
                      AND (
                        ep.status IN ('running', 'indeterminate')
                        OR julianday(ep.started_at) >= julianday(?1)
                        OR julianday(ep.completed_at) >= julianday(?1)
                      )
                  )
                )
              UNION
              SELECT w.id, op.selected_worker_node_id
              FROM workspace_affinity_operations op
              JOIN workspaces w ON w.id = op.workspace_id
              WHERE op.status = 'claimed'
                AND op.selected_worker_node_id IS NOT NULL
                -- A restart migration with a source execution never expires:
                -- it waits for recovery to commit its target, so it reserves
                -- that target until then. Any other claim the affinity route
                -- would expire as abandoned (same rule as its
                -- `expire_abandoned_operations`) reserves nothing.
                AND (
                  (op.restart_running = 1 AND op.source_execution_id IS NOT NULL)
                  OR op.updated_at > datetime('now', ?3 || ' minutes')
                )
                AND w.archived = FALSE
                AND json_extract(
                      COALESCE(w.placement_constraints, op.placement_constraints),
                      '$.resource_class'
                    ) = 'heavy'
                AND (?2 IS NULL OR w.id != ?2)
            )
            GROUP BY worker_node_id
            "#,
        )
        .bind(since)
        .bind(exclude)
        .bind(-AFFINITY_CLAIM_ABANDONED_MINUTES)
        .fetch_all(pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(worker_node_id, count)| {
                (worker_node_id, u32::try_from(count).unwrap_or(u32::MAX))
            })
            .collect())
    }

    pub async fn reserve(
        pool: &SqlitePool,
        workspace_id: Uuid,
        worker_node_id: Uuid,
        requested_worker_node_id: Option<Uuid>,
        constraints: Option<&serde_json::Value>,
        reason: Option<&str>,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            r#"
            UPDATE workspaces
            SET worker_node_id = ?,
                placement_state = 'reserved',
                placed_at = datetime('now', 'subsec'),
                placement_reason = ?,
                requested_worker_node_id = ?,
                placement_constraints = ?,
                updated_at = datetime('now', 'subsec')
            WHERE id = ? AND placement_state = 'local' AND worker_node_id IS NULL
            "#,
        )
        .bind(worker_node_id)
        .bind(reason)
        .bind(requested_worker_node_id)
        .bind(constraints.map(Json))
        .bind(workspace_id)
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Reassign an already-provisioned clustered workspace to a selected
    /// worker. The caller must stop workspace-owned processes first. The
    /// compare-and-set prevents two affinity operations from silently
    /// overwriting each other after either one awaited process cancellation.
    pub async fn reassign(
        pool: &SqlitePool,
        workspace_id: Uuid,
        expected_worker_node_id: Option<Uuid>,
        worker_node_id: Uuid,
        requested_worker_node_id: Option<Uuid>,
        reason: &str,
        // Demand this move was scheduled with. Recorded only when the
        // workspace has none yet (placed before VAS-1460), and only together
        // with a successful reassignment.
        constraints_if_missing: Option<&serde_json::Value>,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            r#"
            UPDATE workspaces
            SET worker_node_id = ?,
                placement_state = 'ready',
                placed_at = datetime('now', 'subsec'),
                placement_reason = ?,
                requested_worker_node_id = ?,
                placement_constraints = COALESCE(placement_constraints, ?),
                updated_at = datetime('now', 'subsec')
            WHERE id = ?
              AND placement_state != 'local'
              AND worker_node_id IS ?
            "#,
        )
        .bind(worker_node_id)
        .bind(reason)
        .bind(requested_worker_node_id)
        .bind(constraints_if_missing.map(Json))
        .bind(workspace_id)
        .bind(expected_worker_node_id)
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Move an already-provisioned clustered workspace back to coordinator
    /// ownership. The caller must stop workspace-owned processes first. As
    /// with worker reassignment, the expected worker makes this a compare-and-
    /// set so concurrent affinity changes cannot overwrite one another. A
    /// repeated local-to-local write is allowed so durable migration recovery
    /// can continue after placement committed but before restart creation.
    pub async fn reassign_to_coordinator(
        pool: &SqlitePool,
        workspace_id: Uuid,
        expected_worker_node_id: Option<Uuid>,
        reason: &str,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            r#"
            UPDATE workspaces
            SET worker_node_id = NULL,
                placement_state = 'local',
                placed_at = datetime('now', 'subsec'),
                placement_reason = ?,
                requested_worker_node_id = NULL,
                updated_at = datetime('now', 'subsec')
            WHERE id = ?
              AND worker_node_id IS ?
            "#,
        )
        .bind(reason)
        .bind(workspace_id)
        .bind(expected_worker_node_id)
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn transition(
        pool: &SqlitePool,
        workspace_id: Uuid,
        expected: WorkspacePlacementState,
        next: WorkspacePlacementState,
        reason: Option<&str>,
    ) -> Result<bool, sqlx::Error> {
        let allowed = matches!(
            (expected, next),
            (
                WorkspacePlacementState::Reserved,
                WorkspacePlacementState::Provisioning
            ) | (
                WorkspacePlacementState::Provisioning,
                WorkspacePlacementState::Ready
            ) | (
                WorkspacePlacementState::Provisioning,
                WorkspacePlacementState::Failed
            )
        );
        if !allowed {
            return Ok(false);
        }

        let result = sqlx::query(
            r#"
            UPDATE workspaces
            SET placement_state = ?,
                placement_reason = COALESCE(?, placement_reason),
                updated_at = datetime('now', 'subsec')
            WHERE id = ? AND placement_state = ?
            "#,
        )
        .bind(next)
        .bind(reason)
        .bind(workspace_id)
        .bind(expected)
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn begin_cleanup(
        pool: &SqlitePool,
        workspace_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            r#"
            UPDATE workspaces
            SET placement_state = 'cleaning',
                updated_at = datetime('now', 'subsec')
            WHERE id = ?
              AND placement_state = 'ready'
              AND worker_node_id IN (
                SELECT id FROM worker_nodes
                WHERE status = 'online'
                  AND mount_status = 'healthy'
                  AND lease_expires_at > ?
              )
              AND NOT EXISTS (
                SELECT 1
                FROM sessions s
                JOIN execution_processes ep ON ep.session_id = s.id
                JOIN execution_worker_jobs ewj ON ewj.execution_process_id = ep.id
                WHERE s.workspace_id = workspaces.id
                  AND ewj.dispatch_state NOT IN ('completed', 'failed', 'killed')
              )
            "#,
        )
        .bind(workspace_id)
        .bind(now)
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Release the dispatch fence after clustered worktree reclamation has
    /// durably marked the worktree deleted. The deleted flag is part of the
    /// compare-and-set so a caller cannot reopen a workspace while cleanup is
    /// still removing it.
    pub async fn finish_cleanup(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            r#"
            UPDATE workspaces
            SET placement_state = 'ready',
                updated_at = datetime('now', 'subsec')
            WHERE id = ?
              AND placement_state = 'cleaning'
              AND worktree_deleted = TRUE
            "#,
        )
        .bind(workspace_id)
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// Release an unsuccessful cleanup claim without declaring the worktree
    /// deleted. This returns the workspace to the state from which a later
    /// cleanup sweep or user access can safely retry.
    pub async fn cancel_cleanup(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            r#"
            UPDATE workspaces
            SET placement_state = 'ready',
                updated_at = datetime('now', 'subsec')
            WHERE id = ?
              AND placement_state = 'cleaning'
              AND worktree_deleted = FALSE
            "#,
        )
        .bind(workspace_id)
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }
}

impl Workspace {
    /// Fetch all workspaces. Newest first.
    pub async fn fetch_all(pool: &SqlitePool) -> Result<Vec<Self>, WorkspaceError> {
        let workspaces = sqlx::query_as!(
            Workspace,
            r#"SELECT id AS "id!: Uuid",
                          task_id AS "task_id: Uuid",
                          container_ref,
                          branch,
                          setup_completed_at AS "setup_completed_at: DateTime<Utc>",
                          created_at AS "created_at!: DateTime<Utc>",
                          updated_at AS "updated_at!: DateTime<Utc>",
                          archived AS "archived!: bool",
                          pinned AS "pinned!: bool",
                          name,
                          worktree_deleted AS "worktree_deleted!: bool",
                          current_pipeline_stage,
                          speckit_feature_key,
                          speckit_host_repo_id AS "speckit_host_repo_id: Uuid",
                          creation_status AS "creation_status!: WorkspaceCreationStatus",
                          creation_error
                   FROM workspaces
                   ORDER BY created_at DESC"#
        )
        .fetch_all(pool)
        .await
        .map_err(WorkspaceError::Database)?;

        Ok(workspaces)
    }

    /// Load full workspace context by workspace ID.
    pub async fn load_context(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<WorkspaceContext, WorkspaceError> {
        let workspace = Workspace::find_by_id(pool, workspace_id)
            .await?
            .ok_or(WorkspaceError::WorkspaceNotFound)?;

        let workspace_repos =
            WorkspaceRepo::find_repos_with_target_branch_for_workspace(pool, workspace_id).await?;
        let orchestrator_session_id = Session::find_first_by_workspace_id(pool, workspace_id)
            .await?
            .map(|session| session.id);

        Ok(WorkspaceContext {
            workspace,
            workspace_repos,
            orchestrator_session_id,
        })
    }

    /// Update container reference
    pub async fn update_container_ref(
        pool: &SqlitePool,
        workspace_id: Uuid,
        container_ref: &str,
    ) -> Result<(), sqlx::Error> {
        let now = Utc::now();
        sqlx::query!(
            "UPDATE workspaces SET container_ref = $1, updated_at = $2 WHERE id = $3",
            container_ref,
            now,
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn mark_worktree_deleted(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "UPDATE workspaces SET worktree_deleted = TRUE, updated_at = datetime('now') WHERE id = ?",
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn clear_worktree_deleted(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "UPDATE workspaces SET worktree_deleted = FALSE, updated_at = datetime('now') WHERE id = ?",
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Update the workspace's updated_at timestamp to prevent cleanup.
    /// Call this when the workspace is accessed (e.g., opened in editor).
    pub async fn touch(pool: &SqlitePool, workspace_id: Uuid) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "UPDATE workspaces SET updated_at = datetime('now', 'subsec') WHERE id = ?",
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    pub async fn find_by_id(pool: &SqlitePool, id: Uuid) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as!(
            Workspace,
            r#"SELECT  id                AS "id!: Uuid",
                       task_id           AS "task_id: Uuid",
                       container_ref,
                       branch,
                       setup_completed_at AS "setup_completed_at: DateTime<Utc>",
                       created_at        AS "created_at!: DateTime<Utc>",
                       updated_at        AS "updated_at!: DateTime<Utc>",
                       archived          AS "archived!: bool",
                       pinned            AS "pinned!: bool",
                       name,
                       worktree_deleted  AS "worktree_deleted!: bool",
                       current_pipeline_stage,
                       speckit_feature_key,
                       speckit_host_repo_id AS "speckit_host_repo_id: Uuid",
                       creation_status AS "creation_status!: WorkspaceCreationStatus",
                       creation_error
               FROM    workspaces
               WHERE   id = $1"#,
            id
        )
        .fetch_optional(pool)
        .await
    }

    pub async fn find_by_rowid(pool: &SqlitePool, rowid: i64) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as!(
            Workspace,
            r#"SELECT  id                AS "id!: Uuid",
                       task_id           AS "task_id: Uuid",
                       container_ref,
                       branch,
                       setup_completed_at AS "setup_completed_at: DateTime<Utc>",
                       created_at        AS "created_at!: DateTime<Utc>",
                       updated_at        AS "updated_at!: DateTime<Utc>",
                       archived          AS "archived!: bool",
                       pinned            AS "pinned!: bool",
                       name,
                       worktree_deleted  AS "worktree_deleted!: bool",
                       current_pipeline_stage,
                       speckit_feature_key,
                       speckit_host_repo_id AS "speckit_host_repo_id: Uuid",
                       creation_status AS "creation_status!: WorkspaceCreationStatus",
                       creation_error
               FROM    workspaces
               WHERE   rowid = $1"#,
            rowid
        )
        .fetch_optional(pool)
        .await
    }

    pub async fn container_ref_exists(
        pool: &SqlitePool,
        container_ref: &str,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            r#"SELECT EXISTS(SELECT 1 FROM workspaces WHERE container_ref = ?) as "exists!: bool""#,
            container_ref
        )
        .fetch_one(pool)
        .await?;

        Ok(result.exists)
    }

    /// Find workspaces that are expired and eligible for cleanup.
    /// Uses accelerated cleanup (1 hour) for archived workspaces.
    /// Uses standard cleanup (72 hours) for non-archived workspaces.
    pub async fn find_expired_for_cleanup(
        pool: &SqlitePool,
    ) -> Result<Vec<Workspace>, sqlx::Error> {
        sqlx::query_as!(
            Workspace,
            r#"
            SELECT
                w.id as "id!: Uuid",
                w.task_id as "task_id: Uuid",
                w.container_ref,
                w.branch as "branch!",
                w.setup_completed_at as "setup_completed_at: DateTime<Utc>",
                w.created_at as "created_at!: DateTime<Utc>",
                w.updated_at as "updated_at!: DateTime<Utc>",
                w.archived as "archived!: bool",
                w.pinned as "pinned!: bool",
                w.name,
                w.worktree_deleted as "worktree_deleted!: bool",
                w.current_pipeline_stage,
                w.speckit_feature_key,
                w.speckit_host_repo_id as "speckit_host_repo_id: Uuid",
                w.creation_status as "creation_status!: WorkspaceCreationStatus",
                w.creation_error
            FROM workspaces w
            LEFT JOIN sessions s ON w.id = s.workspace_id
            LEFT JOIN execution_processes ep ON s.id = ep.session_id AND ep.completed_at IS NOT NULL
            WHERE w.container_ref IS NOT NULL
                AND w.worktree_deleted = FALSE
                AND w.id NOT IN (
                    SELECT DISTINCT s2.workspace_id
                    FROM sessions s2
                    JOIN execution_processes ep2 ON s2.id = ep2.session_id
                    WHERE ep2.completed_at IS NULL
                )
            GROUP BY w.id, w.container_ref, w.updated_at
            HAVING datetime('now', 'localtime',
                CASE
                    WHEN w.archived = 1
                    THEN '-1 hours'
                    ELSE '-72 hours'
                END
            ) > datetime(
                MAX(
                    max(
                        datetime(w.updated_at),
                        datetime(ep.completed_at)
                    )
                )
            )
            ORDER BY MAX(
                CASE
                    WHEN ep.completed_at IS NOT NULL THEN ep.completed_at
                    ELSE w.updated_at
                END
            ) ASC
            "#
        )
        .fetch_all(pool)
        .await
    }

    pub async fn create<'e>(
        pool: impl sqlx::SqliteExecutor<'e>,
        data: &CreateWorkspace,
        id: Uuid,
    ) -> Result<Self, WorkspaceError> {
        Ok(sqlx::query_as!(
            Workspace,
            r#"INSERT INTO workspaces (id, task_id, container_ref, branch, setup_completed_at, name)
               VALUES ($1, $2, $3, $4, $5, $6)
               RETURNING id as "id!: Uuid", task_id as "task_id: Uuid", container_ref, branch, setup_completed_at as "setup_completed_at: DateTime<Utc>", created_at as "created_at!: DateTime<Utc>", updated_at as "updated_at!: DateTime<Utc>", archived as "archived!: bool", pinned as "pinned!: bool", name, worktree_deleted as "worktree_deleted!: bool", current_pipeline_stage, speckit_feature_key, speckit_host_repo_id as "speckit_host_repo_id: Uuid", creation_status as "creation_status!: WorkspaceCreationStatus", creation_error"#,
            id,
            Option::<Uuid>::None,
            Option::<String>::None,
            data.branch,
            Option::<DateTime<Utc>>::None,
            data.name
        )
        .fetch_one(pool)
        .await?)
    }

    pub async fn queue_creation<'e>(
        pool: impl sqlx::SqliteExecutor<'e>,
        workspace_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            r#"UPDATE workspaces
               SET creation_status = 'queued', creation_error = NULL,
                   updated_at = datetime('now', 'subsec')
               WHERE id = ? AND creation_status = 'ready'"#,
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn claim_creation(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            r#"UPDATE workspaces
               SET creation_status = 'running', creation_error = NULL,
                   updated_at = datetime('now', 'subsec')
               WHERE id = ? AND creation_status = 'queued'"#,
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn finish_creation(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            r#"UPDATE workspaces
               SET creation_status = 'ready', creation_error = NULL,
                   updated_at = datetime('now', 'subsec')
               WHERE id = ? AND creation_status = 'running'"#,
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn fail_creation(
        pool: &SqlitePool,
        workspace_id: Uuid,
        error: &str,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            r#"UPDATE workspaces
               SET creation_status = 'failed', creation_error = ?,
                   updated_at = datetime('now', 'subsec')
               WHERE id = ? AND creation_status IN ('queued', 'running')"#,
            error,
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn fail_unfinished_creations(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
        let result = sqlx::query!(
            r#"UPDATE workspaces
               SET creation_status = 'failed',
                   creation_error = 'Workspace creation was interrupted by a server restart. Create a new workspace to try again.',
                   updated_at = datetime('now', 'subsec')
               WHERE creation_status IN ('queued', 'running')"#
        )
        .execute(pool)
        .await?;

        Ok(result.rows_affected())
    }

    pub async fn update_branch_name(
        pool: &SqlitePool,
        workspace_id: Uuid,
        new_branch_name: &str,
    ) -> Result<(), WorkspaceError> {
        sqlx::query!(
            "UPDATE workspaces SET branch = $1, updated_at = datetime('now') WHERE id = $2",
            new_branch_name,
            workspace_id,
        )
        .execute(pool)
        .await?;

        Ok(())
    }

    /// Find workspace by path using container-ref path containment.
    /// Used by clients that may open a repo subfolder rather than the workspace root.
    pub async fn resolve_container_ref_by_prefix(
        pool: &SqlitePool,
        path: &str,
    ) -> Result<ContainerInfo, sqlx::Error> {
        let workspaces = sqlx::query_as!(
            WorkspaceContainerRefRow,
            r#"SELECT id as "id!: Uuid",
                      container_ref as "container_ref!"
               FROM workspaces
               WHERE container_ref IS NOT NULL"#,
        )
        .fetch_all(pool)
        .await?;

        Self::best_matching_container_ref(
            path,
            workspaces
                .iter()
                .map(|ws| (ws.id, ws.container_ref.as_str())),
        )
        .map(|workspace_id| ContainerInfo { workspace_id })
        .ok_or(sqlx::Error::RowNotFound)
    }

    fn best_matching_container_ref<'a>(
        path: &str,
        candidates: impl Iterator<Item = (Uuid, &'a str)>,
    ) -> Option<Uuid> {
        let path = std::path::Path::new(path);

        candidates
            .filter(|(_, container_ref)| {
                let container_ref = std::path::Path::new(container_ref);
                path.starts_with(container_ref) || container_ref.starts_with(path)
            })
            .max_by_key(|(_, container_ref)| {
                std::path::Path::new(container_ref).components().count()
            })
            .map(|(workspace_id, _)| workspace_id)
    }

    /// A completion event is durable even when ongoing work defers its admission.
    pub async fn record_archive_intent(
        pool: &SqlitePool,
        workspace_id: Uuid,
        trigger_key: &str,
        rule: &str,
        triggered_at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        let mut conn = pool.acquire().await?;
        Self::record_archive_intent_in(&mut conn, workspace_id, trigger_key, rule, triggered_at)
            .await
    }

    /// Connection-generic form of [`Self::record_archive_intent`], so an
    /// intent can commit in the same transaction as the write that caused it.
    pub async fn record_archive_intent_in(
        conn: &mut sqlx::SqliteConnection,
        workspace_id: Uuid,
        trigger_key: &str,
        rule: &str,
        triggered_at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("INSERT OR IGNORE INTO workspace_archive_intents (workspace_id, trigger_key, rule, triggered_at, acknowledged) VALUES (?, ?, ?, ?, EXISTS (SELECT 1 FROM workspace_archive_overrides WHERE workspace_id = ? AND julianday(unarchived_at) >= julianday(?)))")
            .bind(workspace_id).bind(trigger_key).bind(rule).bind(triggered_at)
            .bind(workspace_id).bind(triggered_at).execute(conn).await?;
        Ok(())
    }

    pub async fn archive_provenance(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<Vec<ArchiveIntent>, sqlx::Error> {
        sqlx::query_as("SELECT * FROM workspace_archive_intents WHERE workspace_id = ? ORDER BY triggered_at DESC")
            .bind(workspace_id).fetch_all(pool).await
    }

    pub async fn acknowledge_archive_intent(
        pool: &SqlitePool,
        workspace_id: Uuid,
        trigger_key: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE workspace_archive_intents SET acknowledged = TRUE WHERE workspace_id = ? AND trigger_key = ?")
            .bind(workspace_id).bind(trigger_key).execute(pool).await?;
        Ok(())
    }

    pub async fn pending_archive_workspaces(pool: &SqlitePool) -> Result<Vec<Uuid>, sqlx::Error> {
        sqlx::query_scalar("SELECT DISTINCT i.workspace_id FROM workspace_archive_intents i JOIN workspaces w ON w.id = i.workspace_id WHERE i.acknowledged = FALSE AND w.archived = FALSE")
            .fetch_all(pool).await
    }

    /// Admit remote-driven archival using current local state in the same write
    /// that changes the flag. A false result must never trigger archive cleanup.
    pub async fn try_archive_automatically(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        Self::try_archive_with_remote_intents(pool, workspace_id, true).await
    }

    pub async fn try_archive_with_remote_intents(
        pool: &SqlitePool,
        workspace_id: Uuid,
        allow_remote_intents: bool,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = crate::begin_immediate(pool).await?;
        let archived = sqlx::query(
            r#"
            UPDATE workspaces SET archived = TRUE, updated_at = datetime('now', 'subsec')
            WHERE id = $1 AND archived = FALSE AND pinned = FALSE
              AND EXISTS (SELECT 1 FROM workspace_archive_intents i
                WHERE i.workspace_id = workspaces.id AND i.acknowledged = FALSE
                  AND ($2 OR (substr(i.rule, 1, 6) != 'issue_'
                    AND substr(i.rule, 1, 7) != 'remote_' AND i.rule != 'legacy_remote_archive'))
                  AND (i.rule != 'pr_merged' OR NOT EXISTS (
                    SELECT 1 FROM pull_requests pr WHERE pr.workspace_id = workspaces.id AND pr.pr_status = 'open'
                  )))
              AND NOT EXISTS (
                SELECT 1 FROM execution_processes ep
                JOIN sessions s ON s.id = ep.session_id
                WHERE s.workspace_id = workspaces.id AND ep.status = 'running'
                  AND (ep.run_reason = 'codingagent' OR (
                    ep.run_reason = 'backgroundhelper'
                    AND CASE WHEN json_valid(ep.executor_action) THEN
                      json_extract(ep.executor_action, '$.typ.type') = 'ScriptRequest'
                      AND json_type(ep.executor_action, '$.typ.poller') = 'object'
                    ELSE FALSE END
                  ))
              )
              AND NOT EXISTS (
                SELECT 1 FROM wakeups w
                JOIN issue_comment_deliveries d ON d.comment_id = w.id
                WHERE w.workspace_id = workspaces.id
                  AND d.state IN ('pending', 'dispatching')
              )
            "#,
        )
        .bind(workspace_id)
        .bind(allow_remote_intents)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if archived {
            // Attribute the transition only to an eligible event. A deferred
            // remote event must not receive credit for a local-only archive.
            sqlx::query("UPDATE workspace_archive_intents SET archived_at = ? WHERE workspace_id = ? AND trigger_key = (SELECT trigger_key FROM workspace_archive_intents i WHERE i.workspace_id = ? AND i.acknowledged = FALSE AND (? OR (substr(i.rule, 1, 6) != 'issue_' AND substr(i.rule, 1, 7) != 'remote_' AND i.rule != 'legacy_remote_archive')) AND (i.rule != 'pr_merged' OR NOT EXISTS (SELECT 1 FROM pull_requests pr WHERE pr.workspace_id = i.workspace_id AND pr.pr_status = 'open')) ORDER BY triggered_at DESC, trigger_key LIMIT 1)")
                .bind(Utc::now()).bind(workspace_id).bind(workspace_id).bind(allow_remote_intents).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(archived)
    }

    pub async fn set_archived(
        pool: &SqlitePool,
        workspace_id: Uuid,
        archived: bool,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "UPDATE workspaces SET archived = $1, updated_at = datetime('now', 'subsec') WHERE id = $2",
            archived,
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Update workspace fields. Only non-None values will be updated.
    /// For `name`, pass `Some("")` to clear the name, `Some("foo")` to set it, or `None` to leave unchanged.
    pub async fn update(
        pool: &SqlitePool,
        workspace_id: Uuid,
        archived: Option<bool>,
        pinned: Option<bool>,
        name: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        // Convert empty string to None for name field (to store as NULL)
        let name_value = name.filter(|s| !s.is_empty());
        let name_provided = name.is_some();

        let mut tx = crate::begin_immediate(pool).await?;
        if archived == Some(false) {
            sqlx::query("INSERT INTO workspace_archive_overrides VALUES (?, ?) ON CONFLICT(workspace_id) DO UPDATE SET unarchived_at = excluded.unarchived_at")
                .bind(workspace_id).bind(Utc::now()).execute(&mut *tx).await?;
            sqlx::query(
                "UPDATE workspace_archive_intents SET acknowledged = TRUE WHERE workspace_id = ?",
            )
            .bind(workspace_id)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query!(
            r#"UPDATE workspaces SET
                archived = COALESCE($1, archived),
                pinned = COALESCE($2, pinned),
                name = CASE WHEN $3 THEN $4 ELSE name END,
                updated_at = datetime('now', 'subsec')
            WHERE id = $5"#,
            archived,
            pinned,
            name_provided,
            name_value,
            workspace_id
        )
        .execute(&mut *tx)
        .await?;
        if archived == Some(true) {
            sqlx::query("UPDATE workspace_archive_intents SET archived_at = ? WHERE workspace_id = ? AND rule = 'manual_archive' AND archived_at IS NULL AND acknowledged = FALSE")
                .bind(Utc::now()).bind(workspace_id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Remote project this workspace is linked to, if any. Kept out of the
    /// `Workspace` struct (and its generated TS type) on purpose: only the
    /// org-env-var resolution on the spawn path needs it.
    pub async fn get_remote_project_id(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<Option<Uuid>, sqlx::Error> {
        sqlx::query_scalar!(
            r#"SELECT remote_project_id as "remote_project_id: Uuid"
               FROM workspaces WHERE id = $1"#,
            workspace_id
        )
        .fetch_optional(pool)
        .await
        .map(Option::flatten)
    }

    /// Record (or clear, with `None`) the remote project a workspace is
    /// linked to.
    pub async fn set_remote_project_id(
        pool: &SqlitePool,
        workspace_id: Uuid,
        remote_project_id: Option<Uuid>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "UPDATE workspaces SET remote_project_id = $1, updated_at = datetime('now', 'subsec') WHERE id = $2",
            remote_project_id,
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Persist the workspace's currently-reported pipeline stage (1-based,
    /// `None` = not yet reported / reset for a new coding-agent run).
    /// Single source of truth for `VK-PIPELINE-STAGE` marker detection.
    pub async fn set_current_pipeline_stage(
        pool: &SqlitePool,
        workspace_id: Uuid,
        stage: Option<i64>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query!(
            "UPDATE workspaces SET current_pipeline_stage = $1, updated_at = datetime('now', 'subsec') WHERE id = $2",
            stage,
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// The most recent workspace for a task whose worktree has not been
    /// deleted — the workspace whose on-disk SpecKit artifacts the viewer
    /// should read.
    pub async fn find_latest_by_task_id(
        pool: &SqlitePool,
        task_id: Uuid,
    ) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as!(
            Workspace,
            r#"SELECT  id                AS "id!: Uuid",
                       task_id           AS "task_id: Uuid",
                       container_ref,
                       branch,
                       setup_completed_at AS "setup_completed_at: DateTime<Utc>",
                       created_at        AS "created_at!: DateTime<Utc>",
                       updated_at        AS "updated_at!: DateTime<Utc>",
                       archived          AS "archived!: bool",
                       pinned            AS "pinned!: bool",
                       name,
                       worktree_deleted  AS "worktree_deleted!: bool",
                       current_pipeline_stage,
                       speckit_feature_key,
                       speckit_host_repo_id AS "speckit_host_repo_id: Uuid",
                       creation_status AS "creation_status!: WorkspaceCreationStatus",
                       creation_error
               FROM    workspaces
               WHERE   task_id = $1 AND worktree_deleted = FALSE
               ORDER BY created_at DESC
               LIMIT 1"#,
            task_id
        )
        .fetch_optional(pool)
        .await
    }

    /// Persist the SpecKit host repo + feature key, but only at *first*
    /// provisioning: the guard (`speckit_feature_key IS NULL`) makes this a
    /// no-op once a feature key has ever been recorded, so the key and host
    /// stay stable across branch renames and repo additions. Returns whether
    /// the row was updated.
    pub async fn set_speckit_provisioning(
        pool: &SqlitePool,
        workspace_id: Uuid,
        host_repo_id: Uuid,
        feature_key: &str,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query!(
            r#"UPDATE workspaces
               SET speckit_host_repo_id = $1,
                   speckit_feature_key = $2,
                   updated_at = datetime('now', 'subsec')
               WHERE id = $3 AND speckit_feature_key IS NULL"#,
            host_repo_id,
            feature_key,
            workspace_id
        )
        .execute(pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn get_first_user_message(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<Option<String>, sqlx::Error> {
        let actions = sqlx::query_scalar!(
            r#"SELECT ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>"
               FROM sessions s
               JOIN execution_processes ep ON ep.session_id = s.id
               WHERE s.workspace_id = $1
               ORDER BY s.created_at ASC, ep.created_at ASC"#,
            workspace_id
        )
        .fetch_all(pool)
        .await?;

        for action in actions {
            if let ExecutorActionField::ExecutorAction(action) = action.0
                && let Some(prompt) = Self::extract_first_prompt_from_executor_action(&action)
            {
                return Ok(Some(prompt));
            }
        }

        Ok(None)
    }

    fn extract_first_prompt_from_executor_action(action: &ExecutorAction) -> Option<String> {
        let mut current = Some(action);
        while let Some(action) = current {
            match action.typ() {
                ExecutorActionType::CodingAgentInitialRequest(request) => {
                    return Some(request.prompt.clone());
                }
                ExecutorActionType::CodingAgentFollowUpRequest(request) => {
                    return Some(request.prompt.clone());
                }
                ExecutorActionType::ReviewRequest(request) => {
                    return Some(request.prompt.clone());
                }
                ExecutorActionType::ScriptRequest(_) => {
                    current = action.next_action();
                }
            }
        }
        None
    }

    pub fn truncate_to_name(prompt: &str, max_len: usize) -> String {
        let trimmed = prompt.trim();
        if trimmed.chars().count() <= max_len {
            trimmed.to_string()
        } else {
            let truncated: String = trimmed.chars().take(max_len).collect();
            if let Some(last_space) = truncated.rfind(' ') {
                format!("{}...", &truncated[..last_space])
            } else {
                format!("{}...", truncated)
            }
        }
    }

    pub async fn find_all_with_status(
        pool: &SqlitePool,
        archived: Option<bool>,
        limit: Option<i64>,
    ) -> Result<Vec<WorkspaceWithStatus>, sqlx::Error> {
        // Fetch all workspaces with status (uses cached SQLx query)
        let records = sqlx::query!(
            r#"SELECT
                w.id AS "id!: Uuid",
                w.task_id AS "task_id: Uuid",
                w.container_ref,
                w.branch,
                w.setup_completed_at AS "setup_completed_at: DateTime<Utc>",
                w.created_at AS "created_at!: DateTime<Utc>",
                w.updated_at AS "updated_at!: DateTime<Utc>",
                w.archived AS "archived!: bool",
                w.pinned AS "pinned!: bool",
                w.name,
                w.worktree_deleted AS "worktree_deleted!: bool",
                w.current_pipeline_stage,
                w.speckit_feature_key,
                w.speckit_host_repo_id AS "speckit_host_repo_id: Uuid",
                w.creation_status AS "creation_status!: WorkspaceCreationStatus",
                w.creation_error,

                CASE WHEN EXISTS (
                    SELECT 1
                    FROM sessions s
                    JOIN execution_processes ep ON ep.session_id = s.id
                    WHERE s.workspace_id = w.id
                      AND ep.status = 'running'
                      AND ep.run_reason IN ('setupscript','cleanupscript','codingagent')
                    LIMIT 1
                ) THEN 1 ELSE 0 END AS "is_running!: i64",

                CASE WHEN (
                    SELECT ep.status
                    FROM sessions s
                    JOIN execution_processes ep ON ep.session_id = s.id
                    WHERE s.workspace_id = w.id
                      AND ep.run_reason IN ('setupscript','cleanupscript','codingagent')
                    ORDER BY ep.created_at DESC
                    LIMIT 1
                ) IN ('failed','killed') THEN 1 ELSE 0 END AS "is_errored!: i64"

            FROM workspaces w
            ORDER BY w.updated_at DESC"#
        )
        .fetch_all(pool)
        .await?;

        let mut workspaces: Vec<WorkspaceWithStatus> = records
            .into_iter()
            .map(|rec| WorkspaceWithStatus {
                workspace: Workspace {
                    id: rec.id,
                    task_id: rec.task_id,
                    container_ref: rec.container_ref,
                    branch: rec.branch,
                    setup_completed_at: rec.setup_completed_at,
                    created_at: rec.created_at,
                    updated_at: rec.updated_at,
                    archived: rec.archived,
                    pinned: rec.pinned,
                    name: rec.name,
                    worktree_deleted: rec.worktree_deleted,
                    current_pipeline_stage: rec.current_pipeline_stage,
                    speckit_feature_key: rec.speckit_feature_key,
                    speckit_host_repo_id: rec.speckit_host_repo_id,
                    creation_status: rec.creation_status,
                    creation_error: rec.creation_error,
                },
                is_running: rec.is_running != 0,
                is_errored: rec.is_errored != 0,
            })
            // Apply archived filter if provided
            .filter(|ws| archived.is_none_or(|a| ws.workspace.archived == a))
            .collect();

        // Apply limit if provided (already sorted by updated_at DESC from query)
        if let Some(lim) = limit {
            workspaces.truncate(lim as usize);
        }

        for ws in &mut workspaces {
            if ws.workspace.name.is_none()
                && let Some(prompt) = Self::get_first_user_message(pool, ws.workspace.id).await?
            {
                let name = Self::truncate_to_name(&prompt, WORKSPACE_NAME_MAX_LEN);
                Self::update(pool, ws.workspace.id, None, None, Some(&name)).await?;
                ws.workspace.name = Some(name);
            }
        }

        Ok(workspaces)
    }

    /// Delete a workspace by ID
    pub async fn delete(pool: &SqlitePool, id: Uuid) -> Result<u64, sqlx::Error> {
        let result = sqlx::query!("DELETE FROM workspaces WHERE id = $1", id)
            .execute(pool)
            .await?;
        Ok(result.rows_affected())
    }

    /// Count total workspaces across all projects
    pub async fn find_by_id_with_status(
        pool: &SqlitePool,
        id: Uuid,
    ) -> Result<Option<WorkspaceWithStatus>, sqlx::Error> {
        let rec = sqlx::query!(
            r#"SELECT
                w.id AS "id!: Uuid",
                w.task_id AS "task_id: Uuid",
                w.container_ref,
                w.branch,
                w.setup_completed_at AS "setup_completed_at: DateTime<Utc>",
                w.created_at AS "created_at!: DateTime<Utc>",
                w.updated_at AS "updated_at!: DateTime<Utc>",
                w.archived AS "archived!: bool",
                w.pinned AS "pinned!: bool",
                w.name,
                w.worktree_deleted AS "worktree_deleted!: bool",
                w.current_pipeline_stage,
                w.speckit_feature_key,
                w.speckit_host_repo_id AS "speckit_host_repo_id: Uuid",
                w.creation_status AS "creation_status!: WorkspaceCreationStatus",
                w.creation_error,

                CASE WHEN EXISTS (
                    SELECT 1
                    FROM sessions s
                    JOIN execution_processes ep ON ep.session_id = s.id
                    WHERE s.workspace_id = w.id
                      AND ep.status = 'running'
                      AND ep.run_reason IN ('setupscript','cleanupscript','codingagent')
                    LIMIT 1
                ) THEN 1 ELSE 0 END AS "is_running!: i64",

                CASE WHEN (
                    SELECT ep.status
                    FROM sessions s
                    JOIN execution_processes ep ON ep.session_id = s.id
                    WHERE s.workspace_id = w.id
                      AND ep.run_reason IN ('setupscript','cleanupscript','codingagent')
                    ORDER BY ep.created_at DESC
                    LIMIT 1
                ) IN ('failed','killed') THEN 1 ELSE 0 END AS "is_errored!: i64"

            FROM workspaces w
            WHERE w.id = $1"#,
            id
        )
        .fetch_optional(pool)
        .await?;

        let Some(rec) = rec else {
            return Ok(None);
        };

        let mut ws = WorkspaceWithStatus {
            workspace: Workspace {
                id: rec.id,
                task_id: rec.task_id,
                container_ref: rec.container_ref,
                branch: rec.branch,
                setup_completed_at: rec.setup_completed_at,
                created_at: rec.created_at,
                updated_at: rec.updated_at,
                archived: rec.archived,
                pinned: rec.pinned,
                name: rec.name,
                worktree_deleted: rec.worktree_deleted,
                current_pipeline_stage: rec.current_pipeline_stage,
                speckit_feature_key: rec.speckit_feature_key,
                speckit_host_repo_id: rec.speckit_host_repo_id,
                creation_status: rec.creation_status,
                creation_error: rec.creation_error,
            },
            is_running: rec.is_running != 0,
            is_errored: rec.is_errored != 0,
        };

        if ws.workspace.name.is_none()
            && let Some(prompt) = Self::get_first_user_message(pool, ws.workspace.id).await?
        {
            let name = Self::truncate_to_name(&prompt, WORKSPACE_NAME_MAX_LEN);
            Self::update(pool, ws.workspace.id, None, None, Some(&name)).await?;
            ws.workspace.name = Some(name);
        }

        Ok(Some(ws))
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use uuid::Uuid;

    use super::{
        CreateWorkspace, Workspace, WorkspaceCreationStatus, WorkspacePlacement,
        WorkspacePlacementState,
    };
    use crate::models::worker_node::{UpsertWorkerNode, WorkerMountStatus, WorkerNode};

    async fn test_pool() -> sqlx::SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    #[tokio::test]
    async fn automatic_archive_preserves_each_blocker_and_allows_plain_helpers() {
        use crate::models::{
            execution_process::ExecutionProcess,
            session::{CreateSession, Session},
            wakeup::Wakeup,
        };

        let pool = test_pool().await;
        for scenario in [
            "idle",
            "pinned",
            "agent",
            "dropped-agent",
            "poller",
            "dropped-poller",
            "helper",
            "devserver",
            "finished-poller",
            "malformed-helper",
            "pending",
            "dispatching",
            "delivered",
            "cancelled",
            "failed",
        ] {
            let id = Uuid::new_v4();
            Workspace::create(
                &pool,
                &CreateWorkspace {
                    branch: scenario.into(),
                    name: None,
                },
                id,
            )
            .await
            .unwrap();
            Workspace::record_archive_intent(&pool, id, "test-merge", "pr_merged", Utc::now())
                .await
                .unwrap();
            // The relevant execution is in the older session; a latest-session
            // check would miss it.
            let session_id = Uuid::new_v4();
            for sid in [session_id, Uuid::new_v4()] {
                Session::create(
                    &pool,
                    &CreateSession {
                        executor: None,
                        name: None,
                    },
                    sid,
                    id,
                )
                .await
                .unwrap();
            }
            if scenario == "pinned" {
                Workspace::update(&pool, id, None, Some(true), None)
                    .await
                    .unwrap();
            }
            let poller = scenario.contains("poller");
            let agent = scenario.contains("agent");
            if poller || agent || ["helper", "devserver", "malformed-helper"].contains(&scenario) {
                let action = if scenario == "malformed-helper" {
                    "invalid json"
                } else if poller {
                    r#"{"typ":{"type":"ScriptRequest","poller":{}}}"#
                } else {
                    r#"{"typ":{"type":"ScriptRequest","poller":null}}"#
                };
                sqlx::query("INSERT INTO execution_processes (id, session_id, run_reason, executor_action, status, dropped) VALUES (?, ?, ?, ?, ?, ?)")
                    .bind(Uuid::new_v4()).bind(session_id)
                    .bind(if agent { "codingagent" } else if scenario == "devserver" { "devserver" } else { "backgroundhelper" })
                    .bind(action).bind(if scenario == "finished-poller" { "completed" } else { "running" })
                    .bind(scenario.starts_with("dropped"))
                    .execute(&pool).await.unwrap();
                // Keep the automatic guard aligned with the established poller
                // query, including its malformed JSON and dropped-row behavior.
                assert_eq!(
                    ExecutionProcess::find_workspaces_with_running_pollers(&pool, false)
                        .await
                        .unwrap()
                        .contains(&id),
                    poller && scenario != "finished-poller"
                );
            }
            if ["pending", "dispatching", "delivered", "cancelled", "failed"].contains(&scenario) {
                let wakeup = Wakeup {
                    id: Uuid::new_v4(),
                    workspace_id: id,
                    session_id,
                    fire_at: Utc::now() - chrono::Duration::seconds(60),
                    prompt: "continue".into(),
                    poller_id: None,
                    receipt_path: None,
                    trigger_context: None,
                    created_at: Utc::now(),
                    capacity_retry_of: None,
                    capacity_attempt: None,
                };
                assert!(wakeup.insert(&pool).await.unwrap());
                sqlx::query("UPDATE issue_comment_deliveries SET state = ? WHERE comment_id = ?")
                    .bind(scenario)
                    .bind(wakeup.id)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            let blocked = [
                "pinned",
                "agent",
                "dropped-agent",
                "poller",
                "dropped-poller",
                "pending",
                "dispatching",
            ]
            .contains(&scenario);
            assert_eq!(
                Workspace::try_archive_automatically(&pool, id)
                    .await
                    .unwrap(),
                !blocked,
                "{scenario}"
            );
            assert_eq!(
                Workspace::find_by_id(&pool, id)
                    .await
                    .unwrap()
                    .unwrap()
                    .archived,
                !blocked,
                "{scenario}"
            );
            if blocked {
                // Deferred requests become eligible after every blocker clears.
                Workspace::update(&pool, id, None, Some(false), None)
                    .await
                    .unwrap();
                sqlx::query(
                    "UPDATE execution_processes SET status = 'completed' WHERE session_id = ?",
                )
                .bind(session_id)
                .execute(&pool)
                .await
                .unwrap();
                sqlx::query("UPDATE issue_comment_deliveries SET state = 'cancelled' WHERE workspace_id = ?")
                    .bind(id).execute(&pool).await.unwrap();
                assert!(
                    Workspace::try_archive_automatically(&pool, id)
                        .await
                        .unwrap(),
                    "{scenario}"
                );
            }
            assert!(
                !Workspace::try_archive_automatically(&pool, id)
                    .await
                    .unwrap(),
                "already archived: {scenario}"
            );
        }
        assert!(
            !Workspace::try_archive_automatically(&pool, Uuid::new_v4())
                .await
                .unwrap()
        );
        pool.close().await;
        assert!(
            Workspace::try_archive_automatically(&pool, Uuid::new_v4())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn explicit_unarchive_acknowledges_old_events_in_both_race_orders() {
        let pool = test_pool().await;
        for archive_first in [true, false] {
            let id = Uuid::new_v4();
            Workspace::create(
                &pool,
                &CreateWorkspace {
                    branch: id.to_string(),
                    name: None,
                },
                id,
            )
            .await
            .unwrap();
            let old = Utc::now() - chrono::Duration::minutes(1);
            if archive_first {
                Workspace::record_archive_intent(&pool, id, "old", "issue_done", old)
                    .await
                    .unwrap();
                assert!(
                    Workspace::try_archive_automatically(&pool, id)
                        .await
                        .unwrap()
                );
            }
            Workspace::update(&pool, id, Some(false), None, None)
                .await
                .unwrap();
            // A remote read started before unarchive may complete afterwards.
            Workspace::record_archive_intent(&pool, id, "old", "issue_done", old)
                .await
                .unwrap();
            assert!(
                !Workspace::try_archive_automatically(&pool, id)
                    .await
                    .unwrap()
            );
            assert!(Workspace::archive_provenance(&pool, id).await.unwrap()[0].acknowledged);
            Workspace::record_archive_intent(
                &pool,
                id,
                "new",
                "pr_merged",
                Utc::now() + chrono::Duration::seconds(1),
            )
            .await
            .unwrap();
            assert!(
                Workspace::try_archive_automatically(&pool, id)
                    .await
                    .unwrap()
            );
        }
    }

    #[tokio::test]
    async fn merge_then_schedule_reactivates_and_holds_until_last_cancellation() {
        use crate::models::{
            session::{CreateSession, Session},
            wakeup::Wakeup,
        };
        let pool = test_pool().await;
        let id = Uuid::new_v4();
        Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "timer".into(),
                name: None,
            },
            id,
        )
        .await
        .unwrap();
        let sid = Uuid::new_v4();
        Session::create(
            &pool,
            &CreateSession {
                executor: None,
                name: None,
            },
            sid,
            id,
        )
        .await
        .unwrap();
        Workspace::record_archive_intent(&pool, id, "merge", "pr_merged", Utc::now())
            .await
            .unwrap();
        assert!(
            Workspace::try_archive_automatically(&pool, id)
                .await
                .unwrap()
        );
        let row = Wakeup {
            id: Uuid::new_v4(),
            workspace_id: id,
            session_id: sid,
            fire_at: Utc::now() + chrono::Duration::minutes(1),
            prompt: "exact stored follow-up".into(),
            poller_id: None,
            receipt_path: None,
            trigger_context: None,
            created_at: Utc::now(),
            capacity_retry_of: None,
            capacity_attempt: None,
        };
        assert!(row.insert(&pool).await.unwrap());
        assert!(
            !Workspace::find_by_id(&pool, id)
                .await
                .unwrap()
                .unwrap()
                .archived
        );
        assert!(
            !Workspace::try_archive_automatically(&pool, id)
                .await
                .unwrap()
        );
        assert_eq!(
            Wakeup::find(&pool, row.id).await.unwrap().unwrap().prompt,
            "exact stored follow-up"
        );
        let second = Wakeup {
            id: Uuid::new_v4(),
            ..row.clone()
        };
        assert!(second.insert(&pool).await.unwrap());
        assert!(Wakeup::cancel(&pool, row.id, "operator").await.unwrap());
        assert!(
            !Workspace::try_archive_automatically(&pool, id)
                .await
                .unwrap()
        );
        assert!(Wakeup::cancel(&pool, second.id, "operator").await.unwrap());
        assert!(
            Workspace::try_archive_automatically(&pool, id)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn replacement_remote_event_remains_in_retry_set() {
        let pool = test_pool().await;
        let id = Uuid::new_v4();
        Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "replacement".into(),
                name: None,
            },
            id,
        )
        .await
        .unwrap();
        Workspace::record_archive_intent(&pool, id, "old", "issue_done", Utc::now())
            .await
            .unwrap();
        Workspace::update(&pool, id, None, Some(true), None)
            .await
            .unwrap();
        Workspace::record_archive_intent(&pool, id, "replacement", "issue_cancelled", Utc::now())
            .await
            .unwrap();
        Workspace::acknowledge_archive_intent(&pool, id, "old")
            .await
            .unwrap();
        assert!(
            Workspace::pending_archive_workspaces(&pool)
                .await
                .unwrap()
                .contains(&id)
        );
        Workspace::update(&pool, id, None, Some(false), None)
            .await
            .unwrap();
        assert!(
            Workspace::try_archive_automatically(&pool, id)
                .await
                .unwrap()
        );
        let events = Workspace::archive_provenance(&pool, id).await.unwrap();
        assert!(
            events
                .iter()
                .find(|e| e.trigger_key == "replacement")
                .unwrap()
                .archived_at
                .is_some()
        );
    }

    #[tokio::test]
    async fn remote_outage_blocks_only_remote_intents() {
        let pool = test_pool().await;
        let id = Uuid::new_v4();
        Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "offline".into(),
                name: None,
            },
            id,
        )
        .await
        .unwrap();
        Workspace::record_archive_intent(&pool, id, "remote", "issue_done", Utc::now())
            .await
            .unwrap();
        assert!(
            !Workspace::try_archive_with_remote_intents(&pool, id, false)
                .await
                .unwrap()
        );
        Workspace::record_archive_intent(&pool, id, "local", "pr_merged", Utc::now())
            .await
            .unwrap();
        assert!(
            Workspace::try_archive_with_remote_intents(&pool, id, false)
                .await
                .unwrap()
        );
        let events = Workspace::archive_provenance(&pool, id).await.unwrap();
        assert!(
            events
                .iter()
                .find(|e| e.trigger_key == "remote")
                .unwrap()
                .archived_at
                .is_none()
        );
        assert!(
            events
                .iter()
                .find(|e| e.trigger_key == "local")
                .unwrap()
                .archived_at
                .is_some()
        );
    }

    #[tokio::test]
    async fn withdrawn_remote_intent_cannot_archive_after_hold_releases() {
        let pool = test_pool().await;
        let id = Uuid::new_v4();
        Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "withdrawn".into(),
                name: None,
            },
            id,
        )
        .await
        .unwrap();
        Workspace::record_archive_intent(&pool, id, "remote-event", "issue_done", Utc::now())
            .await
            .unwrap();
        Workspace::update(&pool, id, None, Some(true), None)
            .await
            .unwrap();
        assert!(
            !Workspace::try_archive_automatically(&pool, id)
                .await
                .unwrap()
        );
        Workspace::acknowledge_archive_intent(&pool, id, "remote-event")
            .await
            .unwrap();
        Workspace::update(&pool, id, None, Some(false), None)
            .await
            .unwrap();
        assert!(
            !Workspace::try_archive_automatically(&pool, id)
                .await
                .unwrap()
        );
        assert!(
            !Workspace::pending_archive_workspaces(&pool)
                .await
                .unwrap()
                .contains(&id)
        );
    }

    #[tokio::test]
    async fn refused_timer_does_not_unarchive_or_create_delivery() {
        use crate::models::{
            session::{CreateSession, Session},
            wakeup::Wakeup,
        };
        let pool = test_pool().await;
        let id = Uuid::new_v4();
        Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "limit".into(),
                name: None,
            },
            id,
        )
        .await
        .unwrap();
        let sid = Uuid::new_v4();
        Session::create(
            &pool,
            &CreateSession {
                executor: None,
                name: None,
            },
            sid,
            id,
        )
        .await
        .unwrap();
        let mut row = Wakeup {
            id: Uuid::new_v4(),
            workspace_id: id,
            session_id: sid,
            fire_at: Utc::now(),
            prompt: "continue".into(),
            poller_id: None,
            receipt_path: None,
            trigger_context: None,
            created_at: Utc::now(),
            capacity_retry_of: None,
            capacity_attempt: None,
        };
        for _ in 0..8 {
            row.id = Uuid::new_v4();
            assert!(row.insert(&pool).await.unwrap());
        }
        Workspace::set_archived(&pool, id, true).await.unwrap();
        row.id = Uuid::new_v4();
        assert!(!row.insert(&pool).await.unwrap());
        assert!(
            Workspace::find_by_id(&pool, id)
                .await
                .unwrap()
                .unwrap()
                .archived
        );
        assert!(Wakeup::find(&pool, row.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn manual_archive_still_overrides_pinning() {
        let pool = test_pool().await;
        let id = Uuid::new_v4();
        Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "manual".into(),
                name: None,
            },
            id,
        )
        .await
        .unwrap();
        Workspace::update(&pool, id, None, Some(true), None)
            .await
            .unwrap();
        assert!(
            !Workspace::try_archive_automatically(&pool, id)
                .await
                .unwrap()
        );
        Workspace::set_archived(&pool, id, true).await.unwrap();
        assert!(
            Workspace::find_by_id(&pool, id)
                .await
                .unwrap()
                .unwrap()
                .archived
        );
    }

    #[tokio::test]
    async fn creation_lifecycle_has_a_single_claim_and_terminal_state() {
        let pool = test_pool().await;
        let workspace = Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "vk/background-create-test".to_string(),
                name: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();

        assert_eq!(workspace.creation_status, WorkspaceCreationStatus::Ready);
        assert!(
            Workspace::queue_creation(&pool, workspace.id)
                .await
                .unwrap()
        );
        assert!(
            Workspace::claim_creation(&pool, workspace.id)
                .await
                .unwrap()
        );
        assert!(
            !Workspace::claim_creation(&pool, workspace.id)
                .await
                .unwrap()
        );
        assert!(
            Workspace::finish_creation(&pool, workspace.id)
                .await
                .unwrap()
        );
        assert!(
            !Workspace::fail_creation(&pool, workspace.id, "late failure")
                .await
                .unwrap()
        );

        let workspace = Workspace::find_by_id(&pool, workspace.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(workspace.creation_status, WorkspaceCreationStatus::Ready);
        assert_eq!(workspace.creation_error, None);
    }

    #[tokio::test]
    async fn startup_reconciliation_fails_unfinished_creation_without_execution() {
        let pool = test_pool().await;
        let workspace = Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "vk/interrupted-create-test".to_string(),
                name: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        Workspace::queue_creation(&pool, workspace.id)
            .await
            .unwrap();
        Workspace::claim_creation(&pool, workspace.id)
            .await
            .unwrap();

        assert_eq!(
            Workspace::fail_unfinished_creations(&pool).await.unwrap(),
            1
        );
        let workspace = Workspace::find_by_id(&pool, workspace.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(workspace.creation_status, WorkspaceCreationStatus::Failed);
        assert!(workspace.creation_error.unwrap().contains("server restart"));
    }

    #[tokio::test]
    async fn remote_project_id_round_trips_and_clears() {
        let pool = test_pool().await;
        let ws = Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "vk/remote-project-id-test".to_string(),
                name: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();

        // New workspaces start unlinked.
        assert_eq!(
            Workspace::get_remote_project_id(&pool, ws.id)
                .await
                .unwrap(),
            None
        );

        let remote_project_id = Uuid::new_v4();
        Workspace::set_remote_project_id(&pool, ws.id, Some(remote_project_id))
            .await
            .unwrap();
        assert_eq!(
            Workspace::get_remote_project_id(&pool, ws.id)
                .await
                .unwrap(),
            Some(remote_project_id)
        );

        // Unlinking clears the stored id.
        Workspace::set_remote_project_id(&pool, ws.id, None)
            .await
            .unwrap();
        assert_eq!(
            Workspace::get_remote_project_id(&pool, ws.id)
                .await
                .unwrap(),
            None
        );

        // Unknown workspaces resolve to None rather than erroring.
        assert_eq!(
            Workspace::get_remote_project_id(&pool, Uuid::new_v4())
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn heavy_counts_cover_the_activity_window_archive_and_exclusion() {
        use crate::models::session::{CreateSession, Session};

        let pool = test_pool().await;
        let now = Utc::now();
        let worker_id = Uuid::new_v4();
        WorkerNode::upsert_heartbeat(
            &pool,
            &UpsertWorkerNode {
                id: worker_id,
                hostname: "think5".into(),
                worker_version: "1".into(),
                vibe_version: "1".into(),
                capabilities: serde_json::json!({}),
                resource_snapshot: serde_json::json!({}),
                labels: serde_json::json!({}),
                mount_status: WorkerMountStatus::Healthy,
                mount_message: None,
                heartbeat_at: now,
                lease_expires_at: now + chrono::Duration::seconds(30),
            },
        )
        .await
        .unwrap();
        let heavy = serde_json::json!({"resource_class": "heavy"});
        let normal = serde_json::json!({"resource_class": "normal"});

        let place = |constraints: serde_json::Value| {
            let pool = pool.clone();
            async move {
                let workspace = Workspace::create(
                    &pool,
                    &CreateWorkspace {
                        branch: format!("vk/heavy-{}", Uuid::new_v4()),
                        name: None,
                    },
                    Uuid::new_v4(),
                )
                .await
                .unwrap();
                assert!(
                    WorkspacePlacement::reserve(
                        &pool,
                        workspace.id,
                        worker_id,
                        None,
                        Some(&constraints),
                        Some("automatic"),
                    )
                    .await
                    .unwrap()
                );
                workspace.id
            }
        };
        let age = |id: Uuid, hours: i64| {
            let pool = pool.clone();
            async move {
                sqlx::query("UPDATE workspaces SET placed_at = datetime('now', ?) WHERE id = ?")
                    .bind(format!("-{hours} hours"))
                    .bind(id)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
        };
        let since = now - chrono::Duration::hours(2);
        let count = || {
            let pool = pool.clone();
            async move {
                WorkspacePlacement::heavy_counts_by_worker(&pool, since, None)
                    .await
                    .unwrap()
                    .get(&worker_id)
                    .copied()
                    .unwrap_or(0)
            }
        };

        // Recently placed heavy workspace counts; a normal one never does.
        let fresh = place(heavy.clone()).await;
        place(normal).await;
        assert_eq!(count().await, 1);

        // Placed long ago with no activity: no longer counts.
        let stale = place(heavy.clone()).await;
        age(stale, 5).await;
        assert_eq!(count().await, 1);

        // An old placement with a running execution counts again.
        let session_id = Uuid::new_v4();
        Session::create(
            &pool,
            &CreateSession {
                executor: None,
                name: None,
            },
            session_id,
            stale,
        )
        .await
        .unwrap();
        let execution_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO execution_processes (id, session_id, run_reason, status, started_at)
             VALUES (?, ?, 'codingagent', 'running', datetime('now', '-4 hours'))",
        )
        .bind(execution_id)
        .bind(session_id)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(count().await, 2);

        // Exclusion leaves out the workspace being re-placed.
        assert_eq!(
            WorkspacePlacement::heavy_counts_by_worker(&pool, since, Some(fresh))
                .await
                .unwrap()
                .get(&worker_id)
                .copied(),
            Some(1)
        );

        // A claimed affinity migration counts on its target worker too.
        let target_id = Uuid::new_v4();
        WorkerNode::upsert_heartbeat(
            &pool,
            &UpsertWorkerNode {
                id: target_id,
                hostname: "think1".into(),
                worker_version: "1".into(),
                vibe_version: "1".into(),
                capabilities: serde_json::json!({}),
                resource_snapshot: serde_json::json!({}),
                labels: serde_json::json!({}),
                mount_status: WorkerMountStatus::Healthy,
                mount_message: None,
                heartbeat_at: now,
                lease_expires_at: now + chrono::Duration::seconds(30),
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO workspace_affinity_operations
               (operation_id, workspace_id, restart_running, selected_worker_node_id)
             VALUES (?, ?, 0, ?)",
        )
        .bind(Uuid::new_v4())
        .bind(fresh)
        .bind(target_id)
        .execute(&pool)
        .await
        .unwrap();
        let counts = WorkspacePlacement::heavy_counts_by_worker(&pool, since, None)
            .await
            .unwrap();
        assert_eq!(counts.get(&target_id), Some(&1));
        assert_eq!(counts.get(&worker_id), Some(&2));

        // A legacy workspace (no stored demand) moving under a claim that
        // carries heavy demand counts on its target too.
        let legacy_moving = place(serde_json::Value::Null).await;
        sqlx::query("UPDATE workspaces SET placement_constraints = NULL WHERE id = ?")
            .bind(legacy_moving)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO workspace_affinity_operations
               (operation_id, workspace_id, restart_running, selected_worker_node_id,
                placement_constraints)
             VALUES (?, ?, 0, ?, ?)",
        )
        .bind(Uuid::new_v4())
        .bind(legacy_moving)
        .bind(target_id)
        .bind(sqlx::types::Json(&heavy))
        .execute(&pool)
        .await
        .unwrap();
        let counts = WorkspacePlacement::heavy_counts_by_worker(&pool, since, None)
            .await
            .unwrap();
        assert_eq!(counts.get(&target_id), Some(&2));
        assert_eq!(counts.get(&worker_id), Some(&2), "stored demand is absent");
        sqlx::query("UPDATE workspaces SET archived = TRUE WHERE id = ?")
            .bind(legacy_moving)
            .execute(&pool)
            .await
            .unwrap();

        // An abandoned claim (no source execution, idle past the expiry
        // threshold) reserves nothing.
        sqlx::query(
            "UPDATE workspace_affinity_operations
             SET updated_at = datetime('now', '-11 minutes')",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            WorkspacePlacement::heavy_counts_by_worker(&pool, since, None)
                .await
                .unwrap()
                .get(&target_id),
            None
        );

        // A restart migration awaiting recovery keeps reserving its target
        // however long recovery takes.
        sqlx::query(
            "UPDATE workspace_affinity_operations
             SET restart_running = 1, source_execution_id = NULL,
                 updated_at = datetime('now', '-5 hours')",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            WorkspacePlacement::heavy_counts_by_worker(&pool, since, None)
                .await
                .unwrap()
                .get(&target_id),
            None,
            "a restart claim without a source execution can be expired"
        );
        sqlx::query("UPDATE workspace_affinity_operations SET source_execution_id = ?")
            .bind(execution_id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            WorkspacePlacement::heavy_counts_by_worker(&pool, since, None)
                .await
                .unwrap()
                .get(&target_id),
            Some(&1),
            "a restart claim awaiting recovery reserves its target"
        );

        // Legacy placements get their scheduled demand recorded on a
        // successful move, and never overwrite stored demand.
        let legacy = place(serde_json::Value::Null).await;
        sqlx::query("UPDATE workspaces SET placement_constraints = NULL WHERE id = ?")
            .bind(legacy)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            WorkspacePlacement::reassign(
                &pool,
                legacy,
                Some(worker_id),
                worker_id,
                None,
                "automatic worker affinity update",
                Some(&heavy),
            )
            .await
            .unwrap()
        );
        assert!(
            WorkspacePlacement::reassign(
                &pool,
                legacy,
                Some(worker_id),
                worker_id,
                None,
                "automatic worker affinity update",
                Some(&serde_json::json!({"resource_class": "normal"})),
            )
            .await
            .unwrap()
        );
        assert_eq!(
            WorkspacePlacement::find(&pool, legacy)
                .await
                .unwrap()
                .unwrap()
                .placement_constraints
                .map(|value| value.0),
            Some(heavy.clone())
        );
        assert_eq!(count().await, 3);
        sqlx::query("UPDATE workspaces SET archived = TRUE WHERE id = ?")
            .bind(legacy)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE workspace_affinity_operations SET status = 'completed'")
            .execute(&pool)
            .await
            .unwrap();

        // Archived workspaces never count.
        sqlx::query("UPDATE workspaces SET archived = TRUE WHERE id = ?")
            .bind(fresh)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(count().await, 1);
    }

    #[tokio::test]
    async fn placement_is_sticky_and_transitions_forward() {
        let pool = test_pool().await;
        let workspace = Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "vk/cluster-placement-test".to_string(),
                name: None,
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        let now = Utc::now();
        let worker_id = Uuid::new_v4();
        WorkerNode::upsert_heartbeat(
            &pool,
            &UpsertWorkerNode {
                id: worker_id,
                hostname: "think3".into(),
                worker_version: "1".into(),
                vibe_version: "1".into(),
                capabilities: serde_json::json!({}),
                resource_snapshot: serde_json::json!({}),
                labels: serde_json::json!({}),
                mount_status: WorkerMountStatus::Healthy,
                mount_message: None,
                heartbeat_at: now,
                lease_expires_at: now + chrono::Duration::seconds(30),
            },
        )
        .await
        .unwrap();

        assert!(
            WorkspacePlacement::reserve(
                &pool,
                workspace.id,
                worker_id,
                None,
                None,
                Some("automatic"),
            )
            .await
            .unwrap()
        );
        assert!(
            !WorkspacePlacement::reserve(&pool, workspace.id, Uuid::new_v4(), None, None, None,)
                .await
                .unwrap()
        );
        assert!(
            WorkspacePlacement::transition(
                &pool,
                workspace.id,
                WorkspacePlacementState::Reserved,
                WorkspacePlacementState::Provisioning,
                None,
            )
            .await
            .unwrap()
        );
        assert!(
            WorkspacePlacement::transition(
                &pool,
                workspace.id,
                WorkspacePlacementState::Provisioning,
                WorkspacePlacementState::Ready,
                Some("provisioned"),
            )
            .await
            .unwrap()
        );

        let placement = WorkspacePlacement::find(&pool, workspace.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(placement.worker_node_id, Some(worker_id));
        assert_eq!(placement.placement_state, WorkspacePlacementState::Ready);
        assert_eq!(placement.placement_reason.as_deref(), Some("provisioned"));

        let replacement_id = Uuid::new_v4();
        WorkerNode::upsert_heartbeat(
            &pool,
            &UpsertWorkerNode {
                id: replacement_id,
                hostname: "think4".into(),
                worker_version: "1".into(),
                vibe_version: "1".into(),
                capabilities: serde_json::json!({}),
                resource_snapshot: serde_json::json!({}),
                labels: serde_json::json!({}),
                mount_status: WorkerMountStatus::Healthy,
                mount_message: None,
                heartbeat_at: now,
                lease_expires_at: now + chrono::Duration::seconds(30),
            },
        )
        .await
        .unwrap();
        assert!(
            WorkspacePlacement::reassign(
                &pool,
                workspace.id,
                Some(worker_id),
                replacement_id,
                Some(replacement_id),
                "manual worker affinity update",
                None,
            )
            .await
            .unwrap()
        );
        assert!(
            !WorkspacePlacement::reassign(
                &pool,
                workspace.id,
                Some(worker_id),
                worker_id,
                Some(worker_id),
                "stale update",
                None,
            )
            .await
            .unwrap()
        );
        let reassigned = WorkspacePlacement::find(&pool, workspace.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reassigned.worker_node_id, Some(replacement_id));
        assert_eq!(reassigned.requested_worker_node_id, Some(replacement_id));

        assert!(
            WorkspacePlacement::reassign_to_coordinator(
                &pool,
                workspace.id,
                Some(replacement_id),
                "coordinator affinity update",
            )
            .await
            .unwrap()
        );
        assert!(
            !WorkspacePlacement::reassign_to_coordinator(
                &pool,
                workspace.id,
                Some(worker_id),
                "stale coordinator update",
            )
            .await
            .unwrap()
        );
        assert!(
            WorkspacePlacement::reassign_to_coordinator(
                &pool,
                workspace.id,
                None,
                "coordinator affinity recovery",
            )
            .await
            .unwrap()
        );
        let local = WorkspacePlacement::find(&pool, workspace.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(local.worker_node_id, None);
        assert_eq!(local.requested_worker_node_id, None);
        assert_eq!(local.placement_state, WorkspacePlacementState::Local);
        assert_eq!(
            local.placement_reason.as_deref(),
            Some("coordinator affinity recovery")
        );
    }

    #[test]
    fn best_matching_container_ref_prefers_deepest_match() {
        let broad_id = Uuid::new_v4();
        let exact_id = Uuid::new_v4();
        let selected = Workspace::best_matching_container_ref(
            "/tmp/ws/repo/packages/app",
            [(broad_id, "/tmp"), (exact_id, "/tmp/ws")].into_iter(),
        );

        assert_eq!(selected, Some(exact_id));
    }

    #[test]
    fn best_matching_container_ref_supports_parent_request_path() {
        let workspace_id = Uuid::new_v4();
        let selected = Workspace::best_matching_container_ref(
            "/tmp/ws/repo",
            [(workspace_id, "/tmp/ws/repo/packages/app")].into_iter(),
        );

        assert_eq!(selected, Some(workspace_id));
    }

    #[test]
    fn best_matching_container_ref_ignores_unrelated_paths() {
        let workspace_id = Uuid::new_v4();
        let selected = Workspace::best_matching_container_ref(
            "/tmp/other/path",
            [(workspace_id, "/tmp/ws")].into_iter(),
        );

        assert_eq!(selected, None);
    }
}
