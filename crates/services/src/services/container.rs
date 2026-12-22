use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex as StdMutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Error as AnyhowError, anyhow};
use async_trait::async_trait;
use dashmap::DashMap;
use db::{
    DBService,
    models::{
        coding_agent_turn::{CodingAgentTurn, CreateCodingAgentTurn},
        execution_process::{
            CreateExecutionProcess, ExecutionContext, ExecutionProcess, ExecutionProcessError,
            ExecutionProcessRunReason, ExecutionProcessStatus,
        },
        execution_process_repo_state::{
            CreateExecutionProcessRepoState, ExecutionProcessRepoState,
        },
        execution_worker_job::ExecutionWorkerJob,
        repo::Repo,
        session::{CreateSession, Session, SessionError},
        session_turn_boundary::SessionTurnBoundary,
        workspace::{Workspace, WorkspaceError},
        workspace_creation_progress::{WorkspaceCreationPhase, WorkspaceCreationProgress},
        workspace_repo::WorkspaceRepo,
    },
};
#[cfg(feature = "qa-mode")]
use executors::executors::qa_mock::QaMockExecutor;
#[cfg(not(feature = "qa-mode"))]
use executors::profile::ExecutorConfigs;
use executors::{
    actions::{
        ExecutorAction, ExecutorActionType,
        coding_agent_follow_up::CodingAgentFollowUpRequest,
        coding_agent_initial::CodingAgentInitialRequest,
        script::{ScriptContext, ScriptRequest, ScriptRequestLanguage},
    },
    executors::{ExecutorError, StandardCodingAgentExecutor},
    logs::{
        NormalizedEntry, NormalizedEntryError, NormalizedEntryType,
        utils::{
            ConversationPatch,
            patch::{
                PatchType, fix_patch_ops, is_add_or_replace, normalized_entry_from_patch_value,
                patch_entry_path,
            },
        },
    },
    mcp_refresh::McpRefreshResult,
    profile::{ExecutorConfig, ExecutorProfileId},
};
use futures::{StreamExt, future, stream::BoxStream};
use git::{GitService, GitServiceError};
use json_patch::Patch;
use sqlx::Error as SqlxError;
use thiserror::Error;
use tokio::{
    sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit, RwLock, Semaphore, broadcast},
    task::{AbortHandle, JoinHandle},
};
use utils::{
    log_msg::LogMsg,
    msg_store::MsgStore,
    text::{git_branch_id, short_uuid},
};
use uuid::Uuid;
use worktree_manager::WorktreeError;

use crate::services::{
    error_remediation::{self, ErrorRemediationEvent},
    execution_process,
    issue_comment_delivery::TurnFinalizedEvent,
    normalized_log_cache,
    notification::NotificationService,
    queued_message::RestartAdmission,
};

static SESSION_ADMISSION: LazyLock<DashMap<Uuid, Arc<Mutex<()>>>> = LazyLock::new(DashMap::new);

tokio::task_local! { static ADMITTED_SESSION: Uuid; }

/// Serialize admission and finalization, including their nested continuation
/// calls. Tokio task-local scope is not inherited by spawned tasks: only this
/// task may reuse the lock, and a child launch always acquires its own guard.
pub async fn with_session_admission<F: std::future::Future>(
    session_id: Uuid,
    future: F,
) -> F::Output {
    if ADMITTED_SESSION
        .try_with(|id| *id == session_id)
        .unwrap_or(false)
    {
        return future.await;
    }
    let lock = SESSION_ADMISSION
        .entry(session_id)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone();
    let _guard = lock.lock_owned().await;
    ADMITTED_SESSION.scope(session_id, future).await
}

/// Worker dispatch requires a committed job. Local spawn can run before its
/// process group is recorded, so a dropped local launch is never safe to infer
/// from a missing database owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionLaunch {
    Worker,
    Local,
}

/// Where an execution's start stands between inserting its row as `Running`
/// and its dispatch returning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartPhase {
    /// Lookups, secret resolution, configuration snapshot. Nothing can have run.
    Preparing,
    /// The launch boundary was crossed: a worker job is being created or a
    /// local process is being spawned. From here something may be running even
    /// though no durable launch evidence is recorded yet.
    Launching(ExecutionLaunch),
    /// An explicit stop ended the row while the start was still preparing. The
    /// start must not launch if it ever resumes.
    Stopped,
    /// The launching future was dropped and cannot resume.
    LaunchInterrupted(ExecutionLaunch),
}

#[derive(Debug, Clone, Copy)]
struct StartEntry {
    since: Instant,
    phase: StartPhase,
}

/// One entry per execution whose start has not returned. Entries are owned by
/// an [`ExecutionStartGuard`]; every phase change happens under the map's entry
/// lock, which is what makes "stop" and "launch" mutually exclusive.
static EXECUTION_STARTS: LazyLock<DashMap<Uuid, StartEntry>> = LazyLock::new(DashMap::new);

/// How long a start may sit in preparation before an explicit stop may treat
/// it as abandoned. That work is database lookups, secret resolution and a
/// configuration snapshot, which normally take seconds. This is consulted only
/// when a caller asks to stop the execution; it never ends one on its own.
pub const ABANDONED_START_AFTER: Duration = Duration::from_secs(120);

/// What the start registry knows about an execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionStartState {
    /// No start is in flight (it returned, was dropped while preparing, or
    /// was already stopped).
    NotStarting,
    Preparing {
        age: Duration,
    },
    Launching,
    /// Worker launch was cancelled. Only the guarded database write can
    /// establish that no job was created.
    LaunchInterrupted,
    /// The local process may have run before its PGID was persisted.
    LocalLaunchInterrupted,
}

fn start_state_of(entry: Option<&StartEntry>) -> ExecutionStartState {
    match entry {
        None => ExecutionStartState::NotStarting,
        Some(entry) => match entry.phase {
            StartPhase::Preparing => ExecutionStartState::Preparing {
                age: entry.since.elapsed(),
            },
            StartPhase::Launching(_) => ExecutionStartState::Launching,
            StartPhase::Stopped => ExecutionStartState::NotStarting,
            StartPhase::LaunchInterrupted(ExecutionLaunch::Worker) => {
                ExecutionStartState::LaunchInterrupted
            }
            StartPhase::LaunchInterrupted(ExecutionLaunch::Local) => {
                ExecutionStartState::LocalLaunchInterrupted
            }
        },
    }
}

pub fn execution_start_state(execution_id: Uuid) -> ExecutionStartState {
    start_state_of(EXECUTION_STARTS.get(&execution_id).as_deref())
}

/// What a stop should do with a `Running` execution that has no owner in this
/// process: no worker job, no child handle and no adopted process group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnownedStopDecision {
    /// The execution launched, or may have. Leave the row `Running`: the next
    /// boot's orphan cleanup selects running rows and snapshots their
    /// uncommitted work, so ending it here would skip that.
    PreserveForBootRecovery,
    /// The start is in flight. It will launch or fail by itself.
    StillStarting,
    /// The execution never launched and can no longer launch. There is no work
    /// to preserve and nothing else will ever end the row.
    Terminalize,
}

pub fn unowned_stop_decision(pgid: Option<i64>, start: ExecutionStartState) -> UnownedStopDecision {
    if pgid.is_some() {
        return UnownedStopDecision::PreserveForBootRecovery;
    }
    match start {
        ExecutionStartState::LocalLaunchInterrupted => UnownedStopDecision::PreserveForBootRecovery,
        ExecutionStartState::Launching => UnownedStopDecision::StillStarting,
        ExecutionStartState::Preparing { age } if age < ABANDONED_START_AFTER => {
            UnownedStopDecision::StillStarting
        }
        ExecutionStartState::Preparing { .. }
        | ExecutionStartState::NotStarting
        | ExecutionStartState::LaunchInterrupted => UnownedStopDecision::Terminalize,
    }
}

/// Decide what a stop does with an unowned execution and, when the answer is
/// [`UnownedStopDecision::Terminalize`] for a start that is still preparing,
/// revoke that start's right to launch in the same step. Without the
/// revocation a start that hung, was stopped, and then resumed would launch a
/// turn under a row the user had already ended.
pub fn resolve_unowned_stop(execution_id: Uuid, pgid: Option<i64>) -> UnownedStopDecision {
    match EXECUTION_STARTS.get_mut(&execution_id) {
        None => unowned_stop_decision(pgid, ExecutionStartState::NotStarting),
        Some(mut entry) => {
            let decision = unowned_stop_decision(pgid, start_state_of(Some(&entry)));
            if decision == UnownedStopDecision::Terminalize && entry.phase == StartPhase::Preparing
            {
                entry.phase = StartPhase::Stopped;
            }
            decision
        }
    }
}

/// Complete an unowned stop after resolving the start state. The worker job
/// insert requires a running row, so even an insert still executing in SQLite
/// after cancellation cannot win alongside this conditional update.
pub async fn terminalize_unlaunched_stop(
    pool: &sqlx::SqlitePool,
    process: &ExecutionProcess,
    status: ExecutionProcessStatus,
) -> Result<bool, SqlxError> {
    if execution_start_state(process.id) != ExecutionStartState::LaunchInterrupted {
        return ExecutionProcess::terminalize_if_unlaunched(pool, process.id, status).await;
    }

    // SQLite may commit after the Stop caller disconnects. Keep the write
    // and its registry cleanup owned by the same cancellation-independent task.
    let pool = pool.clone();
    let execution_id = process.id;
    let session_id = process.session_id;
    let coding_agent = process.run_reason == ExecutionProcessRunReason::CodingAgent;
    tokio::spawn(async move {
        if !ExecutionProcess::terminalize_if_unlaunched(&pool, execution_id, status).await? {
            return Ok(false);
        }
        let interrupted = EXECUTION_STARTS.remove_if(&execution_id, |_, entry| {
            entry.phase == StartPhase::LaunchInterrupted(ExecutionLaunch::Worker)
        });
        if interrupted.is_some() && coding_agent {
            tracing::warn!(
                %execution_id,
                %session_id,
                "Stopped an interrupted worker launch before dispatch"
            );
            #[cfg(not(test))]
            if let Err(error) = execution_process::append_log_message(
                session_id,
                execution_id,
                &LogMsg::Stderr(
                    "The request was interrupted before dispatch. Nothing ran. Send the message again."
                        .into(),
                ),
            )
            .await
            {
                tracing::warn!(%execution_id, %error, "Could not record interrupted launch");
            }
        }
        Ok(true)
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Cross the launch boundary. Call this immediately before the first step that
/// can make something run: creating a worker job or spawning a local process.
///
/// Returns `false` when an explicit stop already ended the execution, in which
/// case the caller must not launch. An execution with no registered start (a
/// path that does not go through the guarded start) is always allowed.
#[must_use]
pub fn begin_execution_launch(execution_id: Uuid, launch: ExecutionLaunch) -> bool {
    match EXECUTION_STARTS.get_mut(&execution_id) {
        None => true,
        Some(mut entry) => match entry.phase {
            StartPhase::Stopped | StartPhase::LaunchInterrupted(_) => false,
            StartPhase::Launching(current) => current == launch,
            StartPhase::Preparing => {
                entry.phase = StartPhase::Launching(launch);
                true
            }
        },
    }
}

/// Mark an execution failed if its start was abandoned before anything
/// launched. Returns whether the row changed. A row that has a process group or
/// a worker job is left alone: something may be running it, and that owner (or
/// cluster reconciliation) is the authority for its outcome.
async fn fail_abandoned_start(pool: &sqlx::SqlitePool, execution_id: Uuid) -> bool {
    match ExecutionProcess::terminalize_if_unlaunched(
        pool,
        execution_id,
        ExecutionProcessStatus::Failed,
    )
    .await
    {
        Ok(changed) => changed,
        Err(error) => {
            tracing::error!(
                %execution_id,
                "Failed to mark an abandoned execution start as failed: {error}"
            );
            false
        }
    }
}

/// How a guarded start ended, as seen when its dispatch returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartOutcome {
    Returned,
    /// An explicit stop ended the row before the start could launch. The row's
    /// outcome belongs to that stop.
    StoppedBeforeLaunch,
}

/// Covers the window between inserting an execution row as `Running` and its
/// dispatch returning. The start runs inside the caller's future (usually an
/// HTTP request), and nothing else ends the row if that future is dropped in
/// this window: the row would stay `Running` with no process and no worker job
/// until the next restart.
///
/// Dropped while the start is still preparing, the guard ends the row. Dropped
/// after the launch boundary, it records the interruption. Stop can still
/// prove that a worker launch never dispatched. Local spawns need recovery.
struct ExecutionStartGuard {
    execution_id: Uuid,
    session_id: Uuid,
    pool: sqlx::SqlitePool,
    armed: bool,
}

impl ExecutionStartGuard {
    fn register(pool: sqlx::SqlitePool, execution_id: Uuid, session_id: Uuid) -> Self {
        EXECUTION_STARTS.insert(
            execution_id,
            StartEntry {
                since: Instant::now(),
                phase: StartPhase::Preparing,
            },
        );
        Self {
            execution_id,
            session_id,
            pool,
            armed: true,
        }
    }

    /// Dispatch returned, successfully or not. The caller owns the outcome.
    fn disarm(mut self) -> StartOutcome {
        self.armed = false;
        match EXECUTION_STARTS.remove(&self.execution_id) {
            Some((_, entry)) if entry.phase == StartPhase::Stopped => {
                StartOutcome::StoppedBeforeLaunch
            }
            _ => StartOutcome::Returned,
        }
    }
}

impl Drop for ExecutionStartGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Decide and transition under the entry lock, so a concurrent stop
        // sees either the old phase or the new one.
        let abandoned_while_preparing = match EXECUTION_STARTS.entry(self.execution_id) {
            dashmap::Entry::Vacant(_) => false,
            dashmap::Entry::Occupied(mut entry) => match entry.get().phase {
                StartPhase::Preparing => {
                    entry.remove();
                    true
                }
                StartPhase::Stopped => {
                    entry.remove();
                    false
                }
                StartPhase::Launching(launch) | StartPhase::LaunchInterrupted(launch) => {
                    entry.get_mut().phase = StartPhase::LaunchInterrupted(launch);
                    false
                }
            },
        };
        if !abandoned_while_preparing {
            return;
        }
        // No runtime means the process is exiting; boot orphan cleanup covers
        // the row then.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let pool = self.pool.clone();
        let execution_id = self.execution_id;
        let session_id = self.session_id;
        // Deliberately takes no session admission: the abandoned start may
        // still hold it, and this is a single conditional write.
        runtime.spawn(async move {
            if !fail_abandoned_start(&pool, execution_id).await {
                return;
            }
            tracing::warn!(
                %execution_id,
                %session_id,
                "Execution start was abandoned before dispatch; marked failed"
            );
            #[cfg(not(test))]
            if let Err(error) = execution_process::append_log_message(
                session_id,
                execution_id,
                &LogMsg::Stderr(
                    "Failed to start execution: the request was abandoned before the turn \
                     was dispatched. Nothing ran. Send the message again."
                        .to_string(),
                ),
            )
            .await
            {
                tracing::error!(
                    %execution_id,
                    "Failed to write abandoned-start log line: {error}"
                );
            }
        });
    }
}

static WORKSPACE_EXECUTION_GATES: LazyLock<DashMap<Uuid, Arc<RwLock<()>>>> =
    LazyLock::new(DashMap::new);

fn workspace_execution_gate(workspace_id: Uuid) -> Arc<RwLock<()>> {
    WORKSPACE_EXECUTION_GATES
        .entry(workspace_id)
        .or_insert_with(|| Arc::new(RwLock::new(())))
        .clone()
}

/// Exclude ordinary execution launches while a workspace process group is
/// being rebuilt. Acquiring the write side also waits for any launch that
/// crossed the boundary immediately before recovery began.
pub async fn lock_workspace_execution_starts(
    workspace_id: Uuid,
) -> tokio::sync::OwnedRwLockWriteGuard<()> {
    workspace_execution_gate(workspace_id).write_owned().await
}

/// Store the settled entries a historical replay produced, so the next reader
/// replays them instead of re-normalizing the raw log.
///
/// Best-effort throughout: this is a cache over a source of truth that is still
/// there. A failure to materialize costs the next reader time, which is the
/// situation before this existed — so it is logged and dropped rather than
/// failing a read that has already succeeded.
async fn materialize_normalized_log(
    cache_path: &std::path::Path,
    patches: &[Patch],
    truncated: bool,
) -> bool {
    if patches.is_empty() {
        return false;
    }

    let entries = match normalized_log_cache::materialize_entries(patches) {
        Ok(entries) => entries,
        Err(e) => {
            tracing::warn!("Could not materialize normalized log: {e}");
            return false;
        }
    };

    let header = normalized_log_cache::CacheHeader {
        version: normalized_log_cache::CACHE_VERSION,
        entry_count: entries.len(),
        truncated,
    };
    if let Err(e) = normalized_log_cache::write(cache_path, header, &entries).await {
        tracing::warn!("Could not store materialized normalized log: {e}");
        return false;
    }
    true
}

/// The database-free half of [`ContainerService::cache_finished_execution`]:
/// pull `/entries/<index>` patches out of a store's buffered history and
/// hand them to [`materialize_normalized_log`]. Split out so a finished
/// turn's write-on-completion path can be exercised without a database —
/// the store already holds everything needed once the caller has confirmed
/// the execution left `Running`.
async fn cache_execution_from_history(cache_path: &std::path::Path, msg_store: &MsgStore) -> bool {
    let patches = indexed_entry_patches_from_history(msg_store);
    materialize_normalized_log(cache_path, &patches, false).await
}

/// The conversation-entry patches a store has buffered so far.
///
/// This is a snapshot of retained history, not a subscription: it returns
/// what is there at the moment of the call and does not wait for more. That
/// is what makes it usable from a request-scoped read of an execution that is
/// still running — see [`normalized_entries_from_history`].
fn indexed_entry_patches_from_history(msg_store: &MsgStore) -> Vec<Patch> {
    // `select_history` rather than `get_history`: a running turn's history is
    // mostly raw stdout, and cloning all of it on every read would charge the
    // log forwarder for a poll it did not ask for.
    msg_store.select_history(|msg| match msg {
        LogMsg::JsonPatch(patch) if is_indexed_entry_patch(patch) => Some(patch.clone()),
        _ => None,
    })
}

/// Apply `/entries/<index>` patches and deserialize the resulting documents,
/// shared by both of [`ContainerService::normalized_entries`]' sources so the
/// live-store and historical paths cannot drift in how an entry is derived.
fn entries_from_patches(id: &Uuid, patches: &[Patch]) -> Option<Vec<NormalizedEntry>> {
    match normalized_log_cache::materialize_entries(patches) {
        Ok(values) => Some(
            values
                .iter()
                .filter_map(normalized_entry_from_patch_value)
                .collect(),
        ),
        Err(e) => {
            tracing::warn!(
                execution_id = %id,
                "Could not materialize normalized entries: {e}"
            );
            None
        }
    }
}

/// The settled normalized entries of an execution whose `MsgStore` is still
/// live, taken from buffered history rather than by following the store.
///
/// A live store's log stream is a *tail*: `history_plus_stream` chains
/// retained history onto a broadcast subscription that ends only when the
/// sender is dropped, which happens when the turn finishes and the store
/// leaves [`ContainerService`]'s map. Draining it from a request handler
/// therefore takes as long as the turn has left to run. Worse, the
/// `LogMsg::Finished` the store pushes at the end is filtered out downstream
/// by [`ContainerService::stream_normalized_logs`], so that sentinel is not a
/// termination guarantee either.
///
/// Split out as a free function for the same reason as
/// [`cache_execution_from_history`]: it makes the running-execution read
/// testable without a database.
fn normalized_entries_from_history(
    id: &Uuid,
    msg_store: &MsgStore,
) -> Option<Vec<NormalizedEntry>> {
    let patches = indexed_entry_patches_from_history(msg_store);
    if let Some(entries) = entries_from_patches(id, &patches) {
        return Some(entries);
    }

    // Retained history is byte-capped and evicts from the front, so a long
    // turn can lose the `add`s the surviving patches are indexed against.
    // Re-base what is left rather than returning nothing: the caller asked
    // what this turn has said, and a partial answer beats an empty one.
    let (values, dropped) = normalized_log_cache::materialize_entries_rebased(&patches);
    tracing::warn!(
        execution_id = %id,
        dropped_operations = dropped,
        entry_count = values.len(),
        "Retained log history was evicted under its size cap; \
         serving the conversation entries that survive"
    );
    Some(
        values
            .iter()
            .filter_map(normalized_entry_from_patch_value)
            .collect(),
    )
}

