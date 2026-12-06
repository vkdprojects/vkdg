//! A fake upstream and the rig around it: deterministic, in process, no credentials.
//!
//! The upstream is a raw HTTP/1.1 server on a local port, so a test controls exactly what the
//! gateway's real HTTP client sees: status, headers, delay, a body that never finishes. The
//! adapter is a real Anthropic Messages body builder pointed at that port, so the request a test
//! inspects is the request a provider would receive.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use vkdg_connections::{
    AuthKind, ConnectionCatalog, ConnectionConfig, CredentialManager, ProviderKind,
};
use vkdg_core::efficiency::{CompactionConfig, CompactionStrategy, SummaryConfig};
use vkdg_core::pricing::ModelPrice;
use vkdg_core::{
    ApiType, CapabilitySet, ClientId, ConnectionId, RequestEnvelope, RequestId, SessionKey,
    TenantId,
};
use vkdg_observe::DecisionRecordExporter;
use vkdg_operations::{
    ContentBlock, ConversationRequest, Message, MessageContent, Operation, Role, WireFormat,
};
use vkdg_provider_sdk::{
    Credential, PreparedRequest, ProviderAdapter, ProviderError, ProviderRegistry,
};
use vkdg_routing::{PluginHooks, RouteConfig, RouteId, Router, StrategyKind};

use super::super::{SummaryResult, SummaryRuntime};
use crate::upstream::HttpClient;
use crate::{AdmissionGuard, PipelineState};

/// The summary model every test configures.
pub(super) const MODEL: &str = "sum-model";
/// List price of [`MODEL`], microdollars per million tokens.
pub(super) const PRICE_IN: u64 = 1_000_000;
pub(super) const PRICE_OUT: u64 = 5_000_000;

const PRICES: &[ModelPrice] = &[ModelPrice::new(MODEL, PRICE_IN, PRICE_OUT)];

// ── Fake upstream ─────────────────────────────────────────────────────────────

/// One request as the fake upstream received it.
#[derive(Debug, Clone)]
pub(super) struct Seen {
    pub(super) headers: HashMap<String, String>,
    pub(super) body: Vec<u8>,
}

impl Seen {
    pub(super) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("the summary request is JSON")
    }

    /// The text of the one user message: the transcript the summarizer was given.
    pub(super) fn transcript(&self) -> String {
        flatten(&self.json()["messages"][0]["content"])
    }

    pub(super) fn system(&self) -> String {
        flatten(&self.json()["system"])
    }
}

/// Text of a wire `content` / `system` value: a string, or the text of its blocks.
pub(super) fn flatten(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// What the fake upstream answers.
#[derive(Debug, Clone)]
pub(super) struct Reply {
    status: u16,
    body: Vec<u8>,
    headers: Vec<(String, String)>,
    delay: Duration,
    stall: bool,
}

impl Reply {
    pub(super) fn raw(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.as_bytes().to_vec(),
            headers: Vec::new(),
            delay: Duration::ZERO,
            stall: false,
        }
    }

    pub(super) fn json(status: u16, body: &Value) -> Self {
        Self::raw(status, &body.to_string())
    }

    /// Waits before answering anything, headers included.
    pub(super) fn after(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// Sends the headers and part of the body, then goes silent with the socket open.
    pub(super) fn stalled(mut self) -> Self {
        self.stall = true;
        self
    }

    pub(super) fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }
}

/// A well-formed Anthropic answer: `text`, ended normally, with the usage most tests expect.
pub(super) fn answer(text: &str) -> Reply {
    answer_with(
        json!([{ "type": "text", "text": text }]),
        "end_turn",
        Some(json!({ "input_tokens": 1000, "output_tokens": 120 })),
    )
}

pub(super) fn answer_with(content: Value, stop_reason: &str, usage: Option<Value>) -> Reply {
    let mut body = json!({
        "id": "msg_fake",
        "type": "message",
        "role": "assistant",
        "model": MODEL,
        "stop_reason": stop_reason,
    });
    body["content"] = content;
    if let Some(usage) = usage {
        body["usage"] = usage;
    }
    Reply::json(200, &body)
}

type Script = Arc<dyn Fn(usize, &Seen) -> Reply + Send + Sync>;

#[derive(Clone)]
struct Shared {
    hits: Arc<AtomicUsize>,
    in_flight: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<Seen>>>,
    script: Script,
}

/// A local HTTP server standing in for one provider.
pub(super) struct Upstream {
    pub(super) url: String,
    shared: Shared,
}

