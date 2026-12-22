use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, SystemTime},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use chrono::Utc;
use cluster_protocol::{
    DispatchAccepted, EventBatch, ExecutionDispatch, ExecutionEventPayload, JobState, JobSummary,
    McpConfigSnapshot, TerminalEvidence, TerminalState, WorkerDiffStats, WorkerMcpRefreshResult,
    WorkerMcpRefreshStatus,
};
use command_group::{AsyncCommandGroup, AsyncGroupChild};
use executors::{
    actions::{Executable, ExecutorAction, ExecutorActionType},
    env::{ExecutionEnv, RepoContext},
    executors::{BaseCodingAgent, CodingAgent, ExecutorExitResult, StandardCodingAgentExecutor},
    mcp_config::{
        CodexConfigMode, write_coding_agent_mcp_servers_to_path, write_scoped_codex_config,
    },
    mcp_refresh::McpRefreshHandle,
    profile::{ExecutorConfig, ExecutorProfile},
};
use serde::Deserialize;
use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::{Mutex, RwLock},
};
use utils::worktree_linkage::{LinkageStatus, WorktreeLinkage};
use uuid::Uuid;

use crate::{
    interaction::{InteractionBroker, WorkerApprovalService},
    job_cgroup::JobCgroupHandle,
    journal::{EventJournal, JournalError},
    path_authority::{PathAuthority, PathAuthorityError},
    pressure::{AdmissionPressure, PressureReading, PressureRefusal, PressureStatus},
    recovery::{RecoveryError, RecoveryStore},
};

const DEFAULT_JOURNAL_CAPACITY: usize = 4_096;
const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Deserialize)]
struct WorkerCommandAction {
    program: String,
    #[serde(default)]
    args: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum WorkerAction {
    Command(WorkerCommandAction),
    Executor(ExecutorAction),
}

fn executor_config_for_action(action: &WorkerAction) -> Option<&ExecutorConfig> {
    let WorkerAction::Executor(action) = action else {
        return None;
    };
    match action.typ() {
        ExecutorActionType::CodingAgentInitialRequest(request) => Some(&request.executor_config),
        ExecutorActionType::CodingAgentFollowUpRequest(request) => Some(&request.executor_config),
        ExecutorActionType::ReviewRequest(request) => Some(&request.executor_config),
        ExecutorActionType::ScriptRequest(_) => None,
    }
}

#[derive(Debug, Error)]
pub enum ExecutionError {
    #[error("execution {execution_id} was already dispatched with a different request digest")]
    DigestConflict { execution_id: Uuid },
    #[error("session {session_id} already owns live execution {execution_id}")]
    SessionBusy {
        session_id: Uuid,
        execution_id: Uuid,
    },
    #[error("execution action is invalid: {0}")]
    InvalidAction(#[from] serde_json::Error),
    #[error("execution action program must not be empty")]
    EmptyProgram,
    #[error("MCP configuration snapshot is invalid for executor {executor}")]
    InvalidMcpSnapshot { executor: String },
    #[error("failed to materialize MCP configuration for executor {executor}")]
    McpMaterialization { executor: String },
    #[error("execution {execution_id} Codex configuration: {stage}")]
    CodexConfig { execution_id: Uuid, stage: String },
    #[error("Codex MCP status is unavailable")]
    McpReload,
    #[error("working directory resolves outside its authorized workspace")]
    WorkingDirectoryOutsideWorkspace,
    #[error(transparent)]
    PathAuthority(#[from] PathAuthorityError),
    #[error(transparent)]
    Journal(#[from] JournalError),
    #[error("execution {0} was not found")]
    NotFound(Uuid),
    #[error("worker is draining for a release handoff")]
    Draining,
    #[error("{0}")]
    UnderPressure(PressureRefusal),
    #[error("workspace contains a worktree this node cannot use: {detail}")]
    WorktreeUnusable { detail: String },
    #[error("could not read workspace {path}: {source}")]
    WorkspaceRead {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Recovery(#[from] RecoveryError),
}

impl ExecutionError {
    pub(crate) fn is_transient_workspace_check(&self) -> bool {
        let source = match self {
            Self::PathAuthority(PathAuthorityError::WorkspacePathUnavailable {
                source, ..
            })
            | Self::WorkspaceRead { source, .. } => source,
            _ => return false,
        };
        matches!(
            source.kind(),
            std::io::ErrorKind::Interrupted
                | std::io::ErrorKind::WouldBlock
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::NotConnected
                | std::io::ErrorKind::StaleNetworkFileHandle
        )
    }
}

#[derive(Clone)]
pub struct ExecutionSupervisor {
    path_authority: PathAuthority,
    mcp_config_root: PathBuf,
    coordinator_url: reqwest::Url,
    #[cfg(test)]
    codex_source: Option<PathBuf>,
    #[cfg(test)]
    codex_command: Option<PathBuf>,
    jobs: Arc<RwLock<HashMap<Uuid, Arc<WorkerJob>>>>,
    journal_capacity: usize,
    recovery_store: Option<RecoveryStore>,
    admission_draining: Arc<AtomicBool>,
    admitting: Arc<AtomicU32>,
    job_cgroup: JobCgroupHandle,
    pressure: AdmissionPressure,
    /// Reap a coding-agent execution with no output this long after start.
    startup_stall: Option<Duration>,
    /// Lets tests exercise the reaper with a plain command, since a real
    /// coding agent cannot run in a unit test.
    #[cfg(test)]
    reap_commands: bool,
}

pub struct WorkerJob {
    coding_session_id: Option<Uuid>,
    spawn_pending: AtomicBool,
    execution_id: Uuid,
    worker_job_id: Uuid,
    workspace_id: Uuid,
    request_digest: String,
    state: RwLock<JobState>,
    journal: Mutex<EventJournal>,
    child: Mutex<Option<AsyncGroupChild>>,
    cancellation: Mutex<()>,
    acknowledged_sequence: Mutex<u64>,
    recovery_store: Option<RecoveryStore>,
    interactions: Arc<InteractionBroker>,
    mcp_config: Mutex<Option<PreparedMcpConfig>>,
    mcp_refresh: RwLock<Option<McpRefreshHandle>>,
    mcp_refresh_claim: Mutex<()>,
    quiesced_by: Mutex<Option<Uuid>>,
    /// Any stdout/stderr byte observed. An execution that never sets it never
    /// started its turn, which is what the startup-stall reaper acts on.
    output_seen: AtomicBool,
    /// Process-group id of the spawned child (its leader's pid), 0 before
    /// spawn. Kept after the leader is reaped so stragglers can be killed.
    leader_pid: AtomicU32,
    start_checkpoint: RwLock<Option<bool>>,
}

struct PreparedMcpConfig {
    execution_root: PathBuf,
    target_config: PathBuf,
    environment: std::collections::BTreeMap<String, String>,
    agent: CodingAgent,
}

impl Drop for PreparedMcpConfig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.execution_root);
    }
}

fn runtime_mcp_servers(
    snapshot: &McpConfigSnapshot,
    coordinator_url: &reqwest::Url,
) -> HashMap<String, serde_json::Value> {
    snapshot
        .servers
        .iter()
        .map(|(name, entry)| {
            let mut entry = entry.clone();
            if let Some(url) = entry.get("url").and_then(serde_json::Value::as_str)
                && let Some(runtime_url) = runtime_gateway_url(url, coordinator_url)
            {
                entry["url"] = serde_json::Value::String(runtime_url);
            }
            (name.clone(), entry)
        })
        .collect()
}

fn runtime_gateway_url(configured: &str, coordinator_url: &reqwest::Url) -> Option<String> {
    let configured = reqwest::Url::parse(configured).ok()?;
    if !matches!(configured.scheme(), "http" | "https")
        || !configured.host_str().is_some_and(|host| {
            host.eq_ignore_ascii_case("localhost")
                || host
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback())
        })
        || !configured.path().starts_with("/mcp-gateway/")
    {
        return None;
    }

    let mut runtime = coordinator_url.clone();
    let base_path = runtime.path().trim_end_matches('/').to_owned();
    runtime.set_path(&format!("{base_path}{}", configured.path()));
    runtime.set_query(configured.query());
    runtime.set_fragment(configured.fragment());
    Some(runtime.into())
}

fn prepare_scoped_home(
    source_home: &Path,
    scoped_home: &Path,
    target_relative: &Path,
) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fn overlay_directory(
        source: Option<&Path>,
        scoped: &Path,
        target: &Path,
    ) -> std::io::Result<()> {
        use std::os::unix::fs::symlink;

        std::fs::create_dir_all(scoped)?;
        let mut components = target.components();
        let target_name = components.next().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty config path")
        })?;
        let remainder = components.as_path();
        if let Some(source) = source {
            let backup_name = target_name
                .as_os_str()
                .to_str()
                .map(|name| format!("{name}.bak"));
            for entry in std::fs::read_dir(source)? {
                let entry = entry?;
                if entry.file_name() == target_name.as_os_str()
                    || backup_name
                        .as_deref()
                        .is_some_and(|name| entry.file_name() == name)
                {
                    continue;
                }
                symlink(entry.path(), scoped.join(entry.file_name()))?;
            }
        }
        if !remainder.as_os_str().is_empty() {
            let source_child = source.map(|source| source.join(target_name.as_os_str()));
            let source_child = source_child.as_deref().filter(|path| path.is_dir());
            overlay_directory(
                source_child,
                &scoped.join(target_name.as_os_str()),
                remainder,
            )?;
        }
        Ok(())
    }

    if target_relative.is_absolute()
        || target_relative
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "config path escapes scoped home",
        ));
    }
    let source_home = match source_home.canonicalize() {
        Ok(source_home) => Some(source_home),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    std::fs::create_dir_all(scoped_home)?;
    std::fs::set_permissions(scoped_home, std::fs::Permissions::from_mode(0o700))?;
    overlay_directory(source_home.as_deref(), scoped_home, target_relative)?;
    Ok(())
}

fn non_codex_scoped_config_layout(
    source_config: &Path,
    source_home: PathBuf,
    source_xdg: Option<PathBuf>,
    execution_root: &Path,
) -> Option<(
    PathBuf,
    PathBuf,
    PathBuf,
    std::collections::BTreeMap<String, String>,
)> {
    if let Ok(target_relative) = source_config.strip_prefix(&source_home) {
        let target_relative = target_relative.to_path_buf();
        let scoped_home = execution_root.join("home");
        let mut environment = std::collections::BTreeMap::from([(
            "HOME".into(),
            scoped_home.to_string_lossy().into_owned(),
        )]);
        if target_relative.starts_with(".config") {
            environment.insert(
                "XDG_CONFIG_HOME".into(),
                scoped_home.join(".config").to_string_lossy().into_owned(),
            );
        }
        return Some((source_home, scoped_home, target_relative, environment));
    }

    let source_xdg = source_xdg?;
    let target_relative = source_config.strip_prefix(&source_xdg).ok()?.to_path_buf();
    let scoped_xdg = execution_root.join("xdg");
    let environment = std::collections::BTreeMap::from([(
        "XDG_CONFIG_HOME".into(),
        scoped_xdg.to_string_lossy().into_owned(),
    )]);
    Some((source_xdg, scoped_xdg, target_relative, environment))
}

struct ExecutionAdmission(Arc<AtomicU32>);

impl Drop for ExecutionAdmission {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ExecutionSupervisor {
    pub async fn authorizes_session_transfer(
        &self,
        execution_id: Uuid,
        workspace_id: Uuid,
    ) -> bool {
        let Some(job) = self.job(execution_id).await else {
            return false;
        };
        job.workspace_id == workspace_id && job.state().await == JobState::Running
    }

    #[cfg(test)]
    pub fn new(path_authority: PathAuthority) -> Self {
        Self::with_journal_capacity(path_authority, DEFAULT_JOURNAL_CAPACITY)
    }

    #[cfg(test)]
    pub fn with_journal_capacity(path_authority: PathAuthority, journal_capacity: usize) -> Self {
        let mcp_config_root = std::env::temp_dir().join("vibe-kanban-worker-tests/mcp-config");
        Self {
            path_authority,
            mcp_config_root,
            coordinator_url: reqwest::Url::parse("http://127.0.0.1:3334").unwrap(),
            #[cfg(test)]
            codex_source: None,
            #[cfg(test)]
            codex_command: None,
            jobs: Arc::new(RwLock::new(HashMap::new())),
            journal_capacity,
            recovery_store: None,
            admission_draining: Arc::new(AtomicBool::new(false)),
            admitting: Arc::new(AtomicU32::new(0)),
            job_cgroup: JobCgroupHandle::disabled(),
            pressure: AdmissionPressure::with_reader(None, PressureReading::default),
            startup_stall: None,
            reap_commands: false,
        }
    }

    #[cfg(test)]
    fn with_runtime_config(
        path_authority: PathAuthority,
        mcp_config_root: PathBuf,
        coordinator_url: reqwest::Url,
    ) -> Self {
        let mut supervisor = Self::new(path_authority);
        supervisor.mcp_config_root = mcp_config_root;
        supervisor.coordinator_url = coordinator_url;
        supervisor
    }

    pub async fn with_recovery(
        path_authority: PathAuthority,
        recovery_store: RecoveryStore,
        mcp_config_root: PathBuf,
        coordinator_url: reqwest::Url,
    ) -> Result<Self, ExecutionError> {
        Self::with_recovery_and_drain(
            path_authority,
            recovery_store,
            Arc::new(AtomicBool::new(false)),
            mcp_config_root,
            coordinator_url,
        )
        .await
    }

    pub async fn with_recovery_and_drain(
        path_authority: PathAuthority,
        recovery_store: RecoveryStore,
        admission_draining: Arc<AtomicBool>,
        mcp_config_root: PathBuf,
        coordinator_url: reqwest::Url,
    ) -> Result<Self, ExecutionError> {
        let supervisor = Self {
            path_authority,
            mcp_config_root,
            coordinator_url,
            #[cfg(test)]
            codex_source: None,
            #[cfg(test)]
            codex_command: None,
            jobs: Arc::new(RwLock::new(HashMap::new())),
            journal_capacity: DEFAULT_JOURNAL_CAPACITY,
            recovery_store: Some(recovery_store.clone()),
            admission_draining,
            admitting: Arc::new(AtomicU32::new(0)),
            job_cgroup: JobCgroupHandle::disabled(),
            pressure: AdmissionPressure::with_reader(None, PressureReading::default),
            startup_stall: None,
            #[cfg(test)]
            reap_commands: false,
        };
        for mut summary in recovery_store.load().await? {
            let evidence = match summary.terminal.clone() {
                Some(evidence) if summary.state.is_terminal() => evidence,
                _ => {
                    let evidence = TerminalEvidence {
                        diff_stats: None,
                        state: TerminalState::Interrupted,
                        exit_code: None,
                        signal: None,
                        observed_at: Utc::now(),
                    };
                    summary.state = JobState::Interrupted;
                    summary.terminal = Some(evidence.clone());
                    recovery_store.save(&summary).await?;
                    evidence
                }
            };
            let journal = EventJournal::recover(&summary, DEFAULT_JOURNAL_CAPACITY, evidence)?;
            summary.last_sequence = journal.last_sequence();
            recovery_store.save(&summary).await?;
            supervisor.jobs.write().await.insert(
                summary.execution_id,
                Arc::new(WorkerJob {
                    coding_session_id: None,
                    spawn_pending: AtomicBool::new(false),
                    execution_id: summary.execution_id,
                    worker_job_id: summary.worker_job_id,
                    workspace_id: summary.workspace_id,
                    request_digest: summary.request_digest,
                    state: RwLock::new(summary.state),
                    journal: Mutex::new(journal),
                    child: Mutex::new(None),
                    cancellation: Mutex::new(()),
                    acknowledged_sequence: Mutex::new(0),
                    recovery_store: Some(recovery_store.clone()),
                    interactions: Arc::new(InteractionBroker::default()),
                    mcp_config: Mutex::new(None),
                    mcp_refresh: RwLock::new(None),
                    mcp_refresh_claim: Mutex::new(()),
                    quiesced_by: Mutex::new(None),
                    output_seen: AtomicBool::new(false),
                    leader_pid: AtomicU32::new(0),
                    start_checkpoint: RwLock::new(summary.process_started),
                }),
            );
        }
        Ok(supervisor)
    }

    /// Per-execution cgroups, pressure admission and the startup-stall reaper
    /// (constitution LVI).
    pub fn with_hardening(
        mut self,
        job_cgroup: JobCgroupHandle,
        pressure: AdmissionPressure,
        startup_stall: Option<Duration>,
    ) -> Self {
        self.job_cgroup = job_cgroup;
        self.pressure = pressure;
        self.startup_stall = startup_stall;
        self
    }

    pub fn pressure_status(&self) -> PressureStatus {
        self.pressure.status()
    }

    /// SIGKILL everything in the execution's cgroup, including descendants
    /// that left its process group. A no-op without job isolation.
    pub fn kill_execution_cgroup(&self, execution_id: Uuid) {
        self.job_cgroup.kill_execution(execution_id);
    }

    /// Accepts a dispatch exactly once per execution ID. Replays with the same
    /// digest return the existing job; a different digest is never started.
    pub(crate) async fn check_dispatch_readiness(
        &self,
        workspace_path: &str,
        working_directory: &str,
    ) -> Result<(), ExecutionError> {
        self.check_admission()?;
        let workspace_path = self
            .path_authority
            .authorize_workspace_path(workspace_path)?;
        authorize_working_directory(&workspace_path, working_directory, &self.path_authority)?;
        verify_worktrees_are_usable(&workspace_path, self.path_authority.shared_root()).await
    }

    fn check_admission(&self) -> Result<(), ExecutionError> {
        if self.admission_draining.load(Ordering::Acquire) {
            return Err(ExecutionError::Draining);
        }
        self.pressure.check().map_err(ExecutionError::UnderPressure)
    }

