use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use executors::{
    actions::{ExecutorAction, ExecutorActionType},
    profile::ExecutorProfileId,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{FromRow, SqlitePool, Type};
use thiserror::Error;
use ts_rs::TS;
use uuid::Uuid;

use super::{
    execution_process_repo_state::{CreateExecutionProcessRepoState, ExecutionProcessRepoState},
    repo::Repo,
    session::Session,
    workspace::Workspace,
    workspace_repo::WorkspaceRepo,
};

#[derive(Debug, Error)]
pub enum ExecutionProcessError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("Execution process not found")]
    ExecutionProcessNotFound,
    #[error("Failed to create execution process: {0}")]
    CreateFailed(String),
    #[error("Failed to update execution process: {0}")]
    UpdateFailed(String),
    #[error("Invalid executor action format")]
    InvalidExecutorAction,
    #[error("Validation error: {0}")]
    ValidationError(String),
}

/// A follow-up either starts a process or is accepted by the session queue.
/// Keep the existing process wire shape for started turns; never return a
/// successful null payload (MCP treats that as missing data).
#[derive(Debug, Serialize, Deserialize, TS)]
#[serde(untagged)]
pub enum FollowUpResult {
    Started(Box<ExecutionProcess>),
    Queued { queued: bool },
}

impl FollowUpResult {
    pub fn into_execution(self) -> Option<ExecutionProcess> {
        match self {
            Self::Started(process) => Some(*process),
            Self::Queued { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Type, Serialize, Deserialize, PartialEq, TS)]
#[sqlx(type_name = "execution_process_status", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
#[ts(use_ts_enum)]
pub enum ExecutionProcessStatus {
    Running,
    Completed,
    Failed,
    Killed,
    /// Stopped by a server shutdown/restart (e.g. a deploy), not by the user
    /// or a failure. Interrupted coding-agent runs can be resumed.
    Interrupted,
    /// The coordinator cannot verify the terminal state of a remote process.
    Indeterminate,
}

#[derive(Debug, Clone, Type, Serialize, Deserialize, PartialEq, TS)]
#[sqlx(type_name = "execution_process_run_reason", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum ExecutionProcessRunReason {
    SetupScript,
    CleanupScript,
    ArchiveScript,
    CodingAgent,
    DevServer,
    /// Agent-requested long-lived helper (watcher, tunnel, log follower).
    /// Spawned by the server in its own process group so it survives the
    /// turn-end process-group reap while staying tracked and stoppable.
    BackgroundHelper,
}

impl ExecutionProcessRunReason {
    /// Whether the process outlives the turn/attempt that started it: it is
    /// detached across server restarts (raw-log output, boot re-adoption by
    /// pgid) and never finalizes the execution context.
    pub fn is_persistent(&self) -> bool {
        matches!(self, Self::DevServer | Self::BackgroundHelper)
    }
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize, TS)]
pub struct ExecutionProcess {
    pub id: Uuid,
    pub session_id: Uuid,
    pub run_reason: ExecutionProcessRunReason,
    #[ts(type = "ExecutorAction")]
    pub executor_action: sqlx::types::Json<ExecutorActionField>,
    pub status: ExecutionProcessStatus,
    pub exit_code: Option<i64>,
    /// OS process group id of the spawned child, used to clean up orphaned
    /// process groups after a server crash. Not meaningful across machines.
    pub pgid: Option<i64>,
    /// dropped: true if this process is excluded from the current
    /// history view (due to restore/trimming). Hidden from logs/timeline;
    /// still listed in the Processes tab.
    pub dropped: bool,
    pub started_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize, TS)]
pub struct CreateExecutionProcess {
    pub session_id: Uuid,
    pub executor_action: ExecutorAction,
    pub run_reason: ExecutionProcessRunReason,
}

#[derive(Debug)]
pub struct ExecutionContext {
    pub execution_process: ExecutionProcess,
    pub session: Session,
    pub workspace: Workspace,
    pub repos: Vec<Repo>,
}

/// Summary info about the latest execution process for a workspace
#[derive(Debug, Clone, FromRow)]
pub struct LatestProcessInfo {
    pub workspace_id: Uuid,
    pub execution_process_id: Uuid,
    pub session_id: Uuid,
    pub status: ExecutionProcessStatus,
    pub completed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ExecutorActionField {
    ExecutorAction(ExecutorAction),
    Other(Value),
}

#[derive(Debug, Clone)]
pub struct MissingBeforeContext {
    pub id: Uuid,
    pub session_id: Uuid,
    pub workspace_id: Uuid,
    pub repo_id: Uuid,
    pub prev_after_head_commit: Option<String>,
    pub target_branch: String,
    pub repo_path: Option<String>,
}

/// A coding-agent execution found by prompt marker.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MarkedTurn {
    pub id: Uuid,
    pub status: ExecutionProcessStatus,
    pub launched: bool,
    /// Handed to a worker that never confirmed acceptance: the agent may or
    /// may not be running there, so this is neither evidence nor its absence.
    pub uncertain: bool,
}

