use std::{collections::HashMap, future::Future};

use db::models::{
    browser_session::BrowserSession, execution_process::ExecutionProcess, scratch::Scratch,
    workspace::Workspace,
};
use futures::{StreamExt, stream::BoxStream};
use json_patch::{Patch, PatchOperation};
use serde_json::json;
use tokio::sync::broadcast;
use tokio_stream::wrappers::{BroadcastStream, errors::BroadcastStreamRecvError};
use utils::log_msg::LogMsg;
use uuid::Uuid;

use super::{
    EventService,
    patches::execution_process_patch,
    types::{EventPatch, RecordTypes},
};
use crate::services::workspace_diff_stats::{DiffStatsCache, WORKSPACE_DIFF_STATS};

/// Membership follows the already filtered workspace patches, including
/// archive transitions and limited snapshots. A zero revision means we
/// haven't sent counts for this member yet.
#[derive(Default)]
struct WorkspaceStats {
    revisions: HashMap<Uuid, u64>,
}

impl WorkspaceStats {
    fn update(&mut self, cache: &DiffStatsCache, id: Uuid) -> Option<PatchOperation> {
        let sent = self.revisions.get_mut(&id)?;
        let stats = cache.published(id)?;
        if stats.stats_revision <= *sent {
            return None;
        }
        *sent = stats.stats_revision;
        Some(PatchOperation::Add(json_patch::AddOperation {
            path: format!("/summary_stats/{id}").try_into().unwrap(),
            value: json!(stats),
        }))
    }

    fn follow(&mut self, cache: &DiffStatsCache, patch: &mut Patch) {
        let Some(op) = patch.0.first() else { return };
        let Some(id) = op
            .path()
            .as_str()
            .strip_prefix("/workspaces/")
            .and_then(|s| Uuid::parse_str(s).ok())
        else {
            return;
        };
        match op {
            PatchOperation::Remove(_) => {
                if self.revisions.remove(&id).is_some_and(|sent| sent > 0) {
                    patch
                        .0
                        .push(PatchOperation::Remove(json_patch::RemoveOperation {
                            path: format!("/summary_stats/{id}").try_into().unwrap(),
                        }));
                }
            }
            PatchOperation::Add(_) | PatchOperation::Replace(_) => {
                // A publication can race ahead of the workspace joining this list.
                self.revisions.entry(id).or_default();
                patch.0.extend(self.update(cache, id));
            }
            _ => {}
        }
    }
}

fn lossless_broadcast(
    receiver: broadcast::Receiver<LogMsg>,
) -> BoxStream<'static, std::io::Result<LogMsg>> {
    BroadcastStream::new(receiver)
        .map(|result| match result {
            Ok(message) => Ok(message),
            Err(BroadcastStreamRecvError::Lagged(skipped)) => Err(broadcast_lag_error(skipped)),
        })
        .boxed()
}

async fn subscribe_before_snapshot<T>(
    msg_store: &utils::msg_store::MsgStore,
    snapshot: impl Future<Output = T>,
) -> (T, broadcast::Receiver<LogMsg>) {
    let receiver = msg_store.get_receiver();
    (snapshot.await, receiver)
}