/// Chooses which of [`ContainerService::normalized_entries`]' two sources to
/// read, given the live store (if any) and a lazily-opened settled stream.
///
/// Separate from the trait method so the choice itself is testable without a
/// database: the live-store preference is the whole fix, and a test that only
/// exercises [`normalized_entries_from_history`] directly would still pass if
/// that preference were removed.
async fn normalized_entries_from_sources<Fut>(
    id: &Uuid,
    live_store: Option<Arc<MsgStore>>,
    settled_stream: impl FnOnce() -> Fut,
) -> Option<Vec<NormalizedEntry>>
where
    Fut: Future<Output = Option<BoxStream<'static, Result<LogMsg, std::io::Error>>>>,
{
    // A live store means the turn may still be running, and its stream would
    // not end until the turn does — snapshot its buffered history instead.
    // The settled stream is never opened in that case.
    if let Some(store) = live_store {
        return normalized_entries_from_history(id, &store);
    }

    // No live store: this stream is finite by construction — either a replay
    // of the materialized sidecar or a bounded historical re-normalization —
    // and both end with `Finished`.
    let mut stream = settled_stream().await?;
    let mut patches = Vec::new();
    while let Some(item) = stream.next().await {
        match item {
            Ok(LogMsg::JsonPatch(patch)) => {
                if is_indexed_entry_patch(&patch) {
                    patches.push(patch);
                }
            }
            Ok(LogMsg::Finished) => break,
            Ok(_) => {}
            Err(_) => break,
        }
    }

    entries_from_patches(id, &patches)
}

/// An execution's conversation entries as one response rather than a stream:
/// the `entries` array the matching log websocket's replay converges to.
///
/// `complete` is the only thing that lets a caller treat `entries` as final.
/// It is false whenever the answer could still grow — a live store (the turn
/// is running, or has only just finished and is still being finalized), a
/// process whose row still says `Running`, or a settled source that ended
/// without its `Finished` sentinel. A caller that gets `complete: false` must
/// not cache or present the entries as the whole turn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LogSnapshot {
    pub entries: Vec<serde_json::Value>,
    pub complete: bool,
}

/// Materialize indexed entry patches, re-basing when strict application
/// fails. Only used for snapshots already reported as incomplete, or for a
/// settled source whose patches turned out not to apply — the strict form is
/// what decides whether a settled answer may be called complete.
fn materialize_or_rebase(id: &Uuid, patches: &[Patch]) -> Vec<serde_json::Value> {
    match normalized_log_cache::materialize_entries(patches) {
        Ok(values) => values,
        Err(e) => {
            let (values, dropped) = normalized_log_cache::materialize_entries_rebased(patches);
            tracing::warn!(
                execution_id = %id,
                dropped_operations = dropped,
                "Could not materialize log snapshot strictly, re-based it: {e}"
            );
            values
        }
    }
}

/// Source selection for [`ContainerService::normalized_log_snapshot`],
/// separate so it is testable without a database — the same split, for the
/// same reason, as [`normalized_entries_from_sources`]. A live store is
/// snapshotted and never followed: its stream is a tail that only ends with
/// the turn.
async fn normalized_log_snapshot_from_sources<Fut>(
    id: &Uuid,
    live_store: Option<Arc<MsgStore>>,
    process_running: bool,
    settled_stream: impl FnOnce() -> Fut,
) -> LogSnapshot
where
    Fut: Future<Output = Option<BoxStream<'static, Result<LogMsg, std::io::Error>>>>,
{
    if let Some(store) = live_store {
        let patches = indexed_entry_patches_from_history(&store);
        return LogSnapshot {
            entries: materialize_or_rebase(id, &patches),
            complete: false,
        };
    }

    // No logs at all: the websocket answers this with an immediate
    // `finished`, so the snapshot is the same empty, settled answer.
    let Some(mut stream) = settled_stream().await else {
        return LogSnapshot {
            entries: Vec::new(),
            complete: !process_running,
        };
    };

    let mut patches = Vec::new();
    let mut finished = false;
    while let Some(item) = stream.next().await {
        match item {
            Ok(LogMsg::JsonPatch(patch)) => {
                if is_indexed_entry_patch(&patch) {
                    patches.push(patch);
                }
            }
            Ok(LogMsg::Finished) => {
                finished = true;
                break;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(execution_id = %id, "Log snapshot source failed: {e}");
                break;
            }
        }
    }

    match normalized_log_cache::materialize_entries(&patches) {
        Ok(entries) => LogSnapshot {
            entries,
            complete: finished && !process_running,
        },
        Err(_) => LogSnapshot {
            entries: materialize_or_rebase(id, &patches),
            complete: false,
        },
    }
}

/// The `{type: "STDOUT" | "STDERR", content}` entry a raw log message becomes,
/// exactly as `ConversationPatch::add_stdout/add_stderr` build it for the
/// raw-logs websocket.
fn raw_log_entry(msg: &LogMsg) -> Option<serde_json::Value> {
    let patch_type = match msg {
        LogMsg::Stdout(content) => PatchType::Stdout(content.clone()),
        LogMsg::Stderr(content) => PatchType::Stderr(content.clone()),
        _ => return None,
    };
    serde_json::to_value(patch_type).ok()
}

/// Source selection for [`ContainerService::raw_log_snapshot`]: a live store's
/// buffered output (incomplete), otherwise the stored raw messages.
async fn raw_log_snapshot_from_sources<Fut>(
    live_store: Option<Arc<MsgStore>>,
    process_running: bool,
    stored_messages: impl FnOnce() -> Fut,
) -> LogSnapshot
where
    Fut: Future<Output = Option<Vec<LogMsg>>>,
{
    if let Some(store) = live_store {
        return LogSnapshot {
            entries: store.select_history(raw_log_entry),
            complete: false,
        };
    }

    let entries = stored_messages()
        .await
        .map(|messages| messages.iter().filter_map(raw_log_entry).collect())
        .unwrap_or_default();
    LogSnapshot {
        entries,
        complete: !process_running,
    }
}

async fn replay_materialized_log(
    cache_path: &Path,
    execution_id: Uuid,
    cache_stage: &'static str,
) -> Option<BoxStream<'static, Result<LogMsg, std::io::Error>>> {
    let (_, entries) = normalized_log_cache::read(cache_path).await?;
    match normalized_log_cache::entries_as_patches(&entries) {
        Ok(patches) => {
            tracing::info!(
                execution_id = %execution_id,
                entry_count = patches.len(),
                cache_stage,
                "Serving normalized log from its materialized view"
            );
            Some(
                futures::stream::iter(patches)
                    .map(|patch| Ok::<_, std::io::Error>(LogMsg::JsonPatch(patch)))
                    .chain(futures::stream::once(async {
                        Ok::<_, std::io::Error>(LogMsg::Finished)
                    }))
                    .boxed(),
            )
        }
        Err(e) => {
            tracing::warn!(
                execution_id = %execution_id,
                cache_stage,
                "Materialized normalized log could not be replayed, re-deriving it: {e}"
            );
            None
        }
    }
}

/// True for a patch targeting `/entries/<numeric index>` — a conversation
/// entry, as opposed to a repo-diff patch (`/entries/<repo>/<file>`), which
/// targets a nested object `materialize_entries` can't apply against the
/// `{"entries": []}` array document.
fn is_indexed_entry_patch(patch: &Patch) -> bool {
    patch_entry_path(patch)
        .and_then(|path| path.strip_prefix("/entries/").map(str::to_string))
        .is_some_and(|rest| rest.parse::<usize>().is_ok())
}

pub type ContainerRef = String;

// Historical normalization temporarily holds raw logs, parsed messages, and
// normalized patches. Serialize it so reconnects or multiple browser tabs
// cannot multiply that memory inside the server process.
static HISTORICAL_NORMALIZATION_PERMITS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(1)));

struct HistoricalNormalizationRegistry {
    cells: Arc<StdMutex<HashMap<Uuid, Weak<Mutex<()>>>>>,
}

struct HistoricalNormalizationLease {
    _guard: OwnedMutexGuard<()>,
    cells: Arc<StdMutex<HashMap<Uuid, Weak<Mutex<()>>>>>,
    execution_id: Uuid,
    cell: Weak<Mutex<()>>,
    joined_existing: bool,
    wait_started: Instant,
}

impl Default for HistoricalNormalizationRegistry {
    fn default() -> Self {
        Self {
            cells: Arc::new(StdMutex::new(HashMap::new())),
        }
    }
}

impl HistoricalNormalizationRegistry {
    async fn acquire(&self, execution_id: Uuid) -> HistoricalNormalizationLease {
        let wait_started = Instant::now();
        let (cell, joined_existing) = {
            let mut cells = self.cells.lock().unwrap_or_else(|e| e.into_inner());
            // Weak values mean completed executions do not accumulate forever.
            // Retaining here leaves at most the active cells plus this request's
            // cell, without needing async cleanup from a Drop implementation.
            cells.retain(|_, cell| cell.strong_count() > 0);
            match cells.get(&execution_id).and_then(Weak::upgrade) {
                Some(cell) => (cell, true),
                None => {
                    let cell = Arc::new(Mutex::new(()));
                    cells.insert(execution_id, Arc::downgrade(&cell));
                    (cell, false)
                }
            }
        };
        let cell_weak = Arc::downgrade(&cell);
        let guard = cell.lock_owned().await;
        HistoricalNormalizationLease {
            _guard: guard,
            cells: self.cells.clone(),
            execution_id,
            cell: cell_weak,
            joined_existing,
            wait_started,
        }
    }
}

impl Drop for HistoricalNormalizationLease {
    fn drop(&mut self) {
        // The owned mutex guard is the cell's final strong reference when no
        // waiter exists. Remove only our exact generation: a new request may
        // already have installed a replacement cell for this execution ID.
        if self.cell.strong_count() != 1 {
            return;
        }
        let mut cells = self.cells.lock().unwrap_or_else(|e| e.into_inner());
        if cells
            .get(&self.execution_id)
            .is_some_and(|cell| Weak::ptr_eq(cell, &self.cell))
        {
            cells.remove(&self.execution_id);
        }
    }
}

static HISTORICAL_NORMALIZATIONS: LazyLock<HistoricalNormalizationRegistry> =
    LazyLock::new(HistoricalNormalizationRegistry::default);

struct HistoricalNormalizationLifetime {
    _permit: OwnedSemaphorePermit,
    _lease: HistoricalNormalizationLease,
    tasks: Vec<AbortHandle>,
    execution_id: Uuid,
    completed: Arc<AtomicBool>,
}

impl Drop for HistoricalNormalizationLifetime {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        if !self.completed.load(Ordering::Relaxed) {
            tracing::info!(
                execution_id = %self.execution_id,
                "Historical log normalization canceled before materialization completed"
            );
        }
    }
}

/// Follow-up prompt sent when resuming a coding-agent run that was
/// interrupted by a server shutdown/restart. Keep in sync with
/// RESUME_INTERRUPTED_PROMPT in SessionChatBoxContainer.tsx (the Resume
/// banner) so manual and automatic resumes read the same in the session
/// history. Auto-resume also uses it to recognize runs it already resumed
/// once (see [`executor_config_for_auto_resume`]).
pub const RESUME_INTERRUPTED_PROMPT: &str = "The previous run was interrupted by a vibe-kanban restart before it could finish. Review the current state of the working tree and continue the task from where it left off.";

fn reset_would_discard_uncommitted_work(
    perform_git_reset: bool,
    is_dirty: bool,
    force_when_dirty: bool,
) -> bool {
    perform_git_reset && is_dirty && !force_when_dirty
}

/// Decide whether an interrupted coding-agent action is eligible for
/// auto-resume, and with which executor config. Returns `None` when the
/// action is not a coding-agent request, or when it is itself a resume
/// follow-up — resuming those again would spawn agents unattended on every
/// boot of a crash-restart loop, so each run is resumed at most once.
fn executor_config_for_auto_resume(action: &ExecutorAction) -> Option<ExecutorConfig> {
    match action.typ() {
        ExecutorActionType::CodingAgentInitialRequest(request) => {
            Some(request.executor_config.clone())
        }
        ExecutorActionType::CodingAgentFollowUpRequest(request)
            if request.prompt != RESUME_INTERRUPTED_PROMPT =>
        {
            Some(request.executor_config.clone())
        }
        _ => None,
    }
}