    pub async fn dispatch(
        &self,
        dispatch: ExecutionDispatch,
    ) -> Result<DispatchAccepted, ExecutionError> {
        let mut jobs = self.jobs.write().await;
        if let Some(existing) = jobs.get(&dispatch.execution_id) {
            if existing.request_digest != dispatch.request_digest {
                return Err(ExecutionError::DigestConflict {
                    execution_id: dispatch.execution_id,
                });
            }
            return Ok(existing.accepted().await);
        }
        self.check_admission()?;
        self.admitting.fetch_add(1, Ordering::AcqRel);
        let admission = ExecutionAdmission(self.admitting.clone());
        if self.admission_draining.load(Ordering::Acquire) {
            return Err(ExecutionError::Draining);
        }

        let workspace_path = self
            .path_authority
            .authorize_workspace_path(&dispatch.workspace_path)?;
        let mut working_directory = authorize_working_directory(
            &workspace_path,
            &dispatch.working_directory,
            &self.path_authority,
        )?;
        let repo_context_directory = working_directory.clone();
        let mut action: WorkerAction = serde_json::from_value(dispatch.action.clone())?;
        let coding_session_id = (executor_config_for_action(&action).is_some()
            || dispatch.run_reason == "codingagent")
            .then_some(dispatch.session_id);
        if let Some(session_id) = coding_session_id {
            for existing in jobs.values() {
                if existing.coding_session_id == Some(session_id)
                    && (existing.spawn_pending.load(Ordering::Acquire)
                        || existing.blocks_session_admission())
                {
                    return Err(ExecutionError::SessionBusy {
                        session_id,
                        execution_id: existing.execution_id,
                    });
                }
            }
        }
        // Resolve malformed Codex profiles before acceptance without echoing values.
        let codex_config = executor_config_for_action(&action)
            .filter(|config| config.executor == BaseCodingAgent::Codex)
            .cloned();
        let mut executor_profile: Option<ExecutorProfile> = dispatch
            .executor_profile_config
            .clone()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| {
                if codex_config.is_some() {
                    ExecutionError::CodexConfig {
                        execution_id: dispatch.execution_id,
                        stage: "profile parse failed".into(),
                    }
                } else {
                    ExecutionError::InvalidAction(error)
                }
            })?;
        let prepared_mcp = if let Some(config) = codex_config {
            let failure = |stage: &str| ExecutionError::CodexConfig {
                execution_id: dispatch.execution_id,
                stage: stage.into(),
            };
            let agent = ExecutionEnv::new(RepoContext::default(), false, String::new())
                .with_executor_profile(executor_profile.clone())
                .resolve_coding_agent(&config)
                .map_err(|_| failure("profile resolution failed"))?;
            if !matches!(agent, CodingAgent::Codex(_)) {
                return Err(failure("profile executor mismatch"));
            }
            working_directory = authorize_codex_action_directory(
                &mut action,
                &working_directory,
                &workspace_path,
                &self.path_authority,
            )?;
            let source = agent
                .default_mcp_config_path()
                .ok_or_else(|| failure("source path resolution failed"))?;
            #[cfg(test)]
            let source = self.codex_source.clone().unwrap_or(source);
            #[cfg(test)]
            let agent = {
                let mut agent = agent;
                if let (Some(command), CodingAgent::Codex(codex)) =
                    (&self.codex_command, &mut agent)
                {
                    codex.cmd.base_command_override = Some(command.to_str().unwrap().into());
                }
                agent
            };
            let prepared = self
                .prepare_codex_config(
                    dispatch.execution_id,
                    agent,
                    &source,
                    &working_directory,
                    dispatch.mcp_config_snapshot.as_ref(),
                )
                .await?;
            let (recently_used_models, disabled_models, disabled) = executor_profile
                .map(|profile| {
                    (
                        profile.recently_used_models,
                        profile.disabled_models,
                        profile.disabled,
                    )
                })
                .unwrap_or_default();
            executor_profile = Some(ExecutorProfile {
                recently_used_models,
                disabled_models,
                disabled,
                configurations: HashMap::from([(
                    config.variant.unwrap_or_else(|| "DEFAULT".into()),
                    prepared.agent.clone(),
                )]),
            });
            Some(prepared)
        } else {
            match &dispatch.mcp_config_snapshot {
                Some(snapshot) => Some(
                    self.prepare_mcp_snapshot(
                        dispatch.execution_id,
                        &action,
                        executor_profile.as_ref(),
                        snapshot,
                    )
                    .await?,
                ),
                None => None,
            }
        };
        if matches!(&action, WorkerAction::Command(action) if action.program.trim().is_empty()) {
            return Err(ExecutionError::EmptyProgram);
        }
        // Refuse before a job record exists, alongside the other admission
        // checks. A workspace whose worktrees do not resolve on this node cannot
        // be worked in, and discovering that inside an agent turn wastes the
        // turn. The worker never repairs — that authority is the coordinator's.
        verify_worktrees_are_usable(&workspace_path, self.path_authority.shared_root()).await?;

        #[cfg(test)]
        let reap_commands = self.reap_commands;
        #[cfg(not(test))]
        let reap_commands = false;
        let startup_stall = self.startup_stall.filter(|_| {
            executor_config_for_action(&action).is_some()
                || (reap_commands && matches!(action, WorkerAction::Command(_)))
        });

        let worker_job_id = Uuid::new_v4();
        let mut journal = EventJournal::new(dispatch.execution_id, self.journal_capacity)?;
        journal.append(SystemTime::now(), ExecutionEventPayload::Accepted)?;
        let job = Arc::new(WorkerJob {
            coding_session_id,
            spawn_pending: AtomicBool::new(true),
            execution_id: dispatch.execution_id,
            worker_job_id,
            workspace_id: dispatch.workspace_id,
            request_digest: dispatch.request_digest.clone(),
            state: RwLock::new(JobState::Accepted),
            journal: Mutex::new(journal),
            child: Mutex::new(None),
            cancellation: Mutex::new(()),
            acknowledged_sequence: Mutex::new(0),
            recovery_store: self.recovery_store.clone(),
            interactions: Arc::new(InteractionBroker::default()),
            mcp_config: Mutex::new(None),
            mcp_refresh: RwLock::new(None),
            mcp_refresh_claim: Mutex::new(()),
            quiesced_by: Mutex::new(None),
            output_seen: AtomicBool::new(false),
            leader_pid: AtomicU32::new(0),
            start_checkpoint: RwLock::new(None),
        });
        jobs.insert(dispatch.execution_id, job.clone());
        drop(admission);
        drop(jobs);
        // Finish publishing and starting the admitted job even if the
        // coordinator drops the HTTP response before the first checkpoint.
        let (checkpointed, checkpoint) = tokio::sync::oneshot::channel();
        let running_job = job.clone();
        let limits = JobLimits {
            diff: dispatch.diff_targets.map(|targets| TurnDiff {
                shared_root: self.path_authority.shared_root().to_owned(),
                workspace: workspace_path,
                targets,
            }),
            timeout_seconds: dispatch.timeout_seconds,
            job_cgroup: self.job_cgroup.clone(),
            startup_stall,
        };
        tokio::spawn(async move {
            // Covers cancellation while spawn is pending, even if the protocol
            // state has already become terminal. Child liveness is checked too.
            struct RunGuard(Arc<WorkerJob>);
            impl Drop for RunGuard {
                fn drop(&mut self) {
                    self.0.spawn_pending.store(false, Ordering::Release);
                }
            }
            let _guard = RunGuard(running_job.clone());
            running_job.persist().await;
            let _ = checkpointed.send(());
            run_job(
                running_job,
                action,
                (working_directory, repo_context_directory),
                dispatch.environment,
                executor_profile,
                prepared_mcp,
                limits,
            )
            .await;
        });
        let _ = checkpoint.await;
        Ok(DispatchAccepted {
            execution_id: dispatch.execution_id,
            worker_job_id,
            request_digest: dispatch.request_digest,
            state: JobState::Accepted,
            last_sequence: 1,
        })
    }

    async fn prepare_codex_config(
        &self,
        execution_id: Uuid,
        mut agent: CodingAgent,
        source_config: &Path,
        working_directory: &Path,
        snapshot: Option<&McpConfigSnapshot>,
    ) -> Result<PreparedMcpConfig, ExecutionError> {
        let failure = |stage: &str| ExecutionError::CodexConfig {
            execution_id,
            stage: stage.into(),
        };
        if let Some(snapshot) = snapshot
            && (snapshot.validate_size().is_err()
                || snapshot.executor != BaseCodingAgent::Codex.to_string())
        {
            return Err(ExecutionError::InvalidMcpSnapshot {
                executor: snapshot.executor.clone(),
            });
        }
        working_directory
            .to_str()
            .ok_or_else(|| failure("trust update failed; non-UTF-8 directory"))?;
        let execution_root = self.mcp_config_root.join(execution_id.to_string());
        let scoped_home = execution_root.join("codex");
        let home = scoped_home
            .to_str()
            .ok_or_else(|| failure("scoped-home preparation failed; non-UTF-8 path"))?
            .to_owned();
        let CodingAgent::Codex(codex) = &mut agent else {
            return Err(failure("profile executor mismatch"));
        };
        codex
            .cmd
            .env
            .get_or_insert_with(HashMap::new)
            .insert("CODEX_HOME".into(), home.clone());
        match std::fs::remove_dir_all(&execution_root) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(failure("scoped-home preparation failed")),
        }
        // Own cleanup before the first fallible overlay operation.
        let prepared = PreparedMcpConfig {
            execution_root,
            target_config: scoped_home.join("config.toml"),
            environment: BTreeMap::from([("CODEX_HOME".into(), home)]),
            agent,
        };
        let source_home = source_config
            .parent()
            .ok_or_else(|| failure("source path resolution failed"))?;
        // A fresh Codex home has no sessions directory for the overlay to link.
        // Create the persistent owner first so rollouts written by this execution
        // survive disposal of the scoped home and remain available to follow-ups.
        std::fs::create_dir_all(source_home.join("sessions"))
            .map_err(|_| failure("session storage preparation failed"))?;
        prepare_scoped_home(source_home, &scoped_home, Path::new("config.toml"))
            .map_err(|_| failure("scoped-home preparation failed"))?;
        // Reserve sqlite_home as a real execution-owned directory. The generic
        // overlay may have linked a same-named source entry: unlink only the
        // alias, never the persistent source or its database sidecars.
        let sqlite_home = scoped_home.join("sqlite");
        match std::fs::symlink_metadata(&sqlite_home) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                std::fs::remove_file(&sqlite_home)
                    .map_err(|_| failure("SQLite directory preparation failed"))?;
            }
            Ok(_) => return Err(failure("SQLite directory preparation failed")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(failure("SQLite directory preparation failed")),
        }
        std::fs::create_dir(&sqlite_home)
            .map_err(|_| failure("SQLite directory preparation failed"))?;
        std::fs::set_permissions(&sqlite_home, {
            use std::os::unix::fs::PermissionsExt;
            std::fs::Permissions::from_mode(0o700)
        })
        .map_err(|_| failure("SQLite directory preparation failed"))?;
        let servers = snapshot.map(|snapshot| runtime_mcp_servers(snapshot, &self.coordinator_url));
        write_scoped_codex_config(
            source_config,
            &prepared.target_config,
            CodexConfigMode::Initial {
                authorized_directory: working_directory,
            },
            servers.as_ref(),
        )
        .await
        .map_err(|error| failure(&error.to_string()))?;
        Ok(prepared)
    }

    async fn prepare_mcp_snapshot(
        &self,
        execution_id: Uuid,
        action: &WorkerAction,
        profile: Option<&ExecutorProfile>,
        snapshot: &McpConfigSnapshot,
    ) -> Result<PreparedMcpConfig, ExecutionError> {
        snapshot
            .validate_size()
            .map_err(|_| ExecutionError::InvalidMcpSnapshot {
                executor: snapshot.executor.clone(),
            })?;
        let config = executor_config_for_action(action).ok_or_else(|| {
            ExecutionError::InvalidMcpSnapshot {
                executor: snapshot.executor.clone(),
            }
        })?;
        if snapshot.executor != config.executor.to_string() {
            return Err(ExecutionError::InvalidMcpSnapshot {
                executor: snapshot.executor.clone(),
            });
        }
        let variant = config.variant.as_deref().unwrap_or("DEFAULT");
        let agent = profile
            .and_then(|profile| profile.get_variant(variant))
            .ok_or_else(|| ExecutionError::InvalidMcpSnapshot {
                executor: snapshot.executor.clone(),
            })?;
        let source_config =
            agent
                .default_mcp_config_path()
                .ok_or_else(|| ExecutionError::InvalidMcpSnapshot {
                    executor: snapshot.executor.clone(),
                })?;
        let execution_root = self.mcp_config_root.join(execution_id.to_string());
        let source_home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| {
            ExecutionError::InvalidMcpSnapshot {
                executor: snapshot.executor.clone(),
            }
        })?;
        let (source_home, scoped_home, target_relative, environment) =
            non_codex_scoped_config_layout(
                &source_config,
                source_home,
                std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
                &execution_root,
            )
            .ok_or_else(|| ExecutionError::InvalidMcpSnapshot {
                executor: snapshot.executor.clone(),
            })?;
        match std::fs::remove_dir_all(&execution_root) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                return Err(ExecutionError::McpMaterialization {
                    executor: snapshot.executor.clone(),
                });
            }
        }
        prepare_scoped_home(&source_home, &scoped_home, &target_relative).map_err(|_| {
            ExecutionError::McpMaterialization {
                executor: snapshot.executor.clone(),
            }
        })?;
        let target_config = scoped_home.join(&target_relative);
        let prepared = PreparedMcpConfig {
            execution_root,
            target_config,
            environment,
            agent: agent.clone(),
        };
        let servers = runtime_mcp_servers(snapshot, &self.coordinator_url);
        write_coding_agent_mcp_servers_to_path(
            agent,
            &source_config,
            &prepared.target_config,
            &servers,
        )
        .await
        .map_err(|_| ExecutionError::McpMaterialization {
            executor: snapshot.executor.clone(),
        })?;
        Ok(prepared)
    }

    pub async fn refresh_mcp(
        &self,
        execution_id: Uuid,
        snapshot: &McpConfigSnapshot,
    ) -> Result<WorkerMcpRefreshResult, ExecutionError> {
        snapshot
            .validate_size()
            .map_err(|_| ExecutionError::InvalidMcpSnapshot {
                executor: snapshot.executor.clone(),
            })?;
        let job = self
            .jobs
            .read()
            .await
            .get(&execution_id)
            .cloned()
            .ok_or(ExecutionError::NotFound(execution_id))?;
        let Ok(_claim) = job.mcp_refresh_claim.try_lock() else {
            return Ok(WorkerMcpRefreshResult {
                status: WorkerMcpRefreshStatus::Busy,
                servers: Vec::new(),
            });
        };
        if job.state().await.is_terminal() {
            return Ok(WorkerMcpRefreshResult {
                status: WorkerMcpRefreshStatus::Unsupported,
                servers: Vec::new(),
            });
        }
        if snapshot.executor != BaseCodingAgent::Codex.to_string() {
            return Err(ExecutionError::InvalidMcpSnapshot {
                executor: snapshot.executor.clone(),
            });
        }
        let (agent, target_config) = {
            let prepared = job.mcp_config.lock().await;
            let Some(prepared) = prepared.as_ref() else {
                return Ok(WorkerMcpRefreshResult {
                    status: WorkerMcpRefreshStatus::Unsupported,
                    servers: Vec::new(),
                });
            };
            (prepared.agent.clone(), prepared.target_config.clone())
        };
        let servers = runtime_mcp_servers(snapshot, &self.coordinator_url);
        let write_result = if matches!(agent, CodingAgent::Codex(_)) {
            write_scoped_codex_config(
                &target_config,
                &target_config,
                CodexConfigMode::Refresh,
                Some(&servers),
            )
            .await
            .map_err(|error| error.to_string())
        } else {
            write_coding_agent_mcp_servers_to_path(&agent, &target_config, &target_config, &servers)
                .await
                .map_err(|error| error.to_string())
        };
        if write_result.is_err() {
            return Ok(WorkerMcpRefreshResult {
                status: WorkerMcpRefreshStatus::MaterializationFailed,
                servers: Vec::new(),
            });
        }
        let Some(control) = job.mcp_refresh.read().await.clone() else {
            return Ok(WorkerMcpRefreshResult {
                status: WorkerMcpRefreshStatus::ReloadFailed,
                servers: Vec::new(),
            });
        };
        if control.0.queue_refresh().await.is_err() {
            return Ok(WorkerMcpRefreshResult {
                status: WorkerMcpRefreshStatus::ReloadFailed,
                servers: Vec::new(),
            });
        }
        Ok(WorkerMcpRefreshResult {
            status: WorkerMcpRefreshStatus::Queued,
            servers: Vec::new(),
        })
    }

    pub async fn mcp_status(
        &self,
        execution_id: Uuid,
    ) -> Result<WorkerMcpRefreshResult, ExecutionError> {
        let job = self
            .jobs
            .read()
            .await
            .get(&execution_id)
            .cloned()
            .ok_or(ExecutionError::NotFound(execution_id))?;
        let Some(control) = job.mcp_refresh.read().await.clone() else {
            return Ok(WorkerMcpRefreshResult {
                status: WorkerMcpRefreshStatus::Unsupported,
                servers: Vec::new(),
            });
        };
        let servers = control
            .0
            .list_servers()
            .await
            .map_err(|_| ExecutionError::McpReload)?
            .into_iter()
            .filter_map(|server| serde_json::to_value(server).ok())
            .collect();
        Ok(WorkerMcpRefreshResult {
            status: WorkerMcpRefreshStatus::Queued,
            servers,
        })
    }

    #[cfg(unix)]
    pub async fn set_quiesced(
        &self,
        execution_id: Uuid,
        workspace_id: Uuid,
        operation_id: Uuid,
        quiesced: bool,
    ) -> Result<(), ExecutionError> {
        let job = self
            .job(execution_id)
            .await
            .ok_or(ExecutionError::NotFound(execution_id))?;
        let state = job.state().await;
        if job.workspace_id != workspace_id
            || (quiesced && state != JobState::Running)
            || (!quiesced && state.is_terminal())
        {
            return Err(ExecutionError::NotFound(execution_id));
        }
        let mut owner = job.quiesced_by.lock().await;
        if quiesced {
            if owner
                .as_ref()
                .is_some_and(|existing| *existing != operation_id)
            {
                return Err(ExecutionError::DigestConflict { execution_id });
            }
            if owner.as_ref() == Some(&operation_id) {
                return Ok(());
            }
        } else if owner.as_ref() != Some(&operation_id) {
            return Err(ExecutionError::DigestConflict { execution_id });
        }
        let pid = {
            let mut child = job.child.lock().await;
            child.as_mut().and_then(|child| child.inner().id())
        }
        .ok_or(ExecutionError::NotFound(execution_id))?;
        let signal = if quiesced { "-STOP" } else { "-CONT" };
        let target = format!("-{pid}");
        let status = tokio::process::Command::new("kill")
            .args([signal, "--", &target])
            .status()
            .await
            .map_err(|_| ExecutionError::NotFound(execution_id))?;
        if !status.success() {
            return Err(ExecutionError::NotFound(execution_id));
        }
        *owner = quiesced.then_some(operation_id);
        drop(owner);
        if quiesced {
            // A coordinator can disappear after SIGSTOP and before its
            // compensating resume. The lease is deliberately longer than the
            // coordinator's stale-operation window, giving a retry time to
            // finish while ensuring an abandoned execution is not frozen
            // forever.
            let supervisor = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(15 * 60)).await;
                let _ = supervisor
                    .resume_quiesced(execution_id, workspace_id, operation_id)
                    .await;
            });
        }
        Ok(())
    }

    #[cfg(unix)]
    async fn resume_quiesced(
        &self,
        execution_id: Uuid,
        workspace_id: Uuid,
        operation_id: Uuid,
    ) -> Result<(), ExecutionError> {
        let job = self
            .job(execution_id)
            .await
            .ok_or(ExecutionError::NotFound(execution_id))?;
        if job.workspace_id != workspace_id || job.state().await.is_terminal() {
            return Err(ExecutionError::NotFound(execution_id));
        }
        let mut owner = job.quiesced_by.lock().await;
        if owner.as_ref() != Some(&operation_id) {
            return Err(ExecutionError::DigestConflict { execution_id });
        }
        let pid = {
            let mut child = job.child.lock().await;
            child.as_mut().and_then(|child| child.inner().id())
        }
        .ok_or(ExecutionError::NotFound(execution_id))?;
        let target = format!("-{pid}");
        let status = tokio::process::Command::new("kill")
            .args(["-CONT", "--", &target])
            .status()
            .await
            .map_err(|_| ExecutionError::NotFound(execution_id))?;
        if !status.success() {
            return Err(ExecutionError::NotFound(execution_id));
        }
        *owner = None;
        Ok(())
    }

    pub async fn events(
        &self,
        execution_id: Uuid,
        after: u64,
    ) -> Result<EventBatch, ExecutionError> {
        let job = self
            .jobs
            .read()
            .await
            .get(&execution_id)
            .cloned()
            .ok_or(ExecutionError::NotFound(execution_id))?;
        let batch = job.journal.lock().await.replay_after(after);
        Ok(batch)
    }

    pub async fn inventory(&self) -> Vec<JobSummary> {
        let jobs = self.jobs.read().await.values().cloned().collect::<Vec<_>>();
        let mut summaries = Vec::with_capacity(jobs.len());
        for job in jobs {
            summaries.push(job.summary().await);
        }
        summaries.sort_by_key(|summary| summary.execution_id);
        summaries
    }

    /// Heartbeats repeat all retained jobs. Keep the one-shot diff payload
    /// in terminal events, recovery records and explicit inventory only.
    pub(crate) async fn heartbeat_inventory(&self) -> Vec<JobSummary> {
        let mut jobs = self.inventory().await;
        for job in &mut jobs {
            if let Some(terminal) = &mut job.terminal {
                terminal.diff_stats = None;
            }
        }
        jobs
    }

    pub async fn active_execution_count(&self) -> u32 {
        let jobs = self.jobs.read().await.values().cloned().collect::<Vec<_>>();
        let mut active = 0_u32;
        for job in jobs {
            if job.is_active_for_drain().await {
                active = active.saturating_add(1);
            }
        }
        active.saturating_add(self.admitting.load(Ordering::Acquire))
    }

    pub async fn acknowledge(
        &self,
        execution_id: Uuid,
        highest_contiguous_sequence: u64,
    ) -> Result<u64, ExecutionError> {
        let job = self
            .job(execution_id)
            .await
            .ok_or(ExecutionError::NotFound(execution_id))?;
        let last = job.journal.lock().await.last_sequence();
        let mut acknowledged = job.acknowledged_sequence.lock().await;
        *acknowledged = (*acknowledged).max(highest_contiguous_sequence.min(last));
        Ok(*acknowledged)
    }

    pub async fn job(&self, execution_id: Uuid) -> Option<Arc<WorkerJob>> {
        self.jobs.read().await.get(&execution_id).cloned()
    }

    pub async fn authorizes_preview(
        &self,
        execution_id: Uuid,
        workspace_id: Uuid,
        worker_job_id: Uuid,
    ) -> bool {
        let Some(job) = self.job(execution_id).await else {
            return false;
        };
        job.workspace_id == workspace_id
            && job.worker_job_id == worker_job_id
            && !job.state().await.is_terminal()
    }

    pub async fn quarantine(&self, execution_id: Uuid) -> Result<JobSummary, ExecutionError> {
        let job = self
            .job(execution_id)
            .await
            .ok_or(ExecutionError::NotFound(execution_id))?;
        *job.state.write().await = JobState::Quarantined;
        job.persist().await;
        Ok(job.summary().await)
    }

    pub async fn respond_interaction(
        &self,
        execution_id: Uuid,
        interaction_id: Uuid,
        outcome: utils::approvals::ApprovalOutcome,
    ) -> Result<bool, ExecutionError> {
        let job = self
            .job(execution_id)
            .await
            .ok_or(ExecutionError::NotFound(execution_id))?;
        let responded = job.interactions.respond(interaction_id, outcome).await;
        if responded {
            job.emit(ExecutionEventPayload::InteractionAcknowledged { interaction_id })
                .await;
        }
        Ok(responded)
    }
}

