//! Cut annotations and the line-level helpers packs use to make them.
//!
//! Every RTK rewrite that removes bytes says how many: `[rtk: N bytes removed]`, where `N` is the
//! exact byte length of the lines that were cut (terminators included). A text that already
//! carries such a marker has been through RTK and is never rewritten again.

const PREFIX: &str = "[rtk: ";
const SUFFIX: &str = " bytes removed]";

/// The annotation for a cut of `removed` bytes.
pub fn marker(removed: usize) -> String {
    format!("{PREFIX}{removed}{SUFFIX}")
}

/// True when `text` carries a well-formed cut annotation.
pub fn is_marked(text: &str) -> bool {
    text.match_indices(PREFIX).any(|(at, _)| {
        let rest = &text[at + PREFIX.len()..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        digits > 0 && rest[digits..].starts_with(SUFFIX)
    })
}

/// Where [`render`] puts the annotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gaps {
    /// One annotation line for every omitted run, at the place of the run.
    InPlace,
    /// A single annotation line after the kept text, carrying the total.
    Trailing,
}

fn push_marker(out: &mut String, removed: usize, newline_after: bool) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&marker(removed));
    if newline_after {
        out.push('\n');
    }
}

/// Joins the lines flagged in `keep` (same length as `lines`; every line includes its terminator)
/// and annotates what was left out.
pub fn render(lines: &[&str], keep: &[bool], gaps: Gaps) -> String {
    let final_newline = lines.last().map_or(true, |line| line.ends_with('\n'));
    let mut out = String::new();
    let mut gap = 0_usize;
    let mut total = 0_usize;
    for (line, kept) in lines.iter().zip(keep) {
        if *kept {
            if gap > 0 && gaps == Gaps::InPlace {
                push_marker(&mut out, gap, true);
            }
            gap = 0;
            out.push_str(line);
        } else {
            gap += line.len();
            total += line.len();
        }
    }
    match gaps {
        Gaps::InPlace if gap > 0 => push_marker(&mut out, gap, final_newline),
        Gaps::Trailing if total > 0 => push_marker(&mut out, total, final_newline),
        _ => {}
    }
    out
}

/// Words that mark a line worth keeping even inside a cut region.
const SIGNALS: [&str; 9] = [
    "error",
    "fail",
    "panic",
    "exception",
    "fatal",
    "traceback",
    "denied",
    "refused",
    "timed out",
];

fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    let needle = needle.as_bytes();
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

/// True for lines that look like a failure report.
pub fn is_signal(line: &str) -> bool {
    SIGNALS.iter().any(|word| contains_ignore_case(line, word))
}

/// Keeps the first `head` and last `tail` lines of `text`, plus up to `max_signal` failure-looking
/// lines from the middle; every omitted run is annotated in place. Texts of at most
/// `head + tail` lines come back unchanged.
pub fn head_tail(text: &str, head: usize, tail: usize, max_signal: usize) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines.len() <= head + tail {
        return text.to_owned();
    }
    let tail_start = lines.len() - tail;
    let mut signals = 0_usize;
    let keep: Vec<bool> = lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            if index < head || index >= tail_start {
                true
            } else if signals < max_signal && is_signal(line) {
                signals += 1;
                true
            } else {
                false
            }
        })
        .collect();
    render(&lines, &keep, Gaps::InPlace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    fn lines(text: &str) -> Vec<&str> {
        text.split_inclusive('\n').collect()
    }

    #[test]
    fn marker_is_recognised_only_when_well_formed() {
        assert!(is_marked(&format!("before\n{}\nafter", marker(42))));
        assert!(is_marked("[rtk: 7 bytes removed]"));
        assert!(!is_marked("[rtk: bytes removed]"));
        assert!(!is_marked("[rtk: 12 bytes"));
        assert!(!is_marked("[rtk: x12 bytes removed]"));
        assert!(!is_marked("plain text"));
        // A malformed first candidate must not hide a valid later one.
        assert!(is_marked("[rtk: x] ... [rtk: 3 bytes removed]"));
    }

    #[test]
    fn in_place_annotates_each_run_with_its_exact_size() {
        let text = "a\nbb\nccc\ndd\ne\n";
        let out = render(
            &lines(text),
            &[true, false, false, true, false],
            Gaps::InPlace,
        );
        assert_eq!(
            out,
            "a\n[rtk: 7 bytes removed]\ndd\n[rtk: 2 bytes removed]\n"
        );
    }

    #[test]
    fn trailing_carries_the_total_once() {
        let text = "a\nbb\nccc\ndd\ne\n";
        let out = render(
            &lines(text),
            &[true, false, false, true, false],
            Gaps::Trailing,
        );
        assert_eq!(out, "a\ndd\n[rtk: 9 bytes removed]\n");
    }

    #[test]
    fn nothing_removed_means_no_annotation_and_identical_text() {
        let text = "a\nbb\nno newline at the end";
        let out = render(&lines(text), &[true, true, true], Gaps::InPlace);
        assert_eq!(out, text);
    }

    #[test]
    fn a_missing_final_newline_is_not_invented() {
        let text = "keep\ndrop\nlast";
        let out = render(&lines(text), &[true, false, false], Gaps::InPlace);
        assert_eq!(out, "keep\n[rtk: 9 bytes removed]");
        let out = render(&lines(text), &[true, false, true], Gaps::InPlace);
        assert_eq!(out, "keep\n[rtk: 5 bytes removed]\nlast");
    }

    #[test]
    fn head_tail_keeps_the_ends_and_failure_lines_of_the_middle() {
        let mut text = String::new();
        for i in 0..40 {
            if i == 20 {
                text.push_str("thread 'x' panicked at src/lib.rs:1\n");
            } else {
                let _ = writeln!(text, "line {i:02}");
            }
        }
        let out = head_tail(&text, 5, 5, 3);
        assert!(out.starts_with("line 00\n"));
        assert!(out.contains("panicked at src/lib.rs:1"));
        assert!(out.ends_with("line 39\n"));
        assert_eq!(
            out.matches("[rtk: ").count(),
            2,
            "one run before and one after the signal"
        );
        assert!(out.len() < text.len());
    }

    #[test]
    fn head_tail_leaves_short_texts_alone() {
        let text = "1\n2\n3\n4\n";
        assert_eq!(head_tail(text, 2, 2, 0), text);
    }

    #[test]
    fn signal_matching_ignores_case() {
        assert!(is_signal("FATAL: disk"));
        assert!(is_signal("Connection Refused by peer"));
        assert!(!is_signal("all good"));
    }
}
