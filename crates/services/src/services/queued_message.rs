use std::sync::Arc;

use chrono::{DateTime, Utc};
use dashmap::{DashMap, mapref::entry::Entry};
use db::models::scratch::DraftFollowUpData;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use ts_rs::TS;
use uuid::Uuid;

/// Represents a queued follow-up message for a session
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct QueuedMessage {
    /// The session this message is queued for
    pub session_id: Uuid,
    /// The follow-up data (message + variant)
    pub data: DraftFollowUpData,
    /// Timestamp when the message was queued
    pub queued_at: DateTime<Utc>,
    #[serde(default)]
    pub restart_agent: bool,
    #[serde(skip)]
    #[ts(skip)]
    restart_reservation: Option<Uuid>,
    #[serde(skip)]
    #[ts(skip)]
    restart_placeholder: bool,
    /// A failed teardown may precede the killed turn's finalizer.
    #[serde(skip)]
    #[ts(skip)]
    restored: bool,
}

/// Status of the queue for a session (for frontend display)
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum QueueStatus {
    /// No message queued
    Empty,
    /// Message is queued and waiting for execution to complete
    Queued { message: QueuedMessage },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RestartPhase {
    Waiting,
    Admitted,
    Cancelled,
    TeardownFailed,
}

struct WorkspaceRestart {
    queued_at: DateTime<Utc>,
    phase: RestartPhase,
}

impl WorkspaceRestart {
    fn waiting(queued_at: DateTime<Utc>) -> Self {
        Self {
            queued_at,
            phase: RestartPhase::Waiting,
        }
    }
}

/// In-memory service for managing queued follow-up messages.
/// One queued message per session.
#[derive(Clone)]
pub struct QueuedMessageService {
    queue: Arc<DashMap<Uuid, QueuedMessage>>,
    blocked_mcp_restarts: Arc<DashMap<Uuid, ()>>,
    // Lock restart ownership before the queue when both are needed. Neither
    // lock is held across an await.
    workspace_mcp_restarts: Arc<DashMap<Uuid, WorkspaceRestart>>,
    restart_resolution: Arc<Notify>,
}

/// Keeps an already claimed message cancellable until execution admission.
pub struct RestartAdmission<'a> {
    pub queue: &'a QueuedMessageService,
    pub message: &'a QueuedMessage,
    pub created: bool,
}

impl RestartAdmission<'_> {
    /// Linearize cancellation with the handoff to the execution start guard.
    pub fn admit(&self) -> bool {
        let Some(mut restart) = self
            .queue
            .workspace_mcp_restarts
            .get_mut(&self.message.session_id)
        else {
            // A session-only restart has no workspace gate.
            return true;
        };
        if restart.queued_at != self.message.queued_at || restart.phase != RestartPhase::Waiting {
            return false;
        }
        restart.phase = RestartPhase::Admitted;
        true
    }

    pub fn finish(self) {
        // Publish restoration before releasing ownership so cancellation
        // either marks this claim or finds the restored queue entry.
        let entry = self
            .queue
            .workspace_mcp_restarts
            .entry(self.message.session_id);
        if let Entry::Occupied(entry) = entry {
            if entry.get().queued_at == self.message.queued_at {
                if !self.created && entry.get().phase != RestartPhase::Cancelled {
                    self.queue.restore_unstarted_restart(self.message.clone());
                }
                entry.remove();
            }
        } else if !self.created {
            self.queue.restore_unstarted_restart(self.message.clone());
        }
    }
}

impl QueuedMessageService {
    pub fn new() -> Self {
        Self {
            queue: Arc::new(DashMap::new()),
            blocked_mcp_restarts: Arc::new(DashMap::new()),
            workspace_mcp_restarts: Arc::new(DashMap::new()),
            restart_resolution: Arc::new(Notify::new()),
        }
    }

