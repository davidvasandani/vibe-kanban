//! Transport-neutral contracts between a Vibe Kanban coordinator and worker.
//!
//! The coordinator remains authoritative for product state. These messages
//! describe worker evidence and commands; they do not grant the worker access
//! to the coordinator's database.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub const PROTOCOL_VERSION: u16 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestAuthority {
    pub protocol_version: u16,
    pub coordinator_id: Uuid,
    pub worker_node_id: Uuid,
    pub correlation_id: Uuid,
    pub issued_at: DateTime<Utc>,
    pub nonce: String,
}

pub const CODEX_ROLLOUT_MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
pub const CODEX_ROLLOUT_MAX_LINEAGE_BYTES: u64 = 128 * 1024 * 1024;
pub const CODEX_ROLLOUT_MAX_LINEAGE_FILES: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexRolloutManifestRequest {
    pub authority: RequestAuthority,
    pub operation_id: Uuid,
    pub workspace_id: Uuid,
    pub source_execution_id: Uuid,
    pub source_worker_node_id: Uuid,
    pub target_worker_node_id: Uuid,
    pub leaf_thread_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexRolloutManifest {
    pub operation_id: Uuid,
    pub workspace_id: Uuid,
    pub source_execution_id: Uuid,
    pub source_worker_node_id: Uuid,
    pub target_worker_node_id: Uuid,
    pub leaf_thread_id: Uuid,
    pub entries: Vec<CodexRolloutManifestEntry>,
    pub manifest_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexRolloutManifestEntry {
    pub thread_id: Uuid,
    pub parent_thread_id: Option<Uuid>,
    pub relative_path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexRolloutReadRequest {
    pub authority: RequestAuthority,
    pub manifest: CodexRolloutManifest,
    pub thread_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexRolloutArtifact {
    pub thread_id: Uuid,
    pub size_bytes: u64,
    pub sha256: String,
    pub data_base64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexRolloutStageRequest {
    pub authority: RequestAuthority,
    pub manifest: CodexRolloutManifest,
    pub artifact: CodexRolloutArtifact,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexRolloutStageResult {
    pub thread_id: Uuid,
    pub reused: bool,
    pub verified_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexRolloutVerifyRequest {
    pub authority: RequestAuthority,
    pub manifest: CodexRolloutManifest,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexRolloutVerification {
    pub manifest_sha256: String,
    pub verified_thread_ids: Vec<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutionQuiescenceRequest {
    pub authority: RequestAuthority,
    pub operation_id: Uuid,
    pub execution_id: Uuid,
    pub workspace_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutionQuiescenceStatus {
    pub execution_id: Uuid,
    pub operation_id: Uuid,
    pub quiesced: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkerRegistration {
    pub authority: RequestAuthority,
    pub hostname: String,
    pub worker_version: String,
    pub vibe_version: String,
    pub capabilities: WorkerCapabilities,
    pub resources: ResourceSnapshot,
    pub labels: BTreeMap<String, String>,
    pub mount: MountHealth,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct WorkerCapabilities {
    pub executor_profiles: Vec<String>,
    pub terminal: bool,
    pub preview: bool,
    pub persistent_process_adoption: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResourceSnapshot {
    pub cpu_count: u32,
    pub load_1m: f64,
    pub available_memory_bytes: u64,
    /// `MemTotal` from `/proc/meminfo`. `None` when unreadable or when an
    /// older worker omits the field: unknown, never zero, so the scheduler
    /// skips memory checks that depend on it.
    #[serde(default)]
    pub total_memory_bytes: Option<u64>,
    pub active_execution_count: u32,
    /// `full avg60` of `/proc/pressure/memory`, in percent of wall time.
    #[serde(default)]
    pub memory_pressure_full_avg60: Option<f64>,
    /// `full avg60` of `/proc/pressure/io`, in percent of wall time.
    #[serde(default)]
    pub io_pressure_full_avg60: Option<f64>,
    /// The worker refuses new dispatches until node pressure subsides.
    #[serde(default)]
    pub admission_refusing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MountHealth {
    Healthy {
        filesystem_id: String,
        probe_id: String,
    },
    Unhealthy {
        reason: MountFailureReason,
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MountFailureReason {
    Missing,
    LocalFallback,
    WrongFilesystem,
    ProbeNotVisible,
    ReadOnly,
    OwnershipMismatch,
    IoError,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkerHeartbeat {
    pub authority: RequestAuthority,
    pub resources: ResourceSnapshot,
    pub mount: MountHealth,
    pub jobs: Vec<JobSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoordinatorLease {
    pub accepted_protocol_version: u16,
    pub heartbeat_interval_seconds: u32,
    pub lease_expires_at: DateTime<Utc>,
    pub draining: bool,
    pub probe: MountProbe,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MountProbe {
    pub id: String,
    pub relative_path: String,
    pub expected_contents_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExecutionDispatch {
    /// Worktree directory name to target branch. Absent on older coordinators.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_targets: Option<BTreeMap<String, String>>,
    pub authority: RequestAuthority,
    pub execution_id: Uuid,
    pub workspace_id: Uuid,
    pub session_id: Uuid,
    pub workspace_path: String,
    pub working_directory: String,
    pub executor_profile: String,
    /// The definition of `executor_profile`, as the coordinator resolved it.
    ///
    /// `executor_profile` is only a *name*. Variants are user-defined data in
    /// the coordinator's `profiles.json`, and a worker has only the embedded
    /// defaults — so a worker sent a name it does not hold cannot run it. The
    /// coordinator is authoritative for product state, so it sends the
    /// definition rather than expecting the worker to have the same file.
    ///
    /// Optional, and absence means "resolve locally": a worker running against
    /// an older coordinator, or replaying a dispatch recorded before this
    /// field existed, keeps its previous behaviour instead of failing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor_profile_config: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_config_snapshot: Option<McpConfigSnapshot>,
    pub action: Value,
    pub environment: BTreeMap<String, String>,
    pub run_reason: String,
    pub timeout_seconds: Option<u64>,
    pub persistence: PersistencePolicy,
    pub request_digest: String,
}

pub const MAX_MCP_CONFIG_SNAPSHOT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpConfigSnapshot {
    pub executor: String,
    pub servers: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpRefreshRequest {
    pub authority: RequestAuthority,
    pub execution_id: Uuid,
    pub snapshot: McpConfigSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkerMcpRefreshStatus {
    Queued,
    Busy,
    Unsupported,
    MaterializationFailed,
    ReloadFailed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerMcpRefreshResult {
    pub status: WorkerMcpRefreshStatus,
    /// Secret-safe typed server snapshots serialized by the worker. Empty for
    /// non-success outcomes.
    pub servers: Vec<Value>,
}

impl McpConfigSnapshot {
    pub fn validate_size(&self) -> Result<(), serde_json::Error> {
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > MAX_MCP_CONFIG_SNAPSHOT_BYTES {
            return Err(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "MCP configuration snapshot exceeds 1 MiB",
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PersistencePolicy {
    Ordinary,
    Persistent,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DispatchReadiness {
    pub authority: RequestAuthority,
    pub workspace_path: String,
    pub working_directory: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DispatchAccepted {
    pub execution_id: Uuid,
    pub worker_job_id: Uuid,
    pub request_digest: String,
    pub state: JobState,
    pub last_sequence: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JobSummary {
    pub execution_id: Uuid,
    pub worker_job_id: Uuid,
    pub workspace_id: Uuid,
    pub request_digest: String,
    pub state: JobState,
    pub last_sequence: u64,
    pub terminal: Option<TerminalEvidence>,
    /// Whether this worker observed a child start. Absent in legacy records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_started: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Accepted,
    Starting,
    Running,
    Cancelling,
    Completed,
    Failed,
    Killed,
    Interrupted,
    Indeterminate,
    Quarantined,
}

impl JobState {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed
                | Self::Failed
                | Self::Killed
                | Self::Interrupted
                | Self::Indeterminate
                | Self::Quarantined
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutionEvent {
    pub execution_id: Uuid,
    pub sequence: u64,
    pub worker_timestamp: DateTime<Utc>,
    pub payload: ExecutionEventPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExecutionEventPayload {
    Accepted,
    Starting,
    Stdout { data_base64: String },
    Stderr { data_base64: String },
    Structured { json: String },
    InteractionRequested(InteractionRequest),
    InteractionAcknowledged { interaction_id: Uuid },
    Preview(PreviewTarget),
    Completed(TerminalEvidence),
    Failed(TerminalEvidence),
    Killed(TerminalEvidence),
    Interrupted(TerminalEvidence),
    Indeterminate { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventBatch {
    pub execution_id: Uuid,
    pub requested_after: u64,
    pub earliest_available: u64,
    pub latest_available: u64,
    pub replay_gap: bool,
    pub events: Vec<ExecutionEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventAcknowledgement {
    pub authority: RequestAuthority,
    pub execution_id: Uuid,
    pub highest_contiguous_sequence: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CancellationRequest {
    pub authority: RequestAuthority,
    pub execution_id: Uuid,
    pub graceful_timeout_seconds: u32,
    pub terminate_timeout_seconds: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuarantineRequest {
    pub authority: RequestAuthority,
    pub execution_id: Uuid,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CancellationStatus {
    pub execution_id: Uuid,
    pub phase: CancellationPhase,
    pub terminal: Option<TerminalEvidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CancellationPhase {
    Requested,
    Graceful,
    TerminatingProcessGroup,
    KillingProcessGroup,
    Confirmed,
    AlreadyTerminal,
    Indeterminate,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerDiffStats {
    /// Pre-scan (mtime in nanoseconds, size) stamps in worktree order.
    pub fingerprint: Vec<Option<(u64, u64)>>,
    pub files_changed: usize,
    pub lines_added: usize,
    pub lines_removed: usize,
    /// Against HEAD, independent of the comparison with the target branch.
    pub dirty_repos: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalEvidence {
    /// Complete totals only. Missing for legacy workers or failed scans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_stats: Option<WorkerDiffStats>,
    pub state: TerminalState,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub observed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TerminalState {
    Completed,
    Failed,
    Killed,
    Interrupted,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InteractionRequest {
    pub interaction_id: Uuid,
    pub kind: String,
    pub prompt: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub disconnect_policy: DisconnectPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InteractionResponse {
    pub authority: RequestAuthority,
    pub execution_id: Uuid,
    pub interaction_id: Uuid,
    pub response: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DisconnectPolicy {
    FailClosed,
    Pause,
    Timeout,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalCreateRequest {
    pub authority: RequestAuthority,
    pub workspace_id: Uuid,
    pub workspace_path: String,
    pub working_directory: String,
    pub environment: BTreeMap<String, String>,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalCreated {
    pub terminal_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalInput {
    pub authority: RequestAuthority,
    pub terminal_id: Uuid,
    pub data_base64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalResize {
    pub authority: RequestAuthority,
    pub terminal_id: Uuid,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalClose {
    pub authority: RequestAuthority,
    pub terminal_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalOutputBatch {
    pub terminal_id: Uuid,
    pub chunks_base64: Vec<String>,
    pub closed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreviewTarget {
    pub workspace_id: Uuid,
    pub worker_job_id: Uuid,
    pub port: u16,
    pub generation: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreviewHttpRequest {
    pub authority: RequestAuthority,
    pub workspace_id: Uuid,
    pub execution_id: Uuid,
    pub worker_job_id: Uuid,
    pub generation: u64,
    pub port: u16,
    pub method: String,
    pub path_and_query: String,
    pub headers: BTreeMap<String, String>,
    pub body_base64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreviewHttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body_base64: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn authority() -> RequestAuthority {
        RequestAuthority {
            protocol_version: PROTOCOL_VERSION,
            coordinator_id: Uuid::nil(),
            worker_node_id: Uuid::from_u128(1),
            correlation_id: Uuid::from_u128(2),
            issued_at: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            nonce: "one-use".into(),
        }
    }

    #[test]
    fn event_payload_round_trips_with_stable_tag() {
        let event = ExecutionEvent {
            execution_id: Uuid::from_u128(3),
            sequence: 7,
            worker_timestamp: DateTime::from_timestamp(1_700_000_001, 0).unwrap(),
            payload: ExecutionEventPayload::Stderr {
                data_base64: "ZXJyb3I=".into(),
            },
        };

        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["payload"]["type"], "stderr");
        assert_eq!(
            serde_json::from_value::<ExecutionEvent>(json).unwrap(),
            event
        );
    }

    #[test]
    fn dispatch_round_trip_preserves_authority_and_digest() {
        let dispatch = ExecutionDispatch {
            diff_targets: Some(BTreeMap::from([("repo".into(), "main".into())])),
            authority: authority(),
            execution_id: Uuid::from_u128(4),
            workspace_id: Uuid::from_u128(5),
            session_id: Uuid::from_u128(6),
            workspace_path: "/srv/vibe-kanban-shared/workspaces/w".into(),
            working_directory: "/srv/vibe-kanban-shared/workspaces/w/repo".into(),
            executor_profile: "codex".into(),
            executor_profile_config: Some(serde_json::json!({"PLAN": {"CODEX": {}}})),
            mcp_config_snapshot: None,
            action: serde_json::json!({"type": "coding_agent"}),
            environment: BTreeMap::from([("SAFE".into(), "value".into())]),
            run_reason: "coding_agent".into(),
            timeout_seconds: Some(60),
            persistence: PersistencePolicy::Ordinary,
            request_digest: "sha256:abc".into(),
        };

        let encoded = serde_json::to_vec(&dispatch).unwrap();
        let decoded: ExecutionDispatch = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded, dispatch);
    }

    /// A worker running this build must still accept a dispatch from a
    /// coordinator that predates the field, rather than refusing the whole
    /// message — the two are upgraded separately.
    #[test]
    fn a_dispatch_without_a_profile_definition_still_decodes() {
        let encoded = serde_json::json!({
            "authority": authority(),
            "execution_id": Uuid::from_u128(4),
            "workspace_id": Uuid::from_u128(5),
            "session_id": Uuid::from_u128(6),
            "workspace_path": "/srv/vibe-kanban-shared/workspaces/w",
            "working_directory": "/srv/vibe-kanban-shared/workspaces/w/repo",
            "executor_profile": "codex",
            "action": {"type": "coding_agent"},
            "environment": {},
            "run_reason": "coding_agent",
            "timeout_seconds": null,
            "persistence": "ordinary",
            "request_digest": "sha256:abc",
        });

        let decoded: ExecutionDispatch = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.executor_profile_config, None);
        assert_eq!(decoded.mcp_config_snapshot, None);
        assert_eq!(decoded.diff_targets, None);
    }

    #[test]
    fn terminal_counts_are_optional_on_the_wire() {
        let mut event: ExecutionEventPayload = serde_json::from_value(serde_json::json!({
            "type": "completed", "state": "completed", "exit_code": 0,
            "signal": null, "observed_at": "2026-12-22T12:00:00Z"
        }))
        .unwrap();
        assert!(
            serde_json::to_value(&event)
                .unwrap()
                .get("diff_stats")
                .is_none()
        );
        let ExecutionEventPayload::Completed(evidence) = &mut event else {
            panic!()
        };
        evidence.diff_stats = Some(WorkerDiffStats {
            fingerprint: vec![Some((123, 4)), None],
            files_changed: 2,
            lines_added: 3,
            lines_removed: 4,
            dirty_repos: vec!["repo".into()],
        });
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(
            serde_json::from_value::<ExecutionEventPayload>(json).unwrap(),
            event
        );
    }

    #[test]
    fn mcp_snapshot_round_trips_and_enforces_bound() {
        let snapshot = McpConfigSnapshot {
            executor: "CODEX".into(),
            servers: BTreeMap::from([(
                "firecrawl-browser".into(),
                serde_json::json!({"headers": {"Authorization": "Bearer secret"}}),
            )]),
        };
        snapshot.validate_size().unwrap();
        assert_eq!(
            serde_json::from_value::<McpConfigSnapshot>(serde_json::to_value(&snapshot).unwrap())
                .unwrap(),
            snapshot
        );

        let oversized = McpConfigSnapshot {
            executor: "CODEX".into(),
            servers: BTreeMap::from([(
                "large".into(),
                serde_json::json!({"env": {"VALUE": "x".repeat(MAX_MCP_CONFIG_SNAPSHOT_BYTES)}}),
            )]),
        };
        assert!(oversized.validate_size().is_err());
    }

    #[test]
    fn a_snapshot_from_an_older_worker_has_unknown_total_memory() {
        // Workers and coordinator deploy independently; a worker built before
        // `total_memory_bytes` existed must still register, and its total
        // must read as unknown (None), never as zero.
        let snapshot: ResourceSnapshot = serde_json::from_value(serde_json::json!({
            "cpu_count": 6,
            "load_1m": 0.5,
            "available_memory_bytes": 1024,
            "active_execution_count": 0
        }))
        .unwrap();
        assert_eq!(snapshot.total_memory_bytes, None);

        let reported = ResourceSnapshot {
            total_memory_bytes: Some(16 << 30),
            ..snapshot
        };
        let value = serde_json::to_value(&reported).unwrap();
        assert_eq!(value["total_memory_bytes"], serde_json::json!(16u64 << 30));
    }

    #[test]
    fn only_evidence_backed_states_are_terminal() {
        assert!(!JobState::Running.is_terminal());
        assert!(!JobState::Cancelling.is_terminal());
        assert!(JobState::Completed.is_terminal());
        assert!(JobState::Indeterminate.is_terminal());
    }
}
