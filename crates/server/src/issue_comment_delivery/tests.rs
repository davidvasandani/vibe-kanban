//! Dispatcher tests: real SQLite (sessions, executions, deliveries) and a
//! fake remote/start backend whose `start_follow_up` inserts a real execution
//! row carrying the prompt, so marker evidence behaves as in production.

use std::{
    collections::{HashMap, HashSet},
    sync::Mutex as StdMutex,
};

use api_types::{IssueComment, ListIssueWorkspacesResponse, Workspace as RemoteWorkspace};
use chrono::{Duration as ChronoDuration, Utc};
use db::models::{
    execution_process::{
        CreateExecutionProcess, ExecutionProcess, ExecutionProcessRunReason, ExecutionProcessStatus,
    },
    issue_comment_delivery::{
        IssueCommentDelivery, IssueCommentDeliveryReason, IssueCommentDeliverySource,
        IssueCommentDeliveryState,
    },
    session::{CreateSession, Session},
    workspace::{CreateWorkspace, Workspace},
};
use executors::{
    actions::{
        ExecutorAction, ExecutorActionType, coding_agent_follow_up::CodingAgentFollowUpRequest,
    },
    executors::BaseCodingAgent,
    profile::ExecutorConfig,
};
use futures_util::future::BoxFuture;
use services::services::{
    issue_comment_delivery::extract_markers, remote_client::RemoteClientError,
};
use sqlx::SqlitePool;
use uuid::Uuid;

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartFailure {
    /// Fails before any execution row exists.
    Outright,
    /// The turn starts, but the caller never hears back.
    LostResponse,
    /// An execution row is written, then the launch fails (as when the
    /// executable is missing or the worker is unavailable).
    LaunchFailed,
    /// Handed to a worker whose acceptance never came back.
    WorkerUnconfirmed,
    WorkerRefused,
    /// The turn starts, but neither the response nor its launch evidence has
    /// been recorded yet when the caller gives up.
    LostResponseUnrecorded,
}

#[derive(Default)]
struct FakeState {
    comments: HashMap<Uuid, IssueComment>,
    links: HashMap<Uuid, ListIssueWorkspacesResponse>,
    issue_active: bool,
    issue_error: Option<u16>,
    comment_error: Option<u16>,
    queued: HashSet<Uuid>,
    /// Outcomes of the next starts (default: success).
    start_failures: Vec<StartFailure>,
    /// Prompts of every turn actually started.
    starts: Vec<(Uuid, String)>,
    worker_confirmed: HashSet<Uuid>,
}

struct FakeBackend {
    pool: SqlitePool,
    state: StdMutex<FakeState>,
}

fn http(status: u16) -> RemoteClientError {
    RemoteClientError::Http {
        status,
        body: format!("fake {status}"),
    }
}

impl FakeBackend {
    fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap()
    }
}

impl DeliveryBackend for FakeBackend {
    fn get_comment(
        &self,
        comment_id: Uuid,
    ) -> BoxFuture<'_, Result<IssueComment, RemoteClientError>> {
        Box::pin(async move {
            let state = self.state();
            if let Some(status) = state.comment_error {
                return Err(http(status));
            }
            state
                .comments
                .get(&comment_id)
                .cloned()
                .ok_or_else(|| http(404))
        })
    }

    fn list_comments(
        &self,
        issue_id: Uuid,
    ) -> BoxFuture<'_, Result<Vec<IssueComment>, RemoteClientError>> {
        Box::pin(async move {
            let mut comments: Vec<IssueComment> = self
                .state()
                .comments
                .values()
                .filter(|c| c.issue_id == issue_id)
                .cloned()
                .collect();
            comments.sort_by_key(|c| c.created_at);
            Ok(comments)
        })
    }

    fn create_comment(
        &self,
        request: CreateIssueCommentRequest,
    ) -> BoxFuture<'_, Result<IssueComment, RemoteClientError>> {
        Box::pin(async move {
            let mut state = self.state();
            let id = request.id.unwrap_or_else(Uuid::new_v4);
            if state.comments.contains_key(&id) {
                return Err(http(409));
            }
            let comment = make_comment(id, request.issue_id, &request.message);
            state.comments.insert(id, comment.clone());
            Ok(comment)
        })
    }

    fn issue_workspaces(
        &self,
        issue_id: Uuid,
    ) -> BoxFuture<'_, Result<ListIssueWorkspacesResponse, RemoteClientError>> {
        Box::pin(async move {
            let state = self.state();
            if let Some(status) = state.issue_error {
                return Err(http(status));
            }
            Ok(state
                .links
                .get(&issue_id)
                .cloned()
                .unwrap_or(ListIssueWorkspacesResponse {
                    workspaces: Vec::new(),
                    archived_count: 0,
                }))
        })
    }

    fn workspace_link(
        &self,
        local_workspace_id: Uuid,
    ) -> BoxFuture<'_, Result<Option<RemoteWorkspace>, RemoteClientError>> {
        Box::pin(async move {
            Ok(self
                .state()
                .links
                .values()
                .flat_map(|links| links.workspaces.iter())
                .find(|w| w.local_workspace_id == Some(local_workspace_id))
                .cloned())
        })
    }

    fn issue_info(&self, issue_id: Uuid) -> BoxFuture<'_, Result<IssueInfo, RemoteClientError>> {
        Box::pin(async move {
            let state = self.state();
            if let Some(status) = state.issue_error {
                return Err(http(status));
            }
            Ok(IssueInfo {
                id: issue_id,
                simple_id: "VAS-859".into(),
                title: "Rust AMT MCP".into(),
                project_id: Uuid::nil(),
                active: state.issue_active,
            })
        })
    }

    fn member_names(&self, _project_id: Uuid) -> BoxFuture<'_, HashMap<Uuid, String>> {
        Box::pin(async { HashMap::new() })
    }

    fn has_queued_message(&self, session_id: Uuid) -> bool {
        self.state().queued.contains(&session_id)
    }

    fn worker_start(
        &self,
        job: ExecutionWorkerJob,
        _workspace_id: Uuid,
    ) -> BoxFuture<'_, WorkerStart> {
        Box::pin(async move {
            if self
                .state()
                .worker_confirmed
                .contains(&job.execution_process_id)
            {
                WorkerStart::Confirmed
            } else {
                WorkerStart::Pending
            }
        })
    }

    fn start_follow_up(
        &self,
        session_id: Uuid,
        prompt: String,
    ) -> BoxFuture<'_, Result<Uuid, String>> {
        Box::pin(async move {
            let failure = {
                let mut state = self.state();
                if state.start_failures.is_empty() {
                    None
                } else {
                    Some(state.start_failures.remove(0))
                }
            };
            if failure == Some(StartFailure::Outright) {
                return Err("container unavailable".into());
            }
            let unstarted = matches!(
                failure,
                Some(
                    StartFailure::LaunchFailed
                        | StartFailure::WorkerUnconfirmed
                        | StartFailure::WorkerRefused
                )
            );
            let status = if unstarted {
                ExecutionProcessStatus::Failed
            } else {
                ExecutionProcessStatus::Running
            };
            let id = insert_turn(&self.pool, session_id, &prompt, status, None).await;
            if failure == Some(StartFailure::LaunchFailed) {
                return Err("executable not found".into());
            }
            if matches!(
                failure,
                Some(StartFailure::WorkerUnconfirmed | StartFailure::WorkerRefused)
            ) {
                // No worker_nodes fixture: relax the FK for this one insert.
                sqlx::query("PRAGMA foreign_keys = OFF")
                    .execute(&self.pool)
                    .await
                    .unwrap();
                sqlx::query(
                    "INSERT INTO execution_worker_jobs \
                     (execution_process_id, worker_node_id, worker_job_id, request_digest) \
                     VALUES (?, ?, ?, 'digest')",
                )
                .bind(id)
                .bind(Uuid::new_v4())
                .bind(Uuid::new_v4())
                .execute(&self.pool)
                .await
                .unwrap();
                sqlx::query("PRAGMA foreign_keys = ON")
                    .execute(&self.pool)
                    .await
                    .unwrap();
                if failure == Some(StartFailure::WorkerRefused) {
                    sqlx::query("UPDATE execution_worker_jobs SET dispatch_state = 'failed', coordinator_id = ?, \
                                 recovery_checkpoint = 'refused' WHERE execution_process_id = ?")
                        .bind(Uuid::new_v4()).bind(id).execute(&self.pool).await.unwrap();
                    return Err("worker refused before execution: simulated I/O pressure".into());
                }
                return Err("worker acceptance timed out".into());
            }
            if failure == Some(StartFailure::LostResponseUnrecorded) {
                self.state().starts.push((session_id, prompt));
                return Err("response lost".into());
            }
            // The agent process was spawned: durable launch evidence.
            ExecutionProcess::update_pgid(&self.pool, id, 4242)
                .await
                .unwrap();
            self.state().starts.push((session_id, prompt));
            if failure == Some(StartFailure::LostResponse) {
                return Err("response lost".into());
            }
            Ok(id)
        })
    }
}

fn make_comment(id: Uuid, issue_id: Uuid, message: &str) -> IssueComment {
    let now = Utc::now();
    IssueComment {
        id,
        issue_id,
        author_id: Some(Uuid::new_v4()),
        parent_id: None,
        message: message.to_string(),
        created_at: now,
        updated_at: now,
    }
}

async fn insert_turn(
    pool: &SqlitePool,
    session_id: Uuid,
    prompt: &str,
    status: ExecutionProcessStatus,
    completed_ago: Option<i64>,
) -> Uuid {
    let id = Uuid::new_v4();
    let action = ExecutorAction::new(
        ExecutorActionType::CodingAgentFollowUpRequest(CodingAgentFollowUpRequest {
            prompt: prompt.to_string(),
            session_id: "agent-session".into(),
            reset_to_message_id: None,
            executor_config: ExecutorConfig::new(BaseCodingAgent::ClaudeCode),
            working_dir: None,
        }),
        None,
    );
    ExecutionProcess::create(
        pool,
        &CreateExecutionProcess {
            session_id,
            executor_action: action,
            run_reason: ExecutionProcessRunReason::CodingAgent,
        },
        id,
        &[],
    )
    .await
    .unwrap();
    if status != ExecutionProcessStatus::Running {
        ExecutionProcess::update_completion(pool, id, status, Some(0))
            .await
            .unwrap();
        if let Some(seconds) = completed_ago {
            sqlx::query("UPDATE execution_processes SET completed_at = ? WHERE id = ?")
                .bind(Utc::now() - ChronoDuration::seconds(seconds))
                .bind(id)
                .execute(pool)
                .await
                .unwrap();
        }
    }
    id
}

struct Fixture {
    pool: SqlitePool,
    dispatcher: IssueCommentDispatcher<std::sync::Arc<FakeBackend>>,
    backend: std::sync::Arc<FakeBackend>,
    issue_id: Uuid,
}