    /// Queue a message for a session. Replaces any existing queued message.
    pub fn queue_message(&self, session_id: Uuid, data: DraftFollowUpData) -> QueuedMessage {
        let workspace_restart = self.is_workspace_mcp_restart(session_id);
        let replaces_unclaimed_restart = workspace_restart && self.queue.contains_key(&session_id);
        let queued = QueuedMessage {
            session_id,
            data,
            queued_at: Utc::now(),
            restart_agent: replaces_unclaimed_restart,
            restart_reservation: None,
            restart_placeholder: false,
            restored: false,
        };
        if replaces_unclaimed_restart {
            self.workspace_mcp_restarts
                .insert(session_id, WorkspaceRestart::waiting(queued.queued_at));
        }
        self.queue.insert(session_id, queued.clone());
        self.restart_resolution.notify_waiters();
        queued
    }

    /// Direct submissions must not silently replace an already accepted prompt.
    /// The explicit queue-edit endpoint retains `queue_message` replacement.
    pub fn queue_message_if_empty(&self, session_id: Uuid, data: DraftFollowUpData) -> bool {
        let Entry::Vacant(entry) = self.queue.entry(session_id) else {
            return false;
        };
        entry.insert(QueuedMessage {
            session_id,
            data,
            queued_at: Utc::now(),
            restart_agent: false,
            restart_reservation: None,
            restart_placeholder: false,
            restored: false,
        });
        self.restart_resolution.notify_waiters();
        true
    }

    pub fn reserve_mcp_restart(&self, session_id: Uuid, data: DraftFollowUpData) -> Uuid {
        let reservation = Uuid::new_v4();
        let queued_at = match self.queue.entry(session_id) {
            Entry::Occupied(mut entry) => {
                entry.get_mut().restart_reservation = Some(reservation);
                entry.get().queued_at
            }
            Entry::Vacant(entry) => {
                let queued = QueuedMessage {
                    session_id,
                    data,
                    queued_at: Utc::now(),
                    restart_agent: false,
                    restart_reservation: Some(reservation),
                    restart_placeholder: true,
                    restored: false,
                };
                let queued_at = queued.queued_at;
                entry.insert(queued);
                queued_at
            }
        };
        if self.is_mcp_restart_start_blocked(session_id) {
            self.workspace_mcp_restarts
                .insert(session_id, WorkspaceRestart::waiting(queued_at));
        }
        reservation
    }

    pub fn commit_mcp_restart(&self, session_id: Uuid, reservation: Uuid) -> Option<DateTime<Utc>> {
        let result = match self.queue.entry(session_id) {
            Entry::Occupied(mut entry) if entry.get().restart_reservation == Some(reservation) => {
                entry.get_mut().restart_agent = true;
                entry.get_mut().restart_reservation = None;
                Some(entry.get().queued_at)
            }
            _ => None,
        };
        self.restart_resolution.notify_waiters();
        result
    }

    /// A workspace restart can be the only remaining consumer when the
    /// interrupted turn never acquired an exit monitor. Use the same atomic
    /// claim as finalization, scoped to this workspace restart's message.
    pub fn take_workspace_mcp_restart(&self, session_id: Uuid) -> Option<QueuedMessage> {
        let queued_at = self.workspace_mcp_restarts.get(&session_id)?.queued_at;
        self.take_committed_mcp_restart(session_id, queued_at)
    }

    pub fn take_committed_mcp_restart(
        &self,
        session_id: Uuid,
        queued_at: DateTime<Utc>,
    ) -> Option<QueuedMessage> {
        match self.queue.entry(session_id) {
            Entry::Occupied(entry)
                if entry.get().queued_at == queued_at
                    && entry.get().restart_agent
                    && entry.get().restart_reservation.is_none() =>
            {
                Some(entry.remove())
            }
            _ => None,
        }
    }

    pub fn cancel_mcp_restart(&self, session_id: Uuid, reservation: Uuid) {
        if let Entry::Occupied(mut entry) = self.queue.entry(session_id)
            && entry.get().restart_reservation == Some(reservation)
        {
            if entry.get().restart_placeholder {
                entry.remove();
            } else {
                entry.get_mut().restart_reservation = None;
            }
        }
        self.restart_resolution.notify_waiters();
    }

    pub fn take_mcp_restart(&self, session_id: Uuid, reservation: Uuid) -> Option<QueuedMessage> {
        let result = match self.queue.entry(session_id) {
            Entry::Occupied(mut entry) if entry.get().restart_reservation == Some(reservation) => {
                entry.get_mut().restart_agent = true;
                entry.get_mut().restart_reservation = None;
                Some(entry.remove())
            }
            _ => None,
        };
        self.restart_resolution.notify_waiters();
        result
    }

