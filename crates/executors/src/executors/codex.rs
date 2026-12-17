pub mod auth_refresh;
pub mod client;
pub mod jsonrpc;
pub mod normalize_logs;
pub mod review;
pub mod rollout_transfer;
pub mod slash_commands;
use std::{
    collections::HashMap,
    env,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
};

/// Returns the Codex home directory.
///
/// Checks the `CODEX_HOME` environment variable first, then falls back to `~/.codex`.
/// This allows users to configure a custom location for Codex configuration and state.
pub fn codex_home() -> Option<PathBuf> {
    if let Ok(codex_home) = env::var("CODEX_HOME")
        && !codex_home.trim().is_empty()
    {
        return Some(PathBuf::from(codex_home));
    }
    dirs::home_dir().map(|home| home.join(".codex"))
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;

    use super::{
        Codex, ForkRejection, POLLER_DEVELOPER_INSTRUCTIONS, classify_fork_rejection,
        compose_developer_instructions, is_missing_conversation_error, is_turn_thread_not_found,
    };
    use crate::executors::{ExecutorError, StandardCodingAgentExecutor};

    #[tokio::test]
    async fn discovered_models_match_current_chatgpt_catalog() {
        let codex: Codex =
            serde_json::from_value(serde_json::json!({})).expect("default Codex config");
        let patches: Vec<_> = codex
            .discover_options(None, None)
            .await
            .expect("Codex model discovery succeeds")
            .collect()
            .await;
        let value = serde_json::to_value(patches.first().expect("one discovery patch"))
            .expect("discovery patch serializes");
        let models = value
            .pointer("/0/value/model_selector/models")
            .and_then(serde_json::Value::as_array)
            .expect("discovery patch contains models");

        let astra_6_3_default: Vec<_> = models[0]["reasoning_options"]
            .as_array()
            .expect("model reasoning options")
            .iter()
            .filter(|option| option["is_default"] == true)
            .map(|option| option["id"].as_str().expect("reasoning option id"))
            .collect();
        assert_eq!(astra_6_3_default, ["medium"]);

        let all: Vec<_> = models
            .iter()
            .map(|model| {
                let efforts = model["reasoning_options"]
                    .as_array()
                    .expect("model reasoning options")
                    .iter()
                    .map(|option| option["id"].as_str().expect("reasoning option id"))
                    .collect::<Vec<_>>();
                (
                    model["id"].as_str().expect("model id"),
                    model["name"].as_str().expect("model name"),
                    efforts,
                )
            })
            .collect();

        // Speed variants (`-fast`, `-ultrafast`) mirror their Standard model's
        // reasoning options; their ids are pinned by
        // `model_list_offers_documented_speed_variants`.
        let (variants, actual): (Vec<_>, Vec<_>) = all
            .into_iter()
            .partition(|(id, _, _)| super::resolve_model(Some(id)).1.is_some());
        for (id, _, efforts) in &variants {
            let base = super::resolve_model(Some(id)).0.unwrap();
            let base_efforts = &actual.iter().find(|(b, _, _)| *b == base).unwrap().2;
            assert_eq!(efforts, base_efforts, "{id} reasoning options");
        }
        assert_eq!(variants.len(), 12);

        assert_eq!(
            actual,
            vec![
                (
                    "gpt-6.3-astra",
                    "GPT-6.3 Astra",
                    vec![
                        "low",
                        "medium",
                        "high",
                        "xhigh",
                        "max",
                        "ultra",
                        "persistent",
                    ],
                ),
                (
                    "gpt-6.2-astra",
                    "GPT-6.2 Astra",
                    vec!["low", "medium", "high", "xhigh", "max", "ultra"],
                ),
                (
                    "gpt-6.2-sol",
                    "GPT-6.2 Sol",
                    vec!["low", "medium", "high", "xhigh", "max", "ultra"],
                ),
                (
                    "gpt-6.1-sol",
                    "GPT-6.1 Sol",
                    vec!["low", "medium", "high", "xhigh", "max", "ultra"],
                ),
                (
                    "gpt-6.1-terra",
                    "GPT-6.1 Terra",
                    vec!["low", "medium", "high", "xhigh", "max", "ultra"],
                ),
                (
                    "gpt-6-astra",
                    "GPT-6 Astra",
                    vec!["low", "medium", "high", "xhigh", "max", "ultra"],
                ),
                (
                    "gpt-6-sol",
                    "GPT-6 Sol",
                    vec!["low", "medium", "high", "xhigh", "max", "ultra"],
                ),
                (
                    "gpt-6-luna",
                    "GPT-6 Luna",
                    vec!["low", "medium", "high", "xhigh", "max"],
                ),
                (
                    "gpt-5.6-sol",
                    "GPT-5.6 Sol",
                    vec!["low", "medium", "high", "xhigh", "max", "ultra"],
                ),
                (
                    "gpt-5.6-terra",
                    "GPT-5.6 Terra",
                    vec!["low", "medium", "high", "xhigh", "max", "ultra"],
                ),
                (
                    "gpt-5.6-luna",
                    "GPT-5.6 Luna",
                    vec!["low", "medium", "high", "xhigh", "max"],
                ),
            ]
        );
    }

    /// GPT-6.3 Astra's `persistent` effort must survive the picker → config →
    /// thread-start path. `apply_overrides` silently ignores effort IDs it
    /// cannot parse, so a picker-only change would drop the selection.
    #[test]
    fn persistent_reasoning_override_reaches_thread_config() {
        let mut codex: Codex =
            serde_json::from_value(serde_json::json!({})).expect("default Codex config");
        codex.apply_overrides(&crate::profile::ExecutorConfig {
            model_id: Some("gpt-6.3-astra".to_string()),
            reasoning_id: Some("persistent".to_string()),
            ..crate::profile::ExecutorConfig::new(crate::executors::BaseCodingAgent::Codex)
        });

        assert_eq!(
            codex.model_reasoning_effort,
            Some(super::ReasoningEffort::Persistent)
        );
        let params = codex.build_thread_start_params(std::path::Path::new("/tmp"));
        let config = params.config.expect("config overrides present");
        assert_eq!(
            config.get("model_reasoning_effort"),
            Some(&serde_json::Value::String("persistent".to_string()))
        );

        // A saved profile keeps the choice across a reload.
        let saved = serde_json::to_value(&codex).expect("Codex config serializes");
        assert_eq!(saved["model_reasoning_effort"], "persistent");
        let reloaded: Codex = serde_json::from_value(saved).expect("Codex config reloads");
        assert_eq!(
            reloaded.model_reasoning_effort,
            Some(super::ReasoningEffort::Persistent)
        );
    }

    #[test]
    fn deployment_codex_command_is_fail_closed_and_blank_values_fall_back() {
        assert_eq!(
            Codex::base_command_from_deployment(Some(
                "/nix/store/test-vibe-kanban-codex/bin/codex".to_string()
            )),
            (
                "/nix/store/test-vibe-kanban-codex/bin/codex".to_string(),
                true
            )
        );
        assert_eq!(
            Codex::base_command_from_deployment(Some("  ".to_string())),
            (Codex::base_command().to_string(), false)
        );
    }

    #[test]
    fn app_server_always_uses_strict_config() {
        let codex: Codex = serde_json::from_value(serde_json::json!({}))
            .expect("default Codex config deserializes");
        let builder = codex.build_command_builder().expect("valid Codex command");

        assert_eq!(
            builder.params,
            Some(vec![
                "app-server".to_string(),
                "--strict-config".to_string()
            ]),
            "the pinned app-server must reject unknown configuration fields"
        );
    }

    /// Pins the *exact* config key that disables Codex's persistent-PTY
    /// background execution.
    ///
    /// This is not redundant with reading the code: upstream's `ConfigToml` has
    /// no `serde(deny_unknown_fields)`, so the `--strict-config` launch flag is
    /// what makes an unknown key fail loudly. The literal remains written out
    /// here rather than referenced through a constant so this test also pins
    /// the vendor-facing spelling.
    #[test]
    fn unified_exec_feature_key_is_pinned_and_disabled() {
        let codex: Codex =
            serde_json::from_value(serde_json::json!({})).expect("default Codex config");
        let params = codex.build_thread_start_params(std::path::Path::new("/tmp"));
        let config = params.config.expect("config overrides present");

        assert_eq!(
            config.get("features.unified_exec"),
            Some(&serde_json::Value::Bool(false)),
            "exact key `features.unified_exec` must be set to false; got {config:?}"
        );
        assert!(
            !config.contains_key("include_apply_patch_tool"),
            "removed V1 field must never be emitted as an inert config key"
        );

        // `features.shell_tool` would disable ordinary execution entirely and
        // must never be touched here.
        assert!(
            !config.keys().any(|key| key.contains("shell_tool")),
            "shell_tool must not be configured; got {config:?}"
        );
    }

    /// The key is unconditional — it must not depend on approval policy,
    /// sandbox, or any other user-facing setting.
    #[test]
    fn unified_exec_disabled_regardless_of_other_settings() {
        for settings in [
            serde_json::json!({}),
            serde_json::json!({"sandbox": "danger-full-access"}),
            serde_json::json!({"ask_for_approval": "never"}),
            serde_json::json!({"ask_for_approval": "on-request", "profile": "custom"}),
        ] {
            let codex: Codex =
                serde_json::from_value(settings.clone()).expect("Codex config deserializes");
            let params = codex.build_thread_start_params(std::path::Path::new("/tmp"));
            let config = params.config.expect("config overrides present");
            assert_eq!(
                config.get("features.unified_exec"),
                Some(&serde_json::Value::Bool(false)),
                "settings {settings} must still disable unified_exec"
            );
        }
    }

    /// Disabling `unified_exec` is silent — Codex is told nothing. Without a
    /// notice the block lands and the redirect never does, which is how "Codex
    /// isn't using the poller" happens even though the config key is correct.
    #[test]
    fn every_thread_start_tells_codex_about_spawn_poller() {
        let codex: Codex =
            serde_json::from_value(serde_json::json!({})).expect("default Codex config");
        let params = codex.build_thread_start_params(std::path::Path::new("/tmp"));

        let instructions = params
            .developer_instructions
            .expect("developer instructions must be set even with none configured");
        assert!(instructions.contains("resume_parent: true"));
        assert!(instructions.contains("parent_issue_id"));

        assert!(
            instructions.contains("spawn_poller"),
            "the notice must name the replacement tool; got {instructions:?}"
        );
    }

    /// `developer_instructions` belongs to the operator. VK composes into it and
    /// must never clobber a configured value.
    #[test]
    fn configured_developer_instructions_are_preserved() {
        let configured = "Always write commit messages in haiku.";
        let codex: Codex =
            serde_json::from_value(serde_json::json!({"developer_instructions": configured}))
                .expect("Codex config with developer instructions");
        let params = codex.build_thread_start_params(std::path::Path::new("/tmp"));

        let instructions = params.developer_instructions.expect("instructions present");

        assert!(
            instructions.contains(configured),
            "the operator's text must survive; got {instructions:?}"
        );
        assert!(
            instructions.contains("spawn_poller"),
            "the poller notice must still be present; got {instructions:?}"
        );
        // The operator's text goes last so it can override VK's guidance.
        assert!(
            instructions.find("spawn_poller") < instructions.find(configured),
            "the operator's text should come after VK's; got {instructions:?}"
        );
    }

    /// A blank configured value must not produce a dangling separator.
    #[test]
    fn blank_configured_instructions_collapse_to_the_notice() {
        assert_eq!(
            compose_developer_instructions(Some("   ")),
            Some(POLLER_DEVELOPER_INSTRUCTIONS.to_string())
        );
        assert_eq!(
            compose_developer_instructions(None),
            Some(POLLER_DEVELOPER_INSTRUCTIONS.to_string())
        );
    }

    #[test]
    fn identifies_only_known_missing_conversation_errors_for_requested_thread() {
        let session_id = "27254d1c-bde6-48aa-a980-3e136b9d35bf";
        // Only leaf-absent errors classify as "missing conversation".
        // Lineage errors are classified separately as LineageUnusable.
        for message in [
            format!("no rollout found for thread id {session_id}"),
            format!("No conversation found with session ID: {session_id}"),
        ] {
            let error = rpc_error(-32600, &message, None);
            assert!(is_missing_conversation_error(&error, session_id));
        }

        for error in [
            rpc_error(
                -32603,
                &format!("no rollout found for thread id {session_id}"),
                None,
            ),
            rpc_error(-32600, "thread not found", None),
            rpc_error(
                -32600,
                "No conversation found with session ID: 11111111-1111-4111-8111-111111111111",
                None,
            ),
            rpc_error(
                -32600,
                &format!("no rollout found for thread id {session_id}"),
                Some(serde_json::json!({"reason": "permission_denied"})),
            ),
            // Lineage errors are LineageUnusable, not ConversationMissing
            rpc_error(
                -32600,
                &format!(
                    "invalid paginated history lineage for {session_id}: missing source rollout"
                ),
                None,
            ),
            // Paginated lineage error with wrong UUID must not match
            rpc_error(
                -32600,
                "invalid paginated history lineage for 11111111-1111-4111-8111-111111111111: missing source rollout",
                None,
            ),
            // Different suffix on paginated lineage error must not match
            rpc_error(
                -32600,
                &format!("invalid paginated history lineage for {session_id}: corrupt rollout"),
                None,
            ),
        ] {
            assert!(!is_missing_conversation_error(&error, session_id));
        }
    }

    #[test]
    fn rejects_missing_conversation_error_for_invalid_requested_id() {
        let error = rpc_error(
            -32600,
            "No conversation found with session ID: not-a-uuid",
            None,
        );
        assert!(!is_missing_conversation_error(&error, "not-a-uuid"));
    }

    #[test]
    fn classifies_lineage_errors_as_lineage_unusable() {
        let session_id = "01a09307-156d-79f2-8973-ffb067b84274";
        let error = rpc_error(
            -32600,
            &format!("invalid paginated history lineage for {session_id}: missing source rollout"),
            None,
        );
        assert_eq!(
            classify_fork_rejection(&error, session_id),
            Some(ForkRejection::LineageUnusable)
        );
        // Lineage errors should NOT classify as missing conversation
        assert!(!is_missing_conversation_error(&error, session_id));
    }

    #[test]
    fn lineage_error_requires_matching_thread_id() {
        let session_id = "01a09307-156d-79f2-8973-ffb067b84274";
        let other_id = "99999999-9999-9999-9999-999999999999";
        let error = rpc_error(
            -32600,
            &format!("invalid paginated history lineage for {other_id}: missing source rollout"),
            None,
        );
        // Should not match when the UUID in the message differs
        assert_eq!(classify_fork_rejection(&error, session_id), None);
    }

    #[test]
    fn lineage_error_requires_exact_suffix() {
        let session_id = "01a09307-156d-79f2-8973-ffb067b84274";
        // Wrong suffix
        let error = rpc_error(
            -32600,
            &format!("invalid paginated history lineage for {session_id}: other reason"),
            None,
        );
        assert_eq!(classify_fork_rejection(&error, session_id), None);
    }

    #[test]
    fn lineage_error_requires_invalid_request_code() {
        let session_id = "01a09307-156d-79f2-8973-ffb067b84274";
        // Wrong error code
        let error = rpc_error(
            -32603,
            &format!("invalid paginated history lineage for {session_id}: missing source rollout"),
            None,
        );
        assert_eq!(classify_fork_rejection(&error, session_id), None);
    }

    fn rpc_error(code: i64, message: &str, data: Option<serde_json::Value>) -> ExecutorError {
        ExecutorError::JsonRpc {
            label: "thread/fork".to_string(),
            code,
            message: message.to_string(),
            data: data.map(Box::new),
        }
    }

    fn turn_start_error(
        code: i64,
        message: &str,
        data: Option<serde_json::Value>,
    ) -> ExecutorError {
        ExecutorError::JsonRpc {
            label: "turn/start".to_string(),
            code,
            message: message.to_string(),
            data: data.map(Box::new),
        }
    }

    #[test]
    fn detects_turn_start_thread_not_found() {
        let thread_id = "01a0942f-1f36-7621-ba7d-9b546ceea3d5";
        let error = turn_start_error(-32600, &format!("thread not found: {thread_id}"), None);
        assert!(is_turn_thread_not_found(&error, thread_id));
    }

    #[test]
    fn turn_thread_not_found_requires_matching_thread_id() {
        let thread_id = "01a0942f-1f36-7621-ba7d-9b546ceea3d5";
        let other_id = "99999999-9999-9999-9999-999999999999";
        let error = turn_start_error(-32600, &format!("thread not found: {other_id}"), None);
        assert!(!is_turn_thread_not_found(&error, thread_id));
    }

    #[test]
    fn turn_thread_not_found_requires_turn_start_label() {
        let thread_id = "01a0942f-1f36-7621-ba7d-9b546ceea3d5";
        // Using thread/fork label instead of turn/start
        let error = rpc_error(-32600, &format!("thread not found: {thread_id}"), None);
        assert!(!is_turn_thread_not_found(&error, thread_id));
    }

    #[test]
    fn turn_thread_not_found_requires_invalid_request_code() {
        let thread_id = "01a0942f-1f36-7621-ba7d-9b546ceea3d5";
        // Wrong error code (-32603 instead of -32600)
        let error = turn_start_error(-32603, &format!("thread not found: {thread_id}"), None);
        assert!(!is_turn_thread_not_found(&error, thread_id));
    }

    #[test]
    fn turn_thread_not_found_rejects_invalid_uuid() {
        let error = turn_start_error(-32600, "thread not found: not-a-uuid", None);
        assert!(!is_turn_thread_not_found(&error, "not-a-uuid"));
    }

    #[test]
    fn turn_thread_not_found_requires_exact_message_format() {
        let thread_id = "01a0942f-1f36-7621-ba7d-9b546ceea3d5";
        // Different message format
        for message in [
            "Thread not found",
            &format!("Thread not found: {thread_id}"),
            &format!("thread not found {thread_id}"),
            &format!("thread not found: {thread_id} extra"),
        ] {
            let error = turn_start_error(-32600, message, None);
            assert!(
                !is_turn_thread_not_found(&error, thread_id),
                "should not match message: {message}"
            );
        }
    }

    #[test]
    fn continuation_requests_exclude_response_turns_on_the_wire() {
        use codex_app_server_protocol::{ClientRequest, RequestId, ThreadStartParams};

        let params = ThreadStartParams {
            model: Some("gpt-6-astra".into()),
            cwd: Some("/workspace".into()),
            developer_instructions: Some("Keep working".into()),
            ..Default::default()
        };
        let fork = super::fork_params_from("original-thread".into(), params.clone());
        let resume = super::resume_params_from("original-thread".into(), params, None);
        for request in [
            ClientRequest::ThreadFork {
                request_id: RequestId::Integer(1),
                params: fork,
            },
            ClientRequest::ThreadResume {
                request_id: RequestId::Integer(2),
                params: resume,
            },
        ] {
            let wire = serde_json::to_value(request).unwrap();
            assert_eq!(wire["params"]["excludeTurns"], true);
            assert_eq!(wire["params"]["threadId"], "original-thread");
            assert_eq!(wire["params"]["model"], "gpt-6-astra");
            assert_eq!(wire["params"]["cwd"], "/workspace");
            assert_eq!(wire["params"]["developerInstructions"], "Keep working");
        }
    }

    #[test]
    fn resolve_model_maps_speed_suffixes_to_service_tiers() {
        use super::{CodexSpeed, resolve_model};

        assert_eq!(resolve_model(None), (None, None));
        assert_eq!(
            resolve_model(Some("gpt-6.2-sol")),
            (Some("gpt-6.2-sol"), None)
        );
        assert_eq!(
            resolve_model(Some("gpt-6.2-sol-fast")),
            (Some("gpt-6.2-sol"), Some(CodexSpeed::Fast))
        );
        assert_eq!(
            resolve_model(Some("gpt-6.2-sol-ultrafast")),
            (Some("gpt-6.2-sol"), Some(CodexSpeed::Ultrafast))
        );
        assert_eq!(CodexSpeed::Fast.service_tier(), "fast");
        assert_eq!(CodexSpeed::Ultrafast.service_tier(), "ultrafast");
        assert_eq!(
            CodexSpeed::from_service_tier("priority"),
            Some(CodexSpeed::Fast)
        );
        assert_eq!(CodexSpeed::from_service_tier("flex"), None);
    }

    #[test]
    fn thread_start_params_carry_variant_service_tier() {
        let codex = |model: &str| super::Codex {
            model: Some(model.to_string()),
            ..serde_json::from_value(serde_json::json!({})).unwrap()
        };
        let cwd = std::path::Path::new("/workspace");

        let params = codex("gpt-6.2-astra-ultrafast").build_thread_start_params(cwd);
        assert_eq!(params.model.as_deref(), Some("gpt-6.2-astra"));
        assert_eq!(params.service_tier, Some(Some("ultrafast".to_string())));

        let params = codex("gpt-6.3-astra-fast").build_thread_start_params(cwd);
        assert_eq!(params.model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(params.service_tier, Some(Some("fast".to_string())));

        let params = codex("gpt-6.3-astra").build_thread_start_params(cwd);
        assert_eq!(params.service_tier, None);
    }

    #[test]
    fn model_list_offers_documented_speed_variants() {
        use crate::model_selector::ReasoningOption;

        let reasoning = ReasoningOption::from_names(["low".to_string()]);
        let models = super::codex_models(&reasoning, &reasoning, &reasoning);
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();

        for id in [
            "gpt-6.3-astra-fast",
            "gpt-6.2-astra-fast",
            "gpt-6.2-astra-ultrafast",
            "gpt-6.2-sol-ultrafast",
            "gpt-6.1-sol-ultrafast",
            "gpt-6.1-terra-fast",
            "gpt-6-astra-ultrafast",
            "gpt-6-sol-fast",
            "gpt-6-luna-fast",
        ] {
            assert!(ids.contains(&id), "missing {id}");
        }
        for id in [
            "gpt-6.3-astra-ultrafast",
            "gpt-6.1-terra-ultrafast",
            "gpt-6-sol-ultrafast",
            "gpt-6-luna-ultrafast",
            "gpt-5.6-sol-fast",
        ] {
            assert!(!ids.contains(&id), "unexpected {id}");
        }
        let ultra = models
            .iter()
            .find(|m| m.id == "gpt-6.2-sol-ultrafast")
            .unwrap();
        assert_eq!(ultra.name, "GPT-6.2 Sol Ultrafast");
        assert_eq!(ultra.reasoning_options.len(), 1);
    }

    #[test]
    fn resume_params_from_preserves_thread_start_params() {
        use std::collections::HashMap;

        use codex_app_server_protocol::{
            AskForApproval as V2AskForApproval, SandboxMode as V2SandboxMode, ThreadStartParams,
        };

        use super::resume_params_from;

        let params = ThreadStartParams {
            model: Some("gpt-5.6-sol".to_string()),
            model_provider: Some("chatgpt".to_string()),
            cwd: Some("/workspace".to_string()),
            approval_policy: Some(V2AskForApproval::Never),
            sandbox: Some(V2SandboxMode::WorkspaceWrite),
            config: Some(HashMap::from([(
                "test_key".to_string(),
                serde_json::json!("test_value"),
            )])),
            base_instructions: Some("base instructions".to_string()),
            developer_instructions: Some("developer instructions".to_string()),
            service_tier: Some(Some("fast".to_string())),
            ..Default::default()
        };

        let thread_id = "01a09307-156d-79f2-8973-ffb067b84274".to_string();
        let resume = resume_params_from(thread_id.clone(), params.clone(), None);

        assert_eq!(resume.thread_id, thread_id);
        assert_eq!(resume.model, params.model);
        assert_eq!(resume.model_provider, params.model_provider);
        assert_eq!(resume.cwd, params.cwd);
        assert_eq!(resume.approval_policy, params.approval_policy);
        assert_eq!(resume.sandbox, params.sandbox);
        assert_eq!(resume.config, params.config);
        assert_eq!(resume.base_instructions, params.base_instructions);
        assert_eq!(resume.developer_instructions, params.developer_instructions);
        assert_eq!(resume.service_tier, params.service_tier);
        assert_eq!(resume.history, None);
    }

    #[test]
    fn resume_params_from_includes_history_when_provided() {
        use codex_app_server_protocol::ThreadStartParams;
        use codex_protocol::models::{ContentItem, ResponseItem};

        use super::resume_params_from;

        let params = ThreadStartParams {
            model: Some("gpt-5.6-sol".to_string()),
            ..Default::default()
        };

        let history = vec![ResponseItem::Message {
            id: Some("msg_001".to_string()),
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: "Hello, Codex!".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }];

        let thread_id = "01a09307-156d-79f2-8973-ffb067b84274".to_string();
        let resume = resume_params_from(thread_id.clone(), params, Some(history.clone()));

        assert_eq!(resume.thread_id, thread_id);
        assert_eq!(resume.history, Some(history.clone()));
        let wire = serde_json::to_value(&resume).unwrap();
        assert_eq!(wire["excludeTurns"], true);
        assert_eq!(wire["history"], serde_json::to_value(history).unwrap());
    }
}

/// Codex inference speed above Standard, chosen per session through a
/// model-id suffix (`gpt-6.2-sol-ultrafast`) or globally through `/fast` and
/// `/ultrafast`. Each maps to a Codex catalog service-tier id; Codex drops a
/// tier the model does not advertise (with a warning) rather than failing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexSpeed {
    Fast,
    Ultrafast,
}

