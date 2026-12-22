use db::models::repo::{Repo, RepoResourceClass};
use rmcp::{
    ErrorData, handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool,
    tool_router,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::McpServer;

#[derive(Debug, Serialize, schemars::JsonSchema)]
struct McpRepoSummary {
    #[schemars(description = "The unique identifier of the repository")]
    id: String,
    #[schemars(description = "The name of the repository")]
    name: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct GetRepoRequest {
    #[schemars(description = "The ID of the repository to retrieve")]
    repo_id: Uuid,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
struct RepoDetails {
    #[schemars(description = "The unique identifier of the repository")]
    id: String,
    #[schemars(description = "The name of the repository")]
    name: String,
    #[schemars(description = "The display name of the repository")]
    display_name: String,
    #[schemars(description = "The setup script that runs when initializing a workspace")]
    setup_script: Option<String>,
    #[schemars(description = "The cleanup script that runs when tearing down a workspace")]
    cleanup_script: Option<String>,
    #[schemars(description = "The dev server script that starts the development server")]
    dev_server_script: Option<String>,
    #[schemars(
        description = "Declared resource demand used by cluster placement: 'normal' or 'heavy'"
    )]
    resource_class: McpResourceClass,
    #[schemars(
        description = "Expected peak memory (GiB) of one heavy workspace; null means the scheduler default (10 GiB)"
    )]
    expected_peak_memory_gib: Option<f64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct UpdateRepoResourceClassRequest {
    #[schemars(description = "The ID of the repository to update")]
    repo_id: Uuid,
    #[schemars(
        description = "'heavy' for repositories whose workspaces need a lot of memory (large Rust builds); 'normal' otherwise"
    )]
    resource_class: McpResourceClass,
    #[schemars(
        description = "Expected peak memory of one heavy workspace, in GiB (e.g. 10). Omit or null to use the scheduler default of 10 GiB."
    )]
    expected_peak_memory_gib: Option<f64>,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
struct UpdateRepoResourceClassResponse {
    success: bool,
    repo_id: String,
    resource_class: McpResourceClass,
    expected_peak_memory_gib: Option<f64>,
}

/// Schema-bearing mirror of [`RepoResourceClass`] (the db crate does not
/// depend on schemars). Serializes to the same lowercase wire values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
enum McpResourceClass {
    Normal,
    Heavy,
}

impl From<RepoResourceClass> for McpResourceClass {
    fn from(class: RepoResourceClass) -> Self {
        match class {
            RepoResourceClass::Normal => Self::Normal,
            RepoResourceClass::Heavy => Self::Heavy,
        }
    }
}

impl From<McpResourceClass> for RepoResourceClass {
    fn from(class: McpResourceClass) -> Self {
        match class {
            McpResourceClass::Normal => Self::Normal,
            McpResourceClass::Heavy => Self::Heavy,
        }
    }
}

const BYTES_PER_GIB: f64 = (1u64 << 30) as f64;

fn bytes_to_gib(bytes: Option<i64>) -> Option<f64> {
    bytes.map(|bytes| bytes as f64 / BYTES_PER_GIB)
}

