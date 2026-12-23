use axum::{
    Json,
    extract::multipart::MultipartError,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use db::models::{
    execution_process::ExecutionProcessError, repo::RepoError, scratch::ScratchError,
    session::SessionError, workspace::WorkspaceError,
};
use deployment::{DeploymentError, RelayHostsNotConfigured, RemoteClientNotConfigured};
use executors::{command::CommandBuildError, executors::ExecutorError};
use git::GitServiceError;
use git_host::GitHostError;
use local_deployment::pty::PtyError;
use relay_hosts::{
    RelayApiError, RelayConnectionError, RelayHostLookupError, RelayPairingClientError,
};
use relay_webrtc::WebRtcError;
use serde::{Deserialize, Serialize};
use services::services::{
    browser::types::BrowserSessionError,
    cluster::{WorkerUnavailable, WorkerUnavailableReason},
    config::{ConfigError, EditorOpenError},
    container::ContainerError,
    file::FileError,
    remote_client::RemoteClientError,
    repo::RepoError as RepoServiceError,
};
use thiserror::Error;
use trusted_key_auth::error::TrustedKeyAuthError;
use ts_rs::TS;
use utils::response::ApiResponse;
use uuid::Uuid;
use workspace_manager::WorkspaceError as WorkspaceManagerError;
use worktree_manager::WorktreeError;

#[derive(Debug, Error, ts_rs::TS)]
#[ts(type = "string")]
pub enum ApiError {
    #[error(transparent)]
    Repo(#[from] RepoError),
    #[error(transparent)]
    BrowserSession(#[from] BrowserSessionError),
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    ScratchError(#[from] ScratchError),
    #[error(transparent)]
    ExecutionProcess(#[from] ExecutionProcessError),
    #[error(transparent)]
    GitService(#[from] GitServiceError),
    #[error(transparent)]
    GitHost(#[from] GitHostError),
    #[error(transparent)]
    Deployment(#[from] DeploymentError),
    #[error(transparent)]
    Container(ContainerError),
    #[error(transparent)]
    Executor(#[from] ExecutorError),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Worktree(WorktreeError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    File(#[from] FileError),
    #[error("Multipart error: {0}")]
    Multipart(#[from] MultipartError),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    EditorOpen(#[from] EditorOpenError),
    #[error(transparent)]
    RemoteClient(#[from] RemoteClientError),
    #[error("Unauthorized")]
    Unauthorized,
    #[error("Bad request: {0}")]
    BadRequest(String),
    #[error("Conflict: {0}")]
    Conflict(String),
    #[error("Forbidden: {0}")]
    Forbidden(String),
    #[error("Too many requests: {0}")]
    TooManyRequests(String),
    #[error("Payload too large")]
    PayloadTooLarge,
    #[error("Bad gateway: {0}")]
    BadGateway(String),
    /// A clustered workspace could not be provisioned. Unlike `Container`, the
    /// message is shown to the user: it names the repository and branch that
    /// could not be served, which is the whole diagnosis.
    #[error("{0}")]
    ClusterProvisioning(String),
    /// The workspace's assigned execution server is not live or refuses new
    /// work. The message names the server and tells the user to move the
    /// workspace or wait; the response also carries typed `error_data`.
    #[error("{0}")]
    WorkerUnavailable(WorkerUnavailable),
    #[error(transparent)]
    CommandBuilder(#[from] CommandBuildError),
    #[error(transparent)]
    Pty(#[from] PtyError),
    #[error(transparent)]
    WebRtc(#[from] WebRtcError),
    #[error(transparent)]
    GitHubOwnerToken(#[from] services::services::github_owner_tokens::GitHubOwnerTokenError),
    #[error(transparent)]
    Chng(#[from] services::services::chng::ChngError),
}

impl From<&'static str> for ApiError {
    fn from(msg: &'static str) -> Self {
        ApiError::BadRequest(msg.to_string())
    }
}

impl From<RemoteClientNotConfigured> for ApiError {
    fn from(_: RemoteClientNotConfigured) -> Self {
        ApiError::BadRequest("Remote client not configured".to_string())
    }
}

impl From<RelayHostsNotConfigured> for ApiError {
    fn from(_: RelayHostsNotConfigured) -> Self {
        ApiError::BadRequest("Remote relay API is not configured".to_string())
    }
}

impl From<WorkspaceManagerError> for ApiError {
    fn from(err: WorkspaceManagerError) -> Self {
        match err {
            WorkspaceManagerError::Database(err) => ApiError::Database(err),
            WorkspaceManagerError::Repo(err) => ApiError::Repo(err),
            WorkspaceManagerError::Worktree(err) => ApiError::Worktree(err),
            WorkspaceManagerError::GitService(err) => ApiError::GitService(err),
            WorkspaceManagerError::Io(err) => ApiError::Io(err),
            WorkspaceManagerError::WorkspaceNotFound => {
                ApiError::Workspace(WorkspaceError::WorkspaceNotFound)
            }
            WorkspaceManagerError::RepoAlreadyAttached => {
                ApiError::Conflict("Repository already attached to workspace".to_string())
            }
            WorkspaceManagerError::BranchNotFound { repo_name, branch } => {
                ApiError::BadRequest(format!(
                    "Branch '{}' does not exist in repository '{}'",
                    branch, repo_name
                ))
            }
            WorkspaceManagerError::NoRepositories => {
                ApiError::BadRequest("Workspace has no repositories configured".to_string())
            }
            WorkspaceManagerError::PartialCreation(msg) => ApiError::Conflict(msg),
            err @ WorkspaceManagerError::SharedStore { .. } => {
                ApiError::ClusterProvisioning(err.to_string())
            }
            WorkspaceManagerError::WorktreeNotPortable { repo_name, detail } => ApiError::Conflict(
                format!("Repository '{repo_name}' has a worktree other nodes cannot use: {detail}"),
            ),
            err @ WorkspaceManagerError::TargetBranchAsWorkspaceBranch { .. } => {
                ApiError::BadRequest(err.to_string())
            }
            WorkspaceManagerError::InvalidSharedRoot(path) => {
                ApiError::BadRequest(format!("Invalid shared workspace root: {}", path.display()))
            }
        }
    }
}

impl From<WorktreeError> for ApiError {
    fn from(err: WorktreeError) -> Self {
        match err {
            WorktreeError::GitService(e) => ApiError::GitService(e),
            other => ApiError::Worktree(other),
        }
    }
}

impl From<ContainerError> for ApiError {
    fn from(err: ContainerError) -> Self {
        match err {
            error @ ContainerError::SessionBusy(_) => ApiError::Conflict(error.to_string()),
            ContainerError::DispatchOutcomeUnknown(detail)
            | ContainerError::WorkerDispatchRefused(detail) => ApiError::Conflict(detail),
            ContainerError::GitServiceError(e) => ApiError::GitService(e),
            ContainerError::Workspace(e) => ApiError::Workspace(e),
            ContainerError::Session(e) => ApiError::Session(e),
            ContainerError::ExecutionProcess(e) => ApiError::ExecutionProcess(e),
            ContainerError::ExecutorError(e) => ApiError::Executor(e),
            ContainerError::Worktree(e) => e.into(),
            // Must stay above the catch-all: falling into `Container` is what
            // renders a failure as "An internal error occurred".
            ContainerError::SharedStore(msg) => ApiError::ClusterProvisioning(msg),
            ContainerError::WorkerUnavailable(error) => ApiError::WorkerUnavailable(error),
            // This typed error contains only curated, secret-free diagnostics.
            ContainerError::EnvironmentSecret(error) => ApiError::BadRequest(error.to_string()),
            ContainerError::GitHubOwnerToken(error) => ApiError::GitHubOwnerToken(error),
            other => ApiError::Container(other),
        }
    }
}

/// Machine-readable reason an execution server cannot take a dispatch.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkerUnavailableReasonCode {
    NotRegistered,
    Offline,
    LeaseExpired,
    Refusing,
}

impl From<&WorkerUnavailableReason> for WorkerUnavailableReasonCode {
    fn from(reason: &WorkerUnavailableReason) -> Self {
        match reason {
            WorkerUnavailableReason::NotRegistered => Self::NotRegistered,
            WorkerUnavailableReason::Offline => Self::Offline,
            WorkerUnavailableReason::LeaseExpired => Self::LeaseExpired,
            WorkerUnavailableReason::Refusing { .. } => Self::Refusing,
        }
    }
}

/// `error_data` of the 503 answered when the workspace's execution server is
/// unavailable, so the frontend can suggest another server or wait it out.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq, Eq)]
pub struct WorkerUnavailableErrorData {
    pub worker_node_id: Option<Uuid>,
    /// Hostname, or the id when the worker is not registered.
    pub worker: String,
    pub reason: WorkerUnavailableReasonCode,
    /// Every current reason is temporary; reserved so clients need not
    /// hard-code that.
    pub retryable: bool,
}

impl From<&WorkerUnavailable> for WorkerUnavailableErrorData {
    fn from(error: &WorkerUnavailable) -> Self {
        Self {
            worker_node_id: error.worker_node_id,
            worker: error.worker.clone(),
            reason: (&error.reason).into(),
            retryable: true,
        }
    }
}

struct ErrorInfo {
    status: StatusCode,
    error_type: &'static str,
    message: Option<String>,
}

impl ErrorInfo {
    fn internal(error_type: &'static str) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error_type,
            message: Some("An internal error occurred. Please try again.".into()),
        }
    }

    fn not_found(error_type: &'static str, msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            error_type,
            message: Some(msg.into()),
        }
    }

    fn bad_request(error_type: &'static str, msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            error_type,
            message: Some(msg.into()),
        }
    }

    fn conflict(error_type: &'static str, msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            error_type,
            message: Some(msg.into()),
        }
    }

    fn with_status(status: StatusCode, error_type: &'static str, msg: impl Into<String>) -> Self {
        Self {
            status,
            error_type,
            message: Some(msg.into()),
        }
    }
}

/// Typed browser-session errors: the message is the serde-tagged JSON of the
/// error (stable `code` field plus controller/generation context) so REST,
/// MCP, and the frontend share one machine-readable contract.
fn browser_session_error(err: &BrowserSessionError) -> ErrorInfo {
    use axum::http::StatusCode;
    let status = match err {
        BrowserSessionError::ControlConflict { .. }
        | BrowserSessionError::StaleGeneration { .. }
        | BrowserSessionError::ControlLost { .. }
        | BrowserSessionError::NoRunningExecution
        | BrowserSessionError::ExecutionNotInWorkspace => StatusCode::CONFLICT,
        BrowserSessionError::SessionClosed => StatusCode::GONE,
        BrowserSessionError::NotFound => StatusCode::NOT_FOUND,
        BrowserSessionError::BrowserUnavailable { .. } => StatusCode::SERVICE_UNAVAILABLE,
        BrowserSessionError::CapabilityDenied { .. } => StatusCode::FORBIDDEN,
        BrowserSessionError::Timeout => StatusCode::GATEWAY_TIMEOUT,
        BrowserSessionError::Driver { .. } | BrowserSessionError::Storage { .. } => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    let payload =
        serde_json::to_string(err).unwrap_or_else(|_| format!("{{\"code\":\"{}\"}}", err.code()));
    ErrorInfo::with_status(status, "BrowserSessionError", payload)
}

fn remote_client_error(err: &RemoteClientError) -> ErrorInfo {
    use services::services::remote_client::HandoffErrorCode;
    match err {
        RemoteClientError::Auth => ErrorInfo::with_status(
            StatusCode::UNAUTHORIZED,
            "RemoteClientError",
            "Unauthorized. Please sign in again.",
        ),
        RemoteClientError::Timeout => ErrorInfo::with_status(
            StatusCode::GATEWAY_TIMEOUT,
            "RemoteClientError",
            "Remote service timeout. Please try again.",
        ),
        RemoteClientError::Transport(_) => ErrorInfo::with_status(
            StatusCode::BAD_GATEWAY,
            "RemoteClientError",
            "Remote service unavailable. Please try again.",
        ),
        RemoteClientError::Http { status, body } => {
            let msg = if body.is_empty() {
                "Remote service error. Please try again.".into()
            } else {
                serde_json::from_str::<serde_json::Value>(body)
                    .ok()
                    .and_then(|v| v.get("error")?.as_str().map(String::from))
                    .unwrap_or_else(|| body.clone())
            };
            ErrorInfo::with_status(
                StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_GATEWAY),
                "RemoteClientError",
                msg,
            )
        }
        RemoteClientError::Token(_) => ErrorInfo::with_status(
            StatusCode::BAD_GATEWAY,
            "RemoteClientError",
            "Remote service returned an invalid access token. Please sign in again.",
        ),
        RemoteClientError::Storage(_) => ErrorInfo {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            error_type: "RemoteClientError",
            message: Some("Failed to persist credentials locally. Please retry.".into()),
        },
        RemoteClientError::Api(code) => {
            let (status, msg) = match code {
                HandoffErrorCode::NotFound => (
                    StatusCode::NOT_FOUND,
                    "The requested resource was not found.",
                ),
                HandoffErrorCode::Expired => {
                    (StatusCode::UNAUTHORIZED, "The link or token has expired.")
                }
                HandoffErrorCode::AccessDenied => (StatusCode::FORBIDDEN, "Access denied."),
                HandoffErrorCode::UnsupportedProvider => (
                    StatusCode::BAD_REQUEST,
                    "Unsupported authentication provider.",
                ),
                HandoffErrorCode::InvalidReturnUrl => {
                    (StatusCode::BAD_REQUEST, "Invalid return URL.")
                }
                HandoffErrorCode::InvalidChallenge => {
                    (StatusCode::BAD_REQUEST, "Invalid authentication challenge.")
                }
                HandoffErrorCode::ProviderError => (
                    StatusCode::BAD_GATEWAY,
                    "Authentication provider error. Please try again.",
                ),
                HandoffErrorCode::InternalError => (
                    StatusCode::BAD_GATEWAY,
                    "Internal remote service error. Please try again.",
                ),
                HandoffErrorCode::Other(m) => {
                    if matches!(
                        m.as_str(),
                        "invalid_token"
                            | "expired_token"
                            | "session_revoked"
                            | "token_reuse_detected"
                            | "provider_token_revoked"
                            | "identity_error"
                    ) {
                        return ErrorInfo::with_status(
                            StatusCode::UNAUTHORIZED,
                            "RemoteClientError",
                            "Unauthorized. Please sign in again.",
                        );
                    }
                    return ErrorInfo::bad_request(
                        "RemoteClientError",
                        format!("Authentication error: {}", m),
                    );
                }
            };
            ErrorInfo::with_status(status, "RemoteClientError", msg)
        }
        RemoteClientError::Serde(_) => ErrorInfo::bad_request(
            "RemoteClientError",
            "Unexpected response from remote service.",
        ),
        RemoteClientError::Url(_) => {
            ErrorInfo::bad_request("RemoteClientError", "Remote service URL is invalid.")
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let info = match &self {
            ApiError::BrowserSession(err) => browser_session_error(err),
            ApiError::Repo(RepoError::Database(_)) => ErrorInfo::internal("RepoError"),
            ApiError::Repo(RepoError::NotFound) => {
                ErrorInfo::not_found("RepoError", "Repository not found.")
            }
            ApiError::Repo(RepoError::Invalid(msg)) => {
                ErrorInfo::bad_request("RepoError", msg.clone())
            }

            ApiError::Workspace(WorkspaceError::Database(_)) => {
                ErrorInfo::internal("WorkspaceError")
            }
            ApiError::Workspace(WorkspaceError::WorkspaceNotFound) => {
                ErrorInfo::not_found("WorkspaceError", "Workspace not found.")
            }
            ApiError::Workspace(WorkspaceError::ValidationError(msg)) => {
                ErrorInfo::bad_request("WorkspaceError", msg.clone())
            }
            ApiError::Workspace(WorkspaceError::BranchNotFound(branch)) => {
                ErrorInfo::not_found("WorkspaceError", format!("Branch '{}' not found.", branch))
            }

            ApiError::Session(SessionError::Database(_)) => ErrorInfo::internal("SessionError"),
            ApiError::Session(SessionError::NotFound) => {
                ErrorInfo::not_found("SessionError", "Session not found.")
            }
            ApiError::Session(SessionError::WorkspaceNotFound) => {
                ErrorInfo::not_found("SessionError", "Workspace not found.")
            }
            ApiError::Session(SessionError::ExecutorMismatch { expected, actual }) => {
                ErrorInfo::conflict(
                    "SessionError",
                    format!(
                        "Executor mismatch: session uses {} but request specified {}.",
                        expected, actual
                    ),
                )
            }

            ApiError::ScratchError(ScratchError::Database(_)) => {
                ErrorInfo::internal("ScratchError")
            }
            ApiError::ScratchError(ScratchError::Serde(_)) => {
                ErrorInfo::bad_request("ScratchError", "Invalid scratch data format.")
            }
            ApiError::ScratchError(ScratchError::TypeMismatch { expected, actual }) => {
                ErrorInfo::bad_request(
                    "ScratchError",
                    format!(
                        "Scratch type mismatch: expected '{}' but got '{}'.",
                        expected, actual
                    ),
                )
            }

            ApiError::ExecutionProcess(ExecutionProcessError::ExecutionProcessNotFound) => {
                ErrorInfo::not_found("ExecutionProcessError", "Execution process not found.")
            }
            ApiError::ExecutionProcess(_) => ErrorInfo::internal("ExecutionProcessError"),

            ApiError::GitService(GitServiceError::MergeConflicts { message, .. }) => {
                ErrorInfo::conflict("GitServiceError", message.clone())
            }
            ApiError::GitService(GitServiceError::RebaseInProgress) => ErrorInfo::conflict(
                "GitServiceError",
                "A rebase is already in progress. Resolve conflicts or abort the rebase, then retry.",
            ),
            ApiError::GitService(GitServiceError::BranchNotFound(branch)) => ErrorInfo::not_found(
                "GitServiceError",
                format!(
                    "Branch '{}' not found. Try changing the target branch.",
                    branch
                ),
            ),
            ApiError::GitService(GitServiceError::BranchesDiverged(msg)) => ErrorInfo::conflict(
                "GitServiceError",
                format!(
                    "{} Rebase onto the target branch first, then retry the merge.",
                    msg
                ),
            ),
            ApiError::GitService(GitServiceError::WorktreeDirty(branch, files)) => {
                ErrorInfo::conflict(
                    "GitServiceError",
                    format!(
                        "Branch '{}' has uncommitted changes ({}). Commit or revert them before retrying.",
                        branch, files
                    ),
                )
            }
            ApiError::GitService(GitServiceError::GitCLI(git::GitCliError::AuthFailed(msg))) => {
                ErrorInfo::with_status(
                    StatusCode::UNAUTHORIZED,
                    "GitServiceError",
                    format!(
                        "{}. Check your git credentials or SSH keys and try again.",
                        msg
                    ),
                )
            }
            // A configured org token that could not be read; the message names
            // the owner and the reason.
            ApiError::GitService(GitServiceError::GitCLI(
                git::GitCliError::CredentialUnavailable(msg),
            )) => ErrorInfo::with_status(StatusCode::UNAUTHORIZED, "GitServiceError", msg.clone()),
            ApiError::GitService(e) => ErrorInfo::with_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                "GitServiceError",
                format!("Git operation failed: {}", e),
            ),
            ApiError::GitHost(_) => ErrorInfo::internal("GitHostError"),

            ApiError::File(FileError::TooLarge(size, max)) => ErrorInfo::with_status(
                StatusCode::PAYLOAD_TOO_LARGE,
                "FileTooLarge",
                format!(
                    "This file is too large ({:.1} MB). Maximum file size is {:.1} MB.",
                    *size as f64 / 1_048_576.0,
                    *max as f64 / 1_048_576.0
                ),
            ),
            ApiError::File(FileError::NotFound) => {
                ErrorInfo::not_found("FileNotFound", "File not found.")
            }
            ApiError::File(_) => ErrorInfo {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                error_type: "FileError",
                message: Some("Failed to process file. Please try again.".into()),
            },

            ApiError::EditorOpen(EditorOpenError::LaunchFailed { .. }) => {
                ErrorInfo::internal("EditorLaunchError")
            }
            ApiError::EditorOpen(_) => {
                ErrorInfo::bad_request("EditorOpenError", format!("{}", self))
            }

            ApiError::RemoteClient(err) => remote_client_error(err),

            ApiError::Pty(PtyError::SessionNotFound(_)) => {
                ErrorInfo::not_found("PtyError", "PTY session not found.")
            }
            ApiError::Pty(PtyError::SessionClosed) => {
                ErrorInfo::with_status(StatusCode::GONE, "PtyError", "PTY session closed.")
            }
            ApiError::Pty(_) => ErrorInfo::internal("PtyError"),

            ApiError::GitHubOwnerToken(error) => github_owner_token_error(error),
            ApiError::Chng(error) => chng_error(error),

            ApiError::Unauthorized => ErrorInfo::with_status(
                StatusCode::UNAUTHORIZED,
                "Unauthorized",
                "Unauthorized. Please sign in again.",
            ),
            ApiError::BadRequest(msg) => ErrorInfo::bad_request("BadRequest", msg.clone()),
            ApiError::Conflict(msg) => ErrorInfo::conflict("ConflictError", msg.clone()),
            ApiError::Forbidden(msg) => {
                ErrorInfo::with_status(StatusCode::FORBIDDEN, "ForbiddenError", msg.clone())
            }
            ApiError::TooManyRequests(msg) => ErrorInfo::with_status(
                StatusCode::TOO_MANY_REQUESTS,
                "TooManyRequests",
                msg.clone(),
            ),
            ApiError::PayloadTooLarge => ErrorInfo::with_status(
                StatusCode::PAYLOAD_TOO_LARGE,
                "PayloadTooLarge",
                "Request body too large".to_string(),
            ),
            ApiError::BadGateway(msg) => {
                ErrorInfo::with_status(StatusCode::BAD_GATEWAY, "BadGateway", msg.clone())
            }
            // A server error, so it is still logged by the `is_server_error()`
            // branch below — but one that carries its own message, the way
            // `ApiError::Worktree` does. The caller sent a branch this API
            // offered it; failing to provision that branch is ours, not theirs.
            ApiError::ClusterProvisioning(msg) => ErrorInfo::with_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                "ClusterProvisioningError",
                msg.clone(),
            ),
            ApiError::WorkerUnavailable(error) => ErrorInfo::with_status(
                StatusCode::SERVICE_UNAVAILABLE,
                "WorkerUnavailableError",
                error.to_string(),
            ),
            ApiError::Multipart(_) => ErrorInfo::bad_request(
                "MultipartError",
                "Failed to upload file. Please ensure the file is valid and try again.",
            ),

            ApiError::Deployment(_) => ErrorInfo::internal("DeploymentError"),
            ApiError::Container(_) => ErrorInfo::internal("ContainerError"),
            ApiError::Executor(_) => ErrorInfo::internal("ExecutorError"),
            ApiError::CommandBuilder(_) => ErrorInfo::internal("CommandBuildError"),
            ApiError::Database(_) => ErrorInfo::internal("DatabaseError"),
            ApiError::Worktree(err) => ErrorInfo::with_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                "WorktreeError",
                format!("Worktree operation failed: {}", err),
            ),
            ApiError::Config(_) => ErrorInfo::internal("ConfigError"),
            ApiError::Io(_) => ErrorInfo::internal("IoError"),
            ApiError::WebRtc(err) => match err {
                WebRtcError::SessionNotFound { .. } => {
                    ErrorInfo::not_found("WebRtcError", err.to_string())
                }
                WebRtcError::IceGatheringTimedOut
                | WebRtcError::IceGatheringChannelDropped
                | WebRtcError::NoLocalDescription
                | WebRtcError::WebRtc(_) => ErrorInfo::bad_request("WebRtcError", err.to_string()),
                WebRtcError::ConnectUpstreamWs(_)
                | WebRtcError::DataChannelSendQueueClosed
                | WebRtcError::WsBridge(_) => {
                    ErrorInfo::with_status(StatusCode::BAD_GATEWAY, "WebRtcError", err.to_string())
                }
                WebRtcError::SerializeMessage(_) => ErrorInfo::internal("WebRtcError"),
            },
        };

        // Log internal errors so they are visible in server output.
        if info.status.is_server_error() {
            tracing::error!(
                error_type = info.error_type,
                status = %info.status,
                error = ?self,
                "API request failed"
            );
        }

        let message = info
            .message
            .unwrap_or_else(|| format!("{}: {}", info.error_type, self));
        // The browser matches on `error_data` to offer recovery; every other
        // client (MCP tools) reads `message`, so both are sent.
        if let ApiError::WorkerUnavailable(error) = &self {
            let response =
                ApiResponse::<(), WorkerUnavailableErrorData>::error_with_data_and_message(
                    WorkerUnavailableErrorData::from(error),
                    &message,
                );
            return (info.status, Json(response)).into_response();
        }
        let response = ApiResponse::<()>::error(&message);
        (info.status, Json(response)).into_response()
    }
}

impl From<TrustedKeyAuthError> for ApiError {
    fn from(err: TrustedKeyAuthError) -> Self {
        match err {
            TrustedKeyAuthError::Unauthorized => ApiError::Unauthorized,
            TrustedKeyAuthError::BadRequest(msg) => ApiError::BadRequest(msg),
            TrustedKeyAuthError::Forbidden(msg) => ApiError::Forbidden(msg),
            TrustedKeyAuthError::TooManyRequests(msg) => ApiError::TooManyRequests(msg),
            TrustedKeyAuthError::Io(e) => ApiError::Io(e),
        }
    }
}

impl From<RepoServiceError> for ApiError {
    fn from(err: RepoServiceError) -> Self {
        match err {
            RepoServiceError::Database(db_err) => ApiError::Database(db_err),
            RepoServiceError::Io(io_err) => ApiError::Io(io_err),
            RepoServiceError::PathNotFound(path) => {
                ApiError::BadRequest(format!("Path does not exist: {}", path.display()))
            }
            RepoServiceError::PathNotDirectory(path) => {
                ApiError::BadRequest(format!("Path is not a directory: {}", path.display()))
            }
            RepoServiceError::NotGitRepository(path) => {
                ApiError::BadRequest(format!("Path is not a git repository: {}", path.display()))
            }
            RepoServiceError::NotFound => ApiError::BadRequest("Repository not found".to_string()),
            RepoServiceError::DirectoryAlreadyExists(path) => {
                ApiError::BadRequest(format!("Directory already exists: {}", path.display()))
            }
            RepoServiceError::Git(git_err) => {
                ApiError::BadRequest(format!("Git error: {}", git_err))
            }
            RepoServiceError::InvalidFolderName(name) => {
                ApiError::BadRequest(format!("Invalid folder name: {}", name))
            }
        }
    }
}

impl From<RelayHostLookupError> for ApiError {
    fn from(err: RelayHostLookupError) -> Self {
        ApiError::BadRequest(err.to_string())
    }
}

impl From<RelayConnectionError> for ApiError {
    fn from(err: RelayConnectionError) -> Self {
        match err {
            RelayConnectionError::NotConfigured => ApiError::BadRequest(err.to_string()),
            RelayConnectionError::RemoteClient(ref inner) => {
                tracing::warn!(%inner, "Relay connection authentication failed");
                ApiError::Unauthorized
            }
            RelayConnectionError::Relay(err) => err.into(),
        }
    }
}

impl From<RelayApiError> for ApiError {
    fn from(err: RelayApiError) -> Self {
        tracing::warn!(%err, "Relay transport failed");
        ApiError::BadGateway(err.to_string())
    }
}

impl From<RelayPairingClientError> for ApiError {
    fn from(err: RelayPairingClientError) -> Self {
        match err {
            RelayPairingClientError::NotConfigured => ApiError::BadRequest(err.to_string()),
            RelayPairingClientError::RemoteClient(ref inner) => {
                tracing::warn!(%inner, "Relay host pairing authentication failed");
                ApiError::Unauthorized
            }
            RelayPairingClientError::Pairing(ref detail) => {
                tracing::warn!(%detail, "Relay host pairing failed");
                ApiError::BadRequest(err.to_string())
            }
            RelayPairingClientError::StoreSerialization(ref detail) => {
                tracing::error!(%detail, "Failed to serialize relay host credentials");
                ApiError::BadGateway(err.to_string())
            }
            RelayPairingClientError::Store(ref detail) => {
                tracing::error!(%detail, "Failed to persist paired relay host credentials");
                ApiError::BadGateway(err.to_string())
            }
        }
    }
}

fn github_owner_token_error(
    error: &services::services::github_owner_tokens::GitHubOwnerTokenError,
) -> ErrorInfo {
    use services::services::github_owner_tokens::GitHubOwnerTokenError as E;
    const TYPE: &str = "GitHubOwnerTokenError";
    // Every variant's message is curated and never contains a token value.
    match error {
        E::NotFound => ErrorInfo::not_found(TYPE, error.to_string()),
        E::DuplicateOwner(_) => ErrorInfo::conflict(TYPE, error.to_string()),
        E::InvalidOwner
        | E::InvalidValue
        | E::InvalidApp
        | E::App(_)
        | E::Undecryptable(_)
        | E::Resolve { .. } => ErrorInfo::bad_request(TYPE, error.to_string()),
        E::KeyUnavailable => {
            ErrorInfo::with_status(StatusCode::INTERNAL_SERVER_ERROR, TYPE, error.to_string())
        }
        E::Database(_) => ErrorInfo::internal(TYPE),
    }
}

fn chng_error(error: &services::services::chng::ChngError) -> ErrorInfo {
    use services::services::chng::ChngError as E;
    const TYPE: &str = "ChngError";
    // Every variant's message is curated and never contains a token value.
    match error {
        E::Conflict => ErrorInfo::conflict(TYPE, error.to_string()),
        E::Database(_) => ErrorInfo::internal(TYPE),
        E::KeyUnavailable => {
            ErrorInfo::with_status(StatusCode::INTERNAL_SERVER_ERROR, TYPE, error.to_string())
        }
        error if error.is_invalid_input() => ErrorInfo::bad_request(TYPE, error.to_string()),
        error if error.is_upstream() => {
            ErrorInfo::with_status(StatusCode::BAD_GATEWAY, TYPE, error.to_string())
        }
        _ => ErrorInfo::bad_request(TYPE, error.to_string()),
    }
}

#[cfg(test)]
mod cluster_provisioning_error_tests {
    use axum::{body::to_bytes, http::StatusCode, response::IntoResponse};
    use services::services::container::ContainerError;

    use super::ApiError;

    #[tokio::test]
    async fn environment_secret_error_is_actionable_in_http_response() {
        use services::services::environment_secrets::EnvironmentSecretError;

        let response = ApiError::from(ContainerError::EnvironmentSecret(
            EnvironmentSecretError::MissingToken,
        ))
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("OP_SERVICE_ACCOUNT_TOKEN"));
        assert!(!body.contains("An internal error occurred"));
    }

    /// The whole point of the shared-store error channel is what reaches the
    /// operator. Two one-line match arms stand between the store and the
    /// response — `map_workspace_manager_error` and the `From<ContainerError>`
    /// arm above the `other =>` catch-all — and either one silently re-routing
    /// into `ApiError::Container` restores the generic message without failing
    /// anything else.
    #[tokio::test]
    async fn shared_store_failures_keep_their_message_instead_of_going_generic() {
        let detail = "shared repository store for 'homelab' cannot serve branch 'origin/main'";
        let response =
            ApiError::from(ContainerError::SharedStore(detail.to_string())).into_response();

        assert_eq!(
            response.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "it stays a server error, so it is still logged server-side"
        );

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains(detail), "{body}");
        assert!(
            !body.contains("An internal error occurred"),
            "the generic message defeats the purpose of the variant: {body}"
        );
    }

    /// Same trap as the shared-store arm: falling into `ApiError::Container`
    /// turns "think5 is offline, move the workspace" back into a generic 500.
    #[tokio::test]
    async fn offline_worker_is_a_503_that_names_the_server() {
        use services::services::cluster::{WorkerUnavailable, WorkerUnavailableReason};

        let response = ApiError::from(ContainerError::WorkerUnavailable(WorkerUnavailable {
            worker: "think5".into(),
            worker_node_id: None,
            last_heartbeat_at: None,
            reason: WorkerUnavailableReason::Offline,
        }))
        .into_response();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            body.contains("Execution server think5 is offline (last heartbeat never)"),
            "{body}"
        );
        assert!(body.contains("Move this workspace to another execution server"));
        assert!(!body.contains("An internal error occurred"), "{body}");
    }

    /// The contract the chat's recovery banner and MCP clients both rely on:
    /// a 503 with typed `error_data` *and* a human `message`.
    #[tokio::test]
    async fn refusing_worker_is_a_503_with_typed_error_data_and_message() {
        use services::services::cluster::{WorkerUnavailable, WorkerUnavailableReason};

        let worker_node_id = uuid::Uuid::from_u128(0x96eca719);
        let response = ApiError::from(ContainerError::WorkerUnavailable(WorkerUnavailable {
            worker: "think4".into(),
            worker_node_id: Some(worker_node_id),
            last_heartbeat_at: None,
            reason: WorkerUnavailableReason::Refusing {
                detail: "worker is under io pressure (full avg60 58.9% >= 40%); not admitting new executions.".into(),
            },
        }))
        .into_response();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["success"], false);
        assert_eq!(
            body["error_data"],
            serde_json::json!({
                "worker_node_id": worker_node_id,
                "worker": "think4",
                "reason": "refusing",
                "retryable": true,
            })
        );
        let message = body["message"].as_str().unwrap();
        assert!(
            message.starts_with(
                "Execution server think4 is not accepting new executions: worker is under io pressure"
            ),
            "{message}"
        );
        assert!(
            message.ends_with("retry once think4 recovers."),
            "{message}"
        );
    }

    #[tokio::test]
    async fn unclassified_container_errors_stay_generic() {
        let response = ApiError::from(ContainerError::Other(anyhow::anyhow!(
            "some internal detail not written for users"
        )))
        .into_response();

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            body.contains("An internal error occurred"),
            "widening is scoped to the shared-store failure: {body}"
        );
    }
}

#[cfg(test)]
mod browser_error_tests {
    use axum::http::StatusCode;
    use services::services::browser::types::{BrowserController, BrowserSessionError};

    use super::browser_session_error;

    #[test]
    fn typed_codes_map_to_conflict_statuses_and_json_payload() {
        let err = BrowserSessionError::ControlLost {
            controller: BrowserController::Human {
                user_id: "u".into(),
                connection_id: uuid::Uuid::nil(),
            },
            generation: 7,
        };
        let info = browser_session_error(&err);
        assert_eq!(info.status, StatusCode::CONFLICT);
        let payload: serde_json::Value =
            serde_json::from_str(info.message.as_deref().unwrap()).unwrap();
        assert_eq!(payload["code"], "CONTROL_LOST");
        assert_eq!(payload["generation"], 7);
        assert_eq!(payload["controller"]["type"], "human");
    }

    #[test]
    fn unavailable_maps_to_503_and_capability_to_403() {
        let unavailable = BrowserSessionError::BrowserUnavailable {
            message: "no chromium".into(),
        };
        assert_eq!(
            browser_session_error(&unavailable).status,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let denied = BrowserSessionError::CapabilityDenied {
            capability: "evaluate".into(),
        };
        assert_eq!(browser_session_error(&denied).status, StatusCode::FORBIDDEN);
        let stale = BrowserSessionError::StaleGeneration {
            controller: BrowserController::None,
            generation: 3,
        };
        assert_eq!(browser_session_error(&stale).status, StatusCode::CONFLICT);
    }
}