impl CodexSpeed {
    /// Longest suffix first: `-ultrafast` must win over `-fast`.
    const ALL: [Self; 2] = [Self::Ultrafast, Self::Fast];

    pub(crate) const fn service_tier(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Ultrafast => "ultrafast",
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Fast => "Fast",
            Self::Ultrafast => "Ultrafast",
        }
    }

    const fn model_suffix(self) -> &'static str {
        match self {
            Self::Fast => "-fast",
            Self::Ultrafast => "-ultrafast",
        }
    }

    /// Parse a service tier read back from Codex config. `priority` is the
    /// pre-rename spelling of Fast and still accepted by Codex.
    pub(crate) fn from_service_tier(tier: &str) -> Option<Self> {
        match tier {
            "fast" | "priority" => Some(Self::Fast),
            "ultrafast" => Some(Self::Ultrafast),
            _ => None,
        }
    }
}

/// Split a speed-variant model id into the real Codex model and its speed.
pub(crate) fn resolve_model(model: Option<&str>) -> (Option<&str>, Option<CodexSpeed>) {
    let Some(model) = model else {
        return (None, None);
    };
    CodexSpeed::ALL
        .into_iter()
        .find_map(|speed| {
            model
                .strip_suffix(speed.model_suffix())
                .map(|base| (Some(base), Some(speed)))
        })
        .unwrap_or((Some(model), None))
}