/// GiB from the tool to whole bytes for the API. Rejects non-positive and
/// non-finite values here so the agent gets a specific message.
fn gib_to_bytes(gib: Option<f64>) -> Result<Option<i64>, String> {
    match gib {
        None => Ok(None),
        Some(gib) if gib.is_finite() && gib > 0.0 && gib * BYTES_PER_GIB < i64::MAX as f64 => {
            Ok(Some((gib * BYTES_PER_GIB).round() as i64))
        }
        Some(gib) => Err(format!(
            "expected_peak_memory_gib must be a positive number of GiB, got {gib}"
        )),
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct UpdateSetupScriptRequest {
    #[schemars(description = "The ID of the repository to update")]
    repo_id: Uuid,
    #[schemars(description = "The new setup script content (use empty string to clear)")]
    script: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct UpdateCleanupScriptRequest {
    #[schemars(description = "The ID of the repository to update")]
    repo_id: Uuid,
    #[schemars(description = "The new cleanup script content (use empty string to clear)")]
    script: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct UpdateDevServerScriptRequest {
    #[schemars(description = "The ID of the repository to update")]
    repo_id: Uuid,
    #[schemars(description = "The new dev server script content (use empty string to clear)")]
    script: String,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
struct UpdateRepoScriptResponse {
    #[schemars(description = "Whether the update was successful")]
    success: bool,
    #[schemars(description = "The repository ID that was updated")]
    repo_id: String,
    #[schemars(description = "The script field that was updated")]
    field: String,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
struct ListReposResponse {
    repos: Vec<McpRepoSummary>,
    count: usize,
}

#[tool_router(router = repos_tools_router, vis = "pub")]
impl McpServer {
    #[tool(description = "List all repositories.")]
    async fn list_repos(&self) -> Result<CallToolResult, ErrorData> {
        let url = self.url("/api/repos");
        let repos: Vec<Repo> = match self.send_json(self.client.get(&url)).await {
            Ok(rs) => rs,
            Err(e) => return Ok(Self::tool_error(e)),
        };

        let repo_summaries: Vec<McpRepoSummary> = repos
            .into_iter()
            .map(|r| McpRepoSummary {
                id: r.id.to_string(),
                name: r.name,
            })
            .collect();

        let response = ListReposResponse {
            count: repo_summaries.len(),
            repos: repo_summaries,
        };

        McpServer::success(&response)
    }

    #[tool(
        description = "Get detailed information about a repository including its scripts. Use `list_repos` to find available repo IDs."
    )]
    async fn get_repo(
        &self,
        Parameters(GetRepoRequest { repo_id }): Parameters<GetRepoRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let url = self.url(&format!("/api/repos/{}", repo_id));
        let repo: Repo = match self.send_json(self.client.get(&url)).await {
            Ok(r) => r,
            Err(e) => return Ok(Self::tool_error(e)),
        };
        McpServer::success(&RepoDetails {
            id: repo.id.to_string(),
            name: repo.name,
            display_name: repo.display_name,
            setup_script: repo.setup_script,
            cleanup_script: repo.cleanup_script,
            dev_server_script: repo.dev_server_script,
            resource_class: repo.resource_class.into(),
            expected_peak_memory_gib: bytes_to_gib(repo.expected_peak_memory_bytes),
        })
    }

    #[tool(
        description = "Set a repository's resource class for cluster placement. Mark large Rust (or similarly memory-hungry) repositories 'heavy' so their workspaces are placed only on workers with memory headroom for another heavy workspace; placement never fails because of this. Optionally set the expected peak memory of one workspace in GiB."
    )]
    async fn update_repo_resource_class(
        &self,
        Parameters(UpdateRepoResourceClassRequest {
            repo_id,
            resource_class,
            expected_peak_memory_gib,
        }): Parameters<UpdateRepoResourceClassRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let peak_bytes = match gib_to_bytes(expected_peak_memory_gib) {
            Ok(bytes) => bytes,
            Err(message) => return Self::err(message, None::<String>),
        };
        let url = self.url(&format!("/api/repos/{}", repo_id));
        let payload = serde_json::json!({
            "resource_class": RepoResourceClass::from(resource_class),
            "expected_peak_memory_bytes": peak_bytes,
        });
        let repo: Repo = match self.send_json(self.client.put(&url).json(&payload)).await {
            Ok(r) => r,
            Err(e) => return Ok(Self::tool_error(e)),
        };
        if let Err(message) =
            verify_resource_class_applied(resource_class.into(), peak_bytes, &repo)
        {
            return Self::err(message, None::<String>);
        }
        McpServer::success(&UpdateRepoResourceClassResponse {
            success: true,
            repo_id: repo.id.to_string(),
            resource_class: repo.resource_class.into(),
            expected_peak_memory_gib: bytes_to_gib(repo.expected_peak_memory_bytes),
        })
    }

    #[tool(
        description = "Update a repository's setup script. The setup script runs when initializing a workspace."
    )]
    async fn update_setup_script(
        &self,
        Parameters(UpdateSetupScriptRequest { repo_id, script }): Parameters<
            UpdateSetupScriptRequest,
        >,
    ) -> Result<CallToolResult, ErrorData> {
        let url = self.url(&format!("/api/repos/{}", repo_id));
        let script_value = if script.is_empty() {
            None
        } else {
            Some(script)
        };
        let payload = serde_json::json!({
            "setup_script": script_value
        });
        let _repo: Repo = match self.send_json(self.client.put(&url).json(&payload)).await {
            Ok(r) => r,
            Err(e) => return Ok(Self::tool_error(e)),
        };
        McpServer::success(&UpdateRepoScriptResponse {
            success: true,
            repo_id: repo_id.to_string(),
            field: "setup_script".to_string(),
        })
    }

    #[tool(
        description = "Update a repository's cleanup script. The cleanup script runs when tearing down a workspace."
    )]
    async fn update_cleanup_script(
        &self,
        Parameters(UpdateCleanupScriptRequest { repo_id, script }): Parameters<
            UpdateCleanupScriptRequest,
        >,
    ) -> Result<CallToolResult, ErrorData> {
        let url = self.url(&format!("/api/repos/{}", repo_id));
        let script_value = if script.is_empty() {
            None
        } else {
            Some(script)
        };
        let payload = serde_json::json!({
            "cleanup_script": script_value
        });
        let _repo: Repo = match self.send_json(self.client.put(&url).json(&payload)).await {
            Ok(r) => r,
            Err(e) => return Ok(Self::tool_error(e)),
        };
        McpServer::success(&UpdateRepoScriptResponse {
            success: true,
            repo_id: repo_id.to_string(),
            field: "cleanup_script".to_string(),
        })
    }

    #[tool(
        description = "Update a repository's dev server script. The dev server script starts the development server for the repository."
    )]
    async fn update_dev_server_script(
        &self,
        Parameters(UpdateDevServerScriptRequest { repo_id, script }): Parameters<
            UpdateDevServerScriptRequest,
        >,
    ) -> Result<CallToolResult, ErrorData> {
        let url = self.url(&format!("/api/repos/{}", repo_id));
        let script_value = if script.is_empty() {
            None
        } else {
            Some(script)
        };
        let payload = serde_json::json!({
            "dev_server_script": script_value
        });
        let _repo: Repo = match self.send_json(self.client.put(&url).json(&payload)).await {
            Ok(r) => r,
            Err(e) => return Ok(Self::tool_error(e)),
        };
        McpServer::success(&UpdateRepoScriptResponse {
            success: true,
            repo_id: repo_id.to_string(),
            field: "dev_server_script".to_string(),
        })
    }
}

