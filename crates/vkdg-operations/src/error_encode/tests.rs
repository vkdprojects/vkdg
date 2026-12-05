//! Expected statuses and error types are written by hand from the Anthropic and `OpenAI`
//! error documentation and from the pipeline's pre-existing mapping.

use serde_json::{json, Value};
use vkdg_core::{ApiType, VkdgError};

use super::{client_error, stream_error_frame};

fn upstream(code: u16) -> VkdgError {
    VkdgError::UpstreamError {
        code,
        message: "m".into(),
        retry_after: None,
    }
}

struct Case {
    err: VkdgError,
    message: &'static str,
    status: u16,
    anthropic_type: &'static str,
    openai_type: &'static str,
    openai_code: Option<&'static str>,
}

fn case(
    err: VkdgError,
    message: &'static str,
    status: u16,
    anthropic_type: &'static str,
    openai_type: &'static str,
) -> Case {
    Case {
        err,
        message,
        status,
        anthropic_type,
        openai_type,
        openai_code: None,
    }
}

fn cases() -> Vec<Case> {
    vec![
        case(
            VkdgError::Unauthenticated,
            "unauthenticated",
            401,
            "authentication_error",
            "authentication_error",
        ),
        case(
            VkdgError::Unauthorized,
            "unauthorized",
            403,
            "permission_error",
            "permission_error",
        ),
        case(
            VkdgError::AdmissionRejected {
                reason: "full".into(),
            },
            "admission rejected: full",
            503,
            "overloaded_error",
            "server_error",
        ),
        case(
            VkdgError::CapabilityUnsupported {
                capability: "vision".into(),
            },
            "capability unsupported: vision",
            400,
            "invalid_request_error",
            "invalid_request_error",
        ),
        case(
            VkdgError::NoEligibleConnection,
            "no eligible connection",
            502,
            "api_error",
            "server_error",
        ),
        case(
            VkdgError::NoRouteMatched,
            "no route matches the requested model",
            502,
            "api_error",
            "server_error",
        ),
        // A model nobody serves: the dialects' own wording, and the code `OpenAI` clients
        // branch on.
        Case {
            openai_code: Some("model_not_found"),
            ..case(
                VkdgError::ModelNotFound {
                    model: "qwen3-coder".into(),
                    detail: "no configured connection serves it".into(),
                },
                "model `qwen3-coder` not found: no configured connection serves it",
                404,
                "not_found_error",
                "invalid_request_error",
            )
        },
        case(
            VkdgError::PluginError {
                plugin_id: "p".into(),
                message: "boom".into(),
            },
            "plugin error (p): boom",
            500,
            "api_error",
            "server_error",
        ),
        case(
            VkdgError::ConfigInvalid {
                field: "f".into(),
                message: "bad".into(),
            },
            "config invalid: f: bad",
            400,
            "invalid_request_error",
            "invalid_request_error",
        ),
        case(
            VkdgError::BodyTooLarge { limit_bytes: 10 },
            "request body exceeds 10 bytes",
            413,
            "request_too_large",
            "invalid_request_error",
        ),
        case(
            VkdgError::UnsupportedContentEncoding {
                supported: "gzip, zstd".into(),
            },
            "unsupported content-encoding; supported: gzip, zstd",
            415,
            "invalid_request_error",
            "invalid_request_error",
        ),
        case(
            VkdgError::CredentialRevoked {
                status: 400,
                message: "revoked".into(),
            },
            "credential revoked (400): revoked",
            401,
            "authentication_error",
            "authentication_error",
        ),
        case(
            VkdgError::Internal("x".into()),
            "internal: x",
            500,
            "api_error",
            "server_error",
        ),
        case(
            VkdgError::BudgetExceeded {
                estimated_usd: 2.0,
                limit_usd: 1.0,
            },
            "budget exceeded: request estimated cost 2 exceeds limit 1",
            402,
            "budget_exceeded_error",
            "budget_exceeded",
        ),
        case(
            VkdgError::SpendCapReached {
                connection: "claude-api".into(),
                detail: "day limit reached: $10.00 of $10.00 spent in the last 24 hours".into(),
                resets_in_secs: Some(600),
            },
            "spend cap reached on connection claude-api: day limit reached: $10.00 of $10.00 spent in the last 24 hours",
            402,
            "spend_cap_exceeded_error",
            "spend_cap_exceeded",
        ),
        // Upstream errors follow their effective status.
        case(
            upstream(400),
            "upstream error 400: m",
            400,
            "invalid_request_error",
            "invalid_request_error",
        ),
        case(
            upstream(401),
            "upstream error 401: m",
            401,
            "authentication_error",
            "authentication_error",
        ),
        case(
            upstream(402),
            "upstream error 402: m",
            402,
            "billing_error",
            "invalid_request_error",
        ),
        case(
            upstream(403),
            "upstream error 403: m",
            403,
            "permission_error",
            "permission_error",
        ),
        case(
            upstream(404),
            "upstream error 404: m",
            404,
            "not_found_error",
            "invalid_request_error",
        ),
        case(
            upstream(413),
            "upstream error 413: m",
            413,
            "request_too_large",
            "invalid_request_error",
        ),
        case(
            upstream(422),
            "upstream error 422: m",
            422,
            "invalid_request_error",
            "invalid_request_error",
        ),
        Case {
            openai_code: Some("rate_limit_exceeded"),
            ..case(
                upstream(429),
                "upstream error 429: m",
                429,
                "rate_limit_error",
                "rate_limit_error",
            )
        },
        case(
            upstream(500),
            "upstream error 500: m",
            500,
            "api_error",
            "server_error",
        ),
        case(
            upstream(503),
            "upstream error 503: m",
            503,
            "api_error",
            "server_error",
        ),
        case(
            upstream(504),
            "upstream error 504: m",
            504,
            "timeout_error",
            "server_error",
        ),
        // 529 (Anthropic overloaded) reaches the client as 429.
        Case {
            openai_code: Some("rate_limit_exceeded"),
            ..case(
                upstream(529),
                "upstream error 529: m",
                429,
                "rate_limit_error",
                "rate_limit_error",
            )
        },
        // Statuses that are not error statuses fall back to 502.
        case(
            upstream(0),
            "upstream error 0: m",
            502,
            "api_error",
            "server_error",
        ),
        case(
            upstream(200),
            "upstream error 200: m",
            502,
            "api_error",
            "server_error",
        ),
        case(
            upstream(700),
            "upstream error 700: m",
            502,
            "api_error",
            "server_error",
        ),
    ]
}