/// Speeds each model supports, per learn.chatgpt.com/docs/pricing#speed-multipliers.
const FAST: &[CodexSpeed] = &[CodexSpeed::Fast];
const FAST_AND_ULTRAFAST: &[CodexSpeed] = &[CodexSpeed::Fast, CodexSpeed::Ultrafast];

/// The Codex model picker. Every supported speed is listed as its own
/// `<model>-<speed>` entry directly after the Standard model, because the
/// model selector has no separate speed axis; [`resolve_model`] maps the
/// suffix back to a service tier when the thread starts.
fn codex_models(
    max: &[ReasoningOption],
    ultra: &[ReasoningOption],
    persistent: &[ReasoningOption],
) -> Vec<ModelInfo> {
    let base: [(&str, &str, &[ReasoningOption], &[CodexSpeed]); 11] = [
        ("gpt-6.3-astra", "GPT-6.3 Astra", persistent, FAST),
        ("gpt-6.2-astra", "GPT-6.2 Astra", ultra, FAST_AND_ULTRAFAST),
        ("gpt-6.2-sol", "GPT-6.2 Sol", ultra, FAST_AND_ULTRAFAST),
        ("gpt-6.1-sol", "GPT-6.1 Sol", ultra, FAST_AND_ULTRAFAST),
        ("gpt-6.1-terra", "GPT-6.1 Terra", ultra, FAST),
        ("gpt-6-astra", "GPT-6 Astra", ultra, FAST_AND_ULTRAFAST),
        ("gpt-6-sol", "GPT-6 Sol", ultra, FAST),
        ("gpt-6-luna", "GPT-6 Luna", max, FAST),
        ("gpt-5.6-sol", "GPT-5.6 Sol", ultra, &[]),
        ("gpt-5.6-terra", "GPT-5.6 Terra", ultra, &[]),
        ("gpt-5.6-luna", "GPT-5.6 Luna", max, &[]),
    ];
    base.into_iter()
        .flat_map(|(id, name, reasoning, speeds)| {
            let standard = ModelInfo {
                id: id.to_string(),
                name: name.to_string(),
                provider_id: None,
                reasoning_options: reasoning.to_vec(),
            };
            let variants = speeds.iter().map(move |speed| ModelInfo {
                id: format!("{id}{}", speed.model_suffix()),
                name: format!("{name} {}", speed.label()),
                provider_id: None,
                reasoning_options: reasoning.to_vec(),
            });
            std::iter::once(standard).chain(variants)
        })
        .collect()
}