impl Upstream {
    /// Answers request number `n` (from 0) with `script(n, request)`.
    pub(super) async fn scripted(
        script: impl Fn(usize, &Seen) -> Reply + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a local port");
        let url = format!(
            "http://{}/v1/messages",
            listener.local_addr().expect("local address")
        );
        let shared = Shared {
            hits: Arc::new(AtomicUsize::new(0)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            peak: Arc::new(AtomicUsize::new(0)),
            seen: Arc::new(Mutex::new(Vec::new())),
            script: Arc::new(script),
        };
        let serving = shared.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, serving.clone()));
            }
        });
        Self { url, shared }
    }

    pub(super) async fn always(reply: Reply) -> Self {
        Self::scripted(move |_, _| reply.clone()).await
    }

    /// Requests received so far.
    pub(super) fn hits(&self) -> usize {
        self.shared.hits.load(Ordering::SeqCst)
    }

    /// Most requests ever in flight at once.
    pub(super) fn peak(&self) -> usize {
        self.shared.peak.load(Ordering::SeqCst)
    }

    pub(super) fn seen(&self) -> Vec<Seen> {
        self.shared.seen.lock().clone()
    }
}

struct InFlight(Arc<AtomicUsize>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn serve(mut stream: TcpStream, shared: Shared) {
    let Some(seen) = read_request(&mut stream).await else {
        return;
    };
    let index = shared.hits.fetch_add(1, Ordering::SeqCst);
    shared.seen.lock().push(seen.clone());
    let now = shared.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
    shared.peak.fetch_max(now, Ordering::SeqCst);
    let _in_flight = InFlight(Arc::clone(&shared.in_flight));
    let reply = (shared.script)(index, &seen);
    if !reply.delay.is_zero() {
        tokio::time::sleep(reply.delay).await;
    }
    if write_reply(&mut stream, &reply).await.is_err() {
        return;
    }
    if reply.stall {
        // Keep the socket open: the client waits for the rest of a body that never comes.
        std::future::pending::<()>().await;
    }
}

async fn read_request(stream: &mut TcpStream) -> Option<Seen> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0_u8; 8192];
    let head_len = loop {
        if let Some(at) = find(&buf, b"\r\n\r\n") {
            break at + 4;
        }
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_len]).into_owned();
    let mut headers = HashMap::new();
    for line in head.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    while buf.len() < head_len + length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Some(Seen {
        headers,
        body: buf[head_len..head_len + length].to_vec(),
    })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn write_reply(stream: &mut TcpStream, reply: &Reply) -> std::io::Result<()> {
    let declared = reply.body.len() + if reply.stall { 4096 } else { 0 };
    let mut head = format!(
        "HTTP/1.1 {} Fake\r\ncontent-type: application/json\r\ncontent-length: {declared}\r\nconnection: close\r\n",
        reply.status
    );
    for (name, value) in &reply.headers {
        let _ = write!(head, "{name}: {value}\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&reply.body).await?;
    stream.flush().await
}

/// Polls `condition` until it holds; fails the test instead of hanging.
pub(super) async fn until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// ── Gateway pieces ────────────────────────────────────────────────────────────

/// The Anthropic Messages wire format (the real body builder) aimed at a connection's
/// `endpoint`, signed with its credential, priced at [`PRICE_IN`] / [`PRICE_OUT`].
pub(super) struct LocalAnthropic;

impl ProviderAdapter for LocalAnthropic {
    fn id(&self) -> &'static str {
        "local-anthropic"
    }

    fn display_name(&self) -> &'static str {
        "Local Anthropic"
    }

    fn prepare(
        &self,
        operation: &Operation,
        config: &ConnectionConfig,
        credential: &Credential,
    ) -> Result<PreparedRequest, ProviderError> {
        let Operation::Conversation(request) = operation else {
            return Err(ProviderError::UnsupportedOperation);
        };
        let url = config
            .endpoint
            .clone()
            .ok_or_else(|| ProviderError::Config("the test connection has no endpoint".into()))?;
        let token: http::HeaderValue = credential
            .token
            .parse()
            .map_err(|_| ProviderError::Config("the token is not a header value".into()))?;
        let mut headers = http::HeaderMap::new();
        headers.insert("x-api-key", token);
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        Ok(PreparedRequest {
            url,
            headers,
            body: vkdg_provider_sdk::anthropic_messages::messages_body(
                request,
                &request.model,
                None,
            ),
            is_streaming: request.stream,
            request_gzip: false,
        })
    }

    fn wire_format(&self, _config: &ConnectionConfig) -> Option<WireFormat> {
        Some(WireFormat::AnthropicMessages)
    }

    fn prices(&self) -> &[ModelPrice] {
        PRICES
    }
}

