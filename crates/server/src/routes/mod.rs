use axum::{Router, extract::connect_info::IntoMakeServiceWithConnectInfo, routing::get};
use deployment::Deployment;
use tower_http::{compression::CompressionLayer, validate_request::ValidateRequestHeaderLayer};

use crate::{DeploymentImpl, mcp_gateway, mcp_oauth, middleware};

pub mod approvals;
pub mod aws;
pub mod browser_sessions;
pub mod cli_tools;
pub mod cluster_metrics;
pub mod config;
pub mod containers;
pub mod filesystem;
// pub mod github;
pub mod attachments;
pub mod chng;
pub mod events;
pub mod execution_processes;
pub mod force_refresh;
pub mod frontend;
pub mod github_owner_tokens;
pub mod global_search;
pub mod health;
pub mod host_relay;
pub mod issue_comment_deliveries;
pub mod mcp_auth;
pub mod oauth;
pub mod organizations;
pub mod pipelines;
pub mod preview;
pub mod reauth;
pub mod relay_auth;
pub mod releases;
pub mod remote;
pub mod repo;
pub mod scratch;
pub mod search;
pub mod sessions;
pub mod skills;
pub mod speckit;
pub mod ssh_session;
pub mod tags;
pub mod terminal;
pub mod webrtc;
pub mod workers;
pub mod workspaces;

pub fn router(
    deployment: DeploymentImpl,
) -> IntoMakeServiceWithConnectInfo<Router, std::net::SocketAddr> {
    let mcp_oauth_state = mcp_oauth::McpOAuthState::new(
        deployment.db().pool.clone(),
        mcp_oauth::McpOAuthConfig::from_env(),
    );

    let relay_signed_routes = Router::new()
        .route("/health", get(health::health_check))
        .merge(aws::router())
        .merge(cli_tools::router())
        .merge(reauth::router())
        .merge(config::router())
        .merge(mcp_auth::router())
        .merge(mcp_gateway::management_router())
        .merge(pipelines::router())
        .merge(skills::router())
        .merge(speckit::router())
        .merge(containers::router(&deployment))
        .merge(workspaces::router(&deployment))
        .merge(execution_processes::router(&deployment))
        .merge(tags::router(&deployment))
        .merge(oauth::router())
        .merge(organizations::router())
        .merge(force_refresh::router())
        .merge(filesystem::router())
        .merge(repo::router())
        .merge(github_owner_tokens::router())
        .merge(chng::router())
        .merge(events::router(&deployment))
        .merge(approvals::router())
        .merge(browser_sessions::router(&deployment))
        .merge(workers::admin_router())
        .merge(workers::worker_router(&deployment))
        .merge(scratch::router(&deployment))
        .merge(search::router(&deployment))
        .merge(global_search::router())
        .merge(preview::api_router())
        .merge(releases::router())
        .merge(sessions::router(&deployment))
        .merge(issue_comment_deliveries::router())
        .merge(terminal::router())
        .route("/ssh-session", get(ssh_session::ssh_session_ws))
        .nest("/remote", remote::router())
        .merge(webrtc::router())
        .nest("/attachments", attachments::routes())
        .nest_service(
            "/mcp-oauth",
            mcp_oauth::api_router().with_state(mcp_oauth_state.clone()),
        )
        .layer(axum::middleware::from_fn_with_state(
            deployment.clone(),
            middleware::sign_relay_response,
        ))
        .layer(axum::middleware::from_fn_with_state(
            deployment.clone(),
            middleware::require_relay_request_signature,
        ))
        .with_state(deployment.clone());

    let api_routes = Router::new()
        .merge(relay_auth::router())
        .merge(host_relay::router(&deployment))
        .merge(relay_signed_routes)
        .layer(ValidateRequestHeaderLayer::custom(
            middleware::validate_origin,
        ))
        .layer(axum::middleware::from_fn(middleware::log_server_errors))
        .with_state(deployment.clone());

    Router::new()
        .merge(github_owner_tokens::refresh_router().with_state(deployment.clone()))
        .merge(mcp_gateway::gateway_router().with_state(deployment.clone()))
        .merge(mcp_oauth::public_router().with_state(mcp_oauth_state))
        .route("/", get(frontend::serve_frontend_root))
        .route("/{*path}", get(frontend::serve_frontend))
        .nest("/api", api_routes)
        .layer(CompressionLayer::new())
        .into_make_service_with_connect_info::<std::net::SocketAddr>()
}