/// Told to Codex whenever a thread starts, because closing its in-turn
/// background path is otherwise **silent**.
///
/// Claude gets a `PreToolUse` deny whose reason names `spawn_poller`, so the
/// redirect is delivered at the moment the agent reaches for the wrong tool.
/// Codex has no equivalent hook: `features.unified_exec=false` just swaps the
/// persistent-PTY `exec_command`/`write_stdin` pair for one-shot
/// `shell_command`, with no error and no explanation. Without this notice Codex
/// sees a command that returns immediately, has no idea a poller exists, and
/// carries on — so the block lands but the redirect never does.
///
/// Constitution IX: "A denial that removes a capability names the supported
/// replacement, so the agent redirects instead of stalling."
pub(crate) const POLLER_DEVELOPER_INSTRUCTIONS: &str = "\
Background execution inside a turn is disabled in Vibe Kanban. A turn is one OS \
process group and it is terminated when the turn ends, so anything you background \
inside it is killed with it — the persistent-session behaviour of `exec_command` \
is switched off for this reason, and `shell_command` runs one-shot.

If you need something to keep running after this turn — a watcher, a log tail, a \
build or test loop, polling for a condition — use the `spawn_poller` MCP tool \
from the `vibe_kanban` server. It takes a `command` and an `interval_secs` \
(5-86400), runs in its own process group, survives the end of this turn and Vibe \
Kanban restarts, and is visible and stoppable in the workspace UI. Companion \
tools: `list_pollers`, `stop_poller`. Every poller must supply `stop_command` \
(a completion predicate: exit zero stops) or a positive `timeout_secs` (total \
lifetime including hung commands), or both. Manual stopping alone is insufficient.

To resume this same session later, use `schedule_wakeup` with exactly one of \
`fire_at` (timezone-aware RFC 3339) or `delay_secs`, plus `on_fire_prompt`. \
The timer survives the end of this turn and server restarts. It queues behind \
an active turn. Use `list_wakeups` and `cancel_wakeup` to inspect or cancel it. \
For a poller condition, supply `on_stop_prompt` to `spawn_poller`; it resumes \
the session only when `stop_command` exits zero. Timers and condition wake-ups \
share limits of 8 pending and 32 lifetime per session; timers allow at most 7 days. \
End the turn after scheduling when no independent work remains.

Do not try to work around this with `nohup`, `setsid`, `&`, `disown`, or a \
detached subshell: those are reaped with the turn just the same. Prefer running \
the command in the foreground when you only need its result now, and reach for \
`spawn_poller` when the work genuinely has to outlive this turn.

For delegated background agent work, create a child issue with `create_issue` \
(parent_issue_id: the current issue, pipeline_ids: []), then `start_workspace` \
(issue_id: that child, resume_parent: true, repositories: the intended branches). \
This creates a tracked subtask in its own workspace. Vibe Kanban persists its \
completion and resumes this parent session at an eligible turn boundary. \
Native background subagents cannot resume a Vibe Kanban parent after it exits. \
Use foreground agents only within a turn; do not end a turn waiting for a native \
subagent notification. Child checkouts are independent; commit and integrate \
changes explicitly. A child turn ending is a result to inspect, not proof of \
semantic task completion.";

/// Prepend the poller notice to any operator-configured `developer_instructions`.
///
/// `developer_instructions` is a **user-facing config field**, so this composes
/// rather than replaces: VK is a guest in that field. The user's text goes last
/// so it is the most recent thing Codex reads and can override the guidance
/// above it.
pub(crate) fn compose_developer_instructions(configured: Option<&str>) -> Option<String> {
    match configured.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => Some(format!("{POLLER_DEVELOPER_INSTRUCTIONS}\n\n{text}")),
        None => Some(POLLER_DEVELOPER_INSTRUCTIONS.to_string()),
    }
}

pub(crate) fn fork_params_from(thread_id: String, params: ThreadStartParams) -> ThreadForkParams {
    ThreadForkParams {
        thread_id,
        // Only omit response hydration; Codex still retains the model history.
        // Full histories can overflow the remote worker output journal.
        exclude_turns: true,
        model: params.model,
        model_provider: params.model_provider,
        cwd: params.cwd,
        approval_policy: params.approval_policy,
        sandbox: params.sandbox,
        config: params.config,
        base_instructions: params.base_instructions,
        developer_instructions: params.developer_instructions,
        service_tier: params.service_tier,
        ..Default::default()
    }
}