// Refutes: a table that drifts per dialect, a status/type pair that disagrees with the
// pipeline's pre-existing mapping, or upstream errors all labelled overloaded_error.
#[test]
fn every_error_maps_to_the_documented_status_type_and_message() {
    for c in cases() {
        let anth = client_error(&ApiType::AnthropicMessages, &c.err);
        assert_eq!(anth.status, c.status, "anthropic status for {}", c.message);
        assert_eq!(
            serde_json::from_slice::<Value>(&anth.body).unwrap(),
            json!({"type":"error","error":{"type":c.anthropic_type,"message":c.message}}),
            "anthropic body for {}",
            c.message
        );

        let oai = client_error(&ApiType::OpenAiChatCompletions, &c.err);
        assert_eq!(oai.status, c.status, "openai status for {}", c.message);
        assert_eq!(
            serde_json::from_slice::<Value>(&oai.body).unwrap(),
            json!({"error":{"message":c.message,"type":c.openai_type,
                            "param":null,"code":c.openai_code}}),
            "openai body for {}",
            c.message
        );
    }
}

// Refutes: dialect chosen by anything but the client's api type (the Responses and native
// dialects fall back to the Anthropic shape, as stream_encoder_for does).
#[test]
fn only_openai_chat_clients_get_the_openai_shape() {
    let err = VkdgError::Unauthenticated;
    for api in [
        ApiType::AnthropicMessages,
        ApiType::VkdgNative,
        ApiType::OpenAiResponses,
    ] {
        let body: Value = serde_json::from_slice(&client_error(&api, &err).body).unwrap();
        assert_eq!(body["type"], "error", "{api:?}");
    }
    let body: Value =
        serde_json::from_slice(&client_error(&ApiType::OpenAiChatCompletions, &err).body).unwrap();
    assert!(body.get("type").is_none() && body["error"]["type"] == "authentication_error");
}