    /// Restore user input only if admission failed before an execution was
    /// created. A synthetic restart request must never become a user prompt.
    fn restore_unstarted_restart(&self, mut queued: QueuedMessage) {
        if !queued.restart_placeholder
            && let Entry::Vacant(entry) = self.queue.entry(queued.session_id)
        {
            queued.restored = true;
            queued.restart_agent = false;
            entry.insert(queued);
            self.restart_resolution.notify_waiters();
        }
    }

    /// Cancel/remove a queued message for a session
    pub fn cancel_queued(&self, session_id: Uuid) -> Option<QueuedMessage> {
        let removed = self.queue.remove(&session_id).map(|(_, v)| v);
        // If cancellation won the claim there is no deferred consumer to
        // retire this marker. A different queued_at belongs to another owner.
        if let Some(message) = &removed {
            self.workspace_mcp_restarts
                .remove_if(&session_id, |_, restart| {
                    restart.queued_at == message.queued_at
                });
        }
        self.restart_resolution.notify_waiters();
        removed
    }

    pub fn supersede_mcp_restart(&self, session_id: Uuid) {
        self.revert_queued_restart(session_id, None);
    }

    /// Return true only when the continuation was still in the queue. A
    /// claimed continuation must receive cancellation through the gate.
    fn revert_queued_restart(&self, session_id: Uuid, queued_at: Option<DateTime<Utc>>) -> bool {
        if let Entry::Occupied(mut entry) = self.queue.entry(session_id)
            && queued_at.is_none_or(|at| entry.get().queued_at == at)
        {
            if entry.get().restart_placeholder {
                entry.remove();
            } else {
                entry.get_mut().restart_agent = false;
                entry.get_mut().restart_reservation = None;
                entry.get_mut().restored |= queued_at.is_some();
            }
            self.restart_resolution.notify_waiters();
            return true;
        }
        false
    }

    /// Get the queued message for a session (if any)
    pub fn get_queued(&self, session_id: Uuid) -> Option<QueuedMessage> {
        self.queue.get(&session_id).map(|r| r.clone())
    }

    /// Take (remove and return) the queued message for a session.
    /// Used by finalization flow to consume the queued message.
    pub fn take_queued(&self, session_id: Uuid) -> Option<QueuedMessage> {
        self.take_for_finalization(session_id, true)
    }

    /// Do not discard restored input when a failed/killed turn finalizes late.
    pub fn take_for_finalization(
        &self,
        session_id: Uuid,
        succeeded: bool,
    ) -> Option<QueuedMessage> {
        match self.queue.entry(session_id) {
            Entry::Occupied(entry)
                if entry.get().restart_reservation.is_none()
                    && (succeeded || entry.get().restart_agent || !entry.get().restored) =>
            {
                Some(entry.remove())
            }
            _ => None,
        }
    }

    /// Check if a session has a queued message
    pub fn has_queued(&self, session_id: Uuid) -> bool {
        self.queue.contains_key(&session_id)
    }

    pub fn has_pending_restart(&self, session_id: Uuid) -> bool {
        self.queue
            .get(&session_id)
            .is_some_and(|message| message.restart_reservation.is_some())
    }

    pub fn has_mcp_restart(&self, session_id: Uuid) -> bool {
        self.queue
            .get(&session_id)
            .is_some_and(|message| message.restart_agent || message.restart_reservation.is_some())
    }

    pub fn block_mcp_restart_start(&self, session_id: Uuid) {
        self.blocked_mcp_restarts.insert(session_id, ());
        let queued_at = self.queue.get(&session_id).map(|message| message.queued_at);
        if let Some(queued_at) = queued_at {
            self.workspace_mcp_restarts
                .insert(session_id, WorkspaceRestart::waiting(queued_at));
        }
    }

    pub fn unblock_mcp_restart_start(&self, session_id: Uuid) {
        self.blocked_mcp_restarts.remove(&session_id);
        self.restart_resolution.notify_waiters();
    }

    pub fn is_mcp_restart_start_blocked(&self, session_id: Uuid) -> bool {
        self.blocked_mcp_restarts.contains_key(&session_id)
    }

