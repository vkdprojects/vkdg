//! VKDG provider plugin: claude-code
//! Anthropic Messages format over OAuth 2.0 (Authorization Code + PKCE).

use std::collections::HashMap;

use bytes::Bytes;
use futures::future::BoxFuture;
use http::HeaderMap;
use serde_json::{json, Value};
use vkdg_connections::{ConnectionConfig, ProviderKind};
use vkdg_operations::{ConversationRequest, Operation};
use vkdg_provider_sdk::{
    Credential, OAuthConfig, OAuthFlow, OAuthProvider, PreparedRequest, ProviderAdapter,
    ProviderError, TokenPair,
};

mod catalog;
#[cfg(all(test, target_os = "linux"))]
mod fixture;
#[cfg(test)]
mod request_tests;
mod usage;

pub struct ClaudeCodeAdapter;

impl ProviderAdapter for ClaudeCodeAdapter {
    fn oauth(&self) -> Option<&dyn OAuthProvider> {
        Some(self)
    }

    fn model_catalog(&self) -> Option<&dyn vkdg_provider_sdk::ModelCatalog> {
        Some(&catalog::ClaudeCodeCatalog)
    }

    fn usage(&self) -> Option<&dyn vkdg_provider_sdk::UsageProvider> {
        Some(&usage::ClaudeCodeUsage)
    }

    /// Login, refresh, usage and model discovery are all built with `account_http_client`, so
    /// every call for an account leaves from the address assigned to it.
    fn supports_account_outbound_ip(&self) -> bool {
        true
    }

    fn id(&self) -> &'static str {
        "claude-code"
    }

    fn display_name(&self) -> &'static str {
        "Claude Code"
    }

    fn wire_format(&self, _config: &ConnectionConfig) -> Option<vkdg_operations::WireFormat> {
        Some(vkdg_operations::WireFormat::AnthropicMessages)
    }

    fn default_models(&self) -> Vec<String> {
        vec!["claude-*".into()]
    }

    fn meta(&self) -> vkdg_provider_sdk::ProviderMeta {
        vkdg_provider_sdk::ProviderMeta {
            icon_char: 'C',
            icon_color: "#CC785C",
            category: vkdg_provider_sdk::ProviderCategory::OauthIde,
            site_url: Some("https://claude.ai"),
            description: Some("Anthropic Claude Code — OAuth coding agent."),
        }
    }

    fn prepare(
        &self,
        operation: &Operation,
        config: &ConnectionConfig,
        credential: &Credential,
    ) -> Result<PreparedRequest, ProviderError> {
        let token = credential.token.as_str();
        let Operation::Conversation(req) = operation else {
            return Err(ProviderError::UnsupportedOperation);
        };

        let body = build_body(req);
        let url = format!("{}/v1/messages", base_url(config));

        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::AUTHORIZATION,
            format!("Bearer {token}")
                .parse()
                .unwrap_or_else(|_| http::HeaderValue::from_static("invalid")),
        );
        headers.insert(
            "anthropic-version",
            http::HeaderValue::from_static(ANTHROPIC_VERSION),
        );
        headers.insert("anthropic-beta", http::HeaderValue::from_static(OAUTH_BETA));
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );

        Ok(PreparedRequest {
            request_gzip: vkdg_provider_sdk::anthropic_messages::supports_request_gzip(&url),
            url,
            headers,
            body,
            is_streaming: req.stream,
        })
    }
}

/// `anthropic-version` and the OAuth beta flag every subscription-token call sends.
const ANTHROPIC_VERSION: &str = "2023-06-01";
const OAUTH_BETA: &str = "oauth-2025-04-20";

/// Public OAuth `client_id` for the Claude Code CLI.
/// This is a public value — the same one the official `Claude Code CLI` ships in
/// its binary and that the Anthropic `OAuth` flow is designed to accept from any
/// `PKCE` public client. Source: `OmniRoute` `open-sse/utils/publicCreds.ts`.
const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const CLAUDE_REDIRECT_URI_DEFAULT: &str = "https://platform.claude.com/oauth/code/callback";