static KEYS: AtomicUsize = AtomicUsize::new(0);

/// A connection to `upstream` serving [`MODEL`], signing in with `token`. The token lives in a
/// fresh environment variable, so tests running in parallel never share one.
pub(super) fn connection(id: &str, upstream: &Upstream, token: &str) -> ConnectionConfig {
    let var = format!(
        "VKDG_SUMMARY_TEST_KEY_{}",
        KEYS.fetch_add(1, Ordering::SeqCst)
    );
    std::env::set_var(&var, token);
    ConnectionConfig {
        id: ConnectionId(id.to_owned()),
        provider: ProviderKind::Plugin {
            id: "local-anthropic".into(),
        },
        auth: AuthKind::ApiKey { env_var: var },
        models: vec![MODEL.to_owned()],
        max_concurrent: 8,
        weight: 1,
        tags: Vec::new(),
        endpoint: Some(upstream.url.clone()),
        capabilities: CapabilitySet::default(),
    }
}

/// A route for [`MODEL`] over `targets` with `strategy`.
pub(super) fn route(strategy: StrategyKind, targets: &[&str], hooks: &[&str]) -> RouteConfig {
    RouteConfig {
        id: RouteId("summary-route".into()),
        match_models: vec![MODEL.to_owned()],
        strategy,
        targets: targets
            .iter()
            .map(|id| ConnectionId((*id).to_owned()))
            .collect(),
        plugin_hooks: PluginHooks {
            auth: hooks.iter().map(|id| (*id).to_owned()).collect(),
        },
    }
}

/// Compaction settings every test starts from: a conversation of about 5000 estimated tokens is
/// due, the target is 2000, and the summary gets 256 tokens.
pub(super) fn compaction() -> CompactionConfig {
    CompactionConfig {
        enabled: true,
        trigger_tokens: 4_000,
        target_tokens: 2_000,
        keep_recent_turns: 2,
        strategy: CompactionStrategy::Summarize,
        summary: SummaryConfig {
            model: MODEL.to_owned(),
            max_tokens: 256,
            timeout_ms: 5_000,
            max_input_bytes: 131_072,
            max_concurrent: 2,
        },
    }
}

pub(super) fn envelope(tenant: &str, client: &str, session: &str) -> RequestEnvelope {
    RequestEnvelope {
        request_id: RequestId::new(),
        client_id: ClientId(client.to_owned()),
        tenant_id: TenantId(tenant.to_owned()),
        session_key: Some(SessionKey(session.to_owned())),
        api_type: ApiType::AnthropicMessages,
        model_requested: "claude-main".into(),
        deadline: None,
        mode_pack_override: None,
        compression_override: None,
        cache_bypass: false,
        content_storage_bypass: false,
        include_think_tags: false,
        client_ip: None,
    }
}

/// A gateway with the given connections and routes, and a summary runtime to drive.
pub(super) struct Rig {
    pub(super) state: PipelineState,
    pub(super) runtime: SummaryRuntime,
    pub(super) config: CompactionConfig,
}

impl Rig {
    pub(super) fn new(connections: Vec<ConnectionConfig>) -> Self {
        Self::routed(connections, Vec::new())
    }

    pub(super) fn routed(connections: Vec<ConnectionConfig>, routes: Vec<RouteConfig>) -> Self {
        Self::configured(connections, routes, compaction())
    }

    pub(super) fn configured(
        connections: Vec<ConnectionConfig>,
        routes: Vec<RouteConfig>,
        config: CompactionConfig,
    ) -> Self {
        let mut registry = ProviderRegistry::empty();
        registry.register(Arc::new(LocalAnthropic));
        let state = PipelineState::minimal(
            Arc::new(AdmissionGuard::new(64)),
            Arc::new(Router::new(routes)),
            Arc::new(ConnectionCatalog::new(connections)),
            Arc::new(CredentialManager::new()),
            Arc::new(HttpClient::new()),
            Arc::new(DecisionRecordExporter::new()),
            Arc::new(registry),
        );
        Self {
            runtime: SummaryRuntime::new(&config.summary),
            state,
            config,
        }
    }

    /// `request` as tenant `t1`, client `c1`, session `s1`.
    pub(super) async fn run(&self, request: &ConversationRequest) -> SummaryResult {
        self.run_in(&envelope("t1", "c1", "s1"), request).await
    }