impl ExecutionProcess {
    /// Find execution process by ID
    pub async fn find_by_id(pool: &SqlitePool, id: Uuid) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as!(
            ExecutionProcess,
            r#"SELECT
                    ep.id as "id!: Uuid",
                    ep.session_id as "session_id!: Uuid",
                    ep.run_reason as "run_reason!: ExecutionProcessRunReason",
                    ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>",
                    ep.status as "status!: ExecutionProcessStatus",
                    ep.exit_code,
                    ep.pgid,
                    ep.dropped as "dropped!: bool",
                    ep.started_at as "started_at!: DateTime<Utc>",
                    ep.completed_at as "completed_at?: DateTime<Utc>",
                    ep.created_at as "created_at!: DateTime<Utc>",
                    ep.updated_at as "updated_at!: DateTime<Utc>"
               FROM execution_processes ep WHERE ep.id = ?"#,
            id
        )
        .fetch_optional(pool)
        .await
    }

    /// Context for backfilling before_head_commit for legacy rows
    /// List processes that have after_head_commit set but missing before_head_commit, with join context
    pub async fn list_missing_before_context(
        pool: &SqlitePool,
    ) -> Result<Vec<MissingBeforeContext>, sqlx::Error> {
        let rows = sqlx::query!(
            r#"SELECT
                ep.id                         as "id!: Uuid",
                ep.session_id                 as "session_id!: Uuid",
                s.workspace_id                as "workspace_id!: Uuid",
                eprs.repo_id                  as "repo_id!: Uuid",
                eprs.after_head_commit        as after_head_commit,
                prev.after_head_commit        as prev_after_head_commit,
                wr.target_branch              as "target_branch!",
                r.path                        as repo_path
            FROM execution_processes ep
            JOIN sessions s ON s.id = ep.session_id
            JOIN execution_process_repo_states eprs ON eprs.execution_process_id = ep.id
            JOIN repos r ON r.id = eprs.repo_id
            JOIN workspaces w ON w.id = s.workspace_id
            JOIN workspace_repos wr ON wr.workspace_id = w.id AND wr.repo_id = eprs.repo_id
            LEFT JOIN execution_process_repo_states prev
              ON prev.execution_process_id = (
                   SELECT id FROM execution_processes
                     WHERE session_id = ep.session_id
                       AND created_at < ep.created_at
                     ORDER BY created_at DESC
                     LIMIT 1
               )
              AND prev.repo_id = eprs.repo_id
            WHERE eprs.before_head_commit IS NULL
              AND eprs.after_head_commit IS NOT NULL"#
        )
        .fetch_all(pool)
        .await?;

        let result = rows
            .into_iter()
            .map(|r| MissingBeforeContext {
                id: r.id,
                session_id: r.session_id,
                workspace_id: r.workspace_id,
                repo_id: r.repo_id,
                prev_after_head_commit: r.prev_after_head_commit,
                target_branch: r.target_branch,
                repo_path: Some(r.repo_path),
            })
            .collect();
        Ok(result)
    }

    /// Find execution process by rowid
    pub async fn find_by_rowid(pool: &SqlitePool, rowid: i64) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as!(
            ExecutionProcess,
            r#"SELECT
                    ep.id as "id!: Uuid",
                    ep.session_id as "session_id!: Uuid",
                    ep.run_reason as "run_reason!: ExecutionProcessRunReason",
                    ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>",
                    ep.status as "status!: ExecutionProcessStatus",
                    ep.exit_code,
                    ep.pgid,
                    ep.dropped as "dropped!: bool",
                    ep.started_at as "started_at!: DateTime<Utc>",
                    ep.completed_at as "completed_at?: DateTime<Utc>",
                    ep.created_at as "created_at!: DateTime<Utc>",
                    ep.updated_at as "updated_at!: DateTime<Utc>"
               FROM execution_processes ep WHERE ep.rowid = ?"#,
            rowid
        )
        .fetch_optional(pool)
        .await
    }

    /// Find all execution processes for a session (optionally include soft-deleted)
    pub async fn find_by_session_id(
        pool: &SqlitePool,
        session_id: Uuid,
        show_soft_deleted: bool,
    ) -> Result<Vec<Self>, sqlx::Error> {
        sqlx::query_as!(
            ExecutionProcess,
            r#"SELECT
                      ep.id              as "id!: Uuid",
                      ep.session_id      as "session_id!: Uuid",
                      ep.run_reason      as "run_reason!: ExecutionProcessRunReason",
                      ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>",
                      ep.status          as "status!: ExecutionProcessStatus",
                      ep.exit_code,
                      ep.pgid,
                      ep.dropped as "dropped!: bool",
                      ep.started_at      as "started_at!: DateTime<Utc>",
                      ep.completed_at    as "completed_at?: DateTime<Utc>",
                      ep.created_at      as "created_at!: DateTime<Utc>",
                      ep.updated_at      as "updated_at!: DateTime<Utc>"
               FROM execution_processes ep
               WHERE ep.session_id = ?
                 AND (? OR ep.dropped = FALSE)
               ORDER BY ep.created_at ASC"#,
            session_id,
            show_soft_deleted
        )
        .fetch_all(pool)
        .await
    }

    /// Find running execution processes
    pub async fn find_running(pool: &SqlitePool) -> Result<Vec<Self>, sqlx::Error> {
        sqlx::query_as!(
            ExecutionProcess,
            r#"SELECT
                    ep.id as "id!: Uuid",
                    ep.session_id as "session_id!: Uuid",
                    ep.run_reason as "run_reason!: ExecutionProcessRunReason",
                    ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>",
                    ep.status as "status!: ExecutionProcessStatus",
                    ep.exit_code,
                    ep.pgid,
                    ep.dropped as "dropped!: bool",
                    ep.started_at as "started_at!: DateTime<Utc>",
                    ep.completed_at as "completed_at?: DateTime<Utc>",
                    ep.created_at as "created_at!: DateTime<Utc>",
                    ep.updated_at as "updated_at!: DateTime<Utc>"
               FROM execution_processes ep WHERE ep.status = 'running' ORDER BY ep.created_at ASC"#,
        )
        .fetch_all(pool)
        .await
    }

    /// The session's latest non-dropped coding-agent turn: its id, status and
    /// completion time. Used to derive whether the agent is running, waiting
    /// for input (last turn completed) or stopped.
    pub async fn latest_coding_agent_turn_for_session(
        pool: &SqlitePool,
        session_id: Uuid,
    ) -> Result<Option<(Uuid, ExecutionProcessStatus, Option<DateTime<Utc>>)>, sqlx::Error> {
        sqlx::query_as::<_, (Uuid, ExecutionProcessStatus, Option<DateTime<Utc>>)>(
            "SELECT id, status, completed_at FROM execution_processes \
             WHERE session_id = ? AND run_reason = 'codingagent' AND dropped = FALSE \
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(session_id)
        .fetch_optional(pool)
        .await
    }

    /// Coding-agent executions in a session whose stored action contains
    /// `marker` (e.g. an issue comment delivery marker), oldest first, with
    /// their status and whether the agent was actually launched. A row is
    /// written as soon as a start is attempted and survives a launch that
    /// failed or was cut off by a crash, so the row alone is not evidence.
    /// Launch evidence is durable: a local process group (`pgid`, never
    /// cleared), a worker job the worker accepted, or the vendor agent
    /// reporting its session id.
    pub async fn find_coding_agent_turns_with_marker(
        pool: &SqlitePool,
        session_id: Uuid,
        marker: &str,
    ) -> Result<Vec<MarkedTurn>, sqlx::Error> {
        sqlx::query_as::<_, MarkedTurn>(
            "SELECT ep.id, ep.status, \
               (ep.pgid IS NOT NULL \
                OR EXISTS (SELECT 1 FROM execution_worker_jobs j \
                           WHERE j.execution_process_id = ep.id AND j.accepted_at IS NOT NULL) \
                OR EXISTS (SELECT 1 FROM coding_agent_turns t \
                           WHERE t.execution_process_id = ep.id \
                           AND t.agent_session_id IS NOT NULL)) AS launched, \
               EXISTS (SELECT 1 FROM execution_worker_jobs j \
                       WHERE j.execution_process_id = ep.id) AS uncertain \
             FROM execution_processes ep \
             WHERE ep.session_id = ? AND ep.run_reason = 'codingagent' \
             AND instr(ep.executor_action, ?) > 0 ORDER BY ep.created_at ASC",
        )
        .bind(session_id)
        .bind(marker)
        .fetch_all(pool)
        .await
    }

    /// Include terminal executions: their monitors may still own finalization.
    pub async fn non_persistent_ids_for_session(
        pool: &SqlitePool,
        session_id: Uuid,
    ) -> Result<Vec<Uuid>, sqlx::Error> {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM execution_processes WHERE session_id = ? \
             AND run_reason NOT IN ('devserver', 'backgroundhelper')",
        )
        .bind(session_id)
        .fetch_all(pool)
        .await
    }

    pub async fn has_running_non_persistent_for_session(
        pool: &SqlitePool,
        session_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        Ok(Self::find_by_session_id(pool, session_id, true)
            .await?
            .iter()
            .any(|process| {
                process.status == ExecutionProcessStatus::Running
                    && !process.run_reason.is_persistent()
            }))
    }

    /// Check if there's a running coding agent process for a session
    pub async fn has_running_coding_agent_for_session(
        pool: &SqlitePool,
        session_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let count: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) as "count!: i64"
               FROM execution_processes ep
               WHERE ep.session_id = $1
                 AND ep.status = 'running'
                 AND ep.run_reason = 'codingagent'"#,
            session_id
        )
        .fetch_one(pool)
        .await?;
        Ok(count > 0)
    }

    /// Check if there are running processes (excluding persistent ones: dev
    /// servers and background helpers) for a workspace (across all sessions)
    pub async fn has_running_non_persistent_processes_for_workspace(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let count: i64 = sqlx::query_scalar!(
            r#"SELECT COUNT(*) as "count!: i64"
               FROM execution_processes ep
               JOIN sessions s ON ep.session_id = s.id
               WHERE s.workspace_id = $1
                 AND ep.status = 'running'
                 AND ep.run_reason NOT IN ('devserver', 'backgroundhelper')"#,
            workspace_id
        )
        .fetch_one(pool)
        .await?;
        Ok(count > 0)
    }

    /// Find running processes with the given run reason for a specific
    /// workspace (across all sessions)
    pub async fn find_running_by_workspace_and_run_reason(
        pool: &SqlitePool,
        workspace_id: Uuid,
        run_reason: &ExecutionProcessRunReason,
    ) -> Result<Vec<Self>, sqlx::Error> {
        sqlx::query_as!(
            ExecutionProcess,
            r#"
        SELECT
            ep.id as "id!: Uuid",
            ep.session_id as "session_id!: Uuid",
            ep.run_reason as "run_reason!: ExecutionProcessRunReason",
            ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>",
            ep.status as "status!: ExecutionProcessStatus",
            ep.exit_code,
            ep.pgid,
            ep.dropped as "dropped!: bool",
            ep.started_at as "started_at!: DateTime<Utc>",
            ep.completed_at as "completed_at?: DateTime<Utc>",
            ep.created_at as "created_at!: DateTime<Utc>",
            ep.updated_at as "updated_at!: DateTime<Utc>"
        FROM execution_processes ep
        JOIN sessions s ON ep.session_id = s.id
        WHERE s.workspace_id = ?
          AND ep.status = 'running'
          AND ep.run_reason = ?
        ORDER BY ep.created_at DESC
        "#,
            workspace_id,
            run_reason
        )
        .fetch_all(pool)
        .await
    }

    /// Find every running execution for a workspace, including lifecycle and
    /// persistent processes. Callers that move workspace ownership must use
    /// this complete view rather than assuming a fixed set of run reasons.
    pub async fn find_all_running_by_workspace(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<Vec<Self>, sqlx::Error> {
        sqlx::query_as::<_, ExecutionProcess>(
            r#"
        SELECT
            ep.id,
            ep.session_id,
            ep.run_reason,
            ep.executor_action,
            ep.status,
            ep.exit_code,
            ep.pgid,
            ep.dropped,
            ep.started_at,
            ep.completed_at,
            ep.created_at,
            ep.updated_at
        FROM execution_processes ep
        JOIN sessions s ON ep.session_id = s.id
        WHERE s.workspace_id = ?
          AND ep.status IN ('running', 'indeterminate')
        ORDER BY ep.created_at DESC
        "#,
        )
        .bind(workspace_id)
        .fetch_all(pool)
        .await
    }

    pub async fn find_running_coding_agents_by_workspace(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<Vec<Self>, sqlx::Error> {
        Self::find_running_by_workspace_and_run_reason(
            pool,
            workspace_id,
            &ExecutionProcessRunReason::CodingAgent,
        )
        .await
    }

    /// Find running dev servers for a specific workspace (across all sessions)
    pub async fn find_running_dev_servers_by_workspace(
        pool: &SqlitePool,
        workspace_id: Uuid,
    ) -> Result<Vec<Self>, sqlx::Error> {
        Self::find_running_by_workspace_and_run_reason(
            pool,
            workspace_id,
            &ExecutionProcessRunReason::DevServer,
        )
        .await
    }

    /// Find latest execution process by session and run reason
    /// Find latest execution process by workspace and run reason (across all sessions)
    pub async fn find_latest_by_workspace_and_run_reason(
        pool: &SqlitePool,
        workspace_id: Uuid,
        run_reason: &ExecutionProcessRunReason,
    ) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as!(
            ExecutionProcess,
            r#"SELECT
                    ep.id as "id!: Uuid",
                    ep.session_id as "session_id!: Uuid",
                    ep.run_reason as "run_reason!: ExecutionProcessRunReason",
                    ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>",
                    ep.status as "status!: ExecutionProcessStatus",
                    ep.exit_code,
                    ep.pgid,
                    ep.dropped as "dropped!: bool",
                    ep.started_at as "started_at!: DateTime<Utc>",
                    ep.completed_at as "completed_at?: DateTime<Utc>",
                    ep.created_at as "created_at!: DateTime<Utc>",
                    ep.updated_at as "updated_at!: DateTime<Utc>"
               FROM execution_processes ep
               JOIN sessions s ON ep.session_id = s.id
               WHERE s.workspace_id = ? AND ep.run_reason = ? AND ep.dropped = FALSE
               ORDER BY ep.created_at DESC LIMIT 1"#,
            workspace_id,
            run_reason
        )
        .fetch_optional(pool)
        .await
    }

    /// Create a new execution process
    ///
    /// Note: We intentionally avoid using a transaction here. SQLite update
    /// hooks fire during transactions (before commit), and the hook spawns an
    /// async task that queries `find_by_rowid` on a different connection.
    /// If we used a transaction, that query would not see the uncommitted row,
    /// causing the WebSocket event to be lost.
    pub async fn create(
        pool: &SqlitePool,
        data: &CreateExecutionProcess,
        process_id: Uuid,
        repo_states: &[CreateExecutionProcessRepoState],
    ) -> Result<Self, sqlx::Error> {
        Self::create_tracking_insert(pool, data, process_id, repo_states, None).await
    }

    /// Report when the prompt becomes durable, even if the later repository
    /// state writes or the readback fail. Restart admission uses this boundary
    /// to decide whether it must restore a claimed message.
    pub async fn create_tracking_insert(
        pool: &SqlitePool,
        data: &CreateExecutionProcess,
        process_id: Uuid,
        repo_states: &[CreateExecutionProcessRepoState],
        created: Option<&mut bool>,
    ) -> Result<Self, sqlx::Error> {
        let now = Utc::now();
        let executor_action_json = sqlx::types::Json(&data.executor_action);

        sqlx::query!(
            r#"INSERT INTO execution_processes (
                    id, session_id, run_reason, executor_action,
                    status, exit_code, started_at, completed_at, created_at, updated_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
            process_id,
            data.session_id,
            data.run_reason,
            executor_action_json,
            ExecutionProcessStatus::Running,
            None::<i64>,
            now,
            None::<DateTime<Utc>>,
            now,
            now
        )
        .execute(pool)
        .await?;

        if let Some(created) = created {
            *created = true;
        }
        ExecutionProcessRepoState::create_many(pool, process_id, repo_states).await?;

        Self::find_by_id(pool, process_id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)
    }

    pub async fn was_stopped(pool: &SqlitePool, id: Uuid) -> bool {
        if let Ok(exp_process) = Self::find_by_id(pool, id).await
            && exp_process.is_some_and(|ep| {
                ep.status == ExecutionProcessStatus::Killed
                    || ep.status == ExecutionProcessStatus::Interrupted
                    || ep.status == ExecutionProcessStatus::Completed
            })
        {
            return true;
        }
        false
    }

    /// Record the OS process group id of the spawned child
    pub async fn update_pgid(pool: &SqlitePool, id: Uuid, pgid: i64) -> Result<(), sqlx::Error> {
        sqlx::query!(
            r#"UPDATE execution_processes SET pgid = $1 WHERE id = $2"#,
            pgid,
            id
        )
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Update execution process status and completion info
    pub async fn update_completion(
        pool: &SqlitePool,
        id: Uuid,
        status: ExecutionProcessStatus,
        exit_code: Option<i64>,
    ) -> Result<(), sqlx::Error> {
        let completed_at = if matches!(status, ExecutionProcessStatus::Running) {
            None
        } else {
            Some(Utc::now())
        };

        sqlx::query!(
            r#"UPDATE execution_processes
               SET status = $1, exit_code = $2, completed_at = $3
               WHERE id = $4"#,
            status,
            exit_code,
            completed_at,
            id
        )
        .execute(pool)
        .await?;

        Ok(())
    }

    pub async fn complete_if_running(
        pool: &SqlitePool,
        id: Uuid,
        status: ExecutionProcessStatus,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE execution_processes SET status = ?, completed_at = datetime('now', 'subsec')
             WHERE id = ? AND status = 'running'",
        )
        .bind(status)
        .bind(id)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Record a terminal status for an execution that never launched.
    ///
    /// The write lands only while the row is still `running` and carries no
    /// launch evidence: no process group id and no worker job. One statement
    /// checks and writes, so it cannot overwrite a terminal state recorded by
    /// an exit monitor or worker tracker, and it cannot end a turn that a
    /// process or worker has picked up in the meantime. Returns whether the
    /// row changed.
    pub async fn terminalize_if_unlaunched(
        pool: &SqlitePool,
        id: Uuid,
        status: ExecutionProcessStatus,
    ) -> Result<bool, sqlx::Error> {
        if matches!(status, ExecutionProcessStatus::Running) {
            return Ok(false);
        }
        let result = sqlx::query(
            r#"UPDATE execution_processes
               SET status = ?, exit_code = NULL, completed_at = ?
               WHERE id = ?
                 AND status = 'running'
                 AND pgid IS NULL
                 AND NOT EXISTS (
                     SELECT 1 FROM execution_worker_jobs
                     WHERE execution_process_id = execution_processes.id
                 )"#,
        )
        .bind(status)
        .bind(Utc::now())
        .bind(id)
        .execute(pool)
        .await?;

        Ok(result.rows_affected() == 1)
    }

    pub fn executor_action(&self) -> Result<&ExecutorAction, anyhow::Error> {
        match &self.executor_action.0 {
            ExecutorActionField::ExecutorAction(action) => Ok(action),
            ExecutorActionField::Other(_) => Err(anyhow::anyhow!(
                "Executor action is not a valid ExecutorAction JSON object"
            )),
        }
    }

    /// Soft-drop processes at and after the specified boundary (inclusive)
    pub async fn drop_at_and_after(
        pool: &SqlitePool,
        session_id: Uuid,
        boundary_process_id: Uuid,
    ) -> Result<i64, sqlx::Error> {
        let result = sqlx::query!(
            r#"UPDATE execution_processes
               SET dropped = TRUE
             WHERE session_id = $1
               AND created_at >= (SELECT created_at FROM execution_processes WHERE id = $2)
               AND dropped = FALSE"#,
            session_id,
            boundary_process_id
        )
        .execute(pool)
        .await?;
        Ok(result.rows_affected() as i64)
    }

    /// Find the previous process's after_head_commit before the given boundary process
    /// for a specific repository
    pub async fn find_prev_after_head_commit(
        pool: &SqlitePool,
        session_id: Uuid,
        boundary_process_id: Uuid,
        repo_id: Uuid,
    ) -> Result<Option<String>, sqlx::Error> {
        let result = sqlx::query_scalar!(
            r#"SELECT eprs.after_head_commit
               FROM execution_process_repo_states eprs
               JOIN execution_processes ep ON ep.id = eprs.execution_process_id
              WHERE ep.session_id = $1
                AND eprs.repo_id = $2
                AND ep.created_at < (SELECT created_at FROM execution_processes WHERE id = $3)
              ORDER BY ep.created_at DESC
              LIMIT 1"#,
            session_id,
            repo_id,
            boundary_process_id
        )
        .fetch_optional(pool)
        .await?;
        Ok(result.flatten())
    }

    /// Get both the parent Workspace and Session for this execution process
    pub async fn parent_workspace_and_session(
        &self,
        pool: &SqlitePool,
    ) -> Result<Option<(Workspace, Session)>, sqlx::Error> {
        let session = match Session::find_by_id(pool, self.session_id).await? {
            Some(s) => s,
            None => return Ok(None),
        };
        let workspace = match Workspace::find_by_id(pool, session.workspace_id).await? {
            Some(w) => w,
            None => return Ok(None),
        };
        Ok(Some((workspace, session)))
    }

    /// Load execution context with related session, workspace, task, project, and repos
    pub async fn load_context(
        pool: &SqlitePool,
        exec_id: Uuid,
    ) -> Result<ExecutionContext, sqlx::Error> {
        let execution_process = Self::find_by_id(pool, exec_id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;

        let session = Session::find_by_id(pool, execution_process.session_id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;

        let workspace = Workspace::find_by_id(pool, session.workspace_id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;

        let repos = WorkspaceRepo::find_repos_for_workspace(pool, workspace.id).await?;

        Ok(ExecutionContext {
            execution_process,
            session,
            workspace,
            repos,
        })
    }

    /// Fetch the latest CodingAgent executor profile for a session.
    /// Returns None if no CodingAgent execution process exists for this session.
    pub async fn latest_executor_profile_for_session(
        pool: &SqlitePool,
        session_id: Uuid,
    ) -> Result<Option<ExecutorProfileId>, ExecutionProcessError> {
        // Find the latest CodingAgent execution process for this session
        let latest_execution_process = sqlx::query_as!(
            ExecutionProcess,
            r#"SELECT
                    ep.id as "id!: Uuid",
                    ep.session_id as "session_id!: Uuid",
                    ep.run_reason as "run_reason!: ExecutionProcessRunReason",
                    ep.executor_action as "executor_action!: sqlx::types::Json<ExecutorActionField>",
                    ep.status as "status!: ExecutionProcessStatus",
                    ep.exit_code,
                    ep.pgid,
                    ep.dropped as "dropped!: bool",
                    ep.started_at as "started_at!: DateTime<Utc>",
                    ep.completed_at as "completed_at?: DateTime<Utc>",
                    ep.created_at as "created_at!: DateTime<Utc>",
                    ep.updated_at as "updated_at!: DateTime<Utc>"
               FROM execution_processes ep
               WHERE ep.session_id = ? AND ep.run_reason = ? AND ep.dropped = FALSE
               ORDER BY ep.created_at DESC LIMIT 1"#,
            session_id,
            ExecutionProcessRunReason::CodingAgent
        )
        .fetch_optional(pool)
        .await?;

        let Some(latest_execution_process) = latest_execution_process else {
            return Ok(None);
        };

        let action = latest_execution_process
            .executor_action()
            .map_err(|e| ExecutionProcessError::ValidationError(e.to_string()))?;

        match &action.typ {
            ExecutorActionType::CodingAgentInitialRequest(request) => {
                Ok(Some(request.executor_config.profile_id()))
            }
            ExecutorActionType::CodingAgentFollowUpRequest(request) => {
                Ok(Some(request.executor_config.profile_id()))
            }
            ExecutorActionType::ReviewRequest(request) => {
                Ok(Some(request.executor_config.profile_id()))
            }
            _ => Err(ExecutionProcessError::ValidationError(
                "Couldn't find profile from initial request".to_string(),
            )),
        }
    }

    /// Fetch latest execution process info for all workspaces with the given archived status.
    /// Returns a map of workspace_id -> LatestProcessInfo for the most recent
    /// non-dropped execution process (excluding dev servers).
    pub async fn find_latest_for_workspaces(
        pool: &SqlitePool,
        archived: bool,
    ) -> Result<HashMap<Uuid, LatestProcessInfo>, sqlx::Error> {
        let rows: Vec<LatestProcessInfo> = sqlx::query_as!(
            LatestProcessInfo,
            r#"
            SELECT
                workspace_id as "workspace_id!: Uuid",
                execution_process_id as "execution_process_id!: Uuid",
                session_id as "session_id!: Uuid",
                status as "status!: ExecutionProcessStatus",
                completed_at as "completed_at?: DateTime<Utc>"
            FROM (
                SELECT
                    s.workspace_id,
                    ep.id as execution_process_id,
                    ep.session_id,
                    ep.status,
                    ep.completed_at,
                    ROW_NUMBER() OVER (
                        PARTITION BY s.workspace_id
                        ORDER BY ep.created_at DESC
                    ) as rn
                FROM execution_processes ep
                JOIN sessions s ON ep.session_id = s.id
                JOIN workspaces w ON s.workspace_id = w.id
                WHERE w.archived = $1
                  AND ep.run_reason IN ('codingagent', 'setupscript', 'cleanupscript')
                  AND ep.dropped = FALSE
            )
            WHERE rn = 1
            "#,
            archived
        )
        .fetch_all(pool)
        .await?;

        let result = rows
            .into_iter()
            .map(|info| (info.workspace_id, info))
            .collect();

        Ok(result)
    }

    /// Poller loops stay running between ticks, independently of agent turns.
    /// Read all sessions in one query rather than inspecting only the latest run.
    /// Dropping chat history does not stop a persistent loop (same as list_pollers).
    pub async fn find_workspaces_with_running_pollers(
        pool: &SqlitePool,
        archived: bool,
    ) -> Result<HashSet<Uuid>, sqlx::Error> {
        let rows: Vec<Uuid> = sqlx::query_scalar(
            r#"
            SELECT DISTINCT s.workspace_id
            FROM execution_processes ep
            JOIN sessions s ON ep.session_id = s.id
            JOIN workspaces w ON s.workspace_id = w.id
            WHERE w.archived = $1
              AND ep.status = 'running'
              AND ep.run_reason = 'backgroundhelper'
              AND CASE WHEN json_valid(ep.executor_action) THEN
                json_extract(ep.executor_action, '$.typ.type') = 'ScriptRequest'
                AND json_type(ep.executor_action, '$.typ.poller') = 'object'
              ELSE FALSE END
            "#,
        )
        .bind(archived)
        .fetch_all(pool)
        .await?;

        Ok(rows.into_iter().collect())
    }

    /// Find all workspaces with running dev servers, filtered by archived status.
    /// Returns a set of workspace IDs that have at least one running dev server.
    pub async fn find_workspaces_with_running_dev_servers(
        pool: &SqlitePool,
        archived: bool,
    ) -> Result<HashSet<Uuid>, sqlx::Error> {
        let rows: Vec<Uuid> = sqlx::query_scalar!(
            r#"
            SELECT DISTINCT s.workspace_id as "workspace_id!: Uuid"
            FROM execution_processes ep
            JOIN sessions s ON ep.session_id = s.id
            JOIN workspaces w ON s.workspace_id = w.id
            WHERE w.archived = $1
              AND ep.status = 'running'
              AND ep.run_reason = 'devserver'
            "#,
            archived
        )
        .fetch_all(pool)
        .await?;

        Ok(rows.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::ExecutionProcessRunReason;

    #[tokio::test]
    async fn running_pollers_are_workspace_wide_and_exclude_history_and_plain_helpers() {
        use executors::actions::{
            ExecutorAction, ExecutorActionType,
            script::{PollerSpec, ScriptContext, ScriptRequest, ScriptRequestLanguage},
        };
        use uuid::Uuid;

        use super::{CreateExecutionProcess, ExecutionProcess};
        use crate::models::{
            session::{CreateSession, Session},
            workspace::{CreateWorkspace, Workspace},
        };

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let workspace_id = Uuid::new_v4();
        Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "polling-test".into(),
                name: None,
            },
            workspace_id,
        )
        .await
        .unwrap();
        let mut sessions = Vec::new();
        for _ in 0..2 {
            let id = Uuid::new_v4();
            Session::create(
                &pool,
                &CreateSession {
                    executor: None,
                    name: None,
                },
                id,
                workspace_id,
            )
            .await
            .unwrap();
            sessions.push(id);
        }
        let action = ExecutorAction::new(
            ExecutorActionType::ScriptRequest(ScriptRequest {
                script: "echo tick; sleep 60".into(),
                language: ScriptRequestLanguage::Bash,
                context: ScriptContext::BackgroundHelper,
                working_dir: None,
                poller: Some(PollerSpec {
                    command: "echo tick".into(),
                    interval_secs: 60,
                    stop_command: None,
                    timeout_secs: Some(60),
                }),
            }),
            None,
        );
        let mut processes = Vec::new();
        for session_id in &sessions {
            let id = Uuid::new_v4();
            ExecutionProcess::create(
                &pool,
                &CreateExecutionProcess {
                    session_id: *session_id,
                    executor_action: action.clone(),
                    run_reason: ExecutionProcessRunReason::BackgroundHelper,
                },
                id,
                &[],
            )
            .await
            .unwrap();
            processes.push(id);
        }
        let query =
            |archived| ExecutionProcess::find_workspaces_with_running_pollers(&pool, archived);
        assert_eq!(query(false).await.unwrap(), [workspace_id].into());
        assert!(query(true).await.unwrap().is_empty());

        // Ending the newest session's poller must not hide an older live loop.
        sqlx::query("UPDATE execution_processes SET status = 'completed' WHERE id = ?")
            .bind(processes[1])
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(query(false).await.unwrap(), [workspace_id].into());
        for status in [
            "completed",
            "failed",
            "killed",
            "interrupted",
            "indeterminate",
        ] {
            sqlx::query("UPDATE execution_processes SET status = ? WHERE id = ?")
                .bind(status)
                .bind(processes[0])
                .execute(&pool)
                .await
                .unwrap();
            assert!(query(false).await.unwrap().is_empty(), "{status}");
        }
        sqlx::query(
            "UPDATE execution_processes SET status = 'running', dropped = TRUE WHERE id = ?",
        )
        .bind(processes[0])
        .execute(&pool)
        .await
        .unwrap();
        // A hidden history entry can still own a live process.
        assert_eq!(query(false).await.unwrap(), [workspace_id].into());
        sqlx::query(
            "UPDATE execution_processes SET dropped = FALSE, run_reason = 'devserver' WHERE id = ?",
        )
        .bind(processes[0])
        .execute(&pool)
        .await
        .unwrap();
        assert!(query(false).await.unwrap().is_empty());

        // Legacy helpers, explicit null metadata and malformed actions are not pollers.
        let mut plain = serde_json::to_value(&action).unwrap();
        plain["typ"].as_object_mut().unwrap().remove("poller");
        for json in [
            plain.to_string(),
            r#"{"typ":{"type":"ScriptRequest","poller":null}}"#.into(),
            "invalid json".into(),
        ] {
            sqlx::query("UPDATE execution_processes SET run_reason = 'backgroundhelper', executor_action = ? WHERE id = ?")
                .bind(json).bind(processes[0]).execute(&pool).await.unwrap();
            assert!(query(false).await.unwrap().is_empty());
        }
        sqlx::query("UPDATE execution_processes SET executor_action = ? WHERE id = ?")
            .bind(serde_json::to_string(&action).unwrap())
            .bind(processes[0])
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE workspaces SET archived = TRUE WHERE id = ?")
            .bind(workspace_id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(query(false).await.unwrap().is_empty());
        assert_eq!(query(true).await.unwrap(), [workspace_id].into());
    }

    #[test]
    fn only_dev_servers_and_background_helpers_are_persistent() {
        assert!(ExecutionProcessRunReason::DevServer.is_persistent());
        assert!(ExecutionProcessRunReason::BackgroundHelper.is_persistent());

        assert!(!ExecutionProcessRunReason::SetupScript.is_persistent());
        assert!(!ExecutionProcessRunReason::CleanupScript.is_persistent());
        assert!(!ExecutionProcessRunReason::ArchiveScript.is_persistent());
        assert!(!ExecutionProcessRunReason::CodingAgent.is_persistent());
    }
}

#[cfg(test)]
mod session_exclusivity_tests {
    use super::FollowUpResult;

    #[test]
    fn queued_follow_up_is_a_non_null_success_payload() {
        let response: utils::response::ApiResponse<FollowUpResult> = serde_json::from_value(
            serde_json::json!({"success":true,"data":{"queued":true},"error_data":null,"message":null}),
        ).unwrap();
        assert!(matches!(
            response.into_data(),
            Some(FollowUpResult::Queued { queued: true })
        ));
    }

    #[tokio::test]
    async fn monitor_candidates_include_terminal_setup_and_cleanup() {
        use uuid::Uuid;
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("CREATE TABLE execution_processes (id BLOB, session_id BLOB, run_reason TEXT, status TEXT);").execute(&pool).await.unwrap();
        let session = Uuid::new_v4();
        let mut expected = Vec::new();
        for reason in [
            "codingagent",
            "setupscript",
            "cleanupscript",
            "backgroundhelper",
            "devserver",
        ] {
            let id = Uuid::new_v4();
            sqlx::query("INSERT INTO execution_processes VALUES (?, ?, ?, 'completed')")
                .bind(id)
                .bind(session)
                .bind(reason)
                .execute(&pool)
                .await
                .unwrap();
            if !matches!(reason, "backgroundhelper" | "devserver") {
                expected.push(id);
            }
        }
        assert_eq!(
            super::ExecutionProcess::non_persistent_ids_for_session(&pool, session)
                .await
                .unwrap(),
            expected
        );
        assert!(
            super::ExecutionProcess::non_persistent_ids_for_session(&pool, Uuid::new_v4())
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn database_admission_serializes_connections_and_guards_reactivation() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(2)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE execution_processes (id TEXT PRIMARY KEY, session_id TEXT, run_reason TEXT, status TEXT)").execute(&pool).await.unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/20261108000000_session_coding_exclusivity.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        let insert = |id: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query("INSERT INTO execution_processes VALUES (?, 'session', 'codingagent', 'running')").bind(id).execute(&pool).await
            }
        };
        let (a, b) = tokio::join!(insert("initial"), insert("follow-up"));
        assert_ne!(a.is_ok(), b.is_ok());
        sqlx::query("INSERT INTO execution_processes VALUES ('finished', 'session', 'codingagent', 'completed'), ('helper', 'session', 'backgroundhelper', 'running'), ('other', 'other-session', 'codingagent', 'running')").execute(&pool).await.unwrap();
        assert!(
            sqlx::query("UPDATE execution_processes SET status = 'running' WHERE id = 'finished'")
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(
            sqlx::query("UPDATE execution_processes SET session_id = 'session' WHERE id = 'other'")
                .execute(&pool)
                .await
                .is_err()
        );
        sqlx::query("UPDATE execution_processes SET status = 'completed' WHERE session_id = 'session' AND run_reason = 'codingagent'").execute(&pool).await.unwrap();
        sqlx::query("UPDATE execution_processes SET status = 'running' WHERE id = 'finished'")
            .execute(&pool)
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod unlaunched_terminalization_tests {
    use sqlx::SqlitePool;
    use uuid::Uuid;

    use super::{ExecutionProcess, ExecutionProcessStatus};
    use crate::models::execution_worker_job::ExecutionWorkerJob;

    async fn pool() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    async fn insert(pool: &SqlitePool, status: &str, pgid: Option<i64>) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO execution_processes
               (id, session_id, run_reason, executor_action, status, pgid,
                started_at, created_at, updated_at)
               VALUES (?, ?, 'codingagent', '{}', ?, ?,
                       datetime('now'), datetime('now'), datetime('now'))"#,
        )
        .bind(id)
        .bind(Uuid::new_v4())
        .bind(status)
        .bind(pgid)
        .execute(pool)
        .await
        .unwrap();
        id
    }

    async fn status_and_completion(pool: &SqlitePool, id: Uuid) -> (String, bool) {
        sqlx::query_as::<_, (String, bool)>(
            "SELECT status, completed_at IS NOT NULL FROM execution_processes WHERE id = ?",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn restart_tracks_the_prompt_insert_even_if_repo_state_fails() {
        use executors::{
            actions::{
                ExecutorAction, ExecutorActionType, coding_agent_initial::CodingAgentInitialRequest,
            },
            executors::BaseCodingAgent,
            profile::ExecutorConfig,
        };

        use super::{
            CreateExecutionProcess, CreateExecutionProcessRepoState, ExecutionProcessRunReason,
        };

        let pool = pool().await;
        sqlx::query("CREATE TEMP TRIGGER reject_repo_state BEFORE INSERT ON execution_process_repo_states BEGIN SELECT RAISE(ABORT, 'repo state failed'); END")
            .execute(&pool).await.unwrap();
        let id = Uuid::new_v4();
        let data = CreateExecutionProcess {
            session_id: Uuid::new_v4(),
            run_reason: ExecutionProcessRunReason::CodingAgent,
            executor_action: ExecutorAction::new(
                ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                    prompt: "resume".into(),
                    executor_config: ExecutorConfig::new(BaseCodingAgent::Codex),
                    working_dir: None,
                }),
                None,
            ),
        };
        let repo = CreateExecutionProcessRepoState {
            repo_id: Uuid::new_v4(),
            before_head_commit: None,
            after_head_commit: None,
            merge_commit: None,
        };
        let mut created = false;
        assert!(
            ExecutionProcess::create_tracking_insert(&pool, &data, id, &[repo], Some(&mut created))
                .await
                .is_err()
        );
        assert!(created);
        // A second attempt fails on the execution insert itself.
        let mut duplicate_created = false;
        assert!(
            ExecutionProcess::create_tracking_insert(
                &pool,
                &data,
                id,
                &[],
                Some(&mut duplicate_created)
            )
            .await
            .is_err()
        );
        assert!(!duplicate_created);
    }

    #[tokio::test]
    async fn ends_a_running_row_that_never_launched() {
        let pool = pool().await;
        let id = insert(&pool, "running", None).await;

        let changed =
            ExecutionProcess::terminalize_if_unlaunched(&pool, id, ExecutionProcessStatus::Killed)
                .await
                .unwrap();

        assert!(changed);
        assert_eq!(
            status_and_completion(&pool, id).await,
            ("killed".to_string(), true)
        );
    }

    #[tokio::test]
    async fn leaves_an_already_terminal_row_alone() {
        let pool = pool().await;
        let id = insert(&pool, "completed", None).await;

        let changed =
            ExecutionProcess::terminalize_if_unlaunched(&pool, id, ExecutionProcessStatus::Failed)
                .await
                .unwrap();

        assert!(!changed);
        assert_eq!(status_and_completion(&pool, id).await.0, "completed");
    }

    #[tokio::test]
    async fn leaves_a_row_with_a_process_group_running() {
        let pool = pool().await;
        let id = insert(&pool, "running", Some(4242)).await;

        let changed =
            ExecutionProcess::terminalize_if_unlaunched(&pool, id, ExecutionProcessStatus::Killed)
                .await
                .unwrap();

        assert!(!changed);
        assert_eq!(
            status_and_completion(&pool, id).await,
            ("running".to_string(), false)
        );
    }

    #[tokio::test]
    async fn leaves_a_row_with_a_worker_job_running() {
        let pool = pool().await;
        let id = insert(&pool, "running", None).await;
        ExecutionWorkerJob::create_pending(&pool, id, Uuid::new_v4(), "digest")
            .await
            .unwrap();

        let changed =
            ExecutionProcess::terminalize_if_unlaunched(&pool, id, ExecutionProcessStatus::Failed)
                .await
                .unwrap();

        assert!(!changed);
        assert_eq!(
            status_and_completion(&pool, id).await,
            ("running".to_string(), false)
        );
    }

    #[tokio::test]
    async fn refuses_to_write_a_non_terminal_status() {
        let pool = pool().await;
        let id = insert(&pool, "running", None).await;

        let changed =
            ExecutionProcess::terminalize_if_unlaunched(&pool, id, ExecutionProcessStatus::Running)
                .await
                .unwrap();

        assert!(!changed);
    }
}
