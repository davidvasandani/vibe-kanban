//! A normal queued message is discarded when its turn is killed. Keep the
//! correction with the sender until the old turn has actually finalized.
use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
    time::Duration,
};

use axum::{
    Extension, Json,
    extract::{Query, State},
};
use db::models::{
    execution_process::{
        ExecutionProcess, ExecutionProcessRunReason, ExecutionProcessStatus as Status,
        FollowUpResult,
    },
    scratch::{Scratch, ScratchError, ScratchType},
    session::Session,
    session_turn_boundary::SessionTurnBoundary,
};
use deployment::Deployment;
use serde::Deserialize;
use services::services::container::{ContainerService, with_session_admission};
use utils::response::ApiResponse;
use uuid::Uuid;

use super::{CreateFollowUpAttempt, FollowUpMode, follow_up_inner, queue, validate_executor};
use crate::{DeploymentImpl, error::ApiError};

#[derive(Deserialize)]
pub(super) struct InterruptTarget {
    process_id: Uuid,
}

#[derive(Deserialize)]
pub(super) struct InterruptRequest {
    #[serde(flatten)]
    follow_up: CreateFollowUpAttempt,
    // Remote web keeps drafts in browser storage and sends no server revision.
    draft: Option<Scratch>,
}

async fn clear_submitted_draft(
    pool: &sqlx::SqlitePool,
    session_id: Uuid,
    draft: &Scratch,
) -> Result<(), ScratchError> {
    // Match the timestamp and contents atomically. SQLite's timestamps have
    // millisecond precision, so the timestamp alone is not a unique revision.
    sqlx::query(
        "DELETE FROM scratch WHERE id = ? AND scratch_type = ? \
         AND updated_at = datetime(?, 'subsec') AND payload = ?",
    )
    .bind(session_id)
    .bind(ScratchType::DraftFollowUp.to_string())
    .bind(draft.updated_at)
    .bind(serde_json::to_string(&draft.payload)?)
    .execute(pool)
    .await?;
    Ok(())
}

// Stop may await the exit monitor, which itself needs session admission.
// Reserve the submission slot without holding admission across that await.
static INTERRUPTING: LazyLock<Mutex<HashSet<Uuid>>> = LazyLock::new(Default::default);

struct Reservation(Uuid);

impl Drop for Reservation {
    fn drop(&mut self) {
        INTERRUPTING.lock().unwrap().remove(&self.0);
    }
}