// Refutes: dropping the upstream's retry-after so clients hammer a rate-limited account.
#[test]
fn retry_after_is_surfaced_only_for_upstream_errors() {
    let with = VkdgError::UpstreamError {
        code: 529,
        message: "busy".into(),
        retry_after: Some(30),
    };
    for api in [ApiType::AnthropicMessages, ApiType::OpenAiChatCompletions] {
        assert_eq!(client_error(&api, &with).retry_after, Some(30));
        assert_eq!(client_error(&api, &upstream(429)).retry_after, None);
        assert_eq!(
            client_error(&api, &VkdgError::Unauthorized).retry_after,
            None
        );
    }
}

// Refutes: a spend cap mapped to 429 or 5xx (SDKs retry those, so every agent loop would hammer
// the gateway for the hours the cap lasts) or sent with a retry-after that invites a retry.
#[test]
fn a_spend_cap_is_a_402_that_clients_do_not_retry() {
    // A windowed limit frees in a stated time; a total limit never frees by itself.
    for resets_in_secs in [Some(3_600), None] {
        let cap = VkdgError::SpendCapReached {
            connection: "c".into(),
            detail: "d".into(),
            resets_in_secs,
        };
        assert_eq!(cap.http_status(), 402);
        for api in [ApiType::AnthropicMessages, ApiType::OpenAiChatCompletions] {
            let out = client_error(&api, &cap);
            assert_eq!(
                (out.status, out.retry_after),
                (402, None),
                "{api:?} {resets_in_secs:?}"
            );
            assert!(!matches!(out.status, 408 | 409 | 429 | 500..=599));
        }
    }
}

// Refutes: a model nobody serves left among the routing errors (502, which SDKs retry, so an
// agent loop naming a model this gateway does not have hammers it for ever), sent with a
// retry-after that invites a retry, or worded like the model that exists but is busy.
#[test]
fn a_model_nobody_serves_is_a_404_that_clients_do_not_retry() {
    let missing = VkdgError::model_not_found("qwen3-coder", None);
    assert_eq!(missing.http_status(), 404);
    for api in [ApiType::AnthropicMessages, ApiType::OpenAiChatCompletions] {
        let out = client_error(&api, &missing);
        assert_eq!((out.status, out.retry_after), (404, None), "{api:?}");
        assert!(!matches!(out.status, 408 | 409 | 429 | 500..=599));
        assert_ne!(
            out.body,
            client_error(&api, &VkdgError::NoEligibleConnection).body,
            "{api:?}: a missing model must not read like a busy one"
        );
    }
}

// Refutes: a Responses client (Codex) handed Anthropic's envelope for a model that does not
// exist, so it cannot read `error.code == "model_not_found"`; or that fix applied to every error,
// changing what the dialect has always been sent; or the other non-chat dialects moved with it.
#[test]
fn a_missing_model_is_an_openai_error_for_responses_clients_and_only_that_error() {
    let missing = VkdgError::model_not_found("qwen3-coder", None);
    let message = "model `qwen3-coder` not found: no configured connection serves it";
    let out = client_error(&ApiType::OpenAiResponses, &missing);
    assert_eq!((out.status, out.retry_after), (404, None));
    assert_eq!(
        serde_json::from_slice::<Value>(&out.body).unwrap(),
        json!({"error":{"message":message,"type":"invalid_request_error",
                        "param":null,"code":"model_not_found"}})
    );

    // The native dialect keeps the Anthropic fallback, and so does every other error for Responses.
    let native: Value =
        serde_json::from_slice(&client_error(&ApiType::VkdgNative, &missing).body).unwrap();
    assert_eq!(native["error"]["type"], "not_found_error", "{native}");
    let busy: Value = serde_json::from_slice(
        &client_error(&ApiType::OpenAiResponses, &VkdgError::NoEligibleConnection).body,
    )
    .unwrap();
    assert_eq!(busy["type"], "error", "{busy}");
}