#[derive(Debug, Error)]
pub enum ContainerError {
    #[error("{0}")]
    DispatchOutcomeUnknown(String),
    #[error("{0}")]
    WorkerDispatchRefused(String),
    #[error("Session {0} already has an active coding execution")]
    SessionBusy(Uuid),
    #[error(transparent)]
    EnvironmentSecret(#[from] super::environment_secrets::EnvironmentSecretError),
    #[error(transparent)]
    GitHubOwnerToken(#[from] super::github_owner_tokens::GitHubOwnerTokenError),
    #[error(transparent)]
    GitServiceError(#[from] GitServiceError),
    #[error(transparent)]
    Sqlx(#[from] SqlxError),
    #[error(transparent)]
    ExecutorError(#[from] ExecutorError),
    #[error(transparent)]
    Worktree(#[from] WorktreeError),
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    ExecutionProcess(#[from] ExecutionProcessError),
    #[error("Io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Failed to kill process: {0}")]
    KillFailed(std::io::Error),
    /// A clustered workspace could not be provisioned from its shared
    /// repository store. Distinct from `Other` so the message survives to the
    /// API instead of being rendered as a generic internal error.
    #[error("{0}")]
    SharedStore(String),
    /// The workspace's sticky worker is not live in the registry. Distinct
    /// from `Other` so the actionable message reaches the API instead of a
    /// generic internal error.
    #[error(transparent)]
    WorkerUnavailable(#[from] super::cluster::WorkerUnavailable),
    #[error(transparent)]
    Other(#[from] AnyhowError), // Catches any unclassified errors
}

/// Inventory can establish ownership after a reply is lost. A pending row
/// has no accepted job ID yet, so the worker supplies it in that case.
pub fn matching_worker_dispatch<'a>(
    known: &ExecutionWorkerJob,
    workspace_id: Uuid,
    inventory: &'a [cluster_protocol::JobSummary],
) -> Option<&'a cluster_protocol::JobSummary> {
    inventory.iter().find(|summary| {
        summary.execution_id == known.execution_process_id
            && summary.workspace_id == workspace_id
            && summary.request_digest == known.request_digest
            && (known.accepted_at.is_none() || summary.worker_job_id == known.worker_job_id)
    })
}

/// Run reasons whose running processes `archive_workspace` stops.
///
/// These are exactly the persistent ones. A poller has no entry of its own
/// because a poller *is* a `BackgroundHelper` — it inherits the helper's whole
/// lifetime, including this — and named here so that inheritance is something a
/// test can assert rather than something a reader has to notice.
const ARCHIVE_STOPPED_RUN_REASONS: [ExecutionProcessRunReason; 2] = [
    ExecutionProcessRunReason::DevServer,
    ExecutionProcessRunReason::BackgroundHelper,
];

#[async_trait]
pub trait ContainerService {
    fn msg_stores(&self) -> &Arc<RwLock<HashMap<Uuid, Arc<MsgStore>>>>;

    fn db(&self) -> &DBService;

    fn git(&self) -> &GitService;

    fn notification_service(&self) -> &NotificationService;

    /// Channel that failed coding-agent turns are announced on for auto error
    /// remediation (see [`error_remediation`]). `None` disables emission.
    fn error_remediation_sender(&self) -> Option<&broadcast::Sender<ErrorRemediationEvent>> {
        None
    }

    /// Channel announcing that a session's turn chain finalized with no queued
    /// follow-up started in its place: the turn boundary at which issue
    /// comments waiting for that session are delivered. `None` disables it.
    fn turn_finalized_sender(&self) -> Option<&broadcast::Sender<TurnFinalizedEvent>> {
        None
    }

    async fn refresh_mcp_tools(
        &self,
        workspace_id: Uuid,
        session_id: Uuid,
    ) -> Result<McpRefreshResult, ContainerError>;

    /// Start a fresh-process MCP inventory generation without asking the
    /// current executor to reload in place. The replacement execution confirms
    /// this generation from its own startup registry.
    async fn prepare_mcp_restart(
        &self,
        _workspace_id: Uuid,
        _session_id: Uuid,
    ) -> Result<McpRefreshResult, ContainerError> {
        Err(ContainerError::Other(anyhow!(
            "Fresh-process MCP inventory tracking is unsupported"
        )))
    }

    async fn clear_mcp_restart_tracking(&self, _session_id: Uuid) {}

    /// Fail only the recovery generation owned by a deferred continuation.
    /// Implementations must ignore this call if a newer generation replaced it.
    async fn fail_mcp_restart_generation(&self, _session_id: Uuid, _generation: u64) {}

    async fn mcp_refresh_status(
        &self,
        workspace_id: Uuid,
        session_id: Uuid,
    ) -> Result<Option<McpRefreshResult>, ContainerError>;

    /// Resolve the owning organization's environment variables for a
    /// workspace. Implementations must degrade to an empty map when the
    /// workspace is local-only or the remote configuration is unavailable.
    /// Explicit secret-reference failures must stop the launch.
    async fn resolve_org_env_vars(
        &self,
        workspace: &Workspace,
    ) -> Result<HashMap<String, String>, ContainerError>;

    async fn touch(&self, workspace: &Workspace) -> Result<(), ContainerError>;

    fn workspace_to_current_dir(&self, workspace: &Workspace) -> PathBuf;

    async fn discover_executor_options(
        &self,
        executor_profile_id: ExecutorProfileId,
        session_id: Option<Uuid>,
        workspace_id: Option<Uuid>,
        repo_id: Option<Uuid>,
    ) -> Result<Option<BoxStream<'static, Patch>>, ContainerError> {
        let (workdir, repo_path) = if let Some(session_id) = session_id {
            let session = Session::find_by_id(&self.db().pool, session_id)
                .await?
                .ok_or(SqlxError::RowNotFound)?;

            if let Some(workspace_id) = workspace_id
                && session.workspace_id != workspace_id
            {
                return Err(ContainerError::Other(anyhow!(
                    "Session does not belong to workspace"
                )));
            }

            let workspace = Workspace::find_by_id(&self.db().pool, session.workspace_id)
                .await?
                .ok_or(SqlxError::RowNotFound)?;

            let container_ref = match workspace.container_ref.as_deref() {
                Some(container_ref) if !container_ref.is_empty() => container_ref,
                _ => &self.ensure_container_exists(&workspace).await?,
            };

            if container_ref.is_empty() {
                return Err(ContainerError::Other(anyhow!("Workspace path is empty")));
            }

            let workspace_path = PathBuf::from(container_ref);
            let workdir = match session.agent_working_dir.as_deref() {
                Some(dir) if !dir.is_empty() => Some(workspace_path.join(dir)),
                _ => Some(workspace_path),
            };

            let repos =
                WorkspaceRepo::find_repos_for_workspace(&self.db().pool, session.workspace_id)
                    .await
                    .unwrap_or_default();
            let repo_path = if repos.len() == 1 {
                Some(repos[0].path.clone())
            } else {
                None
            };

            (workdir, repo_path)
        } else if workspace_id.is_some() {
            return Err(ContainerError::Other(anyhow!(
                "session_id is required when workspace_id is provided"
            )));
        } else if let Some(repo_id) = repo_id {
            let repo = Repo::find_by_id(&self.db().pool, repo_id)
                .await
                .ok()
                .flatten()
                .map(|repo| repo.path);
            (None, repo)
        } else {
            (None, None)
        };

        #[cfg(feature = "qa-mode")]
        {
            let _ = executor_profile_id;
            let _ = workdir;
            let _ = repo_path;
            return Ok(None);
        }
        #[cfg(not(feature = "qa-mode"))]
        {
            let executor =
                ExecutorConfigs::get_cached().get_coding_agent_or_default(&executor_profile_id);

            // Spawn background task to refresh global cache for this executor
            let base_agent = executors::executors::BaseCodingAgent::from(&executor);
            executors::executors::utils::spawn_global_cache_refresh_for_agent(base_agent);

            let stream = executor
                .discover_options(workdir.as_deref(), repo_path.as_deref())
                .await?;
            Ok(Some(stream))
        }
    }

    async fn store_db_stream_handle(&self, id: Uuid, handle: JoinHandle<()>);

    async fn take_db_stream_handle(&self, id: &Uuid) -> Option<JoinHandle<()>>;

    async fn create(&self, workspace: &Workspace) -> Result<ContainerRef, ContainerError>;

    async fn kill_all_running_processes(&self) -> Result<(), ContainerError>;

    /// Try to re-attach to a still-running process left behind by a previous
    /// server instance instead of interrupting it. Returns true when adopted.
    async fn try_adopt_execution(&self, _process: &ExecutionProcess) -> bool {
        false
    }

    /// Resume following worker-owned executions that were still running when
    /// a previous server instance stopped. Call at startup, after
    /// [`Self::cleanup_orphan_executions`]. The default (no cluster) has none.
    async fn reattach_worker_executions(&self) {}

    async fn recover_worker_dispatches(&self) {}

    async fn has_worker_log_writer(&self, _execution_id: Uuid) -> bool {
        false
    }

    /// Offered the raw-log writer task of each execution. The default detaches
    /// it. A container that hands executions off across a restart keeps it,
    /// so shutdown can wait until the writer has flushed before persisting
    /// how far output is durable.
    async fn register_raw_log_writer(&self, _execution_id: Uuid, _writer: JoinHandle<()>) {}

    /// Start the log pipeline for an execution whose MsgStore is registered:
    /// the executor's normalizer (agent and review actions) and, unless the
    /// run writes its own raw log, the raw-log writer.
    ///
    /// Both dispatch and boot re-attachment use this, so they cannot drift.
    /// Re-attachment passes `spawn_raw_writer = false`: it must subscribe its
    /// writer synchronously, before its tracker can push (see
    /// `execution_process::spawn_resumed_raw_log_writer`), and applies the
    /// same [`execution_process::writes_own_raw_log`] rule itself.
    async fn start_execution_log_pipeline(
        &self,
        workspace: &Workspace,
        execution_process: &ExecutionProcess,
        executor_action: &ExecutorAction,
        spawn_raw_writer: bool,
    ) {
        let workspace_root = self.workspace_to_current_dir(workspace);
        #[cfg_attr(feature = "qa-mode", allow(unused_variables))]
        if let Some(msg_store) = self.get_msg_store_by_id(&execution_process.id).await
            && let Some((executor_profile_id, working_dir)) = match executor_action.typ() {
                ExecutorActionType::CodingAgentInitialRequest(request) => Some((
                    request.executor_config.profile_id(),
                    request.effective_dir(&workspace_root),
                )),
                ExecutorActionType::CodingAgentFollowUpRequest(request) => Some((
                    request.executor_config.profile_id(),
                    request.effective_dir(&workspace_root),
                )),
                ExecutorActionType::ReviewRequest(request) => Some((
                    request.executor_config.profile_id(),
                    request.effective_dir(&workspace_root),
                )),
                _ => None,
            }
        {
            #[cfg(feature = "qa-mode")]
            {
                let executor = QaMockExecutor;
                let _ = executor.normalize_logs(msg_store, &working_dir);
            }
            #[cfg(not(feature = "qa-mode"))]
            {
                if let Some(executor) =
                    ExecutorConfigs::get_cached().get_coding_agent(&executor_profile_id)
                {
                    let _ = executor.normalize_logs(msg_store, &working_dir);
                } else {
                    tracing::error!(
                        "Failed to resolve profile '{:?}' for normalization",
                        executor_profile_id
                    );
                }
            }
        }

        if spawn_raw_writer
            && !execution_process::writes_own_raw_log(execution_process)
            && !self.has_worker_log_writer(execution_process.id).await
        {
            let writer = execution_process::spawn_stream_raw_logs_to_storage(
                self.msg_stores().clone(),
                self.db().clone(),
                execution_process.id,
                execution_process.session_id,
            );
            self.register_raw_log_writer(execution_process.id, writer)
                .await;
        }
    }

    /// Track pipeline-stage markers for a coding-agent execution.
    async fn spawn_execution_stage_tracker(
        &self,
        workspace: &Workspace,
        execution_process: &ExecutionProcess,
    ) {
        if execution_process.run_reason == ExecutionProcessRunReason::CodingAgent
            && let Some(store) = self.get_msg_store_by_id(&execution_process.id).await
        {
            crate::services::pipeline_stage::spawn_pipeline_stage_tracker(
                store,
                workspace.id,
                execution_process.id,
                self.db().clone(),
            );
        }
    }

    async fn delete(&self, workspace: &Workspace) -> Result<(), ContainerError>;

    /// A context is finalized when
    /// - Always when the execution process has failed or been killed
    /// - Never when the run reason is persistent (DevServer, BackgroundHelper)
    /// - Never when a setup script has no next_action (parallel mode)
    /// - The next action is None (no follow-up actions)
    fn should_finalize(&self, ctx: &ExecutionContext) -> bool {
        // Never finalize persistent processes
        if ctx.execution_process.run_reason.is_persistent() {
            return false;
        }

        // Never finalize setup scripts without a next_action (parallel mode).
        // In sequential mode, setup scripts have next_action pointing to coding agent,
        // so they won't finalize anyway (handled by next_action.is_none() check below).
        let action = ctx.execution_process.executor_action().unwrap();
        if matches!(
            ctx.execution_process.run_reason,
            ExecutionProcessRunReason::SetupScript
        ) && action.next_action.is_none()
        {
            return false;
        }

        // Always finalize failed, killed or interrupted executions, regardless of next action
        if matches!(
            ctx.execution_process.status,
            ExecutionProcessStatus::Failed
                | ExecutionProcessStatus::Killed
                | ExecutionProcessStatus::Interrupted
                | ExecutionProcessStatus::Indeterminate
        ) {
            return true;
        }

        // Otherwise, finalize only if no next action
        action.next_action.is_none()
    }

    /// Finalize workspace execution by sending notifications
    async fn finalize_task(&self, ctx: &ExecutionContext) {
        // Every terminal chain reaches here only when no queued follow-up was
        // started in its place: record that turn boundary durably and for this
        // exact turn, before any early return, so issue comment delivery can
        // never race the exit monitor's own handoff.
        if let Err(error) = SessionTurnBoundary::record_finalized(
            &self.db().pool,
            ctx.session.id,
            ctx.execution_process.id,
        )
        .await
        {
            tracing::warn!(?error, session_id = %ctx.session.id, "failed to record turn boundary");
        }

        // Skip notification if process was intentionally killed by user
        // or interrupted by a server shutdown/restart
        if matches!(
            ctx.execution_process.status,
            ExecutionProcessStatus::Killed
                | ExecutionProcessStatus::Interrupted
                | ExecutionProcessStatus::Indeterminate
        ) {
            return;
        }

        // Wake the issue comment dispatcher for this session. Non-blocking;
        // the consumer re-reads authoritative state before acting, and its
        // periodic sweep covers a missed event.
        if let Some(sender) = self.turn_finalized_sender() {
            let _ = sender.send(TurnFinalizedEvent {
                workspace_id: ctx.workspace.id,
                session_id: ctx.session.id,
                execution_process_id: ctx.execution_process.id,
            });
        }

        let workspace_name = ctx
            .workspace
            .name
            .as_deref()
            .unwrap_or(&ctx.workspace.branch);
        let title = format!("Workspace Complete: {}", workspace_name);
        let message = match ctx.execution_process.status {
            ExecutionProcessStatus::Completed => format!(
                "✅ '{}' completed successfully\nBranch: {:?}\nExecutor: {:?}",
                workspace_name, ctx.workspace.branch, ctx.session.executor
            ),
            ExecutionProcessStatus::Failed => format!(
                "❌ '{}' execution failed\nBranch: {:?}\nExecutor: {:?}",
                workspace_name, ctx.workspace.branch, ctx.session.executor
            ),
            _ => {
                tracing::warn!(
                    "Tried to notify workspace completion for {} but process is still running!",
                    ctx.workspace.id
                );
                return;
            }
        };
        self.notification_service()
            .notify(&title, &message, Some(ctx.workspace.id))
            .await;

        // Hand failed agent turns to the remediation consumer. Emission is a
        // non-blocking send whose failure (no subscriber) is irrelevant; the
        // consumer checks whether the feature is enabled before acting.
        if error_remediation::is_remediation_trigger(
            &ctx.execution_process.run_reason,
            &ctx.execution_process.status,
        ) && let Some(sender) = self.error_remediation_sender()
        {
            let _ = sender.send(ErrorRemediationEvent {
                workspace_id: ctx.workspace.id,
                session_id: ctx.session.id,
                execution_process_id: ctx.execution_process.id,
            });
        }
    }

    /// Cleanup executions marked as running in the db, call at startup.
    /// Returns the processes that were marked as interrupted.
    async fn cleanup_orphan_executions(&self) -> Result<Vec<ExecutionProcess>, ContainerError> {
        let running_processes = ExecutionProcess::find_running(&self.db().pool).await?;
        let mut interrupted = Vec::new();
        for process in running_processes {
            // A running row owned by a worker is not a coordinator-local
            // orphan. Reconciliation is authoritative for that row; if it
            // remained running, evidence was unavailable and cleanup must
            // preserve both the process and workspace state.
            if ExecutionWorkerJob::find_by_execution_id(&self.db().pool, process.id)
                .await?
                .is_some()
            {
                tracing::info!(
                    execution_id = %process.id,
                    "Retaining worker-owned running execution during orphan cleanup"
                );
                continue;
            }
            // Detached processes (dev servers) are left running across
            // restarts; if still alive, re-attach instead of killing.
            if self.try_adopt_execution(&process).await {
                continue;
            }
            tracing::info!(
                "Found orphaned execution process {} for session {}",
                process.id,
                process.session_id
            );
            // If the previous server died uncleanly (crash/SIGKILL), the OS
            // process group may still be alive: kill it before touching state
            // so a restarted dev server won't fight it for ports.
            #[cfg(unix)]
            if let Some(pgid) = process.pgid {
                let age_secs = (chrono::Utc::now() - process.started_at).num_seconds();
                if utils::process::kill_orphan_process_group(pgid as i32, age_secs).await {
                    tracing::info!(
                        "Killed orphaned OS process group {} for execution process {}",
                        pgid,
                        process.id
                    );
                }
            }
            // Snapshot before recording HEAD or offering the process for
            // auto-resume. If capture fails after the orphan was killed, mark
            // the dead row interrupted so it cannot remain a phantom running
            // process, but do not record an after-state or return it as a
            // successfully recovered process.
            if let Err(e) = self.commit_interrupted_wip(&process).await {
                tracing::error!(
                    "Failed to preserve work for orphaned execution process {}: {}",
                    process.id,
                    e
                );
                if let Err(update_error) = ExecutionProcess::update_completion(
                    &self.db().pool,
                    process.id,
                    ExecutionProcessStatus::Interrupted,
                    None,
                )
                .await
                {
                    tracing::error!(
                        "Failed to mark unpreserved orphaned execution process {} interrupted: {}",
                        process.id,
                        update_error
                    );
                }
                continue;
            }

            if let Err(e) = ExecutionProcess::update_completion(
                &self.db().pool,
                process.id,
                ExecutionProcessStatus::Interrupted,
                None, // No exit code for orphaned processes
            )
            .await
            {
                tracing::error!(
                    "Failed to update orphaned execution process {} status: {}",
                    process.id,
                    e
                );
                continue;
            }
            // Capture after-head commit OID per repository
            if let Ok(ctx) = ExecutionProcess::load_context(&self.db().pool, process.id).await
                && let Some(ref container_ref) = ctx.workspace.container_ref
            {
                let workspace_root = PathBuf::from(container_ref);
                for repo in &ctx.repos {
                    let repo_path = workspace_root.join(&repo.name);
                    if let Ok(head) = self.git().get_head_info(&repo_path)
                        && let Err(err) = ExecutionProcessRepoState::update_after_head_commit(
                            &self.db().pool,
                            process.id,
                            repo.id,
                            &head.oid,
                        )
                        .await
                    {
                        tracing::warn!(
                            "Failed to update after_head_commit for repo {} on process {}: {}",
                            repo.id,
                            process.id,
                            err
                        );
                    }
                }
            }
            tracing::info!(
                "Marked orphaned execution process {} as interrupted",
                process.id
            );
            interrupted.push(process);
        }
        Ok(interrupted)
    }

    /// Restart dev servers that were interrupted by a server shutdown or
    /// crash. Call at startup with the processes returned by
    /// [`Self::cleanup_orphan_executions`].
    async fn restart_interrupted_dev_servers(&self, interrupted: &[ExecutionProcess]) {
        for process in interrupted {
            if process.run_reason != ExecutionProcessRunReason::DevServer {
                continue;
            }
            let ctx = match ExecutionProcess::load_context(&self.db().pool, process.id).await {
                Ok(ctx) => ctx,
                Err(e) => {
                    tracing::warn!(
                        "Skipping dev server restart for process {}: failed to load context: {}",
                        process.id,
                        e
                    );
                    continue;
                }
            };
            if ctx.workspace.archived || ctx.workspace.worktree_deleted {
                continue;
            }
            // Only restart into an existing worktree; don't recreate one at boot
            if !ctx
                .workspace
                .container_ref
                .as_deref()
                .is_some_and(|p| Path::new(p).exists())
            {
                continue;
            }
            let Ok(executor_action) = process.executor_action() else {
                continue;
            };
            match self
                .start_execution(
                    &ctx.workspace,
                    &ctx.session,
                    executor_action,
                    &ExecutionProcessRunReason::DevServer,
                )
                .await
            {
                Ok(new_process) => {
                    tracing::info!(
                        "Restarted interrupted dev server for workspace {} as process {}",
                        ctx.workspace.id,
                        new_process.id
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to restart interrupted dev server for workspace {}: {}",
                        ctx.workspace.id,
                        e
                    );
                }
            }
        }
    }

    /// Resume coding-agent runs that were interrupted by a server shutdown
    /// or crash by sending them the resume follow-up. Call at startup (only
    /// when opted in via config) with the processes returned by
    /// [`Self::cleanup_orphan_executions`]. Each run is resumed at most
    /// once: interrupted resume follow-ups are not resumed again, so a
    /// crash-restart loop cannot keep respawning agents.
    async fn resume_interrupted_coding_agents(&self, interrupted: &[ExecutionProcess]) {
        let mut resumed_sessions = HashSet::new();
        for process in interrupted {
            if process.run_reason != ExecutionProcessRunReason::CodingAgent {
                continue;
            }
            // One follow-up per session, even if several of its processes
            // were somehow marked interrupted.
            if !resumed_sessions.insert(process.session_id) {
                continue;
            }
            match self.resume_interrupted_coding_agent(process).await {
                Ok(Some(new_process)) => {
                    tracing::info!(
                        "Auto-resumed interrupted coding agent process {} as process {}",
                        process.id,
                        new_process.id
                    );
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(
                        "Failed to auto-resume interrupted coding agent process {}: {}",
                        process.id,
                        e
                    );
                }
            }
        }
    }

    /// Send the resume follow-up for a single interrupted coding-agent
    /// process. Returns `Ok(None)` when the process is intentionally
    /// skipped (already resumed once, workspace archived/deleted, or no
    /// agent session to resume).
    async fn resume_interrupted_coding_agent(
        &self,
        process: &ExecutionProcess,
    ) -> Result<Option<ExecutionProcess>, ContainerError> {
        let pool = &self.db().pool;
        let executor_action = process.executor_action().map_err(ContainerError::Other)?;
        let Some(executor_config) = executor_config_for_auto_resume(executor_action) else {
            tracing::info!(
                "Not auto-resuming process {}: not a coding-agent request, or it was itself a resume of an interrupted run",
                process.id
            );
            return Ok(None);
        };
        let ctx = ExecutionProcess::load_context(pool, process.id).await?;
        if ctx.workspace.archived || ctx.workspace.worktree_deleted {
            return Ok(None);
        }
        let Some(resume_info) =
            CodingAgentTurn::find_latest_session_info(pool, process.session_id).await?
        else {
            tracing::info!(
                "Not auto-resuming process {}: no agent session to resume",
                process.id
            );
            return Ok(None);
        };
        self.ensure_container_exists(&ctx.workspace).await?;
        let repos = WorkspaceRepo::find_repos_for_workspace(pool, ctx.workspace.id).await?;
        let cleanup_action = self.cleanup_actions_for_repos(&repos);
        let working_dir = ctx
            .session
            .agent_working_dir
            .as_ref()
            .filter(|dir| !dir.is_empty())
            .cloned();
        let action = ExecutorAction::new(
            ExecutorActionType::CodingAgentFollowUpRequest(CodingAgentFollowUpRequest {
                prompt: RESUME_INTERRUPTED_PROMPT.to_string(),
                session_id: resume_info.session_id,
                reset_to_message_id: None,
                executor_config,
                working_dir,
            }),
            cleanup_action.map(Box::new),
        );
        let new_process = self
            .start_execution(
                &ctx.workspace,
                &ctx.session,
                &action,
                &ExecutionProcessRunReason::CodingAgent,
            )
            .await?;
        Ok(Some(new_process))
    }

    /// Backfill before_head_commit for legacy execution processes.
    /// Rules:
    /// - If a process has after_head_commit and missing before_head_commit,
    ///   then set before_head_commit to the previous process's after_head_commit.
    /// - If there is no previous process, set before_head_commit to the base branch commit.
    async fn backfill_before_head_commits(&self) -> Result<(), ContainerError> {
        let pool = &self.db().pool;
        let rows = ExecutionProcess::list_missing_before_context(pool).await?;
        for row in rows {
            // Skip if no after commit at all (shouldn't happen due to WHERE)
            // Prefer previous process after-commit if present
            let mut before = row.prev_after_head_commit.clone();

            // Fallback to base branch commit OID
            if before.is_none() {
                let repo_path = std::path::Path::new(row.repo_path.as_deref().unwrap_or_default());
                match self
                    .git()
                    .get_branch_oid(repo_path, row.target_branch.as_str())
                {
                    Ok(oid) => before = Some(oid),
                    Err(e) => {
                        tracing::warn!(
                            "Backfill: Failed to resolve base branch OID for workspace {} (branch {}): {}",
                            row.workspace_id,
                            row.target_branch,
                            e
                        );
                    }
                }
            }

            if let Some(before_oid) = before
                && let Err(e) = ExecutionProcessRepoState::update_before_head_commit(
                    pool,
                    row.id,
                    row.repo_id,
                    &before_oid,
                )
                .await
            {
                tracing::warn!(
                    "Backfill: Failed to update before_head_commit for process {}: {}",
                    row.id,
                    e
                );
            }
        }

        Ok(())
    }

    /// Backfill repo names that were migrated with a sentinel placeholder.
    /// Also backfills dev_script_working_dir and agent_working_dir for single-repo projects.
    async fn backfill_repo_names(&self) -> Result<(), ContainerError> {
        let pool = &self.db().pool;
        let repos = Repo::list_needing_name_fix(pool).await?;

        if repos.is_empty() {
            return Ok(());
        }

        tracing::info!("Backfilling {} repo names", repos.len());

        for repo in repos {
            let name = repo
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&repo.id.to_string())
                .to_string();

            Repo::update_name(pool, repo.id, &name, &name).await?;
        }

        Ok(())
    }

    fn cleanup_actions_for_repos(&self, repos: &[Repo]) -> Option<ExecutorAction> {
        let repos_with_cleanup: Vec<_> = repos
            .iter()
            .filter(|r| r.cleanup_script.is_some())
            .collect();

        if repos_with_cleanup.is_empty() {
            return None;
        }

        let mut iter = repos_with_cleanup.iter();
        let first = iter.next()?;
        let mut root_action = ExecutorAction::new(
            ExecutorActionType::ScriptRequest(ScriptRequest {
                script: first.cleanup_script.clone().unwrap(),
                language: ScriptRequestLanguage::Bash,
                context: ScriptContext::CleanupScript,
                working_dir: Some(first.name.clone()),
                poller: None,
            }),
            None,
        );

        for repo in iter {
            root_action = root_action.append_action(ExecutorAction::new(
                ExecutorActionType::ScriptRequest(ScriptRequest {
                    script: repo.cleanup_script.clone().unwrap(),
                    language: ScriptRequestLanguage::Bash,
                    context: ScriptContext::CleanupScript,
                    working_dir: Some(repo.name.clone()),
                    poller: None,
                }),
                None,
            ));
        }

        Some(root_action)
    }

    fn archive_actions_for_repos(&self, repos: &[Repo]) -> Option<ExecutorAction> {
        let repos_with_archive: Vec<_> = repos
            .iter()
            .filter(|r| r.archive_script.is_some())
            .collect();

        if repos_with_archive.is_empty() {
            return None;
        }

        let mut iter = repos_with_archive.iter();
        let first = iter.next()?;
        let mut root_action = ExecutorAction::new(
            ExecutorActionType::ScriptRequest(ScriptRequest {
                script: first.archive_script.clone().unwrap(),
                language: ScriptRequestLanguage::Bash,
                context: ScriptContext::ArchiveScript,
                working_dir: Some(first.name.clone()),
                poller: None,
            }),
            None,
        );

        for repo in iter {
            root_action = root_action.append_action(ExecutorAction::new(
                ExecutorActionType::ScriptRequest(ScriptRequest {
                    script: repo.archive_script.clone().unwrap(),
                    language: ScriptRequestLanguage::Bash,
                    context: ScriptContext::ArchiveScript,
                    working_dir: Some(repo.name.clone()),
                    poller: None,
                }),
                None,
            ));
        }

        Some(root_action)
    }

    /// Attempts to run the archive script for a workspace if configured.
    /// Silently returns Ok if no archive script is configured or if conditions aren't met.
    async fn try_run_archive_script(&self, workspace_id: Uuid) -> Result<(), ContainerError> {
        let pool = &self.db().pool;
        let workspace = Workspace::find_by_id(pool, workspace_id)
            .await?
            .ok_or(ContainerError::Other(anyhow!("Workspace not found")))?;
        if ExecutionProcess::has_running_non_persistent_processes_for_workspace(pool, workspace.id)
            .await
            .unwrap_or(true)
        {
            return Ok(());
        }
        if self.ensure_container_exists(&workspace).await.is_err() {
            return Ok(());
        }
        let repos = WorkspaceRepo::find_repos_for_workspace(pool, workspace.id).await?;
        let Some(action) = self.archive_actions_for_repos(&repos) else {
            return Ok(());
        };
        let session = match Session::find_latest_by_workspace_id(pool, workspace.id).await? {
            Some(s) => s,
            None => {
                Session::create(
                    pool,
                    &CreateSession {
                        executor: None,
                        name: None,
                    },
                    Uuid::new_v4(),
                    workspace.id,
                )
                .await?
            }
        };
        self.start_execution(
            &workspace,
            &session,
            &action,
            &ExecutionProcessRunReason::ArchiveScript,
        )
        .await?;

        Ok(())
    }

    /// Archive a workspace: set archived flag, stop running persistent
    /// processes (dev servers, background helpers), and run archive script.
    /// Accept renewed activity through the same path for direct and queued prompts.
    async fn activate_workspace(&self, workspace_id: Uuid) -> Result<(), ContainerError> {
        Workspace::set_archived(&self.db().pool, workspace_id, false).await?;
        Ok(())
    }

    async fn archive_workspace(&self, workspace_id: Uuid) -> Result<(), ContainerError> {
        let pool = &self.db().pool;

        Workspace::set_archived(pool, workspace_id, true).await?;
        self.cleanup_archived_workspace(workspace_id).await
    }

    /// Remote archive intent cannot tear down pinned or ongoing local work.
    async fn archive_workspace_automatically(
        &self,
        workspace_id: Uuid,
    ) -> Result<bool, ContainerError> {
        self.archive_workspace_with_remote_intents(workspace_id, true)
            .await
    }

    async fn archive_workspace_with_remote_intents(
        &self,
        workspace_id: Uuid,
        allow_remote_intents: bool,
    ) -> Result<bool, ContainerError> {
        if !Workspace::try_archive_with_remote_intents(
            &self.db().pool,
            workspace_id,
            allow_remote_intents,
        )
        .await?
        {
            return Ok(false);
        }
        self.cleanup_archived_workspace(workspace_id).await?;
        Ok(true)
    }

    /// Cleanup only after the caller has committed archive admission.
    async fn cleanup_archived_workspace(&self, workspace_id: Uuid) -> Result<(), ContainerError> {
        let pool = &self.db().pool;

        // Revoke external preview capabilities before stopping their helper
        // processes, so archive fails closed even while process teardown is in
        // flight. Repeated archive attempts remain idempotent.
        db::models::preview_lease::PreviewLease::revoke_active_by_workspace(pool, workspace_id)
            .await?;

        // Stop running dev servers and background helpers (pollers included —
        // a poller is a background helper, see ARCHIVE_STOPPED_RUN_REASONS).
        for run_reason in ARCHIVE_STOPPED_RUN_REASONS {
            let Ok(processes) = ExecutionProcess::find_running_by_workspace_and_run_reason(
                pool,
                workspace_id,
                &run_reason,
            )
            .await
            else {
                continue;
            };
            for process in processes {
                if let Err(e) = self
                    .stop_execution(&process, ExecutionProcessStatus::Killed)
                    .await
                {
                    tracing::error!(
                        "Failed to stop {:?} {} for workspace {}: {}",
                        run_reason,
                        process.id,
                        workspace_id,
                        e
                    );
                }
            }
        }

        // Run archive script (silently skips if not configured)
        if let Err(e) = self.try_run_archive_script(workspace_id).await {
            tracing::error!(
                "Failed to run archive script for workspace {}: {}",
                workspace_id,
                e
            );
        }

        Ok(())
    }

    fn setup_actions_for_repos(&self, repos: &[Repo]) -> Option<ExecutorAction> {
        let repos_with_setup: Vec<_> = repos.iter().filter(|r| r.setup_script.is_some()).collect();

        if repos_with_setup.is_empty() {
            return None;
        }

        let mut iter = repos_with_setup.iter();
        let first = iter.next()?;
        let mut root_action = ExecutorAction::new(
            ExecutorActionType::ScriptRequest(ScriptRequest {
                script: first.setup_script.clone().unwrap(),
                language: ScriptRequestLanguage::Bash,
                context: ScriptContext::SetupScript,
                working_dir: Some(first.name.clone()),
                poller: None,
            }),
            None,
        );

        for repo in iter {
            root_action = root_action.append_action(ExecutorAction::new(
                ExecutorActionType::ScriptRequest(ScriptRequest {
                    script: repo.setup_script.clone().unwrap(),
                    language: ScriptRequestLanguage::Bash,
                    context: ScriptContext::SetupScript,
                    working_dir: Some(repo.name.clone()),
                    poller: None,
                }),
                None,
            ));
        }

        Some(root_action)
    }

    fn setup_action_for_repo(repo: &Repo) -> Option<ExecutorAction> {
        repo.setup_script.as_ref().map(|script| {
            ExecutorAction::new(
                ExecutorActionType::ScriptRequest(ScriptRequest {
                    script: script.clone(),
                    language: ScriptRequestLanguage::Bash,
                    context: ScriptContext::SetupScript,
                    working_dir: Some(repo.name.clone()),
                    poller: None,
                }),
                None,
            )
        })
    }

    fn build_sequential_setup_chain(
        repos: &[&Repo],
        next_action: ExecutorAction,
    ) -> ExecutorAction {
        let mut chained = next_action;
        for repo in repos.iter().rev() {
            if let Some(script) = &repo.setup_script {
                chained = ExecutorAction::new(
                    ExecutorActionType::ScriptRequest(ScriptRequest {
                        script: script.clone(),
                        language: ScriptRequestLanguage::Bash,
                        context: ScriptContext::SetupScript,
                        working_dir: Some(repo.name.clone()),
                        poller: None,
                    }),
                    Some(Box::new(chained)),
                );
            }
        }
        chained
    }

    /// Reset a session to a specific process: restore worktrees, stop processes, drop later processes.
    async fn reset_session_to_process(
        &self,
        session_id: Uuid,
        target_process_id: Uuid,
        perform_git_reset: bool,
        force_when_dirty: bool,
    ) -> Result<(), ContainerError> {
        let pool = &self.db().pool;

        let process = ExecutionProcess::find_by_id(pool, target_process_id)
            .await?
            .ok_or_else(|| ContainerError::Other(anyhow!("Process not found")))?;
        if process.session_id != session_id {
            return Err(ContainerError::Other(anyhow!(
                "Process does not belong to this session"
            )));
        }

        let session = Session::find_by_id(pool, session_id)
            .await?
            .ok_or_else(|| ContainerError::Other(anyhow!("Session not found")))?;
        let workspace = Workspace::find_by_id(pool, session.workspace_id)
            .await?
            .ok_or_else(|| ContainerError::Other(anyhow!("Workspace not found")))?;

        let repos = WorkspaceRepo::find_repos_for_workspace(pool, workspace.id).await?;
        let repo_states =
            ExecutionProcessRepoState::find_by_execution_process_id(pool, target_process_id)
                .await?;

        let container_ref = self.ensure_container_exists(&workspace).await?;
        let workspace_dir = std::path::PathBuf::from(container_ref);
        let is_dirty = self
            .is_container_clean(&workspace)
            .await
            .map(|is_clean| !is_clean)
            .unwrap_or(false);

        if reset_would_discard_uncommitted_work(perform_git_reset, is_dirty, force_when_dirty) {
            return Err(ContainerError::Other(anyhow!(
                "Worktree has uncommitted changes; reset was refused to avoid data loss. Preserve the changes or retry with force_when_dirty=true to discard them."
            )));
        }

        for repo in &repos {
            let repo_state = repo_states.iter().find(|s| s.repo_id == repo.id);
            let target_oid = match repo_state.and_then(|s| s.before_head_commit.clone()) {
                Some(oid) => Some(oid),
                None => {
                    ExecutionProcess::find_prev_after_head_commit(
                        pool,
                        session_id,
                        target_process_id,
                        repo.id,
                    )
                    .await?
                }
            };

            let worktree_path = workspace_dir.join(&repo.name);
            if let Some(oid) = target_oid {
                self.git().reconcile_worktree_to_commit(
                    &worktree_path,
                    &oid,
                    git::WorktreeResetOptions::new(
                        perform_git_reset,
                        force_when_dirty,
                        is_dirty,
                        perform_git_reset,
                    ),
                );
            }
        }

        self.try_stop(&workspace, false).await;
        ExecutionProcess::drop_at_and_after(pool, session_id, target_process_id).await?;

        // The reset rewrote the worktree without starting a process.
        crate::services::workspace_diff_stats::note_workspace_changed(pool, self.git(), &workspace);

        Ok(())
    }

    async fn try_stop(&self, workspace: &Workspace, include_dev_server: bool) {
        // stop execution processes for this workspace's sessions
        let sessions = match Session::find_by_workspace_id(&self.db().pool, workspace.id).await {
            Ok(s) => s,
            Err(_) => return,
        };

        for session in sessions {
            // Reap any warm (kept-alive) app-server parked for this session. Its
            // turn row is `Completed`, so the `Running`-only loop below would skip
            // it and the process would outlive the torn-down workspace — the leak
            // this hook closes (spec FR-4b, task 826e). Default no-op; the local
            // container overrides it to drain its warm registry.
            self.reap_warm_processes_for_session(session.id).await;

            if let Ok(processes) =
                ExecutionProcess::find_by_session_id(&self.db().pool, session.id, false).await
            {
                for process in processes {
                    // Skip persistent processes (dev servers, background
                    // helpers) unless explicitly included
                    if !include_dev_server && process.run_reason.is_persistent() {
                        continue;
                    }
                    if process.status == ExecutionProcessStatus::Running {
                        self.stop_execution(&process, ExecutionProcessStatus::Killed)
                            .await
                            .unwrap_or_else(|e| {
                                // The stop route answers 200 regardless, so
                                // this line is the only trace of a stop that
                                // did nothing.
                                tracing::warn!(
                                    "Failed to stop execution process {} for workspace {}: {}",
                                    process.id,
                                    workspace.id,
                                    e
                                );
                            });
                    }
                }
            }
        }
    }

    /// Reap any warm (kept-alive) app-server parked for this session (Phase 2).
    /// Default no-op so non-local `ContainerService` impls are unaffected;
    /// `LocalContainerService` overrides it to drain its warm registry. Called
    /// from `try_stop` because a warm process's turn row is `Completed` and the
    /// `Running`-only stop loop would otherwise leak it. See
    /// `specs/vk/826e-coding-agent-war/`.
    async fn reap_warm_processes_for_session(&self, _session_id: Uuid) {}

    /// Reap a warm executor before a deliberate MCP restart while preserving
    /// the pending recovery generation that the replacement process confirms.
    async fn reap_warm_process_for_mcp_restart(&self, session_id: Uuid) {
        self.reap_warm_processes_for_session(session_id).await;
    }

    async fn ensure_container_exists(
        &self,
        workspace: &Workspace,
    ) -> Result<ContainerRef, ContainerError>;

    async fn is_container_clean(&self, workspace: &Workspace) -> Result<bool, ContainerError>;

    async fn start_execution_inner(
        &self,
        workspace: &Workspace,
        execution_process: &ExecutionProcess,
        executor_action: &ExecutorAction,
    ) -> Result<(), ContainerError>;

    /// Selects the process owner for an execution. Local implementations keep
    /// their existing spawn path by default; clustered implementations may
    /// override this to dispatch to the workspace's persisted worker.
    async fn dispatch_execution(
        &self,
        workspace: &Workspace,
        execution_process: &ExecutionProcess,
        executor_action: &ExecutorAction,
    ) -> Result<(), ContainerError> {
        self.start_execution_inner(workspace, execution_process, executor_action)
            .await
    }

    async fn stop_execution(
        &self,
        execution_process: &ExecutionProcess,
        status: ExecutionProcessStatus,
    ) -> Result<(), ContainerError>;

    async fn try_commit_changes(&self, ctx: &ExecutionContext) -> Result<bool, ContainerError>;

    /// Snapshot uncommitted worktree changes left behind by an interrupted run
    /// into a commit on the workspace branch, so they survive a restart. This
    /// mirrors the auto-commit that happens after a successful run and is a
    /// no-op for run reasons that don't produce worktree changes.
    async fn commit_interrupted_wip(
        &self,
        process: &ExecutionProcess,
    ) -> Result<(), ContainerError>;

    async fn copy_project_files(
        &self,
        source_dir: &Path,
        target_dir: &Path,
        copy_files: &str,
    ) -> Result<(), ContainerError>;

    /// Stream diff updates as LogMsg for WebSocket endpoints.
    async fn stream_diff(
        &self,
        workspace: &Workspace,
        stats_only: bool,
    ) -> Result<futures::stream::BoxStream<'static, Result<LogMsg, std::io::Error>>, ContainerError>;

    /// Fetch the MsgStore for a given execution ID, panicking if missing.
    async fn get_msg_store_by_id(&self, uuid: &Uuid) -> Option<Arc<MsgStore>> {
        let map = self.msg_stores().read().await;
        map.get(uuid).cloned()
    }

    async fn git_branch_prefix(&self) -> String;

    async fn git_branch_from_workspace(&self, workspace_id: &Uuid, task_title: &str) -> String {
        let task_title_id = git_branch_id(task_title);
        let prefix = self.git_branch_prefix().await;

        if prefix.is_empty() {
            format!("{}-{}", short_uuid(workspace_id), task_title_id)
        } else {
            format!("{}/{}-{}", prefix, short_uuid(workspace_id), task_title_id)
        }
    }

    async fn stream_raw_logs(
        &self,
        id: &Uuid,
    ) -> Option<futures::stream::BoxStream<'static, Result<LogMsg, std::io::Error>>> {
        if let Some(store) = self.get_msg_store_by_id(id).await {
            // First try in-memory store
            return Some(
                store
                    .history_plus_stream()
                    .filter(|msg| {
                        future::ready(matches!(
                            msg,
                            Ok(LogMsg::Stdout(..) | LogMsg::Stderr(..) | LogMsg::Finished) | Err(_)
                        ))
                    })
                    .boxed(),
            );
        } else {
            let messages = execution_process::load_raw_log_messages(&self.db().pool, *id).await?;

            let stream = futures::stream::iter(
                messages
                    .into_iter()
                    .filter(|m| matches!(m, LogMsg::Stdout(_) | LogMsg::Stderr(_)))
                    .chain(std::iter::once(LogMsg::Finished))
                    .map(Ok::<_, std::io::Error>),
            )
            .boxed();

            Some(stream)
        }
    }

    async fn stream_normalized_logs(
        &self,
        id: &Uuid,
    ) -> Option<futures::stream::BoxStream<'static, Result<LogMsg, std::io::Error>>> {
        // First try in-memory store (existing behavior)
        if let Some(store) = self.get_msg_store_by_id(id).await {
            Some(
                store
                    .history_plus_stream() // BoxStream<Result<LogMsg, io::Error>>
                    .filter(|msg| future::ready(matches!(msg, Ok(LogMsg::JsonPatch(..)) | Err(_))))
                    .chain(futures::stream::once(async {
                        Ok::<_, std::io::Error>(LogMsg::Finished)
                    }))
                    .boxed(),
            )
        } else {
            let process = match ExecutionProcess::find_by_id(&self.db().pool, *id).await {
                Ok(Some(process)) => process,
                Ok(None) => {
                    tracing::error!("No execution process found for ID: {}", id);
                    return None;
                }
                Err(e) => {
                    tracing::error!("Failed to fetch execution process {}: {}", id, e);
                    return None;
                }
            };

            // A finished process that has already been materialized is served
            // from its settled entries. Deliberately before the permit is taken:
            // a cache hit does no normalization, so making it queue behind the
            // runs that do would reintroduce the wait this exists to remove. It
            // also skips `ensure_container_exists` below — recreating a worktree
            // to read a conversation is pure cost once the answer is stored.
            let cache_path =
                utils::execution_logs::process_normalized_log_file_path(process.session_id, *id);
            if let Some(stream) = replay_materialized_log(&cache_path, *id, "optimistic").await {
                return Some(stream);
            }

            tracing::info!(
                execution_id = %id,
                "Normalized log cache missed; waiting for execution materialization ownership"
            );
            let lease = HISTORICAL_NORMALIZATIONS.acquire(*id).await;
            let ownership_wait = lease.wait_started.elapsed();
            tracing::info!(
                execution_id = %id,
                joined_existing = lease.joined_existing,
                wait_ms = ownership_wait.as_millis(),
                "Acquired historical log materialization ownership"
            );

            // Another reader may have completed and atomically published the
            // sidecar while this reader waited for execution ownership.
            if let Some(stream) = replay_materialized_log(&cache_path, *id, "after_wait").await {
                return Some(stream);
            }

            let capacity_wait_started = Instant::now();
            let permit = HISTORICAL_NORMALIZATION_PERMITS
                .clone()
                .acquire_owned()
                .await
                .ok()?;
            tracing::info!(
                execution_id = %id,
                wait_ms = capacity_wait_started.elapsed().as_millis(),
                "Acquired historical log normalization capacity"
            );
            let raw_messages =
                execution_process::load_raw_log_messages(&self.db().pool, *id).await?;
            let total_messages = raw_messages.len();
            // Bound the history before anything is materialized. Without this a
            // single long run can exhaust the server's memory every time a
            // client reconnects to its log stream.
            let (messages, dropped) = utils::execution_logs::cap_normalizable_history(
                raw_messages,
                utils::execution_logs::MAX_HISTORICAL_NORMALIZATION_MSGS,
            );
            tracing::info!(
                execution_id = %id,
                message_count = messages.len(),
                total_messages,
                dropped_messages = dropped,
                "Starting bounded historical log normalization"
            );

            // Create temporary store and populate. Messages are pre-filtered to
            // the normalizable variants (Stdout/Stderr, plus JsonPatch which is
            // already normalized) and capped to the newest window.
            let temp_store = Arc::new(MsgStore::new());
            if dropped > 0 {
                tracing::warn!(
                    execution_id = %id,
                    dropped_messages = dropped,
                    total_messages,
                    "Historical log too large to normalize in full; showing the most recent messages"
                );
                // Tell the reader their view is partial rather than silently
                // starting mid-conversation.
                temp_store.push(LogMsg::Stdout(format!(
                    "[vibe-kanban] {dropped} earlier log messages omitted \
                     (showing the most recent {} of {total_messages}).\n",
                    messages.len()
                )));
            }
            for msg in messages {
                temp_store.push(msg);
            }
            temp_store.push_finished();

            // Get the workspace to determine correct directory
            let (workspace, _session) =
                match process.parent_workspace_and_session(&self.db().pool).await {
                    Ok(Some((workspace, session))) => (workspace, session),
                    Ok(None) => {
                        tracing::error!(
                            "No workspace/session found for session ID: {}",
                            process.session_id
                        );
                        return None;
                    }
                    Err(e) => {
                        tracing::error!(
                            "Failed to fetch workspace for session {}: {}",
                            process.session_id,
                            e
                        );
                        return None;
                    }
                };

            if let Err(err) = self.ensure_container_exists(&workspace).await {
                tracing::warn!(
                    "Failed to recreate worktree before log normalization for workspace {}: {}",
                    workspace.id,
                    err
                );
            }

            let current_dir = self.workspace_to_current_dir(&workspace);

            let executor_action = if let Ok(executor_action) = process.executor_action() {
                executor_action
            } else {
                tracing::error!(
                    "Failed to parse executor action: {:?}",
                    process.executor_action()
                );
                return None;
            };

            // Spawn normalizer on populated store and collect JoinHandles
            let handles = match executor_action.typ() {
                ExecutorActionType::CodingAgentInitialRequest(request) => {
                    #[cfg(feature = "qa-mode")]
                    {
                        let executor = QaMockExecutor;
                        executor.normalize_logs(
                            temp_store.clone(),
                            &request.effective_dir(&current_dir),
                        )
                    }
                    #[cfg(not(feature = "qa-mode"))]
                    {
                        let executor = ExecutorConfigs::get_cached()
                            .get_coding_agent_or_default(&request.executor_config.profile_id());
                        executor.normalize_logs(
                            temp_store.clone(),
                            &request.effective_dir(&current_dir),
                        )
                    }
                }
                ExecutorActionType::CodingAgentFollowUpRequest(request) => {
                    #[cfg(feature = "qa-mode")]
                    {
                        let executor = QaMockExecutor;
                        executor.normalize_logs(
                            temp_store.clone(),
                            &request.effective_dir(&current_dir),
                        )
                    }
                    #[cfg(not(feature = "qa-mode"))]
                    {
                        let executor = ExecutorConfigs::get_cached()
                            .get_coding_agent_or_default(&request.executor_config.profile_id());
                        executor.normalize_logs(
                            temp_store.clone(),
                            &request.effective_dir(&current_dir),
                        )
                    }
                }
                #[cfg(feature = "qa-mode")]
                ExecutorActionType::ReviewRequest(_request) => {
                    let executor = QaMockExecutor;
                    executor.normalize_logs(temp_store.clone(), &current_dir)
                }
                #[cfg(not(feature = "qa-mode"))]
                ExecutorActionType::ReviewRequest(request) => {
                    let executor = ExecutorConfigs::get_cached()
                        .get_coding_agent_or_default(&request.executor_config.profile_id());
                    executor.normalize_logs(temp_store.clone(), &current_dir)
                }
                _ => {
                    tracing::debug!(
                        "Executor action doesn't support log normalization: {:?}",
                        process.executor_action()
                    );
                    return None;
                }
            };

            // Await all normalizer tasks, then push Ready so the dedup
            // stream knows when to flush its buffer and terminate.
            let mut task_abort_handles: Vec<_> =
                handles.iter().map(JoinHandle::abort_handle).collect();
            {
                let store = temp_store.clone();
                let completion_task = tokio::spawn(async move {
                    for handle in handles {
                        let _ = handle.await;
                    }
                    store.push(LogMsg::Ready);
                });
                task_abort_handles.push(completion_task.abort_handle());
            }
            let completed = Arc::new(AtomicBool::new(false));
            let lifetime = HistoricalNormalizationLifetime {
                _permit: permit,
                _lease: lease,
                tasks: task_abort_handles,
                execution_id: *id,
                completed: completed.clone(),
            };

            // Stream normalized patches, deduplicating consecutive patches
            // that target the same path (only the final state matters for
            // historical replay). The Ready sentinel flushes the buffer.
            enum PatchOrDone {
                Patch(Patch),
                Done,
            }

            let stream = temp_store
                .history_plus_stream()
                .filter_map(|msg| async move {
                    match msg {
                        Ok(LogMsg::JsonPatch(patch)) => Some(PatchOrDone::Patch(patch)),
                        Ok(LogMsg::Ready) => Some(PatchOrDone::Done),
                        _ => None,
                    }
                });

            let deduped = futures::stream::unfold(
                (stream.boxed(), None::<Patch>, HashSet::<String>::new()),
                |(mut stream, buffered, mut sent_paths)| async move {
                    match stream.next().await {
                        Some(PatchOrDone::Patch(patch)) => {
                            let Some(prev) = buffered else {
                                // First patch — just buffer it
                                return Some((None, (stream, Some(patch), sent_paths)));
                            };
                            if patch_entry_path(&patch) == patch_entry_path(&prev)
                                && is_add_or_replace(&patch)
                                && is_add_or_replace(&prev)
                            {
                                // Same path, both add/replace — replace buffer
                                Some((None, (stream, Some(patch), sent_paths)))
                            } else {
                                // Different — emit prev, buffer new
                                let prev = fix_patch_ops(prev, &mut sent_paths);
                                Some((Some(prev), (stream, Some(patch), sent_paths)))
                            }
                        }
                        Some(PatchOrDone::Done) | None => {
                            // Sentinel or stream end: flush buffer and terminate
                            if let Some(prev) = buffered {
                                let prev = fix_patch_ops(prev, &mut sent_paths);
                                return Some((Some(prev), (stream, None, sent_paths)));
                            }
                            None
                        }
                    }
                },
            )
            .filter_map(|opt| async move { opt })
            .map(|p| Ok::<_, std::io::Error>(LogMsg::JsonPatch(p)))
            // The closure owns the permit and abort handles. Dropping the
            // WebSocket stream therefore cancels replay instead of leaving
            // detached normalizers consuming memory.
            .map(move |item| {
                let _keep_alive = &lifetime;
                item
            });

            // Materialize what this replay produced, so the next reader pays
            // none of it. Collected as the reader consumes the stream, and
            // written only when the stream reaches its end: a reader that
            // disconnects halfway has seen a partial conversation, and storing
            // that would turn a transient disconnect into a permanently short
            // transcript.
            let collected: Arc<std::sync::Mutex<Vec<Patch>>> = Arc::default();
            let collector = collected.clone();
            let was_truncated = dropped > 0;
            // Only a process that has actually stopped is safe to store. Being
            // on this branch does not prove it has: a process whose in-memory
            // store did not survive a server restart reaches here while still
            // running, and caching that would freeze a live conversation at
            // whatever had been written when the server came back.
            let is_finished = process.status != ExecutionProcessStatus::Running;
            let execution_id = *id;
            let deduped = deduped
                .map(move |item| {
                    if let Ok(LogMsg::JsonPatch(patch)) = &item
                        && let Ok(mut patches) = collector.lock()
                    {
                        patches.push(patch.clone());
                    }
                    item
                })
                .chain(futures::stream::once(async move {
                    if is_finished {
                        let patches = collected
                            .lock()
                            .map(|patches| patches.clone())
                            .unwrap_or_default();
                        let patch_count = patches.len();
                        let stored =
                            materialize_normalized_log(&cache_path, &patches, was_truncated).await;
                        tracing::info!(
                            execution_id = %execution_id,
                            patch_count,
                            stored,
                            truncated = was_truncated,
                            "Historical log normalization completed"
                        );
                    }
                    completed.store(true, Ordering::Relaxed);
                    Ok::<_, std::io::Error>(LogMsg::Finished)
                }));

            Some(deduped.boxed())
        }
    }

    /// Returns the normalized entries settled so far for an execution, for
    /// callers that want a `Vec` rather than a live stream (e.g. an MCP tool
    /// answering "what did this turn say"). Returns promptly whatever the
    /// execution's state: for one still running, that is the conversation up
    /// to now, and the caller distinguishes it from a finished read by the
    /// execution's own `status`.
    ///
    /// Shares [`Self::stream_normalized_logs`]' sources and its
    /// materialization, but not its termination condition. A live in-memory
    /// store is snapshotted via [`normalized_entries_from_history`], because
    /// that stream is a tail which only ends when the turn does. Everything
    /// else — the on-disk materialized cache, bounded historical
    /// re-normalization — is finite, so it is drained as before rather than
    /// given a second read path.
    ///
    /// Only `/entries/<index>` patches are kept before materializing —
    /// repo-diff patches (`/entries/<repo>/<file>`) target a nested object,
    /// not the `{"entries": []}` array `materialize_entries` applies against,
    /// and they aren't messages anyway.
    async fn normalized_entries(&self, id: &Uuid) -> Option<Vec<NormalizedEntry>> {
        // The live store is looked up first, matching `stream_normalized_logs`'
        // own ordering, so both agree on which source is authoritative here.
        normalized_entries_from_sources(id, self.get_msg_store_by_id(id).await, || {
            self.stream_normalized_logs(id)
        })
        .await
    }

    /// The normalized entries of an execution as one settled-or-not
    /// response, for request/response readers such as the chat history GET.
    /// Same sources as [`Self::stream_normalized_logs`] — the materialized
    /// sidecar, else one bounded historical normalization that writes it — so
    /// the answer is exactly what the websocket replay converges to.
    async fn normalized_log_snapshot(&self, id: &Uuid, process_running: bool) -> LogSnapshot {
        normalized_log_snapshot_from_sources(
            id,
            self.get_msg_store_by_id(id).await,
            process_running,
            || self.stream_normalized_logs(id),
        )
        .await
    }

    /// The raw stdout/stderr of an execution as one response, in the entry
    /// shape the raw-logs websocket produces.
    async fn raw_log_snapshot(&self, id: &Uuid, process_running: bool) -> LogSnapshot {
        raw_log_snapshot_from_sources(self.get_msg_store_by_id(id).await, process_running, || {
            execution_process::load_raw_log_messages(&self.db().pool, *id)
        })
        .await
    }

    /// Write the normalized-log cache for an execution the moment it leaves
    /// `Running`, straight from its in-memory patches — every caller here is
    /// removing the execution's `MsgStore` from the map because the process
    /// just finished, and that store already holds its complete history.
    ///
    /// Without this, a sidecar is only ever produced as a side effect of
    /// [`Self::stream_normalized_logs`]'s historical-replay branch, which
    /// only runs once the in-memory store is already gone *and* a reader
    /// asks for this execution's log. If nothing asks before a server
    /// restart drops the in-memory store, no sidecar is ever written, and
    /// every later read pays for a full historical re-normalization — for a
    /// large enough raw log, repeatedly and slowly enough to time out.
    ///
    /// Best-effort and idempotent, like [`materialize_normalized_log`]: a
    /// store with no indexed entry patches writes nothing, a write failure
    /// is logged and dropped rather than fatal, and a cache already written
    /// by the historical-replay path is simply overwritten with the same
    /// settled entries.
    async fn cache_finished_execution(&self, id: &Uuid, msg_store: &MsgStore) {
        let process = match ExecutionProcess::find_by_id(&self.db().pool, *id).await {
            Ok(Some(process)) => process,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(execution_id = %id, "Could not load execution process to cache its normalized log: {e}");
                return;
            }
        };
        // Guards against a caller racing this in before the row's status
        // transition is visible; a running process still has entries to
        // come, and caching it now would freeze a moving target.
        if process.status == ExecutionProcessStatus::Running {
            return;
        }

        let cache_path =
            utils::execution_logs::process_normalized_log_file_path(process.session_id, *id);
        cache_execution_from_history(&cache_path, msg_store).await;
    }

    async fn start_workspace(
        &self,
        workspace: &Workspace,
        executor_config: ExecutorConfig,
        prompt: String,
    ) -> Result<ExecutionProcess, ContainerError> {
        WorkspaceCreationProgress::report(
            &self.db().pool,
            workspace.id,
            WorkspaceCreationPhase::Worktrees,
        )
        .await;
        // Create container
        self.create(workspace).await?;
        WorkspaceCreationProgress::report(
            &self.db().pool,
            workspace.id,
            WorkspaceCreationPhase::Execution,
        )
        .await;

        let repos = WorkspaceRepo::find_repos_for_workspace(&self.db().pool, workspace.id).await?;

        let workspace = Workspace::find_by_id(&self.db().pool, workspace.id)
            .await?
            .ok_or(SqlxError::RowNotFound)?;

        // Reserve before publishing the session row: a follow-up can discover
        // it immediately, including while parallel setup is still starting.
        let session_id = Uuid::new_v4();
        with_session_admission(session_id, async {
            let session = Session::create(
                &self.db().pool,
                &CreateSession {
                    executor: Some(executor_config.executor.to_string()),
                    name: None,
                },
                session_id,
                workspace.id,
            )
            .await?;

            let repos_with_setup: Vec<_> =
                repos.iter().filter(|r| r.setup_script.is_some()).collect();

            let all_parallel = repos_with_setup.iter().all(|r| r.parallel_setup_script);

            let cleanup_action = self.cleanup_actions_for_repos(&repos);

            let working_dir = session
                .agent_working_dir
                .as_ref()
                .filter(|dir| !dir.is_empty())
                .cloned();

            // Several projects can share a single repository (e.g. different
            // services in a homelab monorepo). When this workspace targets a
            // subdirectory of a shared repo, tell the agent which one it is on.
            let prompt = scope_initial_prompt_to_working_dir(prompt, &repos);

            let coding_action = ExecutorAction::new(
                ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                    prompt,
                    executor_config: executor_config.clone(),
                    working_dir,
                }),
                cleanup_action.map(Box::new),
            );

            let execution_process = if all_parallel {
                // All parallel: start each setup independently, then start coding agent
                for repo in &repos_with_setup {
                    if let Some(action) = Self::setup_action_for_repo(repo)
                        && let Err(e) = self
                            .start_execution(
                                &workspace,
                                &session,
                                &action,
                                &ExecutionProcessRunReason::SetupScript,
                            )
                            .await
                    {
                        tracing::warn!(?e, "Failed to start setup script in parallel mode");
                    }
                }
                self.start_execution(
                    &workspace,
                    &session,
                    &coding_action,
                    &ExecutionProcessRunReason::CodingAgent,
                )
                .await?
            } else {
                // Any sequential: chain ALL setups → coding agent via next_action
                let main_action =
                    Self::build_sequential_setup_chain(&repos_with_setup, coding_action);
                self.start_execution(
                    &workspace,
                    &session,
                    &main_action,
                    &ExecutionProcessRunReason::SetupScript,
                )
                .await?
            };

            Ok(execution_process)
        })
        .await
    }