fn claude_redirect_uri() -> String {
    std::env::var("CLAUDE_CODE_REDIRECT_URI").unwrap_or_else(|_| CLAUDE_REDIRECT_URI_DEFAULT.into())
}
const CLAUDE_TOKEN_URL: &str = "https://api.anthropic.com/v1/oauth/token";
const CLAUDE_AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
const CLAUDE_BOOTSTRAP_URL: &str = "https://api.anthropic.com/api/claude_cli/bootstrap";
const CLAUDE_SCOPES: [&str; 5] = [
    "org:create_api_key",
    "user:profile",
    "user:inference",
    "user:sessions:claude_code",
    "user:mcp_servers",
];

/// Where the OAuth calls go. Production uses [`Endpoints::ANTHROPIC`]; tests point it at a local
/// fixture.
struct Endpoints<'a> {
    token: &'a str,
    bootstrap: &'a str,
}

impl Endpoints<'static> {
    const ANTHROPIC: Self = Self {
        token: CLAUDE_TOKEN_URL,
        bootstrap: CLAUDE_BOOTSTRAP_URL,
    };
}

impl OAuthProvider for ClaudeCodeAdapter {
    fn login_methods(&self) -> Vec<vkdg_provider_sdk::LoginMethod> {
        use vkdg_provider_sdk::LoginMethod;
        vec![LoginMethod {
            id: "pkce".into(),
            label: "Sign in with Claude".into(),
            flow: vkdg_provider_sdk::OAuthFlow::AuthorizationCodePkce,
            hint: Some("Opens a popup to claude.ai — completes automatically.".into()),
            icon_char: Some('C'),
            fields: vec![],
        }]
    }

    fn oauth_config(&self) -> OAuthConfig {
        let mut extra_auth_params = HashMap::new();
        // claude.ai requires this sentinel to distinguish PKCE requests.
        extra_auth_params.insert("code".into(), "true".into());
        OAuthConfig {
            flow: OAuthFlow::AuthorizationCodePkce,
            authorize_url: Some(CLAUDE_AUTHORIZE_URL.into()),
            token_url: CLAUDE_TOKEN_URL.into(),
            client_id: std::env::var("CLAUDE_OAUTH_CLIENT_ID")
                .unwrap_or_else(|_| CLAUDE_CLIENT_ID.into()),
            scopes: CLAUDE_SCOPES.iter().map(|s| (*s).to_owned()).collect(),
            redirect_uri: Some(claude_redirect_uri()),
            extra_auth_params,
        }
    }

    fn start_pkce_login<'a>(
        &'a self,
        _method: &'a str,
        params: &'a vkdg_provider_sdk::LoginParams,
    ) -> BoxFuture<'a, Result<vkdg_provider_sdk::PkceAuthorization, ProviderError>> {
        Box::pin(async move {
            let redirect_uri = match params.get("redirect_uri").filter(|u| !u.is_empty()) {
                Some(uri) => vkdg_provider_sdk::validated_loopback_redirect(uri)?,
                None => claude_redirect_uri(),
            };
            vkdg_provider_sdk::build_pkce_authorization(&self.oauth_config(), &redirect_uri)
        })
    }

    fn finish_pkce_login<'a>(
        &'a self,
        _method: &'a str,
        state: &'a vkdg_provider_sdk::LoginState,
        code: &'a str,
    ) -> BoxFuture<'a, Result<vkdg_provider_sdk::LoginResult, ProviderError>> {
        Box::pin(async move {
            let verifier = state.get("code_verifier").cloned().unwrap_or_default();
            let original_state = state.get("state").cloned().unwrap_or_default();
            // Must repeat the authorize `redirect_uri` verbatim.
            let redirect_uri = state
                .get("redirect_uri")
                .cloned()
                .unwrap_or_else(claude_redirect_uri);
            let (auth_code, code_state) = vkdg_provider_sdk::parse_pkce_callback(code)?;
            let code_state = code_state.unwrap_or_default();
            finish_exchange(
                &Endpoints::ANTHROPIC,
                state,
                verifier,
                original_state,
                redirect_uri,
                auth_code,
                code_state,
            )
            .await
        })
    }

    fn refresh_token<'a>(
        &'a self,
        refresh_token: &'a str,
        extra: &'a HashMap<String, String>,
    ) -> BoxFuture<'a, Result<TokenPair, ProviderError>> {
        Box::pin(refresh(CLAUDE_TOKEN_URL, refresh_token, extra))
    }
}