impl DeliveryBackend for std::sync::Arc<FakeBackend> {
    fn get_comment(&self, id: Uuid) -> BoxFuture<'_, Result<IssueComment, RemoteClientError>> {
        (**self).get_comment(id)
    }
    fn list_comments(
        &self,
        id: Uuid,
    ) -> BoxFuture<'_, Result<Vec<IssueComment>, RemoteClientError>> {
        (**self).list_comments(id)
    }
    fn create_comment(
        &self,
        request: CreateIssueCommentRequest,
    ) -> BoxFuture<'_, Result<IssueComment, RemoteClientError>> {
        (**self).create_comment(request)
    }
    fn issue_workspaces(
        &self,
        id: Uuid,
    ) -> BoxFuture<'_, Result<ListIssueWorkspacesResponse, RemoteClientError>> {
        (**self).issue_workspaces(id)
    }
    fn workspace_link(
        &self,
        id: Uuid,
    ) -> BoxFuture<'_, Result<Option<RemoteWorkspace>, RemoteClientError>> {
        (**self).workspace_link(id)
    }
    fn issue_info(&self, id: Uuid) -> BoxFuture<'_, Result<IssueInfo, RemoteClientError>> {
        (**self).issue_info(id)
    }
    fn member_names(&self, id: Uuid) -> BoxFuture<'_, HashMap<Uuid, String>> {
        (**self).member_names(id)
    }
    fn has_queued_message(&self, id: Uuid) -> bool {
        (**self).has_queued_message(id)
    }
    fn worker_start(
        &self,
        job: ExecutionWorkerJob,
        workspace_id: Uuid,
    ) -> BoxFuture<'_, WorkerStart> {
        self.as_ref().worker_start(job, workspace_id)
    }

    fn start_follow_up(&self, id: Uuid, prompt: String) -> BoxFuture<'_, Result<Uuid, String>> {
        (**self).start_follow_up(id, prompt)
    }
}

impl Fixture {
    async fn new() -> Self {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let backend = std::sync::Arc::new(FakeBackend {
            pool: pool.clone(),
            state: StdMutex::new(FakeState {
                issue_active: true,
                ..Default::default()
            }),
        });
        Self {
            dispatcher: IssueCommentDispatcher::new(pool.clone(), backend.clone()),
            pool,
            backend,
            issue_id: Uuid::new_v4(),
        }
    }

    /// A local workspace linked to the issue, with one session.
    async fn linked_workspace(&self) -> (Uuid, Uuid) {
        let workspace_id = Uuid::new_v4();
        Workspace::create(
            &self.pool,
            &CreateWorkspace {
                branch: format!("vk/{workspace_id}"),
                name: None,
            },
            workspace_id,
        )
        .await
        .unwrap();
        let session_id = self.add_session(workspace_id).await;
        let mut state = self.backend.state();
        let links = state
            .links
            .entry(self.issue_id)
            .or_insert(ListIssueWorkspacesResponse {
                workspaces: Vec::new(),
                archived_count: 0,
            });
        links.workspaces.push(RemoteWorkspace {
            id: Uuid::new_v4(),
            project_id: Uuid::nil(),
            owner_user_id: Uuid::nil(),
            issue_id: Some(self.issue_id),
            local_workspace_id: Some(workspace_id),
            name: None,
            archived: false,
            files_changed: None,
            lines_added: None,
            lines_removed: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        });
        (workspace_id, session_id)
    }

    async fn add_session(&self, workspace_id: Uuid) -> Uuid {
        let session_id = Uuid::new_v4();
        Session::create(
            &self.pool,
            &CreateSession {
                executor: Some("CLAUDE_CODE".into()),
                name: None,
            },
            session_id,
            workspace_id,
        )
        .await
        .unwrap();
        session_id
    }

    /// The agent asked a question and its turn completed a while ago.
    async fn waiting(&self, session_id: Uuid) -> Uuid {
        insert_turn(
            &self.pool,
            session_id,
            "Implement the AMT MCP",
            ExecutionProcessStatus::Completed,
            Some(600),
        )
        .await
    }

    fn post(&self, message: &str) -> Uuid {
        let id = Uuid::new_v4();
        self.backend
            .state()
            .comments
            .insert(id, make_comment(id, self.issue_id, message));
        id
    }

    async fn reply(&self, comment_id: Uuid, target: Option<Uuid>) -> IssueCommentDelivery {
        self.dispatcher
            .request(RequestIssueCommentDelivery {
                comment_id,
                issue_id: self.issue_id,
                target_session_id: target,
                source: None,
                origin_session_id: None,
                origin_workspace_id: None,
            })
            .await
            .unwrap()
    }

    /// What `finalize_task` does at a turn boundary: record it, then wake
    /// the dispatcher.
    async fn finalize(&self, session_id: Uuid) {
        db::models::session_turn_boundary::SessionTurnBoundary::record(&self.pool, session_id)
            .await
            .unwrap();
        self.dispatcher.on_turn_finalized(session_id).await.unwrap();
    }

    fn starts(&self) -> Vec<(Uuid, String)> {
        self.backend.state().starts.clone()
    }

    async fn complete_running(&self, session_id: Uuid, completed_ago: i64) {
        sqlx::query(
            "UPDATE execution_processes SET status = 'completed', completed_at = ? \
             WHERE session_id = ? AND status = 'running'",
        )
        .bind(Utc::now() - ChronoDuration::seconds(completed_ago))
        .bind(session_id)
        .execute(&self.pool)
        .await
        .unwrap();
    }
}

// AC1/AC2: a waiting agent is resumed once by a single reply.
#[tokio::test]
async fn reply_resumes_the_single_waiting_session_once() {
    let fx = Fixture::new().await;
    let (workspace_id, session_id) = fx.linked_workspace().await;
    fx.waiting(session_id).await;
    let comment = fx.post("Device address is 10.0.0.5");

    let delivery = fx.reply(comment, None).await;
    assert_eq!(delivery.state, IssueCommentDeliveryState::Delivered);
    assert_eq!(delivery.session_id, Some(session_id));
    assert_eq!(delivery.workspace_id, Some(workspace_id));
    assert_eq!(
        delivery.delivered_message.as_deref(),
        Some("Device address is 10.0.0.5")
    );
    let starts = fx.starts();
    assert_eq!(starts.len(), 1);
    assert_eq!(extract_markers(&starts[0].1), vec![comment]);
    assert!(starts[0].1.contains("> Device address is 10.0.0.5"));

    // Duplicate client request: same row, no second turn.
    let again = fx.reply(comment, None).await;
    assert_eq!(again.id, delivery.id);
    assert_eq!(again.execution_process_id, delivery.execution_process_id);
    fx.dispatcher.sweep().await.unwrap();
    assert_eq!(fx.starts().len(), 1);
}

// AC4, ordering 1: the reply arrives while the agent runs, then the turn ends.
#[tokio::test]
async fn running_agent_gets_one_turn_after_its_boundary() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    insert_turn(
        &fx.pool,
        session_id,
        "work",
        ExecutionProcessStatus::Running,
        None,
    )
    .await;
    let first = fx.post("first clarification");
    let second = fx.post("second clarification");

    let a = fx.reply(first, None).await;
    let b = fx.reply(second, None).await;
    for delivery in [&a, &b] {
        assert_eq!(delivery.state, IssueCommentDeliveryState::Pending);
        assert_eq!(
            delivery.reason,
            Some(IssueCommentDeliveryReason::AgentRunning)
        );
    }
    fx.dispatcher.sweep().await.unwrap();
    assert!(
        fx.starts().is_empty(),
        "no competing execution while running"
    );

    fx.complete_running(session_id, 0).await;
    fx.finalize(session_id).await;
    let starts = fx.starts();
    assert_eq!(starts.len(), 1, "both comments ride one turn");
    assert_eq!(extract_markers(&starts[0].1), vec![first, second]);
    let a = IssueCommentDelivery::find_by_id(&fx.pool, a.id)
        .await
        .unwrap()
        .unwrap();
    let b = IssueCommentDelivery::find_by_id(&fx.pool, b.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a.state, IssueCommentDeliveryState::Delivered);
    assert_eq!(a.execution_process_id, b.execution_process_id);
}

// Ordering 2: the turn just completed and no boundary event has been seen
// yet (the exit monitor may still hand off its queued message). The reply
// waits; the boundary event then delivers it.
#[tokio::test]
async fn reply_right_after_completion_waits_for_the_boundary_event() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    insert_turn(
        &fx.pool,
        session_id,
        "work",
        ExecutionProcessStatus::Completed,
        None,
    )
    .await;
    let comment = fx.post("answer");

    let delivery = fx.reply(comment, None).await;
    assert_eq!(delivery.state, IssueCommentDeliveryState::Pending);
    fx.dispatcher.sweep().await.unwrap();
    assert!(fx.starts().is_empty());

    fx.finalize(session_id).await;
    assert_eq!(fx.starts().len(), 1);
}

// Ordering 3: the boundary event was already seen, so a reply that arrives
// just after it is delivered at once.
#[tokio::test]
async fn reply_after_a_seen_boundary_is_delivered_immediately() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    insert_turn(
        &fx.pool,
        session_id,
        "work",
        ExecutionProcessStatus::Completed,
        None,
    )
    .await;
    fx.finalize(session_id).await;

    let delivery = fx.reply(fx.post("answer"), None).await;
    assert_eq!(delivery.state, IssueCommentDeliveryState::Delivered);
    assert_eq!(fx.starts().len(), 1);
}

#[tokio::test]
async fn a_queued_follow_up_goes_first() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    fx.waiting(session_id).await;
    fx.backend.state().queued.insert(session_id);

    let delivery = fx.reply(fx.post("answer"), None).await;
    assert_eq!(delivery.state, IssueCommentDeliveryState::Pending);
    assert_eq!(
        delivery.reason,
        Some(IssueCommentDeliveryReason::QueuedMessage)
    );
    assert!(fx.starts().is_empty());
}

#[tokio::test]
async fn ambiguous_targets_need_an_explicit_choice() {
    let fx = Fixture::new().await;
    let (_, a) = fx.linked_workspace().await;
    let (_, b) = fx.linked_workspace().await;
    fx.waiting(a).await;
    fx.waiting(b).await;
    let comment = fx.post("which one?");

    let targets = fx.dispatcher.agent_targets(fx.issue_id).await.unwrap();
    assert_eq!(targets.candidates.len(), 2);
    assert_eq!(targets.default_session_id, None);

    let delivery = fx.reply(comment, None).await;
    assert_eq!(delivery.state, IssueCommentDeliveryState::NeedsTarget);
    assert_eq!(delivery.reason, Some(IssueCommentDeliveryReason::Ambiguous));
    assert!(fx.starts().is_empty(), "never broadcast");

    let chosen = fx.reply(comment, Some(b)).await;
    assert_eq!(chosen.state, IssueCommentDeliveryState::Delivered);
    assert_eq!(chosen.session_id, Some(b));
    assert_eq!(fx.starts().len(), 1);
    assert_eq!(fx.starts()[0].0, b);
}

#[tokio::test]
async fn no_linked_workspace_is_reported_not_delivered() {
    let fx = Fixture::new().await;
    let delivery = fx.reply(fx.post("hello?"), None).await;
    assert_eq!(delivery.state, IssueCommentDeliveryState::NoTarget);
    assert_eq!(
        delivery.reason,
        Some(IssueCommentDeliveryReason::NoLinkedWorkspace)
    );
}

#[tokio::test]
async fn workspace_on_another_host_is_not_a_target() {
    let fx = Fixture::new().await;
    let (workspace_id, _) = fx.linked_workspace().await;
    Workspace::delete(&fx.pool, workspace_id).await.unwrap();
    let delivery = fx.reply(fx.post("hello?"), None).await;
    assert_eq!(
        delivery.reason,
        Some(IssueCommentDeliveryReason::WorkspaceOtherHost)
    );
}