    pub fn is_workspace_mcp_restart(&self, session_id: Uuid) -> bool {
        self.workspace_mcp_restarts.contains_key(&session_id)
    }

    pub fn has_deferred_mcp_restart(&self, session_id: Uuid) -> bool {
        self.workspace_mcp_restarts.contains_key(&session_id)
            && !self.queue.contains_key(&session_id)
    }

    #[cfg(test)]
    fn finish_workspace_mcp_restart(&self, session_id: Uuid) {
        self.workspace_mcp_restarts.remove(&session_id);
    }

    pub fn cancel_workspace_mcp_restart(&self, session_id: Uuid) {
        if let Entry::Occupied(mut entry) = self.workspace_mcp_restarts.entry(session_id) {
            if self.revert_queued_restart(session_id, Some(entry.get().queued_at)) {
                entry.remove();
            } else if entry.get().phase == RestartPhase::Waiting {
                // The owner still needs to restore the input unless the user
                // cancels it before the gate opens.
                entry.get_mut().phase = RestartPhase::TeardownFailed;
            }
        }
        self.unblock_mcp_restart_start(session_id);
    }

    /// Once admitted, cancellation belongs to execution Stop.
    pub fn cancel_deferred_mcp_restart(&self, session_id: Uuid) -> Result<bool, &'static str> {
        let Some(mut restart) = self.workspace_mcp_restarts.get_mut(&session_id) else {
            return Ok(false);
        };
        if restart.phase == RestartPhase::Admitted {
            return Err("The restart has already been admitted. Stop the execution to cancel it.");
        }
        restart.phase = RestartPhase::Cancelled;
        self.restart_resolution.notify_waiters();
        Ok(true)
    }

    pub async fn wait_for_mcp_restart_start(&self, queued: &QueuedMessage) -> bool {
        let session_id = queued.session_id;
        while self.is_mcp_restart_start_blocked(session_id) {
            let notified = self.restart_resolution.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.is_mcp_restart_start_blocked(session_id) {
                break;
            }
            notified.await;
        }
        let cancelled = self
            .workspace_mcp_restarts
            .get(&session_id)
            .is_some_and(|restart| {
                restart.queued_at != queued.queued_at || restart.phase != RestartPhase::Waiting
            });
        if cancelled {
            self.finish_unstarted_restart(queued);
        }
        !cancelled
    }

    /// A finalizer may decline a claimed restart before reaching the gate
    /// (e.g. an indeterminate worker exit). It still owns the claim.
    pub fn finish_unstarted_restart(&self, queued: &QueuedMessage) {
        RestartAdmission {
            queue: self,
            message: queued,
            created: false,
        }
        .finish();
    }

    pub async fn wait_for_restart_resolution(&self, session_id: Uuid) {
        loop {
            let notified = self.restart_resolution.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.has_pending_restart(session_id) {
                return;
            }
            notified.await;
        }
    }

    /// Get queue status for frontend display
    pub fn get_status(&self, session_id: Uuid) -> QueueStatus {
        match self.get_queued(session_id) {
            Some(msg) => QueueStatus::Queued { message: msg },
            None => QueueStatus::Empty,
        }
    }
}

impl Default for QueuedMessageService {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod admission_tests {
    use executors::{executors::BaseCodingAgent, profile::ExecutorConfig};

    use super::*;

    fn data(message: &str) -> DraftFollowUpData {
        DraftFollowUpData {
            message: message.into(),
            executor_config: ExecutorConfig::new(BaseCodingAgent::ClaudeCode),
        }
    }

    #[tokio::test]
    async fn admitted_restart_rejects_queue_cancellation_and_a_failed_gate_stays_cancellable() {
        for teardown_failed in [true, false] {
            let queue = QueuedMessageService::new();
            let session = Uuid::new_v4();
            queue.queue_message(session, data("user"));
            queue.block_mcp_restart_start(session);
            let reservation = queue.reserve_mcp_restart(session, data("restart"));
            queue.commit_mcp_restart(session, reservation).unwrap();
            let claimed = queue.take_queued(session).unwrap();
            if teardown_failed {
                queue.cancel_workspace_mcp_restart(session);
                assert!(queue.cancel_deferred_mcp_restart(session).unwrap());
                assert!(!queue.wait_for_mcp_restart_start(&claimed).await);
            } else {
                queue.unblock_mcp_restart_start(session);
                let mut admission = RestartAdmission {
                    queue: &queue,
                    message: &claimed,
                    created: false,
                };
                assert!(admission.admit());
                assert!(queue.cancel_deferred_mcp_restart(session).is_err());
                admission.created = true;
                admission.finish();
            }
            assert!(!queue.has_queued(session));
            assert!(!queue.is_workspace_mcp_restart(session));
        }
    }