    /// True during the terminal-row/queue-handoff gap owned by an exit monitor.
    async fn session_turn_unsettled(&self, _session_id: Uuid) -> Result<bool, ContainerError> {
        Ok(false)
    }

    async fn start_execution(
        &self,
        workspace: &Workspace,
        session: &Session,
        executor_action: &ExecutorAction,
        run_reason: &ExecutionProcessRunReason,
    ) -> Result<ExecutionProcess, ContainerError> {
        self.start_execution_with_id(
            workspace,
            session,
            executor_action,
            run_reason,
            Uuid::new_v4(),
        )
        .await
    }

    /// Start an execution with a caller-owned durable identity. Lifecycle
    /// transitions that cross an HTTP retry boundary use this to make process
    /// creation idempotent instead of creating a second agent after a lost
    /// response.
    async fn start_execution_with_id(
        &self,
        workspace: &Workspace,
        session: &Session,
        executor_action: &ExecutorAction,
        run_reason: &ExecutionProcessRunReason,
        execution_process_id: Uuid,
    ) -> Result<ExecutionProcess, ContainerError> {
        self.start_execution_with_restart_admission(
            workspace,
            session,
            executor_action,
            run_reason,
            execution_process_id,
            None,
        )
        .await
    }

    /// A claimed follow-up needs to know if its prompt entered history even
    /// when dispatch fails and the database is unavailable for a second read.
    async fn start_execution_with_restart_admission(
        &self,
        workspace: &Workspace,
        session: &Session,
        executor_action: &ExecutorAction,
        run_reason: &ExecutionProcessRunReason,
        execution_process_id: Uuid,
        restart: Option<&mut RestartAdmission<'_>>,
    ) -> Result<ExecutionProcess, ContainerError> {
        with_session_admission(session.id, async {
            let _launch_guard = workspace_execution_gate(workspace.id)
                .try_read_owned()
                .map_err(|_| {
                    ContainerError::Other(anyhow!(
                        "Workspace execution start rejected while its process group is restarting"
                    ))
                })?;
            self.start_execution_admitted(
                workspace,
                session,
                executor_action,
                run_reason,
                execution_process_id,
                restart,
            )
            .await
        })
        .await
    }