// AC3: archived workspaces and Done/Cancelled issues never auto-start.
#[tokio::test]
async fn archived_workspace_and_terminal_issue_never_start() {
    let fx = Fixture::new().await;
    let (workspace_id, session_id) = fx.linked_workspace().await;
    fx.waiting(session_id).await;
    Workspace::set_archived(&fx.pool, workspace_id, true)
        .await
        .unwrap();
    let archived = fx.reply(fx.post("note"), Some(session_id)).await;
    assert_eq!(archived.state, IssueCommentDeliveryState::NoTarget);
    assert_eq!(
        archived.reason,
        Some(IssueCommentDeliveryReason::WorkspaceArchived)
    );

    Workspace::set_archived(&fx.pool, workspace_id, false)
        .await
        .unwrap();
    fx.backend.state().issue_active = false;
    let done = fx.reply(fx.post("thanks!"), Some(session_id)).await;
    assert_eq!(done.state, IssueCommentDeliveryState::NoTarget);
    assert_eq!(done.reason, Some(IssueCommentDeliveryReason::IssueTerminal));
    assert!(fx.starts().is_empty());
}

#[tokio::test]
async fn stopped_turn_resumes_only_by_explicit_choice() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    insert_turn(
        &fx.pool,
        session_id,
        "work",
        ExecutionProcessStatus::Killed,
        Some(600),
    )
    .await;
    let comment = fx.post("try again with this");

    let implicit = fx.reply(comment, None).await;
    assert_eq!(implicit.state, IssueCommentDeliveryState::NoTarget);
    assert_eq!(
        implicit.reason,
        Some(IssueCommentDeliveryReason::TurnStopped)
    );
    assert!(fx.starts().is_empty());

    let explicit = fx.reply(comment, Some(session_id)).await;
    assert_eq!(explicit.state, IssueCommentDeliveryState::Delivered);
    assert_eq!(fx.starts().len(), 1);
}

#[tokio::test]
async fn a_turn_that_fails_while_a_reply_waits_is_not_resumed() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    insert_turn(
        &fx.pool,
        session_id,
        "work",
        ExecutionProcessStatus::Running,
        None,
    )
    .await;
    let delivery = fx.reply(fx.post("answer"), None).await;
    assert_eq!(delivery.state, IssueCommentDeliveryState::Pending);

    sqlx::query(
        "UPDATE execution_processes SET status = 'failed', completed_at = ? WHERE session_id = ?",
    )
    .bind(Utc::now())
    .bind(session_id)
    .execute(&fx.pool)
    .await
    .unwrap();
    fx.finalize(session_id).await;
    let stored = IssueCommentDelivery::find_by_id(&fx.pool, delivery.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.state, IssueCommentDeliveryState::NoTarget);
    assert_eq!(stored.reason, Some(IssueCommentDeliveryReason::TurnStopped));
    assert!(fx.starts().is_empty());
}

// Authorization: a user who cannot read the comment creates nothing.
#[tokio::test]
async fn authorization_failure_creates_no_delivery() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    fx.waiting(session_id).await;
    let comment = fx.post("secret");
    fx.backend.state().comment_error = Some(403);

    let error = fx
        .dispatcher
        .request(RequestIssueCommentDelivery {
            comment_id: comment,
            issue_id: fx.issue_id,
            target_session_id: None,
            source: None,
            origin_session_id: None,
            origin_workspace_id: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, DeliveryError::Remote(ref e) if is_status(e, 403)));
    assert!(
        IssueCommentDelivery::find_by_comment_id(&fx.pool, comment)
            .await
            .unwrap()
            .is_none()
    );
    assert!(fx.starts().is_empty());
}

#[tokio::test]
async fn remote_outage_is_a_retryable_failure_not_no_target() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    fx.waiting(session_id).await;
    let comment = fx.post("answer");
    fx.backend.state().issue_error = Some(503);

    let failed = fx.reply(comment, None).await;
    assert_eq!(failed.state, IssueCommentDeliveryState::Failed);
    assert_eq!(
        failed.reason,
        Some(IssueCommentDeliveryReason::RemoteUnavailable)
    );
    assert!(failed.error.as_deref().unwrap().contains("503"));

    fx.backend.state().issue_error = None;
    let retried = fx.reply(comment, None).await;
    assert_eq!(retried.state, IssueCommentDeliveryState::Delivered);
}

// Backend delivery failure: bounded automatic retries, then a visible
// failure; a manual retry starts over.
#[tokio::test]
async fn start_failures_retry_then_fail_visibly() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    fx.waiting(session_id).await;
    fx.backend.state().start_failures = vec![StartFailure::Outright; 3];
    let comment = fx.post("answer");

    let first = fx.reply(comment, None).await;
    assert_eq!(first.state, IssueCommentDeliveryState::Pending);
    assert_eq!(
        first.reason,
        Some(IssueCommentDeliveryReason::RetryScheduled)
    );
    assert!(first.next_attempt_at.is_some());
    assert!(
        first
            .error
            .as_deref()
            .unwrap()
            .contains("container unavailable")
    );

    for _ in 0..2 {
        sqlx::query("UPDATE issue_comment_deliveries SET next_attempt_at = ? WHERE id = ?")
            .bind(Utc::now() - ChronoDuration::seconds(1))
            .bind(first.id)
            .execute(&fx.pool)
            .await
            .unwrap();
        fx.dispatcher.sweep().await.unwrap();
    }
    let failed = IssueCommentDelivery::find_by_id(&fx.pool, first.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(failed.state, IssueCommentDeliveryState::Failed);
    assert_eq!(failed.reason, Some(IssueCommentDeliveryReason::StartFailed));
    assert_eq!(failed.attempt_count, 3);
    assert!(fx.starts().is_empty());

    let manual = fx.reply(comment, None).await;
    assert_eq!(manual.state, IssueCommentDeliveryState::Delivered);
    assert_eq!(fx.starts().len(), 1);
}

// A start whose response was lost is recognised from the marker on retry;
// no second turn is started.
#[tokio::test]
async fn lost_start_response_is_recovered_from_evidence() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    fx.waiting(session_id).await;
    fx.backend.state().start_failures = vec![StartFailure::LostResponseUnrecorded];
    let comment = fx.post("answer");

    let first = fx.reply(comment, None).await;
    assert_eq!(first.state, IssueCommentDeliveryState::Pending);
    assert_eq!(fx.starts().len(), 1);

    // The launch evidence lands later; the started turn finishes; the retry
    // comes due and finds it.
    sqlx::query(
        "UPDATE execution_processes SET pgid = 4242 WHERE session_id = ? AND status = 'running'",
    )
    .bind(session_id)
    .execute(&fx.pool)
    .await
    .unwrap();
    fx.complete_running(session_id, 300).await;
    sqlx::query("UPDATE issue_comment_deliveries SET next_attempt_at = ? WHERE id = ?")
        .bind(Utc::now() - ChronoDuration::seconds(1))
        .bind(first.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    fx.dispatcher.sweep().await.unwrap();

    let stored = IssueCommentDelivery::find_by_id(&fx.pool, first.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.state, IssueCommentDeliveryState::Delivered);
    assert_eq!(fx.starts().len(), 1, "no duplicate execution");
}

// Restart recovery: a row left `dispatching` by a dead process.
#[tokio::test]
async fn restart_recovery_uses_positive_evidence() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    fx.waiting(session_id).await;
    fx.backend.state().queued.insert(session_id);
    let started = fx.post("started before the crash");
    let not_started = fx.post("claimed but never started");
    let crashed = fx.post("execution row written, then the server died");
    let a = fx.reply(started, None).await;
    let b = fx.reply(not_started, None).await;
    let c = fx.reply(crashed, None).await;
    fx.backend.state().queued.clear();
    for row in [&a, &b, &c] {
        assert!(
            IssueCommentDelivery::claim(&fx.pool, row.id, Utc::now())
                .await
                .unwrap()
        );
    }
    // Only the first comment's turn exists.
    let prompt = compose_delivery_prompt(
        "VAS-859",
        &[DeliveredComment {
            comment_id: started,
            author_name: None,
            created_at: Utc::now(),
            message: "started before the crash".into(),
        }],
    );
    let execution = insert_turn(
        &fx.pool,
        session_id,
        &prompt,
        ExecutionProcessStatus::Completed,
        Some(300),
    )
    .await;
    ExecutionProcess::update_pgid(&fx.pool, execution, 4242)
        .await
        .unwrap();
    // The third comment's row exists, but the agent was never launched: the
    // restart marked it interrupted, with no process group or agent session.
    let crashed_prompt = compose_delivery_prompt(
        "VAS-859",
        &[DeliveredComment {
            comment_id: crashed,
            author_name: None,
            created_at: Utc::now(),
            message: "execution row written, then the server died".into(),
        }],
    );
    insert_turn(
        &fx.pool,
        session_id,
        &crashed_prompt,
        ExecutionProcessStatus::Interrupted,
        Some(300),
    )
    .await;
    // The snapshot was recorded before that turn started; the comment was
    // edited afterwards. Recovery keeps what the agent received.
    IssueCommentDelivery::record_snapshot(
        &fx.pool,
        a.id,
        "started before the crash",
        Utc::now(),
        Utc::now(),
    )
    .await
    .unwrap();
    fx.backend
        .state()
        .comments
        .get_mut(&started)
        .unwrap()
        .message = "edited after the crash".into();

    fx.dispatcher.recover().await.unwrap();
    let a = IssueCommentDelivery::find_by_id(&fx.pool, a.id)
        .await
        .unwrap()
        .unwrap();
    let b = IssueCommentDelivery::find_by_id(&fx.pool, b.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a.state, IssueCommentDeliveryState::Delivered);
    assert_eq!(a.execution_process_id, Some(execution));
    assert_eq!(
        a.delivered_message.as_deref(),
        Some("started before the crash")
    );
    assert_eq!(b.state, IssueCommentDeliveryState::Pending);
    let c = IssueCommentDelivery::find_by_id(&fx.pool, c.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        c.state,
        IssueCommentDeliveryState::Pending,
        "no launch evidence"
    );

    fx.dispatcher.sweep().await.unwrap();
    let starts = fx.starts();
    assert_eq!(starts.len(), 1);
    assert_eq!(extract_markers(&starts[0].1), vec![not_started, crashed]);
}

// Edits: a pending delivery sends the latest text; a delivered one is a
// snapshot and is flagged when edited later. Deletion before dispatch cancels.
#[tokio::test]
async fn edits_and_deletions_follow_snapshot_semantics() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    insert_turn(
        &fx.pool,
        session_id,
        "work",
        ExecutionProcessStatus::Running,
        None,
    )
    .await;
    let edited = fx.post("port 16992");
    let deleted = fx.post("ignore this");
    let a = fx.reply(edited, None).await;
    let b = fx.reply(deleted, None).await;

    {
        let mut state = fx.backend.state();
        let comment = state.comments.get_mut(&edited).unwrap();
        comment.message = "port 16993".into();
        comment.updated_at = Utc::now();
        state.comments.remove(&deleted);
    }
    fx.complete_running(session_id, 0).await;
    fx.finalize(session_id).await;

    let starts = fx.starts();
    assert_eq!(starts.len(), 1);
    assert!(starts[0].1.contains("> port 16993"));
    assert!(!starts[0].1.contains("ignore this"));
    let b = IssueCommentDelivery::find_by_id(&fx.pool, b.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b.state, IssueCommentDeliveryState::Cancelled);
    assert_eq!(b.reason, Some(IssueCommentDeliveryReason::CommentDeleted));

    // Edited after delivery: flagged, never replayed.
    {
        let mut state = fx.backend.state();
        let comment = state.comments.get_mut(&edited).unwrap();
        comment.message = "port 443".into();
        comment.updated_at = Utc::now() + ChronoDuration::seconds(1);
    }
    let again = fx.reply(edited, None).await;
    assert_eq!(again.id, a.id);
    assert_eq!(again.delivered_message.as_deref(), Some("port 16993"));
    let listed = fx.dispatcher.issue_comments(fx.issue_id).await.unwrap();
    let entry = listed
        .comments
        .iter()
        .find(|c| c.comment.id == edited)
        .unwrap();
    assert!(entry.edited_after_delivery);
    assert_eq!(fx.starts().len(), 1);
}

