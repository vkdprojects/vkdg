//! Why a request wrote to the provider's prompt cache, from the gateway's own history of the
//! conversation.
//!
//! Providers do not say why they missed a cache. What the gateway can say is how a request
//! relates to the previous request of the same conversation (same client key, session reference
//! and upstream model, across connections so a change of account shows): how long before it
//! started, whether it ran on another connection, whether the conversation shrank or grew, and
//! whether the two overlapped. That makes a reason plausible. None proves a cause, and a long gap
//! in particular makes expiry possible, never certain.
//!
//! - Requests are compared by start order. A request that settles after one that started later
//!   is compared with nothing: it never overwrites the later one in the history and never
//!   yields a negative gap.
//! - Bounded: [`MAX_SESSIONS`] conversations, the least recently used dropped, names of at most
//!   128 bytes. After a restart the history is rebuilt from the stored rows that carry what it
//!   needs; older rows stay unknown.
//! - Counts and labels only: no prompt content, and no id beyond the gateway's own opaque ones.

use parking_lot::Mutex;
use std::collections::HashMap;
use vkdg_core::efficiency::{cache_reason, CacheDiagnostic, LARGE_CACHE_WRITE_TOKENS};
use vkdg_core::pricing::BilledTokens;

/// Conversations tracked at once; adding one beyond this drops the least recently used.
pub const MAX_SESSIONS: usize = 4_096;
/// Longest key, session reference or model name (bytes) a conversation may carry; a longer one
/// is not tracked.
const MAX_NAME_BYTES: usize = 128;
/// How long a five-minute cache entry lives after it was last used.
const FIVE_MINUTES_MS: i64 = 300_000;
/// How long a one-hour cache entry lives after it was last used.
const ONE_HOUR_MS: i64 = 3_600_000;
/// A request counts as running alongside the previous one only when that one was still running
/// this long after it started: a row is settled a moment after its response ends, which must
/// not turn back-to-back requests into parallel ones.
const OVERLAP_SLACK_MS: i64 = 1_000;

/// The conversation a request belongs to: client key id, session reference and upstream model.
/// Cache entries are per model, so a model change starts a conversation of its own.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Conversation {
    key: String,
    session: String,
    model: String,
}

impl Conversation {
    /// `None` when a name is empty or too long to track.
    pub fn new(key: &str, session: &str, model: &str) -> Option<Self> {
        [key, session, model]
            .iter()
            .all(|name| !name.is_empty() && name.len() <= MAX_NAME_BYTES)
            .then(|| Self {
                key: key.to_owned(),
                session: session.to_owned(),
                model: model.to_owned(),
            })
    }
}

/// One settled request, as the history keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub started_at_ms: i64,
    /// When its response ended; at least the start.
    pub ended_at_ms: i64,
    pub connection: String,
    pub message_count: Option<u32>,
    /// Input tokens the provider reported, cached ones included.
    pub input_tokens: Option<u64>,
    /// The request wrote entries that live an hour.
    pub wrote_one_hour: bool,
}

/// What a response reported writing to the provider's cache, by lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheWrite {
    /// Every token written, whatever its lifetime.
    pub total: u64,
    /// As the provider reported them: `None` = no such figure, never a reported zero.
    pub five_minute: Option<u64>,
    pub one_hour: Option<u64>,
    /// Written tokens the provider gave no lifetime for; `None` when nothing was written.
    pub unspecified: Option<u64>,
}

impl CacheWrite {
    /// The write the usage meter read from a response. The reported lifetimes are trusted over
    /// the aggregate when they add up to more, as the meter's own split does.
    pub fn of(tokens: BilledTokens) -> Self {
        let split = tokens.cache_write_split();
        let total = split.total();
        Self {
            total,
            five_minute: tokens.cache_write_5m,
            one_hour: tokens.cache_write_1h,
            unspecified: (total > 0).then_some(split.unspecified),
        }
    }
}

struct Entry {
    /// The request that started last among those that settled.
    last: Seen,
    /// The conversation has written one-hour entries, so its gaps are judged against an hour.
    one_hour: bool,
    last_used: u64,
}

#[derive(Default)]
struct State {
    conversations: HashMap<Conversation, Entry>,
    /// Counts uses, to find the least recently used conversation.
    clock: u64,
}