/// Refresh `refresh_token` at `token_url`.
///
/// `extra` is the account's persisted data. Its `outbound_ip`, when the operator assigned one, is
/// the address every call for the account leaves from, the refresh included, so Anthropic never
/// sees one account from two places.
async fn refresh(
    token_url: &str,
    refresh_token: &str,
    extra: &HashMap<String, String>,
) -> Result<TokenPair, ProviderError> {
    let client_id =
        std::env::var("CLAUDE_OAUTH_CLIENT_ID").unwrap_or_else(|_| CLAUDE_CLIENT_ID.into());
    let client = vkdg_provider_sdk::account_http_client(extra)?;
    let resp = client
        .post(token_url)
        .json(&json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
            "client_id": client_id,
        }))
        .send()
        .await
        .map_err(|e| vkdg_provider_sdk::account_http_error(&e))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        // A rejected grant is permanent: the upstream revoked or expired the refresh
        // token itself, so no retry can succeed. Classified like kiro's
        // `refresh_failure`: the credential manager parks the account (the console
        // shows `needs_login`) until a new sign-in. Anything else stays retryable.
        let grant_rejected =
            status.as_u16() == 401 || (status.as_u16() == 400 && body.contains("invalid_grant"));
        return Err(if grant_rejected {
            ProviderError::CredentialRevoked {
                status: status.as_u16(),
                message: format!("HTTP {status}: {body}"),
            }
        } else {
            ProviderError::TokenRefresh(format!("HTTP {status}: {body}"))
        });
    }
    let json: Value = resp
        .json()
        .await
        .map_err(|e| ProviderError::Serialization(e.to_string()))?;
    Ok(TokenPair {
        access_token: json["access_token"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        refresh_token: json["refresh_token"].as_str().map(str::to_string),
        expires_in_secs: json["expires_in"].as_u64(),
        extra: HashMap::new(),
    })
}

/// Exchange an authorization code for tokens, then enrich with bootstrap data.
///
/// `egress` is the login state. When it carries an `outbound_ip` (a reconnect of an account that
/// has one) both calls leave from that address, as every later call for the account does.
async fn finish_exchange(
    endpoints: &Endpoints<'_>,
    egress: &HashMap<String, String>,
    verifier: String,
    original_state: String,
    redirect_uri: String,
    auth_code: String,
    code_state: String,
) -> Result<vkdg_provider_sdk::LoginResult, ProviderError> {
    let client_id =
        std::env::var("CLAUDE_OAUTH_CLIENT_ID").unwrap_or_else(|_| CLAUDE_CLIENT_ID.into());
    let effective_state = if code_state.is_empty() {
        &original_state
    } else {
        &code_state
    };

    let client = vkdg_provider_sdk::account_http_client(egress)?;
    let resp = client
        .post(endpoints.token)
        .json(&json!({
            "code": auth_code,
            "state": effective_state,
            "grant_type": "authorization_code",
            "client_id": client_id,
            "redirect_uri": redirect_uri,
            "code_verifier": verifier,
        }))
        .send()
        .await
        .map_err(|e| vkdg_provider_sdk::account_http_error(&e))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(ProviderError::TokenRefresh(format!(
            "token exchange HTTP {status}: {body}"
        )));
    }
    let tokens: Value = resp
        .json()
        .await
        .map_err(|e| ProviderError::Serialization(e.to_string()))?;

    let access_token = tokens["access_token"]
        .as_str()
        .unwrap_or_default()
        .to_string();

    // Post-exchange: fetch bootstrap data (email, org) — best-effort.
    let mut extra: HashMap<String, String> = HashMap::new();
    if let Ok(bs_resp) = client
        .get(endpoints.bootstrap)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("User-Agent", "claude-cli/2.1.280.096 (external, cli)")
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
    {
        if let Ok(bs) = bs_resp.json::<Value>().await {
            let acct = &bs["oauth_account"];
            if let Some(email) = acct["account_email"].as_str() {
                extra.insert("account_email".into(), email.into());
            }
            if let Some(uuid) = acct["account_uuid"].as_str() {
                extra.insert("account_uuid".into(), uuid.into());
            }
            if let Some(org) = acct["organization_uuid"].as_str() {
                extra.insert("organization_uuid".into(), org.into());
            }
            if let Some(org_name) = acct["organization_name"].as_str() {
                extra.insert("organization_name".into(), org_name.into());
            }
        }
    }

    let label = extra.get("account_email").cloned().unwrap_or_default();

    Ok(vkdg_provider_sdk::LoginResult {
        tokens: TokenPair {
            access_token,
            refresh_token: tokens["refresh_token"].as_str().map(str::to_string),
            expires_in_secs: tokens["expires_in"].as_u64(),
            extra,
        },
        label,
    })
}