impl WorkerJob {
    // Called while dispatch owns the jobs map. Never wait on a child being
    // killed/reaped: uncertain liveness must reject only this session.
    fn blocks_session_admission(&self) -> bool {
        let Ok(state) = self.state.try_read() else {
            return true;
        };
        if !state.is_terminal() {
            return true;
        }
        let Ok(mut child) = self.child.try_lock() else {
            return true;
        };
        match child.as_mut() {
            Some(child) => !matches!(child.try_wait(), Ok(Some(_))),
            None => false,
        }
    }

    async fn is_active_for_drain(&self) -> bool {
        if !self.state.read().await.is_terminal() {
            return true;
        }

        // Quarantine is a terminal protocol state, but reconciliation may put a
        // still-running process there without cancelling it. Fail closed when
        // process liveness cannot be observed so release activation never kills
        // work merely because its coordinator record was quarantined.
        let mut child = self.child.lock().await;
        match child.as_mut() {
            Some(child) => !matches!(child.try_wait(), Ok(Some(_))),
            None => false,
        }
    }

    async fn accepted(&self) -> DispatchAccepted {
        DispatchAccepted {
            execution_id: self.execution_id,
            worker_job_id: self.worker_job_id,
            request_digest: self.request_digest.clone(),
            state: self.state.read().await.clone(),
            last_sequence: self.journal.lock().await.last_sequence(),
        }
    }

    async fn summary(&self) -> JobSummary {
        let journal = self.journal.lock().await;
        JobSummary {
            execution_id: self.execution_id,
            worker_job_id: self.worker_job_id,
            workspace_id: self.workspace_id,
            request_digest: self.request_digest.clone(),
            state: self.state.read().await.clone(),
            last_sequence: journal.last_sequence(),
            terminal: journal.terminal_evidence().cloned(),
            process_started: *self.start_checkpoint.read().await,
        }
    }

    async fn persist(&self) {
        if let Some(store) = &self.recovery_store
            && let Err(error) = store.save(&self.summary().await).await
        {
            tracing::error!(execution_id = %self.execution_id, "Failed to persist worker job: {error}");
        }
    }

    pub async fn child(&self) -> tokio::sync::MutexGuard<'_, Option<AsyncGroupChild>> {
        self.child.lock().await
    }

    pub(crate) async fn cancellation_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.cancellation.lock().await
    }

    pub(crate) async fn state(&self) -> JobState {
        self.state.read().await.clone()
    }

    pub(crate) async fn terminal_evidence(&self) -> Option<TerminalEvidence> {
        self.journal.lock().await.terminal_evidence().cloned()
    }

    pub(crate) async fn transition(&self, state: JobState, payload: ExecutionEventPayload) {
        let appended = self
            .journal
            .lock()
            .await
            .append(SystemTime::now(), payload)
            .is_ok();
        if appended {
            *self.state.write().await = state;
            self.persist().await;
        }
    }

    /// SIGKILL whatever is left of the process group once its leader has
    /// exited. A member that ignores SIGINT (a shell's background job) would
    /// otherwise outlive a cancellation confirmed by the leader's exit.
    pub(crate) fn kill_group_remainder(&self) {
        let pgid = self.leader_pid.load(Ordering::Acquire);
        #[cfg(unix)]
        if let Ok(pgid) = libc::pid_t::try_from(pgid)
            && pgid > 1
        {
            // SAFETY: killpg only sends a signal; ESRCH (no such group) is
            // the expected outcome when nothing is left.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
        #[cfg(not(unix))]
        let _ = pgid;
    }

    pub(crate) async fn emit(&self, payload: ExecutionEventPayload) {
        let _ = self.journal.lock().await.append(SystemTime::now(), payload);
    }
}