/// The newest request of each conversation. See the module docs.
#[derive(Default)]
pub struct CacheHistory {
    state: Mutex<State>,
}

struct Previous {
    seen: Seen,
    one_hour: bool,
}

/// How a request relates to the one before it, and the reason that follows.
struct Comparison {
    previous_gap_ms: Option<i64>,
    connection_changed: Option<bool>,
    message_count_delta: Option<i64>,
    input_tokens_delta: Option<i64>,
    reason: &'static str,
}

impl Comparison {
    /// A reason with nothing to compare.
    const fn only(reason: &'static str) -> Self {
        Self {
            previous_gap_ms: None,
            connection_changed: None,
            message_count_delta: None,
            input_tokens_delta: None,
            reason,
        }
    }
}

impl CacheHistory {
    /// The diagnostic for a request that wrote to the cache, set against the previous request of
    /// its conversation. `followed` pairs the conversation with the request as it settled; `None`
    /// means the request cannot be followed (no session reference, model or connection). Nothing
    /// is remembered: [`CacheHistory::record`] does that once the row is stored, so a diagnosis
    /// that is never stored leaves no trace.
    pub fn diagnose(
        &self,
        followed: Option<(&Conversation, &Seen)>,
        write: CacheWrite,
    ) -> CacheDiagnostic {
        let comparison = followed.map_or_else(
            || Comparison::only(cache_reason::UNTRACKED_SESSION),
            |(conversation, seen)| compare(self.previous(conversation).as_ref(), seen, write.total),
        );
        CacheDiagnostic {
            previous_gap_ms: comparison.previous_gap_ms,
            connection_changed: comparison.connection_changed,
            message_count_delta: comparison.message_count_delta,
            input_tokens_delta: comparison.input_tokens_delta,
            reason: comparison.reason.to_owned(),
            large_write: write.total >= LARGE_CACHE_WRITE_TOKENS,
            cache_write_5m_tokens: write.five_minute,
            cache_write_1h_tokens: write.one_hour,
            cache_write_unspecified_tokens: write.unspecified,
        }
    }

    /// Remembers a settled request as its conversation's newest, unless one that started later
    /// is already there: an earlier request that settles late never overwrites a later one.
    pub fn record(&self, conversation: &Conversation, seen: Seen) {
        let mut state = self.state.lock();
        state.clock += 1;
        let clock = state.clock;
        if let Some(entry) = state.conversations.get_mut(conversation) {
            entry.one_hour |= seen.wrote_one_hour;
            entry.last_used = clock;
            if seen.started_at_ms >= entry.last.started_at_ms {
                entry.last = seen;
            }
            return;
        }
        if state.conversations.len() >= MAX_SESSIONS {
            drop_least_recently_used(&mut state.conversations);
        }
        state.conversations.insert(
            conversation.clone(),
            Entry {
                one_hour: seen.wrote_one_hour,
                last: seen,
                last_used: clock,
            },
        );
    }

    /// Conversations tracked now.
    pub fn tracked_conversations(&self) -> usize {
        self.state.lock().conversations.len()
    }

    fn previous(&self, conversation: &Conversation) -> Option<Previous> {
        let state = self.state.lock();
        state.conversations.get(conversation).map(|entry| Previous {
            seen: entry.last.clone(),
            one_hour: entry.one_hour,
        })
    }
}

fn drop_least_recently_used(conversations: &mut HashMap<Conversation, Entry>) {
    let oldest = conversations
        .iter()
        .min_by_key(|(_, entry)| entry.last_used)
        .map(|(conversation, _)| conversation.clone());
    if let Some(oldest) = oldest {
        conversations.remove(&oldest);
    }
}

