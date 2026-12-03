//! Upstream refusals that say an account's budget is spent.
//!
//! A spent budget is neither a bad request nor a passing rate limit. It says nothing
//! about the payload, so the same request is good for a sibling account; and it does
//! not clear in seconds, so the account must leave rotation until its reset instead of
//! being probed again on a short backoff.
//!
//! Providers report it three ways: HTTP 402, a 429 whose code is `insufficient_quota`
//! (`OpenAI`), and a 400 `invalid_request_error` whose message names the spent budget
//! (Anthropic: "You have reached your specified workspace API usage limits. You will
//! regain access on 2027-01-01 at 00:00 UTC." and "Your credit balance is too low ...").
//!
//! Only the 400/403/429 forms are read from the body, and only by the *start* of the
//! error message. A real payload error that merely quotes the sentence (a prompt that
//! discusses it) never starts with it, so no ordinary 400 is cooled or retried.

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use serde_json::Value;

/// A refusal that says the account's budget is spent.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct BudgetExhausted {
    /// When the upstream said access returns, if it said.
    pub(super) reset: Option<DateTime<Utc>>,
}

/// Normalize a budget refusal into the existing account-capacity path.
/// The body reset takes precedence over a generic retry header.
pub(super) fn classify(
    code: u16,
    message: &str,
    retry_after: Option<u32>,
    now: DateTime<Utc>,
) -> (u16, Option<u32>) {
    let Some(budget) = exhausted(code, message) else {
        return (code, retry_after);
    };
    let reset_wait = budget
        .reset
        .map(|reset| (reset - now).num_seconds())
        .filter(|secs| *secs > 0 && *secs <= vkdg_connections::connection::MAX_BUDGET_RESET_SECS)
        .and_then(|secs| u32::try_from(secs).ok());
    (402, reset_wait.or(retry_after))
}

/// `Some` when an upstream refusal (`code`, and the body text in `message`) says the
/// account's budget is spent.
pub(super) fn exhausted(code: u16, message: &str) -> Option<BudgetExhausted> {
    let body = Body::parse(message);
    let spent = match code {
        402 => true,
        400 | 403 | 429 => body.says_budget_spent(),
        _ => false,
    };
    spent.then(|| BudgetExhausted {
        reset: parse_reset(&body.text),
    })
}

/// The parts of an upstream error body classification reads.
struct Body {
    /// `error.message`; the whole text when the body is not a JSON error object.
    text: String,
    /// `error.type` and `error.code`.
    kinds: Vec<String>,
}