async fn run_job(
    job: Arc<WorkerJob>,
    action: WorkerAction,
    directories: (PathBuf, PathBuf),
    mut environment: std::collections::BTreeMap<String, String>,
    executor_profile: Option<ExecutorProfile>,
    prepared_mcp: Option<PreparedMcpConfig>,
    limits: JobLimits,
) {
    let (working_directory, repo_context_directory) = directories;
    set_state(&job, JobState::Starting, ExecutionEventPayload::Starting).await;
    // Armed before the spawn, so a spawn that never returns is covered too.
    if let Some(window) = limits.startup_stall {
        tokio::spawn(reap_if_silent(
            job.clone(),
            window,
            limits.job_cgroup.clone(),
        ));
    }
    prepend_workspace_gobin_to_path(&mut environment);
    set_agent_path(&mut environment);
    if let Some(prepared) = &prepared_mcp {
        environment.extend(prepared.environment.clone());
    }
    *job.mcp_config.lock().await = prepared_mcp;
    let spawned = match action {
        WorkerAction::Command(action) => {
            let mut command = Command::new(action.program);
            command
                .args(action.args)
                .current_dir(&working_directory)
                .envs(&environment)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            utils::command_ext::place_in_spawn_cgroup(&mut command);
            command
                .group_spawn()
                .map(|child| (child, None, None))
                .map_err(|error| error.to_string())
        }
        WorkerAction::Executor(action) => {
            // Admission already proved this workspace is enumerable and its
            // worktrees usable, so an error here is a race, not a state worth
            // failing the spawn over.
            let repo_names = discover_repo_names(&repo_context_directory)
                .await
                .unwrap_or_default();
            let mut env = ExecutionEnv::new(
                RepoContext::new(repo_context_directory, repo_names),
                false,
                String::new(),
            )
            // The worker holds only the embedded default profiles, so a
            // user-defined variant is resolvable here only because the
            // coordinator sent its definition.
            .with_executor_profile(executor_profile);
            env.vars.extend(environment);
            action
                .spawn(
                    &working_directory,
                    WorkerApprovalService::new(job.clone(), job.interactions.clone()),
                    &env,
                )
                .await
                .map(|mut spawned| {
                    (
                        spawned.child,
                        spawned.exit_signal.take(),
                        spawned.mcp_refresh.take(),
                    )
                })
                .map_err(|error| error.to_string())
        }
    };
    let (mut child, mut exit_signal, mcp_refresh) = match spawned {
        Ok(spawned) => spawned,
        Err(error) => {
            *job.start_checkpoint.write().await = Some(false);
            finish_failed(&job, None, format!("failed to start process: {error}")).await;
            return;
        }
    };
    let stdout = child.inner().stdout.take();
    let stderr = child.inner().stderr.take();
    let leader_pid = child.id();
    {
        // Serialized with cancellation and the reaper: a job they already
        // ended must not be revived by a spawn that returned late.
        let _cancellation = job.cancellation_guard().await;
        *job.start_checkpoint.write().await = Some(true);
        if job.state().await.is_terminal() {
            tracing::warn!(
                execution_id = %job.execution_id,
                "spawn returned after the execution ended; killing the late child"
            );
            let _ = child.kill().await;
            job.persist().await;
            return;
        }
        *job.child.lock().await = Some(child);
        job.leader_pid
            .store(leader_pid.unwrap_or_default(), Ordering::Release);
        *job.state.write().await = JobState::Running;
        job.spawn_pending.store(false, Ordering::Release);
    }
    job.persist().await;
    let _execution_cgroup = leader_pid.map(|pid| {
        limits.job_cgroup.register_execution(job.execution_id, pid);
        ExecutionCgroup {
            handle: limits.job_cgroup.clone(),
            execution_id: job.execution_id,
        }
    });

    if let Some(signal) = mcp_refresh {
        let job = job.clone();
        tokio::spawn(async move {
            if let Ok(handle) = signal.await {
                *job.mcp_refresh.write().await = Some(handle);
            }
        });
    }

    let mut stdout_task =
        stdout.map(|stdout| tokio::spawn(stream_output(job.clone(), stdout, false)));
    let mut stderr_task =
        stderr.map(|stderr| tokio::spawn(stream_output(job.clone(), stderr, true)));

    let deadline = limits
        .timeout_seconds
        .map(|seconds| tokio::time::Instant::now() + Duration::from_secs(seconds));
    loop {
        // Once this iteration observes exit, keep cancellation and the
        // startup reaper out until the journal owns the outcome, including
        // while output drains and the optional diff runs.
        let cancellation = job.cancellation_guard().await;
        if let Some(signal) = exit_signal.as_mut() {
            match signal.try_recv() {
                Ok(result) => {
                    stop_child(&job).await;
                    await_output_tasks(stdout_task.take(), stderr_task.take()).await;
                    finish_executor_result(&job, result, limits.diff).await;
                    return;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    stop_child(&job).await;
                    await_output_tasks(stdout_task.take(), stderr_task.take()).await;
                    if job.state().await == JobState::Cancelling {
                        finish_executor_result(&job, ExecutorExitResult::Success, None).await;
                    } else {
                        finish_failed(
                            &job,
                            None,
                            "executor completion channel closed without terminal evidence".into(),
                        )
                        .await;
                    }
                    return;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
            }
        }
        let status = {
            let mut child = job.child.lock().await;
            match child
                .as_mut()
                .expect("running job must own child")
                .try_wait()
            {
                Ok(status) => status,
                Err(error) => {
                    finish_failed(&job, None, format!("failed to observe process: {error}")).await;
                    return;
                }
            }
        };
        if let Some(status) = status {
            await_output_tasks(stdout_task.take(), stderr_task.take()).await;
            finish_status(&job, status, limits.diff).await;
            return;
        }
        if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
            if let Some(child) = job.child.lock().await.as_mut() {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
            await_output_tasks(stdout_task.take(), stderr_task.take()).await;
            finish_failed(&job, None, "execution timeout elapsed".into()).await;
            return;
        }
        drop(cancellation);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

struct JobLimits {
    diff: Option<TurnDiff>,
    timeout_seconds: Option<u64>,
    job_cgroup: JobCgroupHandle,
    /// `Some` only for executions the startup-stall reaper watches.
    startup_stall: Option<Duration>,
}

/// Stops per-execution placement when `run_job` returns; the cgroup is
/// removed by the sweeper once its last process has exited.
struct ExecutionCgroup {
    handle: JobCgroupHandle,
    execution_id: Uuid,
}

impl Drop for ExecutionCgroup {
    fn drop(&mut self) {
        self.handle.release_execution(self.execution_id);
    }
}

/// Reap an execution that has written nothing `window` after it started.
///
/// On think3 an agent blocked in D-state during startup under node-wide I/O
/// starvation and stayed `Running` with no output for hours, holding its
/// session. The worker owns the evidence here: no output was ever observed,
/// and SIGKILL is sent to the group and the execution cgroup. A process with
/// SIGKILL pending never runs user code again, even while it waits out its
/// I/O, so the turn is reported `Failed`. Drain accounting keeps counting the
/// process until it actually exits. Executions that produced output are never
/// reaped for being quiet, and neither is one a session transfer has stopped.
async fn reap_if_silent(job: Arc<WorkerJob>, window: Duration, job_cgroup: JobCgroupHandle) {
    let mut spawn_reported = false;
    let _cancellation = loop {
        tokio::time::sleep(window).await;
        let cancellation = job.cancellation_guard().await;
        if job.state().await.is_terminal() || job.output_seen.load(Ordering::Acquire) {
            return;
        }
        // The spawn itself has not returned. Its future cannot be dropped
        // safely (an executor may already own a process group it would leak)
        // and no process is ours to kill yet, so nothing terminal is
        // published: the job stays owned and active, with a visible
        // diagnostic, and is reaped once the spawn hands over its child.
        if job.child.lock().await.is_none() {
            if !spawn_reported {
                spawn_reported = true;
                job.emit(ExecutionEventPayload::Structured {
                    json: serde_json::json!({
                        "worker_error": format!(
                            "agent start has not returned after {window:?}; the node may be under memory or IO pressure. The execution stays owned until the start resolves"
                        )
                    })
                    .to_string(),
                })
                .await;
            }
            continue;
        }
        // A session transfer stopped the process on purpose; its silence is
        // not a stall. Check again one window later.
        if job.quiesced_by.lock().await.is_none() {
            break cancellation;
        }
    };
    tracing::warn!(
        execution_id = %job.execution_id,
        window = ?window,
        "execution produced no output since it started; reaping"
    );
    if let Some(child) = job.child.lock().await.as_mut() {
        let _ = child.start_kill();
    }
    job_cgroup.kill_execution(job.execution_id);
    finish_failed(&job, None, startup_stall_reason(window)).await;
}

fn startup_stall_reason(window: Duration) -> String {
    format!(
        "agent produced no output within {window:?} of starting; reaped by the worker (the node may be under memory or IO pressure)"
    )
}

async fn stop_child(job: &WorkerJob) {
    if let Some(child) = job.child.lock().await.as_mut() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

/// Give the agent this worker's PATH plus the app-managed CLI tools, and the
/// same value as `VK_AGENT_PATH` so a login shell (Codex runs `bash -lc`) can
/// restore it after the host profile replaces PATH.
fn set_agent_path(environment: &mut BTreeMap<String, String>) {
    let inherited = environment
        .get("PATH")
        .map(std::ffi::OsString::from)
        .unwrap_or_else(|| std::env::var_os("PATH").unwrap_or_default());
    let path = utils::shell::agent_path(&inherited)
        .to_string_lossy()
        .into_owned();
    environment.insert("PATH".into(), path);
    // GitHub owner routing uses this worker's own shim directory; the
    // coordinator sends only the resolved tokens and owner manifest. It
    // prepends to PATH, so record the agent PATH only after it.
    utils::github_auth::apply_github_routing(environment);
    utils::shell::sync_agent_path(environment);
}

fn prepend_workspace_gobin_to_path(environment: &mut BTreeMap<String, String>) {
    let Some(gobin) = environment.get("GOBIN").cloned() else {
        return;
    };
    let inherited = environment
        .get("PATH")
        .map(std::ffi::OsString::from)
        .unwrap_or_else(|| std::env::var_os("PATH").unwrap_or_default());
    if let Ok(path) = std::env::join_paths(
        std::iter::once(PathBuf::from(gobin)).chain(std::env::split_paths(&inherited)),
    ) {
        environment.insert("PATH".into(), path.to_string_lossy().into_owned());
    }
}

/// Repository directories inside a workspace.
///
/// Returns `Err` when the workspace cannot be enumerated, rather than an empty
/// list. The difference matters: an empty list means "this workspace has no
/// repositories", a failed read means "this node could not tell" — and on a
/// network mount the second is routine. Collapsing them would let a preflight
/// that walks this list conclude there is nothing to check and admit work into a
/// workspace it never inspected.
async fn discover_repo_names(workspace: &Path) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    let mut entries = tokio::fs::read_dir(workspace).await?;
    while let Some(entry) = entries.next_entry().await? {
        // Only directories can be repositories. Test this *before* joining
        // `.git`: on a regular file — and a workspace root routinely holds
        // `CLAUDE.md`, `AGENTS.md` and copied attachments — `<file>/.git`
        // stats as `NotADirectory`, an error rather than "absent", which would
        // otherwise fail enumeration and take every dispatch down with it.
        if !entry.file_type().await?.is_dir() {
            continue;
        }
        let path = entry.path();
        if std::fs::exists(path.join(".git"))?
            && let Some(name) = entry.file_name().to_str()
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// Refuse a dispatch whose workspace holds a worktree this node cannot use.
///
/// The worker deliberately cannot fix anything here — worktree administration
/// belongs to the coordinator — but it is the only participant that can tell
/// whether a worktree resolves *on this node*, which is the question that
/// actually matters. Refusing costs a dispatch; accepting costs an agent turn,
/// because the failure surfaces as `fatal: not a git repository` several tool
/// calls in.
async fn verify_worktrees_are_usable(
    workspace_path: &Path,
    shared_root: &Path,
) -> Result<(), ExecutionError> {
    let repo_names = discover_repo_names(workspace_path)
        .await
        .map_err(|source| ExecutionError::WorkspaceRead {
            path: workspace_path.to_owned(),
            source,
        })?;

    let mut unusable = Vec::new();
    for name in repo_names {
        // A `.recovered-<epoch>` sibling is a copy the coordinator moved aside
        // to preserve work; its registration is deliberately gone. It is
        // evidence of a past rescue, not a workspace the agent is meant to use,
        // and refusing dispatch over one would strand the workspace forever.
        if name.contains(".recovered-") {
            continue;
        }
        let repo_path = workspace_path.join(&name);
        match WorktreeLinkage::probe(&repo_path, shared_root) {
            // `OwnRepository` is a repository someone put in the workspace, not
            // a managed worktree; it is not this check's business.
            LinkageStatus::Portable { .. } | LinkageStatus::OwnRepository => {}
            other => unusable.push(format!("{name}: {}", other.describe())),
        }
    }

    if unusable.is_empty() {
        Ok(())
    } else {
        Err(ExecutionError::WorktreeUnusable {
            detail: unusable.join("; "),
        })
    }
}

async fn await_output_tasks(
    stdout: Option<tokio::task::JoinHandle<()>>,
    stderr: Option<tokio::task::JoinHandle<()>>,
) {
    await_output_tasks_with_timeout(stdout, stderr, OUTPUT_DRAIN_TIMEOUT).await;
}

async fn await_output_tasks_with_timeout(
    mut stdout: Option<tokio::task::JoinHandle<()>>,
    mut stderr: Option<tokio::task::JoinHandle<()>>,
    timeout: Duration,
) {
    let drain = async {
        if let Some(stdout) = stdout.as_mut() {
            let _ = stdout.await;
        }
        if let Some(stderr) = stderr.as_mut() {
            let _ = stderr.await;
        }
    };
    if tokio::time::timeout(timeout, drain).await.is_err() {
        if let Some(stdout) = stdout {
            stdout.abort();
        }
        if let Some(stderr) = stderr {
            stderr.abort();
        }
    }
}

async fn stream_output(job: Arc<WorkerJob>, mut reader: impl AsyncRead + Unpin, stderr: bool) {
    let mut buffer = vec![0_u8; 8 * 1024];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => return,
            Ok(size) => {
                job.output_seen.store(true, Ordering::Release);
                let data_base64 = BASE64_STANDARD.encode(&buffer[..size]);
                let payload = if stderr {
                    ExecutionEventPayload::Stderr { data_base64 }
                } else {
                    ExecutionEventPayload::Stdout { data_base64 }
                };
                let _ = job.journal.lock().await.append(SystemTime::now(), payload);
            }
            Err(error) => {
                let payload = ExecutionEventPayload::Structured {
                    json: serde_json::json!({"stream_error": error.to_string()}).to_string(),
                };
                let _ = job.journal.lock().await.append(SystemTime::now(), payload);
                return;
            }
        }
    }
}

async fn set_state(job: &WorkerJob, state: JobState, payload: ExecutionEventPayload) {
    job.transition(state, payload).await;
}

#[derive(Deserialize, serde::Serialize)]
struct TurnDiff {
    shared_root: PathBuf,
    workspace: PathBuf,
    targets: BTreeMap<String, String>,
}

/// Private worker subprocess mode. Blocking libgit2 reads cannot be
/// cancelled by dropping a future, so isolate the entire scan.
pub fn run_turn_diff() -> anyhow::Result<()> {
    let (diff, budget): (TurnDiff, Duration) = serde_json::from_reader(std::io::stdin().lock())?;
    let deadline = std::time::Instant::now() + budget.min(TurnDiff::BUDGET);
    serde_json::to_writer(std::io::stdout().lock(), &diff.scan(deadline))?;
    Ok(())
}

impl TurnDiff {
    const BUDGET: Duration = Duration::from_secs(15);

    async fn compute(self) -> Option<WorkerDiffStats> {
        static SCAN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let deadline = std::time::Instant::now() + Self::BUDGET;
        tokio::time::timeout(Self::BUDGET, async move {
            let _permit = SCAN.acquire().await.ok()?;
            self.isolated_scan(deadline).await
        })
        .await
        .ok()?
    }

    #[cfg(not(test))]
    async fn isolated_scan(self, deadline: std::time::Instant) -> Option<WorkerDiffStats> {
        use tokio::io::AsyncWriteExt;
        let mut child = Command::new(std::env::current_exe().ok()?)
            .arg("--worker-turn-diff")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        // Give Git's own process-group timeouts a head start over the
        // outer timeout, which can also terminate a wedged libgit2 read.
        let remaining = deadline
            .checked_duration_since(std::time::Instant::now())?
            .checked_sub(Duration::from_secs(1))?;
        let request = serde_json::to_vec(&(self, remaining)).ok()?;
        child.stdin.take()?.write_all(&request).await.ok()?;
        let output = child.wait_with_output().await.ok()?;
        if !output.status.success() {
            return None;
        }
        serde_json::from_slice(&output.stdout).ok()?
    }

    // The unit test executable is a Rust test harness, not the worker binary.
    #[cfg(test)]
    async fn isolated_scan(self, deadline: std::time::Instant) -> Option<WorkerDiffStats> {
        tokio::task::spawn_blocking(move || self.scan(deadline))
            .await
            .ok()?
    }

    fn worktree(&self, name: &str, deadline: std::time::Instant) -> Option<PathBuf> {
        // Admission predates the agent's writes. Recheck both the directory
        // and its Git registration, including the admin directory itself.
        if Path::new(name).file_name()? != std::ffi::OsStr::new(name) {
            return None;
        }
        let path = self.workspace.join(name);
        let dot_git = path.join(".git");
        let kind = dot_git.symlink_metadata().ok()?.file_type();
        if git::GitCli::has_stuck_command(&path)
            || path.canonicalize().ok()? != path
            || !(kind.is_file() || kind.is_dir())
        {
            return None;
        }
        let (admin, common) = git::workspace_fingerprint::resolve_git_dirs(&path)?;
        let authorized = match WorktreeLinkage::probe(&path, &self.shared_root) {
            LinkageStatus::OwnRepository if !std::fs::exists(dot_git.join("commondir")).ok()? => {
                Some(path)
            }
            LinkageStatus::Portable { common_dir } => {
                let admin = admin.canonicalize().ok()?;
                (admin.parent()? == common_dir.join("worktrees")).then_some(path)
            }
            _ => None,
        }?;
        // Check before opening the repository through libgit2. Git pointers
        // and config can have been replaced by special files during the turn.
        if !admin.join("HEAD").symlink_metadata().ok()?.is_file()
            || !common.join("config").symlink_metadata().ok()?.is_file()
            || std::fs::exists(admin.join("config.worktree")).ok()?
        {
            return None;
        }
        // Repository config is shared but includes and excludes can refer to
        // node-local files. Leave such workspaces to the coordinator. Ask for
        // names only, without following includes or reading their contents.
        let keys = git::GitCli::new()
            .git_within(
                &authorized,
                [
                    "config",
                    "--local",
                    "--no-includes",
                    "--name-only",
                    "--list",
                ],
                None,
                deadline.checked_duration_since(std::time::Instant::now())?,
            )
            .ok()?;
        if keys.lines().any(|key| {
            key == "core.excludesfile"
                || key == "core.attributesfile"
                || key == "include.path"
                || key.starts_with("includeif.")
        }) {
            return None;
        }
        // core.worktree can redirect a repository even with a valid .git.
        let root = git::GitCli::new()
            .git_within(
                &authorized,
                ["rev-parse", "--show-toplevel"],
                None,
                deadline.checked_duration_since(std::time::Instant::now())?,
            )
            .ok()?;
        (Path::new(root.trim_end_matches(['\r', '\n']))
            .canonicalize()
            .ok()?
            == authorized)
            .then_some(authorized)
    }

    fn scan(self, deadline: std::time::Instant) -> Option<WorkerDiffStats> {
        use git::workspace_fingerprint::{RepoProbe, compute_for_worker};
        let git = git::GitService::new();
        let probes = self
            .targets
            .iter()
            .map(|(name, target)| {
                Some(RepoProbe {
                    worktree: self.worktree(name, deadline)?,
                    target_branch: target.clone(),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let mut stats = WorkerDiffStats {
            fingerprint: compute_for_worker(&probes)?.0,
            files_changed: 0,
            lines_added: 0,
            lines_removed: 0,
            dirty_repos: Vec::new(),
        };
        for ((name, target), probe) in self.targets.into_iter().zip(probes) {
            let path = probe.worktree;
            let base = git.get_diff_base_commit(&path, &target).ok()?;
            let dirty = git
                .visit_diffs(&path, &base, None, Some(deadline), |diff| {
                    stats.files_changed += 1;
                    stats.lines_added += diff.additions.unwrap_or_default();
                    stats.lines_removed += diff.deletions.unwrap_or_default();
                })
                .ok()?;
            if dirty {
                stats.dirty_repos.push(name);
            }
        }
        Some(stats)
    }
}

async fn finish_status(job: &WorkerJob, status: ExitStatus, diff: Option<TurnDiff>) {
    let terminal_state = if job.state().await == JobState::Cancelling {
        TerminalState::Killed
    } else if status.success() {
        TerminalState::Completed
    } else {
        TerminalState::Failed
    };
    let evidence = terminal_evidence(terminal_state, status.code(), signal(&status));
    finish_exit(job, evidence, diff).await;
}

async fn finish_executor_result(
    job: &WorkerJob,
    result: ExecutorExitResult,
    diff: Option<TurnDiff>,
) {
    let terminal_state = executor_terminal_state(&job.state().await, result);
    let exit_code = match terminal_state {
        TerminalState::Completed => Some(0),
        TerminalState::Failed => Some(1),
        _ => None,
    };
    let evidence = terminal_evidence(terminal_state, exit_code, None);
    finish_exit(job, evidence, diff).await;
}

async fn finish_exit(job: &WorkerJob, mut evidence: TerminalEvidence, diff: Option<TurnDiff>) {
    if let Some(diff) = diff
        && matches!(
            evidence.state,
            TerminalState::Completed | TerminalState::Failed
        )
        && !job.state().await.is_terminal()
    {
        // Recovery replays the retained outcome at the next sequence.
        // Checkpoint it before optional work without publishing a second
        // terminal event or changing live inventory while the scan runs.
        let can_scan = if let Some(store) = &job.recovery_store {
            let mut checkpoint = job.summary().await;
            checkpoint.state = match evidence.state {
                TerminalState::Completed => JobState::Completed,
                TerminalState::Failed => JobState::Failed,
                _ => unreachable!("only ordinary exits request stats"),
            };
            checkpoint.terminal = Some(evidence.clone());
            store.save(&checkpoint).await.inspect_err(|error| {
                tracing::error!(execution_id = %job.execution_id, %error, "Could not checkpoint worker exit");
            }).is_ok()
        } else {
            true
        };
        if can_scan {
            evidence.diff_stats = diff.compute().await;
        }
        if evidence.diff_stats.is_none() {
            tracing::debug!(execution_id = %job.execution_id, "Worker diff unavailable, using coordinator fallback");
        }
    }
    // Serialize terminal cleanup with publication/reload for this execution.
    let _claim = job.mcp_refresh_claim.lock().await;
    let (state, payload) = match evidence.state {
        TerminalState::Completed => (
            JobState::Completed,
            ExecutionEventPayload::Completed(evidence),
        ),
        TerminalState::Killed => (JobState::Killed, ExecutionEventPayload::Killed(evidence)),
        _ => (JobState::Failed, ExecutionEventPayload::Failed(evidence)),
    };
    set_state(job, state, payload).await;
    *job.mcp_refresh.write().await = None;
    *job.mcp_config.lock().await = None;
}

fn executor_terminal_state(current: &JobState, result: ExecutorExitResult) -> TerminalState {
    if *current == JobState::Cancelling {
        TerminalState::Killed
    } else {
        match result {
            ExecutorExitResult::Success => TerminalState::Completed,
            ExecutorExitResult::Failure => TerminalState::Failed,
        }
    }
}

async fn finish_failed(job: &WorkerJob, exit_code: Option<i32>, reason: String) {
    // Serialize terminal cleanup with publication/reload for this execution.
    let _claim = job.mcp_refresh_claim.lock().await;
    let _ = job.journal.lock().await.append(
        SystemTime::now(),
        ExecutionEventPayload::Structured {
            json: serde_json::json!({"worker_error": reason}).to_string(),
        },
    );
    let evidence = terminal_evidence(TerminalState::Failed, exit_code, None);
    set_state(
        job,
        JobState::Failed,
        ExecutionEventPayload::Failed(evidence),
    )
    .await;
    *job.mcp_refresh.write().await = None;
    *job.mcp_config.lock().await = None;
}

fn terminal_evidence(
    state: TerminalState,
    exit_code: Option<i32>,
    signal: Option<i32>,
) -> TerminalEvidence {
    TerminalEvidence {
        diff_stats: None,
        state,
        exit_code,
        signal,
        observed_at: Utc::now(),
    }
}

fn authorize_codex_action_directory(
    action: &mut WorkerAction,
    base: &Path,
    workspace: &Path,
    authority: &PathAuthority,
) -> Result<PathBuf, ExecutionError> {
    let WorkerAction::Executor(action) = action else {
        unreachable!("Codex action")
    };
    let (effective, offset) = match &mut action.typ {
        ExecutorActionType::CodingAgentInitialRequest(request) => {
            (request.effective_dir(base), &mut request.working_dir)
        }
        ExecutorActionType::CodingAgentFollowUpRequest(request) => {
            (request.effective_dir(base), &mut request.working_dir)
        }
        ExecutorActionType::ReviewRequest(request) => {
            (request.effective_dir(base), &mut request.working_dir)
        }
        ExecutorActionType::ScriptRequest(_) => unreachable!("Codex action"),
    };
    let canonical = authority.authorize_workspace_path(&effective)?;
    if !canonical.starts_with(workspace) {
        return Err(ExecutionError::WorkingDirectoryOutsideWorkspace);
    }
    *offset = None;
    Ok(canonical)
}

fn authorize_working_directory(
    workspace_path: &Path,
    requested: &str,
    authority: &PathAuthority,
) -> Result<PathBuf, ExecutionError> {
    let requested = Path::new(requested);
    let candidate = if requested.is_absolute() {
        requested.to_owned()
    } else {
        workspace_path.join(requested)
    };
    let canonical = authority.authorize_workspace_path(candidate)?;
    if !canonical.starts_with(workspace_path) {
        return Err(ExecutionError::WorkingDirectoryOutsideWorkspace);
    }
    Ok(canonical)
}

#[cfg(unix)]
fn signal(status: &ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn signal(_status: &ExitStatus) -> Option<i32> {
    None
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        fs,
        sync::atomic::{AtomicUsize, Ordering as AtomicOrdering},
    };

    use async_trait::async_trait;
    use cluster_protocol::{PROTOCOL_VERSION, PersistencePolicy, RequestAuthority};
    use executors::mcp_refresh::{
        McpRefreshControl, McpRefreshErrorCategory, McpServerRefreshSnapshot,
        McpServerRefreshStatus,
    };
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn coding_session_admission_rejects_duplicate_but_preserves_replay_and_other_sessions() {
        let (_temp, supervisor, workspace) = fixture();
        let mut first = dispatch(&workspace, "initial", "sleep 60");
        first.run_reason = "codingagent".into();
        first.timeout_seconds = Some(60);
        let accepted = supervisor.dispatch(first.clone()).await.unwrap();
        let replay = supervisor.dispatch(first.clone()).await.unwrap();
        assert_eq!(accepted.worker_job_id, replay.worker_job_id);
        let mut second = first.clone();
        second.execution_id = Uuid::new_v4();
        second.request_digest = "follow-up".into();
        assert!(matches!(
            supervisor.dispatch(second.clone()).await,
            Err(ExecutionError::SessionBusy { .. })
        ));
        // An unrelated session can run on this worker.
        let mut unrelated = second.clone();
        unrelated.execution_id = Uuid::new_v4();
        unrelated.session_id = Uuid::new_v4();
        unrelated.action = json!({"program":"/bin/sh","args":["-c","exit 0"]});
        supervisor.dispatch(unrelated.clone()).await.unwrap();
        wait_terminal(&supervisor, unrelated.execution_id).await;
        let job = supervisor
            .jobs
            .read()
            .await
            .get(&first.execution_id)
            .unwrap()
            .clone();
        // A terminal protocol state alone must not free a still-live child.
        for _ in 0..100 {
            if job.child.lock().await.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(job.child.lock().await.is_some());
        *job.state.write().await = JobState::Failed;
        assert!(matches!(
            supervisor.dispatch(second.clone()).await,
            Err(ExecutionError::SessionBusy { .. })
        ));
        // A stuck reap must not hold up unrelated worker operations.
        let child_guard = job.child.lock().await;
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), supervisor.dispatch(second.clone()))
                .await
                .unwrap(),
            Err(ExecutionError::SessionBusy { .. })
        ));
        let mut third = unrelated.clone();
        third.execution_id = Uuid::new_v4();
        third.session_id = Uuid::new_v4();
        tokio::time::timeout(Duration::from_secs(1), supervisor.dispatch(third.clone()))
            .await
            .unwrap()
            .unwrap();
        drop(child_guard);
        wait_terminal(&supervisor, third.execution_id).await;
        stop_child(&job).await;
        // Pending spawn also owns the session, even after cancellation.
        job.spawn_pending.store(true, Ordering::Release);
        assert!(matches!(
            supervisor.dispatch(second.clone()).await,
            Err(ExecutionError::SessionBusy { .. })
        ));
        job.spawn_pending.store(false, Ordering::Release);
        second.action = json!({"program":"/bin/sh","args":["-c","exit 0"]});
        supervisor.dispatch(second.clone()).await.unwrap();
        wait_terminal(&supervisor, second.execution_id).await;
    }

    fn codex_request(workspace: &Path, kind: &str, offset: &str) -> ExecutionDispatch {
        let mut request = dispatch(workspace, "codex-fixture", "unused");
        request.action = json!({"typ": {
            "type": kind, "prompt": "fixture-context", "session_id": "fixture-session",
            "executor_config": {"executor": "CODEX"}, "working_dir": offset
        }, "next_action": null});
        request
    }

    // The real Codex spawn path invokes this harmless child via its test binary.
    #[tokio::test]
    async fn codex_fake_child() {
        let Ok(marker) = std::env::var("F558_MARKER") else {
            return;
        };
        let home = PathBuf::from(std::env::var("CODEX_HOME").unwrap());
        assert_eq!(home, PathBuf::from(std::env::var("EXPECTED_HOME").unwrap()));
        let agent: CodingAgent = serde_json::from_value(json!({"CODEX": {}})).unwrap();
        let config = executors::mcp_config::read_agent_config(
            &home.join("config.toml"),
            &agent.get_mcp_config(),
        )
        .await
        .unwrap();
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            config["projects"],
            json!({cwd.to_str().unwrap(): {"trust_level": "trusted"}})
        );
        let expected: Vec<String> = std::env::var("EXPECTED_SERVERS")
            .unwrap()
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        assert_eq!(
            config["mcp_servers"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            expected
        );
        let mut marker = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(marker)
            .unwrap();
        std::io::Write::write_all(&mut marker, cwd.to_str().unwrap().as_bytes()).unwrap();
    }

    #[tokio::test]
    async fn codex_launch_matrix_reads_trust_at_actual_child_boundary() {
        // Deployments deliberately ignore profile command overrides. Isolate
        // this fixture process so it can never invoke the deployed vendor CLI.
        if std::env::var_os("VIBE_CODEX_COMMAND").is_some() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "execution::tests::codex_launch_matrix_reads_trust_at_actual_child_boundary",
                    "--nocapture",
                ])
                .env_remove("VIBE_CODEX_COMMAND")
                .output()
                .await
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        for kind in [
            "CodingAgentInitialRequest",
            "CodingAgentFollowUpRequest",
            "ReviewRequest",
        ] {
            for snapshot_kind in ["absent", "empty", "present"] {
                let local_profile = false;
                let (temp, mut supervisor, workspace) = fixture();
                let repo = workspace.join("repo");
                fs::create_dir(&repo).unwrap();
                let source = temp.path().join("source/config.toml");
                fs::create_dir(source.parent().unwrap()).unwrap();
                let original = "model = 'keep'\n[mcp_servers.original]\ncommand = 'unused'\n";
                fs::write(&source, original).unwrap();
                supervisor.codex_source = Some(source.clone());
                let marker = temp.path().join("started");
                let fake = temp.path().join("fake-codex");
                fs::write(
                    &fake,
                    "#!/bin/sh\n\
                     test \"$CODEX_HOME\" = \"$EXPECTED_HOME\" || exit 41\n\
                     grep -F \"[projects.\\\"$PWD\\\"]\" \"$CODEX_HOME/config.toml\" >/dev/null || exit 42\n\
                     grep -F 'trust_level = \"trusted\"' \"$CODEX_HOME/config.toml\" >/dev/null || exit 43\n\
                     printf %s \"$PWD\" > \"$F558_MARKER\"\n",
                )
                .unwrap();
                fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
                let mut request = codex_request(
                    &workspace,
                    kind,
                    repo.file_name().unwrap().to_str().unwrap(),
                );
                let profile = json!({"DEFAULT": {"CODEX": {"base_command_override": fake,
                    "env": {"CODEX_HOME": "/wrong/profile"}}}});
                if local_profile {
                    supervisor.codex_command = Some(fake.clone());
                } else {
                    request.executor_profile_config = Some(profile.clone());
                }
                let expected = match snapshot_kind {
                    "absent" => "original",
                    "empty" => "",
                    _ => "replacement",
                };
                if snapshot_kind != "absent" {
                    request.mcp_config_snapshot = Some(McpConfigSnapshot {
                        executor: "CODEX".into(),
                        servers: if snapshot_kind == "empty" {
                            BTreeMap::new()
                        } else {
                            BTreeMap::from([("replacement".into(), json!({"command": "unused"}))])
                        },
                    });
                }
                let execution_root = supervisor
                    .mcp_config_root
                    .join(request.execution_id.to_string());
                request.environment = BTreeMap::from([
                    ("CODEX_HOME".into(), "/wrong/dispatch".into()),
                    (
                        "EXPECTED_HOME".into(),
                        execution_root.join("codex").to_str().unwrap().into(),
                    ),
                    ("EXPECTED_SERVERS".into(), expected.into()),
                    ("F558_MARKER".into(), marker.to_str().unwrap().into()),
                ]);
                let id = request.execution_id;
                let first = supervisor.dispatch(request.clone()).await.unwrap();
                let replay = supervisor.dispatch(request.clone()).await.unwrap();
                assert_eq!(first.worker_job_id, replay.worker_job_id);
                let mut conflict = request;
                conflict.request_digest = "changed-snapshot-and-action".into();
                conflict.action["typ"]["working_dir"] = json!(".");
                conflict.mcp_config_snapshot = Some(McpConfigSnapshot {
                    executor: "CODEX".into(),
                    servers: BTreeMap::new(),
                });
                assert!(matches!(
                    supervisor.dispatch(conflict).await,
                    Err(ExecutionError::DigestConflict { .. })
                ));
                wait_terminal(&supervisor, id).await;
                assert!(
                    marker.exists(),
                    "{kind}/{snapshot_kind}/local={local_profile}: {:?}",
                    supervisor.events(id, 0).await.unwrap()
                );
                assert_eq!(fs::read_to_string(&marker).unwrap(), repo.to_str().unwrap());
                assert_eq!(fs::read_to_string(source).unwrap(), original);
                assert_eq!(
                    profile["DEFAULT"]["CODEX"]["env"]["CODEX_HOME"],
                    "/wrong/profile"
                );
                assert!(!execution_root.exists());
            }
        }
    }

    #[tokio::test]
    async fn codex_offsets_and_failures_reject_before_acceptance() {
        use std::os::unix::fs::symlink;
        for kind in [
            "CodingAgentInitialRequest",
            "CodingAgentFollowUpRequest",
            "ReviewRequest",
        ] {
            let (temp, mut supervisor, workspace) = fixture();
            let source = temp.path().join("source/config.toml");
            fs::create_dir(source.parent().unwrap()).unwrap();
            supervisor.codex_source = Some(source.clone());
            let sibling = workspace.parent().unwrap().join("sibling");
            fs::create_dir(&sibling).unwrap();
            symlink(&sibling, workspace.join("escape")).unwrap();
            fs::create_dir(workspace.join("repo")).unwrap();
            symlink(workspace.join("repo"), workspace.join("alias")).unwrap();
            for offset in [".", "repo/../repo", "alias"] {
                let request = codex_request(&workspace, kind, offset);
                let mut action: WorkerAction = serde_json::from_value(request.action).unwrap();
                let directory = authorize_codex_action_directory(
                    &mut action,
                    &workspace,
                    &workspace,
                    &supervisor.path_authority,
                )
                .unwrap();
                assert_eq!(
                    directory,
                    if offset == "." {
                        workspace.clone()
                    } else {
                        workspace.join("repo")
                    }
                );
                let WorkerAction::Executor(action) = action else {
                    unreachable!()
                };
                let value = serde_json::to_value(action).unwrap();
                assert!(value["typ"]["working_dir"].is_null());
                assert_eq!(value["typ"]["prompt"], "fixture-context");
            }
            for offset in ["../sibling", "escape"] {
                let request = codex_request(&workspace, kind, offset);
                let id = request.execution_id;
                assert!(supervisor.dispatch(request).await.is_err());
                assert!(supervisor.job(id).await.is_none());
                assert!(!supervisor.mcp_config_root.join(id.to_string()).exists());
            }
            for content in ["secret = 'SENTINEL", "projects = 'SENTINEL'"] {
                fs::write(&source, content).unwrap();
                let request = codex_request(&workspace, kind, "repo");
                let id = request.execution_id;
                let error = supervisor.dispatch(request).await.unwrap_err();
                assert!(matches!(error, ExecutionError::CodexConfig { .. }));
                assert!(!error.to_string().contains("SENTINEL"));
                assert!(supervisor.job(id).await.is_none());
                assert!(!supervisor.mcp_config_root.join(id.to_string()).exists());
            }
        }
    }

    #[tokio::test]
    async fn codex_sqlite_directory_is_private_while_rollouts_survive_cleanup() {
        use std::os::unix::fs::PermissionsExt;
        let (temp, supervisor, workspace) = fixture();
        let source_home = temp.path().join("source");
        fs::create_dir_all(source_home.join("sqlite")).unwrap();
        fs::write(source_home.join("sqlite/state.sqlite"), "shared-index").unwrap();
        fs::write(source_home.join("auth.json"), "auth-fixture").unwrap();
        let source = source_home.join("config.toml");
        fs::write(&source, "sqlite_home = '/persistent/global'\n").unwrap();
        let agent: CodingAgent = serde_json::from_value(json!({"CODEX": {}})).unwrap();
        let mut homes = Vec::new();
        for _ in 0..2 {
            homes.push(
                supervisor
                    .prepare_codex_config(Uuid::new_v4(), agent.clone(), &source, &workspace, None)
                    .await
                    .unwrap(),
            );
        }
        let first_home = homes[0].target_config.parent().unwrap().to_path_buf();
        for prepared in &homes {
            let home = prepared.target_config.parent().unwrap();
            let sqlite = home.join("sqlite");
            assert!(
                !fs::symlink_metadata(&sqlite)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(
                fs::metadata(&sqlite).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert!(!sqlite.join("state.sqlite").exists());
            fs::write(sqlite.join("state.sqlite"), "private-index").unwrap();
            fs::write(sqlite.join("state.sqlite-wal"), "private-wal").unwrap();
            assert_eq!(
                fs::read_to_string(home.join("auth.json")).unwrap(),
                "auth-fixture"
            );
        }
        fs::write(
            first_home.join("sessions/rollout.jsonl"),
            "persistent-rollout",
        )
        .unwrap();
        drop(homes);
        assert!(!first_home.exists());
        assert_eq!(
            fs::read_to_string(source_home.join("sessions/rollout.jsonl")).unwrap(),
            "persistent-rollout"
        );
        assert_eq!(
            fs::read_to_string(source_home.join("sqlite/state.sqlite")).unwrap(),
            "shared-index"
        );
        assert!(!source_home.join("sqlite/state.sqlite-wal").exists());
        assert_eq!(
            fs::read_to_string(source).unwrap(),
            "sqlite_home = '/persistent/global'\n"
        );
    }

    #[tokio::test]
    async fn codex_scoped_homes_are_private_and_failure_cleanup_is_owned() {
        use std::os::unix::{ffi::OsStringExt, fs::PermissionsExt};
        let (temp, supervisor, workspace) = fixture();
        let source = temp.path().join("source/config.toml");
        let agent: CodingAgent = serde_json::from_value(json!({"CODEX": {}})).unwrap();
        // Missing source and absent snapshot are valid, including the selected root.
        let first = supervisor
            .prepare_codex_config(Uuid::new_v4(), agent.clone(), &source, &workspace, None)
            .await
            .unwrap();
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "").unwrap();
        let repo = workspace.join("repo");
        fs::create_dir(&repo).unwrap();
        let second = supervisor
            .prepare_codex_config(Uuid::new_v4(), agent.clone(), &source, &repo, None)
            .await
            .unwrap();
        for (prepared, expected, absent) in
            [(&first, &workspace, &repo), (&second, &repo, &workspace)]
        {
            // Parse via the executor's native reader, retaining exact keys.
            let config = fs::read_to_string(&prepared.target_config).unwrap();
            assert!(config.contains(expected.to_str().unwrap()));
            if expected == &repo {
                assert!(!config.contains(&format!("projects.\"{}\"]", absent.display())));
            }
            assert!(
                !fs::symlink_metadata(&prepared.target_config)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(
                fs::metadata(prepared.target_config.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert!(
                fs::symlink_metadata(prepared.target_config.parent().unwrap().join("sessions"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
        fs::write(
            second
                .target_config
                .parent()
                .unwrap()
                .join("sessions/rollout.jsonl"),
            "persistent-session",
        )
        .unwrap();
        let second_root = second.execution_root.clone();
        drop(second);
        assert!(!second_root.exists());
        assert_eq!(
            fs::read_to_string(source.parent().unwrap().join("sessions/rollout.jsonl")).unwrap(),
            "persistent-session"
        );
        fs::remove_file(source.parent().unwrap().join("sessions/rollout.jsonl")).unwrap();
        fs::remove_dir(source.parent().unwrap().join("sessions")).unwrap();
        assert!(first.target_config.exists());
        for stage in ["read", "preparation", "serialization", "write"] {
            let id = Uuid::new_v4();
            let mut snapshot = None;
            let staged = source
                .parent()
                .unwrap()
                .join(format!(".config.toml.{}.tmp", std::process::id()));
            match stage {
                "read" => {
                    fs::remove_file(&source).unwrap();
                    fs::create_dir(&source).unwrap();
                }
                "preparation" => {
                    fs::remove_dir_all(source.parent().unwrap()).unwrap();
                    fs::write(source.parent().unwrap(), "SENTINEL").unwrap();
                }
                "serialization" => {
                    fs::remove_file(source.parent().unwrap()).unwrap();
                    fs::create_dir(source.parent().unwrap()).unwrap();
                    fs::write(&source, "").unwrap();
                    snapshot = Some(McpConfigSnapshot {
                        executor: "CODEX".into(),
                        servers: BTreeMap::from([("invalid".into(), json!(null))]),
                    });
                }
                "write" => {
                    fs::create_dir(&staged).unwrap();
                }
                _ => unreachable!(),
            }
            let result = supervisor
                .prepare_codex_config(id, agent.clone(), &source, &repo, snapshot.as_ref())
                .await;
            let error = match result {
                Err(error) => error,
                Ok(_) => panic!("expected {stage} failure"),
            };
            assert!(!error.to_string().contains("SENTINEL"));
            assert!(!supervisor.mcp_config_root.join(id.to_string()).exists());
            assert!(first.target_config.exists());
        }
        let invalid = PathBuf::from(std::ffi::OsString::from_vec(b"/invalid/\xff".to_vec()));
        assert!(
            supervisor
                .prepare_codex_config(Uuid::new_v4(), agent.clone(), &source, &invalid, None)
                .await
                .is_err()
        );
        let mut invalid_supervisor = supervisor.clone();
        invalid_supervisor.mcp_config_root = invalid;
        assert!(
            invalid_supervisor
                .prepare_codex_config(Uuid::new_v4(), agent, &source, &repo, None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn codex_invalid_profile_and_snapshot_fail_before_writes() {
        let (_temp, supervisor, workspace) = fixture();
        for case in ["unknown", "mismatch", "snapshot"] {
            let mut request = codex_request(&workspace, "CodingAgentInitialRequest", ".");
            match case {
                "unknown" => {
                    request.action["typ"]["executor_config"]["variant"] =
                        json!("MISSING_F558_VARIANT")
                }
                "mismatch" => {
                    request.executor_profile_config = Some(json!({"DEFAULT": {"CLAUDE_CODE": {}}}))
                }
                "snapshot" => {
                    request.mcp_config_snapshot = Some(McpConfigSnapshot {
                        executor: "CLAUDE_CODE".into(),
                        servers: BTreeMap::new(),
                    })
                }
                _ => unreachable!(),
            }
            let id = request.execution_id;
            assert!(supervisor.dispatch(request).await.is_err());
            assert!(supervisor.job(id).await.is_none());
            assert!(!supervisor.mcp_config_root.join(id.to_string()).exists());
        }
    }

    #[test]
    fn dispatched_gobin_is_prepended_to_worker_path() {
        let mut environment = BTreeMap::from([
            (
                "GOBIN".into(),
                "/shared/workspace/.vibe-kanban/go/bin".into(),
            ),
            ("PATH".into(), "/worker/nix/bin:/usr/bin".into()),
        ]);

        prepend_workspace_gobin_to_path(&mut environment);

        let paths: Vec<_> =
            std::env::split_paths(std::ffi::OsStr::new(&environment["PATH"])).collect();
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/shared/workspace/.vibe-kanban/go/bin"),
                PathBuf::from("/worker/nix/bin"),
                PathBuf::from("/usr/bin"),
            ]
        );
    }

    #[test]
    fn executor_signal_maps_to_terminal_state_without_os_exit() {
        assert_eq!(
            executor_terminal_state(&JobState::Running, ExecutorExitResult::Success),
            TerminalState::Completed
        );
        assert_eq!(
            executor_terminal_state(&JobState::Running, ExecutorExitResult::Failure),
            TerminalState::Failed
        );
        assert_eq!(
            executor_terminal_state(&JobState::Cancelling, ExecutorExitResult::Success),
            TerminalState::Killed
        );
    }

    #[tokio::test]
    async fn output_drain_does_not_wait_forever_for_inherited_pipe() {
        let pending = tokio::spawn(std::future::pending());

        tokio::time::timeout(
            Duration::from_millis(100),
            await_output_tasks_with_timeout(Some(pending), None, Duration::from_millis(10)),
        )
        .await
        .expect("a retained output pipe must be abandoned after the drain deadline");
    }

    fn fixture() -> (TempDir, ExecutionSupervisor, PathBuf) {
        let temp = TempDir::new().unwrap();
        let shared = temp.path().join("shared");
        let workspace = shared.join("workspaces").join(Uuid::new_v4().to_string());
        fs::create_dir_all(&workspace).unwrap();
        let authority = PathAuthority::new(&shared).unwrap();
        let supervisor = ExecutionSupervisor::with_runtime_config(
            authority,
            temp.path().join("worker-state/mcp-config"),
            reqwest::Url::parse("http://coordinator.internal:3334/base").unwrap(),
        );
        (temp, supervisor, workspace)
    }

    fn dispatch(workspace: &Path, digest: &str, script: &str) -> ExecutionDispatch {
        let execution_id = Uuid::new_v4();
        ExecutionDispatch {
            diff_targets: None,
            authority: RequestAuthority {
                protocol_version: PROTOCOL_VERSION,
                coordinator_id: Uuid::new_v4(),
                worker_node_id: Uuid::new_v4(),
                correlation_id: Uuid::new_v4(),
                issued_at: Utc::now(),
                nonce: Uuid::new_v4().to_string(),
            },
            execution_id,
            workspace_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            workspace_path: workspace.to_string_lossy().into_owned(),
            working_directory: ".".into(),
            executor_profile: "fixture".into(),
            executor_profile_config: None,
            mcp_config_snapshot: None,
            action: json!({"program": "/bin/sh", "args": ["-c", script]}),
            environment: BTreeMap::new(),
            run_reason: "test".into(),
            timeout_seconds: Some(5),
            persistence: PersistencePolicy::Ordinary,
            request_digest: digest.into(),
        }
    }

    async fn wait_terminal(supervisor: &ExecutionSupervisor, execution_id: Uuid) -> JobSummary {
        for _ in 0..200 {
            let summary = supervisor
                .inventory()
                .await
                .into_iter()
                .find(|summary| summary.execution_id == execution_id)
                .unwrap();
            if summary.state.is_terminal() {
                return summary;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("execution did not finish");
    }

    #[derive(Default)]
    struct RefreshFixture {
        queued: AtomicUsize,
        gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    }

    #[async_trait]
    impl McpRefreshControl for RefreshFixture {
        async fn queue_refresh(&self) -> Result<(), McpRefreshErrorCategory> {
            self.queued.fetch_add(1, AtomicOrdering::SeqCst);
            if let Some((entered, release)) = &self.gate {
                entered.notify_one();
                release.notified().await;
            }
            Ok(())
        }

        async fn list_servers(
            &self,
        ) -> Result<Vec<McpServerRefreshSnapshot>, McpRefreshErrorCategory> {
            Ok(vec![McpServerRefreshSnapshot {
                server_id: "snapshot-b".into(),
                status: McpServerRefreshStatus::Ready,
                tool_count: Some(1),
                tool_names: Some(vec!["snapshot-b-tool".into()]),
                tool_schema_fingerprint: Some("snapshot-b-schema".into()),
                resource_count: Some(0),
                prompt_count: Some(0),
                restart_occurred: Some(true),
                discovery_attempts: 1,
                observed_errors: Vec::new(),
                first_observed_at: None,
                last_observed_at: None,
                terminal_at: None,
                error: None,
            }])
        }
    }

    #[test]
    fn runtime_gateway_urls_use_the_worker_coordinator_authority() {
        let coordinator = reqwest::Url::parse("http://coordinator.internal:3334/base/").unwrap();
        let snapshot = McpConfigSnapshot {
            executor: BaseCodingAgent::Codex.to_string(),
            servers: BTreeMap::from([
                (
                    "ipv4".into(),
                    json!({
                        "url": "http://127.0.0.1:3334/mcp-gateway/connection-a",
                        "http_headers": {"Authorization": "Bearer fixture-capability"}
                    }),
                ),
                (
                    "ipv6".into(),
                    json!({"url": "http://[::1]:3334/mcp-gateway/connection-b"}),
                ),
                (
                    "direct".into(),
                    json!({"url": "https://mcp.example.test/mcp"}),
                ),
            ]),
        };

        let servers = runtime_mcp_servers(&snapshot, &coordinator);
        assert_eq!(
            servers["ipv4"]["url"],
            "http://coordinator.internal:3334/base/mcp-gateway/connection-a"
        );
        assert_eq!(
            servers["ipv4"]["http_headers"]["Authorization"],
            "Bearer fixture-capability"
        );
        assert_eq!(
            servers["ipv6"]["url"],
            "http://coordinator.internal:3334/base/mcp-gateway/connection-b"
        );
        assert_eq!(servers["direct"]["url"], "https://mcp.example.test/mcp");
    }

    #[test]
    fn gateway_adapter_preserves_non_loopback_and_unrecognized_urls() {
        let coordinator = reqwest::Url::parse("https://coordinator.example.test").unwrap();
        for configured in [
            "https://mcp.example.test/mcp-gateway/connection",
            "http://127.0.0.1:3334/not-the-gateway",
            "not a URL",
        ] {
            assert_eq!(runtime_gateway_url(configured, &coordinator), None);
        }
    }

    #[test]
    fn execution_scoped_mcp_roots_are_uuid_isolated_under_worker_state() {
        let (temp, supervisor, _workspace) = fixture();
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let expected_root = temp.path().join("worker-state/mcp-config");

        assert_eq!(supervisor.mcp_config_root, expected_root);
        assert_ne!(
            supervisor.mcp_config_root.join(first.to_string()),
            supervisor.mcp_config_root.join(second.to_string())
        );
        assert!(
            !supervisor
                .mcp_config_root
                .starts_with(std::env::temp_dir().join("vibe-kanban"))
        );
    }

    #[tokio::test]
    async fn refresh_replaces_only_scoped_mcp_snapshot_and_preserves_live_job() {
        let (_temp, supervisor, _workspace) = fixture();
        let execution_id = Uuid::new_v4();
        let scoped_home = std::env::temp_dir()
            .join("vibe-kanban-worker-refresh-test")
            .join(execution_id.to_string())
            .join("codex");
        fs::create_dir_all(&scoped_home).unwrap();
        fs::write(
            scoped_home.join("config.toml"),
            "model = 'preserved'\ntime = 1979-05-27T07:32:00Z\n[projects.'/exact/repo']\ntrust_level = 'trusted'\n[mcp_servers.snapshot-a]\ncommand = 'old'\n",
        )
        .unwrap();
        fs::write(scoped_home.join("history.jsonl"), "conversation-state").unwrap();
        let control = Arc::new(RefreshFixture::default());
        let agent: CodingAgent = serde_json::from_value(json!({"CODEX": {}})).unwrap();
        let job = Arc::new(WorkerJob {
            coding_session_id: None,
            spawn_pending: AtomicBool::new(false),
            execution_id,
            worker_job_id: Uuid::new_v4(),
            workspace_id: Uuid::new_v4(),
            request_digest: "refresh-fixture".into(),
            state: RwLock::new(JobState::Running),
            journal: Mutex::new(EventJournal::new(execution_id, 16).unwrap()),
            child: Mutex::new(None),
            cancellation: Mutex::new(()),
            acknowledged_sequence: Mutex::new(0),
            recovery_store: None,
            interactions: Arc::new(InteractionBroker::default()),
            mcp_config: Mutex::new(Some(PreparedMcpConfig {
                execution_root: scoped_home.parent().unwrap().to_path_buf(),
                target_config: scoped_home.join("config.toml"),
                environment: std::collections::BTreeMap::from([(
                    "CODEX_HOME".into(),
                    scoped_home.to_string_lossy().into_owned(),
                )]),
                agent,
            })),
            mcp_refresh: RwLock::new(Some(McpRefreshHandle(control.clone()))),
            mcp_refresh_claim: Mutex::new(()),
            quiesced_by: Mutex::new(None),
            output_seen: AtomicBool::new(false),
            leader_pid: AtomicU32::new(0),
            start_checkpoint: RwLock::new(None),
        });
        supervisor.jobs.write().await.insert(execution_id, job);

        let result = supervisor
            .refresh_mcp(
                execution_id,
                &McpConfigSnapshot {
                    executor: BaseCodingAgent::Codex.to_string(),
                    servers: BTreeMap::from([(
                        "snapshot-b".into(),
                        json!({
                            "url": "http://127.0.0.1:3334/mcp-gateway/connection-b",
                            "http_headers": {"Authorization": "Bearer fixture-capability"}
                        }),
                    )]),
                },
            )
            .await
            .unwrap();

        assert_eq!(result.status, WorkerMcpRefreshStatus::Queued);
        assert_eq!(control.queued.load(AtomicOrdering::SeqCst), 1);
        let config = fs::read_to_string(scoped_home.join("config.toml")).unwrap();
        assert!(config.contains("model = \"preserved\""));
        assert!(config.contains("snapshot-b"));
        assert!(config.contains("/exact/repo"));
        assert!(config.contains("trust_level = \"trusted\""));
        assert!(config.contains("1979-05-27T07:32:00Z"));
        assert!(!config.contains("snapshot-a"));
        assert!(config.contains("http://coordinator.internal:3334/base/mcp-gateway/connection-b"));
        assert_eq!(
            fs::read_to_string(scoped_home.join("history.jsonl")).unwrap(),
            "conversation-state"
        );
        let status = supervisor.mcp_status(execution_id).await.unwrap();
        assert_eq!(status.servers[0]["server_id"], "snapshot-b");
        assert_eq!(
            supervisor.job(execution_id).await.unwrap().state().await,
            JobState::Running
        );
        let snapshot = McpConfigSnapshot {
            executor: "CODEX".into(),
            servers: BTreeMap::new(),
        };
        let job = supervisor.job(execution_id).await.unwrap();
        let claim = job.mcp_refresh_claim.lock().await;
        assert_eq!(
            supervisor
                .refresh_mcp(execution_id, &snapshot)
                .await
                .unwrap()
                .status,
            WorkerMcpRefreshStatus::Busy
        );
        drop(claim);
        for content in [None, Some("secret = 'SENTINEL")] {
            let path = scoped_home.join("config.toml");
            fs::remove_file(&path).unwrap();
            if let Some(content) = content {
                fs::write(&path, content).unwrap();
            }
            assert_eq!(
                supervisor
                    .refresh_mcp(execution_id, &snapshot)
                    .await
                    .unwrap()
                    .status,
                WorkerMcpRefreshStatus::MaterializationFailed
            );
            assert_eq!(control.queued.load(AtomicOrdering::SeqCst), 1);
            assert_eq!(job.state().await, JobState::Running);
            if content.is_none() {
                fs::write(&path, "").unwrap();
            }
        }
        // Hold a real refresh at its reload boundary while terminal cleanup contends.
        fs::write(scoped_home.join("config.toml"), &config).unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let gated = Arc::new(RefreshFixture {
            queued: AtomicUsize::new(0),
            gate: Some((entered.clone(), release.clone())),
        });
        *job.mcp_refresh.write().await = Some(McpRefreshHandle(gated.clone()));
        let refreshing = {
            let supervisor = supervisor.clone();
            let snapshot = snapshot.clone();
            tokio::spawn(async move {
                supervisor
                    .refresh_mcp(execution_id, &snapshot)
                    .await
                    .unwrap()
            })
        };
        entered.notified().await;
        let finishing = {
            let job = job.clone();
            tokio::spawn(async move {
                finish_executor_result(&job, ExecutorExitResult::Success, None).await;
            })
        };
        tokio::task::yield_now().await;
        assert!(!finishing.is_finished());
        assert!(scoped_home.exists());
        release.notify_one();
        assert_eq!(
            refreshing.await.unwrap().status,
            WorkerMcpRefreshStatus::Queued
        );
        finishing.await.unwrap();
        assert!(!scoped_home.exists());
        assert_eq!(
            supervisor
                .refresh_mcp(execution_id, &snapshot)
                .await
                .unwrap()
                .status,
            WorkerMcpRefreshStatus::Unsupported
        );
        assert!(!scoped_home.exists());
        assert_eq!(gated.queued.load(AtomicOrdering::SeqCst), 1);
    }

    #[tokio::test]
    async fn duplicate_digest_reuses_job_and_conflict_never_starts() {
        let (_temp, supervisor, workspace) = fixture();
        let first = dispatch(&workspace, "same", "printf once");
        let execution_id = first.execution_id;
        let accepted = supervisor.dispatch(first.clone()).await.unwrap();
        let replay = supervisor.dispatch(first).await.unwrap();
        assert_eq!(replay.worker_job_id, accepted.worker_job_id);

        let mut conflict = dispatch(&workspace, "different", "printf duplicate");
        conflict.execution_id = execution_id;
        assert!(matches!(
            supervisor.dispatch(conflict).await,
            Err(ExecutionError::DigestConflict { .. })
        ));
        assert_eq!(supervisor.inventory().await.len(), 1);
    }

    #[tokio::test]
    async fn npm_upgrade_notice_is_output_for_success_and_failure() {
        let (_temp, supervisor, workspace) = fixture();
        let notice = "npm notice New major version of npm available! 10.9.2 -> 11.6.0";
        for (code, expected) in [(0, JobState::Completed), (17, JobState::Failed)] {
            let script = format!("printf '%s\n' '{notice}' >&2; exit {code}");
            let request = dispatch(&workspace, &format!("npm-notice-{code}"), &script);
            let id = request.execution_id;
            supervisor.dispatch(request).await.unwrap();
            let summary = wait_terminal(&supervisor, id).await;
            assert_eq!(summary.state, expected);
            assert_eq!(summary.terminal.unwrap().exit_code, Some(code));
            let output = supervisor
                .events(id, 0)
                .await
                .unwrap()
                .events
                .into_iter()
                .filter_map(|event| match event.payload {
                    ExecutionEventPayload::Stderr { data_base64 } => {
                        Some(BASE64_STANDARD.decode(data_base64).unwrap())
                    }
                    _ => None,
                })
                .flatten()
                .collect::<Vec<_>>();
            assert_eq!(String::from_utf8(output).unwrap().trim(), notice);
        }
    }

    #[tokio::test]
    async fn turn_diff_is_in_the_journal_and_includes_untracked_and_committed_changes() {
        let (_temp, supervisor, workspace) = fixture();
        let repo = workspace.join("dirty");
        fs::create_dir(&repo).unwrap();
        let git = git::GitCli::new();
        git.git(&repo, ["init", "-b", "main"]).unwrap();
        git.git(&repo, ["config", "user.name", "test"]).unwrap();
        git.git(&repo, ["config", "user.email", "test@example.org"])
            .unwrap();
        fs::write(repo.join("file"), "before\n").unwrap();
        git::GitService::new().commit(&repo, "base").unwrap();
        git.git(&repo, ["worktree", "add", "-b", "turn", "../clean"])
            .unwrap();
        fs::write(workspace.join("clean/file"), "after\n").unwrap();
        git::GitService::new()
            .commit_prechecked(&workspace.join("clean"), "edit")
            .unwrap();
        let mut request = dispatch(&workspace, "counts", "echo new >dirty/untracked");
        request.diff_targets = Some(BTreeMap::from([
            ("dirty".into(), "main".into()),
            ("clean".into(), "main".into()),
        ]));
        let id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();
        let summary = wait_terminal(&supervisor, id).await;
        let batch = supervisor.events(id, 0).await.unwrap();
        let ExecutionEventPayload::Completed(ref terminal) = batch.events.last().unwrap().payload
        else {
            panic!("expected completion");
        };
        assert_eq!(summary.terminal.as_ref(), Some(terminal));
        let stats = terminal.diff_stats.as_ref().unwrap();
        assert!(!stats.fingerprint.is_empty());
        assert_eq!(
            (stats.files_changed, stats.lines_added, stats.lines_removed),
            (2, 2, 1)
        );
        assert_eq!(stats.dirty_repos, ["dirty"]);
        let heartbeat = serde_json::to_value(supervisor.heartbeat_inventory().await).unwrap();
        assert!(heartbeat[0]["terminal"].get("diff_stats").is_none());
        assert_eq!(heartbeat[0]["terminal"]["exit_code"], 0);
        assert_eq!(
            supervisor.inventory().await[0].terminal.as_ref(),
            Some(terminal)
        );
    }

    #[tokio::test]
    async fn turn_diff_keeps_an_observed_exit_authoritative_during_finalization() {
        let (temp, _, workspace) = fixture();
        let store = RecoveryStore::new(temp.path().join("state")).await.unwrap();
        let supervisor = ExecutionSupervisor::with_recovery(
            PathAuthority::new(temp.path().join("shared")).unwrap(),
            store.clone(),
            temp.path().join("state/mcp-config"),
            reqwest::Url::parse("http://coordinator:3334").unwrap(),
        )
        .await
        .unwrap();
        let mut request = dispatch(
            &workspace,
            "late-cancel",
            "while [ ! -f go ]; do sleep 0.01; done",
        );
        request.diff_targets = Some(BTreeMap::new());
        let id = request.execution_id;
        let cancel = cluster_protocol::CancellationRequest {
            authority: request.authority.clone(),
            execution_id: id,
            graceful_timeout_seconds: 1,
            terminate_timeout_seconds: 1,
        };
        supervisor.dispatch(request).await.unwrap();
        let job = supervisor.job(id).await.unwrap();
        let claim = job.mcp_refresh_claim.lock().await;
        fs::write(workspace.join("go"), "").unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Some(summary) = store.load().await.unwrap().pop()
                    && summary.state == JobState::Completed
                {
                    let evidence = summary.terminal.unwrap();
                    assert_eq!(evidence.exit_code, Some(0));
                    assert!(evidence.diff_stats.is_none());
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let cancellation = crate::cancellation::cancel(&supervisor, &cancel);
        tokio::pin!(cancellation);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut cancellation)
                .await
                .is_err()
        );
        drop(claim);
        let status = cancellation.await.unwrap();
        assert_eq!(status.terminal.unwrap().state, TerminalState::Completed);
    }

    #[tokio::test]
    async fn turn_diff_skips_scan_when_exit_checkpoint_cannot_be_saved() {
        let (temp, _, workspace) = fixture();
        let state = temp.path().join("state");
        let supervisor = ExecutionSupervisor::with_recovery(
            PathAuthority::new(temp.path().join("shared")).unwrap(),
            RecoveryStore::new(&state).await.unwrap(),
            temp.path().join("mcp-config"),
            reqwest::Url::parse("http://coordinator:3334").unwrap(),
        )
        .await
        .unwrap();
        let mut request = dispatch(
            &workspace,
            "no-checkpoint",
            "while [ ! -f go ]; do sleep 0.01; done",
        );
        request.diff_targets = Some(BTreeMap::new());
        let id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();
        fs::rename(&state, temp.path().join("previous")).unwrap();
        fs::write(&state, "unwritable store").unwrap();
        fs::write(workspace.join("go"), "").unwrap();
        let terminal = wait_terminal(&supervisor, id).await.terminal.unwrap();
        assert_eq!(terminal.exit_code, Some(0));
        assert!(terminal.diff_stats.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn turn_diff_counts_the_link_text_without_reading_its_target() {
        let (temp, supervisor, workspace) = fixture();
        let repo = workspace.join("repo");
        git::GitService::new()
            .initialize_repo_with_main_branch(&repo)
            .unwrap();
        let external = temp.path().join("external");
        fs::write(&external, "one\ntwo\nthree\n").unwrap();
        std::os::unix::fs::symlink(&external, repo.join("link")).unwrap();
        let mut request = dispatch(&workspace, "symlink", "exit 0");
        request.diff_targets = Some(BTreeMap::from([("repo".into(), "main".into())]));
        let id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();
        let terminal = wait_terminal(&supervisor, id).await.terminal.unwrap();
        assert_eq!(terminal.diff_stats.unwrap().lines_added, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn turn_diff_rejects_git_link_replaced_after_admission() {
        let (temp, supervisor, workspace) = fixture();
        let outside = temp.path().join("other");
        git::GitService::new()
            .initialize_repo_with_main_branch(&outside)
            .unwrap();
        fs::create_dir(workspace.join("repo")).unwrap();
        let mut request = dispatch(&workspace, "redirect", r#"ln -s "$OTHER" repo/.git"#);
        request.environment.insert(
            "OTHER".into(),
            outside.join(".git").to_string_lossy().into_owned(),
        );
        request.diff_targets = Some(BTreeMap::from([("repo".into(), "main".into())]));
        let id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();
        let terminal = wait_terminal(&supervisor, id).await.terminal.unwrap();
        assert_eq!(terminal.exit_code, Some(0));
        assert!(terminal.diff_stats.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn turn_diff_rejects_fifo_and_releases_the_scan_permit() {
        let (_temp, supervisor, workspace) = fixture();
        fs::create_dir(workspace.join("repo")).unwrap();
        let mut request = dispatch(&workspace, "fifo", "mkfifo repo/.git");
        request.diff_targets = Some(BTreeMap::from([("repo".into(), "main".into())]));
        let id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();
        let terminal = wait_terminal(&supervisor, id).await.terminal.unwrap();
        assert_eq!(terminal.exit_code, Some(0));
        assert!(terminal.diff_stats.is_none());

        fs::remove_file(workspace.join("repo/.git")).unwrap();
        let mut request = dispatch(&workspace, "healthy", "exit 0");
        request.diff_targets = Some(BTreeMap::new());
        let id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();
        let terminal = wait_terminal(&supervisor, id).await.terminal.unwrap();
        assert!(terminal.diff_stats.is_some());
    }

    #[tokio::test]
    async fn turn_diff_falls_back_for_repository_specific_host_ignore_rules() {
        let (temp, supervisor, workspace) = fixture();
        let repo = workspace.join("repo");
        git::GitService::new()
            .initialize_repo_with_main_branch(&repo)
            .unwrap();
        let ignore = temp.path().join("local-ignore");
        fs::write(&ignore, "output").unwrap();
        git::GitCli::new()
            .git(
                &repo,
                ["config", "core.excludesFile", ignore.to_str().unwrap()],
            )
            .unwrap();
        let mut request = dispatch(&workspace, "local-ignore", "touch repo/output");
        request.diff_targets = Some(BTreeMap::from([("repo".into(), "main".into())]));
        let id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();
        let terminal = wait_terminal(&supervisor, id).await.terminal.unwrap();
        assert_eq!(terminal.exit_code, Some(0));
        assert!(terminal.diff_stats.is_none());
    }

    #[tokio::test]
    async fn turn_diff_includes_hidden_untracked_files_without_selecting_them_for_commit() {
        let (_temp, supervisor, workspace) = fixture();
        let repo = workspace.join("repo");
        git::GitService::new()
            .initialize_repo_with_main_branch(&repo)
            .unwrap();
        git::GitCli::new()
            .git(&repo, ["config", "status.showUntrackedFiles", "no"])
            .unwrap();
        let mut request = dispatch(&workspace, "hidden", "echo pending >repo/new");
        request.diff_targets = Some(BTreeMap::from([("repo".into(), "main".into())]));
        let id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();
        let stats = wait_terminal(&supervisor, id)
            .await
            .terminal
            .unwrap()
            .diff_stats
            .unwrap();
        assert_eq!(stats.files_changed, 1);
        assert!(stats.dirty_repos.is_empty());
    }

    #[tokio::test]
    async fn turn_diff_rejects_redirected_worktree() {
        let (temp, supervisor, workspace) = fixture();
        let repo = workspace.join("repo");
        git::GitService::new()
            .initialize_repo_with_main_branch(&repo)
            .unwrap();
        git::GitCli::new()
            .git(
                &repo,
                ["config", "core.worktree", temp.path().to_str().unwrap()],
            )
            .unwrap();
        let mut request = dispatch(&workspace, "redirected-root", "exit 0");
        request.diff_targets = Some(BTreeMap::from([("repo".into(), "main".into())]));
        let id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();
        let terminal = wait_terminal(&supervisor, id).await.terminal.unwrap();
        assert_eq!(terminal.exit_code, Some(0));
        assert!(terminal.diff_stats.is_none());
    }

    #[tokio::test]
    async fn unavailable_turn_diff_does_not_change_exit_status() {
        let (_temp, supervisor, workspace) = fixture();
        for target in ["../outside", "missing"] {
            let mut request = dispatch(&workspace, target, "exit 17");
            request.diff_targets = Some(BTreeMap::from([(target.into(), "main".into())]));
            let id = request.execution_id;
            supervisor.dispatch(request).await.unwrap();
            let terminal = wait_terminal(&supervisor, id).await.terminal.unwrap();
            assert_eq!(terminal.exit_code, Some(17));
            assert!(terminal.diff_stats.is_none());
        }
    }

    #[tokio::test]
    async fn streams_stdout_stderr_and_records_terminal_evidence() {
        let (_temp, supervisor, workspace) = fixture();
        let request = dispatch(&workspace, "output", "printf hello; printf error >&2");
        let execution_id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();
        let summary = wait_terminal(&supervisor, execution_id).await;
        assert_eq!(summary.state, JobState::Completed);
        assert_eq!(summary.terminal.unwrap().exit_code, Some(0));
        let batch = supervisor.events(execution_id, 0).await.unwrap();
        assert!(
            batch
                .events
                .iter()
                .any(|event| matches!(event.payload, ExecutionEventPayload::Stdout { .. }))
        );
        assert!(
            batch
                .events
                .iter()
                .any(|event| matches!(event.payload, ExecutionEventPayload::Stderr { .. }))
        );
    }

    #[test]
    fn scoped_homes_share_runtime_assets_but_not_config_files() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let first = temp.path().join("scoped").join("first").join("codex");
        let second = temp.path().join("scoped").join("second").join("codex");
        fs::create_dir_all(source.join("skills")).unwrap();
        fs::write(source.join("auth.json"), "credential").unwrap();
        fs::write(source.join("config.toml"), "global = true").unwrap();
        fs::write(source.join("config.toml.bak"), "global backup").unwrap();

        prepare_scoped_home(&source, &first, Path::new("config.toml")).unwrap();
        prepare_scoped_home(&source, &second, Path::new("config.toml")).unwrap();
        fs::write(first.join("config.toml"), "snapshot = 'one'").unwrap();
        fs::write(second.join("config.toml"), "snapshot = 'two'").unwrap();

        assert_eq!(
            fs::read_to_string(first.join("auth.json")).unwrap(),
            "credential"
        );
        assert!(first.join("skills").is_dir());
        assert_eq!(
            fs::read_to_string(first.join("config.toml")).unwrap(),
            "snapshot = 'one'"
        );
        assert_eq!(
            fs::read_to_string(second.join("config.toml")).unwrap(),
            "snapshot = 'two'"
        );
        assert_eq!(
            fs::read_to_string(source.join("config.toml")).unwrap(),
            "global = true"
        );
        assert!(!first.join("config.toml.bak").exists());
    }

    #[test]
    fn scoped_home_sees_shared_aws_login_and_atomic_token_refresh() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let shared = temp.path().join("shared-aws");
        let scoped = temp.path().join("scoped");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&shared).unwrap();
        symlink(&shared, source.join(".aws")).unwrap();
        prepare_scoped_home(&source, &scoped, Path::new(".gemini/settings.json")).unwrap();
        assert!(!scoped.join(".aws/config").exists());

        // Login can happen after the execution home was prepared.
        fs::create_dir_all(shared.join("sso/cache")).unwrap();
        fs::write(shared.join("config"), "[profile fixture]").unwrap();
        fs::write(shared.join("sso/cache/fixture.json"), "first").unwrap();
        assert_eq!(
            fs::read_to_string(scoped.join(".aws/config")).unwrap(),
            "[profile fixture]"
        );
        fs::write(shared.join("sso/cache/replacement.json"), "refreshed").unwrap();
        fs::rename(
            shared.join("sso/cache/replacement.json"),
            shared.join("sso/cache/fixture.json"),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(scoped.join(".aws/sso/cache/fixture.json")).unwrap(),
            "refreshed"
        );
        assert!(!source.join(".gemini/settings.json").exists());
    }

    #[test]
    fn scoped_home_can_start_without_a_global_home() {
        let temp = TempDir::new().unwrap();
        let missing_source = temp.path().join("missing");
        let scoped = temp.path().join("scoped").join("codex");

        prepare_scoped_home(&missing_source, &scoped, Path::new("config.toml")).unwrap();

        assert!(scoped.is_dir());
    }

    #[test]
    fn scoped_home_isolates_nested_config_and_preserves_vendor_auth() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let scoped = temp.path().join("scoped").join("home");
        fs::create_dir_all(source.join(".gemini")).unwrap();
        fs::write(source.join(".gemini/oauth_creds.json"), "credential").unwrap();
        fs::write(source.join(".gemini/settings.json"), "global-settings").unwrap();
        fs::write(source.join(".gitconfig"), "git-settings").unwrap();

        prepare_scoped_home(&source, &scoped, Path::new(".gemini/settings.json")).unwrap();
        fs::write(scoped.join(".gemini/settings.json"), "session-settings").unwrap();

        assert_eq!(
            fs::read_to_string(scoped.join(".gemini/oauth_creds.json")).unwrap(),
            "credential"
        );
        assert_eq!(
            fs::read_to_string(scoped.join(".gitconfig")).unwrap(),
            "git-settings"
        );
        assert_eq!(
            fs::read_to_string(source.join(".gemini/settings.json")).unwrap(),
            "global-settings"
        );
    }

    #[test]
    fn custom_xdg_config_outside_home_gets_its_own_scoped_root() {
        let temp = TempDir::new().unwrap();
        let source_home = temp.path().join("home");
        let source_xdg = temp.path().join("config");
        let source_config = source_xdg.join("opencode/opencode.json");
        let execution_root = temp.path().join("execution");

        let (source_root, scoped_root, relative, environment) = non_codex_scoped_config_layout(
            &source_config,
            source_home,
            Some(source_xdg.clone()),
            &execution_root,
        )
        .unwrap();

        assert_eq!(source_root, source_xdg);
        assert_eq!(scoped_root, execution_root.join("xdg"));
        assert_eq!(relative, Path::new("opencode/opencode.json"));
        assert_eq!(
            environment.get("XDG_CONFIG_HOME"),
            Some(&execution_root.join("xdg").to_string_lossy().into_owned())
        );
        assert!(!environment.contains_key("HOME"));
    }

    #[tokio::test]
    async fn raw_command_preserves_dispatched_path() {
        let (_temp, supervisor, workspace) = fixture();
        let mut request = dispatch(&workspace, "path", "printf %s \"$PATH\"");
        request
            .environment
            .insert("PATH".into(), "/fixture/bin".into());
        let execution_id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();
        let summary = wait_terminal(&supervisor, execution_id).await;
        assert_eq!(summary.state, JobState::Completed);

        let batch = supervisor.events(execution_id, 0).await.unwrap();
        let output = batch
            .events
            .iter()
            .filter_map(|event| match &event.payload {
                ExecutionEventPayload::Stdout { data_base64 } => {
                    BASE64_STANDARD.decode(data_base64).ok()
                }
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>();
        assert!(String::from_utf8_lossy(&output).starts_with("/fixture/bin"));
    }

    #[tokio::test]
    async fn dispatched_github_tokens_get_worker_local_routing() {
        let (_temp, supervisor, workspace) = fixture();
        let mut request = dispatch(
            &workspace,
            "github",
            "printf '%s|%s' \"${PATH%%:*}\" \"$GIT_CONFIG_PARAMETERS\"",
        );
        request
            .environment
            .insert(utils::github_auth::OWNERS_ENV.into(), "org-a".into());
        request.environment.insert(
            utils::github_auth::token_env_name("org-a"),
            "synthetic-token".into(),
        );
        let execution_id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();
        let summary = wait_terminal(&supervisor, execution_id).await;
        assert_eq!(summary.state, JobState::Completed);

        let batch = supervisor.events(execution_id, 0).await.unwrap();
        let output = batch
            .events
            .iter()
            .filter_map(|event| match &event.payload {
                ExecutionEventPayload::Stdout { data_base64 } => {
                    BASE64_STANDARD.decode(data_base64).ok()
                }
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>();
        let output = String::from_utf8_lossy(&output);
        let fields: Vec<_> = output.split('|').collect();
        assert!(
            fields[1].contains("'credential.https://github.com/org-a.helper="),
            "{output}"
        );
        assert_eq!(
            std::path::Path::new(fields[0]),
            utils::assets::github_auth_bin_dir()
        );
        assert!(!output.contains("synthetic-token"));
    }

    #[tokio::test]
    async fn spawned_agents_can_restore_their_path_in_a_login_shell() {
        // A login shell may replace PATH (NixOS set-environment; Codex runs
        // `bash -lc`). The spawned process must carry an identical copy for
        // the host login profile to restore.
        let (_temp, supervisor, workspace) = fixture();
        let mut request = dispatch(
            &workspace,
            "agent-path",
            r#"[ -n "$VK_AGENT_PATH" ] && [ "$VK_AGENT_PATH" = "$PATH" ] && printf %s "$VK_AGENT_PATH""#,
        );
        request
            .environment
            .insert("PATH".into(), "/fixture/bin".into());
        let execution_id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();
        let summary = wait_terminal(&supervisor, execution_id).await;
        assert_eq!(summary.state, JobState::Completed);

        let batch = supervisor.events(execution_id, 0).await.unwrap();
        let output = batch
            .events
            .iter()
            .filter_map(|event| match &event.payload {
                ExecutionEventPayload::Stdout { data_base64 } => {
                    BASE64_STANDARD.decode(data_base64).ok()
                }
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>();
        assert!(String::from_utf8_lossy(&output).starts_with("/fixture/bin"));
    }

    #[test]
    fn a_dispatched_agent_path_cannot_override_the_worker_value() {
        let mut environment = BTreeMap::from([
            ("PATH".into(), "/worker/bin".into()),
            (
                utils::shell::AGENT_PATH_ENV.into(),
                "/coordinator/bin".into(),
            ),
        ]);
        set_agent_path(&mut environment);
        assert_eq!(
            environment[utils::shell::AGENT_PATH_ENV],
            environment["PATH"]
        );
        assert!(environment["PATH"].starts_with("/worker/bin"));
    }

    #[test]
    fn agent_path_includes_the_github_routing_shim() {
        // The shim must survive a login shell too, or `gh` there would bypass
        // per-owner token routing.
        let mut environment = BTreeMap::from([
            ("PATH".into(), "/worker/bin".into()),
            (utils::github_auth::OWNERS_ENV.into(), "org-a".into()),
            (
                utils::github_auth::token_env_name("org-a"),
                "synthetic-token".into(),
            ),
        ]);
        set_agent_path(&mut environment);
        let agent_path = &environment[utils::shell::AGENT_PATH_ENV];
        assert_eq!(agent_path, &environment["PATH"]);
        assert_eq!(
            std::env::split_paths(std::ffi::OsStr::new(agent_path)).next(),
            Some(utils::assets::github_auth_bin_dir())
        );
    }

    #[tokio::test]
    async fn active_count_is_authoritative_drain_evidence() {
        let (_temp, supervisor, workspace) = fixture();
        assert_eq!(supervisor.active_execution_count().await, 0);

        let request = dispatch(&workspace, "drain", "sleep 0.2");
        supervisor.dispatch(request).await.unwrap();
        assert_eq!(supervisor.active_execution_count().await, 1);

        for _ in 0..100 {
            if supervisor.active_execution_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(supervisor.active_execution_count().await, 0);
    }

    #[tokio::test]
    async fn quarantined_live_process_remains_active_drain_evidence() {
        let (_temp, supervisor, workspace) = fixture();
        let request = dispatch(&workspace, "quarantined-live", "sleep 0.2");
        let execution_id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();

        for _ in 0..100 {
            if supervisor.job(execution_id).await.unwrap().state().await == JobState::Running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        supervisor.quarantine(execution_id).await.unwrap();
        assert_eq!(supervisor.active_execution_count().await, 1);

        for _ in 0..100 {
            if supervisor.active_execution_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(supervisor.active_execution_count().await, 0);
    }

    #[tokio::test]
    async fn drain_refuses_new_dispatch_but_keeps_idempotent_retries() {
        let (temp, _fixture_supervisor, workspace) = fixture();
        let draining = Arc::new(AtomicBool::new(false));
        let supervisor = ExecutionSupervisor::with_recovery_and_drain(
            PathAuthority::new(temp.path().join("shared")).unwrap(),
            RecoveryStore::new(temp.path().join("state")).await.unwrap(),
            draining.clone(),
            temp.path().join("state/mcp-config"),
            reqwest::Url::parse("http://coordinator:3334").unwrap(),
        )
        .await
        .unwrap();
        let accepted = dispatch(&workspace, "accepted-before-drain", "sleep 0.2");
        supervisor.dispatch(accepted.clone()).await.unwrap();

        supervisor
            .check_dispatch_readiness(workspace.to_str().unwrap(), ".")
            .await
            .unwrap();
        assert_eq!(supervisor.inventory().await.len(), 1);
        draining.store(true, Ordering::Release);
        assert!(matches!(
            supervisor
                .check_dispatch_readiness(workspace.to_str().unwrap(), ".")
                .await,
            Err(ExecutionError::Draining)
        ));
        assert!(supervisor.dispatch(accepted).await.is_ok());
        assert!(matches!(
            supervisor
                .dispatch(dispatch(&workspace, "new-during-drain", "true"))
                .await,
            Err(ExecutionError::Draining)
        ));
    }

    #[tokio::test]
    async fn pressure_refuses_new_dispatch_but_keeps_idempotent_retries() {
        let (_temp, supervisor, workspace) = fixture();
        let refusing = Arc::new(AtomicBool::new(false));
        let reading = refusing.clone();
        let supervisor = supervisor.with_hardening(
            JobCgroupHandle::disabled(),
            AdmissionPressure::with_reader(Some(40.0), move || PressureReading {
                memory_full_avg60: Some(1.0),
                io_full_avg60: Some(if reading.load(Ordering::Acquire) {
                    78.0
                } else {
                    0.0
                }),
            }),
            None,
        );
        let accepted = dispatch(&workspace, "accepted-before-pressure", "sleep 0.2");
        supervisor.dispatch(accepted.clone()).await.unwrap();

        refusing.store(true, Ordering::Release);
        assert!(supervisor.pressure_status().admission_refusing);
        assert!(supervisor.dispatch(accepted).await.is_ok());
        let command = dispatch(
            &workspace,
            "new-under-pressure",
            "echo received >> intended-receipt",
        );
        let execution_id = command.execution_id;
        let refused = supervisor.dispatch(command.clone()).await.unwrap_err();
        assert!(matches!(refused, ExecutionError::UnderPressure(_)));
        assert!(refused.to_string().contains("io pressure"));
        assert!(
            !supervisor
                .inventory()
                .await
                .iter()
                .any(|job| job.execution_id == execution_id)
        );
        assert!(!workspace.join("intended-receipt").exists());

        refusing.store(false, Ordering::Release);
        // Discard the initial acknowledgement, then retry the exact request.
        let _ = supervisor.dispatch(command.clone()).await.unwrap();
        let duplicate = supervisor.dispatch(command).await.unwrap();
        let summary = wait_terminal(&supervisor, execution_id).await;
        assert_eq!(summary.worker_job_id, duplicate.worker_job_id);
        assert_eq!(summary.process_started, Some(true));
        assert_eq!(
            fs::read_to_string(workspace.join("intended-receipt")).unwrap(),
            "received\n"
        );
    }

    #[tokio::test]
    async fn an_accepted_job_can_fail_before_the_process_starts() {
        let (_temp, supervisor, workspace) = fixture();
        let mut request = dispatch(&workspace, "missing-agent", "");
        request.action = json!({"program": workspace.join("missing-program"), "args": []});
        let accepted = supervisor.dispatch(request).await.unwrap();
        let evidence = wait_terminal(&supervisor, accepted.execution_id).await;
        assert_eq!(evidence.state, JobState::Failed);
        assert_eq!(evidence.process_started, Some(false));
    }

    fn reaping(supervisor: ExecutionSupervisor, window: Duration) -> ExecutionSupervisor {
        let mut supervisor = supervisor.with_hardening(
            JobCgroupHandle::disabled(),
            AdmissionPressure::with_reader(None, PressureReading::default),
            Some(window),
        );
        supervisor.reap_commands = true;
        supervisor
    }

    async fn journal_text(supervisor: &ExecutionSupervisor, execution_id: Uuid) -> String {
        let batch = supervisor.events(execution_id, 0).await.unwrap();
        serde_json::to_string(&batch).unwrap()
    }

    #[tokio::test]
    async fn silent_execution_is_reaped_with_a_named_cause_and_its_process_killed() {
        let (_temp, supervisor, workspace) = fixture();
        let supervisor = reaping(supervisor, Duration::from_millis(200));
        let request = dispatch(&workspace, "silent", "exec sleep 30");
        let execution_id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();

        let summary = wait_terminal(&supervisor, execution_id).await;
        assert_eq!(summary.state, JobState::Failed);
        assert_eq!(
            summary.terminal.map(|terminal| terminal.state),
            Some(TerminalState::Failed)
        );
        let journal = journal_text(&supervisor, execution_id).await;
        assert!(
            journal.contains("agent produced no output within 200ms of starting; reaped"),
            "{journal}"
        );

        // The kill landed: the process exits and drain evidence clears.
        let job = supervisor.job(execution_id).await.unwrap();
        for _ in 0..200 {
            if supervisor.active_execution_count().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(supervisor.active_execution_count().await, 0);
        assert!(matches!(
            job.child().await.as_mut().unwrap().try_wait(),
            Ok(Some(_))
        ));
    }

    #[tokio::test]
    async fn execution_that_produced_output_is_never_reaped_for_silence() {
        let (_temp, supervisor, workspace) = fixture();
        let supervisor = reaping(supervisor, Duration::from_millis(100));
        let request = dispatch(&workspace, "talkative", "echo started; sleep 0.5");
        let execution_id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();

        let summary = wait_terminal(&supervisor, execution_id).await;
        assert_eq!(summary.state, JobState::Completed);
        assert!(
            !journal_text(&supervisor, execution_id)
                .await
                .contains("reaped")
        );
    }

    #[tokio::test]
    async fn reaper_ignores_actions_it_does_not_watch() {
        let (_temp, supervisor, workspace) = fixture();
        let mut supervisor = reaping(supervisor, Duration::from_millis(100));
        // Without the test opt-in only coding-agent actions are watched.
        supervisor.reap_commands = false;
        let request = dispatch(&workspace, "quiet-script", "sleep 0.4");
        let execution_id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();
        assert_eq!(
            wait_terminal(&supervisor, execution_id).await.state,
            JobState::Completed
        );
    }

    #[tokio::test]
    async fn a_stalled_spawn_is_reported_but_never_published_as_terminal() {
        let execution_id = Uuid::new_v4();
        let job = Arc::new(WorkerJob {
            coding_session_id: None,
            spawn_pending: AtomicBool::new(false),
            execution_id,
            worker_job_id: Uuid::new_v4(),
            workspace_id: Uuid::new_v4(),
            request_digest: "stalled-spawn".into(),
            state: RwLock::new(JobState::Starting),
            journal: Mutex::new(EventJournal::new(execution_id, 16).unwrap()),
            child: Mutex::new(None),
            cancellation: Mutex::new(()),
            acknowledged_sequence: Mutex::new(0),
            recovery_store: None,
            interactions: Arc::new(InteractionBroker::default()),
            mcp_config: Mutex::new(None),
            mcp_refresh: RwLock::new(None),
            mcp_refresh_claim: Mutex::new(()),
            quiesced_by: Mutex::new(None),
            output_seen: AtomicBool::new(false),
            leader_pid: AtomicU32::new(0),
            start_checkpoint: RwLock::new(None),
        });
        let reaper = tokio::spawn(reap_if_silent(
            job.clone(),
            Duration::from_millis(20),
            JobCgroupHandle::disabled(),
        ));
        tokio::time::sleep(Duration::from_millis(200)).await;
        // Several windows passed: one diagnostic, still owned and active.
        let journal = serde_json::to_string(&job.journal.lock().await.replay_after(0)).unwrap();
        assert_eq!(
            journal.matches("agent start has not returned").count(),
            1,
            "{journal}"
        );
        assert_eq!(job.state().await, JobState::Starting);
        assert!(job.is_active_for_drain().await);

        // Once the job ends some other way, the reaper stops.
        finish_failed(&job, None, "spawn failed".into()).await;
        tokio::time::timeout(Duration::from_secs(2), reaper)
            .await
            .expect("the reaper exits once the job is terminal")
            .unwrap();
    }

    #[tokio::test]
    async fn a_spawn_that_returns_after_the_job_ended_is_killed_and_changes_nothing() {
        let (_temp, supervisor, workspace) = fixture();
        let request = dispatch(&workspace, "late-spawn", "true");
        let execution_id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();
        let summary = wait_terminal(&supervisor, execution_id).await;
        let job = supervisor.job(execution_id).await.unwrap();

        // Re-running the job models a spawn that completes after the job was
        // already made terminal (reaped or cancelled).
        let action: WorkerAction =
            serde_json::from_value(json!({"program": "/bin/sh", "args": ["-c", "sleep 30"]}))
                .unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            run_job(
                job.clone(),
                action,
                (workspace.clone(), workspace.clone()),
                BTreeMap::new(),
                None,
                None,
                JobLimits {
                    diff: None,
                    timeout_seconds: None,
                    job_cgroup: JobCgroupHandle::disabled(),
                    startup_stall: None,
                },
            ),
        )
        .await
        .expect("a late child is killed instead of supervised");
        let after = job.summary().await;
        assert_eq!(after.state, summary.state);
        assert_eq!(after.last_sequence, summary.last_sequence);
    }

    #[tokio::test]
    async fn coordinator_polling_gap_does_not_interrupt_owned_execution() {
        let (_temp, supervisor, workspace) = fixture();
        let request = dispatch(
            &workspace,
            "coordinator-restart",
            "printf before; sleep 0.1; printf after",
        );
        let execution_id = request.execution_id;
        supervisor.dispatch(request).await.unwrap();

        // Simulate the coordinator being absent: no events or acknowledgements
        // are requested while the worker-owned process continues to run.
        tokio::time::sleep(Duration::from_millis(200)).await;

        let summary = wait_terminal(&supervisor, execution_id).await;
        assert_eq!(summary.state, JobState::Completed);
        let output = supervisor
            .events(execution_id, 0)
            .await
            .unwrap()
            .events
            .into_iter()
            .filter_map(|event| match event.payload {
                ExecutionEventPayload::Stdout { data_base64 } => {
                    BASE64_STANDARD.decode(data_base64).ok()
                }
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(String::from_utf8(output).unwrap(), "beforeafter");
    }

    #[tokio::test]
    async fn rejects_working_directory_outside_workspace() {
        let (temp, supervisor, workspace) = fixture();
        let outside = temp.path().join("shared").join("other");
        fs::create_dir(&outside).unwrap();
        let mut request = dispatch(&workspace, "escape", "true");
        request.working_directory = outside.to_string_lossy().into_owned();
        assert!(matches!(
            supervisor.dispatch(request).await,
            Err(ExecutionError::WorkingDirectoryOutsideWorkspace)
        ));
    }

    #[tokio::test]
    async fn restart_retains_terminal_jobs_and_interrupts_unverified_active_jobs() {
        let temp = TempDir::new().unwrap();
        let shared = temp.path().join("shared");
        fs::create_dir_all(&shared).unwrap();
        let store = RecoveryStore::new(temp.path().join("state")).await.unwrap();
        let active = JobSummary {
            process_started: Some(false),
            execution_id: Uuid::new_v4(),
            worker_job_id: Uuid::new_v4(),
            workspace_id: Uuid::new_v4(),
            request_digest: "active".into(),
            state: JobState::Running,
            last_sequence: 4,
            terminal: None,
        };
        let terminal_evidence = terminal_evidence(TerminalState::Completed, Some(0), None);
        let completed = JobSummary {
            process_started: Some(true),
            execution_id: Uuid::new_v4(),
            worker_job_id: Uuid::new_v4(),
            workspace_id: Uuid::new_v4(),
            request_digest: "completed".into(),
            state: JobState::Completed,
            last_sequence: 7,
            terminal: Some(terminal_evidence.clone()),
        };
        store.save(&active).await.unwrap();
        store.save(&completed).await.unwrap();

        let supervisor = ExecutionSupervisor::with_recovery(
            PathAuthority::new(&shared).unwrap(),
            store,
            temp.path().join("state/mcp-config"),
            reqwest::Url::parse("http://coordinator:3334").unwrap(),
        )
        .await
        .unwrap();
        let inventory = supervisor.inventory().await;
        let recovered_active = inventory
            .iter()
            .find(|job| job.execution_id == active.execution_id)
            .unwrap();
        assert_eq!(recovered_active.state, JobState::Interrupted);
        assert_eq!(
            recovered_active.terminal.as_ref().unwrap().state,
            TerminalState::Interrupted
        );
        let recovered_completed = inventory
            .iter()
            .find(|job| job.execution_id == completed.execution_id)
            .unwrap();
        assert_eq!(recovered_completed.state, JobState::Completed);
        assert_eq!(recovered_completed.terminal, Some(terminal_evidence));
    }
}

#[cfg(test)]
mod worktree_preflight_tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    /// A workspace root routinely holds plain files — `CLAUDE.md` and
    /// `AGENTS.md` are written there by workspace provisioning, and attachments
    /// are copied there. Enumeration must step over them.
    ///
    /// It is worth a test of its own because getting it wrong is not a partial
    /// failure: `<file>/.git` stats as `NotADirectory` rather than "absent", so
    /// a single stray file at the workspace root would fail enumeration and
    /// make the preflight refuse *every* dispatch to that workspace.
    #[tokio::test]
    async fn files_in_the_workspace_root_do_not_break_enumeration() {
        let fixture = TempDir::new().unwrap();
        let workspace = fixture.path();
        fs::write(workspace.join("CLAUDE.md"), "# guidance\n").unwrap();
        fs::write(workspace.join("attachment.png"), b"not a repo").unwrap();
        fs::create_dir_all(workspace.join("plain-dir")).unwrap();
        fs::create_dir_all(workspace.join("repo")).unwrap();
        fs::write(workspace.join("repo").join(".git"), "gitdir: /elsewhere\n").unwrap();

        let names = discover_repo_names(workspace).await.unwrap();

        assert_eq!(names, vec!["repo".to_string()]);
    }

    #[tokio::test]
    async fn a_workspace_that_cannot_be_enumerated_is_refused_not_assumed_empty() {
        let fixture = TempDir::new().unwrap();
        let missing = fixture.path().join("gone");

        let error = verify_worktrees_are_usable(&missing, fixture.path())
            .await
            .expect_err("an unreadable workspace must not be treated as having no repositories");

        assert!(
            matches!(error, ExecutionError::WorkspaceRead { path, source }
            if path == missing && source.kind() == std::io::ErrorKind::NotFound)
        );
    }

    /// The production defect, seen from the worker: a worktree pointing at
    /// storage only the coordinator can reach.
    #[tokio::test]
    async fn refuses_a_workspace_whose_worktree_points_outside_the_shared_root() {
        let fixture = TempDir::new().unwrap();
        let shared_root = fixture.path().join("shared");
        let workspace = shared_root.join("workspaces").join("ws-1");
        fs::create_dir_all(workspace.join("repo")).unwrap();
        fs::write(
            workspace.join("repo").join(".git"),
            "gitdir: /srv/src/repo/.git/worktrees/repo\n",
        )
        .unwrap();

        let error = verify_worktrees_are_usable(&workspace, &shared_root)
            .await
            .expect_err("a dangling worktree must be refused before any work starts");

        match error {
            ExecutionError::WorktreeUnusable { detail } => {
                assert!(detail.contains("repo"), "{detail}")
            }
            other => panic!("expected WorktreeUnusable, got {other:?}"),
        }
    }

    /// A `.recovered-<epoch>` sibling is preserved evidence of a past rescue,
    /// not a worktree the agent uses. Refusing over one would strand the
    /// workspace permanently, since the worker cannot repair anything.
    #[tokio::test]
    async fn ignores_preserved_recovery_directories() {
        let fixture = TempDir::new().unwrap();
        let shared_root = fixture.path().join("shared");
        let workspace = shared_root.join("workspaces").join("ws-1");
        fs::create_dir_all(workspace.join("repo.recovered-1712000000")).unwrap();
        fs::write(
            workspace.join("repo.recovered-1712000000").join(".git"),
            "gitdir: /srv/src/repo/.git/worktrees/repo\n",
        )
        .unwrap();
        fs::create_dir_all(&shared_root).unwrap();

        verify_worktrees_are_usable(&workspace, &shared_root)
            .await
            .expect("a preserved recovery directory must not block dispatch");
    }
}