    /// Recovery-only execution entry point. The caller must hold the
    /// workspace's exclusive execution-start guard.
    async fn start_execution_during_workspace_restart(
        &self,
        workspace: &Workspace,
        session: &Session,
        executor_action: &ExecutorAction,
        run_reason: &ExecutionProcessRunReason,
    ) -> Result<ExecutionProcess, ContainerError> {
        // Workspace restart only replays persistent helpers. They do not own
        // a coding turn and must not wait on its admission while holding the
        // exclusive workspace gate.
        if !run_reason.is_persistent() {
            return Err(ContainerError::Other(anyhow!(
                "Workspace restart may only replay persistent executions"
            )));
        }
        self.start_execution_admitted(
            workspace,
            session,
            executor_action,
            run_reason,
            Uuid::new_v4(),
            None,
        )
        .await
    }

    /// Start a continuation that has already been claimed by execution
    /// finalization. Unlike a new user/tool launch, this waits for workspace
    /// recovery so cleanup chains and dequeued follow-ups are not lost.
    async fn start_execution_after_workspace_restart(
        &self,
        workspace: &Workspace,
        session: &Session,
        executor_action: &ExecutorAction,
        run_reason: &ExecutionProcessRunReason,
        restart: Option<&mut RestartAdmission<'_>>,
    ) -> Result<ExecutionProcess, ContainerError> {
        with_session_admission(session.id, async {
            let _launch_guard = workspace_execution_gate(workspace.id).read_owned().await;
            self.start_execution_admitted(
                workspace,
                session,
                executor_action,
                run_reason,
                Uuid::new_v4(),
                restart,
            )
            .await
        })
        .await
    }

