//! RTK compressor: conservative, per-tool-result rewriting of bulky tool output.
//!
//! RTK only ever rewrites the text of `ToolResult` blocks, one block at a time, and the rewrite
//! is a pure function of that text and the constructor options. It does not depend on where the
//! block sits, on the rest of the conversation or on any token budget, so a result seen again on
//! a later turn comes out byte for byte the same (which is what keeps a provider's prompt cache
//! on the already-sent prefix valid).
//!
//! Guardrails, in the order they apply to a result:
//! - results flagged `is_error`, results shorter than `min_chars` (default 500) and results that
//!   already carry an `[rtk: N bytes removed]` marker are left alone (the last one makes RTK
//!   idempotent);
//! - ANSI colour codes and redrawn progress lines are removed before the text is classified, so
//!   coloured test output is still recognised and a coloured diff is still protected;
//! - structured data (JSON), unified diffs and source code are protected: never rewritten by
//!   default. Whitespace-only JSON minification is available as an explicit opt-in;
//! - text that matches no known tool-output class is only tidied: it loses terminal noise, the
//!   middle of lines longer than 16 KiB and runs of ten or more identical lines, and nothing else;
//! - a rewrite is kept only when it is at least 10% smaller than the original, so it never
//!   grows, and every cut says how many bytes it removed: the figures in its markers add up to
//!   exactly the bytes that are missing.
//!
//! How much a pack saves depends entirely on the output it meets; no figure is promised.

use serde::{Deserialize, Serialize};
use vkdg_operations::{ContentBlock, ConversationRequest, MessageContent, Role};

use crate::{
    class::{detect_class, ContentClass},
    estimate::estimate_request_tokens,
    mark::{is_marked, reconcile},
    metrics::CompressionMetrics,
    packs,
    registry::PackRegistry,
    tidy::{cap_long_lines, strip_terminal_noise},
    CompressionError, Compressor,
};

/// A rewrite must remove at least this share (percent) of a result to be kept.
const MIN_SAVING_PERCENT: usize = 10;

/// What a pass of [`RtkCompressor::compress_from`] did, counted over `ToolResult` content bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtkReport {
    /// Tool results looked at (those outside the protected prefix).
    pub tool_results: usize,
    /// Tool results whose content was rewritten.
    pub rewritten: usize,
    pub bytes_before: usize,
    pub bytes_after: usize,
}

pub struct RtkCompressor {
    registry: PackRegistry,
    min_chars: usize,
    minify_json: bool,
}

impl RtkCompressor {
    /// Results shorter than this many characters are never rewritten.
    pub const DEFAULT_MIN_CHARS: usize = 500;

    /// Build an `RtkCompressor` backed by the given registry, with the default size floor.
    pub fn new(registry: PackRegistry) -> Self {
        Self::with_registry(registry, Self::DEFAULT_MIN_CHARS)
    }

    /// The built-in packs, rewriting only results of at least `min_chars` characters.
    pub fn with_min_chars(min_chars: usize) -> Self {
        Self::with_registry(PackRegistry::with_all_defaults(), min_chars)
    }

    pub fn with_registry(registry: PackRegistry, min_chars: usize) -> Self {
        Self {
            registry,
            min_chars,
            minify_json: false,
        }
    }

    /// Opt in to removing the whitespace between the tokens of JSON results. Nothing else about
    /// the document changes (key order, numbers and strings keep their exact text). Off by
    /// default: JSON is protected content.
    #[must_use]
    pub fn with_json_minification(mut self, enabled: bool) -> Self {
        self.minify_json = enabled;
        self
    }

    pub fn min_chars(&self) -> usize {
        self.min_chars
    }

    fn is_short(&self, content: &str) -> bool {
        content.len() < self.min_chars || content.chars().count() < self.min_chars
    }

    /// Runs the pack registered for `class` on `cleaned` (the result without terminal noise,
    /// lines over 16 KiB capped) and makes the rewrite state every byte it dropped from
    /// `content`: a cut the pack did not annotate, or the noise stripped before it, gets a
    /// marker. `None` when nothing changed or the pack cannot account for what it removed.
    fn cut(&self, class: &ContentClass, content: &str, cleaned: &str) -> Option<String> {
        let pack = self.registry.find_for_class(class)?;
        let capped = cap_long_lines(cleaned);
        let out = pack.apply(&capped);
        if out == content {
            return None;
        }
        reconcile(content, out)
    }

