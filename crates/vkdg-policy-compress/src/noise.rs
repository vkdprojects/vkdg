//! Line-level signatures of output that adds nothing for a model: build and install progress and
//! transfer progress bars. Class detection counts them to recognise a build log; the build-log
//! pack drops them. Each signature is deliberately narrow, a whole status word or a tool's own
//! prefix, so ordinary text that merely mentions "downloading" is not mistaken for progress.

/// Cargo right-aligns a status word in the first twelve columns of a line (pip indents its
/// `Downloading` lines by two spaces).
const STATUS_WORDS: &[&str] = &[
    "Compiling ",
    "Checking ",
    "Downloaded ",
    "Downloading ",
    "Fresh ",
    "Updating ",
    "Locking ",
    "Blocking ",
    "Documenting ",
];

/// Package managers and installers: one line per package fetched, unpacked or already present.
const PACKAGE_PREFIXES: &[&str] = &[
    "npm warn deprecated ",
    "npm WARN deprecated ",
    "npm http ",
    "npm sill ",
    "npm timing ",
    "npm verb ",
    "Collecting ",
    "Requirement already satisfied",
    "Using cached ",
    "go: downloading ",
    "go: finding ",
    "go: extracting ",
    "[INFO] Downloading from ",
    "[INFO] Downloaded from ",
    "Get:",
    "Hit:",
    "Ign:",
    "Selecting previously unselected package",
    "Preparing to unpack ",
    "Unpacking ",
    "Setting up ",
    "(Reading database ",
];

/// Words that say a percentage on the same line is the progress of a transfer.
const TRANSFER_WORDS: &[&str] = &[
    "Downloading",
    "Uploading",
    "Extracting",
    "Pulling",
    "Fetching",
    "Receiving objects",
    "Resolving deltas",
    "Counting objects",
    "Compressing objects",
    "Writing objects",
];

/// `[=====>    ] 45%` or `[####      ] 40%`.
fn is_bar(line: &str) -> bool {
    line.starts_with('[') && line.contains(']') && (line.contains("====") || line.contains("####"))
}

/// A transfer progress line: a percentage next to a transfer word, or a drawn bar.
pub fn is_progress_line(line: &str) -> bool {
    let line = line.trim();
    if line.len() > 200 {
        return false;
    }
    let percent = line
        .as_bytes()
        .windows(2)
        .any(|pair| pair[0].is_ascii_digit() && pair[1] == b'%');
    percent && (TRANSFER_WORDS.iter().any(|word| line.contains(word)) || is_bar(line))
}

/// A line of build or install progress: a cargo status line, a package fetched or unpacked, or a
/// progress bar. Warnings, errors and summaries are never noise.
pub fn is_build_noise(line: &str) -> bool {
    let trimmed = line.trim_start();
    let indent = line.len() - trimmed.len();
    (indent < 12 && STATUS_WORDS.iter().any(|word| trimmed.starts_with(word)))
        || PACKAGE_PREFIXES
            .iter()
            .any(|prefix| trimmed.starts_with(prefix))
        || is_progress_line(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Plausible wrong impl refuted: treating warnings, errors and the closing summary of a build
    // as progress because they share a log with it.
    #[test]
    fn only_progress_is_noise() {
        for noise in [
            "   Compiling serde v1.0.190",
            "  Downloaded syn v2.0.38",
            "    Updating crates.io index",
            "npm warn deprecated inflight@1.0.6: This module is not supported",
            "  Downloading numpy-1.26.0-cp311.whl (18.2 MB)",
            "Requirement already satisfied: idna in /usr/lib/python3/dist-packages (3.4)",
            "go: downloading github.com/spf13/cobra v1.8.0",
            "Setting up libssl3:amd64 (3.0.11-1) ...",
            "Receiving objects:  45% (450/1000), 1.2 MiB | 2.0 MiB/s",
            "[=======>          ] 40%",
        ] {
            assert!(is_build_noise(noise), "{noise}");
        }
        for signal in [
            "warning: unused variable: `x`",
            "error[E0308]: mismatched types",
            "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 41.80s",
            "added 523 packages, and audited 524 packages in 12s",
            "Successfully installed numpy-1.26.0",
            "npm error code ERESOLVE",
            "Coverage 85%",
            "Please note: compiling the report took 85% of the time",
            "ERROR: Could not find a version that satisfies the requirement foo",
        ] {
            assert!(!is_build_noise(signal), "{signal}");
        }
    }

    // Plausible wrong impl refuted: matching a percentage alone, which would drop a coverage or
    // test-pass summary; or matching the status words anywhere in a line instead of at its start.
    #[test]
    fn a_percentage_needs_a_transfer_word_and_a_status_word_must_lead_the_line() {
        assert!(!is_progress_line("Tests passed: 100%"));
        assert!(!is_progress_line("Lines covered 87%"));
        assert!(is_progress_line("  Downloading registry index 12%"));
        assert!(!is_build_noise("The step is Compiling the sources"));
        assert!(!is_build_noise(&format!(
            "{}Compiling too deeply indented",
            " ".repeat(14)
        )));
    }
}