/// The reason a request that wrote `written` tokens wrote them, given the request before it.
///
/// The question is whether a prefix was rewritten. A write no larger than the conversation's
/// growth is just the new turn. Beyond that, the first explanation that holds is given, from
/// the surest (another account, an overlapping request, a shrunken conversation) to the weakest
/// (a gap longer than a cache lifetime) and, when none holds, an honest "unexplained".
fn compare(previous: Option<&Previous>, seen: &Seen, written: u64) -> Comparison {
    let Some(previous) = previous else {
        return Comparison::only(cache_reason::FIRST_OBSERVATION);
    };
    let before = &previous.seen;
    if seen.started_at_ms < before.started_at_ms {
        // It settled after a request that started later, so that one ran alongside it. There is
        // no earlier request left to compare with, and a gap to a later one would be negative.
        return Comparison::only(cache_reason::CONCURRENT_REQUEST);
    }
    let gap_ms = seen.started_at_ms.saturating_sub(before.started_at_ms);
    let connection_changed = before.connection != seen.connection;
    let message_count_delta = difference(
        seen.message_count.map(u64::from),
        before.message_count.map(u64::from),
    );
    let input_tokens_delta = difference(seen.input_tokens, before.input_tokens);

    let only_new_content = input_tokens_delta
        .is_some_and(|growth| u64::try_from(growth).is_ok_and(|growth| written <= growth));
    let shrank = [message_count_delta, input_tokens_delta]
        .iter()
        .any(|delta| delta.is_some_and(|delta| delta < 0));
    let lifetime_ms = if previous.one_hour {
        ONE_HOUR_MS
    } else {
        FIVE_MINUTES_MS
    };
    let reason = if only_new_content {
        cache_reason::NEW_CONTENT
    } else if connection_changed {
        cache_reason::ACCOUNT_CHANGED
    } else if before.ended_at_ms.saturating_sub(seen.started_at_ms) > OVERLAP_SLACK_MS {
        cache_reason::CONCURRENT_REQUEST
    } else if shrank {
        cache_reason::CONTEXT_SHRANK
    } else if gap_ms > lifetime_ms {
        cache_reason::COMPATIBLE_WITH_EXPIRY
    } else {
        cache_reason::UNEXPLAINED
    };
    Comparison {
        previous_gap_ms: Some(gap_ms),
        connection_changed: Some(connection_changed),
        message_count_delta,
        input_tokens_delta,
        reason,
    }
}

