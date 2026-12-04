//! Behavior of the prefix warm-up: the key, the table, and what a request's report records.
//!
//! Time-dependent cases run on a paused clock, so a wait is measured in virtual time and no test
//! sleeps for real. A test that needs a follower to be parked waits on `follower_count`, never
//! on a delay.

use futures::FutureExt;
use serde_json::json;
use tokio::task::JoinHandle;
use vkdg_core::efficiency::EfficiencyConfig;
use vkdg_core::{ApiType, Capability, ClientId, RequestId, TenantId};
use vkdg_operations::{CacheControl, ContentBlock, MessageContent, Role};

use super::*;
use crate::efficiency::EfficiencyRuntime;

/// An edit to a request, for tables of "what changes the key".
type Change = Box<dyn Fn(&mut ConversationRequest)>;

fn change(edit: impl Fn(&mut ConversationRequest) + 'static) -> Change {
    Box::new(edit)
}

// ── Fixtures ──────────────────────────────────────────────────────────────────

fn config(max_wait_ms: u64, max_in_flight: usize) -> PrefixWarmupConfig {
    PrefixWarmupConfig {
        enabled: true,
        min_tokens: 1_000,
        max_wait_ms,
        max_in_flight,
    }
}

fn table(max_wait_ms: u64, max_in_flight: usize) -> Arc<PrefixWarmup> {
    Arc::new(PrefixWarmup::new(&config(max_wait_ms, max_in_flight)))
}

/// A key for table tests, which care about identity and not about what was hashed.
fn key(n: u8) -> PrefixKey {
    PrefixKey([n; 32])
}

fn account(id: &str) -> ConnectionId {
    ConnectionId(id.to_owned())
}

async fn lead(table: &PrefixWarmup, key: PrefixKey) -> Leader {
    match table.enter(key, None).await {
        Entry::Leader(leader) => leader,
        other => panic!("expected to lead, got {other:?}"),
    }
}

fn follow(table: &Arc<PrefixWarmup>, key: PrefixKey) -> JoinHandle<Entry> {
    let table = Arc::clone(table);
    tokio::spawn(async move { table.enter(key, None).await })
}