    /// The rewrite of one tool result, or `None` to send it unchanged.
    ///
    /// A pure function of `content`, `is_error` and this compressor's options: where the result
    /// sits in the conversation, how long the conversation is and any budget play no part.
    /// Callers that memoize per-result transformations can key on the content alone (and
    /// on the constructor options).
    pub fn compress_tool_result(&self, content: &str, is_error: bool) -> Option<String> {
        if is_error || self.is_short(content) || is_marked(content) {
            return None;
        }
        // Terminal noise goes first, so coloured output is still recognised for what it is.
        let cleaned = strip_terminal_noise(content);
        let class = detect_class(&cleaned);
        let rewritten = if class == ContentClass::JsonOutput {
            if !self.minify_json {
                return None;
            }
            packs::json::minify(content)?
        } else if class.is_protected() {
            return None;
        } else {
            self.cut(&class, content, &cleaned)?
        };
        let saved = content.len().checked_sub(rewritten.len())?;
        (saved > 0 && saved * 100 >= content.len() * MIN_SAVING_PERCENT).then_some(rewritten)
    }

    /// Applies [`Self::compress_tool_result`] to every `ToolResult` block of
    /// `messages[protected_prefix..]`. The protected prefix, every other kind of block and every
    /// other message stay exactly as they are; ids, images and cache markers of rewritten results
    /// are untouched.
    pub fn compress_from(
        &self,
        mut req: ConversationRequest,
        protected_prefix: usize,
    ) -> (ConversationRequest, RtkReport) {
        let mut report = RtkReport::default();
        for message in req.messages.iter_mut().skip(protected_prefix) {
            if message.role == Role::System {
                continue;
            }
            let MessageContent::Blocks(blocks) = &mut message.content else {
                continue;
            };
            for block in blocks {
                let ContentBlock::ToolResult {
                    content, is_error, ..
                } = block
                else {
                    continue;
                };
                report.tool_results += 1;
                report.bytes_before += content.len();
                if let Some(rewritten) = self.compress_tool_result(content, *is_error) {
                    *content = rewritten;
                    report.rewritten += 1;
                }
                report.bytes_after += content.len();
            }
        }
        (req, report)
    }
}

impl Default for RtkCompressor {
    fn default() -> Self {
        Self::with_min_chars(Self::DEFAULT_MIN_CHARS)
    }
}