// Refutes: a body that is not exactly Anthropic's documented key order / shape.
#[test]
fn anthropic_body_bytes_are_exact() {
    let out = client_error(&ApiType::AnthropicMessages, &VkdgError::Unauthenticated);
    assert_eq!(
        std::str::from_utf8(&out.body).unwrap(),
        r#"{"type":"error","error":{"type":"authentication_error","message":"unauthenticated"}}"#
    );
}

// Refutes: a termination frame that differs from what the stream encoders emit for Failed, an
// OpenAI error frame without the closing [DONE], or output off the `\n\n` boundary.
#[test]
fn stream_error_frames_are_byte_exact_per_dialect() {
    let err = VkdgError::UpstreamError {
        code: 502,
        message: "upstream stream ended before completion".into(),
        retry_after: None,
    };
    assert_eq!(
        std::str::from_utf8(&stream_error_frame(&ApiType::AnthropicMessages, &err)).unwrap(),
        "event: error\n\
         data: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\
         \"message\":\"upstream error 502: upstream stream ended before completion\"}}\n\n"
    );
    assert_eq!(
        std::str::from_utf8(&stream_error_frame(&ApiType::OpenAiChatCompletions, &err)).unwrap(),
        "data: {\"error\":{\"message\":\"upstream error 502: upstream stream ended before completion\",\
         \"type\":\"server_error\",\"param\":null,\"code\":null}}\n\n\
         data: [DONE]\n\n"
    );
}

// A Kiro request-size rejection must be identifiable to an OpenAI client so it
// can compact its own context; unrelated 400s must remain ordinary bad requests.
#[test]
fn kiro_content_threshold_is_a_context_length_error() {
    let rejected = VkdgError::UpstreamError {
        code: 400,
        message: r#"{"message":"Input content length exceeds threshold.","reason":"CONTENT_LENGTH_EXCEEDS_THRESHOLD"}"#.into(),
        retry_after: None,
    };
    let body: Value =
        serde_json::from_slice(&client_error(&ApiType::OpenAiChatCompletions, &rejected).body)
            .unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], "context_length_exceeded");
    assert_eq!(
        client_error(&ApiType::OpenAiChatCompletions, &rejected).status,
        400
    );
    let frame = String::from_utf8(stream_error_frame(
        &ApiType::OpenAiChatCompletions,
        &rejected,
    ))
    .unwrap();
    assert!(frame.contains(r#""code":"context_length_exceeded""#));
    let event = VkdgError::UpstreamError {
        code: 400,
        message: "CONTENT_LENGTH_EXCEEDS_THRESHOLD: Input content length exceeds threshold.".into(),
        retry_after: None,
    };
    let event_body: Value =
        serde_json::from_slice(&client_error(&ApiType::OpenAiChatCompletions, &event).body)
            .unwrap();
    assert_eq!(event_body["error"]["code"], "context_length_exceeded");

    let other = VkdgError::UpstreamError {
        code: 400,
        message: r#"{"message":"bad schema","reason":"BAD_REQUEST"}"#.into(),
        retry_after: None,
    };
    let body: Value =
        serde_json::from_slice(&client_error(&ApiType::OpenAiChatCompletions, &other).body)
            .unwrap();
    assert!(body["error"]["code"].is_null());
}