pub(crate) fn resume_params_from(
    thread_id: String,
    params: ThreadStartParams,
    history: Option<Vec<codex_protocol::models::ResponseItem>>,
) -> ThreadResumeParams {
    ThreadResumeParams {
        thread_id,
        // Only omit response hydration; Codex still retains the model history.
        // Full histories can overflow the remote worker output journal.
        exclude_turns: true,
        model: params.model,
        model_provider: params.model_provider,
        cwd: params.cwd,
        approval_policy: params.approval_policy,
        sandbox: params.sandbox,
        config: params.config,
        base_instructions: params.base_instructions,
        developer_instructions: params.developer_instructions,
        service_tier: params.service_tier,
        history,
        ..Default::default()
    }
}

const INVALID_REQUEST_ERROR_CODE: i64 = -32600;

/// Describes why a thread/fork request was rejected.
#[derive(Debug, Clone, PartialEq)]
enum ForkRejection {
    /// The requested thread's rollout file is entirely absent.
    ConversationMissing,
    /// The rollout exists but has lineage/ancestry problems that Codex cannot
    /// resolve (e.g. `history_mode=paginated` with no `history_base`). The
    /// conversation text is present in the leaf.
    LineageUnusable,
}

fn classify_fork_rejection(
    error: &ExecutorError,
    requested_thread_id: &str,
) -> Option<ForkRejection> {
    if uuid::Uuid::parse_str(requested_thread_id).is_err() {
        return None;
    }

    let ExecutorError::JsonRpc {
        label,
        code,
        message,
        data,
    } = error
    else {
        return None;
    };

    if label != "thread/fork"
        || *code != INVALID_REQUEST_ERROR_CODE
        || data.as_ref().is_some_and(|value| !value.is_null())
    {
        return None;
    }

    // Leaf-absent errors: the rollout file itself is missing.
    if message == &format!("no rollout found for thread id {requested_thread_id}")
        || message == &format!("No conversation found with session ID: {requested_thread_id}")
    {
        return Some(ForkRejection::ConversationMissing);
    }

    // Lineage errors: the leaf exists but Codex cannot resolve its ancestry.
    // Codex 0.154+ rejects paginated-history rollouts that lack a `history_base`
    // field with "invalid paginated history lineage for {uuid}: missing source rollout".
    if message.starts_with("invalid paginated history lineage for ")
        && message.contains(requested_thread_id)
        && message.ends_with(": missing source rollout")
    {
        return Some(ForkRejection::LineageUnusable);
    }

    None
}

/// Returns true if the error indicates the conversation is completely missing.
/// Used by tests and as a compatibility wrapper.
#[allow(dead_code)]
fn is_missing_conversation_error(error: &ExecutorError, requested_thread_id: &str) -> bool {
    classify_fork_rejection(error, requested_thread_id) == Some(ForkRejection::ConversationMissing)
}

/// Returns `true` if the error is a `turn/start` "thread not found" error for
/// the given thread ID. This happens when a thread's rollout exists on disk
/// but the Codex app-server doesn't have the thread loaded in memory.
#[cfg(test)]
fn is_turn_thread_not_found(error: &ExecutorError, thread_id: &str) -> bool {
    if uuid::Uuid::parse_str(thread_id).is_err() {
        return false;
    }

    let ExecutorError::JsonRpc {
        label,
        code,
        message,
        ..
    } = error
    else {
        return false;
    };

    label == "turn/start"
        && *code == INVALID_REQUEST_ERROR_CODE
        && message == &format!("thread not found: {thread_id}")
}

/// Check whether a rollout file exists locally for the given thread ID.
fn rollout_exists_locally(thread_id: &str) -> bool {
    let Ok(uuid) = uuid::Uuid::parse_str(thread_id) else {
        return false;
    };
    let Some(codex_home) = codex_home() else {
        return false;
    };
    let Ok(store) = rollout_transfer::CodexRolloutStore::new(&codex_home) else {
        return false;
    };
    store.thread_rollout_exists(uuid)
}

/// Read the model-visible history from a local rollout file for the given thread ID.
/// Returns None if the thread ID is invalid, CODEX_HOME is unavailable, or reading fails.
/// The history can be passed to thread/resume's history parameter to bypass Codex's
/// internal disk read, which fails for paginated threads without a history_base.
fn read_rollout_history_for_thread(
    thread_id: &str,
) -> Option<Vec<codex_protocol::models::ResponseItem>> {
    let uuid = uuid::Uuid::parse_str(thread_id).ok()?;
    let codex_home = codex_home()?;
    let store = rollout_transfer::CodexRolloutStore::new(&codex_home).ok()?;
    match store.read_rollout_history(uuid) {
        Ok(history) => {
            if history.is_empty() {
                tracing::debug!(
                    thread_id = %thread_id,
                    "rollout contains no ResponseItem entries"
                );
            }
            Some(history)
        }
        Err(err) => {
            tracing::warn!(
                thread_id = %thread_id,
                error = %err,
                "failed to read rollout history for thread"
            );
            None
        }
    }
}

use async_trait::async_trait;
use codex_app_server_protocol::{
    AskForApproval as V2AskForApproval, ReviewTarget, SandboxMode as V2SandboxMode,
    ThreadForkParams, ThreadResumeParams, ThreadStartParams, UserInput,
};
use derivative::Derivative;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use strum_macros::{AsRefStr, EnumString};
use tokio::process::Command;
use ts_rs::TS;
use workspace_utils::{command_ext::GroupSpawnNoWindowExt, msg_store::MsgStore};

use self::{
    client::{AppServerClient, LogWriter},
    jsonrpc::{ExitSignalSender, JsonRpcPeer},
    normalize_logs::{Error, normalize_logs},
};
use crate::{
    approvals::ExecutorApprovalService,
    command::{CmdOverrides, CommandBuildError, CommandBuilder, CommandParts, apply_overrides},
    env::ExecutionEnv,
    executor_discovery::ExecutorDiscoveredOptions,
    executors::{
        AppendPrompt, AvailabilityInfo, BaseCodingAgent, ExecutorError, ExecutorExitResult,
        SlashCommandDescription, SpawnedChild, StandardCodingAgentExecutor,
    },
    logs::utils::patch,
    mcp_refresh::McpRefreshHandle,
    model_selector::{ModelInfo, ModelSelectorConfig, PermissionPolicy, ReasoningOption},
    profile::ExecutorConfig,
    stdout_dup::create_stdout_pipe_writer,
};

/// Sandbox policy modes for Codex
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS, JsonSchema, AsRefStr)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum SandboxMode {
    Auto,
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

/// Determines when the user is consulted to approve Codex actions.
///
/// - `UnlessTrusted`: Read-only commands are auto-approved. Everything else will
///   ask the user to approve.
/// - `OnFailure`: All commands run in a restricted sandbox initially. If a
///   command fails, the user is asked to approve execution without the sandbox.
/// - `OnRequest`: The model decides when to ask the user for approval.
/// - `Never`: Commands never ask for approval. Commands that fail in the
///   restricted sandbox are not retried.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS, JsonSchema, AsRefStr)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum AskForApproval {
    UnlessTrusted,
    OnFailure,
    OnRequest,
    Never,
}

/// Reasoning effort for the underlying model
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS, JsonSchema, AsRefStr, EnumString)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    Ultra,
    // Keep working on long-running tasks (GPT-6.3 Astra only).
    Persistent,
}

/// Model reasoning summary style
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS, JsonSchema, AsRefStr)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum ReasoningSummary {
    Auto,
    Concise,
    Detailed,
    None,
}

/// Format for model reasoning summaries
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS, JsonSchema, AsRefStr)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum ReasoningSummaryFormat {
    None,
    Experimental,
}

enum CodexSessionAction {
    Chat { prompt: String },
    Review { target: ReviewTarget },
}

#[derive(Derivative, Clone, Serialize, Deserialize, TS, JsonSchema)]
#[derivative(Debug, PartialEq)]
pub struct Codex {
    #[serde(default)]
    pub append_prompt: AppendPrompt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_for_approval: Option<AskForApproval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oss: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_reasoning_summary: Option<ReasoningSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_reasoning_summary_format: Option<ReasoningSummaryFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developer_instructions: Option<String>,
    #[serde(default)]
    pub plan: bool,
    #[serde(flatten)]
    pub cmd: CmdOverrides,

    #[serde(skip)]
    #[ts(skip)]
    #[derivative(Debug = "ignore", PartialEq = "ignore")]
    approvals: Option<Arc<dyn ExecutorApprovalService>>,
}