#[tokio::test]
async fn agents_cannot_resume_themselves_or_loop_forever() {
    let fx = Fixture::new().await;
    let (workspace_a, session_a) = fx.linked_workspace().await;
    let origin_turn = insert_turn(
        &fx.pool,
        session_a,
        "work",
        ExecutionProcessStatus::Running,
        None,
    )
    .await;

    // An agent's reply on its own issue does not target its own session.
    let own = fx
        .dispatcher
        .create_comment(CreateIssueCommentWithIntent {
            issue_id: fx.issue_id,
            message: "status update".into(),
            intent: IssueCommentIntent::ReplyToAgent,
            parent_id: None,
            target_session_id: None,
            comment_id: None,
            origin_session_id: None,
            origin_workspace_id: Some(workspace_a),
        })
        .await
        .unwrap();
    let own = own.2.unwrap();
    assert_eq!(own.state, IssueCommentDeliveryState::Blocked);
    assert_eq!(own.reason, Some(IssueCommentDeliveryReason::SelfTarget));

    // A chain of agent-started turns is cut at the hop limit.
    let (_, session_b) = fx.linked_workspace().await;
    fx.waiting(session_b).await;
    // The same live origin turn participates in the hop chain.
    sqlx::query(
        "UPDATE issue_comment_deliveries SET execution_process_id = ?, hop_count = 2 WHERE id = ?",
    )
    .bind(origin_turn)
    .bind(own.id)
    .execute(&fx.pool)
    .await
    .unwrap();
    let looped = fx
        .dispatcher
        .create_comment(CreateIssueCommentWithIntent {
            issue_id: fx.issue_id,
            message: "ping".into(),
            intent: IssueCommentIntent::ReplyToAgent,
            parent_id: None,
            target_session_id: Some(session_b),
            comment_id: None,
            origin_session_id: Some(session_a),
            origin_workspace_id: None,
        })
        .await
        .unwrap()
        .2
        .unwrap();
    assert_eq!(looped.state, IssueCommentDeliveryState::Blocked);
    assert_eq!(looped.reason, Some(IssueCommentDeliveryReason::LoopGuard));
    assert!(fx.starts().is_empty());
}

#[tokio::test]
async fn notes_never_deliver_and_create_is_idempotent() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    fx.waiting(session_id).await;
    let comment_id = Uuid::new_v4();
    let note = CreateIssueCommentWithIntent {
        issue_id: fx.issue_id,
        message: "FYI: deployed".into(),
        intent: IssueCommentIntent::Note,
        parent_id: None,
        target_session_id: None,
        comment_id: Some(comment_id),
        origin_session_id: None,
        origin_workspace_id: None,
    };
    let (comment, _, delivery) = fx.dispatcher.create_comment(note.clone()).await.unwrap();
    assert_eq!(comment.id, comment_id);
    assert!(delivery.is_none());
    // A retried create with the same id returns the same comment.
    let (again, _, _) = fx.dispatcher.create_comment(note.clone()).await.unwrap();
    assert_eq!(again.id, comment_id);
    assert_eq!(fx.backend.state().comments.len(), 1);
    // Reusing the id for different text is a conflict, not a silent merge.
    let conflict = fx
        .dispatcher
        .create_comment(CreateIssueCommentWithIntent {
            message: "something else".into(),
            ..note
        })
        .await
        .unwrap_err();
    assert!(matches!(conflict, DeliveryError::Conflict(_)));
    assert!(fx.starts().is_empty());
    assert!(
        IssueCommentDelivery::find_by_comment_id(&fx.pool, comment_id)
            .await
            .unwrap()
            .is_none()
    );
    // MCP replies are attributed to the MCP source.
    let reply = fx
        .dispatcher
        .create_comment(CreateIssueCommentWithIntent {
            issue_id: fx.issue_id,
            message: "address 10.0.0.5".into(),
            intent: IssueCommentIntent::ReplyToAgent,
            parent_id: None,
            target_session_id: None,
            comment_id: None,
            origin_session_id: None,
            origin_workspace_id: None,
        })
        .await
        .unwrap()
        .2
        .unwrap();
    assert_eq!(reply.source, IssueCommentDeliverySource::Mcp);
    assert_eq!(reply.state, IssueCommentDeliveryState::Delivered);
}

#[tokio::test]
async fn workspace_conversation_lists_linked_comments_with_deliveries() {
    let fx = Fixture::new().await;
    let (workspace_id, session_id) = fx.linked_workspace().await;
    fx.waiting(session_id).await;
    let note = fx.post("just a note");
    let reply = fx.post("the answer");
    fx.reply(reply, None).await;

    let listed = fx
        .dispatcher
        .workspace_issue_comments(workspace_id)
        .await
        .unwrap();
    let issue = listed.issue.unwrap();
    assert_eq!(
        issue.issue_url,
        format!("/projects/{}/issues/{}", Uuid::nil(), fx.issue_id)
    );
    let by_id: HashMap<Uuid, &IssueCommentWithDelivery> =
        listed.comments.iter().map(|c| (c.comment.id, c)).collect();
    assert!(by_id[&note].delivery.is_none());
    assert_eq!(
        by_id[&reply].delivery.as_ref().unwrap().state,
        IssueCommentDeliveryState::Delivered
    );

    // A deleted, delivered comment stays discoverable.
    fx.backend.state().comments.remove(&reply);
    let listed = fx
        .dispatcher
        .workspace_issue_comments(workspace_id)
        .await
        .unwrap();
    assert_eq!(listed.deleted_deliveries.len(), 1);

    let unlinked = fx
        .dispatcher
        .workspace_issue_comments(Uuid::new_v4())
        .await
        .unwrap();
    assert!(unlinked.issue.is_none());
}

// A launch that wrote its execution row and then failed is not delivery:
// once fixed, an explicit retry starts a real turn instead of trusting the
// failed row's marker.
#[tokio::test]
async fn a_failed_launch_is_not_evidence_of_delivery() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    fx.waiting(session_id).await;
    fx.backend.state().start_failures = vec![StartFailure::LaunchFailed; 3];
    let comment = fx.post("answer");

    let first = fx.reply(comment, None).await;
    assert_eq!(first.state, IssueCommentDeliveryState::Pending);
    for _ in 0..2 {
        sqlx::query("UPDATE issue_comment_deliveries SET next_attempt_at = ? WHERE id = ?")
            .bind(Utc::now() - ChronoDuration::seconds(1))
            .bind(first.id)
            .execute(&fx.pool)
            .await
            .unwrap();
        // The failed launch rows are the latest turns; let them age past
        // the unconfirmed-boundary window.
        sqlx::query(
            "UPDATE execution_processes SET completed_at = ? WHERE session_id = ? AND status = 'failed'",
        )
        .bind(Utc::now() - ChronoDuration::seconds(600))
        .bind(session_id)
        .execute(&fx.pool)
        .await
        .unwrap();
        fx.dispatcher.sweep().await.unwrap();
    }
    let failed = IssueCommentDelivery::find_by_id(&fx.pool, first.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(failed.state, IssueCommentDeliveryState::Failed);
    assert!(fx.starts().is_empty());

    // The latest turn is now a failed launch, so only an explicit choice
    // may resume; it must start a real turn.
    let retried = fx.reply(comment, Some(session_id)).await;
    assert_eq!(retried.state, IssueCommentDeliveryState::Delivered);
    assert_eq!(fx.starts().len(), 1);
    assert_ne!(retried.execution_process_id, None);
}

// The target is re-checked at dispatch: a workspace unlinked (or archived on
// the issue server) while the reply waited is not resumed.
#[tokio::test]
async fn a_reply_waiting_for_an_unlinked_workspace_is_not_delivered() {
    let fx = Fixture::new().await;
    let (workspace_id, session_id) = fx.linked_workspace().await;
    insert_turn(
        &fx.pool,
        session_id,
        "work",
        ExecutionProcessStatus::Running,
        None,
    )
    .await;
    let unlinked = fx.reply(fx.post("answer"), None).await;
    assert_eq!(unlinked.state, IssueCommentDeliveryState::Pending);

    fx.backend
        .state()
        .links
        .get_mut(&fx.issue_id)
        .unwrap()
        .workspaces
        .clear();
    fx.complete_running(session_id, 0).await;
    fx.finalize(session_id).await;
    let stored = IssueCommentDelivery::find_by_id(&fx.pool, unlinked.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.state, IssueCommentDeliveryState::NoTarget);
    assert_eq!(
        stored.reason,
        Some(IssueCommentDeliveryReason::TargetNotLinked)
    );
    assert!(fx.starts().is_empty());
    let _ = workspace_id;
}

// A boundary event confirms only the turn it was seen for: a newer turn that
// just ended (its own handoff possibly still in flight) is not confirmed.
#[tokio::test]
async fn a_boundary_for_an_older_turn_does_not_confirm_a_newer_one() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    fx.waiting(session_id).await;
    fx.finalize(session_id).await;
    insert_turn(
        &fx.pool,
        session_id,
        "next",
        ExecutionProcessStatus::Completed,
        None,
    )
    .await;

    let delivery = fx.reply(fx.post("answer"), None).await;
    assert_eq!(delivery.state, IssueCommentDeliveryState::Pending);
    assert!(fx.starts().is_empty());

    fx.finalize(session_id).await;
    assert_eq!(fx.starts().len(), 1);
}

// A worker that may have started the turn without confirming it: never
// reported as delivered and never resent automatically (it could run twice);
// an explicit session choice is consent to send it again.
#[tokio::test]
async fn an_unconfirmed_worker_launch_is_not_resent_automatically() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    fx.waiting(session_id).await;
    fx.backend.state().start_failures = vec![StartFailure::WorkerUnconfirmed; 2];
    let comment = fx.post("answer");

    // Classified at once: no automatic retry is even scheduled.
    let first = fx.reply(comment, None).await;
    assert_eq!(first.state, IssueCommentDeliveryState::Failed);
    assert_eq!(
        first.reason,
        Some(IssueCommentDeliveryReason::LaunchUncertain)
    );
    fx.dispatcher.sweep().await.unwrap();
    assert!(fx.starts().is_empty());

    // A plain retry still sends nothing: the session's latest turn is the
    // failed attempt, so only an explicit choice may continue it.
    let plain = fx.reply(comment, None).await;
    assert_ne!(plain.state, IssueCommentDeliveryState::Delivered);
    assert!(fx.starts().is_empty());
    // Explicit consent covers the known uncertain attempt only: if the
    // resend is uncertain too, it stops again instead of retrying.
    let resent = fx.reply(comment, Some(session_id)).await;
    assert_eq!(resent.state, IssueCommentDeliveryState::Failed);
    assert_eq!(
        resent.reason,
        Some(IssueCommentDeliveryReason::LaunchUncertain)
    );
    sqlx::query("UPDATE issue_comment_deliveries SET next_attempt_at = NULL")
        .execute(&fx.pool)
        .await
        .unwrap();
    fx.dispatcher.sweep().await.unwrap();
    assert!(fx.starts().is_empty());

    let chosen = fx.reply(comment, Some(session_id)).await;
    assert_eq!(chosen.state, IssueCommentDeliveryState::Delivered);
    assert_eq!(fx.starts().len(), 1);
}