/// A backend that predates resource classes ignores the new fields and its
/// response deserializes with the defaults, so success must be read back
/// from the saved repo rather than assumed.
fn verify_resource_class_applied(
    requested_class: RepoResourceClass,
    requested_peak_bytes: Option<i64>,
    saved: &Repo,
) -> Result<(), String> {
    if saved.resource_class != requested_class
        || saved.expected_peak_memory_bytes != requested_peak_bytes
    {
        return Err(format!(
            "The backend did not save the resource class (requested {requested_class:?} with peak {requested_peak_bytes:?} bytes, saved {:?} with peak {:?} bytes). It may predate repository resource classes; update Vibe Kanban and retry.",
            saved.resource_class, saved.expected_peak_memory_bytes
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_response(extra: serde_json::Value) -> Repo {
        let mut value = serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "path": "/repo",
            "name": "vibe-kanban",
            "display_name": "vibe-kanban",
            "setup_script": null,
            "cleanup_script": null,
            "archive_script": null,
            "copy_files": null,
            "parallel_setup_script": false,
            "dev_server_script": null,
            "default_target_branch": null,
            "default_working_dir": null,
            "local_pipeline_artifacts": false,
            "created_at": "2026-12-22T00:00:00Z",
            "updated_at": "2026-12-22T00:00:00Z"
        });
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn an_older_backend_that_ignored_the_class_is_reported_not_successful() {
        // Pre-VAS-1460 backend: no resource fields in the response at all.
        let old = repo_response(serde_json::json!({}));
        let error =
            verify_resource_class_applied(RepoResourceClass::Heavy, Some(10 * (1i64 << 30)), &old)
                .unwrap_err();
        assert!(error.contains("did not save the resource class"), "{error}");

        // Asking for the default against an older backend is not an error.
        assert!(verify_resource_class_applied(RepoResourceClass::Normal, None, &old).is_ok());

        let current = repo_response(serde_json::json!({
            "resource_class": "heavy",
            "expected_peak_memory_bytes": 10i64 << 30
        }));
        assert!(
            verify_resource_class_applied(RepoResourceClass::Heavy, Some(10 << 30), &current)
                .is_ok()
        );
    }

    #[test]
    fn peak_gib_converts_to_bytes_and_rejects_nonsense() {
        assert_eq!(gib_to_bytes(None), Ok(None));
        assert_eq!(gib_to_bytes(Some(10.0)), Ok(Some(10 * (1i64 << 30))));
        assert_eq!(gib_to_bytes(Some(0.5)), Ok(Some(1i64 << 29)));
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, 1e30] {
            assert!(gib_to_bytes(Some(bad)).is_err(), "{bad}");
        }
        assert_eq!(bytes_to_gib(Some(12 * (1i64 << 30))), Some(12.0));
    }
}