    #[tokio::test]
    async fn cancellation_after_the_gate_prevents_admission_and_restoration() {
        let queue = QueuedMessageService::new();
        let session = Uuid::new_v4();
        queue.queue_message(session, data("user"));
        queue.block_mcp_restart_start(session);
        let reservation = queue.reserve_mcp_restart(session, data("restart"));
        queue.commit_mcp_restart(session, reservation).unwrap();
        queue.unblock_mcp_restart_start(session);
        let claimed = queue.take_workspace_mcp_restart(session).unwrap();
        assert!(queue.wait_for_mcp_restart_start(&claimed).await);
        let admission = RestartAdmission {
            queue: &queue,
            message: &claimed,
            created: false,
        };
        assert!(queue.cancel_deferred_mcp_restart(session).unwrap());
        assert!(!admission.admit());
        admission.finish();
        assert!(!queue.has_queued(session));
        assert!(!queue.is_workspace_mcp_restart(session));
    }

    #[test]
    fn failed_teardown_does_not_cancel_a_later_restart_of_the_unclaimed_message() {
        let queue = QueuedMessageService::new();
        let session = Uuid::new_v4();
        queue.queue_message(session, data("user"));
        queue.block_mcp_restart_start(session);
        let reservation = queue.reserve_mcp_restart(session, data("restart"));
        queue.commit_mcp_restart(session, reservation).unwrap();
        queue.cancel_workspace_mcp_restart(session);
        assert!(!queue.has_mcp_restart(session));
        assert!(queue.take_for_finalization(session, false).is_none());
        let retry = queue.reserve_mcp_restart(session, data("retry"));
        let claimed = queue.take_mcp_restart(session, retry).unwrap();
        assert_eq!(claimed.data.message, "user");
        let admission = RestartAdmission {
            queue: &queue,
            message: &claimed,
            created: false,
        };
        assert!(admission.admit());
    }

    #[test]
    fn indeterminate_exit_releases_its_claim_for_retry_after_failed_teardown() {
        for teardown_first in [true, false] {
            let queue = QueuedMessageService::new();
            let session = Uuid::new_v4();
            queue.queue_message(session, data("user"));
            queue.block_mcp_restart_start(session);
            let reservation = queue.reserve_mcp_restart(session, data("restart"));
            queue.commit_mcp_restart(session, reservation).unwrap();
            let claimed = queue.take_for_finalization(session, false).unwrap();
            if teardown_first {
                queue.cancel_workspace_mcp_restart(session);
            }
            queue.finish_unstarted_restart(&claimed);
            if !teardown_first {
                queue.cancel_workspace_mcp_restart(session);
            }
            assert!(!queue.is_workspace_mcp_restart(session));
            assert!(!queue.has_mcp_restart(session));
            // A parallel setup script exits last, without a successful agent turn.
            assert!(queue.take_for_finalization(session, false).is_none());
            let retry = queue.reserve_mcp_restart(session, data("retry"));
            let message = queue.take_mcp_restart(session, retry).unwrap();
            assert_eq!(message.data.message, "user");
            let admission = RestartAdmission {
                queue: &queue,
                message: &message,
                created: false,
            };
            assert!(admission.admit());
        }
    }

    #[tokio::test]
    async fn failed_teardown_restores_claimed_input_unless_the_user_cancelled() {
        for cancelled in [true, false] {
            let queue = QueuedMessageService::new();
            let session = Uuid::new_v4();
            queue.queue_message(session, data("user"));
            queue.block_mcp_restart_start(session);
            let reservation = queue.reserve_mcp_restart(session, data("restart"));
            queue.commit_mcp_restart(session, reservation).unwrap();
            let claimed = queue.take_queued(session).unwrap();
            if cancelled {
                assert!(queue.cancel_deferred_mcp_restart(session).unwrap());
            }
            queue.cancel_workspace_mcp_restart(session);
            assert!(!queue.wait_for_mcp_restart_start(&claimed).await);
            assert!(!queue.has_mcp_restart(session));
            assert_eq!(queue.has_queued(session), !cancelled);
        }
    }