impl EventService {
    /// Stream execution processes for a specific session with initial snapshot (raw LogMsg format for WebSocket)
    pub async fn stream_execution_processes_for_session_raw(
        &self,
        session_id: Uuid,
        show_soft_deleted: bool,
    ) -> Result<
        futures::stream::BoxStream<'static, Result<LogMsg, std::io::Error>>,
        super::types::EventError,
    > {
        // Subscribe before awaiting the database snapshot. Otherwise an update
        // committed between the query and `get_receiver()` is absent from both
        // the snapshot and the live stream, leaving reconnecting clients with
        // stale process state indefinitely.
        let (processes, receiver) = subscribe_before_snapshot(
            &self.msg_store,
            ExecutionProcess::find_by_session_id(&self.db.pool, session_id, show_soft_deleted),
        )
        .await;
        let processes = processes?;

        // Convert processes array to object keyed by process ID
        let processes_map: serde_json::Map<String, serde_json::Value> = processes
            .into_iter()
            .map(|process| {
                (
                    process.id.to_string(),
                    serde_json::to_value(process).unwrap(),
                )
            })
            .collect();

        let initial_patch = json!([{
            "op": "replace",
            "path": "/execution_processes",
            "value": processes_map
        }]);
        let initial_msg = LogMsg::JsonPatch(serde_json::from_value(initial_patch).unwrap());

        // Get filtered event stream
        let filtered_stream = lossless_broadcast(receiver).filter_map(move |msg_result| {
            async move {
                match msg_result {
                    Ok(LogMsg::JsonPatch(patch)) => {
                        // Filter events based on session_id
                        if let Some(patch_op) = patch.0.first() {
                            // Check if this is a modern execution process patch
                            if patch_op.path().starts_with("/execution_processes/") {
                                match patch_op {
                                    json_patch::PatchOperation::Add(op) => {
                                        // Parse execution process data directly from value
                                        if let Ok(process) =
                                            serde_json::from_value::<ExecutionProcess>(
                                                op.value.clone(),
                                            )
                                            && process.session_id == session_id
                                        {
                                            if !show_soft_deleted && process.dropped {
                                                let remove_patch =
                                                    execution_process_patch::remove(process.id);
                                                return Some(Ok(LogMsg::JsonPatch(remove_patch)));
                                            }
                                            return Some(Ok(LogMsg::JsonPatch(patch)));
                                        }
                                    }
                                    json_patch::PatchOperation::Replace(op) => {
                                        // Parse execution process data directly from value
                                        if let Ok(process) =
                                            serde_json::from_value::<ExecutionProcess>(
                                                op.value.clone(),
                                            )
                                            && process.session_id == session_id
                                        {
                                            if !show_soft_deleted && process.dropped {
                                                let remove_patch =
                                                    execution_process_patch::remove(process.id);
                                                return Some(Ok(LogMsg::JsonPatch(remove_patch)));
                                            }
                                            return Some(Ok(LogMsg::JsonPatch(patch)));
                                        }
                                    }
                                    json_patch::PatchOperation::Remove(_) => {
                                        // For remove operations, we can't verify session_id
                                        // so we allow all removals and let the client handle filtering
                                        return Some(Ok(LogMsg::JsonPatch(patch)));
                                    }
                                    _ => {}
                                }
                            }
                            // Fallback to legacy EventPatch format for backward compatibility
                            else if let Ok(event_patch_value) = serde_json::to_value(patch_op)
                                && let Ok(event_patch) =
                                    serde_json::from_value::<EventPatch>(event_patch_value)
                            {
                                match &event_patch.value.record {
                                    RecordTypes::ExecutionProcess(process) => {
                                        if process.session_id == session_id {
                                            if !show_soft_deleted && process.dropped {
                                                let remove_patch =
                                                    execution_process_patch::remove(process.id);
                                                return Some(Ok(LogMsg::JsonPatch(remove_patch)));
                                            }
                                            return Some(Ok(LogMsg::JsonPatch(patch)));
                                        }
                                    }
                                    RecordTypes::DeletedExecutionProcess {
                                        session_id: Some(deleted_session_id),
                                        ..
                                    } => {
                                        if *deleted_session_id == session_id {
                                            return Some(Ok(LogMsg::JsonPatch(patch)));
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        None
                    }
                    Ok(other) => Some(Ok(other)), // Pass through non-patch messages
                    Err(error) => Some(Err(error)),
                }
            }
        });

        // Start with initial snapshot, Ready signal, then live updates
        let initial_stream = futures::stream::iter(vec![Ok(initial_msg), Ok(LogMsg::Ready)]);
        let combined_stream = initial_stream.chain(filtered_stream).boxed();

        Ok(combined_stream)
    }

    /// Stream a single scratch item with initial snapshot (raw LogMsg format for WebSocket)
    pub async fn stream_scratch_raw(
        &self,
        scratch_id: Uuid,
        scratch_type: &db::models::scratch::ScratchType,
    ) -> Result<
        futures::stream::BoxStream<'static, Result<LogMsg, std::io::Error>>,
        super::types::EventError,
    > {
        // Acquire authority before the awaited snapshot query so updates in
        // that window are buffered for delivery after Ready.
        // Treat errors (e.g., corrupted/malformed data) the same as "scratch not found"
        // This prevents the websocket from closing and retrying indefinitely
        let (scratch, receiver) = subscribe_before_snapshot(
            &self.msg_store,
            Scratch::find_by_id(&self.db.pool, scratch_id, scratch_type),
        )
        .await;
        let scratch = match scratch {
            Ok(scratch) => scratch,
            Err(e) => {
                tracing::warn!(
                    scratch_id = %scratch_id,
                    scratch_type = %scratch_type,
                    error = %e,
                    "Failed to load scratch, treating as empty"
                );
                None
            }
        };

        let initial_patch = json!([{
            "op": "replace",
            "path": "/scratch",
            "value": scratch
        }]);
        let initial_msg = LogMsg::JsonPatch(serde_json::from_value(initial_patch).unwrap());

        let type_str = scratch_type.to_string();

        // Filter to only this scratch's events by matching id and payload.type in the patch value
        let filtered_stream = lossless_broadcast(receiver).filter_map(move |msg_result| {
            let id_str = scratch_id.to_string();
            let type_str = type_str.clone();
            async move {
                match msg_result {
                    Ok(LogMsg::JsonPatch(patch)) => {
                        if let Some(op) = patch.0.first()
                            && op.path() == "/scratch"
                        {
                            // Extract id and payload.type from the patch value
                            let value = match op {
                                json_patch::PatchOperation::Add(a) => Some(&a.value),
                                json_patch::PatchOperation::Replace(r) => Some(&r.value),
                                json_patch::PatchOperation::Remove(_) => None,
                                _ => None,
                            };

                            let matches = value.is_some_and(|v| {
                                let id_matches =
                                    v.get("id").and_then(|v| v.as_str()) == Some(&id_str);
                                let type_matches = v
                                    .get("payload")
                                    .and_then(|p| p.get("type"))
                                    .and_then(|t| t.as_str())
                                    == Some(&type_str);
                                id_matches && type_matches
                            });

                            if matches {
                                return Some(Ok(LogMsg::JsonPatch(patch)));
                            }
                        }
                        None
                    }
                    Ok(other) => Some(Ok(other)),
                    Err(error) => Some(Err(error)),
                }
            }
        });

        let initial_stream = futures::stream::iter(vec![Ok(initial_msg), Ok(LogMsg::Ready)]);
        let combined_stream = initial_stream.chain(filtered_stream).boxed();
        Ok(combined_stream)
    }

    pub async fn stream_workspaces_raw(
        &self,
        archived: Option<bool>,
        limit: Option<i64>,
    ) -> Result<
        futures::stream::BoxStream<'static, Result<LogMsg, std::io::Error>>,
        super::types::EventError,
    > {
        let updates = WORKSPACE_DIFF_STATS.subscribe();
        let (workspaces, receiver) = subscribe_before_snapshot(
            &self.msg_store,
            Workspace::find_all_with_status(&self.db.pool, archived, limit),
        )
        .await;
        let workspaces = workspaces?;
        let mut stats = WorkspaceStats::default();
        let mut summary_stats = HashMap::new();
        for ws in &workspaces {
            let revision = stats.revisions.entry(ws.id).or_default();
            if let Some(value) = WORKSPACE_DIFF_STATS.published(ws.id) {
                *revision = value.stats_revision;
                summary_stats.insert(ws.id, value);
            }
        }
        let workspaces_map: serde_json::Map<String, serde_json::Value> = workspaces
            .into_iter()
            .map(|ws| (ws.id.to_string(), serde_json::to_value(ws).unwrap()))
            .collect();

        let initial_patch = json!([{
            "op": "replace",
            "path": "/workspaces",
            "value": workspaces_map
        }, {
            "op": "add",
            "path": "/stats_epoch",
            "value": WORKSPACE_DIFF_STATS.epoch()
        }, {
            "op": "add",
            "path": "/summary_stats",
            "value": summary_stats
        }]);
        let initial_msg = LogMsg::JsonPatch(serde_json::from_value(initial_patch).unwrap());

        let filtered_stream =
            lossless_broadcast(receiver).filter_map(move |msg_result| async move {
                match msg_result {
                    Ok(LogMsg::JsonPatch(patch)) => {
                        if let Some(op) = patch.0.first()
                            && op.path().starts_with("/workspaces")
                        {
                            // If archived filter is set, handle state transitions
                            if let Some(archived_filter) = archived {
                                // Extract workspace data from Add/Replace operations
                                let value = match op {
                                    json_patch::PatchOperation::Add(a) => Some(&a.value),
                                    json_patch::PatchOperation::Replace(r) => Some(&r.value),
                                    json_patch::PatchOperation::Remove(_) => {
                                        // Allow remove operations through - client will handle
                                        return Some(Ok(LogMsg::JsonPatch(patch)));
                                    }
                                    _ => None,
                                };

                                if let Some(v) = value
                                    && let Some(ws_archived) =
                                        v.get("archived").and_then(|a| a.as_bool())
                                {
                                    if ws_archived == archived_filter {
                                        // Workspace matches this filter
                                        // Convert Replace to Add since workspace may be new to this filtered stream
                                        if let json_patch::PatchOperation::Replace(r) = op {
                                            let add_patch = json_patch::Patch(vec![
                                                json_patch::PatchOperation::Add(
                                                    json_patch::AddOperation {
                                                        path: r.path.clone(),
                                                        value: r.value.clone(),
                                                    },
                                                ),
                                            ]);
                                            return Some(Ok(LogMsg::JsonPatch(add_patch)));
                                        }
                                        return Some(Ok(LogMsg::JsonPatch(patch)));
                                    } else {
                                        // Workspace no longer matches this filter - send remove
                                        let remove_patch = json_patch::Patch(vec![
                                            json_patch::PatchOperation::Remove(
                                                json_patch::RemoveOperation {
                                                    path: op
                                                        .path()
                                                        .to_string()
                                                        .try_into()
                                                        .expect("Workspace path should be valid"),
                                                },
                                            ),
                                        ]);
                                        return Some(Ok(LogMsg::JsonPatch(remove_patch)));
                                    }
                                }
                            }
                            return Some(Ok(LogMsg::JsonPatch(patch)));
                        }
                        None
                    }
                    Ok(other) => Some(Ok(other)),
                    Err(error) => Some(Err(error)),
                }
            });

        enum Update {
            Workspace(std::io::Result<LogMsg>),
            Stats(Uuid),
        }
        // These notifications are advisory. A lagging consumer can recover
        // from HTTP, whereas lost workspace events still force a resnapshot.
        let notifications = BroadcastStream::new(updates)
            .filter_map(|result| futures::future::ready(result.ok().map(Update::Stats)));
        let live = futures::stream::select(filtered_stream.map(Update::Workspace), notifications)
            .filter_map(move |update| {
                futures::future::ready(match update {
                    Update::Workspace(mut msg) => {
                        if let Ok(LogMsg::JsonPatch(patch)) = &mut msg {
                            stats.follow(&WORKSPACE_DIFF_STATS, patch);
                        }
                        Some(msg)
                    }
                    Update::Stats(id) => stats
                        .update(&WORKSPACE_DIFF_STATS, id)
                        .map(|op| Ok(LogMsg::JsonPatch(Patch(vec![op])))),
                })
            });

        let initial_stream = futures::stream::iter(vec![Ok(initial_msg), Ok(LogMsg::Ready)]);
        Ok(initial_stream.chain(live).boxed())
    }

    /// Stream browser sessions for a workspace with initial snapshot (raw
    /// LogMsg format for WebSocket). Rows are DB-backed; live controller
    /// state rides the per-session live-view WS, not this stream.
    pub async fn stream_browser_sessions_for_workspace_raw(
        &self,
        workspace_id: Uuid,
    ) -> Result<
        futures::stream::BoxStream<'static, Result<LogMsg, std::io::Error>>,
        super::types::EventError,
    > {
        let (sessions, receiver) = subscribe_before_snapshot(
            &self.msg_store,
            BrowserSession::find_by_workspace(&self.db.pool, workspace_id, true),
        )
        .await;
        let sessions = sessions?;
        let sessions_map: serde_json::Map<String, serde_json::Value> = sessions
            .into_iter()
            .map(|session| {
                (
                    session.id.to_string(),
                    serde_json::to_value(session).unwrap(),
                )
            })
            .collect();

        let initial_patch = json!([{
            "op": "replace",
            "path": "/browser_sessions",
            "value": sessions_map
        }]);
        let initial_msg = LogMsg::JsonPatch(serde_json::from_value(initial_patch).unwrap());

        let filtered_stream =
            lossless_broadcast(receiver).filter_map(move |msg_result| async move {
                match msg_result {
                    Ok(LogMsg::JsonPatch(patch)) => {
                        if let Some(op) = patch.0.first()
                            && op.path().starts_with("/browser_sessions/")
                        {
                            let value = match op {
                                json_patch::PatchOperation::Add(a) => Some(&a.value),
                                json_patch::PatchOperation::Replace(r) => Some(&r.value),
                                json_patch::PatchOperation::Remove(_) => {
                                    return Some(Ok(LogMsg::JsonPatch(patch)));
                                }
                                _ => None,
                            };
                            if let Some(v) = value
                                && let Ok(session) =
                                    serde_json::from_value::<BrowserSession>(v.clone())
                                && session.workspace_id == workspace_id
                            {
                                return Some(Ok(LogMsg::JsonPatch(patch)));
                            }
                        }
                        None
                    }
                    Ok(_) => None,
                    Err(error) => Some(Err(error)),
                }
            });

        let initial_stream = futures::stream::iter(vec![Ok(initial_msg), Ok(LogMsg::Ready)]);
        Ok(initial_stream.chain(filtered_stream).boxed())
    }
}

fn broadcast_lag_error(skipped: u64) -> std::io::Error {
    std::io::Error::other(format!(
        "snapshot/live stream lagged by {skipped} messages; resnapshot required"
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures::StreamExt;
    use tokio::sync::{Notify, broadcast};
    use utils::{log_msg::LogMsg, msg_store::MsgStore};

    use super::{broadcast_lag_error, lossless_broadcast, subscribe_before_snapshot};

    #[tokio::test]
    async fn live_summary_follows_workspace_across_archive_transition() {
        use std::time::Duration;

        use db::{
            DBService,
            models::workspace::{CreateWorkspace, Workspace, WorkspaceWithStatus},
        };
        use futures::FutureExt;
        use serde_json::json;
        use tokio::time::timeout;
        use uuid::Uuid;

        use super::{EventService, WORKSPACE_DIFF_STATS};
        use crate::services::{
            diff_stream::{DiffStats, DiffStatsOutcome},
            events::workspace_patch,
            workspace_diff_stats::RefreshWork,
        };

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("../db/migrations").run(&pool).await.unwrap();
        let id = Uuid::new_v4();
        let mut workspace = Workspace::create(
            &pool,
            &CreateWorkspace {
                branch: "vk/live-summary".into(),
                name: None,
            },
            id,
        )
        .await
        .unwrap();
        let store = Arc::new(MsgStore::new());
        let events = EventService::new(DBService { pool }, store.clone(), Arc::default());
        let mut active = events
            .stream_workspaces_raw(Some(false), None)
            .await
            .unwrap();
        let mut archived = events
            .stream_workspaces_raw(Some(true), None)
            .await
            .unwrap();
        let mut state = json!({"workspaces": {}});
        let mut archived_state = state.clone();
        for (stream, document) in [
            (&mut active, &mut state),
            (&mut archived, &mut archived_state),
        ] {
            let LogMsg::JsonPatch(snapshot) = stream.next().await.unwrap().unwrap() else {
                panic!("expected workspace snapshot");
            };
            json_patch::patch(document, &snapshot).unwrap();
            assert_eq!(document["stats_epoch"], json!(WORKSPACE_DIFF_STATS.epoch()));
            assert_eq!(document["summary_stats"], json!({}));
            assert!(matches!(stream.next().await, Some(Ok(LogMsg::Ready))));
        }

        // The same queue entry point as a turn exit, with deterministic git work.
        WORKSPACE_DIFF_STATS.note_changed(
            id,
            RefreshWork {
                fingerprint: Box::new(|| Box::pin(async { None })),
                compute: Box::new(|| {
                    Box::pin(async {
                        Some(DiffStatsOutcome {
                            stats: DiffStats {
                                files_changed: 3,
                                lines_added: 7,
                                lines_removed: 2,
                            },
                            complete: true,
                        })
                    })
                }),
            },
        );
        let LogMsg::JsonPatch(update) = timeout(Duration::from_secs(5), active.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        else {
            panic!("expected stats patch");
        };
        assert!(archived.next().now_or_never().is_none());
        let key = id.to_string();
        let expected = json!({
            "stats_revision": WORKSPACE_DIFF_STATS.published(id).unwrap().stats_revision,
            "stats_stale": false, "files_changed": 3, "lines_added": 7, "lines_removed": 2
        });
        json_patch::patch(&mut state, &update).unwrap();
        assert_eq!(state["summary_stats"][&key], expected);

        workspace.archived = true;
        store.push_patch(workspace_patch::replace(&WorkspaceWithStatus {
            workspace,
            is_running: false,
            is_errored: false,
        }));
        let LogMsg::JsonPatch(remove) = active.next().await.unwrap().unwrap() else {
            panic!("expected removal");
        };
        let LogMsg::JsonPatch(add) = archived.next().await.unwrap().unwrap() else {
            panic!("expected addition");
        };
        json_patch::patch(&mut state, &remove).unwrap();
        assert_eq!(state["workspaces"], json!({}));
        assert_eq!(state["summary_stats"], json!({}));
        json_patch::patch(&mut archived_state, &add).unwrap();
        assert_eq!(archived_state["summary_stats"][&key], expected);
    }

    #[test]
    fn lag_error_requires_an_authoritative_resnapshot() {
        let error = broadcast_lag_error(7);
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert!(error.to_string().contains("lagged by 7 messages"));
        assert!(error.to_string().contains("resnapshot required"));
    }

    #[tokio::test]
    async fn handoff_buffers_update_published_while_snapshot_is_paused() {
        let store = Arc::new(MsgStore::new());
        let snapshot_started = Arc::new(Notify::new());
        let finish_snapshot = Arc::new(Notify::new());
        let task_store = store.clone();
        let task_started = snapshot_started.clone();
        let task_finish = finish_snapshot.clone();

        let handoff = tokio::spawn(async move {
            subscribe_before_snapshot(&task_store, async move {
                task_started.notify_one();
                task_finish.notified().await;
                "running"
            })
            .await
        });

        snapshot_started.notified().await;
        store.push_stdout("completed");
        finish_snapshot.notify_one();

        let (snapshot, receiver) = handoff.await.unwrap();
        let initial =
            futures::stream::iter([Ok(LogMsg::Stdout(snapshot.into())), Ok(LogMsg::Ready)]);
        let mut stream = initial.chain(lossless_broadcast(receiver));
        let mut reduced_status = None;
        let mut ready = false;
        while !(ready && reduced_status.as_deref() == Some("completed")) {
            match stream
                .next()
                .await
                .expect("snapshot, Ready, buffered update")
            {
                Ok(LogMsg::Stdout(status)) => reduced_status = Some(status),
                Ok(LogMsg::Ready) => ready = true,
                other => panic!("unexpected handoff message: {other:?}"),
            }
        }

        assert!(ready);
        assert_eq!(reduced_status.as_deref(), Some("completed"));
    }

    #[tokio::test]
    async fn real_broadcast_lag_terminates_authority_with_error() {
        let (sender, receiver) = broadcast::channel(2);
        let mut stream = lossless_broadcast(receiver);
        for value in 0..3 {
            sender.send(LogMsg::Stdout(value.to_string())).unwrap();
        }

        let error = stream.next().await.unwrap().unwrap_err();
        assert!(error.to_string().contains("lagged by 1 messages"));
        assert!(error.to_string().contains("resnapshot required"));
    }
}
