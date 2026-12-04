//! Cut annotations and the line-level helpers packs use to make them.
//!
//! Every RTK rewrite that removes bytes says how many: `[rtk: N bytes removed]`, where `N` is the
//! exact byte length of what was cut (line terminators included). A text that already carries such
//! a marker has been through RTK and is never rewritten again.

const PREFIX: &str = "[rtk: ";
const SUFFIX: &str = " bytes removed]";

/// Identical lines in a row, at least this many, are shortened to the first of them.
pub const REPEAT_RUN: usize = 6;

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

/// What a rewritten text says about itself: how much of the original it still holds and how much
/// its markers claim was removed. For an honest rewrite `kept + claimed` is the original length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Accounting {
    /// Bytes of the text that are not marker text. The line break that ends a marker standing
    /// on its own line belongs to the marker, not to the original.
    pub kept: usize,
    /// The sum of the byte counts the markers state.
    pub claimed: usize,
}

/// Reads the markers of `text` back: see [`Accounting`].
pub fn account(text: &str) -> Accounting {
    let bytes = text.as_bytes();
    let (mut marker_bytes, mut claimed, mut resume) = (0_usize, 0_usize, 0_usize);
    for (at, _) in text.match_indices(PREFIX) {
        if at < resume {
            continue;
        }
        let rest = &text[at + PREFIX.len()..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || !rest[digits..].starts_with(SUFFIX) {
            continue;
        }
        let Ok(removed) = rest[..digits].parse::<usize>() else {
            continue;
        };
        let end = at + PREFIX.len() + digits + SUFFIX.len();
        let own_line = (at == 0 || bytes[at - 1] == b'\n')
            && bytes.get(end).map_or(true, |byte| *byte == b'\n');
        marker_bytes += end - at + usize::from(own_line && end < bytes.len());
        claimed = claimed.saturating_add(removed);
        resume = end;
    }
    Accounting {
        kept: text.len() - marker_bytes,
        claimed,
    }
}

/// Makes `rewritten` state every byte it dropped from `original`: when its markers claim less than
/// what is missing, one marker for the difference is added at the end. `None` when it claims more
/// than was removed, or keeps more than `original` held, which no honest rewrite does.
pub fn reconcile(original: &str, mut rewritten: String) -> Option<String> {
    let Accounting { kept, claimed } = account(&rewritten);
    let missing = original.len().checked_sub(kept.checked_add(claimed)?)?;
    if missing > 0 {
        rewritten.push_str(&marker(missing));
    }
    Some(rewritten)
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

fn without_terminator(line: &str) -> &str {
    line.trim_end_matches(['\n', '\r'])
}

/// Clears the `keep` flag of every line that repeats the line before it, wherever `min_run` or
/// more identical lines come in a row: the first line of a run stays. The first `head` and the
/// last `tail` lines are never cleared, and blank lines are left alone.
pub fn collapse_repeats(
    lines: &[&str],
    keep: &mut [bool],
    min_run: usize,
    head: usize,
    tail: usize,
) {
    let total = lines.len();
    let mut start = 0;
    while start < total {
        let line = without_terminator(lines[start]);
        let mut end = start + 1;
        while end < total && without_terminator(lines[end]) == line {
            end += 1;
        }
        if end - start >= min_run && !line.trim().is_empty() {
            for (index, flag) in keep.iter_mut().enumerate().take(end).skip(start + 1) {
                if index >= head && index + tail < total {
                    *flag = false;
                }
            }
        }
        start = end;
    }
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

/// Keeps the first `head` and last `tail` lines of `text`, plus, when `keep_signals` is set,
/// every failure-looking line of the middle (an identical line repeated [`REPEAT_RUN`] or more
/// times in a row is kept once); every omitted run is annotated in place. Texts of at most
/// `head + tail` lines come back unchanged.
pub fn head_tail(text: &str, head: usize, tail: usize, keep_signals: bool) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines.len() <= head + tail {
        return text.to_owned();
    }
    let tail_start = lines.len() - tail;
    let mut keep: Vec<bool> = lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            index < head || index >= tail_start || (keep_signals && is_signal(line))
        })
        .collect();
    collapse_repeats(&lines, &mut keep, REPEAT_RUN, head, tail);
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
    fn head_tail_keeps_the_ends_and_the_failure_lines_of_the_middle() {
        let mut text = String::new();
        for i in 0..40 {
            if i == 20 {
                text.push_str("thread 'x' panicked at src/lib.rs:1\n");
            } else {
                let _ = writeln!(text, "line {i:02}");
            }
        }
        let out = head_tail(&text, 5, 5, true);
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
        assert_eq!(head_tail(text, 2, 2, false), text);
    }

    #[test]
    fn signal_matching_ignores_case() {
        assert!(is_signal("FATAL: disk"));
        assert!(is_signal("Connection Refused by peer"));
        assert!(!is_signal("all good"));
    }

    // Plausible wrong impl refuted: a cap on the failure lines a cut keeps, which drops the
    // twenty-first failure of a log that has fifty distinct ones, the line an agent needs.
    #[test]
    fn head_tail_keeps_every_distinct_failure_line_of_the_middle() {
        let mut text = String::new();
        for i in 0..200 {
            if i % 4 == 0 {
                let _ = writeln!(text, "error: step {i} failed");
            } else {
                let _ = writeln!(text, "ok step {i}");
            }
        }
        let out = head_tail(&text, 3, 3, true);
        for i in (0..200).step_by(4) {
            assert!(out.contains(&format!("error: step {i} failed")), "lost {i}");
        }
        assert!(!out.contains("ok step 101"));
        let without = head_tail(&text, 3, 3, false);
        assert!(!without.contains("error: step 100 failed"));
    }

    // Plausible wrong impl refuted: collapsing a repeated failure line without a run threshold,
    // which would merge two separate failures that happen to read the same, or collapsing
    // inside the head and tail windows, which would eat the context the cut promises to keep.
    #[test]
    fn identical_runs_collapse_to_their_first_line_outside_the_windows_only() {
        let mut text = String::new();
        for _ in 0..40 {
            text.push_str("waiting for the database\n");
        }
        text.push_str("done\n");
        let all = lines(&text);
        let mut keep = vec![true; all.len()];
        collapse_repeats(&all, &mut keep, REPEAT_RUN, 3, 3);
        assert!(keep[..3].iter().all(|k| *k), "head window is protected");
        assert!(
            keep[3..38].iter().all(|k| !*k),
            "the run between the windows is dropped"
        );
        assert!(
            keep[38..].iter().all(|k| *k),
            "the last three lines are protected, and so is the line after the run"
        );
        // Two repeats are not a run.
        let short = lines("a\na\nb\n");
        let mut keep = vec![true; short.len()];
        collapse_repeats(&short, &mut keep, REPEAT_RUN, 0, 0);
        assert_eq!(keep, [true, true, true]);
        // Blank lines are never a run, whatever their count.
        let blank = lines("x\n\n\n\n\n\n\n\n\ny\n");
        let mut keep = vec![true; blank.len()];
        collapse_repeats(&blank, &mut keep, REPEAT_RUN, 0, 0);
        assert!(keep.iter().all(|k| *k));
        // The last lines are protected: a run that ends the output keeps its tail window.
        let tail_run = lines("start\nx\nx\nx\nx\nx\nx\nx\nx\n");
        let mut keep = vec![true; tail_run.len()];
        collapse_repeats(&tail_run, &mut keep, REPEAT_RUN, 0, 3);
        assert_eq!(keep[..2], [true, true]);
        assert!(keep[2..6].iter().all(|k| !*k));
        assert!(keep[6..].iter().all(|k| *k));
    }

    // Plausible wrong impl refuted: counting a marker's own line break as kept text, which makes
    // every honest rewrite look one byte longer than the original and hides a missing byte.
    #[test]
    fn account_separates_kept_text_from_marker_text() {
        let text = "a\n[rtk: 7 bytes removed]\ndd\n[rtk: 2 bytes removed]\n";
        assert_eq!(
            account(text),
            Accounting {
                kept: "a\ndd\n".len(),
                claimed: 9
            }
        );
        let inline = "head[rtk: 12 bytes removed]tail\n";
        assert_eq!(
            account(inline),
            Accounting {
                kept: "headtail\n".len(),
                claimed: 12
            }
        );
        let last_line = "x\n[rtk: 5 bytes removed]";
        assert_eq!(
            account(last_line),
            Accounting {
                kept: 2,
                claimed: 5
            }
        );
        assert_eq!(
            account("no markers at all"),
            Accounting {
                kept: 17,
                claimed: 0
            }
        );
        assert_eq!(
            account("[rtk: bytes removed] [rtk: 3 bytes").claimed,
            0,
            "malformed markers claim nothing"
        );
    }

    // Plausible wrong impl refuted: a rewrite whose markers claim more than was removed passing
    // as honest, or a silent cut passing without a marker.
    #[test]
    fn reconcile_states_the_missing_bytes_and_refuses_an_overclaim() {
        let original = "0123456789\n";
        // A silent cut gets one marker for exactly what is missing.
        let fixed = reconcile(original, "01234\n".to_owned()).unwrap();
        assert_eq!(fixed, "01234\n[rtk: 5 bytes removed]");
        // Already exact: untouched.
        let exact = "01234\n[rtk: 5 bytes removed]".to_owned();
        assert_eq!(reconcile(original, exact.clone()).unwrap(), exact);
        // A cut without a final line break gets its marker on the same line, never a new byte.
        let inline = reconcile(original, "0123".to_owned()).unwrap();
        assert_eq!(inline, "0123[rtk: 7 bytes removed]");
        // Claiming more than the original held, or keeping more than it held, is refused.
        assert!(reconcile(original, "01\n[rtk: 99 bytes removed]".to_owned()).is_none());
        assert!(reconcile(original, format!("{original}extra")).is_none());
    }
}