fn base_url(config: &ConnectionConfig) -> String {
    match &config.provider {
        ProviderKind::Custom { base_url } => base_url.clone(),
        _ => "https://api.anthropic.com".into(),
    }
}

/// First system block Anthropic requires on subscription OAuth requests.
const CLAUDE_CODE_IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

/// Anthropic spells versions with dashes (`claude-sonnet-4-6`, `claude-3-5-haiku`);
/// Kiro and some clients use dots (`claude-sonnet-4.6`). A dot between two digits
/// becomes a dash, so a dotted name asks for the same model instead of a 404.
/// Dated suffixes (`-20250929`) and names that are not Claude's are left alone.
fn anthropic_model_id(model: &str) -> std::borrow::Cow<'_, str> {
    if !model.starts_with("claude") || !model.contains('.') {
        return model.into();
    }
    let chars: Vec<char> = model.chars().collect();
    let mut out = String::with_capacity(model.len());
    for (i, &c) in chars.iter().enumerate() {
        let between_digits = c == '.'
            && i > 0
            && chars[i - 1].is_ascii_digit()
            && chars.get(i + 1).is_some_and(char::is_ascii_digit);
        out.push(if between_digits { '-' } else { c });
    }
    out.into()
}

fn build_body(req: &ConversationRequest) -> Bytes {
    let model = vkdg_provider_sdk::upstream_model(req, "claude-opus-4-5");
    let model = anthropic_model_id(model);
    // A subscription (OAuth) token is only accepted for Claude Code traffic:
    // without this exact first system block Anthropic answers 429
    // rate_limit_error. The client's own system prompt follows it untouched.
    vkdg_provider_sdk::anthropic_messages::messages_body(req, &model, Some(CLAUDE_CODE_IDENTITY))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use sha2::{Digest, Sha256};

    fn b64u_decode(s: &str) -> Vec<u8> {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(s)
            .expect("base64url")
    }

    fn start(
        params: &[(&str, &str)],
    ) -> Result<vkdg_provider_sdk::PkceAuthorization, ProviderError> {
        let params: vkdg_provider_sdk::LoginParams = params
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        futures::executor::block_on(ClaudeCodeAdapter.start_pkce_login("pkce", &params))
    }

    fn query(url: &str) -> HashMap<String, String> {
        reqwest::Url::parse(url)
            .expect("authorize url")
            .query_pairs()
            .into_owned()
            .collect()
    }

    /// claude.ai answers "Invalid request format" on Authorize when `state`
    /// carries less entropy than the official CLI sends (32 bytes, 43 chars).
    /// Observed against the live endpoint: 22-char state rejected, 43-char accepted.
    #[test]
    fn state_has_32_bytes_and_challenge_is_s256_of_verifier() {
        let auth = start(&[]).unwrap();
        let q = query(&auth.authorize_url);

        assert_eq!(b64u_decode(&q["state"]).len(), 32, "state: {}", q["state"]);
        assert_eq!(auth.state["state"], q["state"]);

        let verifier = &auth.state["code_verifier"];
        let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        assert_eq!(q["code_challenge"], expected);
        assert_eq!(q["code_challenge_method"], "S256");
    }

    /// `prompt=login` bounces a signed-in browser to the login page.
    #[test]
    fn authorize_url_does_not_force_reauthentication() {
        let q = query(&start(&[]).unwrap().authorize_url);
        assert!(!q.contains_key("prompt"), "prompt={:?}", q.get("prompt"));
    }

    #[test]
    fn default_redirect_is_the_manual_code_page() {
        let auth = start(&[]).unwrap();
        let q = query(&auth.authorize_url);
        assert_eq!(q["redirect_uri"], CLAUDE_REDIRECT_URI_DEFAULT);
        assert_eq!(auth.state["redirect_uri"], CLAUDE_REDIRECT_URI_DEFAULT);
    }

    /// The token exchange must repeat the authorize `redirect_uri` verbatim, so
    /// the one used at start has to travel in the login state.
    #[test]
    fn loopback_redirect_is_used_and_remembered_for_the_exchange() {
        for uri in [
            "http://localhost:9090/callback",
            "http://127.0.0.1:54545/callback",
        ] {
            let auth = start(&[("redirect_uri", uri)]).unwrap();
            assert_eq!(query(&auth.authorize_url)["redirect_uri"], uri);
            assert_eq!(auth.state["redirect_uri"], uri);
        }
    }

    /// A browser-supplied redirect must not be able to send the authorization
    /// code to a host the operator does not control.
    #[test]
    fn only_loopback_callback_redirects_are_accepted() {
        for uri in [
            "https://evil.example/callback",
            "http://localhost.evil.example:9090/callback",
            "http://localhost@evil.example/callback",
            "https://localhost:9090/callback",
            "http://localhost:9090/other",
            "http://localhost:9090/callback?next=https://evil.example",
            "http://localhost:9090/callback#frag",
            "javascript:alert(1)",
            "not a url",
        ] {
            assert!(
                matches!(
                    start(&[("redirect_uri", uri)]),
                    Err(ProviderError::Config(_))
                ),
                "{uri} must be rejected"
            );
        }
    }
}