impl Body {
    fn parse(raw: &str) -> Self {
        let json: Option<Value> = serde_json::from_str(raw).ok();
        let error = json
            .as_ref()
            .and_then(|v| v.get("error"))
            .filter(|e| e.is_object());
        let field = |name: &str| {
            error
                .and_then(|e| e.get(name))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        Self {
            text: field("message").unwrap_or_else(|| raw.to_owned()),
            kinds: ["type", "code"].into_iter().filter_map(field).collect(),
        }
    }

    fn says_budget_spent(&self) -> bool {
        if self.kinds.iter().any(|k| k == "insufficient_quota") {
            return true;
        }
        let text = self.text.trim_start().to_ascii_lowercase();
        text.starts_with("your credit balance is too low")
            || text.starts_with("you have reached your specified workspace api usage limits")
            || text.starts_with("you have reached your specified api usage limits")
    }
}

/// The instant in "... You will regain access on 2027-01-01 at 00:00 UTC.", when the
/// text states one. A zone other than UTC, or a date without a time, is not guessed.
fn parse_reset(text: &str) -> Option<DateTime<Utc>> {
    const MARKER: &str = "regain access on ";
    let start = text.to_ascii_lowercase().find(MARKER)? + MARKER.len();
    let mut words = text[start..]
        .split_whitespace()
        .map(|w| w.trim_end_matches(['.', ',']));
    let date = NaiveDate::parse_from_str(words.next()?, "%Y-%m-%d").ok()?;
    if !words.next()?.eq_ignore_ascii_case("at") {
        return None;
    }
    let clock = words.next()?;
    let time = NaiveTime::parse_from_str(clock, "%H:%M:%S")
        .or_else(|_| NaiveTime::parse_from_str(clock, "%H:%M"))
        .ok()?;
    if !words.next()?.eq_ignore_ascii_case("utc") {
        return None;
    }
    Some(date.and_time(time).and_utc())
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    /// What Anthropic answered, verbatim, when the workspace spend limit was reached.
    const WORKSPACE_LIMIT: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"You have reached your specified workspace API usage limits. You will regain access on 2027-01-01 at 00:00 UTC."},"request_id":"req_011"}"#;

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    // Plausible wrong impl: the production 400 is read as an ordinary invalid request,
    // or its reset date is lost, so the account is either retried on every request or
    // held for a guessed time instead of the stated one.
    #[test]
    fn the_workspace_usage_limit_refusal_is_budget_exhaustion_with_its_reset() {
        assert_eq!(
            exhausted(400, WORKSPACE_LIMIT),
            Some(BudgetExhausted {
                reset: Some(utc(2027, 1, 1, 0, 0))
            })
        );
    }

    // Plausible wrong impl: only the dated message is known, so a low-credit refusal
    // (no reset) keeps being retried; or a missing date turns into a made-up one.
    #[test]
    fn a_low_credit_refusal_and_an_insufficient_quota_429_are_exhaustion_without_a_reset() {
        let credit = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."}}"#;
        assert_eq!(
            exhausted(400, credit),
            Some(BudgetExhausted { reset: None })
        );
        let quota = r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details.","type":"insufficient_quota","param":null,"code":"insufficient_quota"}}"#;
        assert_eq!(exhausted(429, quota), Some(BudgetExhausted { reset: None }));
    }

    // Plausible wrong impl: every 400 (or every `invalid_request_error`) is a budget
    // problem. A malformed payload must stay the client's error: no cooldown, no retry
    // on a sibling that would refuse it the same way. Includes a payload error that
    // quotes the budget sentence mid-text, and the sentence on statuses that are not
    // budget statuses.
    #[test]
    fn invalid_payloads_and_other_statuses_are_not_budget_exhaustion() {
        let bad_payload = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.0.content: Input should be a valid list"}}"#;
        assert_eq!(exhausted(400, bad_payload), None);

        let quoting = r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.3.content.0.text: \"You have reached your specified workspace API usage limits\" is not allowed here"}}"#;
        assert_eq!(exhausted(400, quoting), None);

        assert_eq!(exhausted(400, "upstream said 400"), None);
        for code in [401, 404, 413, 500, 503, 529] {
            assert_eq!(exhausted(code, WORKSPACE_LIMIT), None, "status {code}");
        }
    }

    // Plausible wrong impl: 402 stops counting once classification reads bodies, or a
    // body-less 402 (Kiro) is no longer exhaustion. A reset it states is still honoured.
    #[test]
    fn a_402_is_always_exhaustion_and_keeps_a_reset_it_states() {
        assert_eq!(
            exhausted(402, "out of credits"),
            Some(BudgetExhausted { reset: None })
        );
        assert_eq!(
            exhausted(402, WORKSPACE_LIMIT).and_then(|b| b.reset),
            Some(utc(2027, 1, 1, 0, 0))
        );
    }

    // Plausible wrong impl: a guessed reset. Anything but `<date> at <time> UTC` gives
    // no reset (the connection then takes the legacy hold), never a wrong instant.
    #[test]
    fn a_reset_is_read_only_when_date_time_and_utc_are_all_stated() {
        let said = |tail: &str| {
            let body = format!(
                r#"{{"error":{{"type":"invalid_request_error","message":"You have reached your specified API usage limits. You will regain access on {tail}"}}}}"#
            );
            exhausted(400, &body).expect("still exhaustion").reset
        };
        assert_eq!(
            said("2027-01-01 at 00:00 UTC."),
            Some(utc(2027, 1, 1, 0, 0))
        );
        assert_eq!(
            said("2026-12-31 at 23:59 UTC"),
            Some(utc(2026, 12, 31, 23, 59))
        );
        assert_eq!(
            said("2026-12-31 at 23:59:30 UTC."),
            Some(utc(2026, 12, 31, 23, 59) + chrono::Duration::seconds(30))
        );
        assert_eq!(
            said("2027-01-01 at 00:00 PST."),
            None,
            "zone is not guessed"
        );
        assert_eq!(said("2027-01-01."), None, "date alone has no instant");
        assert_eq!(said("soon."), None);
        assert_eq!(said("2027-13-45 at 00:00 UTC."), None, "not a date");
    }

    // Refutes losing a reset in normalization, or accepting a past/bogus reset.
    #[test]
    fn normalization_preserves_valid_resets_and_unrelated_statuses() {
        let now = utc(2026, 12, 3, 0, 0);
        assert_eq!(
            classify(400, WORKSPACE_LIMIT, Some(30), now),
            (402, Some(29 * 86400))
        );
        assert_eq!(
            classify(400, WORKSPACE_LIMIT, None, utc(2027, 1, 2, 0, 0)),
            (402, None)
        );
        assert_eq!(
            classify(400, WORKSPACE_LIMIT, None, utc(2025, 1, 1, 0, 0)),
            (402, None)
        );
        assert_eq!(
            classify(400, "invalid request", Some(7), now),
            (400, Some(7))
        );
        assert_eq!(classify(402, "no credits", Some(30), now), (402, Some(30)));
    }
}