#[async_trait]
impl StandardCodingAgentExecutor for Codex {
    fn apply_overrides(&mut self, executor_config: &ExecutorConfig) {
        if let Some(model_id) = &executor_config.model_id {
            self.model = Some(model_id.clone());
        }
        if let Some(reasoning_id) = &executor_config.reasoning_id
            && let Ok(reasoning_effort) = ReasoningEffort::from_str(reasoning_id)
        {
            self.model_reasoning_effort = Some(reasoning_effort)
        }
        if let Some(permission_policy) = &executor_config.permission_policy {
            match permission_policy {
                crate::model_selector::PermissionPolicy::Auto => {
                    self.ask_for_approval = Some(AskForApproval::Never);
                    self.plan = false;
                }
                crate::model_selector::PermissionPolicy::Supervised => {
                    if matches!(self.ask_for_approval, None | Some(AskForApproval::Never)) {
                        self.ask_for_approval = Some(AskForApproval::UnlessTrusted);
                    }
                    self.plan = false;
                }
                crate::model_selector::PermissionPolicy::Plan => {
                    self.plan = true;
                }
            }
        }
    }

    fn use_approvals(&mut self, approvals: Arc<dyn ExecutorApprovalService>) {
        self.approvals = Some(approvals);
    }

    async fn spawn(
        &self,
        current_dir: &Path,
        prompt: &str,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        self.spawn_slash_command(current_dir, prompt, None, env)
            .await
    }

    async fn spawn_follow_up(
        &self,
        current_dir: &Path,
        prompt: &str,
        session_id: &str,
        _reset_to_message_id: Option<&str>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        self.spawn_slash_command(current_dir, prompt, Some(session_id), env)
            .await
    }

    fn normalize_logs(
        &self,
        msg_store: Arc<MsgStore>,
        worktree_path: &Path,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        normalize_logs(msg_store, worktree_path)
    }

    fn default_mcp_config_path(&self) -> Option<PathBuf> {
        codex_home().map(|home| home.join("config.toml"))
    }

    fn get_availability_info(&self) -> AvailabilityInfo {
        if let Some(timestamp) = codex_home()
            .and_then(|home| std::fs::metadata(home.join("auth.json")).ok())
            .and_then(|m| m.modified().ok())
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
        {
            return AvailabilityInfo::LoginDetected {
                last_auth_timestamp: timestamp,
            };
        }

        let mcp_config_found = self
            .default_mcp_config_path()
            .map(|p| p.exists())
            .unwrap_or(false);

        let installation_indicator_found = codex_home()
            .map(|home| home.join("version.json").exists())
            .unwrap_or(false);

        if mcp_config_found || installation_indicator_found {
            AvailabilityInfo::InstallationFound
        } else {
            AvailabilityInfo::NotFound
        }
    }

    fn get_preset_options(&self) -> ExecutorConfig {
        use crate::model_selector::*;
        let permission_policy = if self.plan {
            PermissionPolicy::Plan
        } else if matches!(self.ask_for_approval, None | Some(AskForApproval::Never)) {
            PermissionPolicy::Auto
        } else {
            PermissionPolicy::Supervised
        };

        ExecutorConfig {
            executor: BaseCodingAgent::Codex,
            variant: None,
            model_id: self.model.clone(),
            agent_id: None,
            reasoning_id: self
                .model_reasoning_effort
                .as_ref()
                .map(|e| e.as_ref().to_string()),
            permission_policy: Some(permission_policy),
        }
    }

    async fn discover_options(
        &self,
        _workdir: Option<&std::path::Path>,
        _repo_path: Option<&std::path::Path>,
    ) -> Result<futures::stream::BoxStream<'static, json_patch::Patch>, ExecutorError> {
        let max_reasoning_options = ReasoningOption::from_names(
            [
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::Xhigh,
                ReasoningEffort::Max,
            ]
            .map(|e| e.as_ref().to_string()),
        );
        let ultra_reasoning_options = ReasoningOption::from_names(
            [
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::Xhigh,
                ReasoningEffort::Max,
                ReasoningEffort::Ultra,
            ]
            .map(|e| e.as_ref().to_string()),
        );
        // GPT-6.3 Astra: `model/list` reports `defaultReasoningEffort: medium`.
        let persistent_reasoning_options: Vec<_> = ReasoningOption::from_names(
            [
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::Xhigh,
                ReasoningEffort::Max,
                ReasoningEffort::Ultra,
                ReasoningEffort::Persistent,
            ]
            .map(|e| e.as_ref().to_string()),
        )
        .into_iter()
        .map(|option| ReasoningOption {
            is_default: option.id == ReasoningEffort::Medium.as_ref(),
            ..option
        })
        .collect();

        let options = ExecutorDiscoveredOptions {
            model_selector: ModelSelectorConfig {
                model_aliases: Default::default(),
                models: codex_models(
                    &max_reasoning_options,
                    &ultra_reasoning_options,
                    &persistent_reasoning_options,
                ),
                permissions: vec![
                    PermissionPolicy::Auto,
                    PermissionPolicy::Supervised,
                    PermissionPolicy::Plan,
                ],
                ..Default::default()
            },
            slash_commands: vec![
                SlashCommandDescription {
                    name: "compact".to_string(),
                    description: Some(
                        "summarize conversation to prevent hitting the context limit".to_string(),
                    ),
                },
                SlashCommandDescription {
                    name: "init".to_string(),
                    description: Some(
                        "create an AGENTS.md file with instructions for Codex".to_string(),
                    ),
                },
                SlashCommandDescription {
                    name: "status".to_string(),
                    description: Some(
                        "show current session configuration and token usage".to_string(),
                    ),
                },
                SlashCommandDescription {
                    name: "mcp".to_string(),
                    description: Some("list configured MCP tools".to_string()),
                },
                SlashCommandDescription {
                    name: "fast".to_string(),
                    description: Some(
                        "toggle Fast speed (2-2.5× plan usage). Repeat to return to Standard, or use `/fast on` / `/fast off`".to_string(),
                    ),
                },
                SlashCommandDescription {
                    name: "ultrafast".to_string(),
                    description: Some(
                        "toggle Ultrafast speed, up to 4.5× faster (6-8× plan usage; GPT-6.2 Astra/Sol, GPT-6.1 Sol, GPT-6 Astra). Repeat to return to Standard, or use `/ultrafast on` / `/ultrafast off`".to_string(),
                    ),
                },
            ],
            ..Default::default()
        };
        Ok(Box::pin(futures::stream::once(async move {
            patch::executor_discovered_options(options)
        })))
    }

    async fn spawn_review(
        &self,
        current_dir: &Path,
        prompt: &str,
        session_id: Option<&str>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        let command_parts = self.build_command_builder()?.build_initial()?;
        let review_target = ReviewTarget::Custom {
            instructions: prompt.to_string(),
        };
        let action = CodexSessionAction::Review {
            target: review_target,
        };
        self.spawn_inner(current_dir, command_parts, action, session_id, env)
            .await
    }
}