#[cfg(test)]
mod paste_tests {
    use vkdg_provider_sdk::parse_pkce_callback;

    /// The manual page shows `code#state`; users also paste the whole callback
    /// URL or just the code. All three must yield the same pair.
    #[test]
    fn pasted_code_forms_yield_code_and_state() {
        for (pasted, code, state) in [
            ("abc123#st4te", "abc123", Some("st4te")),
            ("  abc123#st4te\n", "abc123", Some("st4te")),
            (
                "http://localhost:9090/callback?code=abc123&state=st4te",
                "abc123",
                Some("st4te"),
            ),
            (
                "https://platform.claude.com/oauth/code/callback?code=abc123&state=st4te",
                "abc123",
                Some("st4te"),
            ),
            ("abc123", "abc123", None),
        ] {
            let (c, s) = parse_pkce_callback(pasted).unwrap();
            assert_eq!(c.as_str(), code, "{pasted:?}");
            assert_eq!(s.as_deref(), state, "{pasted:?}");
        }
    }
}

#[cfg(test)]
mod body_tests {
    use super::*;
    use vkdg_operations::{Message, MessageContent, Role, ToolChoice};

    const IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

    fn body(system: Option<&str>) -> Value {
        let req = ConversationRequest {
            model: "claude-sonnet-4-5".into(),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("hi".into()),
            }],
            system: system.map(str::to_owned),
            ..Default::default()
        };
        serde_json::from_slice(&build_body(&req)).unwrap()
    }

    /// Anthropic answers an OAuth subscription token with `429 rate_limit_error`
    /// unless the first system block is exactly the Claude Code identity; with it
    /// the same request returns 200 (checked live against api.anthropic.com).
    /// The gateway then reported "no eligible connection" because the 429 put the
    /// connection in cooldown.
    #[test]
    fn system_starts_with_the_claude_code_identity_block() {
        let v = body(None);
        assert_eq!(v["system"], json!([{ "type": "text", "text": IDENTITY }]));
    }

    #[test]
    fn the_clients_system_prompt_follows_the_identity_block_unchanged() {
        let v = body(Some("Be brief."));
        // The identity stays first and unmarked; with no client marker anywhere the
        // default policy puts its breakpoint on the client's own block.
        assert_eq!(
            v["system"],
            json!([
                { "type": "text", "text": IDENTITY },
                { "type": "text", "text": "Be brief.", "cache_control": { "type": "ephemeral" } },
            ])
        );
    }

    fn body_with_thinking(thinking: Option<vkdg_operations::ThinkingRequest>) -> Value {
        let req = ConversationRequest {
            model: "claude-sonnet-4-5".into(),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("hi".into()),
            }],
            max_tokens: Some(4000),
            thinking,
            ..Default::default()
        };
        serde_json::from_slice(&build_body(&req)).unwrap()
    }

    // The client asked for extended thinking and the plugin dropped it, so the
    // reply had no thinking block and the budget was never honoured.
    #[test]
    fn requested_thinking_budget_reaches_anthropic() {
        let v = body_with_thinking(Some(vkdg_operations::ThinkingRequest {
            budget_tokens: Some(2048),
            effort: None,
        }));
        assert_eq!(
            v["thinking"],
            json!({ "type": "enabled", "budget_tokens": 2048 })
        );
    }

    #[test]
    fn no_thinking_request_sends_no_thinking_field() {
        assert!(body_with_thinking(None).get("thinking").is_none());
    }

    // An OpenAI-style effort has no budget; it maps to the budget of its level
    // (high 32768) instead of always the 1024 minimum, so `low` and `high` differ.
    #[test]
    fn effort_without_budget_maps_to_the_budget_of_its_level() {
        for (effort, budget) in [("low", 4096), ("high", 32_768)] {
            let v = body_with_thinking(Some(vkdg_operations::ThinkingRequest {
                budget_tokens: None,
                effort: Some(effort.into()),
            }));
            assert_eq!(
                v["thinking"],
                json!({ "type": "enabled", "budget_tokens": budget }),
                "{effort}"
            );
        }
    }

    // The subscription path serves Claude 5: there the depth control is
    // `output_config.effort` next to adaptive thinking, not a budget.
    #[test]
    fn effort_reaches_claude_five_as_output_config() {
        let req = ConversationRequest {
            model: "claude-opus-5.5".into(),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("hi".into()),
            }],
            max_tokens: Some(4000),
            thinking: Some(vkdg_operations::ThinkingRequest {
                budget_tokens: None,
                effort: Some("low".into()),
            }),
            ..Default::default()
        };
        let v: Value = serde_json::from_slice(&build_body(&req)).unwrap();
        assert_eq!(v["model"], "claude-opus-5-5");
        assert_eq!(
            v["thinking"],
            json!({ "type": "adaptive", "display": "summarized" })
        );
        assert_eq!(v["output_config"], json!({ "effort": "low" }));
    }

    // Defeat: the identity gate lost when the new tool/limit fields are present,
    // a glob model sent upstream, or no max_tokens (Anthropic: 400).
    #[test]
    fn identity_gate_survives_tools_and_missing_limits() {
        let req = ConversationRequest {
            model: "claude-*".into(),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("hi".into()),
            }],
            tools: vec![vkdg_operations::Tool {
                name: "read".into(),
                description: None,
                input_schema: json!({ "type": "object" }),
                cache_control: None,
            }],
            tool_choice: Some(ToolChoice::Named("read".into())),
            stop_sequences: vec!["END".into()],
            ..Default::default()
        };
        let v: Value = serde_json::from_slice(&build_body(&req)).unwrap();
        assert_eq!(v["model"], "claude-opus-4-5");
        assert_eq!(v["max_tokens"], 8192);
        assert_eq!(v["system"], json!([{ "type": "text", "text": IDENTITY }]));
        assert_eq!(v["tool_choice"], json!({ "type": "tool", "name": "read" }));
        assert_eq!(v["stop_sequences"], json!(["END"]));
    }

    fn sent_model(model: &str) -> String {
        let req = ConversationRequest {
            model: model.into(),
            messages: vec![Message {
                role: Role::User,
                content: MessageContent::Text("hi".into()),
            }],
            ..Default::default()
        };
        let v: Value = serde_json::from_slice(&build_body(&req)).unwrap();
        v["model"].as_str().unwrap().to_owned()
    }

    // Kiro spells versions with dots and a client may ask for that name; Anthropic
    // 404s on it. Refutes sending the model verbatim, and a blanket '.'->'-'
    // rewrite that would also mangle the rest of the name.
    #[test]
    fn dotted_claude_versions_go_upstream_with_dashes() {
        for (asked, sent) in [
            ("claude-sonnet-4.6", "claude-sonnet-4-6"),
            ("claude-3.5-haiku", "claude-3-5-haiku"),
            ("claude-opus-4.1", "claude-opus-4-1"),
        ] {
            assert_eq!(sent_model(asked), sent, "{asked}");
        }
    }

    // Refutes touching names that are already right or are not Claude's: dated
    // suffixes, dash-only versions, and a dot that is not between two digits.
    #[test]
    fn other_names_are_sent_unchanged() {
        for name in [
            "claude-sonnet-4-5-20250929",
            "claude-sonnet-4-6",
            "claude-haiku-4-5",
            "gpt-5.6-mini",
            "deepseek-3.2",
            "claude-x.y",
            "claude-4.",
        ] {
            assert_eq!(sent_model(name), name, "{name}");
        }
    }
}

