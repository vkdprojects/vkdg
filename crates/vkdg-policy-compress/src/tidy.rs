//! Terminal noise and oversized lines, removed before any pack reads a result.
//!
//! Colour codes and cursor movements carry nothing a model can use; a progress bar that redraws
//! itself with carriage returns shows only its last frame on a terminal; a line of tens of
//! kilobytes (a minified bundle, a data URI) costs tokens without being readable. Each function
//! is a pure transformation of its text and borrows it back when there is nothing to do. The
//! callers state the bytes removed: [`crate::mark::reconcile`] makes sure of it.

use std::borrow::Cow;

use crate::mark::marker;

const ESC: u8 = 0x1b;
/// Longest control sequence looked at; a longer run of parameter bytes is not one.
const MAX_CSI_BYTES: usize = 64;
const MAX_OSC_BYTES: usize = 256;

/// A line longer than this many bytes (terminator included) is cut down to its ends.
const MAX_LINE_BYTES: usize = 16 * 1024;
const LINE_HEAD_BYTES: usize = 8 * 1024;
const LINE_TAIL_BYTES: usize = 2 * 1024;

/// Length of the control sequence that starts at `bytes[0]` (an `ESC`), or `None` when what
/// follows is not a complete one: such an `ESC` stays, and so does the text after it.
fn escape_len(bytes: &[u8]) -> Option<usize> {
    match *bytes.get(1)? {
        // CSI: parameter and intermediate bytes, then one final byte.
        b'[' => {
            let params = bytes[2..bytes.len().min(MAX_CSI_BYTES)]
                .iter()
                .take_while(|byte| (0x20..=0x3f).contains(*byte))
                .count();
            let final_at = 2 + params;
            bytes
                .get(final_at)
                .filter(|byte| (0x40..=0x7e).contains(*byte))
                .map(|_| final_at + 1)
        }
        // OSC (window title, hyperlink): up to BEL or `ESC \`.
        b']' => {
            let limit = bytes.len().min(MAX_OSC_BYTES);
            (2..limit).find_map(|at| {
                if bytes[at] == 0x07 {
                    Some(at + 1)
                } else if bytes[at] == ESC && bytes.get(at + 1) == Some(&b'\\') {
                    Some(at + 2)
                } else {
                    None
                }
            })
        }
        // Two-byte sequences such as `ESC M`.
        0x40..=0x5f => Some(2),
        _ => None,
    }
}