    /// Internal launch after the caller has serialized its queue/start decision.
    async fn start_execution_admitted(
        &self,
        workspace: &Workspace,
        session: &Session,
        executor_action: &ExecutorAction,
        run_reason: &ExecutionProcessRunReason,
        execution_process_id: Uuid,
        restart: Option<&mut RestartAdmission<'_>>,
    ) -> Result<ExecutionProcess, ContainerError> {
        if *run_reason == ExecutionProcessRunReason::CodingAgent
            && ExecutionProcess::has_running_coding_agent_for_session(&self.db().pool, session.id)
                .await?
        {
            return Err(ContainerError::SessionBusy(session.id));
        }
        // Create new execution process record
        // Capture current HEAD per repository as the "before" commit for this execution
        let repositories =
            WorkspaceRepo::find_repos_for_workspace(&self.db().pool, workspace.id).await?;
        if repositories.is_empty() {
            return Err(ContainerError::Other(anyhow!(
                "Workspace has no repositories configured"
            )));
        }

        let workspace_root = workspace
            .container_ref
            .as_ref()
            .map(std::path::PathBuf::from)
            .ok_or_else(|| ContainerError::Other(anyhow!("Container ref not found")))?;

        let mut repo_states = Vec::with_capacity(repositories.len());
        for repo in &repositories {
            let repo_path = workspace_root.join(&repo.name);
            let before_head_commit = self.git().get_head_info(&repo_path).ok().map(|h| h.oid);
            repo_states.push(CreateExecutionProcessRepoState {
                repo_id: repo.id,
                before_head_commit,
                after_head_commit: None,
                merge_commit: None,
            });
        }
        let create_execution_process = CreateExecutionProcess {
            session_id: session.id,
            executor_action: executor_action.clone(),
            run_reason: run_reason.clone(),
        };

        // From the moment the row is visible until dispatch returns, a
        // dropped caller future would leave it `Running` with no owner. The
        // guard ends it in that case. It is registered before the insert:
        // `create` writes the row and then awaits more work, and a stop
        // arriving in that gap must find the start in flight rather than end a
        // row that is about to launch.
        if restart.as_ref().is_some_and(|claim| !claim.admit()) {
            return Err(ContainerError::Other(anyhow!(
                "Workspace restart was cancelled"
            )));
        }
        let start_guard =
            ExecutionStartGuard::register(self.db().pool.clone(), execution_process_id, session.id);
        let execution_process = ExecutionProcess::create_tracking_insert(
            &self.db().pool,
            &create_execution_process,
            execution_process_id,
            &repo_states,
            restart.map(|claim| &mut claim.created),
        )
        .await?;
        // A process is about to write to the worktree (any run reason). Only mark
        // the stats dirty: a running workspace is re-checked on the
        // fingerprint-gated cadence and recomputed once more when it exits.
        crate::services::workspace_diff_stats::WORKSPACE_DIFF_STATS.invalidate(workspace.id);
        if *run_reason != ExecutionProcessRunReason::ArchiveScript {
            self.activate_workspace(workspace.id).await?;
        }

        if let Some(prompt) = match executor_action.typ() {
            ExecutorActionType::CodingAgentInitialRequest(coding_agent_request) => {
                Some(coding_agent_request.prompt.clone())
            }
            ExecutorActionType::CodingAgentFollowUpRequest(follow_up_request) => {
                Some(follow_up_request.prompt.clone())
            }
            ExecutorActionType::ReviewRequest(review_request) => {
                Some(review_request.prompt.clone())
            }
            ExecutorActionType::ScriptRequest(_) => None,
        } {
            let create_coding_agent_turn = CreateCodingAgentTurn {
                execution_process_id: execution_process.id,
                prompt: Some(prompt),
            };

            let coding_agent_turn_id = Uuid::new_v4();

            CodingAgentTurn::create(
                &self.db().pool,
                &create_coding_agent_turn,
                coding_agent_turn_id,
            )
            .await?;
        }

        let dispatch_result = self
            .dispatch_execution(workspace, &execution_process, executor_action)
            .await;
        let start_outcome = start_guard.disarm();
        if let Err(start_error) = dispatch_result {
            // Mark process as failed, unless an explicit stop already ended
            // it before launch: that stop's outcome stands.
            if start_outcome == StartOutcome::StoppedBeforeLaunch {
                tracing::info!(
                    execution_id = %execution_process.id,
                    "Execution start gave up: it was stopped before it launched"
                );
            } else if let Err(update_error) = ExecutionProcess::complete_if_running(
                &self.db().pool,
                execution_process.id,
                if matches!(start_error, ContainerError::DispatchOutcomeUnknown(_)) {
                    ExecutionProcessStatus::Indeterminate
                } else {
                    ExecutionProcessStatus::Failed
                },
            )
            .await
            {
                tracing::error!(
                    "Failed to mark execution process {} as failed after start error: {}",
                    execution_process.id,
                    update_error
                );
            }
            // Emit stderr error message
            let log_message = LogMsg::Stderr(format!("Failed to start execution: {start_error}"));
            if let Err(e) = execution_process::append_log_message(
                session.id,
                execution_process.id,
                &log_message,
            )
            .await
            {
                tracing::error!(
                    "Failed to write error log for execution {}: {}",
                    execution_process.id,
                    e
                );
            }

            // Emit NextAction with failure context for coding agent requests
            if let ContainerError::ExecutorError(ExecutorError::ExecutableNotFound { program }) =
                &start_error
            {
                let help_text = format!("The required executable `{program}` is not installed.");
                let error_message = NormalizedEntry {
                    timestamp: None,
                    entry_type: NormalizedEntryType::ErrorMessage {
                        error_type: NormalizedEntryError::SetupRequired,
                    },
                    content: help_text,
                    metadata: None,
                };
                let patch = ConversationPatch::add_normalized_entry(2, error_message);
                if let Err(e) = execution_process::append_log_message(
                    session.id,
                    execution_process.id,
                    &LogMsg::JsonPatch(patch),
                )
                .await
                {
                    tracing::error!(
                        "Failed to write setup-required log for execution {}: {}",
                        execution_process.id,
                        e
                    );
                }
            };
            return Err(start_error);
        }

        self.start_execution_log_pipeline(workspace, &execution_process, executor_action, true)
            .await;

        // Reset the reported pipeline stage only when a *new coding-agent*
        // execution begins (not for setup/cleanup/archive/dev-server runs,
        // which would otherwise wrongly wipe a live stage). The tracker
        // spawned below will repopulate it as the fresh execution reports
        // markers.
        if *run_reason == ExecutionProcessRunReason::CodingAgent
            && let Err(e) =
                Workspace::set_current_pipeline_stage(&self.db().pool, workspace.id, None).await
        {
            tracing::warn!(
                "Failed to reset current_pipeline_stage for workspace {}: {}",
                workspace.id,
                e
            );
        }

        // Provision the SpecKit scaffold for SpecKit workspaces. Durable gate
        // first (`speckit_feature_key` set — covers follow-ups after the first
        // provisioning), else the tightened prompt gate (a composed
        // `## Pipeline` block that names a `/speckit.` command). Provisioning
        // failure must never block the execution: warn and continue.
        if *run_reason == ExecutionProcessRunReason::CodingAgent {
            let prompt = match executor_action.typ() {
                ExecutorActionType::CodingAgentInitialRequest(request) => {
                    Some(request.prompt.as_str())
                }
                ExecutorActionType::CodingAgentFollowUpRequest(request) => {
                    Some(request.prompt.as_str())
                }
                _ => None,
            };
            let speckit_enabled = workspace.speckit_feature_key.is_some()
                || prompt.is_some_and(crate::services::speckit::is_speckit_pipeline);
            if speckit_enabled
                && let Err(e) =
                    crate::services::speckit::provision_workspace(&self.db().pool, workspace).await
            {
                tracing::warn!(
                    "Failed to provision SpecKit scaffold for workspace {}: {}",
                    workspace.id,
                    e
                );
            }
        }

        self.spawn_execution_stage_tracker(workspace, &execution_process)
            .await;

        Ok(execution_process)
    }

    async fn try_start_next_action(&self, ctx: &ExecutionContext) -> Result<(), ContainerError> {
        let action = ctx.execution_process.executor_action()?;
        let next_action = if let Some(next_action) = action.next_action() {
            next_action
        } else {
            tracing::debug!("No next action configured");
            return Ok(());
        };

        // Determine the run reason of the next action
        let next_run_reason = match (action.typ(), next_action.typ()) {
            (ExecutorActionType::ScriptRequest(_), ExecutorActionType::ScriptRequest(_)) => {
                ExecutionProcessRunReason::SetupScript
            }
            (
                ExecutorActionType::CodingAgentInitialRequest(_)
                | ExecutorActionType::CodingAgentFollowUpRequest(_)
                | ExecutorActionType::ReviewRequest(_),
                ExecutorActionType::ScriptRequest(_),
            ) => ExecutionProcessRunReason::CleanupScript,
            (
                _,
                ExecutorActionType::CodingAgentFollowUpRequest(_)
                | ExecutorActionType::CodingAgentInitialRequest(_)
                | ExecutorActionType::ReviewRequest(_),
            ) => ExecutionProcessRunReason::CodingAgent,
        };

        if let Err(error) = self
            .start_execution_after_workspace_restart(
                &ctx.workspace,
                &ctx.session,
                next_action,
                &next_run_reason,
                None,
            )
            .await
        {
            // No exit monitor exists for a failed handoff. Settle this chain
            // even if launch failed before creating the next process row.
            if let Err(boundary_error) = SessionTurnBoundary::record_finalized(
                &self.db().pool,
                ctx.session.id,
                ctx.execution_process.id,
            )
            .await
            {
                tracing::error!(?boundary_error, "Failed to record failed handoff boundary");
            }
            return Err(error);
        }

        tracing::debug!("Started next action: {:?}", next_action);
        Ok(())
    }
}