// A start whose error response hides a real launch is delivered, not retried.
#[tokio::test]
async fn an_error_after_a_real_launch_is_recorded_as_delivered() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    fx.waiting(session_id).await;
    fx.backend.state().start_failures = vec![StartFailure::LostResponse];
    let delivery = fx.reply(fx.post("answer"), None).await;
    assert_eq!(delivery.state, IssueCommentDeliveryState::Delivered);
    assert!(delivery.execution_process_id.is_some());
    assert_eq!(fx.starts().len(), 1);
}

// Startup orphan cleanup marks interrupted turns without `finalize_task`;
// once startup has decided not to resume them they are boundaries.
#[tokio::test]
async fn turns_interrupted_by_a_restart_become_boundaries_after_startup() {
    let fx = Fixture::new().await;
    let (_, session_id) = fx.linked_workspace().await;
    insert_turn(
        &fx.pool,
        session_id,
        "work",
        ExecutionProcessStatus::Interrupted,
        None,
    )
    .await;
    let delivery = fx
        .reply(fx.post("continue with this"), Some(session_id))
        .await;
    assert_eq!(delivery.state, IssueCommentDeliveryState::Pending);
    fx.dispatcher.sweep().await.unwrap();
    assert!(fx.starts().is_empty());

    fx.dispatcher.mark_startup_reconciled();
    fx.dispatcher.sweep().await.unwrap();
    assert_eq!(fx.starts().len(), 1);
}

#[tokio::test]
async fn subtask_result_targets_origin_and_is_idempotent_after_restart() {
    let f = Fixture::new().await;
    let (workspace, parent) = f.linked_workspace().await;
    let other = f.add_session(workspace).await;
    f.waiting(parent).await;
    f.waiting(other).await;
    let id = Uuid::new_v4();
    let result = f
        .dispatcher
        .subtask_result(
            f.issue_id,
            parent,
            id,
            "Child turn completed; inspect result".into(),
            1,
        )
        .await
        .unwrap();
    assert_eq!(result.state, IssueCommentDeliveryState::Delivered);
    assert_eq!(result.session_id, Some(parent));
    assert!(!result.allow_stopped_target);
    let restarted = IssueCommentDispatcher::new(f.pool.clone(), f.backend.clone());
    restarted.recover().await.unwrap();
    restarted
        .subtask_result(
            f.issue_id,
            parent,
            id,
            "Child turn completed; inspect result".into(),
            1,
        )
        .await
        .unwrap();
    assert_eq!(f.backend.state().starts.len(), 1);
    assert_eq!(f.backend.state().starts[0].0, parent);
}

#[tokio::test]
async fn subtask_result_never_revives_a_stopped_parent_even_with_exact_target() {
    for status in [
        ExecutionProcessStatus::Killed,
        ExecutionProcessStatus::Failed,
        ExecutionProcessStatus::Interrupted,
        ExecutionProcessStatus::Indeterminate,
    ] {
        let f = Fixture::new().await;
        let (_, parent) = f.linked_workspace().await;
        insert_turn(&f.pool, parent, "Stopped parent", status, Some(600)).await;
        let id = Uuid::new_v4();
        let result = f
            .dispatcher
            .subtask_result(f.issue_id, parent, id, "Child failed".into(), 1)
            .await
            .unwrap();
        assert_eq!(result.state, IssueCommentDeliveryState::NoTarget);
        assert_eq!(result.reason, Some(IssueCommentDeliveryReason::TurnStopped));
        f.dispatcher
            .subtask_result(f.issue_id, parent, id, "Child failed".into(), 1)
            .await
            .unwrap();
        assert!(f.backend.state().starts.is_empty());
    }
}

#[tokio::test]
async fn subtask_result_waits_for_running_parent_and_respects_later_stop() {
    let f = Fixture::new().await;
    let (_, parent) = f.linked_workspace().await;
    let turn = insert_turn(
        &f.pool,
        parent,
        "Working",
        ExecutionProcessStatus::Running,
        None,
    )
    .await;
    let result = f
        .dispatcher
        .subtask_result(f.issue_id, parent, Uuid::new_v4(), "Child result".into(), 1)
        .await
        .unwrap();
    assert_eq!(result.state, IssueCommentDeliveryState::Pending);
    assert!(f.backend.state().starts.is_empty());
    ExecutionProcess::update_completion(&f.pool, turn, ExecutionProcessStatus::Killed, Some(1))
        .await
        .unwrap();
    f.finalize(parent).await;
    let saved = IssueCommentDelivery::find_by_id(&f.pool, result.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.reason, Some(IssueCommentDeliveryReason::TurnStopped));
    assert!(f.backend.state().starts.is_empty());
}

#[tokio::test]
async fn subtask_results_coalesce_at_the_parent_boundary() {
    let f = Fixture::new().await;
    let (_, parent) = f.linked_workspace().await;
    let turn = insert_turn(
        &f.pool,
        parent,
        "Working",
        ExecutionProcessStatus::Running,
        None,
    )
    .await;
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    for (id, result) in [(first, "First child"), (second, "Second child")] {
        let saved = f
            .dispatcher
            .subtask_result(f.issue_id, parent, id, result.into(), 1)
            .await
            .unwrap();
        assert_eq!(saved.state, IssueCommentDeliveryState::Pending);
    }
    assert!(f.backend.state().starts.is_empty());
    ExecutionProcess::update_completion(&f.pool, turn, ExecutionProcessStatus::Completed, Some(0))
        .await
        .unwrap();
    f.finalize(parent).await;
    assert_eq!(f.backend.state().starts.len(), 1);
    let prompt = f.backend.state().starts[0].1.clone();
    assert!(prompt.contains("First child") && prompt.contains("Second child"));
    f.dispatcher
        .subtask_result(f.issue_id, parent, first, "First child".into(), 1)
        .await
        .unwrap();
    assert_eq!(f.backend.state().starts.len(), 1);
}

#[tokio::test]
async fn subtask_results_do_not_resume_archived_or_terminal_parents() {
    for archived in [true, false] {
        let f = Fixture::new().await;
        let (workspace, parent) = f.linked_workspace().await;
        f.waiting(parent).await;
        if archived {
            sqlx::query("UPDATE workspaces SET archived = 1 WHERE id = ?")
                .bind(workspace)
                .execute(&f.pool)
                .await
                .unwrap();
        } else {
            f.backend.state().issue_active = false;
        }
        let saved = f
            .dispatcher
            .subtask_result(f.issue_id, parent, Uuid::new_v4(), "Child result".into(), 1)
            .await
            .unwrap();
        assert_eq!(saved.state, IssueCommentDeliveryState::NoTarget);
        assert!(f.backend.state().starts.is_empty());
    }
}

#[tokio::test]
async fn subtask_continuations_preserve_and_bound_ancestry() {
    let f = Fixture::new().await;
    let (_, parent) = f.linked_workspace().await;
    f.waiting(parent).await;
    assert_eq!(f.dispatcher.next_subtask_hop(parent).await.unwrap(), 1);
    let first = f
        .dispatcher
        .subtask_result(
            f.issue_id,
            parent,
            Uuid::new_v4(),
            "First generation".into(),
            1,
        )
        .await
        .unwrap();
    assert_eq!(f.dispatcher.next_subtask_hop(parent).await.unwrap(), 2);
    ExecutionProcess::update_completion(
        &f.pool,
        first.execution_process_id.unwrap(),
        ExecutionProcessStatus::Completed,
        Some(0),
    )
    .await
    .unwrap();
    f.finalize(parent).await;
    let second = f
        .dispatcher
        .subtask_result(
            f.issue_id,
            parent,
            Uuid::new_v4(),
            "Second generation".into(),
            2,
        )
        .await
        .unwrap();
    assert_eq!(second.state, IssueCommentDeliveryState::Delivered);
    assert_eq!(second.hop_count, 2);
    assert!(f.dispatcher.next_subtask_hop(parent).await.is_err());
    let over = f
        .dispatcher
        .subtask_result(
            f.issue_id,
            parent,
            Uuid::new_v4(),
            "Invalid generation".into(),
            3,
        )
        .await
        .unwrap();
    assert_eq!(over.state, IssueCommentDeliveryState::Blocked);
    assert_eq!(f.backend.state().starts.len(), 2);
}

async fn wakeup(
    f: &Fixture,
    workspace_id: Uuid,
    session_id: Uuid,
    at: DateTime<Utc>,
) -> db::models::wakeup::Wakeup {
    let row = db::models::wakeup::Wakeup {
        id: Uuid::new_v4(),
        workspace_id,
        session_id,
        fire_at: at,
        prompt: "Recheck service hours, then continue approved work".into(),
        poller_id: None,
        receipt_path: None,
        trigger_context: None,
        created_at: Utc::now(),
        capacity_retry_of: None,
        capacity_attempt: None,
    };
    assert!(row.insert(&f.pool).await.unwrap());
    row
}

#[tokio::test]
async fn wakeup_fires_once_without_remote_service() {
    let f = Fixture::new().await;
    let (workspace, session) = f.linked_workspace().await;
    f.waiting(session).await;
    f.backend.state().issue_error = Some(503);
    f.backend.state().comment_error = Some(503);
    // Both completion sources remain pending while scheduling revives the
    // workspace; the local timer must not depend on reopening the Done issue.
    for (key, rule) in [("merge", "pr_merged"), ("done", "issue_done")] {
        Workspace::record_archive_intent(&f.pool, workspace, key, rule, Utc::now())
            .await
            .unwrap();
    }
    assert!(
        Workspace::try_archive_automatically(&f.pool, workspace)
            .await
            .unwrap()
    );
    let row = wakeup(
        &f,
        workspace,
        session,
        Utc::now() - ChronoDuration::seconds(1),
    )
    .await;
    assert!(
        !Workspace::try_archive_automatically(&f.pool, workspace)
            .await
            .unwrap()
    );
    f.dispatcher.sweep().await.unwrap();
    f.dispatcher.sweep().await.unwrap();
    assert!(
        !Workspace::try_archive_automatically(&f.pool, workspace)
            .await
            .unwrap()
    );
    let state = f.backend.state();
    assert_eq!(state.starts.len(), 1);
    assert_eq!(state.starts[0].0, session);
    assert!(state.starts[0].1.contains(&row.prompt));
    assert!(state.starts[0].1.contains("no command ran"));
}