impl Codex {
    pub fn base_command() -> &'static str {
        "npx -y @openai/codex@0.144.1"
    }

    fn configured_base_command() -> (String, bool) {
        Self::base_command_from_deployment(env::var("VIBE_CODEX_COMMAND").ok())
    }

    fn base_command_from_deployment(deployment_command: Option<String>) -> (String, bool) {
        deployment_command
            .filter(|command| !command.trim().is_empty())
            .map_or_else(
                || (Self::base_command().to_string(), false),
                |command| (command, true),
            )
    }

    fn build_command_builder(&self) -> Result<CommandBuilder, CommandBuildError> {
        let (base_command, deployment_managed) = Self::configured_base_command();
        let mut builder = CommandBuilder::new(base_command);
        // Pinned Codex 0.144.1 accepts this app-server flag and propagates it
        // through thread config loading. Unknown config must fail visibly rather
        // than leave a reviewed control silently inert (Constitution IX).
        builder = builder.extend_params(["app-server", "--strict-config"]);
        if self.oss.unwrap_or(false) {
            builder = builder.extend_params(["--oss"]);
        }

        let mut overrides = self.cmd.clone();
        if deployment_managed {
            // A supervised deployment may require a security-patched Codex
            // build. A settings-level base command must not bypass it; other
            // parameters and environment overrides remain supported.
            overrides.base_command_override = None;
        }
        apply_overrides(builder, &overrides)
    }

    fn build_thread_start_params(&self, cwd: &Path) -> ThreadStartParams {
        let sandbox = match self.sandbox.as_ref() {
            None | Some(SandboxMode::Auto) => Some(V2SandboxMode::WorkspaceWrite), // match the Auto preset in codex
            Some(SandboxMode::ReadOnly) => Some(V2SandboxMode::ReadOnly),
            Some(SandboxMode::WorkspaceWrite) => Some(V2SandboxMode::WorkspaceWrite),
            Some(SandboxMode::DangerFullAccess) => Some(V2SandboxMode::DangerFullAccess),
        };

        let approval_policy = match self.ask_for_approval.as_ref() {
            None if matches!(self.sandbox.as_ref(), None | Some(SandboxMode::Auto)) => {
                // match the Auto preset in codex
                Some(V2AskForApproval::OnRequest)
            }
            None => None,
            Some(AskForApproval::UnlessTrusted) => Some(V2AskForApproval::UnlessTrusted),
            // v2 dropped OnFailure; upstream aliases "on-failure" to OnRequest
            Some(AskForApproval::OnFailure) => Some(V2AskForApproval::OnRequest),
            Some(AskForApproval::OnRequest) => Some(V2AskForApproval::OnRequest),
            Some(AskForApproval::Never) => Some(V2AskForApproval::Never),
        };

        let mut config = self.build_config_overrides();
        // V1 top-level params that moved into config overrides in v2
        if let Some(profile) = &self.profile {
            config
                .get_or_insert_with(HashMap::new)
                .insert("profile".to_string(), Value::String(profile.clone()));
        }
        if let Some(compact) = &self.compact_prompt {
            config
                .get_or_insert_with(HashMap::new)
                .insert("compact_prompt".to_string(), Value::String(compact.clone()));
        }
        // Close Codex's in-turn background path. `features.unified_exec`
        // (default **true** on Linux/macOS) swaps the one-shot `shell_command`
        // tool for the persistent-PTY `exec_command` / `write_stdin` pair:
        // `exec_command` returns a `session_id` while the process is still
        // running and `write_stdin` with empty `chars` polls it without
        // writing. That is a hand-rolled in-turn poller, and a VK turn is one
        // OS process group that is reaped at turn end
        // (`wiki/agent-process-lifecycle.md`), so it cannot outlive the turn
        // that created it. Disabling the feature falls back to `shell_command`;
        // the supported way to keep something running is the `spawn_poller`
        // MCP tool.
        //
        // `features.shell_tool` is deliberately left alone — turning that off
        // would disable ordinary command execution.
        //
        // Verified against the upstream source Cargo vendored for the
        // `codex-app-server-protocol` git pin `rust-v0.144.1` (see
        // `crates/executors/Cargo.toml`): `ThreadStartParams` /
        // `TurnStartParams` expose no tools allow/deny field, so this `config`
        // map is the only lever. `ConfigToml` itself has no
        // `serde(deny_unknown_fields)`, so `app-server --strict-config` is the
        // fail-loud boundary for a misspelling. The exact spelling is also
        // pinned by `unified_exec_feature_key_is_pinned_and_disabled`.
        //
        // No per-command *deadline* is set here, unlike the
        // `BASH_DEFAULT_TIMEOUT_MS` / `BASH_MAX_TIMEOUT_MS` pair VK sets for
        // Claude (`vk/603d-prevent-stuck-jo`). That is a **verified absence**,
        // not an oversight, and it must not be "fixed" with a guessed config
        // key. From the same vendored `rust-v0.144.1` source
        // (`44918ea10c0f99151c6710411b4322c2f5c96bea`):
        //
        // - `core/src/exec.rs:58` —
        //   `pub const DEFAULT_EXEC_COMMAND_TIMEOUT_MS: u64 = 10_000;`
        // - `core/src/tools/handlers/shell_spec.rs:171` — the `shell` tool's
        //   `timeout_ms` parameter, described to the model as "Maximum command
        //   runtime. Defaults to 10000 ms."
        // - `core/src/exec.rs:163` — `impl From<Option<u64>> for ExecExpiration`
        //   maps absent to `DefaultTimeout` and a supplied value straight to
        //   `Timeout(..)`.
        //
        // The default is a hard-coded `const`: `codex-rs/config.md` documents no
        // execution timeout and the only timeout keys under `codex-rs/config/src`
        // are MCP ones (`startup_timeout_sec`, `tool_timeout_sec`). There is no
        // identifier for VK to set, so per Constitution IX no rule ships.
        //
        // Codex is also much less exposed than Claude was: every exec carries an
        // expiration, the default is ten seconds rather than two minutes, and
        // there is no auto-background path that outlives the deadline. The
        // residual risk — a model-supplied `timeout_ms` is **not** clamped — is
        // one explicitly bounded call, not the open-ended block that caused the
        // incident. Re-verify when the pin moves; a release that adds a config
        // key would make a real control possible.
        config
            .get_or_insert_with(HashMap::new)
            .insert("features.unified_exec".to_string(), Value::Bool(false));
        if !matches!(approval_policy, None | Some(V2AskForApproval::Never)) {
            let map = config.get_or_insert_with(HashMap::new);
            map.insert(
                "features.default_mode_request_user_input".to_string(),
                Value::Bool(true),
            );
            map.insert(
                "suppress_unstable_features_warning".to_string(),
                Value::Bool(true),
            );
        }

        let (model, speed) = resolve_model(self.model.as_deref());
        let service_tier = speed.map(|speed| Some(speed.service_tier().to_string()));

        ThreadStartParams {
            model: model.map(|m| m.to_string()),
            cwd: Some(cwd.to_string_lossy().to_string()),
            approval_policy,
            sandbox,
            config,
            base_instructions: self.base_instructions.clone(),
            model_provider: self.model_provider.clone(),
            developer_instructions: compose_developer_instructions(
                self.developer_instructions.as_deref(),
            ),
            service_tier,
            ..Default::default()
        }
    }

    fn build_config_overrides(&self) -> Option<HashMap<String, Value>> {
        let mut overrides = HashMap::new();

        if let Some(effort) = &self.model_reasoning_effort {
            overrides.insert(
                "model_reasoning_effort".to_string(),
                Value::String(effort.as_ref().to_string()),
            );
        }

        if let Some(summary) = &self.model_reasoning_summary {
            overrides.insert(
                "model_reasoning_summary".to_string(),
                Value::String(summary.as_ref().to_string()),
            );
        }

        if let Some(format) = &self.model_reasoning_summary_format
            && format != &ReasoningSummaryFormat::None
        {
            overrides.insert(
                "model_reasoning_summary_format".to_string(),
                Value::String(format.as_ref().to_string()),
            );
        }

        if overrides.is_empty() {
            None
        } else {
            Some(overrides)
        }
    }

    async fn spawn_inner(
        &self,
        current_dir: &Path,
        command_parts: CommandParts,
        action: CodexSessionAction,
        resume_session: Option<&str>,
        env: &ExecutionEnv,
    ) -> Result<SpawnedChild, ExecutorError> {
        let params = self.build_thread_start_params(current_dir);
        let resume_session = resume_session.map(|s| s.to_string());

        self.spawn_app_server(
            current_dir,
            command_parts,
            env,
            move |client, _| async move {
                match action {
                    CodexSessionAction::Chat { prompt } => {
                        Self::launch_codex_agent(params, resume_session, prompt, client).await
                    }
                    CodexSessionAction::Review { target } => {
                        review::launch_codex_review(params, resume_session, target, client).await
                    }
                }
            },
        )
        .await
    }

    async fn launch_codex_agent(
        thread_start_params: ThreadStartParams,
        resume_session: Option<String>,
        combined_prompt: String,
        client: Arc<AppServerClient>,
    ) -> Result<(), ExecutorError> {
        // Serialize an up-front credential refresh across concurrent Codex
        // processes so a near-expired ChatGPT token is rotated exactly once,
        // before the turn, instead of racing (VAS-490). No-op for healthy
        // tokens and non-ChatGPT auth.
        if let Some(home) = codex_home() {
            auth_refresh::refresh_credentials_if_stale(&home, &client).await;
        }

        let account = client.get_account(false).await?;
        if account.requires_openai_auth && account.account.is_none() {
            return Err(ExecutorError::AuthRequired(
                "Codex authentication required".to_string(),
            ));
        }

        let (thread_id, resolved_model, resolved_effort) = match resume_session {
            None => {
                let response = client.thread_start(thread_start_params.clone()).await?;
                (
                    response.thread.id,
                    response.model,
                    response.reasoning_effort,
                )
            }
            Some(session_id) => {
                match client
                    .thread_fork(fork_params_from(
                        session_id.clone(),
                        thread_start_params.clone(),
                    ))
                    .await
                {
                    Ok(response) => {
                        tracing::debug!("forked thread, new thread_id={}", response.thread.id);
                        (
                            response.thread.id,
                            response.model,
                            response.reasoning_effort,
                        )
                    }
                    Err(error) => {
                        match classify_fork_rejection(&error, &session_id) {
                            Some(ForkRejection::LineageUnusable)
                                if rollout_exists_locally(&session_id) =>
                            {
                                // The leaf rollout exists but has lineage problems
                                // (e.g. paginated history without history_base).
                                // Read the history directly from the JSONL rollout
                                // and pass it to thread/resume, bypassing Codex's
                                // internal disk read that fails for paginated threads.
                                tracing::info!(
                                    thread_id = %session_id,
                                    "Codex thread has unusable lineage but leaf exists; reading history from rollout"
                                );

                                // Try to read history from the rollout file
                                let history = read_rollout_history_for_thread(&session_id);
                                let history_item_count = history.as_ref().map(|h| h.len());

                                tracing::info!(
                                    thread_id = %session_id,
                                    history_items = ?history_item_count,
                                    "Attempting thread/resume with history from local rollout"
                                );

                                match client
                                    .thread_resume(resume_params_from(
                                        session_id.clone(),
                                        thread_start_params.clone(),
                                        history,
                                    ))
                                    .await
                                {
                                    Ok(response) => {
                                        tracing::info!(
                                            thread_id = %response.thread.id,
                                            "Successfully resumed thread from local rollout history"
                                        );
                                        (
                                            response.thread.id,
                                            response.model,
                                            response.reasoning_effort,
                                        )
                                    }
                                    Err(resume_error) => {
                                        // Resume also failed (e.g., same lineage error
                                        // or other issue). Fall back to replacement thread.
                                        tracing::warn!(
                                            thread_id = %session_id,
                                            resume_error = %resume_error,
                                            "thread/resume failed for thread with unusable lineage; falling back to replacement thread"
                                        );
                                        let response =
                                            client.thread_start(thread_start_params).await?;
                                        tracing::warn!(
                                            missing_thread_id = %session_id,
                                            replacement_thread_id = %response.thread.id,
                                            "Started replacement thread after thread/resume failure"
                                        );
                                        (
                                            response.thread.id,
                                            response.model,
                                            response.reasoning_effort,
                                        )
                                    }
                                }
                            }
                            Some(ForkRejection::ConversationMissing)
                            | Some(ForkRejection::LineageUnusable) => {
                                // Either the rollout is genuinely missing, or lineage
                                // is unusable and the leaf is also absent. Start a
                                // replacement thread.
                                let response =
                                    client.thread_start(thread_start_params.clone()).await?;
                                tracing::warn!(
                                    missing_thread_id = %session_id,
                                    replacement_thread_id = %response.thread.id,
                                    "Codex conversation was missing; started a replacement in the same workspace"
                                );
                                (
                                    response.thread.id,
                                    response.model,
                                    response.reasoning_effort,
                                )
                            }
                            None => return Err(error),
                        }
                    }
                }
            }
        };

        client.set_resolved_model(resolved_model.clone());
        client.set_resolved_reasoning_effort(resolved_effort);
        client.register_session(&thread_id).await?;
        let collaboration_mode = client.initial_collaboration_mode()?;

        let turn_input = vec![UserInput::Text {
            text: combined_prompt,
            text_elements: vec![],
        }];

        client
            .turn_start_with_mode(
                thread_id.clone(),
                turn_input.clone(),
                Some(collaboration_mode.clone()),
            )
            .await?;

        Ok(())
    }

    /// Common boilerplate for spawning a Codex app server process
    /// Handles process spawning, stdout/stderr piping, exit signal handling, client initialization, and error logging.
    /// Delegates the actual Codex session logic to the provided `task` closure.
    async fn spawn_app_server<F, Fut>(
        &self,
        current_dir: &Path,
        command_parts: CommandParts,
        env: &ExecutionEnv,
        task: F,
    ) -> Result<SpawnedChild, ExecutorError>
    where
        F: FnOnce(Arc<AppServerClient>, ExitSignalSender) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<(), ExecutorError>> + Send + 'static,
    {
        let (program_path, args) = command_parts.into_resolved().await?;

        let mut process = Command::new(program_path);
        process
            .kill_on_drop(true)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .current_dir(current_dir)
            .env("NPM_CONFIG_LOGLEVEL", "error")
            .env("NODE_NO_WARNINGS", "1")
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "error")
            .args(&args);

        let execution_env = env.clone().with_profile(&self.cmd);
        let config_home = execution_env
            .get("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(codex_home);
        if let Some(home) = config_home
            && let Ok(content) = tokio::fs::read_to_string(home.join("config.toml")).await
            && let Ok(mut document) = content.parse::<toml::Table>()
        {
            for override_value in crate::mcp_config::forward_codex_workspace_origin(&mut document) {
                process.arg("-c").arg(override_value);
            }
        }
        execution_env.apply_to_command(&mut process);

        let mut child = process.group_spawn_no_window()?;

        let child_stdout = child.inner().stdout.take().ok_or_else(|| {
            ExecutorError::Io(std::io::Error::other("Codex app server missing stdout"))
        })?;
        let child_stdin = child.inner().stdin.take().ok_or_else(|| {
            ExecutorError::Io(std::io::Error::other("Codex app server missing stdin"))
        })?;

        let new_stdout = create_stdout_pipe_writer(&mut child)?;
        let (exit_signal_tx, exit_signal_rx) = tokio::sync::oneshot::channel();
        let (mcp_refresh_tx, mcp_refresh_rx) = tokio::sync::oneshot::channel();
        let cancel = tokio_util::sync::CancellationToken::new();

        let auto_approve = matches!(
            (&self.sandbox, &self.ask_for_approval),
            (Some(SandboxMode::DangerFullAccess), None)
        );
        let plan_mode = self.plan;
        let approvals = self.approvals.clone();
        let repo_context = env.repo_context.clone();
        let commit_reminder = env.commit_reminder;
        let commit_reminder_prompt = env.commit_reminder_prompt.clone();
        let cancel_for_task = cancel.clone();

        tokio::spawn(async move {
            let exit_signal_tx = ExitSignalSender::new(exit_signal_tx);
            let log_writer = LogWriter::new(new_stdout);

            // Initialize the AppServerClient
            let client = AppServerClient::new(
                log_writer.clone(),
                approvals,
                auto_approve,
                plan_mode,
                repo_context,
                commit_reminder,
                commit_reminder_prompt,
                cancel_for_task.clone(),
            );
            let rpc_peer = JsonRpcPeer::spawn(
                child_stdin,
                child_stdout,
                client.clone(),
                exit_signal_tx.clone(),
                cancel_for_task,
            );
            client.connect(rpc_peer);

            let result = async {
                client.initialize().await?;
                task(client.clone(), exit_signal_tx.clone()).await?;
                // Publish the control only after thread/turn startup, so a
                // pending refresh cannot be confirmed against the pre-turn
                // global inventory.
                let _ = mcp_refresh_tx.send(McpRefreshHandle(client));
                Ok(())
            }
            .await;

            if let Err(err) = result {
                match &err {
                    ExecutorError::Io(io_err)
                        if io_err.kind() == std::io::ErrorKind::BrokenPipe =>
                    {
                        // Broken pipe likely means the parent process exited, so we can ignore it
                        return;
                    }
                    ExecutorError::AuthRequired(message) => {
                        log_writer
                            .log_raw(&Error::auth_required(message.clone()).raw())
                            .await
                            .ok();
                        exit_signal_tx
                            .send_exit_signal(ExecutorExitResult::Failure)
                            .await;
                        return;
                    }
                    _ => {
                        tracing::error!("Codex spawn error: {}", err);
                        log_writer
                            .log_raw(&Error::launch_error(err.to_string()).raw())
                            .await
                            .ok();
                    }
                }
                exit_signal_tx
                    .send_exit_signal(ExecutorExitResult::Failure)
                    .await;
            }
        });

        Ok(SpawnedChild {
            child,
            exit_signal: Some(exit_signal_rx),
            cancel: Some(cancel),
            // Phase 1: substrate only — not yet kept warm across turns. Codex
            // warm reuse requires decoupling `turn/completed` from the reader-loop
            // teardown — see specs/vk/826e-coding-agent-war/research.md (Phase 3).
            keep_warm: false,
            warm_reuse: None,
            mcp_refresh: Some(mcp_refresh_rx),
        })
    }
}