/// Prepend project-scoping context to an initial coding-agent prompt.
///
/// When a workspace targets a subdirectory of a single repository (for example,
/// one service inside a shared homelab monorepo), several projects map to the
/// same repo and the agent is started inside that subdirectory. Nothing in the
/// prompt otherwise tells the agent which project it is working on, so add a
/// short note describing the working directory and asking it to keep changes
/// scoped there. Prompts for multi-repo or whole-repo workspaces are returned
/// unchanged.
fn scope_initial_prompt_to_working_dir(prompt: String, repos: &[Repo]) -> String {
    let [repo] = repos else {
        return prompt;
    };

    let Some(subdir) = repo
        .default_working_dir
        .as_deref()
        .map(str::trim)
        .filter(|subdir| !subdir.is_empty())
    else {
        return prompt;
    };

    let repo_name = &repo.display_name;
    format!(
        "You are working in the `{subdir}` directory of the `{repo_name}` \
         repository, which is shared by multiple projects. This directory is \
         your current working directory and the root of the project for this \
         task—keep your changes scoped to it unless the task explicitly \
         requires touching other parts of the repository.\n\n{prompt}"
    )
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    use chrono::Utc;
    use db::models::repo::Repo;
    use executors::logs::utils::ConversationPatch;
    use futures::StreamExt;
    use serde_json::json;
    use tokio::{sync::Semaphore, time::Duration};
    use uuid::Uuid;

    use super::{
        HistoricalNormalizationLifetime, HistoricalNormalizationRegistry, LogMsg,
        cache_execution_from_history, indexed_entry_patches_from_history, is_indexed_entry_patch,
        lock_workspace_execution_starts, normalized_entries_from_history,
        normalized_entries_from_sources, replay_materialized_log,
        reset_would_discard_uncommitted_work, scope_initial_prompt_to_working_dir,
        workspace_execution_gate,
    };

    #[tokio::test(start_paused = true)]
    async fn session_admission_serializes_follow_up_nine_seconds_into_startup() {
        use db::models::scratch::DraftFollowUpData;
        use executors::{executors::BaseCodingAgent, profile::ExecutorConfig};

        use super::with_session_admission;
        use crate::services::queued_message::QueuedMessageService;
        let session = Uuid::new_v4();
        let running = Arc::new(AtomicBool::new(false));
        let queue = QueuedMessageService::new();
        let startup_entered = Arc::new(Semaphore::new(0));
        let release_startup = Arc::new(Semaphore::new(0));
        let initial = tokio::spawn({
            let running = running.clone();
            let entered = startup_entered.clone();
            let release = release_startup.clone();
            async move {
                with_session_admission(session, async {
                    entered.add_permits(1);
                    release.acquire().await.unwrap().forget();
                    assert!(!running.swap(true, Ordering::SeqCst));
                })
                .await
            }
        });
        startup_entered.acquire().await.unwrap().forget();
        tokio::time::advance(Duration::from_secs(9)).await;
        let follow_up = tokio::spawn({
            let running = running.clone();
            let queue = queue.clone();
            async move {
                with_session_admission(session, async {
                    assert!(
                        running.load(Ordering::SeqCst),
                        "follow-up must not observe idle during startup"
                    );
                    assert!(queue.queue_message_if_empty(
                        session,
                        DraftFollowUpData {
                            message: "Correction: open PR and stop".into(),
                            executor_config: ExecutorConfig::new(BaseCodingAgent::ClaudeCode),
                        },
                    ));
                })
                .await
            }
        });
        tokio::task::yield_now().await;
        assert!(!follow_up.is_finished());
        // Other sessions remain available while this startup is suspended.
        with_session_admission(Uuid::new_v4(), async {}).await;
        release_startup.add_permits(1);
        initial.await.unwrap();
        follow_up.await.unwrap();
        assert!(queue.has_queued(session));
        with_session_admission(session, async {
            running.store(false, Ordering::SeqCst);
            let message = queue.take_queued(session).unwrap();
            assert_eq!(message.data.message, "Correction: open PR and stop");
            // A nested continuation reuses admission; spawned tasks cannot.
            with_session_admission(session, async {
                assert!(!running.swap(true, Ordering::SeqCst));
            })
            .await;
        })
        .await;
        assert!(!queue.has_queued(session));
    }

    #[tokio::test]
    async fn cancelled_session_admission_releases_guard_and_spawned_tasks_do_not_inherit_it() {
        use super::with_session_admission;
        let session = Uuid::new_v4();
        let entered = Arc::new(Semaphore::new(0));
        let owner = tokio::spawn({
            let entered = entered.clone();
            async move {
                with_session_admission(session, async {
                    entered.add_permits(1);
                    std::future::pending::<()>().await;
                })
                .await
            }
        });
        entered.acquire().await.unwrap().forget();
        let follower =
            tokio::spawn(async move { with_session_admission(session, async { 42 }).await });
        tokio::task::yield_now().await;
        assert!(!follower.is_finished());
        owner.abort();
        let _ = owner.await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), follower)
                .await
                .unwrap()
                .unwrap(),
            42
        );
    }

    #[tokio::test]
    async fn child_task_does_not_inherit_session_admission() {
        use super::with_session_admission;
        let session = Uuid::new_v4();
        let mut child = None;
        with_session_admission(session, async {
            let handle =
                tokio::spawn(async move { with_session_admission(session, async { 7 }).await });
            tokio::task::yield_now().await;
            assert!(!handle.is_finished());
            child = Some(handle);
        })
        .await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), child.unwrap())
                .await
                .unwrap()
                .unwrap(),
            7
        );
    }

    #[tokio::test]
    async fn workspace_restart_gate_rejects_ordinary_execution_starts() {
        let workspace_id = Uuid::new_v4();
        let restart_guard = lock_workspace_execution_starts(workspace_id).await;
        assert!(
            workspace_execution_gate(workspace_id)
                .try_read_owned()
                .is_err(),
            "ordinary launch should fail promptly rather than deadlock an active agent"
        );

        drop(restart_guard);
        assert!(
            workspace_execution_gate(workspace_id)
                .try_read_owned()
                .is_ok(),
            "ordinary launch should be admitted after restart finishes"
        );
    }

    #[tokio::test]
    async fn workspace_restart_gate_defers_owned_lifecycle_continuations() {
        let workspace_id = Uuid::new_v4();
        let restart_guard = lock_workspace_execution_starts(workspace_id).await;
        let continuation =
            tokio::spawn(async move { workspace_execution_gate(workspace_id).read_owned().await });

        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!continuation.is_finished());

        drop(restart_guard);
        tokio::time::timeout(Duration::from_secs(1), continuation)
            .await
            .expect("owned continuation should resume when restart finishes")
            .expect("continuation waiter should not panic");
    }

    #[test]
    fn indexed_entry_patches_are_kept_and_repo_diff_patches_are_not() {
        let entry_patch = ConversationPatch::add_stdout(3, "hello".to_string());
        assert!(is_indexed_entry_patch(&entry_patch));

        let diff_patch = ConversationPatch::add_repo_diff(
            "repo",
            "src/main.rs",
            utils::diff::Diff {
                change: utils::diff::DiffChangeKind::Added,
                old_path: None,
                new_path: Some("src/main.rs".to_string()),
                old_content: None,
                new_content: None,
                content_omitted: false,
                additions: None,
                deletions: None,
                repo_id: None,
            },
        );
        assert!(!is_indexed_entry_patch(&diff_patch));

        let removed_diff_patch = ConversationPatch::remove_diff("repo/src/main.rs".to_string());
        assert!(!is_indexed_entry_patch(&removed_diff_patch));
    }

    #[tokio::test]
    async fn dropping_historical_normalization_aborts_its_tasks() {
        let permit = Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap();
        let task = tokio::spawn(std::future::pending::<()>());
        let lifetime = HistoricalNormalizationLifetime {
            _permit: permit,
            _lease: HistoricalNormalizationRegistry::default()
                .acquire(Uuid::new_v4())
                .await,
            tasks: vec![task.abort_handle()],
            execution_id: Uuid::new_v4(),
            completed: Arc::new(AtomicBool::new(false)),
        };

        drop(lifetime);

        assert!(task.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn historical_normalization_is_single_flight_per_execution() {
        let registry = Arc::new(HistoricalNormalizationRegistry::default());
        let execution_id = Uuid::new_v4();
        let leader = registry.acquire(execution_id).await;
        assert!(!leader.joined_existing);

        let waiter_registry = registry.clone();
        let waiter = tokio::spawn(async move { waiter_registry.acquire(execution_id).await });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());

        drop(leader);
        let waiter = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        assert!(waiter.joined_existing);
    }

    #[tokio::test]
    async fn historical_normalization_does_not_serialize_different_executions() {
        let registry = HistoricalNormalizationRegistry::default();
        let _first = registry.acquire(Uuid::new_v4()).await;

        tokio::time::timeout(Duration::from_millis(100), registry.acquire(Uuid::new_v4()))
            .await
            .expect("a different execution must acquire independently");
    }

    #[tokio::test]
    async fn canceled_waiter_does_not_release_the_leader() {
        let registry = Arc::new(HistoricalNormalizationRegistry::default());
        let execution_id = Uuid::new_v4();
        let leader = registry.acquire(execution_id).await;

        let waiter_registry = registry.clone();
        let waiter = tokio::spawn(async move { waiter_registry.acquire(execution_id).await });
        tokio::task::yield_now().await;
        waiter.abort();
        assert!(matches!(waiter.await, Err(error) if error.is_cancelled()));

        let retry_registry = registry.clone();
        let retry = tokio::spawn(async move { retry_registry.acquire(execution_id).await });
        tokio::task::yield_now().await;
        assert!(!retry.is_finished());
        drop(leader);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), retry)
                .await
                .unwrap()
                .unwrap()
                .joined_existing
        );
    }

    #[tokio::test]
    async fn abandoned_leader_allows_a_waiter_to_retry() {
        let registry = Arc::new(HistoricalNormalizationRegistry::default());
        let execution_id = Uuid::new_v4();
        let leader = registry.acquire(execution_id).await;
        let waiter_registry = registry.clone();
        let waiter = tokio::spawn(async move { waiter_registry.acquire(execution_id).await });
        tokio::task::yield_now().await;

        drop(leader);

        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn dead_historical_normalization_cells_are_reclaimed() {
        let registry = HistoricalNormalizationRegistry::default();
        let first_id = Uuid::new_v4();
        drop(registry.acquire(first_id).await);

        let _second = registry.acquire(Uuid::new_v4()).await;
        let cells = registry.cells.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(cells.len(), 1);
        assert!(!cells.contains_key(&first_id));
    }

    #[tokio::test]
    async fn waiter_replays_the_sidecar_published_by_the_leader() {
        let registry = Arc::new(HistoricalNormalizationRegistry::default());
        let execution_id = Uuid::new_v4();
        let leader = registry.acquire(execution_id).await;
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("execution.normalized.jsonl");

        let waiter_registry = registry.clone();
        let waiter_path = cache_path.clone();
        let waiter = tokio::spawn(async move {
            let _lease = waiter_registry.acquire(execution_id).await;
            replay_materialized_log(&waiter_path, execution_id, "test_after_wait").await
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());

        let entries = vec![json!({"type": "NORMALIZED_ENTRY", "content": "complete"})];
        super::normalized_log_cache::write(
            &cache_path,
            super::normalized_log_cache::CacheHeader {
                version: super::normalized_log_cache::CACHE_VERSION,
                entry_count: entries.len(),
                truncated: false,
            },
            &entries,
        )
        .await
        .unwrap();
        drop(leader);

        let mut stream = waiter.await.unwrap().expect("waiter should replay cache");
        let mut patches = Vec::new();
        while let Some(message) = stream.next().await {
            if let LogMsg::JsonPatch(patch) = message.unwrap() {
                patches.push(patch);
            }
        }
        assert_eq!(
            super::normalized_log_cache::materialize_entries(&patches).unwrap(),
            entries
        );
    }

    #[tokio::test]
    async fn valid_materialized_log_is_immediately_replayable() {
        let execution_id = Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("execution.normalized.jsonl");
        let entries = vec![json!("cached")];
        super::normalized_log_cache::write(
            &cache_path,
            super::normalized_log_cache::CacheHeader {
                version: super::normalized_log_cache::CACHE_VERSION,
                entry_count: entries.len(),
                truncated: false,
            },
            &entries,
        )
        .await
        .unwrap();

        let started = std::time::Instant::now();
        let mut stream = replay_materialized_log(&cache_path, execution_id, "test_optimistic")
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(matches!(
            stream.next().await.unwrap().unwrap(),
            LogMsg::JsonPatch(_)
        ));
    }

    /// Regression test for VAS-440: a cache hit replays the settled entry as
    /// a `{"type": "NORMALIZED_ENTRY", "content": {...}}` patch value — the
    /// same shape `PatchType` serializes to — not a bare `NormalizedEntry`.
    /// `normalized_entries` must unwrap that wrapper before deserializing,
    /// or every cached turn's messages silently disappear.
    #[tokio::test]
    async fn a_cached_normalized_entry_survives_the_read_pipeline_normalized_entries_uses() {
        let execution_id = Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("execution.normalized.jsonl");

        let entry = super::NormalizedEntry {
            timestamp: None,
            entry_type: super::NormalizedEntryType::AssistantMessage,
            content: "the fix is deployed".to_string(),
            metadata: None,
        };
        let patches = vec![ConversationPatch::add_normalized_entry(0, entry.clone())];
        let materialized = super::normalized_log_cache::materialize_entries(&patches).unwrap();
        super::normalized_log_cache::write(
            &cache_path,
            super::normalized_log_cache::CacheHeader {
                version: super::normalized_log_cache::CACHE_VERSION,
                entry_count: materialized.len(),
                truncated: false,
            },
            &materialized,
        )
        .await
        .unwrap();

        // Mirrors `normalized_entries`: consume the replayed stream, keep
        // only `/entries/<index>` patches, materialize, then deserialize.
        let mut stream = replay_materialized_log(&cache_path, execution_id, "test")
            .await
            .expect("a fresh cache must replay");
        let mut replayed = Vec::new();
        while let Some(message) = stream.next().await {
            match message.unwrap() {
                LogMsg::JsonPatch(patch) if is_indexed_entry_patch(&patch) => replayed.push(patch),
                LogMsg::Finished => break,
                _ => {}
            }
        }
        let values = super::normalized_log_cache::materialize_entries(&replayed).unwrap();
        let entries: Vec<_> = values
            .iter()
            .filter_map(super::normalized_entry_from_patch_value)
            .collect();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, entry.content);
        assert!(matches!(
            entries[0].entry_type,
            super::NormalizedEntryType::AssistantMessage
        ));
    }

    /// Regression test for VAS-440's second half: a finished turn writes its
    /// sidecar straight from the in-memory store — no reader ever has to
    /// open `stream_normalized_logs` first for the cache to exist.
    #[tokio::test]
    async fn a_finished_turn_writes_its_sidecar_without_anyone_opening_logs_first() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("execution.normalized.jsonl");

        let store = utils::msg_store::MsgStore::live();
        let entry = super::NormalizedEntry {
            timestamp: None,
            entry_type: super::NormalizedEntryType::AssistantMessage,
            content: "turn finished".to_string(),
            metadata: None,
        };
        store.push_patch(ConversationPatch::add_normalized_entry(0, entry.clone()));

        assert!(
            super::normalized_log_cache::read(&cache_path)
                .await
                .is_none()
        );

        let wrote = cache_execution_from_history(&cache_path, &store).await;

        assert!(wrote);
        let (_, cached) = super::normalized_log_cache::read(&cache_path)
            .await
            .expect("the sidecar must exist as soon as the store is written, unread");
        let entries: Vec<_> = cached
            .iter()
            .filter_map(super::normalized_entry_from_patch_value)
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, entry.content);
        let observed = entries[0].timestamp.as_ref().expect("live step has a time");
        assert!(chrono::DateTime::parse_from_rfc3339(observed).is_ok());
        let live = normalized_entries_from_history(&Uuid::new_v4(), &store).expect("live snapshot");
        assert_eq!(live[0].timestamp.as_ref(), Some(observed));
    }

    /// A store with nothing to say (e.g. a turn that errored before any
    /// entry was produced) must not write an empty sidecar that a reader
    /// could mistake for "materialized, zero messages" versus "never
    /// materialized, ask again."
    #[tokio::test]
    async fn an_empty_store_writes_no_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("execution.normalized.jsonl");
        let store = utils::msg_store::MsgStore::new();

        let wrote = cache_execution_from_history(&cache_path, &store).await;

        assert!(!wrote);
        assert!(
            super::normalized_log_cache::read(&cache_path)
                .await
                .is_none()
        );
    }

    /// Regression test for the `/messages` timeout: reading an execution that
    /// is still running must return the conversation so far, not wait for the
    /// turn to end.
    ///
    /// The store is deliberately left in the state a running turn has it:
    /// `Finished` never pushed, and the store still alive (so its broadcast
    /// sender is not dropped). Under the old implementation — which drained
    /// `stream_normalized_logs` until `Finished` — this could not return, so
    /// the deadline below is what fails if that wait is reintroduced.
    #[tokio::test]
    async fn a_running_execution_reads_the_messages_it_has_produced_so_far() {
        let execution_id = Uuid::new_v4();
        let store = utils::msg_store::MsgStore::new();

        for (index, (entry_type, content)) in [
            (super::NormalizedEntryType::UserMessage, "why is it slow?"),
            (
                super::NormalizedEntryType::AssistantMessage,
                "still looking",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            store.push_patch(ConversationPatch::add_normalized_entry(
                index,
                super::NormalizedEntry {
                    timestamp: None,
                    entry_type,
                    content: content.to_string(),
                    metadata: None,
                },
            ));
        }

        // Exercises the real source choice, with a settled stream that never
        // yields — standing in for the live tail that only ends when the turn
        // does. If the live-store preference is removed, this drains forever
        // and the deadline fires, which is exactly the reported bug.
        let opened_settled_stream = Arc::new(AtomicBool::new(false));
        let opened = opened_settled_stream.clone();
        let entries = tokio::time::timeout(
            Duration::from_secs(5),
            normalized_entries_from_sources(&execution_id, Some(Arc::new(store)), || async move {
                opened.store(true, Ordering::Relaxed);
                Some(futures::stream::pending().boxed())
            }),
        )
        .await
        .expect("a running execution's messages must not wait for the turn to end")
        .expect("buffered entry patches must materialize");

        assert!(
            !opened_settled_stream.load(Ordering::Relaxed),
            "a live store must be snapshotted, not re-derived from the log stream"
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].content, "why is it slow?");
        assert_eq!(entries[1].content, "still looking");
        // The latest assistant text is present while the turn is still
        // running: it is a progress signal, not evidence the turn ended.
        assert!(matches!(
            entries[1].entry_type,
            super::NormalizedEntryType::AssistantMessage
        ));
    }

    /// Documents *why* the deadline in the test above is load-bearing: the
    /// stream shape `stream_normalized_logs` hands a live subscriber does not
    /// terminate while the store is alive, because the `Finished` the store
    /// would push is filtered out and the chained sentinel is only reached
    /// once the broadcast sender drops.
    #[tokio::test]
    async fn a_live_stores_log_stream_does_not_terminate_on_its_own() {
        let store = utils::msg_store::MsgStore::new();
        store.push_patch(ConversationPatch::add_normalized_entry(
            0,
            super::NormalizedEntry {
                timestamp: None,
                entry_type: super::NormalizedEntryType::AssistantMessage,
                content: "working".to_string(),
                metadata: None,
            },
        ));
        // A running turn pushes this; the filter below drops it, so it cannot
        // act as the consumer's termination signal.
        store.push_finished();

        let mut stream = store
            .history_plus_stream()
            .filter(|msg| futures::future::ready(matches!(msg, Ok(LogMsg::JsonPatch(..)) | Err(_))))
            .chain(futures::stream::once(async {
                Ok::<_, std::io::Error>(LogMsg::Finished)
            }))
            .boxed();

        let drained = tokio::time::timeout(Duration::from_millis(50), async {
            while let Some(item) = stream.next().await {
                if matches!(item, Ok(LogMsg::Finished)) {
                    return;
                }
            }
        })
        .await;

        assert!(
            drained.is_err(),
            "the live tail must be the thing that never ends — if this now \
             terminates, the snapshot read's deadline no longer proves anything"
        );
    }

    /// A running execution's snapshot applies the same patch scoping a
    /// finished one does: repo-diff patches are not messages, and a turn that
    /// has produced nothing yet reads as empty rather than blocking.
    #[tokio::test]
    async fn a_running_execution_snapshot_keeps_only_conversation_entries() {
        let execution_id = Uuid::new_v4();
        let store = utils::msg_store::MsgStore::new();

        let empty = normalized_entries_from_history(&execution_id, &store)
            .expect("a store with nothing buffered must read as empty, not fail");
        assert!(empty.is_empty());

        store.push_patch(ConversationPatch::add_normalized_entry(
            0,
            super::NormalizedEntry {
                timestamp: None,
                entry_type: super::NormalizedEntryType::AssistantMessage,
                content: "edited a file".to_string(),
                metadata: None,
            },
        ));
        store.push_patch(ConversationPatch::add_repo_diff(
            "repo",
            "src/main.rs",
            utils::diff::Diff {
                change: utils::diff::DiffChangeKind::Added,
                old_path: None,
                new_path: Some("src/main.rs".to_string()),
                old_content: None,
                new_content: None,
                content_omitted: false,
                additions: None,
                deletions: None,
                repo_id: None,
            },
        ));
        store.push_stdout("raw output that is not a normalized entry");

        assert_eq!(indexed_entry_patches_from_history(&store).len(), 1);

        let entries = normalized_entries_from_history(&execution_id, &store)
            .expect("conversation entries must materialize alongside a repo diff");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "edited a file");
    }

    /// With no live store the settled stream is still the source, so finished
    /// executions keep reading exactly as before.
    #[tokio::test]
    async fn a_finished_execution_still_reads_from_its_settled_stream() {
        let execution_id = Uuid::new_v4();
        let patch = ConversationPatch::add_normalized_entry(
            0,
            super::NormalizedEntry {
                timestamp: None,
                entry_type: super::NormalizedEntryType::AssistantMessage,
                content: "the turn is over".to_string(),
                metadata: None,
            },
        );

        let entries = tokio::time::timeout(
            Duration::from_secs(5),
            normalized_entries_from_sources(&execution_id, None, || async move {
                Some(
                    futures::stream::iter(vec![Ok(LogMsg::JsonPatch(patch)), Ok(LogMsg::Finished)])
                        .boxed(),
                )
            }),
        )
        .await
        .expect("a settled stream must terminate")
        .expect("its patches must materialize");

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "the turn is over");
    }

    /// Front eviction under the history size cap can drop the `add` that a
    /// surviving `replace` depends on. The read must still answer with the
    /// entries that do apply rather than collapsing to nothing.
    #[tokio::test]
    async fn an_evicted_history_still_yields_the_entries_that_survive() {
        let execution_id = Uuid::new_v4();
        let store = utils::msg_store::MsgStore::new();

        // Entries 0 and 1 were evicted from the front, so history now starts
        // mid-conversation at index 2 — indices stay monotonic, and the
        // `replace` still follows its own `add`, exactly as a normalizer
        // emits them.
        let message = |content: &str| super::NormalizedEntry {
            timestamp: None,
            entry_type: super::NormalizedEntryType::AssistantMessage,
            content: content.to_string(),
            metadata: None,
        };
        store.push_patch(ConversationPatch::add_normalized_entry(
            2,
            message("third message, first one retained"),
        ));
        store.push_patch(ConversationPatch::add_normalized_entry(
            3,
            message("fourth message, still streaming"),
        ));
        store.push_patch(ConversationPatch::replace(
            3,
            message("fourth message, completed"),
        ));
        // An orphan: entry 1's `add` is gone, so this revises nothing.
        store.push_patch(ConversationPatch::replace(1, message("cannot be applied")));

        // Strict materialization fails outright — `add /entries/2` is out of
        // bounds against an empty array — which is why the re-basing pass
        // exists rather than a lenient in-place one.
        let patches = indexed_entry_patches_from_history(&store);
        assert!(super::normalized_log_cache::materialize_entries(&patches).is_err());

        let entries = normalized_entries_from_history(&execution_id, &store)
            .expect("an evicted history must not read as a hard failure");
        assert_eq!(
            entries
                .iter()
                .map(|e| e.content.as_str())
                .collect::<Vec<_>>(),
            vec![
                "third message, first one retained",
                "fourth message, completed",
            ],
            "surviving entries must be re-based, and the replace must land on \
             the right one"
        );
    }

    #[test]
    fn dirty_git_reset_requires_explicit_force() {
        assert!(reset_would_discard_uncommitted_work(true, true, false));
        assert!(!reset_would_discard_uncommitted_work(true, true, true));
        assert!(!reset_would_discard_uncommitted_work(true, false, false));
        assert!(!reset_would_discard_uncommitted_work(false, true, false));
    }

    fn repo_with_working_dir(display_name: &str, working_dir: Option<&str>) -> Repo {
        Repo {
            id: Uuid::new_v4(),
            path: PathBuf::from("/tmp/repo"),
            name: display_name.to_string(),
            display_name: display_name.to_string(),
            setup_script: None,
            cleanup_script: None,
            archive_script: None,
            copy_files: None,
            parallel_setup_script: false,
            local_pipeline_artifacts: false,
            resource_class: Default::default(),
            expected_peak_memory_bytes: None,
            dev_server_script: None,
            default_target_branch: None,
            default_working_dir: working_dir.map(str::to_string),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn prepends_context_when_single_repo_targets_a_subdirectory() {
        let repos = vec![repo_with_working_dir("homelab", Some("services/grafana"))];
        let result = scope_initial_prompt_to_working_dir("Bump the image tag".to_string(), &repos);

        assert!(result.contains("`services/grafana`"));
        assert!(result.contains("`homelab`"));
        assert!(result.ends_with("Bump the image tag"));
    }

    #[test]
    fn leaves_prompt_unchanged_without_a_working_dir() {
        let repos = vec![repo_with_working_dir("homelab", None)];
        let result = scope_initial_prompt_to_working_dir("Do the thing".to_string(), &repos);

        assert_eq!(result, "Do the thing");
    }

    #[test]
    fn leaves_prompt_unchanged_for_empty_working_dir() {
        let repos = vec![repo_with_working_dir("homelab", Some("   "))];
        let result = scope_initial_prompt_to_working_dir("Do the thing".to_string(), &repos);

        assert_eq!(result, "Do the thing");
    }

    #[test]
    fn leaves_prompt_unchanged_for_multi_repo_workspaces() {
        let repos = vec![
            repo_with_working_dir("homelab", Some("services/grafana")),
            repo_with_working_dir("infra", Some("modules/dns")),
        ];
        let result = scope_initial_prompt_to_working_dir("Do the thing".to_string(), &repos);

        assert_eq!(result, "Do the thing");
    }

    mod auto_resume {
        use executors::{
            actions::{
                ExecutorAction, ExecutorActionType,
                coding_agent_follow_up::CodingAgentFollowUpRequest,
                coding_agent_initial::CodingAgentInitialRequest,
                script::{ScriptContext, ScriptRequest, ScriptRequestLanguage},
            },
            executors::BaseCodingAgent,
            profile::ExecutorConfig,
        };

        use crate::services::container::{
            RESUME_INTERRUPTED_PROMPT, executor_config_for_auto_resume,
        };

        fn executor_config() -> ExecutorConfig {
            ExecutorConfig::new(BaseCodingAgent::ClaudeCode)
        }

        fn follow_up_action(prompt: &str) -> ExecutorAction {
            ExecutorAction::new(
                ExecutorActionType::CodingAgentFollowUpRequest(CodingAgentFollowUpRequest {
                    prompt: prompt.to_string(),
                    session_id: "agent-session".to_string(),
                    reset_to_message_id: None,
                    executor_config: executor_config(),
                    working_dir: None,
                }),
                None,
            )
        }

        #[test]
        fn resumes_interrupted_initial_requests() {
            let action = ExecutorAction::new(
                ExecutorActionType::CodingAgentInitialRequest(CodingAgentInitialRequest {
                    prompt: "Build the feature".to_string(),
                    executor_config: executor_config(),
                    working_dir: None,
                }),
                None,
            );

            assert!(executor_config_for_auto_resume(&action).is_some());
        }

        #[test]
        fn resumes_interrupted_user_follow_ups() {
            let action = follow_up_action("Please also add tests");

            assert!(executor_config_for_auto_resume(&action).is_some());
        }

        #[test]
        fn does_not_resume_a_run_twice() {
            // A run whose prompt is the resume prompt was already resumed
            // once; skipping it caps auto-resume in a crash-restart loop.
            let action = follow_up_action(RESUME_INTERRUPTED_PROMPT);

            assert!(executor_config_for_auto_resume(&action).is_none());
        }

        #[test]
        fn does_not_resume_non_coding_agent_actions() {
            let action = ExecutorAction::new(
                ExecutorActionType::ScriptRequest(ScriptRequest {
                    script: "echo hi".to_string(),
                    language: ScriptRequestLanguage::Bash,
                    context: ScriptContext::SetupScript,
                    working_dir: None,
                    poller: None,
                }),
                None,
            );

            assert!(executor_config_for_auto_resume(&action).is_none());
        }
    }

    /// A poller's whole lifetime is inherited from the background helper: it is
    /// stopped on archive because `archive_workspace` sweeps
    /// `ARCHIVE_STOPPED_RUN_REASONS`, and `BackgroundHelper` is in that list.
    /// Inherited guarantees are exactly the ones that regress silently, so this
    /// pins it: a running poller must be in the set archive collects to stop.
    ///
    /// This asserts the *selection*, not the kill — issuing the kill needs a
    /// live `ContainerService` implementation and a real process group, which
    /// is the local-deployment integration surface, not this one.
    #[tokio::test]
    async fn archiving_a_workspace_selects_a_running_poller_for_stopping() {
        use db::models::{
            execution_process::{
                CreateExecutionProcess, ExecutionProcess, ExecutionProcessRunReason,
            },
            session::{CreateSession, Session},
            workspace::{CreateWorkspace, Workspace},
        };
        use executors::actions::{
            ExecutorAction, ExecutorActionType,
            script::{PollerSpec, ScriptContext, ScriptRequest, ScriptRequestLanguage},
        };

        use super::ARCHIVE_STOPPED_RUN_REASONS;

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();

        let workspace = Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "vk/poller-archive-test".to_string(),
                name: Some("poller-archive-test".to_string()),
            },
            Uuid::new_v4(),
        )
        .await
        .unwrap();
        let session = Session::create(
            &pool,
            &CreateSession {
                executor: None,
                name: None,
            },
            Uuid::new_v4(),
            workspace.id,
        )
        .await
        .unwrap();

        let spec = PollerSpec {
            command: "git fetch --dry-run origin main".to_string(),
            interval_secs: 60,
            stop_command: None,
            timeout_secs: Some(60),
        };
        let poller_id = Uuid::new_v4();
        ExecutionProcess::create(
            &pool,
            &CreateExecutionProcess {
                session_id: session.id,
                executor_action: ExecutorAction::new(
                    ExecutorActionType::ScriptRequest(ScriptRequest {
                        script: executors::actions::script::compile_poller_script(&spec),
                        language: ScriptRequestLanguage::Bash,
                        context: ScriptContext::BackgroundHelper,
                        working_dir: None,
                        poller: Some(spec),
                    }),
                    None,
                ),
                run_reason: ExecutionProcessRunReason::BackgroundHelper,
            },
            poller_id,
            &[],
        )
        .await
        .unwrap();

        let mut selected = Vec::new();
        for run_reason in ARCHIVE_STOPPED_RUN_REASONS {
            selected.extend(
                ExecutionProcess::find_running_by_workspace_and_run_reason(
                    &pool,
                    workspace.id,
                    &run_reason,
                )
                .await
                .unwrap(),
            );
        }

        let poller = selected
            .iter()
            .find(|p| p.id == poller_id)
            .expect("archive must select the running poller for stopping");
        let ExecutorActionType::ScriptRequest(script) = poller.executor_action().unwrap().typ()
        else {
            panic!("poller action should be a ScriptRequest");
        };
        assert!(
            script.poller.is_some(),
            "the selected process should still be identifiable as a poller"
        );
    }
}

