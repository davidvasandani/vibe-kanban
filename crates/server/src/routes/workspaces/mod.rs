pub mod affinity;
pub mod attachments;
pub mod codex_setup;
pub mod core;
pub mod create;
pub mod cursor_setup;
pub mod execution;
pub mod gh_cli_setup;
pub mod git;
pub mod integration;
pub mod links;
pub mod mcp_refresh;
pub mod pr;
pub mod repos;
pub mod streams;
pub mod workspace_summary;

use axum::{
    Router,
    extract::Request,
    http::Method,
    middleware::{Next, from_fn_with_state},
    response::Response,
    routing::{get, patch, post},
};
use db::models::workspace::Workspace;
use deployment::Deployment;
use services::services::workspace_diff_stats::note_workspace_changed;

use crate::{DeploymentImpl, middleware::load_workspace_middleware};

/// Whether a request to a workspace route writes to the worktree or moves a
/// ref the diff is based on: a Vibe Kanban git operation (commit/merge/rebase/
/// push/branch/target change), a pull-request merge, a repo change, or an
/// update/archive/delete of the workspace itself.
fn mutates_worktree(method: &Method, path: &str) -> bool {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return false;
    }
    let Some((_, after)) = path.split_once("/workspaces/") else {
        return false;
    };
    let rest = after.split_once('/').map(|(_, rest)| rest).unwrap_or("");
    rest.is_empty()
        || rest.starts_with("git/")
        || rest.starts_with("pull-requests")
        || rest.starts_with("repos")
}

/// After a successful worktree-mutating request, mark the workspace's cached
/// diff stats dirty and queue a background refresh. Never awaits git.
async fn note_worktree_mutation(
    axum::extract::State(deployment): axum::extract::State<DeploymentImpl>,
    request: Request,
    next: Next,
) -> Response {
    // Nested routers see a prefix-stripped URI; the original carries the full path.
    let path = request
        .extensions()
        .get::<axum::extract::OriginalUri>()
        .map(|original| original.0.path().to_string())
        .unwrap_or_else(|| request.uri().path().to_string());
    let relevant = mutates_worktree(request.method(), &path);
    let workspace = relevant
        .then(|| request.extensions().get::<Workspace>().cloned())
        .flatten();
    let response = next.run(request).await;
    if let Some(workspace) = workspace
        && response.status().is_success()
    {
        note_workspace_changed(&deployment.db().pool, deployment.git(), &workspace);
    }
    response
}

pub fn router(deployment: &DeploymentImpl) -> Router<DeploymentImpl> {
    let workspace_id_router = Router::new()
        .route(
            "/",
            get(core::get_workspace)
                .put(core::update_workspace)
                .delete(core::delete_workspace),
        )
        .route(
            "/archive/automatic",
            post(core::archive_workspace_automatically),
        )
        .route("/archive/provenance", get(core::get_archive_provenance))
        .route("/messages/first", get(core::get_first_user_message))
        .route("/placement", get(core::get_workspace_placement))
        .route(
            "/creation-progress",
            get(core::get_workspace_creation_progress),
        )
        .route("/affinity", patch(affinity::update_workspace_affinity))
        .route("/seen", axum::routing::put(core::mark_seen))
        .route(
            "/mcp/restart",
            get(mcp_refresh::workspace_restart_status).post(mcp_refresh::restart_workspace),
        )
        .nest("/git", git::router())
        .nest("/execution", execution::router())
        .nest("/integration", integration::router())
        .nest("/sessions", mcp_refresh::router())
        .nest("/repos", repos::router())
        .nest("/pull-requests", pr::router())
        .layer(from_fn_with_state(
            deployment.clone(),
            note_worktree_mutation,
        ))
        .layer(from_fn_with_state(
            deployment.clone(),
            load_workspace_middleware,
        ));

    let workspaces_router = Router::new()
        .route(
            "/",
            get(core::get_workspaces).post(create::create_workspace),
        )
        .route("/start", post(create::create_and_start_workspace))
        .route("/from-pr", post(pr::create_workspace_from_pr))
        .route("/streams/ws", get(streams::stream_workspaces_ws))
        .route(
            "/summaries",
            post(workspace_summary::get_workspace_summaries),
        )
        .nest("/{id}", workspace_id_router)
        .nest("/{id}/attachments", attachments::router(deployment))
        .nest("/{id}/links", links::router(deployment));

    Router::new().nest("/workspaces", workspaces_router)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_operations_and_workspace_mutations_dirty_the_stats() {
        let base = "/api/workspaces/11111111-1111-1111-1111-111111111111";
        for path in [
            "/git/merge",
            "/git/push",
            "/git/rebase",
            "/git/target-branch",
            "/git/branch",
        ] {
            let method = if path.ends_with("branch") {
                Method::PUT
            } else {
                Method::POST
            };
            assert!(
                mutates_worktree(&method, &format!("{base}{path}")),
                "{path}"
            );
        }
        assert!(mutates_worktree(&Method::PUT, base));
        assert!(mutates_worktree(
            &Method::POST,
            &format!("{base}/pull-requests/merge")
        ));
    }

    #[test]
    fn reads_and_unrelated_writes_do_not() {
        let base = "/api/host/h/workspaces/11111111-1111-1111-1111-111111111111";
        assert!(!mutates_worktree(
            &Method::GET,
            &format!("{base}/git/status")
        ));
        assert!(!mutates_worktree(&Method::PUT, &format!("{base}/seen")));
        assert!(!mutates_worktree(
            &Method::PATCH,
            &format!("{base}/affinity")
        ));
        assert!(!mutates_worktree(
            &Method::POST,
            &format!("{base}/mcp/restart")
        ));
    }
}