    pub(super) async fn run_in(
        &self,
        envelope: &RequestEnvelope,
        request: &ConversationRequest,
    ) -> SummaryResult {
        self.runtime
            .summarize(&self.state, request, envelope, &self.config)
            .await
    }

    /// Requests the connection `id` is serving right now.
    pub(super) fn active(&self, id: &str) -> u32 {
        let conn = self
            .state
            .catalog
            .get(&ConnectionId(id.to_owned()))
            .expect("the connection exists");
        let conn = conn.try_read().expect("nobody is writing the connection");
        conn.active_requests()
    }

    pub(super) fn healthy(&self, id: &str) -> bool {
        let conn = self
            .state
            .catalog
            .get(&ConnectionId(id.to_owned()))
            .expect("the connection exists");
        let conn = conn.try_read().expect("nobody is writing the connection");
        conn.state.is_healthy()
    }

    /// Summary permits not in use.
    pub(super) fn idle_permits(&self) -> usize {
        self.runtime.gate.available_permits()
    }
}

// ── Conversations ─────────────────────────────────────────────────────────────

pub(super) fn text(role: Role, text: String) -> Message {
    Message {
        role,
        content: MessageContent::Text(text),
    }
}

/// `count` alternating user/assistant messages of `bytes` bytes each, starting with a user
/// message. Message `i` starts with `M{tag}{i:03}`, so a test can tell which messages a text
/// holds and two tags make two different conversations.
pub(super) fn chat_of(tag: &str, count: usize, bytes: usize) -> Vec<Message> {
    (0..count)
        .map(|i| {
            let role = if i % 2 == 0 {
                Role::User
            } else {
                Role::Assistant
            };
            let head = format!("M{tag}{i:03} ");
            let padding = "x".repeat(bytes.saturating_sub(head.len()));
            text(role, format!("{head}{padding}"))
        })
        .collect()
}

pub(super) fn chat(count: usize, bytes: usize) -> Vec<Message> {
    chat_of("", count, bytes)
}

pub(super) fn conversation(messages: Vec<Message>) -> ConversationRequest {
    ConversationRequest {
        model: "claude-main".into(),
        messages,
        system: Some("SYSTEM-RULES".into()),
        max_tokens: Some(1024),
        ..ConversationRequest::default()
    }
}

/// An assistant message calling one tool.
pub(super) fn tool_call(id: &str) -> Message {
    Message {
        role: Role::Assistant,
        content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
            id: id.to_owned(),
            name: "read".into(),
            input: json!({ "path": "src/lib.rs" }),
            cache_control: None,
        }]),
    }
}

/// The user message answering the call `id`.
pub(super) fn tool_result(id: &str, content: String) -> Message {
    Message {
        role: Role::User,
        content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
            tool_use_id: id.to_owned(),
            content,
            images: Vec::new(),
            is_error: false,
            cache_control: None,
        }]),
    }
}

/// All the text of a message, blocks joined.
pub(super) fn text_of(message: &Message) -> String {
    match &message.content {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .map(|block| match block {
                ContentBlock::Text { text, .. } => text.clone(),
                ContentBlock::ToolResult { content, .. } => content.clone(),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn tool_use_ids(message: &Message) -> Vec<String> {
    match &message.content {
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect(),
        MessageContent::Text(_) => Vec::new(),
    }
}

fn tool_result_ids(message: &Message) -> Vec<String> {
    match &message.content {
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                _ => None,
            })
            .collect(),
        MessageContent::Text(_) => Vec::new(),
    }
}

/// Every tool call is answered by the very next message and every result follows its call:
/// the rule providers validate, checked independently of the planner.
pub(super) fn assert_tool_exchanges_whole(messages: &[Message]) {
    for (i, message) in messages.iter().enumerate() {
        for id in tool_use_ids(message) {
            let next = messages
                .get(i + 1)
                .unwrap_or_else(|| panic!("call {id} has no message after it"));
            assert!(
                tool_result_ids(next).contains(&id),
                "call {id} lost its result"
            );
        }
        for id in tool_result_ids(message) {
            let previous = i
                .checked_sub(1)
                .and_then(|p| messages.get(p))
                .unwrap_or_else(|| panic!("result {id} has no message before it"));
            assert!(
                tool_use_ids(previous).contains(&id),
                "result {id} lost its call"
            );
        }
    }
}

/// Messages as one comparable string.
pub(super) fn bytes_of(messages: &[Message]) -> String {
    serde_json::to_string(messages).expect("messages serialize")
}
