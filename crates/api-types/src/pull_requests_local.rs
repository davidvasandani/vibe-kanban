use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::PullRequestStatus;

#[derive(Debug, Deserialize, Serialize)]
pub struct UpsertPullRequestRequest {
    pub url: String,
    pub number: i32,
    pub status: PullRequestStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_commit_sha: Option<String>,
    pub target_branch_name: String,
    pub local_workspace_id: Uuid,
    /// Record the PR state without re-evaluating the linked issue. Older
    /// servers ignore it and older clients omit it (both mean `false`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip_issue_sync: bool,
}
