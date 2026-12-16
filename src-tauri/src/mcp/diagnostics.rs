use crate::diagnostics::flow::{self, Outcome};
use axum::extract::{MatchedPath, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use std::path::PathBuf;
use std::time::Instant;

pub(super) async fn observe(State(root): State<PathBuf>, request: Request, next: Next) -> Response {
    let stage = request.extensions().get::<MatchedPath>().and_then(|path| {
        Some(match path.as_str() {
            "/health" => "agent_health",
            "/sse" => "mcp_connect",
            "/messages" => "mcp_dispatch",
            "/api/accounts" => "cli_accounts",
            "/api/policy" => "cli_policy",
            "/api/sessions" => "cli_sessions",
            "/api/messages" => "cli_messages",
            "/api/search" => "cli_search",
            "/api/digest" => "cli_digest",
            "/api/cloud/event-complete" => "cli_event_complete",
            "/api/cloud/:operation" => "cli_cloud_query",
            "/agent/manifest" => "agent_manifest",
            "/agent/skills/:name" => "agent_skill_download",
            "/agent/skills" => "agent_skill_list",
            "/agent/install.sh" => "agent_install_script",
            super::access::CLI_DOWNLOAD | super::access::LEGACY_CLI_DOWNLOAD => {
                "agent_cli_download"
            }
            _ => return None,
        })
    });
    let started = Instant::now();
    let response = next.run(request).await;
    if let Some(stage) = stage {
        let (outcome, reason) = match response.status().as_u16() {
            200..=299 => (Outcome::Success, "none"),
            401 => (Outcome::Failure, "authentication_failed"),
            403 => (Outcome::Failure, "access_forbidden"),
            404 => (Outcome::Failure, "resource_unavailable"),
            410 => (Outcome::Failure, "session_disconnected"),
            400..=499 => (Outcome::Failure, "request_rejected"),
            _ => (Outcome::Failure, "service_failed"),
        };
        if matches!(stage, "agent_health" | "mcp_dispatch") {
            flow::probe(&root, stage, "local_agent", outcome, reason);
        } else {
            let _ = flow::record(
                &root,
                stage,
                "local_agent",
                &flow::id(),
                outcome,
                reason,
                Some(flow::elapsed(started)),
            );
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Router};

    #[test]
    fn health_report_after_recovery_keeps_the_authorization_failure() {
        let root = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let app = Router::new()
                .route("/health", get(super::super::health))
                .route_layer(axum::middleware::from_fn_with_state(
                    root.path().to_path_buf(),
                    observe,
                ))
                .with_state(super::super::AppState {
                    app_data: root.path().to_path_buf(),
                    token: Some("fixture-secret".into()),
                    base_url: String::new(),
                    next_session: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1)),
                    sessions: Default::default(),
                });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/health", listener.local_addr().unwrap());
            let server = tokio::spawn(async { axum::serve(listener, app).await.unwrap() });
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            for token in ["wrong-fixture-secret", "fixture-secret"] {
                client.get(&url).bearer_auth(token).send().await.unwrap();
            }
            server.abort();
        });
        let snapshot = crate::diagnostics::snapshot(root.path(), 24);
        let lines = snapshot["lines"].as_array().unwrap();
        let failure = lines[0].as_str().unwrap();
        let success = lines[1].as_str().unwrap();
        let id = failure
            .split_whitespace()
            .find(|field| field.starts_with("flow_id="))
            .unwrap();
        assert!(
            failure.contains("agent_health.failure") && failure.contains("authentication_failed")
        );
        assert!(success.contains("agent_health.success") && success.contains(id));
        assert!(!snapshot.to_string().contains("fixture-secret"));
    }
}