    #[test]
    fn cancelled_unclaimed_restart_releases_ownership_without_opening_the_gate() {
        let queue = QueuedMessageService::new();
        let session = Uuid::new_v4();
        queue.block_mcp_restart_start(session);
        let reservation = queue.reserve_mcp_restart(session, data("restart"));
        queue.commit_mcp_restart(session, reservation).unwrap();
        assert!(queue.cancel_deferred_mcp_restart(session).unwrap());
        queue.cancel_queued(session).unwrap();
        assert!(!queue.is_workspace_mcp_restart(session));
        assert!(!queue.has_queued(session));
        assert!(queue.is_mcp_restart_start_blocked(session));
    }

    #[test]
    fn unstarted_restart_restores_only_user_input_and_never_replaces_newer_work() {
        let queue = QueuedMessageService::new();
        let session = Uuid::new_v4();
        queue.block_mcp_restart_start(session);
        let reservation = queue.reserve_mcp_restart(session, data("restart"));
        queue.commit_mcp_restart(session, reservation).unwrap();
        let placeholder = queue.take_workspace_mcp_restart(session).unwrap();
        queue.restore_unstarted_restart(placeholder);
        assert!(!queue.has_queued(session));

        queue.queue_message(session, data("user"));
        let reservation = queue.reserve_mcp_restart(session, data("restart"));
        queue.commit_mcp_restart(session, reservation).unwrap();
        let claimed = queue.take_workspace_mcp_restart(session).unwrap();
        queue.finish_workspace_mcp_restart(session);
        queue.restore_unstarted_restart(claimed.clone());
        assert!(!queue.has_mcp_restart(session));
        assert_eq!(queue.take_queued(session).unwrap().data.message, "user");
        queue.queue_message(session, data("newer"));
        queue.restore_unstarted_restart(claimed);
        assert_eq!(queue.take_queued(session).unwrap().data.message, "newer");
    }

    #[tokio::test]
    async fn workspace_restart_claims_only_an_unconsumed_continuation() {
        let queue = QueuedMessageService::new();
        let session = Uuid::new_v4();
        queue.block_mcp_restart_start(session);
        queue.queue_message(session, data("user follow-up"));
        let reservation = queue.reserve_mcp_restart(session, data("restart"));
        assert!(queue.take_workspace_mcp_restart(session).is_none());
        queue.commit_mcp_restart(session, reservation).unwrap();
        queue.queue_message(session, data("edited follow-up"));
        queue.unblock_mcp_restart_start(session);
        let claimed = queue.take_workspace_mcp_restart(session).unwrap();
        assert_eq!(claimed.data.message, "edited follow-up");
        assert!(queue.wait_for_mcp_restart_start(&claimed).await);
        assert!(queue.take_queued(session).is_none());
        queue.finish_workspace_mcp_restart(session);

        queue.block_mcp_restart_start(session);
        let reservation = queue.reserve_mcp_restart(session, data("restart"));
        queue.commit_mcp_restart(session, reservation).unwrap();
        let claimed = queue.take_queued(session).unwrap();
        assert!(queue.take_workspace_mcp_restart(session).is_none());
        queue.cancel_deferred_mcp_restart(session).unwrap();
        queue.unblock_mcp_restart_start(session);
        assert!(!queue.wait_for_mcp_restart_start(&claimed).await);
    }

    #[test]
    fn admission_preserves_an_already_accepted_follow_up() {
        let queue = QueuedMessageService::new();
        let session = Uuid::new_v4();
        assert!(queue.queue_message_if_empty(session, data("first")));
        assert!(!queue.queue_message_if_empty(session, data("second")));
        assert_eq!(queue.take_queued(session).unwrap().data.message, "first");
        assert!(queue.queue_message_if_empty(session, data("second")));
        queue.queue_message(session, data("explicit edit"));
        assert_eq!(
            queue.take_queued(session).unwrap().data.message,
            "explicit edit"
        );
    }
}