#[derive(Debug)]
pub(super) struct InterruptConflict(&'static str);

impl From<InterruptConflict> for ApiError {
    fn from(conflict: InterruptConflict) -> Self {
        Self::Conflict(conflict.0.into())
    }
}

const BUSY: InterruptConflict =
    InterruptConflict("An interrupt is already in progress. Wait for it to finish.");

pub(super) fn ensure_available(session_id: Uuid) -> Result<(), InterruptConflict> {
    if INTERRUPTING.lock().unwrap().contains(&session_id) {
        return Err(BUSY);
    }
    Ok(())
}

fn reserve(session_id: Uuid) -> Result<Reservation, InterruptConflict> {
    if !INTERRUPTING.lock().unwrap().insert(session_id) {
        return Err(BUSY);
    }
    Ok(Reservation(session_id))
}

fn blocks_interrupt(target: Uuid, process: Uuid, reason: &ExecutionProcessRunReason) -> bool {
    process != target && !reason.is_persistent()
}

fn check_target(
    expected: Uuid,
    latest: Option<(Uuid, Status)>,
    queued: bool,
    after_stop: bool,
) -> Result<(), InterruptConflict> {
    if queued {
        return Err(InterruptConflict(
            "A follow-up or restart is already queued.",
        ));
    }
    match latest {
        Some((id, status)) if id == expected => match (after_stop, status) {
            (false, Status::Running) | (true, Status::Killed | Status::Completed) => Ok(()),
            (true, _) => Err(InterruptConflict(
                "Could not confirm the turn stopped safely. Check its status before resending.",
            )),
            _ => Err(InterruptConflict(
                "The turn has already ended. Review the session before sending.",
            )),
        },
        _ => Err(InterruptConflict(
            "The active turn changed. Review the session before sending.",
        )),
    }
}

async fn validate_target(
    deployment: &DeploymentImpl,
    session_id: Uuid,
    process_id: Uuid,
    after_stop: bool,
) -> Result<(), ApiError> {
    let latest =
        ExecutionProcess::latest_coding_agent_turn_for_session(&deployment.db().pool, session_id)
            .await?;
    let queue = deployment.queued_message_service();
    check_target(
        process_id,
        latest.map(|(id, status, _)| (id, status)),
        queue.has_queued(session_id)
            || queue.is_mcp_restart_start_blocked(session_id)
            || queue.is_workspace_mcp_restart(session_id)
            || queue::has_active_mcp_session_restart(session_id),
        after_stop,
    )
    .map_err(ApiError::from)
}

// A local stop can remove the monitor handle before finalization. Wait for
// the record written by the finalizer of this specific turn.
async fn wait_for_boundary(
    pool: &sqlx::SqlitePool,
    session_id: Uuid,
    process_id: Uuid,
) -> Result<(), ApiError> {
    tokio::time::timeout(Duration::from_secs(15), async {
        while SessionTurnBoundary::finalized_turn(pool, session_id).await? != Some(process_id) {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        Ok(())
    })
    .await
    .map_err(|_| {
        ApiError::Conflict(
            "The turn has not finished cleanup. Check the session before resending.".into(),
        )
    })?
}

pub(super) async fn interrupt(
    Extension(session): Extension<Session>,
    State(deployment): State<DeploymentImpl>,
    Query(InterruptTarget { process_id }): Query<InterruptTarget>,
    Json(InterruptRequest {
        follow_up: payload,
        draft,
    }): Json<InterruptRequest>,
) -> Result<Json<ApiResponse<FollowUpResult>>, ApiError> {
    if draft
        .as_ref()
        .is_some_and(|d| d.id != session.id || d.scratch_type() != ScratchType::DraftFollowUp)
    {
        return Err(ApiError::BadRequest(
            "The draft does not belong to this session.".into(),
        ));
    }
    if payload.prompt.trim().is_empty()
        || payload.retry_process_id.is_some()
        || payload.force_when_dirty.is_some()
        || payload.perform_git_reset.is_some()
    {
        return Err(ApiError::BadRequest(
            "Interrupt requires a new message without a reset.".into(),
        ));
    }
    // A browser disconnect during cancellation must not abandon the handoff.
    tokio::spawn(async move {
        let session_id = session.id;
        let pool = &deployment.db().pool;
        let (target, reservation) = with_session_admission(session_id, async {
            let reservation = reserve(session_id)?;
            validate_executor(pool, &session, &payload.executor_config).await?;
            validate_target(&deployment, session_id, process_id, false).await?;
            // A pending recovery or abandoned start can have a running
            // row without a monitor that could ever finalize this handoff.
            if !deployment
                .container()
                .session_turn_unsettled(session_id)
                .await?
            {
                return Err(ApiError::Conflict(
                    "No active turn monitor. Check the session before sending.".into(),
                ));
            }
            // Match immediate follow-up admission before ending a healthy turn.
            // A parallel setup script can outlive the coding agent.
            let active = ExecutionProcess::find_all_running_by_workspace(pool, session.workspace_id)
                .await?;
            if active.iter().any(|p| p.session_id == session_id
                && blocks_interrupt(process_id, p.id, &p.run_reason)) {
                return Err(ApiError::Conflict(
                    "Other work is still running or unresolved in this session. Queue the message or wait before interrupting.".into(),
                ));
            }
            let target = active.into_iter()
                .find(|p| p.id == process_id && p.session_id == session_id && p.status == Status::Running)
                .ok_or_else(|| ApiError::Conflict("The turn has already ended.".into()))?;
            Ok::<_, ApiError>((target, reservation))
        })
        .await?;

        // The worker's graceful and terminate windows are five seconds each.
        // Bound local reaping too. On timeout let teardown finish independently
        // but release the submission reservation without starting a correction.
        let stopper = deployment.clone();
        let stop = tokio::spawn(async move {
            stopper.container().stop_execution(&target, Status::Killed).await
        });
        let outcome = tokio::time::timeout(Duration::from_secs(30), stop)
            .await
            .map_err(|_| ApiError::Conflict(
                "Stop timed out. Check the session before resending.".into(),
            ))?
            .map_err(|error| {
                tracing::error!(%error, %process_id, "Stop task failed");
                ApiError::Conflict("Stop outcome unknown. Check the session before resending.".into())
            })?;
        if let Err(error) = outcome {
            // The monitor may have removed a naturally completed child before
            // stop acquired it. A failed stop alone never proves termination.
            let completed = ExecutionProcess::find_by_id(pool, process_id)
                .await?
                .is_some_and(|p| p.status == Status::Completed);
            if !completed {
                return Err(error.into());
            }
        }

        // Remote cancellation can return Ok with an indeterminate row.
        validate_target(&deployment, session_id, process_id, true).await?;
        wait_for_boundary(pool, session_id, process_id).await?;

        with_session_admission(session_id, async move {
            validate_target(&deployment, session_id, process_id, true).await?;
            drop(reservation);
            let result = follow_up_inner(session, deployment.clone(), payload, FollowUpMode::Interrupt, None).await?;
            if let Some(draft) = draft
                && let Err(error) = clear_submitted_draft(&deployment.db().pool, session_id, &draft).await
            {
                tracing::warn!(%session_id, %error, "Failed to clear submitted interrupt draft");
            }
            Ok(result)
        })
        .await
    })
    .await
    .map_err(|error| {
        tracing::error!(%error, %process_id, "Interrupt task failed");
        ApiError::Conflict("Interrupt outcome unknown. Check the session before resending.".into())
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_setup_blocks_an_interrupt_but_helpers_do_not() {
        use ExecutionProcessRunReason::*;
        let target = Uuid::new_v4();
        let other = Uuid::new_v4();
        assert!(!blocks_interrupt(target, target, &CodingAgent));
        assert!(blocks_interrupt(target, other, &SetupScript));
        assert!(blocks_interrupt(target, other, &CleanupScript));
        assert!(!blocks_interrupt(target, other, &BackgroundHelper));
        assert!(!blocks_interrupt(target, other, &DevServer));
    }

    #[test]
    fn only_the_current_running_turn_can_be_interrupted() {
        let id = Uuid::new_v4();
        assert!(check_target(id, Some((id, Status::Running)), false, false).is_ok());
        assert!(check_target(id, Some((id, Status::Completed)), false, false).is_err());
        for after in [false, true] {
            assert!(check_target(id, None, false, after).is_err());
            let status = if after {
                Status::Killed
            } else {
                Status::Running
            };
            assert!(
                check_target(id, Some((Uuid::new_v4(), status.clone())), false, after).is_err()
            );
            assert!(check_target(id, Some((id, status)), true, after).is_err());
        }
    }

    #[test]
    fn requires_confirmed_stop_or_natural_completion() {
        let id = Uuid::new_v4();
        for status in [
            Status::Running,
            Status::Failed,
            Status::Interrupted,
            Status::Indeterminate,
        ] {
            assert!(check_target(id, Some((id, status)), false, true).is_err());
        }
        for status in [Status::Killed, Status::Completed] {
            assert!(check_target(id, Some((id, status)), false, true).is_ok());
        }
    }

    #[tokio::test]
    async fn interrupt_cleanup_preserves_newer_drafts() {
        use db::models::scratch::{DraftFollowUpData, ScratchPayload, UpdateScratch};
        use executors::{executors::BaseCodingAgent, profile::ExecutorConfig};

        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE scratch (id BLOB, scratch_type TEXT, payload TEXT, created_at TEXT DEFAULT (datetime('now', 'subsec')), updated_at TEXT DEFAULT (datetime('now', 'subsec')), PRIMARY KEY (id, scratch_type))")
            .execute(&pool).await.unwrap();
        let session = Uuid::new_v4();
        let kind = ScratchType::DraftFollowUp;
        let data = |message: &str| UpdateScratch {
            payload: ScratchPayload::DraftFollowUp(DraftFollowUpData {
                message: message.into(),
                executor_config: ExecutorConfig::new(BaseCodingAgent::ClaudeCode),
            }),
        };
        let sent = Scratch::update(&pool, session, &kind, &data("sent"))
            .await
            .unwrap();
        let newer = Scratch::update(&pool, session, &kind, &data("newer"))
            .await
            .unwrap();
        assert!(
            sent.update_if_unchanged(&pool, &data("stale"))
                .await
                .unwrap()
                .is_none()
        );
        let newer = newer
            .update_if_unchanged(&pool, &data("updated"))
            .await
            .unwrap()
            .unwrap();
        clear_submitted_draft(&pool, session, &sent).await.unwrap();
        assert!(
            Scratch::find_by_id(&pool, session, &kind)
                .await
                .unwrap()
                .is_some()
        );
        clear_submitted_draft(&pool, session, &newer).await.unwrap();
        assert!(
            Scratch::find_by_id(&pool, session, &kind)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn local_kill_cannot_replace_a_terminal_outcome_that_won_the_race() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE execution_processes (id BLOB PRIMARY KEY, status TEXT, completed_at TEXT)")
            .execute(&pool).await.unwrap();
        for before in [
            Status::Running,
            Status::Failed,
            Status::Indeterminate,
            Status::Completed,
        ] {
            let id = Uuid::new_v4();
            sqlx::query("INSERT INTO execution_processes (id, status) VALUES (?, ?)")
                .bind(id)
                .bind(&before)
                .execute(&pool)
                .await
                .unwrap();
            ExecutionProcess::complete_if_running(&pool, id, Status::Killed)
                .await
                .unwrap();
            let actual = sqlx::query_scalar::<_, Status>(
                "SELECT status FROM execution_processes WHERE id = ?",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
            let expected = if before == Status::Running {
                Status::Killed
            } else {
                before
            };
            assert_eq!(actual, expected);
        }
    }

    #[tokio::test]
    async fn handoff_requires_this_turns_boundary_in_either_order() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE session_turn_boundaries (session_id BLOB PRIMARY KEY, turn_execution_id BLOB)")
            .execute(&pool).await.unwrap();
        let session = Uuid::new_v4();
        let target = Uuid::new_v4();
        sqlx::query("INSERT INTO session_turn_boundaries VALUES (?, ?)")
            .bind(session)
            .bind(Uuid::new_v4())
            .execute(&pool)
            .await
            .unwrap();
        let wait = wait_for_boundary(&pool, session, target);
        tokio::pin!(wait);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut wait)
                .await
                .is_err()
        );
        sqlx::query("UPDATE session_turn_boundaries SET turn_execution_id = ?")
            .bind(target)
            .execute(&pool)
            .await
            .unwrap();
        wait.await.unwrap();
        wait_for_boundary(&pool, session, target).await.unwrap();
    }

    #[test]
    fn a_competing_submission_cannot_claim_or_release_the_same_slot() {
        let id = Uuid::new_v4();
        let guard = reserve(id).unwrap();
        assert!(reserve(id).is_err());
        assert!(ensure_available(id).is_err());
        assert!(ensure_available(Uuid::new_v4()).is_ok());
        drop(guard);
        assert!(ensure_available(id).is_ok());
    }
}