/// The login exchange and the token refresh leave from the account's own source address, so
/// Anthropic never sees one account from two places. Linux answers for the whole 127.0.0.0/8
/// block, which makes 127.0.0.2 and 127.0.0.3 two bindable source addresses.
#[cfg(all(test, target_os = "linux"))]
mod egress_tests {
    use std::net::IpAddr;

    use super::*;
    use crate::fixture::Fixture;

    const TOKENS: &str = r#"{"access_token":"at-new","refresh_token":"rt-new","expires_in":3600}"#;
    const BOOTSTRAP: &str = r#"{"oauth_account":{"account_email":"dev@example.com","account_uuid":"u-1","organization_uuid":"o-1","organization_name":"Org"}}"#;

    fn assigned(address: &str) -> HashMap<String, String> {
        HashMap::from([("outbound_ip".to_owned(), address.to_owned())])
    }

    fn ip(address: &str) -> IpAddr {
        address.parse().unwrap()
    }

    // Refutes a refresh that leaves from the default route (or through one shared pool) while the
    // account's requests leave from its own address. Two assigned accounts and an unassigned one,
    // interleaved, must each keep their own origin.
    #[tokio::test]
    async fn refresh_leaves_from_the_accounts_own_address() {
        let fixture = Fixture::start(&[("/oauth/token", TOKENS)]).await;
        let url = format!("{}/oauth/token", fixture.base_url());

        for extra in [
            assigned("127.0.0.2"),
            assigned("127.0.0.3"),
            HashMap::new(),
            assigned("127.0.0.2"),
        ] {
            let pair = refresh(&url, "rt-old", &extra).await.unwrap();
            assert_eq!(pair.access_token, "at-new");
            assert_eq!(pair.refresh_token.as_deref(), Some("rt-new"));
            assert_eq!(pair.expires_in_secs, Some(3600));
            assert!(!pair.extra.contains_key("outbound_ip"));
        }
        assert_eq!(
            fixture.peers(),
            [
                ip("127.0.0.2"),
                ip("127.0.0.3"),
                ip("127.0.0.1"),
                ip("127.0.0.2")
            ]
        );
    }