/// Yield until `n` followers are parked behind leaders.
async fn parked(table: &PrefixWarmup, n: usize) {
    for _ in 0..10_000 {
        if table.follower_count() >= n {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("{n} followers never parked, {} did", table.follower_count());
}

fn turn(index: usize, text: &str) -> Message {
    Message {
        role: if index % 2 == 0 {
            Role::User
        } else {
            Role::Assistant
        },
        content: MessageContent::Text(text.to_owned()),
    }
}

/// `history`, then one more user message: `last`.
fn conversation(history: &[&str], last: &str) -> ConversationRequest {
    let mut messages: Vec<Message> = history
        .iter()
        .enumerate()
        .map(|(index, text)| turn(index, text))
        .collect();
    messages.push(turn(history.len(), last));
    ConversationRequest {
        model: "claude-sonnet".into(),
        messages,
        ..Default::default()
    }
}

fn tool(name: &str) -> Tool {
    Tool {
        name: name.into(),
        description: Some(format!("{name} a file")),
        input_schema: json!({"type": "object"}),
        cache_control: None,
    }
}

/// A request with every part of a prefix present: system prompt, two tools, and a first
/// message written as blocks so a breakpoint can be added to it.
fn base_request() -> ConversationRequest {
    let mut request = conversation(
        &["map the repo", "ok", "read main.rs", "done"],
        "fix the bug",
    );
    request.system = Some("be brief".into());
    request.tools = vec![tool("read"), tool("edit")];
    request.messages[0].content = MessageContent::Blocks(vec![ContentBlock::Text {
        text: "map the repo".into(),
        cache_control: None,
    }]);
    request
}

/// Marks the first message with a prompt-cache breakpoint of the given `ttl`.
fn set_breakpoint(request: &mut ConversationRequest, ttl: Option<&str>) {
    request.messages[0].content = MessageContent::Blocks(vec![ContentBlock::Text {
        text: "map the repo".into(),
        cache_control: Some(CacheControl {
            ttl: ttl.map(str::to_owned),
        }),
    }]);
}

fn key_of(request: &ConversationRequest) -> PrefixKey {
    PrefixKey::of(&account("acct"), request).expect("an ordinary request has a key")
}

fn ctx() -> PipelineCtx {
    PipelineCtx::new(RequestEnvelope {
        request_id: RequestId::new(),
        client_id: ClientId("key-1".into()),
        tenant_id: TenantId("tenant".into()),
        session_key: None,
        api_type: ApiType::AnthropicMessages,
        model_requested: "claude-sonnet".into(),
        deadline: None,
        mode_pack_override: None,
        compression_override: None,
        cache_bypass: false,
        content_storage_bypass: false,
        include_think_tags: false,
        client_ip: None,
    })
}

/// `hold` on its own task, returning the context so the report can be read afterwards.
fn hold_in_task(
    table: &Arc<PrefixWarmup>,
    key: PrefixKey,
    mut ctx: PipelineCtx,
) -> JoinHandle<(PipelineCtx, Option<Leader>)> {
    let table = Arc::clone(table);
    tokio::spawn(async move {
        let claim = hold(&table, key, &mut ctx).await;
        (ctx, claim)
    })
}

// ── The key ───────────────────────────────────────────────────────────────────

// Plausible wrong impl refuted: hashing the whole conversation, so parallel forks (one history,
// different final turns) never collide and the gate holds nobody; or hashing with a per-process
// random state, so the same prefix gets a different key each time.
#[test]
fn forks_that_differ_only_in_their_last_message_share_a_key() {
    let history = ["map the repo", "ok", "read main.rs", "done"];
    let fork_a = key_of(&conversation(&history, "fix the bug"));
    let fork_b = key_of(&conversation(&history, "write the docs"));
    assert_eq!(fork_a, fork_b);

    let mut as_blocks = conversation(&history, "unused");
    as_blocks
        .messages
        .last_mut()
        .expect("the conversation has a last message")
        .content = MessageContent::Blocks(vec![ContentBlock::Text {
        text: "something else entirely".into(),
        cache_control: Some(CacheControl::default()),
    }]);
    assert_eq!(
        key_of(&as_blocks),
        fork_a,
        "the last message may change shape and breakpoints too"
    );
    assert_eq!(key_of(&conversation(&history, "fix the bug")), fork_a);
}

// Plausible wrong impl refuted: hashing only the first or the newest few messages, a set of
// message hashes (order lost), or the message count, so unlike conversations that merely
// resemble each other would hold each other up.
#[test]
fn an_earlier_message_its_order_or_a_longer_history_changes_the_key() {
    let history = ["map the repo", "ok", "read main.rs", "done"];
    let base = key_of(&conversation(&history, "fix the bug"));
    let differing = [
        (
            "the oldest shared message",
            conversation(
                &["map the repo!", "ok", "read main.rs", "done"],
                "fix the bug",
            ),
        ),
        (
            "the newest shared message",
            conversation(
                &["map the repo", "ok", "read main.rs", "dune"],
                "fix the bug",
            ),
        ),
        (
            "two shared messages swapped",
            conversation(
                &["map the repo", "ok", "done", "read main.rs"],
                "fix the bug",
            ),
        ),
        (
            "a dropped message",
            conversation(&["ok", "read main.rs", "done"], "fix the bug"),
        ),
        (
            "an extra shared message",
            conversation(
                &["map the repo", "ok", "read main.rs", "done", "more"],
                "fix the bug",
            ),
        ),
    ];
    for (what, request) in &differing {
        assert_ne!(key_of(request), base, "{what}");
    }
}

// Plausible wrong impl refuted: leaving the connection out, so two accounts, whose prompt
// caches are separate, would wait on each other for an entry that cannot help.
#[test]
fn another_connection_never_shares_a_key() {
    let request = base_request();
    let on_first = PrefixKey::of(&account("first"), &request).expect("keyed");
    let on_second = PrefixKey::of(&account("second"), &request).expect("keyed");
    assert_ne!(on_first, on_second);
    // The same connection and an equal request built separately: the same key.
    assert_eq!(
        on_first,
        PrefixKey::of(&account("first"), &base_request()).expect("keyed")
    );
}

// Plausible wrong impl refuted: a key over messages alone, which would let a request wait for
// another whose cached prefix differs in a part Anthropic reads before the messages (tools,
// system) or invalidates the messages for (tool_choice, thinking, breakpoints).
#[test]
fn every_field_that_invalidates_a_cached_prefix_changes_the_key() {
    let base = base_request();
    let base_key = key_of(&base);
    let changes: Vec<(&str, Change)> = vec![
        ("model", change(|r| r.model = "claude-opus".into())),
        (
            "system prompt",
            change(|r| r.system = Some("be verbose".into())),
        ),
        (
            "system block boundaries",
            change(|r| {
                r.system_blocks = vec![SystemBlock {
                    text: "be brief".into(),
                    cache_control: None,
                }];
            }),
        ),
        ("a tool added", change(|r| r.tools.push(tool("write")))),
        ("tool order", change(|r| r.tools.reverse())),
        (
            "a tool description",
            change(|r| r.tools[0].description = Some("read anything".into())),
        ),
        (
            "a tool schema",
            change(|r| {
                r.tools[0].input_schema = json!({"type": "object", "required": ["path"]});
            }),
        ),
        (
            "a provider-run tool",
            change(|r| {
                r.server_tools.push(ServerTool {
                    name: "web_search".into(),
                    declaration: json!({"type": "web_search_20250305", "name": "web_search"}),
                });
            }),
        ),
        (
            "tool_choice",
            change(|r| r.tool_choice = Some(ToolChoice::Required)),
        ),
        (
            "parallel tool use",
            change(|r| r.disable_parallel_tool_use = true),
        ),
        (
            "thinking budget",
            change(|r| {
                r.thinking = Some(ThinkingRequest {
                    budget_tokens: Some(8_000),
                    effort: None,
                });
            }),
        ),
        (
            "thinking effort",
            change(|r| {
                r.thinking = Some(ThinkingRequest {
                    budget_tokens: None,
                    effort: Some("high".into()),
                });
            }),
        ),
        (
            "a breakpoint in the shared history",
            change(|r| set_breakpoint(r, None)),
        ),
    ];
    for (what, edit) in &changes {
        let mut edited = base.clone();
        edit(&mut edited);
        assert_ne!(
            key_of(&edited),
            base_key,
            "{what} changes what a provider can serve from its cache, so it must change the key"
        );
    }

    let mut five_minutes = base.clone();
    set_breakpoint(&mut five_minutes, None);
    let mut one_hour = base;
    set_breakpoint(&mut one_hour, Some("1h"));
    assert_ne!(
        key_of(&five_minutes),
        key_of(&one_hour),
        "the breakpoint's ttl is part of what is cached"
    );
}

// Plausible wrong impl refuted: hashing the whole request structure, so sampling, transport and
// gateway-internal fields (which differ between forks and do not touch a cached prefix) keep
// forks from ever sharing a key.
#[test]
fn fields_outside_the_cached_prefix_leave_the_key_alone() {
    let base = base_request();
    let base_key = key_of(&base);
    let unchanged: Vec<(&str, Change)> = vec![
        ("max_tokens", change(|r| r.max_tokens = Some(64))),
        ("temperature", change(|r| r.temperature = Some(0.7))),
        ("top_p", change(|r| r.top_p = Some(0.9))),
        ("stream", change(|r| r.stream = true)),
        (
            "stop sequences",
            change(|r| r.stop_sequences = vec!["END".into()]),
        ),
        (
            "client session id",
            change(|r| r.session_id = Some("session-1".into())),
        ),
        (
            "derived session key",
            change(|r| r.cache_key = Some("digest".into())),
        ),
        (
            "derived capabilities",
            change(|r| r.required_capabilities.insert(Capability::Streaming)),
        ),
    ];
    for (what, edit) in &unchanged {
        let mut edited = base.clone();
        edit(&mut edited);
        assert_eq!(key_of(&edited), base_key, "{what} is not part of a prefix");
    }
}

// Plausible wrong impl refuted: a derived `Debug` that prints the digest, putting a fingerprint
// of the prompt into any log line that formats a key.
#[test]
fn a_key_never_prints_its_digest() {
    let printed = format!("{:?}", key_of(&base_request()));
    assert_eq!(printed, "PrefixKey(..)");
}

// Plausible wrong impl refuted: sizing the whole request, so a small shared prefix with one huge
// final turn would hold siblings for a saving that is not there; or ignoring the system prompt
// and tools, which are part of what forks share. Expected numbers come from the documented
// budget (ceil(bytes / 4) per text plus 4 per message), not from the estimator.
#[test]
fn the_size_check_counts_what_forks_share_not_their_last_message() {
    let big = "x".repeat(40_000);
    let large_prefix = conversation(&[big.as_str(), "ok"], "q");
    // 10_000 + 4 for the first message, 1 + 4 for "ok"; the last message ("q": 1 + 4) is left out.
    assert_eq!(shared_tokens(&large_prefix), 10_009);

    let huge_last = "x".repeat(400_000);
    let small_prefix = conversation(&["tiny"], &huge_last);
    assert_eq!(
        shared_tokens(&small_prefix),
        5,
        "only \"tiny\" (1 + 4) is shared"
    );

    let mut with_system = conversation(&["tiny"], "q");
    with_system.system = Some("x".repeat(400));
    assert_eq!(
        shared_tokens(&with_system),
        5 + 100,
        "a system prompt is shared too"
    );
}

// ── The table ─────────────────────────────────────────────────────────────────

// Plausible wrong impl refuted: a gate that lets followers through at once (no wait), one that
// re-elects the first woken follower as the next leader (the rest queue behind it one at a
// time instead of proceeding together), or one that wakes only one waiter.
#[tokio::test(start_paused = true)]
async fn followers_wait_for_the_leader_then_proceed_together() {
    let t = table(5_000, 16);
    let leader = lead(&t, key(1)).await;
    let followers: Vec<_> = (0..3).map(|_| follow(&t, key(1))).collect();
    parked(&t, 3).await;
    // Give every follower every chance to run: none may finish while the leader is out.
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        followers.iter().all(|f| !f.is_finished()),
        "a follower was let through before the leader answered"
    );
    assert_eq!(t.in_flight_count(), 1);

    leader.finish(true);
    for follower in followers {
        let entry = follower.await.expect("the follower task ends");
        assert!(
            matches!(entry, Entry::Follower(Waited::Responded)),
            "every follower proceeds as a follower, none becomes a leader: {entry:?}"
        );
    }
    assert_eq!(t.in_flight_count(), 0);
    assert_eq!(t.follower_count(), 0);
}

// Plausible wrong impl refuted: a leader whose drop does not release followers (they would wait
// out the deadline), one that reports a failed leader as an answer (hiding that nothing was
// cached), or one that leaves the prefix registered after the request ended.
#[tokio::test(start_paused = true)]
async fn a_dropped_leader_releases_followers_as_failed_and_frees_the_prefix() {
    let t = table(5_000, 16);
    let leader = lead(&t, key(1)).await;
    let follower = follow(&t, key(1));
    parked(&t, 1).await;

    drop(leader); // the request failed before the upstream answered
    let entry = follower.await.expect("the follower task ends");
    assert!(
        matches!(entry, Entry::Follower(Waited::LeaderFailed)),
        "{entry:?}"
    );
    assert_eq!(t.in_flight_count(), 0);
    assert!(
        matches!(t.enter(key(1), None).await, Entry::Leader(_)),
        "the prefix is free to lead again"
    );
}

// Plausible wrong impl refuted: releasing followers only on the normal path, after the upstream
// call, so a client that hangs up mid-flight (the leader's task is dropped at an await point)
// strands them until their deadline.
#[tokio::test(start_paused = true)]
async fn a_cancelled_leader_task_releases_its_followers() {
    let t = table(5_000, 16);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let leader_table = Arc::clone(&t);
    let leader = tokio::spawn(async move {
        let claim = lead(&leader_table, key(1)).await;
        ready_tx.send(()).expect("the test is waiting for it");
        // Parked at an await point with the claim held, like a request inside the upstream call.
        let _claim = claim;
        std::future::pending::<()>().await;
    });
    ready_rx.await.expect("the leader registered");
    let follower = follow(&t, key(1));
    parked(&t, 1).await;

    leader.abort();
    assert!(leader.await.expect_err("it was aborted").is_cancelled());
    let entry = follower.await.expect("the follower task ends");
    assert!(
        matches!(entry, Entry::Follower(Waited::LeaderFailed)),
        "{entry:?}"
    );
    assert_eq!(t.in_flight_count(), 0);
}

// Plausible wrong impl refuted: a notification-based wait (`Notify`): a leader that finishes
// between a request joining and starting to wait would be a lost wake-up, and the follower
// would sit out its whole deadline.
#[tokio::test(start_paused = true)]
async fn a_release_before_the_follower_starts_waiting_is_not_lost() {
    let t = table(5_000, 16);
    let leader = lead(&t, key(1)).await;
    let Join::Follower(follower) = t.join(key(1)) else {
        panic!("the second request for a prefix follows");
    };

    leader.finish(true);
    let started = Instant::now();
    assert_eq!(
        follower.wait(Instant::now() + Duration::from_secs(1)).await,
        Waited::Responded
    );
    assert_eq!(started.elapsed(), Duration::ZERO, "no waiting was needed");
}

// Plausible wrong impl refuted: an unbounded wait (a leader that never answers would hold a
// follower forever), or a timeout that tears the leader's prefix down, which would let the next
// request lead a second flight for the same prefix.
#[tokio::test(start_paused = true)]
async fn the_wait_is_bounded_and_leaves_the_leaders_prefix_alone() {
    let t = table(2_000, 16);
    let _leader = lead(&t, key(1)).await;

    let started = Instant::now();
    let entry = t.enter(key(1), None).await;
    let waited = started.elapsed();
    assert!(
        matches!(entry, Entry::Follower(Waited::TimedOut)),
        "{entry:?}"
    );
    assert!(
        waited >= Duration::from_millis(2_000) && waited < Duration::from_millis(2_050),
        "waited {waited:?}, not the 2s budget"
    );
    assert_eq!(
        t.in_flight_count(),
        1,
        "the leader's prefix is still registered"
    );
    assert!(
        matches!(t.join(key(1)), Join::Follower(_)),
        "a later request still follows the same leader"
    );
}

// Plausible wrong impl refuted: waiting the full `max_wait_ms` past the client's own deadline,
// which would hold a request for a response its client has already given up on.
#[tokio::test(start_paused = true)]
async fn the_clients_deadline_cuts_the_wait_short() {
    let t = table(5_000, 16);
    let _leader = lead(&t, key(1)).await;

    let started = Instant::now();
    let cutoff = started + Duration::from_millis(300);
    let entry = t.enter(key(1), Some(cutoff)).await;
    let waited = started.elapsed();
    assert!(
        matches!(entry, Entry::Follower(Waited::TimedOut)),
        "{entry:?}"
    );
    assert!(
        waited >= Duration::from_millis(300) && waited < Duration::from_millis(350),
        "waited {waited:?}, not until the client's 300ms deadline"
    );
}

// Plausible wrong impl refuted: a table that grows with every distinct prefix, one that blocks
// a request when it is full (the gate must never be the reason a request does not go out), or
// one that charges followers for the slot their leader already holds.
#[tokio::test(start_paused = true)]
async fn max_in_flight_bounds_distinct_prefixes_and_never_blocks() {
    let t = table(5_000, 2);
    let first = lead(&t, key(1)).await;
    let _second = lead(&t, key(2)).await;

    let entry = t
        .enter(key(3), None)
        .now_or_never()
        .expect("a full table answers at once instead of waiting");
    assert!(matches!(entry, Entry::Skipped), "{entry:?}");
    assert_eq!(
        t.in_flight_count(),
        2,
        "a skipped request registers nothing"
    );

    let follower = follow(&t, key(1));
    parked(&t, 1).await; // joining a running prefix needs no slot
    drop(first);
    let entry = follower.await.expect("the follower task ends");
    assert!(
        matches!(entry, Entry::Follower(Waited::LeaderFailed)),
        "{entry:?}"
    );
    assert!(
        matches!(t.enter(key(3), None).await, Entry::Leader(_)),
        "a freed slot is usable again"
    );
}

// Plausible wrong impl refuted: followers that leak a receiver when their request is cancelled
// (a count that only grows), or a prefix that stays registered after its leader finished.
#[tokio::test(start_paused = true)]
async fn cancelled_followers_leave_nothing_behind() {
    let t = table(5_000, 16);
    let leader = lead(&t, key(1)).await;
    let followers: Vec<_> = (0..5).map(|_| follow(&t, key(1))).collect();
    parked(&t, 5).await;

    for follower in &followers {
        follower.abort();
    }
    for follower in followers {
        assert!(follower.await.expect_err("it was aborted").is_cancelled());
    }
    assert_eq!(t.follower_count(), 0, "a cancelled follower holds nothing");
    assert_eq!(t.in_flight_count(), 1, "the leader's prefix is untouched");

    leader.finish(true);
    assert_eq!(t.in_flight_count(), 0);
}

// Plausible wrong impl refuted: remembering a finished prefix (stale gating and memory that
// only grows), or one global flight, so unrelated prefixes would hold each other up.
#[tokio::test(start_paused = true)]
async fn a_finished_prefix_can_be_led_again_and_prefixes_do_not_hold_each_other() {
    let t = table(5_000, 16);
    let first = lead(&t, key(1)).await;

    let other = t
        .enter(key(2), None)
        .now_or_never()
        .expect("a different prefix never waits for another");
    assert!(matches!(other, Entry::Leader(_)), "{other:?}");

    first.finish(true);
    let again = t
        .enter(key(1), None)
        .now_or_never()
        .expect("a finished prefix is not remembered");
    assert!(matches!(again, Entry::Leader(_)), "{again:?}");
}

// ── What the report records ───────────────────────────────────────────────────

// Plausible wrong impl refuted: recording `Follower` for every wait (a timeout or a failed
// leader would then look like a benefit), recording no wait, or recording one for the leader.
#[tokio::test(start_paused = true)]
async fn the_report_names_how_each_wait_ended_and_how_long_it_lasted() {
    let t = table(5_000, 16);

    let mut first = ctx();
    let claim = hold(&t, key(1), &mut first)
        .await
        .expect("the first request leads");
    assert_eq!(first.optimization.warmup, Some(WarmupOutcome::Leader));
    assert_eq!(
        first.optimization.warmup_wait_ms, None,
        "a leader never waits"
    );

    // Released by the answer after 40 ms.
    let answered = hold_in_task(&t, key(1), ctx());
    parked(&t, 1).await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    claim.finish(true);
    let (answered, claim) = answered.await.expect("the follower task ends");
    assert!(claim.is_none(), "a follower holds no claim");
    assert_eq!(answered.optimization.warmup, Some(WarmupOutcome::Follower));
    assert!(
        matches!(answered.optimization.warmup_wait_ms, Some(40..=41)),
        "{:?}",
        answered.optimization.warmup_wait_ms
    );

    // Released by the leader failing.
    let claim = hold(&t, key(2), &mut ctx())
        .await
        .expect("the first request for another prefix leads");
    let failed = hold_in_task(&t, key(2), ctx());
    parked(&t, 1).await;
    drop(claim);
    let (failed, _) = failed.await.expect("the follower task ends");
    assert_eq!(
        failed.optimization.warmup,
        Some(WarmupOutcome::LeaderFailed)
    );
    assert!(failed.optimization.warmup_wait_ms.is_some());

    // Out of patience at the budget, with the leader still on its way.
    let _held = hold(&t, key(3), &mut ctx())
        .await
        .expect("the first request for a third prefix leads");
    let mut timed_out = ctx();
    assert!(hold(&t, key(3), &mut timed_out).await.is_none());
    assert_eq!(timed_out.optimization.warmup, Some(WarmupOutcome::TimedOut));
    assert!(
        matches!(timed_out.optimization.warmup_wait_ms, Some(5_000..=5_001)),
        "{:?}",
        timed_out.optimization.warmup_wait_ms
    );
}

// Plausible wrong impl refuted: reporting an outcome for a request that was never held (a
// full table), or letting a client whose deadline has passed wait anyway.
#[tokio::test(start_paused = true)]
async fn a_full_table_records_nothing_and_a_past_client_deadline_ends_the_wait_at_once() {
    let t = table(5_000, 1);
    let _held = hold(&t, key(1), &mut ctx())
        .await
        .expect("the first request leads");

    let mut skipped = ctx();
    assert!(hold(&t, key(2), &mut skipped).await.is_none());
    assert_eq!(skipped.optimization.warmup, None);
    assert_eq!(skipped.optimization.warmup_wait_ms, None);

    let mut late = ctx();
    late.envelope.deadline = Some(chrono::Utc::now() - chrono::Duration::seconds(1));
    assert!(hold(&t, key(1), &mut late).await.is_none());
    assert_eq!(late.optimization.warmup, Some(WarmupOutcome::TimedOut));
    assert_eq!(late.optimization.warmup_wait_ms, Some(0));
}

// ── The runtime ───────────────────────────────────────────────────────────────

// Plausible wrong impl refuted: rebuilding the table on every reload (saving an unrelated
// setting would orphan the flights in progress and lose the gating until they finish), or
// keeping it for good (a new limit would never apply), or leaving a table behind when the
// warm-up is switched off.
#[test]
fn a_reload_keeps_the_table_while_its_own_section_is_unchanged() {
    let mut config = EfficiencyConfig::default();
    config.prefix_warmup.enabled = true;
    let runtime = EfficiencyRuntime::new(config.clone()).expect("a valid config");
    let live = || {
        Arc::clone(
            runtime
                .snapshot()
                .warmup
                .as_ref()
                .expect("the warm-up is on"),
        )
    };
    let first = live();

    config.dedup.enabled = true;
    runtime.replace(config.clone()).expect("a valid config");
    assert!(
        Arc::ptr_eq(&first, &live()),
        "an unrelated section changed: the same table keeps serving"
    );

    config.prefix_warmup.max_wait_ms = 5_000;
    runtime.replace(config.clone()).expect("a valid config");
    let second = live();
    assert!(
        !Arc::ptr_eq(&first, &second),
        "its own limits changed: a new table applies them"
    );

    config.prefix_warmup.enabled = false;
    runtime.replace(config).expect("a valid config");
    assert!(
        runtime.snapshot().warmup.is_none(),
        "switched off: no table"
    );
}