/// `now - then`, when both are known.
fn difference(now: Option<u64>, then: Option<u64>) -> Option<i64> {
    let (now, then) = (i64::try_from(now?).ok()?, i64::try_from(then?).ok()?);
    Some(now.saturating_sub(then))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: i64 = 60_000;

    fn conversation() -> Conversation {
        Conversation::new("key-1", "0123456789abcdef", "claude-sonnet").unwrap()
    }

    fn seen(start: i64, end: i64, connection: &str, messages: u32, input: u64) -> Seen {
        Seen {
            started_at_ms: start,
            ended_at_ms: end,
            connection: connection.into(),
            message_count: Some(messages),
            input_tokens: Some(input),
            wrote_one_hour: false,
        }
    }

    fn write(total: u64) -> CacheWrite {
        CacheWrite {
            total,
            five_minute: None,
            one_hour: None,
            unspecified: Some(total),
        }
    }

    /// The previous request: 10 s long, on `a`, 10 messages, 100K input.
    fn before() -> Seen {
        seen(0, 10_000, "a", 10, 100_000)
    }

    fn diagnose(previous: Seen, current: &Seen, written: u64) -> CacheDiagnostic {
        let history = CacheHistory::default();
        history.record(&conversation(), previous);
        history.diagnose(Some((&conversation(), current)), write(written))
    }

    // Refutes a history that explains the first request of a conversation with a gap, an
    // account change or a shrink it has no previous request to measure.
    #[test]
    fn the_first_request_of_a_conversation_is_a_first_observation_with_nothing_compared() {
        let history = CacheHistory::default();
        let d = history.diagnose(
            Some((&conversation(), &seen(5_000, 9_000, "a", 3, 30_000))),
            write(30_000),
        );
        assert_eq!(d.reason, cache_reason::FIRST_OBSERVATION);
        assert_eq!(
            (d.previous_gap_ms, d.connection_changed),
            (None, None),
            "no previous request: unknown, never zero or false"
        );
        assert_eq!((d.message_count_delta, d.input_tokens_delta), (None, None));
        assert!(!d.large_write);
    }

    // Refutes reasons that claim more than the history shows: each row is a request whose
    // evidence supports one label, in the order the surest explanation wins.
    #[test]
    fn each_reason_follows_from_what_the_history_shows() {
        // (case, current request, tokens written, reason)
        let cases = [
            (
                "a write no larger than the growth is the new turn",
                seen(MINUTE, MINUTE + 5_000, "a", 12, 108_000),
                8_000,
                cache_reason::NEW_CONTENT,
            ),
            (
                "another account has its own cache, however recent",
                seen(MINUTE, MINUTE + 5_000, "b", 12, 101_000),
                100_500,
                cache_reason::ACCOUNT_CHANGED,
            ),
            (
                "fewer messages and fewer tokens: the conversation was cut",
                seen(MINUTE, MINUTE + 5_000, "a", 4, 40_000),
                40_000,
                cache_reason::CONTEXT_SHRANK,
            ),
            (
                "seven minutes of silence outlast the five-minute entry",
                seen(7 * MINUTE, 7 * MINUTE + 5_000, "a", 12, 101_000),
                100_000,
                cache_reason::COMPATIBLE_WITH_EXPIRY,
            ),
            (
                "a rewrite within the lifetime, same account, nothing shrunk",
                seen(MINUTE, MINUTE + 5_000, "a", 12, 101_000),
                100_000,
                cache_reason::UNEXPLAINED,
            ),
        ];
        for (case, current, written, reason) in cases {
            let d = diagnose(before(), &current, written);
            assert_eq!(d.reason, reason, "{case}");
        }
    }

    // Refutes ignoring that a request can start before the previous one ended: the earlier
    // request's entry may not have existed yet, whatever the gap says.
    #[test]
    fn a_request_that_started_while_the_previous_one_ran_is_concurrent() {
        let running = seen(0, 3 * MINUTE, "a", 10, 100_000);
        let d = diagnose(
            running,
            &seen(MINUTE, 2 * MINUTE, "a", 10, 100_500),
            100_000,
        );
        assert_eq!(d.reason, cache_reason::CONCURRENT_REQUEST);
        assert_eq!(
            d.previous_gap_ms,
            Some(MINUTE),
            "start to start, not negative"
        );
    }

    // Refutes calling back-to-back requests parallel because a row is settled a moment after
    // its response ended: the previous request must have run on past the start by more than
    // the slack, which is inclusive.
    #[test]
    fn a_request_right_after_the_previous_one_ended_is_not_concurrent() {
        let reason = |ended_after_start: i64| {
            let previous = seen(0, MINUTE + ended_after_start, "a", 10, 100_000);
            let current = seen(MINUTE, MINUTE + 5_000, "a", 12, 101_000);
            diagnose(previous, &current, 100_000).reason
        };
        assert_eq!(reason(200), cache_reason::UNEXPLAINED, "settlement lag");
        assert_eq!(
            reason(1_000),
            cache_reason::UNEXPLAINED,
            "the slack is inclusive"
        );
        assert_eq!(reason(1_001), cache_reason::CONCURRENT_REQUEST);
    }

    // Refutes a fixed five-minute lifetime for every session: once a conversation wrote
    // one-hour entries, a ten-minute gap says nothing about expiry, an hour and more does.
    #[test]
    fn a_conversation_that_wrote_one_hour_entries_is_judged_against_an_hour() {
        let mut previous = before();
        previous.wrote_one_hour = true;
        let ten_minutes = seen(10 * MINUTE, 10 * MINUTE + 1_000, "a", 12, 101_000);
        let d = diagnose(previous.clone(), &ten_minutes, 100_000);
        assert_eq!(d.reason, cache_reason::UNEXPLAINED);
        let two_hours = seen(120 * MINUTE, 120 * MINUTE + 1_000, "a", 12, 101_000);
        let d = diagnose(previous, &two_hours, 100_000);
        assert_eq!(d.reason, cache_reason::COMPATIBLE_WITH_EXPIRY);

        // The flag is sticky: a later request that wrote only five-minute entries keeps it.
        let history = CacheHistory::default();
        let mut first = before();
        first.wrote_one_hour = true;
        history.record(&conversation(), first);
        history.record(&conversation(), seen(MINUTE, 2 * MINUTE, "a", 11, 104_000));
        let later = seen(11 * MINUTE, 11 * MINUTE + 1_000, "a", 12, 105_000);
        let d = history.diagnose(Some((&conversation(), &later)), write(100_000));
        assert_eq!(d.previous_gap_ms, Some(10 * MINUTE));
        assert_eq!(d.reason, cache_reason::UNEXPLAINED);
    }

    // Refutes deltas that invent a value for an unknown figure: a request with no reported
    // input or message count has no delta, not a delta against zero.
    #[test]
    fn deltas_are_signed_and_absent_when_either_side_is_unknown() {
        let mut current = seen(MINUTE, MINUTE + 1_000, "a", 4, 40_000);
        let d = diagnose(before(), &current, 40_000);
        assert_eq!(
            (d.message_count_delta, d.input_tokens_delta),
            (Some(-6), Some(-60_000))
        );
        assert_eq!(
            (d.connection_changed, d.previous_gap_ms),
            (Some(false), Some(MINUTE))
        );

        current.message_count = None;
        current.input_tokens = None;
        let d = diagnose(before(), &current, 40_000);
        assert_eq!((d.message_count_delta, d.input_tokens_delta), (None, None));
        let mut unknown_before = before();
        unknown_before.input_tokens = None;
        let known = seen(MINUTE, MINUTE + 1_000, "a", 12, 101_000);
        assert_eq!(
            diagnose(unknown_before, &known, 100_000).input_tokens_delta,
            None
        );
    }

    // Refutes an out-of-order completion that overwrites the later request's history, and a
    // late settlement compared with a request that started after it (a negative gap).
    #[test]
    fn an_earlier_request_settling_late_is_never_compared_nor_overwrites_the_later_one() {
        let history = CacheHistory::default();
        let conv = conversation();
        let later = seen(200_000, 210_000, "b", 20, 150_000);
        history.record(&conv, later);

        let earlier = seen(100_000, 400_000, "a", 18, 140_000);
        let d = history.diagnose(Some((&conv, &earlier)), write(140_000));
        assert_eq!(d.reason, cache_reason::CONCURRENT_REQUEST);
        assert_eq!(
            (
                d.previous_gap_ms,
                d.connection_changed,
                d.input_tokens_delta
            ),
            (None, None, None),
            "a later request is not its predecessor"
        );
        history.record(&conv, earlier);

        // The newest by start is still the later one: its connection and size are compared.
        let next = seen(500_000, 510_000, "b", 22, 152_000);
        let d = history.diagnose(Some((&conv, &next)), write(2_000));
        assert_eq!(d.previous_gap_ms, Some(300_000));
        assert_eq!(d.connection_changed, Some(false));
        assert_eq!(d.input_tokens_delta, Some(2_000));
        assert_eq!(d.reason, cache_reason::NEW_CONTENT);
    }

    // Refutes a gap that can go negative: whatever the start and end times, a compared gap
    // is the start-to-start distance of requests in start order.
    #[test]
    fn a_compared_gap_is_never_negative() {
        let starts = [0, 1, 10, 5_000, 300_001];
        for previous_start in starts {
            for current_start in starts {
                for previous_len in [0, 7, 400_000] {
                    let previous = seen(previous_start, previous_start + previous_len, "a", 1, 1);
                    let current = seen(current_start, current_start + 1, "a", 2, 9);
                    let d = diagnose(previous, &current, 8);
                    assert!(
                        d.previous_gap_ms.map_or(true, |gap| gap >= 0),
                        "{previous_start} -> {current_start}: {:?}",
                        d.previous_gap_ms
                    );
                    assert_eq!(d.previous_gap_ms.is_some(), current_start >= previous_start);
                }
            }
        }
    }

    // Refutes a request that cannot be followed being given a first-observation story.
    #[test]
    fn an_untracked_request_says_so_and_still_reports_lifetimes_and_size() {
        let history = CacheHistory::default();
        let reported = CacheWrite {
            total: 150_000,
            five_minute: Some(50_000),
            one_hour: Some(100_000),
            unspecified: Some(0),
        };
        let d = history.diagnose(None, reported);
        assert_eq!(d.reason, cache_reason::UNTRACKED_SESSION);
        assert!(d.large_write);
        assert_eq!(
            (
                d.cache_write_5m_tokens,
                d.cache_write_1h_tokens,
                d.cache_write_unspecified_tokens
            ),
            (Some(50_000), Some(100_000), Some(0))
        );
        assert!(Conversation::new("k", "", "m").is_none());
        assert!(Conversation::new("k", "s", &"m".repeat(MAX_NAME_BYTES + 1)).is_none());
    }

    // Refutes a size flag that is off by one at the 100K boundary.
    #[test]
    fn a_write_of_one_hundred_thousand_tokens_is_large_and_one_fewer_is_not() {
        let history = CacheHistory::default();
        assert!(history.diagnose(None, write(100_000)).large_write);
        assert!(!history.diagnose(None, write(99_999)).large_write);
    }

    // Refutes lifetimes that are invented or double counted: only what the provider reported
    // is a 5m or 1h figure, and the rest of the write is explicitly unspecified.
    #[test]
    fn lifetimes_come_from_the_reported_split_and_the_rest_is_unspecified() {
        let tokens = |cache_write, five, one| BilledTokens {
            input: 1_000,
            cache_write,
            cache_write_5m: five,
            cache_write_1h: one,
            ..BilledTokens::default()
        };
        let none = CacheWrite::of(tokens(500, None, None));
        assert_eq!(
            (none.five_minute, none.one_hour, none.unspecified),
            (None, None, Some(500)),
            "an aggregate with no split: every token's lifetime is unknown"
        );
        let split = CacheWrite::of(tokens(500, Some(200), Some(300)));
        assert_eq!(
            (split.five_minute, split.one_hour, split.unspecified),
            (Some(200), Some(300), Some(0))
        );
        let partial = CacheWrite::of(tokens(500, None, Some(100)));
        assert_eq!(
            (partial.five_minute, partial.one_hour, partial.unspecified),
            (None, Some(100), Some(400))
        );
        let nothing = CacheWrite::of(tokens(0, None, None));
        assert_eq!(
            (nothing.total, nothing.unspecified),
            (0, None),
            "no write: no lifetime figure"
        );
        let over = CacheWrite::of(tokens(100, Some(300), Some(200)));
        assert_eq!(
            (over.total, over.unspecified),
            (500, Some(0)),
            "reported lifetimes outrank a smaller aggregate"
        );
    }

    // Refutes unbounded history and an eviction that forgets the conversation in use.
    #[test]
    fn conversations_are_bounded_and_the_least_recently_used_one_goes() {
        let history = CacheHistory::default();
        let named = |n: usize| Conversation::new("key", &format!("{n:016x}"), "m").unwrap();
        for n in 0..MAX_SESSIONS {
            history.record(&named(n), seen(1, 2, "a", 1, 1));
        }
        history.record(&named(0), seen(3, 4, "a", 1, 1));
        history.record(&named(MAX_SESSIONS), seen(5, 6, "a", 1, 1));
        assert_eq!(history.tracked_conversations(), MAX_SESSIONS);
        let reason = |n: usize| {
            let probe = seen(9, 10, "a", 1, 1);
            history.diagnose(Some((&named(n), &probe)), write(5)).reason
        };
        assert_ne!(
            reason(0),
            cache_reason::FIRST_OBSERVATION,
            "recently used, kept"
        );
        assert_eq!(
            reason(1),
            cache_reason::FIRST_OBSERVATION,
            "idle longest, dropped"
        );
    }

    // Refutes a history whose newest request depends on which thread settled last.
    #[test]
    fn concurrent_settlements_in_any_order_keep_the_request_that_started_last() {
        let history = CacheHistory::default();
        let conv = conversation();
        std::thread::scope(|threads| {
            for t in 0..8_i64 {
                let (history, conv) = (&history, &conv);
                threads.spawn(move || {
                    for n in 0..100_i64 {
                        let start = (7 - t) * 1_000 + n;
                        history.record(conv, seen(start, start + 1, "a", 1, 1));
                    }
                });
            }
        });
        let probe = seen(10_000, 10_001, "a", 2, 9);
        let d = history.diagnose(Some((&conv, &probe)), write(8));
        assert_eq!(
            d.previous_gap_ms,
            Some(10_000 - 7_099),
            "start 7099 was the newest"
        );
    }
}