impl Compressor for RtkCompressor {
    fn name(&self) -> &'static str {
        "rtk"
    }

    fn estimate_tokens(&self, req: &ConversationRequest) -> u32 {
        estimate_request_tokens(req)
    }

    /// Rewrites every tool result of the request, whatever `_budget` says: the decision is
    /// per result, never per conversation.
    fn compress(
        &self,
        req: ConversationRequest,
        _budget: u32,
    ) -> Result<(ConversationRequest, CompressionMetrics), CompressionError> {
        let message_count = req.messages.len();
        let original_tokens = estimate_request_tokens(&req);
        let (req, report) = self.compress_from(req, 0);
        let removed = original_tokens.saturating_sub(estimate_request_tokens(&req));
        Ok((
            req,
            CompressionMetrics {
                original_message_count: message_count,
                compressed_message_count: message_count,
                estimated_tokens_removed: removed,
                strategy: "rtk".into(),
                lossless: report.rewritten == 0,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{
        accounted, assistant, repeat, request, result_block, system, tool_call, user,
    };
    use crate::FilterPack;
    use std::fmt::Write as _;
    use std::sync::Arc;
    use vkdg_operations::{CacheControl, ImageData, Message, ToolResultImage};

    fn cargo_tests(n: usize) -> String {
        let mut out = String::from("running tests\n");
        for i in 0..n {
            let _ = writeln!(out, "test suite::case_{i:03} ... ok");
        }
        let _ = write!(out, "\ntest result: ok. {n} passed; 0 failed; 0 ignored\n");
        out
    }

    fn command_output(lines: usize) -> String {
        let mut out = String::from("$ build\n");
        for i in 0..lines {
            let _ = writeln!(out, "compiling crate {i:03} ... done");
        }
        out
    }

    fn java_trace(frames: usize) -> String {
        let mut out =
            String::from("Exception in thread \"main\" java.lang.IllegalStateException: boom\n");
        for i in 0..frames {
            let _ = writeln!(
                out,
                "\tat com.example.Service.method{i}(Service.java:{})",
                10 + i
            );
        }
        out.push_str("Caused by: java.io.IOException: disk full\n");
        for i in 0..frames / 2 {
            let _ = writeln!(out, "\tat com.example.Io.write{i}(Io.java:{})", 20 + i);
        }
        out
    }

    fn result_message(content: &str, is_error: bool) -> Message {
        Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![result_block("a", content, is_error)]),
        }
    }

    fn tool_req(content: &str, is_error: bool) -> ConversationRequest {
        request(vec![
            user("run it"),
            tool_call(&[("a", "bash")]),
            result_message(content, is_error),
        ])
    }

    fn result_text(req: &ConversationRequest, message: usize) -> String {
        match &req.messages[message].content {
            MessageContent::Blocks(blocks) => match &blocks[0] {
                ContentBlock::ToolResult { content, .. } => content.clone(),
                _ => panic!("not a tool result"),
            },
            MessageContent::Text(text) => text.clone(),
        }
    }

    fn json_of(req: &ConversationRequest) -> String {
        serde_json::to_string(&req.messages).unwrap()
    }

    #[test]
    fn rtk_is_send_and_sync() {
        fn check<T: Send + Sync>() {}
        check::<RtkCompressor>();
    }

    #[test]
    fn error_results_are_never_rewritten() {
        let c = RtkCompressor::default();
        let big = cargo_tests(60);
        assert!(c.compress_tool_result(&big, false).is_some());
        assert!(c.compress_tool_result(&big, true).is_none());

        let (out, report) = c.compress_from(tool_req(&big, true), 0);
        assert_eq!(result_text(&out, 2), big);
        assert_eq!((report.tool_results, report.rewritten), (1, 0));
    }

    #[test]
    fn only_tool_result_blocks_are_rewritten() {
        let c = RtkCompressor::default();
        let big = cargo_tests(60);
        let mixed = Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![
                ContentBlock::Text {
                    text: big.clone(),
                    cache_control: None,
                },
                result_block("a", &big, false),
            ]),
        };
        let req = request(vec![
            system(&big),
            user(&big),
            assistant(&big),
            tool_call(&[("a", "bash")]),
            mixed,
        ]);
        let before = json_of(&req);
        let (out, report) = c.compress_from(req, 0);
        assert_eq!(report.rewritten, 1);
        let after: Vec<Message> = out.messages.clone();
        match &after[4].content {
            MessageContent::Blocks(blocks) => {
                assert!(matches!(&blocks[0], ContentBlock::Text { text, .. } if *text == big));
                assert!(
                    matches!(&blocks[1], ContentBlock::ToolResult { content, .. } if *content != big)
                );
            }
            MessageContent::Text(_) => panic!("blocks expected"),
        }
        // Everything but that one result is byte-identical.
        let mut restored = out;
        if let MessageContent::Blocks(blocks) = &mut restored.messages[4].content {
            blocks[1] = result_block("a", &big, false);
        }
        assert_eq!(json_of(&restored), before);
    }

    #[test]
    fn small_results_are_left_alone_and_the_floor_is_configurable() {
        let small = cargo_tests(10);
        assert!(small.chars().count() < 500);
        assert_eq!(RtkCompressor::default().min_chars(), 500);
        assert!(RtkCompressor::default()
            .compress_tool_result(&small, false)
            .is_none());
        assert!(RtkCompressor::with_min_chars(0)
            .compress_tool_result(&small, false)
            .is_some());

        let exact = small.chars().count();
        assert!(RtkCompressor::with_min_chars(exact)
            .compress_tool_result(&small, false)
            .is_some());
        assert!(RtkCompressor::with_min_chars(exact + 1)
            .compress_tool_result(&small, false)
            .is_none());
    }

    #[test]
    fn the_floor_counts_characters_not_bytes() {
        let c = RtkCompressor::with_min_chars(500);
        assert!(c.is_short(&"é".repeat(300)), "600 bytes but 300 characters");
        assert!(!c.is_short(&"é".repeat(500)));
    }

    #[test]
    fn json_is_preserved_by_default_and_only_loses_whitespace_when_asked() {
        let mut doc = String::from("{\n  \"z\": 1,\n  \"a\": 12345678901234567890123,\n  \"m\": \"hello  world\",\n  \"list\": [\n");
        for i in 0..30 {
            let _ = writeln!(doc, "    {{ \"id\": {i}, \"name\": \"item number {i}\" }},");
        }
        doc.push_str("    null\n  ]\n}\n");
        assert!(doc.len() > 500);

        assert!(RtkCompressor::default()
            .compress_tool_result(&doc, false)
            .is_none());

        let min = RtkCompressor::default()
            .with_json_minification(true)
            .compress_tool_result(&doc, false)
            .expect("pretty JSON shrinks well over 10%");
        assert!(!min.contains('\n') && min.len() < doc.len());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&min).unwrap(),
            serde_json::from_str::<serde_json::Value>(&doc).unwrap()
        );
        assert!(
            min.find("\"z\"").unwrap() < min.find("\"a\"").unwrap(),
            "key order kept"
        );
        assert!(
            min.contains("12345678901234567890123"),
            "numbers keep their exact text"
        );
        assert!(
            min.contains("\"hello  world\""),
            "whitespace inside strings kept"
        );
        assert!(
            !min.contains("[rtk:"),
            "lossless minification needs no cut marker"
        );
    }

    #[test]
    fn source_code_is_preserved() {
        let rust = repeat(30, |i| {
            format!("pub fn handler_{i}(input: &str) -> Result<String, Error> {{\n    let value = format!(\"${{input}}-{i}\");\n    Ok(value)\n}}\n\n")
        });
        let typescript = repeat(30, |i| {
            format!("export function total{i}(items: number[]): number {{\n  let sum = 0;\n  for (const item of items) {{ sum += item; }}\n  return sum;\n}}\n\n")
        });
        let python = repeat(30, |i| {
            format!("def handler_{i}(path):\n    from pathlib import Path\n    return Path(path).read_text()\n\n")
        });
        let shelly_js = format!("{}\n$ echo done\n", typescript.replace("sum", "$sum"));
        let c = RtkCompressor::with_min_chars(0);
        for (name, code) in [
            ("rust", rust),
            ("ts", typescript),
            ("python", python),
            ("js", shelly_js),
        ] {
            assert!(code.len() > 500, "{name} fixture is big");
            assert!(
                c.compress_tool_result(&code, false).is_none(),
                "{name} must be preserved"
            );
        }
    }

    #[test]
    fn diffs_are_preserved() {
        let mut diff = String::from("diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,60 +1,60 @@\n");
        for i in 0..80 {
            let _ = writeln!(diff, "-    let old_{i} = {i};\n+    let new_{i} = {i} + 1;");
        }
        assert!(RtkCompressor::with_min_chars(0)
            .compress_tool_result(&diff, false)
            .is_none());
    }

    #[test]
    fn unclassified_text_is_preserved() {
        let prose = "A long paragraph of ordinary prose that no pack recognises. ".repeat(40);
        assert!(RtkCompressor::with_min_chars(0)
            .compress_tool_result(&prose, false)
            .is_none());
    }

    #[derive(Clone)]
    struct Fixed(fn(&str) -> String);

    impl FilterPack for Fixed {
        fn id(&self) -> &'static str {
            "custom:fixed"
        }
        fn handles(&self) -> ContentClass {
            ContentClass::CommandOutput
        }
        fn apply(&self, text: &str) -> String {
            (self.0)(text)
        }
        fn description(&self) -> &'static str {
            "test pack"
        }
        fn estimated_reduction_pct(&self) -> u8 {
            0
        }
    }

    fn with_pack(f: fn(&str) -> String) -> RtkCompressor {
        let mut registry = PackRegistry::empty();
        registry.register(Arc::new(Fixed(f)));
        RtkCompressor::with_registry(registry, 0)
    }

    #[test]
    fn a_rewrite_never_grows_and_must_save_ten_percent() {
        let text = command_output(40);
        assert!(with_pack(|t| format!("{t}extra extra extra"))
            .compress_tool_result(&text, false)
            .is_none());
        assert!(with_pack(|t| t.to_owned())
            .compress_tool_result(&text, false)
            .is_none());
        // 1% saved (before the marker) is not worth a lossy rewrite.
        assert!(with_pack(|t| t[..t.len() - t.len() / 100].to_owned())
            .compress_tool_result(&text, false)
            .is_none());
        let halved = with_pack(|t| t[..t.len() / 2].to_owned())
            .compress_tool_result(&text, false)
            .expect("half the text is a real saving");
        assert!(halved.len() < text.len());
    }

    #[test]
    fn a_cut_the_pack_did_not_annotate_gets_a_marker() {
        let text = command_output(40);
        let out = with_pack(|t| t[..t.len() / 2].to_owned())
            .compress_tool_result(&text, false)
            .unwrap();
        assert!(crate::mark::is_marked(&out));
        assert!(out.contains(&format!(
            "[rtk: {} bytes removed]",
            text.len() - text.len() / 2
        )));
    }

    #[test]
    fn built_in_cuts_state_the_exact_bytes_removed() {
        let c = RtkCompressor::default();
        for (name, text) in [
            ("command", command_output(120)),
            ("tests", cargo_tests(80)),
            ("java", java_trace(40)),
        ] {
            let out = c
                .compress_tool_result(&text, false)
                .unwrap_or_else(|| panic!("{name} should shrink"));
            assert!(out.len() < text.len(), "{name}");
            assert!(
                accounted(&text, &out),
                "{name}: markers must account for every removed byte\n{out}"
            );
        }
    }

    #[test]
    fn rewriting_is_idempotent() {
        let c = RtkCompressor::default();
        for (name, text) in [
            ("command", command_output(120)),
            ("tests", cargo_tests(80)),
            ("java", java_trace(40)),
        ] {
            let once = c.compress_tool_result(&text, false).expect(name);
            assert!(c.compress_tool_result(&once, false).is_none(), "{name}");
            // Even with no size floor and a pack that would cut again.
            assert!(
                RtkCompressor::with_min_chars(0)
                    .compress_tool_result(&once, false)
                    .is_none(),
                "{name}"
            );
        }
        let req = tool_req(&cargo_tests(80), false);
        let (first, _) = c.compress_from(req, 0);
        let (second, report) = c.compress_from(first.clone(), 0);
        assert_eq!(json_of(&first), json_of(&second));
        assert_eq!(report.rewritten, 0);
    }

    #[test]
    fn a_result_compresses_the_same_wherever_it_appears() {
        let c = RtkCompressor::default();
        let text = cargo_tests(80);
        let alone = c.compress_tool_result(&text, false).unwrap();

        let (short, _) = c.compress_from(tool_req(&text, false), 0);
        let mut long = vec![user("earlier"), assistant("noted")];
        long.extend(tool_req(&text, false).messages);
        long.extend([assistant("done"), user("next")]);
        let (long, _) = c.compress_from(request(long), 0);
        assert_eq!(result_text(&short, 2), alone);
        assert_eq!(result_text(&long, 4), alone);
        // Same through the trait, with any budget.
        let (via_trait, _) = c.compress(tool_req(&text, false), 1).unwrap();
        assert_eq!(result_text(&via_trait, 2), alone);
    }

    #[test]
    fn protected_prefix_is_never_touched() {
        let c = RtkCompressor::default();
        let text = cargo_tests(80);
        let req = request(vec![
            user("run"),
            tool_call(&[("a", "bash")]),
            result_message(&text, false),
            assistant("ok"),
            tool_call(&[("b", "bash")]),
            result_message(&text, false),
        ]);
        let (out, report) = c.compress_from(req.clone(), 3);
        assert_eq!(report.tool_results, 1);
        assert_eq!(result_text(&out, 2), text);
        assert_ne!(result_text(&out, 5), text);
        let (all, report) = c.compress_from(req, 0);
        assert_eq!(report.rewritten, 2);
        assert_eq!(result_text(&all, 2), result_text(&all, 5));
    }

    #[test]
    fn ids_images_and_cache_markers_survive() {
        let c = RtkCompressor::default();
        let text = cargo_tests(80);
        let message = Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::ToolResult {
                tool_use_id: "toolu_42".into(),
                content: text.clone(),
                images: vec![ToolResultImage {
                    media_type: "image/png".into(),
                    data: ImageData::Base64 {
                        data: "AAAA".into(),
                    },
                }],
                is_error: false,
                cache_control: Some(CacheControl::default()),
            }]),
        };
        let (out, _) = c.compress_from(request(vec![tool_call(&[("toolu_42", "x")]), message]), 0);
        match &out.messages[1].content {
            MessageContent::Blocks(blocks) => match &blocks[0] {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    images,
                    is_error,
                    cache_control,
                } => {
                    assert_eq!(tool_use_id, "toolu_42");
                    assert!(content.len() < text.len());
                    assert_eq!(images.len(), 1);
                    assert!(!is_error);
                    assert!(cache_control.is_some());
                }
                _ => panic!("tool result expected"),
            },
            MessageContent::Text(_) => panic!("blocks expected"),
        }
    }

    #[test]
    fn disabled_packs_are_not_used() {
        let mut registry = PackRegistry::with_all_defaults();
        registry.disable("rtk:test-output");
        let c = RtkCompressor::new(registry);
        assert!(c.compress_tool_result(&cargo_tests(80), false).is_none());
    }

    #[test]
    fn stack_trace_keeps_header_cause_and_the_ends_of_each_run() {
        let trace = java_trace(40);
        let out = RtkCompressor::default()
            .compress_tool_result(&trace, false)
            .unwrap();
        assert!(out.starts_with("Exception in thread \"main\""));
        assert!(out.contains("Caused by: java.io.IOException: disk full"));
        assert!(out.contains("method0(") && out.contains("method39("));
        assert!(!out.contains("method20("));
        let frames = out.lines().filter(|l| l.contains("\tat ")).count();
        assert!(frames <= 2 * (5 + 2), "got {frames} frames");
    }

    #[test]
    fn compressor_trait_reports_what_changed() {
        let c = RtkCompressor::default();
        let (out, metrics) = c.compress(tool_req(&cargo_tests(80), false), 0).unwrap();
        assert_eq!(metrics.strategy, "rtk");
        assert!(metrics.estimated_tokens_removed > 0);
        assert!(!metrics.lossless);
        assert_eq!(metrics.original_message_count, 3);
        assert_eq!(metrics.compressed_message_count, out.messages.len());
        assert!(c.estimate_tokens(&out) < c.estimate_tokens(&tool_req(&cargo_tests(80), false)));

        let (_, untouched) = c.compress(request(vec![user("hello")]), 0).unwrap();
        assert!(untouched.lossless);
        assert_eq!(untouched.estimated_tokens_removed, 0);
    }

    fn coloured_cargo_tests(n: usize) -> String {
        let mut out = String::from("running tests\n");
        for i in 0..n {
            let _ = writeln!(out, "test suite::case_{i:03} ... \u{1b}[32mok\u{1b}[0m");
        }
        let _ = write!(
            out,
            "\ntest result: \u{1b}[32mok\u{1b}[0m. {n} passed; 0 failed; 0 ignored\n"
        );
        out
    }

    // Plausible wrong impl refuted: classifying before the colour codes are stripped, so coloured
    // test output (every line ends in an escape sequence) is never recognised and never
    // shortened; or stripping them without saying so, so the markers stop adding up.
    #[test]
    fn coloured_test_output_is_recognised_and_every_removed_byte_is_accounted() {
        let c = RtkCompressor::default();
        let text = coloured_cargo_tests(80);
        let out = c
            .compress_tool_result(&text, false)
            .expect("coloured test output shrinks");
        assert!(!out.contains('\u{1b}'), "colour codes are gone");
        assert!(out.contains("test result: ok. 80 passed; 0 failed; 0 ignored"));
        assert!(!out.contains(" ... ok"));
        assert!(accounted(&text, &out), "{out}");
        assert!(c.compress_tool_result(&out, false).is_none(), "idempotent");
    }

    // Plausible wrong impl refuted: tidying colour codes only after the class is known, so a
    // coloured diff, which looks like nothing until the codes are gone, is rewritten.
    #[test]
    fn a_coloured_diff_is_still_protected() {
        let mut diff = String::from(
            "\u{1b}[1mdiff --git a/src/lib.rs b/src/lib.rs\u{1b}[0m\n\u{1b}[36m@@ -1,60 +1,60 @@\u{1b}[0m\n",
        );
        for i in 0..80 {
            let _ = writeln!(
                diff,
                "\u{1b}[31m-    let old_{i} = {i};\u{1b}[0m\n\u{1b}[32m+    let new_{i} = {i} + 1;\u{1b}[0m"
            );
        }
        assert!(RtkCompressor::with_min_chars(0)
            .compress_tool_result(&diff, false)
            .is_none());
    }

    // Plausible wrong impl refuted: keeping every frame of a redrawn progress bar, or dropping
    // the frames without saying how many bytes they were.
    #[test]
    fn a_redrawn_progress_line_keeps_its_last_frame_and_states_the_rest() {
        let frames: String = (0..50).fold(String::new(), |mut acc, i| {
            use std::fmt::Write as _;
            let _ = write!(acc, "progress {i:02}%\r");
            acc
        });
        let text = format!("{frames}done\n");
        // 50 frames of 13 bytes, then "done\n".
        assert_eq!(text.len(), 50 * 13 + 5);
        let out = RtkCompressor::default()
            .compress_tool_result(&text, false)
            .expect("the frames shrink");
        assert_eq!(out, "done\n[rtk: 650 bytes removed]");
    }

    // Plausible wrong impl refuted: leaving a 40 KB minified line whole because no pack knows
    // its class, or cutting the lines around it, or miscounting what was cut.
    #[test]
    fn a_minified_blob_line_keeps_its_ends_and_the_lines_around_it() {
        let blob = "x".repeat(40_000);
        let text = format!("start\n{blob}\nend\n");
        let out = RtkCompressor::default()
            .compress_tool_result(&text, false)
            .expect("a 40 KB line shrinks");
        // The line is 40_001 bytes with its terminator; the first 8_192 and the last 2_048
        // stay, so 40_001 - 8_192 - 2_048 = 29_761 go.
        assert!(out.starts_with(&format!(
            "start\n{}[rtk: 29761 bytes removed]",
            "x".repeat(8_192)
        )));
        assert!(out.ends_with(&format!("{}\nend\n", "x".repeat(2_047))));
        assert!(accounted(&text, &out));
    }

    // Plausible wrong impl refuted: tidying unclassified text more than documented (here by
    // eating a run's last lines, which are the tail context) or less (leaving a heartbeat loop).
    #[test]
    fn unclassified_text_loses_only_a_long_run_of_identical_lines() {
        let heartbeat = "heartbeat ok\n".repeat(30);
        let text = format!("alpha\nbeta\ngamma\n{heartbeat}delta\nepsilon\nzeta\neta\n");
        let out = RtkCompressor::with_min_chars(0)
            .compress_tool_result(&text, false)
            .expect("a run of 30 identical lines shrinks");
        // The first of 30 lines of 13 bytes stays; the other 29 x 13 = 377 bytes go.
        assert_eq!(
            out,
            "alpha\nbeta\ngamma\nheartbeat ok\n[rtk: 377 bytes removed]\ndelta\nepsilon\nzeta\neta\n"
        );
        // Nine identical lines are not a run.
        let short = format!(
            "alpha\nbeta\ngamma\n{}delta\nepsilon\nzeta\neta\n",
            "retry\n".repeat(9)
        );
        assert!(RtkCompressor::with_min_chars(0)
            .compress_tool_result(&short, false)
            .is_none());
    }
}