/// `text` without its ANSI control sequences; `None` when it has none.
fn strip_ansi(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    if !bytes.contains(&ESC) {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let (mut copied, mut at, mut stripped) = (0, 0, false);
    while at < bytes.len() {
        if bytes[at] == ESC {
            if let Some(len) = escape_len(&bytes[at..]) {
                // Every sequence starts and ends on an ASCII byte, so both cuts fall on
                // character boundaries.
                out.push_str(&text[copied..at]);
                at += len;
                copied = at;
                stripped = true;
                continue;
            }
        }
        at += 1;
    }
    out.push_str(&text[copied..]);
    stripped.then_some(out)
}

/// The text of `line` a terminal would show once it settled: the last non-empty segment after a
/// carriage return. `None` when the line has no carriage return.
fn settled(line: &str) -> Option<&str> {
    if !line.contains('\r') {
        return None;
    }
    Some(
        line.rsplit('\r')
            .find(|part| !part.is_empty())
            .unwrap_or(""),
    )
}

/// `text` with every line that redraws itself reduced to its last frame; `None` when no line does.
/// A text without a line feed is left alone (a file with old-Mac line endings is not a progress
/// bar), and so is the carriage return of a `\r\n` line ending.
fn collapse_carriage_returns(text: &str) -> Option<String> {
    if !text.contains('\r') || !text.contains('\n') {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    for line in text.split_inclusive('\n') {
        let (body, newline) = if let Some(body) = line.strip_suffix("\r\n") {
            (body, "\r\n")
        } else if let Some(body) = line.strip_suffix('\n') {
            (body, "\n")
        } else {
            (line, "")
        };
        if let Some(frame) = settled(body) {
            out.push_str(frame);
            changed = true;
        } else {
            out.push_str(body);
        }
        out.push_str(newline);
    }
    changed.then_some(out)
}

/// `text` without ANSI escape sequences and with redrawn progress lines reduced to their last
/// frame. Borrowed unchanged when it has neither.
pub fn strip_terminal_noise(text: &str) -> Cow<'_, str> {
    let mut current = Cow::Borrowed(text);
    if let Some(stripped) = strip_ansi(&current) {
        current = Cow::Owned(stripped);
    }
    if let Some(collapsed) = collapse_carriage_returns(&current) {
        current = Cow::Owned(collapsed);
    }
    current
}

fn floor_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// `text` with the middle of every line longer than 16 KiB replaced, inside that line, by
/// `[rtk: N bytes removed]`: the first 8 KiB and the last 2 KiB of the line stay. Borrowed
/// unchanged when no line is that long.
pub fn cap_long_lines(text: &str) -> Cow<'_, str> {
    if text.len() <= MAX_LINE_BYTES
        || !text
            .split_inclusive('\n')
            .any(|line| line.len() > MAX_LINE_BYTES)
    {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        if line.len() > MAX_LINE_BYTES {
            let head_end = floor_boundary(line, LINE_HEAD_BYTES);
            let tail_start = ceil_boundary(line, line.len() - LINE_TAIL_BYTES);
            out.push_str(&line[..head_end]);
            out.push_str(&marker(tail_start - head_end));
            out.push_str(&line[tail_start..]);
        } else {
            out.push_str(line);
        }
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mark::account;

    // Plausible wrong impl refuted: stripping only the `ESC [` introducer (leaving `31m` in the
    // text) or running on to the next letter of the text (eating real words).
    #[test]
    fn colour_codes_and_cursor_moves_go_and_the_words_between_them_stay() {
        let coloured = "\u{1b}[1;31merror\u{1b}[0m: \u{1b}[2K\u{1b}[1Gwent wrong";
        assert_eq!(strip_terminal_noise(coloured), "error: went wrong");
        assert_eq!(strip_terminal_noise("é\u{1b}[1mé"), "éé");
    }

    // Plausible wrong impl refuted: ignoring window titles and hyperlinks, whose payload is
    // longer than a colour code, or ending them at the first letter instead of BEL or `ESC \`.
    #[test]
    fn hyperlinks_and_titles_are_removed_with_their_payload() {
        let link = "\u{1b}]8;;https://example.test/a\u{7}docs\u{1b}]8;;\u{7}";
        assert_eq!(strip_terminal_noise(link), "docs");
        let title = "\u{1b}]0;my title\u{1b}\\rest";
        assert_eq!(strip_terminal_noise(title), "rest");
    }

    // Plausible wrong impl refuted: treating any ESC as the start of a sequence and dropping
    // the rest of the text when the sequence never ends.
    #[test]
    fn incomplete_or_unknown_escapes_are_left_alone() {
        for text in [
            "a\u{1b}[31",
            "x\u{1b}",
            "\u{1b}(B charset select",
            "\u{1b}[31\nm broken by a line feed",
        ] {
            assert_eq!(strip_terminal_noise(text), text);
            assert!(matches!(strip_terminal_noise(text), Cow::Borrowed(_)));
        }
    }

    // Plausible wrong impl refuted: allocating a copy of every result, which is the common case.
    #[test]
    fn clean_text_is_borrowed_not_copied() {
        let text = "ordinary output\nwith lines\n".repeat(50);
        assert!(matches!(strip_terminal_noise(&text), Cow::Borrowed(_)));
        assert!(matches!(cap_long_lines(&text), Cow::Borrowed(_)));
    }

    // Plausible wrong impl refuted: keeping the first frame, or the whole run of frames, of a
    // progress bar; or emptying the line when it ends with a carriage return.
    #[test]
    fn a_progress_bar_keeps_only_its_last_frame() {
        let text = "Downloading 10%\rDownloading 50%\rDownloading 100%\ndone\n";
        assert_eq!(strip_terminal_noise(text), "Downloading 100%\ndone\n");
        let trailing = "step\r\r\nnext\n";
        assert_eq!(strip_terminal_noise(trailing), "step\r\nnext\n");
    }

    // Plausible wrong impl refuted: reading the carriage return of a Windows line ending as an
    // overwrite, which would blank every line of a CRLF file, or collapsing a CR-only file.
    #[test]
    fn crlf_files_and_cr_only_files_are_not_progress_output() {
        let crlf = "first\r\nsecond\r\nthird\r\n";
        assert_eq!(strip_terminal_noise(crlf), crlf);
        let old_mac = "first\rsecond\rthird";
        assert_eq!(strip_terminal_noise(old_mac), old_mac);
    }

    // Plausible wrong impl refuted: a cap that cuts at byte offsets and panics (or breaks the
    // text) inside a multi-byte character, or one that miscounts what it removed.
    #[test]
    fn a_very_long_line_keeps_its_ends_and_states_exactly_what_it_cut() {
        let long = "x".repeat(20_000);
        let text = format!("first\n{long}\nlast\n");
        let capped = cap_long_lines(&text);
        // The long line is 20_001 bytes with its terminator: 8_192 stay at the head, the last
        // 2_048 at the tail, 20_001 - 8_192 - 2_048 = 9_761 go.
        assert!(capped.starts_with("first\n"));
        assert!(capped.contains(&format!("{}[rtk: 9761 bytes removed]", "x".repeat(8_192))));
        assert!(capped.ends_with(&format!("{}\nlast\n", "x".repeat(2_047))));
        assert_eq!(
            capped.len(),
            text.len() - 9_761 + "[rtk: 9761 bytes removed]".len()
        );
        let accounting = account(&capped);
        assert_eq!(accounting.kept + accounting.claimed, text.len());

        // 7_000 three-byte characters: the cuts move to character boundaries (8_190 and
        // 18_954 of 21_001 bytes), so 18_954 - 8_190 = 10_764 go.
        let wide = format!("{}\n", "€".repeat(7_000));
        let capped = cap_long_lines(&wide);
        assert!(capped.contains(&format!("{}[rtk: 10764 bytes removed]", "€".repeat(2_730))));
    }

    // Plausible wrong impl refuted: an off-by-one limit that cuts a line which is still at the
    // limit, or one that touches a large text made only of short lines.
    #[test]
    fn lines_at_the_limit_and_large_texts_of_short_lines_are_untouched() {
        let at_limit = format!("{}\n", "y".repeat(16 * 1024 - 1));
        assert_eq!(at_limit.len(), 16 * 1024);
        assert_eq!(cap_long_lines(&at_limit), at_limit);
        let one_over = format!("{}\n", "y".repeat(16 * 1024));
        assert_ne!(cap_long_lines(&one_over), one_over);
        let short_lines = "short line\n".repeat(5_000);
        assert!(matches!(cap_long_lines(&short_lines), Cow::Borrowed(_)));
    }
}