#[tokio::test]
async fn wakeup_cancel_and_claim_are_mutually_exclusive() {
    let f = Fixture::new().await;
    let (workspace, session) = f.linked_workspace().await;
    f.waiting(session).await;
    let row = wakeup(&f, workspace, session, Utc::now()).await;
    assert!(
        db::models::wakeup::Wakeup::cancel(&f.pool, row.id, "operator cancelled")
            .await
            .unwrap()
    );
    f.dispatcher.sweep().await.unwrap();
    assert!(f.backend.state().starts.is_empty());
    assert!(
        !IssueCommentDelivery::claim(&f.pool, row.id, Utc::now())
            .await
            .unwrap()
    );
    let second = wakeup(&f, workspace, session, Utc::now()).await;
    assert!(
        IssueCommentDelivery::claim(&f.pool, second.id, Utc::now())
            .await
            .unwrap()
    );
    assert!(
        !db::models::wakeup::Wakeup::cancel(&f.pool, second.id, "too late")
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn wakeup_survives_dispatcher_restart_and_reports_lateness() {
    let f = Fixture::new().await;
    let (workspace, session) = f.linked_workspace().await;
    f.waiting(session).await;
    let row = wakeup(
        &f,
        workspace,
        session,
        Utc::now() + ChronoDuration::hours(1),
    )
    .await;
    f.dispatcher.sweep().await.unwrap();
    assert!(f.backend.state().starts.is_empty());
    let overdue = Utc::now() - ChronoDuration::minutes(12);
    sqlx::query("UPDATE wakeups SET fire_at = ? WHERE id = ?")
        .bind(overdue)
        .bind(row.id)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE issue_comment_deliveries SET next_attempt_at = ? WHERE id = ?")
        .bind(overdue)
        .bind(row.id)
        .execute(&f.pool)
        .await
        .unwrap();
    let restarted = IssueCommentDispatcher::new(f.pool.clone(), f.backend.clone());
    restarted.recover().await.unwrap();
    restarted.sweep().await.unwrap();
    assert_eq!(f.backend.state().starts.len(), 1);
    assert!(
        f.backend.state().starts[0]
            .1
            .contains("fired late by 12 min")
    );
}

#[tokio::test]
async fn wakeup_waits_for_turn_boundary_and_preserves_operator_queue() {
    let f = Fixture::new().await;
    let (workspace, session) = f.linked_workspace().await;
    insert_turn(
        &f.pool,
        session,
        "busy",
        ExecutionProcessStatus::Running,
        None,
    )
    .await;
    wakeup(&f, workspace, session, Utc::now()).await;
    f.dispatcher.sweep().await.unwrap();
    assert!(f.backend.state().starts.is_empty());
    f.complete_running(session, 0).await;
    f.backend.state().queued.insert(session);
    f.finalize(session).await;
    assert!(f.backend.state().starts.is_empty());
    assert!(f.backend.state().queued.contains(&session));
    f.backend.state().queued.remove(&session);
    f.dispatcher.sweep().await.unwrap();
    assert_eq!(f.backend.state().starts.len(), 1);
}

#[tokio::test]
async fn wakeup_deleted_or_archived_target_records_cancellation() {
    for target in ["workspace", "session", "archive"] {
        let f = Fixture::new().await;
        let (workspace, session) = f.linked_workspace().await;
        f.waiting(session).await;
        let row = wakeup(&f, workspace, session, Utc::now() + ChronoDuration::days(1)).await;
        match target {
            "workspace" => {
                sqlx::query("DELETE FROM workspaces WHERE id = ?")
                    .bind(workspace)
                    .execute(&f.pool)
                    .await
                    .unwrap();
            }
            "session" => {
                sqlx::query("DELETE FROM sessions WHERE id = ?")
                    .bind(session)
                    .execute(&f.pool)
                    .await
                    .unwrap();
            }
            _ => {
                sqlx::query("UPDATE workspaces SET archived = 1 WHERE id = ?")
                    .bind(workspace)
                    .execute(&f.pool)
                    .await
                    .unwrap();
            }
        }
        f.dispatcher.sweep().await.unwrap();
        let delivery = IssueCommentDelivery::find_by_id(&f.pool, row.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivery.state, IssueCommentDeliveryState::Cancelled);
        assert!(delivery.error.is_some());
        assert!(f.backend.state().starts.is_empty());
    }
}

#[tokio::test]
async fn wakeup_completion_receipt_survives_restart() {
    let f = Fixture::new().await;
    let (workspace, session) = f.linked_workspace().await;
    f.waiting(session).await;
    let row = wakeup(&f, workspace, session, Utc::now() + ChronoDuration::days(7)).await;
    let dir = tempfile::tempdir().unwrap();
    let receipt = dir.path().join("receipt");
    sqlx::query("UPDATE wakeups SET receipt_path = ? WHERE id = ?")
        .bind(receipt.to_string_lossy().as_ref())
        .bind(row.id)
        .execute(&f.pool)
        .await
        .unwrap();
    f.dispatcher.sweep().await.unwrap();
    assert!(f.backend.state().starts.is_empty());
    std::fs::write(&receipt, format!("completed_at={}\nstop_command exited 0; last tick exit code: 7\nLast stdout/stderr: ready", Utc::now().to_rfc3339())).unwrap();
    let restarted = IssueCommentDispatcher::new(f.pool.clone(), f.backend.clone());
    restarted.sweep().await.unwrap();
    assert_eq!(f.backend.state().starts.len(), 1);
    assert!(
        f.backend.state().starts[0]
            .1
            .contains("last tick exit code: 7")
    );
}

#[tokio::test]
async fn wakeup_limits_cannot_be_reset_by_cancelling() {
    let f = Fixture::new().await;
    let (workspace, session) = f.linked_workspace().await;
    let mut rows = Vec::new();
    for _ in 0..8 {
        rows.push(wakeup(&f, workspace, session, Utc::now()).await);
    }
    let mut extra = rows[0].clone();
    extra.id = Uuid::new_v4();
    assert!(!extra.insert(&f.pool).await.unwrap());
    for row in rows {
        db::models::wakeup::Wakeup::cancel(&f.pool, row.id, "cancel")
            .await
            .unwrap();
    }
    for _ in 8..32 {
        let row = wakeup(&f, workspace, session, Utc::now()).await;
        db::models::wakeup::Wakeup::cancel(&f.pool, row.id, "cancel")
            .await
            .unwrap();
    }
    assert!(!extra.insert(&f.pool).await.unwrap());
}

#[tokio::test]
async fn wakeup_finished_poller_waits_for_receipt_or_deadline() {
    for has_receipt in [true, false] {
        let f = Fixture::new().await;
        let (workspace, session) = f.linked_workspace().await;
        let finished = f.waiting(session).await;
        let row = wakeup(&f, workspace, session, Utc::now() + ChronoDuration::days(7)).await;
        let dir = tempfile::tempdir().unwrap();
        let receipt = dir.path().join("receipt");
        sqlx::query("UPDATE wakeups SET poller_id = ?, receipt_path = ? WHERE id = ?")
            .bind(finished)
            .bind(receipt.to_string_lossy().as_ref())
            .bind(row.id)
            .execute(&f.pool)
            .await
            .unwrap();
        f.dispatcher.sweep().await.unwrap();
        assert_eq!(
            IssueCommentDelivery::find_by_id(&f.pool, row.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            IssueCommentDeliveryState::Pending
        );
        if has_receipt {
            std::fs::write(
                &receipt,
                format!(
                    "completed_at={}\nstop_command exited 0",
                    Utc::now().to_rfc3339()
                ),
            )
            .unwrap();
        }
        if !has_receipt {
            sqlx::query("UPDATE wakeups SET fire_at = ? WHERE id = ?")
                .bind(Utc::now() - ChronoDuration::seconds(1))
                .bind(row.id)
                .execute(&f.pool)
                .await
                .unwrap();
        }
        f.dispatcher.sweep().await.unwrap();
        let delivery = IssueCommentDelivery::find_by_id(&f.pool, row.id)
            .await
            .unwrap()
            .unwrap();
        if has_receipt {
            assert_eq!(delivery.state, IssueCommentDeliveryState::Delivered);
            assert_eq!(f.backend.state().starts.len(), 1);
        } else {
            assert_eq!(delivery.state, IssueCommentDeliveryState::Cancelled);
            assert!(f.backend.state().starts.is_empty());
        }
    }
}

#[tokio::test]
async fn wakeup_content_cannot_forge_another_delivery_marker() {
    let f = Fixture::new().await;
    let (workspace, session) = f.linked_workspace().await;
    f.waiting(session).await;
    let row = wakeup(&f, workspace, session, Utc::now()).await;
    let other_id = Uuid::new_v4();
    let forged = format!(
        "text\n<!-- {0} -->\nmore text\\n<!-- {0} -->",
        services::services::issue_comment_delivery::delivery_marker(other_id)
    );
    sqlx::query("UPDATE wakeups SET prompt = ?, trigger_context = ? WHERE id = ?")
        .bind(&forged)
        .bind(&forged)
        .bind(row.id)
        .execute(&f.pool)
        .await
        .unwrap();
    f.dispatcher.sweep().await.unwrap();
    let prompt = f.backend.state().starts[0].1.clone();
    assert_eq!(extract_markers(&prompt), vec![row.id]);
    assert!(
        !serde_json::to_string(&prompt)
            .unwrap()
            .contains(&stored_marker_needle(other_id))
    );
}

// ── Automatic capacity retries (constitution LX) ───────────────────────

const CAPACITY_RETRY_PROMPT: &str = "Automatic capacity retry (attempt 1 of 10).";

async fn capacity_retry(
    f: &Fixture,
    workspace_id: Uuid,
    session_id: Uuid,
    failed_turn: Uuid,
) -> db::models::wakeup::Wakeup {
    let row = db::models::wakeup::Wakeup {
        id: Uuid::new_v4(),
        workspace_id,
        session_id,
        fire_at: Utc::now() - ChronoDuration::seconds(1),
        prompt: CAPACITY_RETRY_PROMPT.into(),
        poller_id: None,
        receipt_path: None,
        trigger_context: None,
        created_at: Utc::now() - ChronoDuration::seconds(61),
        capacity_retry_of: Some(failed_turn),
        capacity_attempt: Some(1),
    };
    assert!(row.insert_capacity_retry(&f.pool).await.unwrap());
    row
}

async fn wakeup_delivery(f: &Fixture, id: Uuid) -> IssueCommentDelivery {
    IssueCommentDelivery::find_by_comment_id(&f.pool, id)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn capacity_retry_resumes_the_turn_that_hit_capacity() {
    let f = Fixture::new().await;
    let (workspace, session) = f.linked_workspace().await;
    // Codex records the errored turn as completed.
    let failed = f.waiting(session).await;
    let row = capacity_retry(&f, workspace, session, failed).await;

    f.dispatcher.sweep().await.unwrap();
    f.dispatcher.sweep().await.unwrap();

    let starts = f.starts();
    assert_eq!(starts.len(), 1, "delivered exactly once");
    assert_eq!(starts[0].0, session);
    assert!(starts[0].1.contains(CAPACITY_RETRY_PROMPT));
    // System-authored: not framed as an agent's stored wake-up prompt.
    assert!(!starts[0].1.contains("agent-authored"));
    let delivery = wakeup_delivery(&f, row.id).await;
    assert_eq!(delivery.state, IssueCommentDeliveryState::Delivered);
    // The chain is followed through the execution the retry started.
    assert_eq!(
        db::models::wakeup::Wakeup::capacity_attempt_for_execution(
            &f.pool,
            delivery.execution_process_id.unwrap()
        )
        .await
        .unwrap(),
        Some(1)
    );
}

#[tokio::test]
async fn capacity_retry_resumes_a_failed_turn_but_an_agent_wakeup_does_not() {
    let f = Fixture::new().await;
    let (workspace, session) = f.linked_workspace().await;
    let failed = insert_turn(
        &f.pool,
        session,
        "work",
        ExecutionProcessStatus::Failed,
        Some(600),
    )
    .await;
    // An ordinary wake-up never revives a failed turn.
    let agent = wakeup(
        &f,
        workspace,
        session,
        Utc::now() - ChronoDuration::seconds(1),
    )
    .await;
    f.dispatcher.sweep().await.unwrap();
    assert!(f.starts().is_empty());
    assert_eq!(
        wakeup_delivery(&f, agent.id).await.reason,
        Some(IssueCommentDeliveryReason::TurnStopped)
    );

    // The capacity retry may: the failed turn is the one it retries.
    let row = capacity_retry(&f, workspace, session, failed).await;
    f.dispatcher.sweep().await.unwrap();
    assert_eq!(f.starts().len(), 1);
    assert_eq!(
        wakeup_delivery(&f, row.id).await.state,
        IssueCommentDeliveryState::Delivered
    );
}

#[tokio::test]
async fn capacity_retry_yields_to_a_newer_turn() {
    for newer_status in [
        ExecutionProcessStatus::Completed,
        ExecutionProcessStatus::Killed,
        ExecutionProcessStatus::Running,
    ] {
        let f = Fixture::new().await;
        let (workspace, session) = f.linked_workspace().await;
        let failed = f.waiting(session).await;
        let row = capacity_retry(&f, workspace, session, failed).await;
        // The user (or another delivery) continued the session.
        insert_turn(&f.pool, session, "continue", newer_status, Some(300)).await;

        f.dispatcher.sweep().await.unwrap();
        f.dispatcher.on_turn_finalized(session).await.unwrap();

        assert!(f.starts().is_empty(), "no second continue turn");
        let delivery = wakeup_delivery(&f, row.id).await;
        assert_eq!(delivery.state, IssueCommentDeliveryState::Cancelled);
        assert_eq!(
            delivery.error.as_deref(),
            Some(crate::wakeups::CAPACITY_RETRY_SUPERSEDED)
        );
    }
}

#[tokio::test]
async fn capacity_retry_supersession_is_checked_at_claim_time() {
    // Without the sweep's reconcile: the dispatcher itself must refuse.
    let f = Fixture::new().await;
    let (workspace, session) = f.linked_workspace().await;
    let failed = f.waiting(session).await;
    let row = capacity_retry(&f, workspace, session, failed).await;
    insert_turn(
        &f.pool,
        session,
        "continue",
        ExecutionProcessStatus::Completed,
        Some(300),
    )
    .await;
    f.dispatcher.on_turn_finalized(session).await.unwrap();
    assert!(f.starts().is_empty());
    assert_eq!(
        wakeup_delivery(&f, row.id).await.state,
        IssueCommentDeliveryState::Cancelled
    );
}

#[tokio::test]
async fn capacity_retry_waits_behind_a_queued_message_then_yields_to_it() {
    let f = Fixture::new().await;
    let (workspace, session) = f.linked_workspace().await;
    let failed = f.waiting(session).await;
    let row = capacity_retry(&f, workspace, session, failed).await;
    f.backend.state().queued.insert(session);

    f.dispatcher.sweep().await.unwrap();
    assert!(f.starts().is_empty());
    let delivery = wakeup_delivery(&f, row.id).await;
    assert_eq!(delivery.state, IssueCommentDeliveryState::Pending);
    assert_eq!(
        delivery.reason,
        Some(IssueCommentDeliveryReason::QueuedMessage)
    );

    // The queued message runs as its own turn; the retry steps aside.
    f.backend.state().queued.clear();
    insert_turn(
        &f.pool,
        session,
        "queued message",
        ExecutionProcessStatus::Completed,
        Some(300),
    )
    .await;
    f.dispatcher.sweep().await.unwrap();
    assert!(f.starts().is_empty());
    assert_eq!(
        wakeup_delivery(&f, row.id).await.state,
        IssueCommentDeliveryState::Cancelled
    );
}

#[tokio::test]
async fn capacity_retry_survives_its_own_failed_launch() {
    let f = Fixture::new().await;
    let (workspace, session) = f.linked_workspace().await;
    let failed = f.waiting(session).await;
    let row = capacity_retry(&f, workspace, session, failed).await;
    // An execution row is written, then the launch fails: that row is now
    // the session's latest turn, but it is this retry's own attempt.
    f.backend
        .state()
        .start_failures
        .push(StartFailure::LaunchFailed);
    f.dispatcher.sweep().await.unwrap();
    assert!(f.starts().is_empty());
    let delivery = wakeup_delivery(&f, row.id).await;
    assert_eq!(delivery.state, IssueCommentDeliveryState::Pending);
    assert!(
        !crate::wakeups::capacity_retry_superseded(&f.pool, &row)
            .await
            .unwrap()
    );

    sqlx::query("UPDATE issue_comment_deliveries SET next_attempt_at = ? WHERE comment_id = ?")
        .bind(Utc::now() - ChronoDuration::seconds(1))
        .bind(row.id)
        .execute(&f.pool)
        .await
        .unwrap();
    f.dispatcher.sweep().await.unwrap();
    assert_eq!(f.starts().len(), 1);
    assert_eq!(
        wakeup_delivery(&f, row.id).await.state,
        IssueCommentDeliveryState::Delivered
    );
}

#[tokio::test]
async fn capacity_retry_is_never_resent_after_an_unconfirmed_worker_launch() {
    let f = Fixture::new().await;
    let (workspace, session) = f.linked_workspace().await;
    let failed = f.waiting(session).await;
    let row = capacity_retry(&f, workspace, session, failed).await;
    f.backend
        .state()
        .start_failures
        .push(StartFailure::WorkerUnconfirmed);
    f.dispatcher.sweep().await.unwrap();
    sqlx::query("UPDATE issue_comment_deliveries SET next_attempt_at = ? WHERE comment_id = ? AND state = 'pending'")
        .bind(Utc::now() - ChronoDuration::seconds(1))
        .bind(row.id)
        .execute(&f.pool)
        .await
        .unwrap();
    f.dispatcher.sweep().await.unwrap();
    f.dispatcher.sweep().await.unwrap();
    // The agent may or may not be running on the worker: do not start another.
    assert!(f.starts().is_empty());
    assert_ne!(
        wakeup_delivery(&f, row.id).await.state,
        IssueCommentDeliveryState::Delivered
    );
}

#[tokio::test]
async fn agent_wakeups_are_never_treated_as_superseded() {
    let f = Fixture::new().await;
    let (workspace, session) = f.linked_workspace().await;
    f.waiting(session).await;
    let row = wakeup(&f, workspace, session, Utc::now() + ChronoDuration::days(1)).await;
    insert_turn(
        &f.pool,
        session,
        "continue",
        ExecutionProcessStatus::Completed,
        Some(300),
    )
    .await;
    f.dispatcher.sweep().await.unwrap();
    assert!(
        !crate::wakeups::capacity_retry_superseded(&f.pool, &row)
            .await
            .unwrap()
    );
    assert_eq!(
        wakeup_delivery(&f, row.id).await.state,
        IssueCommentDeliveryState::Pending
    );
}

fn guarded_reply(fx: &Fixture, session_id: Uuid) -> CreateIssueCommentWithIntent {
    CreateIssueCommentWithIntent {
        issue_id: fx.issue_id,
        message: "Use the smaller image".into(),
        intent: IssueCommentIntent::ReplyToAgent,
        parent_id: None,
        target_session_id: Some(session_id),
        comment_id: Some(Uuid::new_v4()),
        origin_session_id: None,
        origin_workspace_id: None,
    }
}

#[tokio::test]
async fn guarded_reply_persists_its_turn_and_rejects_stopped_or_superseded_work() {
    for stopped in [true, false] {
        let fx = Fixture::new().await;
        let (_, session) = fx.linked_workspace().await;
        let turn = fx.waiting(session).await;
        let request = guarded_reply(&fx, session);
        sqlx::query("UPDATE execution_processes SET created_at = ? WHERE id = ?")
            .bind(Utc::now() - ChronoDuration::minutes(20))
            .bind(turn)
            .execute(&fx.pool)
            .await
            .unwrap();
        fx.backend.state().queued.insert(session);
        let (_, _, delivery) = fx
            .dispatcher
            .create_comment_for_turn(request.clone(), Some(turn))
            .await
            .unwrap();
        let delivery = delivery.unwrap();
        assert_eq!(delivery.state, IssueCommentDeliveryState::Pending);
        assert_eq!(delivery.expected_execution_id, Some(turn));
        assert!(!delivery.allow_stopped_target);

        if stopped {
            sqlx::query("UPDATE execution_processes SET status = 'failed' WHERE id = ?")
                .bind(turn)
                .execute(&fx.pool)
                .await
                .unwrap();
        } else {
            insert_turn(
                &fx.pool,
                session,
                "answered in VK",
                ExecutionProcessStatus::Completed,
                Some(10),
            )
            .await;
        }
        fx.backend.state().queued.clear();
        fx.finalize(session).await;
        let (_, _, retry) = fx
            .dispatcher
            .create_comment_for_turn(request, Some(turn))
            .await
            .unwrap();
        assert_eq!(retry.unwrap().state, IssueCommentDeliveryState::NoTarget);
        assert!(fx.starts().is_empty());
    }
}

#[tokio::test]
async fn guarded_reply_delivers_once_to_the_exact_completed_turn() {
    let fx = Fixture::new().await;
    let (_, session) = fx.linked_workspace().await;
    let turn = fx.waiting(session).await;
    let request = guarded_reply(&fx, session);
    fx.dispatcher
        .create_comment_for_turn(request.clone(), Some(turn))
        .await
        .unwrap();
    fx.dispatcher.sweep().await.unwrap();
    for _ in 0..2 {
        let (_, _, delivery) = fx
            .dispatcher
            .create_comment_for_turn(request.clone(), Some(turn))
            .await
            .unwrap();
        assert_eq!(
            delivery.unwrap().state,
            IssueCommentDeliveryState::Delivered
        );
    }
    assert_eq!(fx.starts().len(), 1);
}

#[tokio::test]
async fn guarded_replies_keep_a_saved_receipt_for_an_unavailable_session() {
    let fx = Fixture::new().await;
    let (_, session) = fx.linked_workspace().await;
    let turn = fx.waiting(session).await;
    let missing = Uuid::new_v4();
    let request = guarded_reply(&fx, missing);
    let (_, _, receipt) = fx
        .dispatcher
        .create_comment_for_turn(request.clone(), Some(turn))
        .await
        .unwrap();
    let receipt = receipt.unwrap();
    assert_eq!(receipt.state, IssueCommentDeliveryState::NoTarget);
    assert_eq!(receipt.expected_session_id, Some(missing));
    assert_eq!(receipt.session_id, None);
    let mut redirected = request;
    redirected.target_session_id = Some(session);
    assert!(matches!(
        fx.dispatcher
            .create_comment_for_turn(redirected, Some(turn))
            .await,
        Err(DeliveryError::Conflict(_))
    ));
}

#[tokio::test]
async fn guarded_local_spawn_error_closes_the_receipt() {
    let fx = Fixture::new().await;
    let (_, session) = fx.linked_workspace().await;
    let turn = fx.waiting(session).await;
    let request = guarded_reply(&fx, session);
    let id = request.comment_id.unwrap();
    fx.backend.state().start_failures = vec![StartFailure::LaunchFailed];
    fx.dispatcher
        .create_comment_for_turn(request, Some(turn))
        .await
        .unwrap();
    fx.dispatcher.sweep().await.unwrap();
    let receipt = IssueCommentDelivery::find_by_comment_id(&fx.pool, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt.state, IssueCommentDeliveryState::Failed);
    assert!(receipt.execution_process_id.is_some());
}

#[tokio::test]
async fn guarded_worker_refusal_preserves_the_comment_and_failed_execution() {
    let fx = Fixture::new().await;
    let (_, session) = fx.linked_workspace().await;
    let turn = fx.waiting(session).await;
    let request = guarded_reply(&fx, session);
    fx.backend.state().start_failures = vec![StartFailure::WorkerRefused];

    fx.dispatcher
        .create_comment_for_turn(request.clone(), Some(turn))
        .await
        .unwrap();
    fx.dispatcher.sweep().await.unwrap();
    let (comment, _, row) = fx
        .dispatcher
        .create_comment_for_turn(request.clone(), Some(turn))
        .await
        .unwrap();
    let row = row.unwrap();
    assert_eq!(Some(comment.id), request.comment_id);
    assert_eq!(row.state, IssueCommentDeliveryState::Failed);
    assert_eq!(row.reason, Some(IssueCommentDeliveryReason::StartFailed));
    assert!(row.execution_process_id.is_some());
    assert_eq!(row.attempt_count, 1);
    assert!(fx.starts().is_empty());
}

#[tokio::test]
async fn guarded_lost_worker_ack_reconciles_after_restart_without_sending_to_sibling() {
    let fx = Fixture::new().await;
    let (workspace, session) = fx.linked_workspace().await;
    let sibling = fx.add_session(workspace).await;
    let sibling_turn = fx.waiting(sibling).await;
    let turn = fx.waiting(session).await;
    let request = guarded_reply(&fx, session);
    let comment = request.comment_id.unwrap();
    fx.backend.state().start_failures = vec![StartFailure::WorkerUnconfirmed];

    let (first, duplicate) = tokio::join!(
        fx.dispatcher
            .create_comment_for_turn(request.clone(), Some(turn)),
        fx.dispatcher
            .create_comment_for_turn(request.clone(), Some(turn)),
    );
    assert!(first.is_ok() && duplicate.is_ok());
    fx.dispatcher.sweep().await.unwrap();
    let pending = IssueCommentDelivery::find_by_comment_id(&fx.pool, comment)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.state, IssueCommentDeliveryState::Dispatching);
    assert_eq!(
        pending.reason,
        Some(IssueCommentDeliveryReason::LaunchUncertain)
    );
    let execution = pending.execution_process_id.unwrap();
    let mut redirected = request.clone();
    redirected.target_session_id = Some(sibling);
    assert!(matches!(
        fx.dispatcher
            .create_comment_for_turn(redirected, Some(sibling_turn))
            .await,
        Err(DeliveryError::Conflict(_)),
    ));

    // A failed coordinator row can also result from losing the write
    // that records worker acceptance. It is not a pre-launch refusal.
    sqlx::query(
        "UPDATE execution_worker_jobs SET dispatch_state = 'failed' WHERE execution_process_id = ?",
    )
    .bind(execution)
    .execute(&fx.pool)
    .await
    .unwrap();
    let restarted = IssueCommentDispatcher::new(fx.pool.clone(), fx.backend.clone());
    restarted.recover().await.unwrap();
    restarted.sweep().await.unwrap();
    let still_pending = IssueCommentDelivery::find_by_comment_id(&fx.pool, comment)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still_pending.state, IssueCommentDeliveryState::Dispatching);
    fx.backend.state().worker_confirmed.insert(execution);
    restarted.sweep().await.unwrap();
    let (_, _, receipt) = restarted
        .create_comment_for_turn(request, Some(turn))
        .await
        .unwrap();
    let receipt = receipt.unwrap();
    assert_eq!(receipt.state, IssueCommentDeliveryState::Delivered);
    assert_eq!(receipt.execution_process_id, Some(execution));
    assert_eq!(receipt.session_id, Some(session));
    assert_eq!(receipt.attempt_count, 1);
    let needle = stored_marker_needle(comment);
    assert_eq!(
        ExecutionProcess::find_coding_agent_turns_with_marker(&fx.pool, session, &needle)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        ExecutionProcess::find_coding_agent_turns_with_marker(&fx.pool, sibling, &needle)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn guarded_receipts_do_not_send_if_the_launch_record_disappears() {
    let fx = Fixture::new().await;
    let (_, session) = fx.linked_workspace().await;
    let turn = fx.waiting(session).await;
    let request = guarded_reply(&fx, session);
    let id = request.comment_id.unwrap();
    fx.backend.state().start_failures = vec![StartFailure::WorkerUnconfirmed];
    fx.dispatcher
        .create_comment_for_turn(request, Some(turn))
        .await
        .unwrap();
    fx.dispatcher.sweep().await.unwrap();
    let pending = IssueCommentDelivery::find_by_comment_id(&fx.pool, id)
        .await
        .unwrap()
        .unwrap();
    sqlx::query("DELETE FROM execution_processes WHERE id = ?")
        .bind(pending.execution_process_id.unwrap())
        .execute(&fx.pool)
        .await
        .unwrap();
    fx.dispatcher.sweep().await.unwrap();
    let closed = IssueCommentDelivery::find_by_comment_id(&fx.pool, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(closed.state, IssueCommentDeliveryState::Failed);
    assert_eq!(closed.attempt_count, 1);
    assert!(fx.starts().is_empty());
}

#[tokio::test]
async fn receipt_bookkeeping_does_not_supersede_the_question_in_the_receipted_turn() {
    let fx = Fixture::new().await;
    let (_, session) = fx.linked_workspace().await;
    let first = fx.waiting(session).await;
    let request = guarded_reply(&fx, session);
    let first_comment = request.comment_id.unwrap();
    fx.dispatcher
        .create_comment_for_turn(request, Some(first))
        .await
        .unwrap();
    fx.dispatcher.sweep_pending().await.unwrap();
    let first_reply = IssueCommentDelivery::find_by_comment_id(&fx.pool, first_comment)
        .await
        .unwrap()
        .unwrap();
    let next = first_reply.execution_process_id.unwrap();
    fx.complete_running(session, 0).await;
    fx.finalize(session).await;
    fx.dispatcher.sweep_guarded_launches().await.unwrap();
    fx.dispatcher
        .create_comment_for_turn(guarded_reply(&fx, session), Some(next))
        .await
        .unwrap();
    fx.dispatcher.sweep().await.unwrap();
    assert_eq!(fx.starts().len(), 2);
}

#[tokio::test]
async fn replacing_a_guarded_comment_with_a_different_author_does_not_launch() {
    let fx = Fixture::new().await;
    let (_, session) = fx.linked_workspace().await;
    let turn = fx.waiting(session).await;
    let request = guarded_reply(&fx, session);
    let id = request.comment_id.unwrap();
    fx.dispatcher
        .create_comment_for_turn(request, Some(turn))
        .await
        .unwrap();
    fx.backend.state().comments.get_mut(&id).unwrap().author_id = Some(Uuid::new_v4());
    fx.dispatcher.sweep().await.unwrap();
    let rejected = IssueCommentDelivery::find_by_comment_id(&fx.pool, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rejected.state, IssueCommentDeliveryState::NoTarget);
    assert!(fx.starts().is_empty());
}

#[tokio::test]
async fn guarded_answer_is_superseded_by_a_note_or_direct_reply_while_queued() {
    for direct_reply in [false, true] {
        let fx = Fixture::new().await;
        let (_, session) = fx.linked_workspace().await;
        let turn = fx.waiting(session).await;
        let request = guarded_reply(&fx, session);
        fx.backend.state().queued.insert(session);
        fx.dispatcher
            .create_comment_for_turn(request.clone(), Some(turn))
            .await
            .unwrap();
        let note = fx.post("Already answered here");
        if direct_reply {
            let old = Utc::now() - ChronoDuration::hours(1);
            {
                let mut state = fx.backend.state();
                let comment = state.comments.get_mut(&note).unwrap();
                comment.created_at = old;
                comment.updated_at = old;
            }
            fx.reply(note, Some(session)).await;
        }
        fx.backend.state().queued.clear();
        fx.finalize(session).await;
        let (_, _, receipt) = fx
            .dispatcher
            .create_comment_for_turn(request, Some(turn))
            .await
            .unwrap();
        assert_eq!(receipt.unwrap().state, IssueCommentDeliveryState::NoTarget);
        assert_eq!(fx.starts().len(), usize::from(direct_reply));
    }
}

#[tokio::test]
async fn edited_guarded_reply_cannot_change_the_approved_instruction() {
    let fx = Fixture::new().await;
    let (_, session) = fx.linked_workspace().await;
    let turn = fx.waiting(session).await;
    let request = guarded_reply(&fx, session);
    let id = request.comment_id.unwrap();
    fx.backend.state().queued.insert(session);
    fx.dispatcher
        .create_comment_for_turn(request, Some(turn))
        .await
        .unwrap();
    fx.backend.state().comments.get_mut(&id).unwrap().message = "Different instruction".into();
    fx.backend.state().queued.clear();
    fx.finalize(session).await;
    let receipt = IssueCommentDelivery::find_by_comment_id(&fx.pool, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt.state, IssueCommentDeliveryState::NoTarget);
    assert!(fx.starts().is_empty());
}

#[tokio::test]
async fn guarded_answers_for_sibling_sessions_do_not_cancel_or_mix() {
    let fx = Fixture::new().await;
    let (workspace, first) = fx.linked_workspace().await;
    let second = fx.add_session(workspace).await;
    let third = fx.add_session(workspace).await;
    fx.waiting(third).await;
    for (session, answer) in [(first, "keep the name"), (second, "change the color")] {
        let turn = fx.waiting(session).await;
        let mut request = guarded_reply(&fx, session);
        request.message = answer.into();
        let (_, _, receipt) = fx
            .dispatcher
            .create_comment_for_turn(request, Some(turn))
            .await
            .unwrap();
        assert_eq!(receipt.unwrap().state, IssueCommentDeliveryState::Pending);
        if session == first {
            fx.dispatcher.sweep().await.unwrap();
        } else {
            // The sibling execution holds the workspace until it completes.
            fx.complete_running(first, 10).await;
            fx.finalize(second).await;
        }
    }
    let starts = fx.starts();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0].0, first);
    assert_eq!(starts[1].0, second);
    assert!(starts[0].1.contains("keep the name") && !starts[0].1.contains("change the color"));
    assert!(starts[1].1.contains("change the color") && !starts[1].1.contains("keep the name"));
}

#[tokio::test]
async fn conditional_reply_yields_to_an_intervening_session_wakeup() {
    let fx = Fixture::new().await;
    let (workspace, session) = fx.linked_workspace().await;
    let turn = fx.waiting(session).await;
    let request = guarded_reply(&fx, session);
    fx.backend.state().queued.insert(session);
    fx.dispatcher
        .create_comment_for_turn(request.clone(), Some(turn))
        .await
        .unwrap();
    let timer = wakeup(
        &fx,
        workspace,
        session,
        Utc::now() + ChronoDuration::hours(1),
    )
    .await;
    fx.backend.state().queued.clear();
    fx.finalize(session).await;
    let (_, _, receipt) = fx
        .dispatcher
        .create_comment_for_turn(request, Some(turn))
        .await
        .unwrap();
    assert_eq!(receipt.unwrap().state, IssueCommentDeliveryState::NoTarget);
    assert_eq!(
        wakeup_delivery(&fx, timer.id).await.state,
        IssueCommentDeliveryState::Pending
    );
    assert!(fx.starts().is_empty());
}