    // Refutes a refresh that falls back to the default route when the account's address cannot be
    // used: nothing may be sent, and the failure must say why.
    #[tokio::test]
    async fn an_unusable_address_fails_the_refresh_without_sending_it() {
        let fixture = Fixture::start(&[("/oauth/token", TOKENS)]).await;
        let url = format!("{}/oauth/token", fixture.base_url());

        let refused = refresh(&url, "rt", &assigned("not-an-ip")).await;
        assert!(
            matches!(refused, Err(ProviderError::Config(_))),
            "{refused:?}"
        );

        // An address this host does not own (TEST-NET-1): the bind fails and the error says so.
        match refresh(&url, "rt", &assigned("192.0.2.77")).await {
            Err(ProviderError::Http(message)) => {
                assert!(message.contains("tcp bind local error"), "{message}");
            }
            other => panic!("expected a bind failure, got {other:?}"),
        }
        assert!(
            fixture.paths().is_empty(),
            "no request may leave by another address"
        );
    }

    // Plausible wrong impl refuted: a refresh whose grant was rejected, classified as a
    // transient failure, was retried on every request for days (the account served 253
    // wasted 401 attempts in one day) while the console kept showing it as active. The
    // opposite wrong impl, parking every failure as revoked, would disable healthy
    // accounts on a passing 5xx or a malformed 400. Only a rejected grant parks.
    #[tokio::test]
    async fn a_rejected_grant_parks_the_account_and_transient_failures_stay_retryable() {
        let revoked = Fixture::start_status(&[(
            "/oauth/token",
            400,
            r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#,
        )])
        .await;
        let url = format!("{}/oauth/token", revoked.base_url());
        let err = refresh(&url, "rt", &assigned("127.0.0.2"))
            .await
            .expect_err("a rejected grant is a failure");
        match err {
            ProviderError::CredentialRevoked { status, message } => {
                assert_eq!(status, 400);
                assert!(message.contains("invalid_grant"), "{message}");
            }
            other => panic!("a rejected grant must park, got {other:?}"),
        }

        let unauthorized =
            Fixture::start_status(&[("/oauth/token", 401, r#"{"error":"unauthorized"}"#)]).await;
        let url = format!("{}/oauth/token", unauthorized.base_url());
        let err = refresh(&url, "rt", &HashMap::new())
            .await
            .expect_err("an unauthorized token endpoint is a failure");
        assert!(
            matches!(err, ProviderError::CredentialRevoked { status: 401, .. }),
            "a 401 from the token endpoint must park: {err:?}"
        );

        for (status, body) in [
            (500u16, r#"{"error":"internal"}"#),
            (503, r#"{"error":"unavailable"}"#),
            (400, r#"{"error":"invalid_request"}"#),
        ] {
            let fixture = Fixture::start_status(&[("/oauth/token", status, body)]).await;
            let url = format!("{}/oauth/token", fixture.base_url());
            let err = refresh(&url, "rt", &HashMap::new())
                .await
                .expect_err("the scripted status is a failure");
            assert!(
                matches!(err, ProviderError::TokenRefresh(ref refusal)
                    if refusal.contains(&status.to_string())),
                "{status} with {body} must stay retryable, got {err:?}"
            );
        }
    }

    // Refutes a reconnect whose code exchange and bootstrap lookup leave from the default route
    // while the account it replaces has its own address: the login state carries that address in
    // and both calls must use it. The result must not echo it back as an assignment.
    #[tokio::test]
    async fn a_reconnect_exchanges_its_code_from_the_accounts_address() {
        let fixture = Fixture::start(&[("/oauth/token", TOKENS), ("/bootstrap", BOOTSTRAP)]).await;
        let token = format!("{}/oauth/token", fixture.base_url());
        let bootstrap = format!("{}/bootstrap", fixture.base_url());
        let endpoints = Endpoints {
            token: &token,
            bootstrap: &bootstrap,
        };

        let result = finish_exchange(
            &endpoints,
            &assigned("127.0.0.3"),
            "verifier".into(),
            "state".into(),
            "http://localhost/callback".into(),
            "code".into(),
            String::new(),
        )
        .await
        .unwrap();

        assert_eq!(fixture.paths(), ["/oauth/token", "/bootstrap"]);
        assert_eq!(fixture.peers(), [ip("127.0.0.3"), ip("127.0.0.3")]);
        assert_eq!(result.label, "dev@example.com");
        assert_eq!(result.tokens.access_token, "at-new");
        assert_eq!(result.tokens.extra["account_uuid"], "u-1");
        assert!(!result.tokens.extra.contains_key("outbound_ip"));
    }
}

#[cfg(test)]
mod capability_tests {
    use super::*;

    // Refutes losing the declaration: without it the gateway refuses to assign this provider's
    // accounts an address, and the account-side calls tested in `egress_tests` would go unused.
    #[test]
    fn claude_code_declares_account_egress_support() {
        assert!(ClaudeCodeAdapter.supports_account_outbound_ip());
    }
}
