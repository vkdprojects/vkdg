use super::*;
use vkdg_connections::AuthKind;

// Refutes sending gzip to a custom proxy or changing the OAuth identity/cache-control JSON
// while preparing transport compression. Preparation must still expose the plain JSON to metering.
#[test]
fn request_gzip_keeps_oauth_headers_identity_and_the_clients_prompt() {
    for (provider, expected_url, expected_gzip) in [
        (
            ProviderKind::Anthropic,
            "https://api.anthropic.com/v1/messages",
            true,
        ),
        (
            ProviderKind::Custom {
                base_url: "https://compatible.test".into(),
            },
            "https://compatible.test/v1/messages",
            false,
        ),
    ] {
        let config = ConnectionConfig {
            id: vkdg_core::ConnectionId("c".into()),
            provider,
            auth: AuthKind::ApiKey {
                env_var: "UNUSED".into(),
            },
            models: vec!["claude-*".into()],
            max_concurrent: 1,
            weight: 1,
            tags: vec![],
            endpoint: None,
            capabilities: vkdg_operations::CapabilitySet::default(),
        };
        let operation = Operation::Conversation(ConversationRequest {
            model: "claude-sonnet-5-5".into(),
            system: Some("Preserve ação and tools.".into()),
            stream: true,
            ..Default::default()
        });
        let prepared = ClaudeCodeAdapter
            .prepare(&operation, &config, &Credential::bearer("fixture-token"))
            .unwrap();
        assert_eq!(prepared.url, expected_url);
        assert_eq!(prepared.request_gzip, expected_gzip);
        assert!(prepared.is_streaming);
        assert_eq!(
            prepared.headers[http::header::AUTHORIZATION],
            "Bearer fixture-token"
        );
        assert_eq!(prepared.headers["anthropic-beta"], OAUTH_BETA);
        assert!(!prepared
            .headers
            .contains_key(http::header::CONTENT_ENCODING));
        let body: Value = serde_json::from_slice(&prepared.body).unwrap();
        assert_eq!(body["model"], "claude-sonnet-5-5");
        assert_eq!(body["stream"], true);
        assert_eq!(body["system"][0]["text"], CLAUDE_CODE_IDENTITY);
        assert_eq!(body["system"][1]["text"], "Preserve ação and tools.");
        assert_eq!(
            body["system"][1]["cache_control"],
            json!({"type":"ephemeral"})
        );
    }
}