#[cfg(test)]
mod log_snapshot_tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use executors::logs::utils::ConversationPatch;
    use futures::StreamExt;
    use serde_json::json;
    use tokio::time::Duration;
    use utils::msg_store::MsgStore;
    use uuid::Uuid;

    use super::{
        LogMsg, LogSnapshot, NormalizedEntry, NormalizedEntryType,
        normalized_log_snapshot_from_sources, raw_log_snapshot_from_sources,
    };

    fn assistant(index: usize, content: &str) -> json_patch::Patch {
        ConversationPatch::add_normalized_entry(
            index,
            NormalizedEntry {
                timestamp: None,
                entry_type: NormalizedEntryType::AssistantMessage,
                content: content.to_string(),
                metadata: None,
            },
        )
    }

    fn contents(snapshot: &LogSnapshot) -> Vec<String> {
        snapshot
            .entries
            .iter()
            .map(|entry| {
                entry["content"]["content"]
                    .as_str()
                    .unwrap_or("")
                    .to_string()
            })
            .collect()
    }

    #[tokio::test]
    async fn live_store_is_snapshotted_as_incomplete_without_opening_the_tail() {
        let store = MsgStore::new();
        store.push(LogMsg::JsonPatch(assistant(0, "still working")));
        let opened = Arc::new(AtomicBool::new(false));
        let opened_flag = opened.clone();

        let snapshot = tokio::time::timeout(
            Duration::from_secs(5),
            normalized_log_snapshot_from_sources(
                &Uuid::new_v4(),
                Some(Arc::new(store)),
                false,
                || async move {
                    opened_flag.store(true, Ordering::Relaxed);
                    Some(futures::stream::pending().boxed())
                },
            ),
        )
        .await
        .expect("a live store must be snapshotted, not followed");

        assert!(!opened.load(Ordering::Relaxed));
        assert!(!snapshot.complete, "a live store's answer can still grow");
        assert_eq!(contents(&snapshot), vec!["still working"]);
    }

    #[tokio::test]
    async fn settled_stream_with_finished_is_complete() {
        let patches = vec![
            Ok(LogMsg::JsonPatch(assistant(0, "first"))),
            Ok(LogMsg::JsonPatch(ConversationPatch::add_stdout(
                1,
                "out".to_string(),
            ))),
            Ok(LogMsg::Finished),
        ];
        let snapshot =
            normalized_log_snapshot_from_sources(&Uuid::new_v4(), None, false, || async move {
                Some(futures::stream::iter(patches).boxed())
            })
            .await;

        assert!(snapshot.complete);
        assert_eq!(snapshot.entries.len(), 2);
        assert_eq!(
            snapshot.entries[1],
            json!({"type": "STDOUT", "content": "out"})
        );
    }

    #[tokio::test]
    async fn settled_stream_without_finished_is_not_complete() {
        let patches = vec![
            Ok(LogMsg::JsonPatch(assistant(0, "cut off"))),
            Err(std::io::Error::other("read failed")),
        ];
        let snapshot =
            normalized_log_snapshot_from_sources(&Uuid::new_v4(), None, false, || async move {
                Some(futures::stream::iter(patches).boxed())
            })
            .await;

        assert!(!snapshot.complete, "a source that failed is not settled");
        assert_eq!(contents(&snapshot), vec!["cut off"]);
    }

    #[tokio::test]
    async fn running_status_is_never_complete() {
        let patches = vec![
            Ok(LogMsg::JsonPatch(assistant(0, "recovered after restart"))),
            Ok(LogMsg::Finished),
        ];
        let snapshot =
            normalized_log_snapshot_from_sources(&Uuid::new_v4(), None, true, || async move {
                Some(futures::stream::iter(patches).boxed())
            })
            .await;

        assert!(!snapshot.complete);
    }

    #[tokio::test]
    async fn missing_logs_are_an_empty_settled_answer() {
        let snapshot =
            normalized_log_snapshot_from_sources(&Uuid::new_v4(), None, false, || async { None })
                .await;
        assert_eq!(
            snapshot,
            LogSnapshot {
                entries: Vec::new(),
                complete: true
            }
        );
    }

    #[tokio::test]
    async fn raw_snapshot_keeps_stdout_and_stderr_in_order() {
        let snapshot = raw_log_snapshot_from_sources(None, false, || async {
            Some(vec![
                LogMsg::Stdout("one".to_string()),
                LogMsg::Ready,
                LogMsg::Stderr("two".to_string()),
                LogMsg::Stdout("three".to_string()),
            ])
        })
        .await;

        assert!(snapshot.complete);
        assert_eq!(
            snapshot.entries,
            vec![
                json!({"type": "STDOUT", "content": "one"}),
                json!({"type": "STDERR", "content": "two"}),
                json!({"type": "STDOUT", "content": "three"}),
            ]
        );
    }

    #[tokio::test]
    async fn raw_snapshot_of_a_live_store_is_incomplete() {
        let store = MsgStore::new();
        store.push(LogMsg::Stdout("partial".to_string()));
        let snapshot = raw_log_snapshot_from_sources(Some(Arc::new(store)), false, || async {
            panic!("stored messages must not be read while a live store exists")
        })
        .await;

        assert!(!snapshot.complete);
        assert_eq!(
            snapshot.entries,
            vec![json!({"type": "STDOUT", "content": "partial"})]
        );
    }
}

#[cfg(test)]
mod abandoned_start_tests {
    use std::time::Duration;

    use db::models::{
        execution_process::{ExecutionProcess, ExecutionProcessStatus},
        execution_worker_job::ExecutionWorkerJob,
    };
    use sqlx::SqlitePool;
    use uuid::Uuid;

    use super::{
        ABANDONED_START_AFTER, EXECUTION_STARTS, ExecutionLaunch, ExecutionStartGuard,
        ExecutionStartState, StartOutcome, UnownedStopDecision, begin_execution_launch,
        execution_start_state, fail_abandoned_start, resolve_unowned_stop,
        terminalize_unlaunched_stop, unowned_stop_decision,
    };

    /// Age a registered start past the abandonment bound.
    fn age_past_bound(id: Uuid) {
        let mut entry = EXECUTION_STARTS.get_mut(&id).unwrap();
        entry.since = entry
            .since
            .checked_sub(ABANDONED_START_AFTER + Duration::from_secs(1))
            .expect("the monotonic clock is older than the abandonment bound");
    }

    async fn pool() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    async fn insert_running(pool: &SqlitePool, pgid: Option<i64>) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO execution_processes
               (id, session_id, run_reason, executor_action, status, pgid,
                started_at, created_at, updated_at)
               VALUES (?, ?, 'codingagent', '{}', 'running', ?,
                       datetime('now'), datetime('now'), datetime('now'))"#,
        )
        .bind(id)
        .bind(Uuid::new_v4())
        .bind(pgid)
        .execute(pool)
        .await
        .unwrap();
        id
    }

    async fn status(pool: &SqlitePool, id: Uuid) -> ExecutionProcessStatus {
        sqlx::query_scalar("SELECT status FROM execution_processes WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// The guard's cleanup runs on a spawned task; wait for it to land.
    async fn wait_for_status(
        pool: &SqlitePool,
        id: Uuid,
        expected: ExecutionProcessStatus,
    ) -> ExecutionProcessStatus {
        let mut current = status(pool, id).await;
        for _ in 0..200 {
            if current == expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            current = status(pool, id).await;
        }
        current
    }

    #[tokio::test]
    async fn a_live_guard_reports_the_start_and_disarming_leaves_the_row_running() {
        let pool = pool().await;
        let id = insert_running(&pool, None).await;
        assert_eq!(execution_start_state(id), ExecutionStartState::NotStarting);

        let guard = ExecutionStartGuard::register(pool.clone(), id, Uuid::new_v4());
        assert!(matches!(
            execution_start_state(id),
            ExecutionStartState::Preparing { .. }
        ));

        assert_eq!(guard.disarm(), StartOutcome::Returned);
        assert_eq!(execution_start_state(id), ExecutionStartState::NotStarting);
        // Give a wrongly spawned cleanup time to run before asserting.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(status(&pool, id).await, ExecutionProcessStatus::Running);
    }

    #[tokio::test]
    async fn dropping_an_armed_guard_fails_a_row_that_never_launched() {
        let pool = pool().await;
        let id = insert_running(&pool, None).await;

        drop(ExecutionStartGuard::register(
            pool.clone(),
            id,
            Uuid::new_v4(),
        ));

        assert_eq!(execution_start_state(id), ExecutionStartState::NotStarting);
        assert_eq!(
            wait_for_status(&pool, id, ExecutionProcessStatus::Failed).await,
            ExecutionProcessStatus::Failed
        );
    }

    #[tokio::test]
    async fn dropping_the_future_that_holds_the_guard_fails_the_row() {
        let pool = pool().await;
        let id = insert_running(&pool, None).await;

        // The shape of the incident: the start is parked on an await between
        // row creation and dispatch when its caller goes away.
        let start = tokio::spawn({
            let pool = pool.clone();
            async move {
                let _guard = ExecutionStartGuard::register(pool, id, Uuid::new_v4());
                std::future::pending::<()>().await;
            }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(status(&pool, id).await, ExecutionProcessStatus::Running);

        start.abort();
        let _ = start.await;

        assert_eq!(
            wait_for_status(&pool, id, ExecutionProcessStatus::Failed).await,
            ExecutionProcessStatus::Failed
        );
    }

    #[tokio::test]
    async fn an_abandoned_start_never_ends_a_turn_that_launched() {
        let pool = pool().await;
        let with_process_group = insert_running(&pool, Some(4242)).await;
        let with_worker_job = insert_running(&pool, None).await;
        ExecutionWorkerJob::create_pending(&pool, with_worker_job, Uuid::new_v4(), "digest")
            .await
            .unwrap();

        assert!(!fail_abandoned_start(&pool, with_process_group).await);
        assert!(!fail_abandoned_start(&pool, with_worker_job).await);

        assert_eq!(
            status(&pool, with_process_group).await,
            ExecutionProcessStatus::Running
        );
        assert_eq!(
            status(&pool, with_worker_job).await,
            ExecutionProcessStatus::Running
        );
    }

    #[tokio::test]
    async fn stop_recovers_a_worker_launch_dropped_before_dispatch() {
        let pool = pool().await;
        let id = insert_running(&pool, None).await;
        let process = ExecutionProcess::find_by_id(&pool, id)
            .await
            .unwrap()
            .unwrap();
        let (ready, launching) = tokio::sync::oneshot::channel();
        let start = tokio::spawn({
            let pool = pool.clone();
            async move {
                let _guard = ExecutionStartGuard::register(pool, id, Uuid::new_v4());
                assert!(begin_execution_launch(id, ExecutionLaunch::Worker));
                ready.send(()).unwrap();
                std::future::pending::<()>().await;
            }
        });
        launching.await.unwrap();
        assert_eq!(
            resolve_unowned_stop(id, None),
            UnownedStopDecision::StillStarting
        );
        start.abort();
        assert!(start.await.unwrap_err().is_cancelled());

        assert_eq!(
            execution_start_state(id),
            ExecutionStartState::LaunchInterrupted
        );
        assert_eq!(
            resolve_unowned_stop(id, None),
            UnownedStopDecision::Terminalize
        );
        assert!(
            terminalize_unlaunched_stop(&pool, &process, ExecutionProcessStatus::Killed)
                .await
                .unwrap()
        );
        assert!(!EXECUTION_STARTS.contains_key(&id));
        assert!(
            !terminalize_unlaunched_stop(&pool, &process, ExecutionProcessStatus::Failed)
                .await
                .unwrap()
        );
        assert_eq!(status(&pool, id).await, ExecutionProcessStatus::Killed);
        assert!(
            !ExecutionProcess::has_running_coding_agent_for_session(&pool, process.session_id)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn disconnecting_stop_cannot_separate_the_write_from_registry_cleanup() {
        let pool = pool().await;
        let id = insert_running(&pool, None).await;
        let process = ExecutionProcess::find_by_id(&pool, id)
            .await
            .unwrap()
            .unwrap();
        let guard = ExecutionStartGuard::register(pool.clone(), id, process.session_id);
        assert!(begin_execution_launch(id, ExecutionLaunch::Worker));
        drop(guard);

        // Hold the only connection so the write cannot finish until the
        // caller's future has been dropped.
        let connection = pool.acquire().await.unwrap();
        let mut stop = Box::pin(terminalize_unlaunched_stop(
            &pool,
            &process,
            ExecutionProcessStatus::Killed,
        ));
        assert!(futures::poll!(&mut stop).is_pending());
        drop(stop);
        drop(connection);

        assert_eq!(
            wait_for_status(&pool, id, ExecutionProcessStatus::Killed).await,
            ExecutionProcessStatus::Killed
        );
        assert!(!EXECUTION_STARTS.contains_key(&id));
    }

    #[tokio::test]
    async fn interrupted_stop_preserves_late_launch_evidence() {
        let pool = pool().await;
        for worker in [true, false] {
            let id = insert_running(&pool, None).await;
            let process = ExecutionProcess::find_by_id(&pool, id)
                .await
                .unwrap()
                .unwrap();
            let guard = ExecutionStartGuard::register(pool.clone(), id, process.session_id);
            assert!(begin_execution_launch(id, ExecutionLaunch::Worker));
            drop(guard);
            assert_eq!(
                resolve_unowned_stop(id, None),
                UnownedStopDecision::Terminalize
            );
            if worker {
                ExecutionWorkerJob::create_pending(&pool, id, Uuid::new_v4(), "digest")
                    .await
                    .unwrap();
            } else {
                sqlx::query("UPDATE execution_processes SET pgid = 4242 WHERE id = ?")
                    .bind(id)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            assert!(
                !terminalize_unlaunched_stop(&pool, &process, ExecutionProcessStatus::Killed)
                    .await
                    .unwrap()
            );
            assert_eq!(status(&pool, id).await, ExecutionProcessStatus::Running);
            assert_eq!(
                execution_start_state(id),
                ExecutionStartState::LaunchInterrupted
            );
            EXECUTION_STARTS.remove(&id);
        }
    }

    #[tokio::test]
    async fn a_dropped_local_spawn_is_preserved_before_pgid_persistence() {
        let pool = pool().await;
        let id = insert_running(&pool, None).await;

        let guard = ExecutionStartGuard::register(pool.clone(), id, Uuid::new_v4());
        assert!(begin_execution_launch(id, ExecutionLaunch::Local));
        assert_eq!(execution_start_state(id), ExecutionStartState::Launching);
        // A stop that arrives mid-launch must wait, not end the row.
        assert_eq!(
            resolve_unowned_stop(id, None),
            UnownedStopDecision::StillStarting
        );

        // The caller goes away after a process may have started but before
        // its process group id was recorded.
        drop(guard);

        assert_eq!(
            execution_start_state(id),
            ExecutionStartState::LocalLaunchInterrupted
        );
        assert_eq!(
            resolve_unowned_stop(id, None),
            UnownedStopDecision::PreserveForBootRecovery
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(status(&pool, id).await, ExecutionProcessStatus::Running);
        EXECUTION_STARTS.remove(&id);
    }

    #[tokio::test]
    async fn stopping_a_stale_start_revokes_its_right_to_launch() {
        let pool = pool().await;
        let id = insert_running(&pool, None).await;
        let guard = ExecutionStartGuard::register(pool.clone(), id, Uuid::new_v4());

        // Fresh: the stop is refused and the start may still launch.
        assert_eq!(
            resolve_unowned_stop(id, None),
            UnownedStopDecision::StillStarting
        );

        age_past_bound(id);
        assert_eq!(
            resolve_unowned_stop(id, None),
            UnownedStopDecision::Terminalize
        );

        // The hung start resumes and reaches the launch boundary.
        assert!(!begin_execution_launch(id, ExecutionLaunch::Worker));
        assert!(!begin_execution_launch(id, ExecutionLaunch::Local));
        // A repeated stop still terminalises (the first write may have failed).
        assert_eq!(
            resolve_unowned_stop(id, None),
            UnownedStopDecision::Terminalize
        );
        assert_eq!(guard.disarm(), StartOutcome::StoppedBeforeLaunch);
        assert_eq!(execution_start_state(id), ExecutionStartState::NotStarting);
    }

    #[tokio::test]
    async fn a_start_that_reached_launch_cannot_be_revoked_by_a_late_stop() {
        let pool = pool().await;
        let id = insert_running(&pool, None).await;
        let guard = ExecutionStartGuard::register(pool.clone(), id, Uuid::new_v4());
        age_past_bound(id);

        assert!(begin_execution_launch(id, ExecutionLaunch::Worker));
        assert_eq!(
            resolve_unowned_stop(id, None),
            UnownedStopDecision::StillStarting
        );
        assert!(begin_execution_launch(id, ExecutionLaunch::Worker));
        assert_eq!(guard.disarm(), StartOutcome::Returned);
    }

    #[test]
    fn an_execution_without_a_registered_start_may_always_launch() {
        assert!(begin_execution_launch(
            Uuid::new_v4(),
            ExecutionLaunch::Worker
        ));
    }

    #[test]
    fn a_launched_execution_is_preserved_for_boot_recovery() {
        for start in [
            ExecutionStartState::NotStarting,
            ExecutionStartState::Preparing {
                age: Duration::ZERO,
            },
            ExecutionStartState::Preparing {
                age: ABANDONED_START_AFTER * 2,
            },
            ExecutionStartState::Launching,
            ExecutionStartState::LaunchInterrupted,
            ExecutionStartState::LocalLaunchInterrupted,
        ] {
            assert_eq!(
                unowned_stop_decision(Some(4242), start),
                UnownedStopDecision::PreserveForBootRecovery
            );
        }
    }

    #[test]
    fn an_unlaunched_execution_with_no_start_in_flight_is_terminalized() {
        assert_eq!(
            unowned_stop_decision(None, ExecutionStartState::NotStarting),
            UnownedStopDecision::Terminalize
        );
    }

    #[test]
    fn only_an_interrupted_worker_launch_can_be_resolved_from_durable_evidence() {
        assert_eq!(
            unowned_stop_decision(None, ExecutionStartState::LaunchInterrupted),
            UnownedStopDecision::Terminalize
        );
        assert_eq!(
            unowned_stop_decision(None, ExecutionStartState::LocalLaunchInterrupted),
            UnownedStopDecision::PreserveForBootRecovery
        );
        assert_eq!(
            unowned_stop_decision(None, ExecutionStartState::Launching),
            UnownedStopDecision::StillStarting
        );
    }

    #[test]
    fn a_recent_start_is_left_alone_and_a_stale_one_is_terminalized() {
        let just_under = ABANDONED_START_AFTER - Duration::from_millis(1);
        assert_eq!(
            unowned_stop_decision(None, ExecutionStartState::Preparing { age: just_under }),
            UnownedStopDecision::StillStarting
        );
        assert_eq!(
            unowned_stop_decision(
                None,
                ExecutionStartState::Preparing {
                    age: ABANDONED_START_AFTER
                }
            ),
            UnownedStopDecision::Terminalize
        );
    }
}
