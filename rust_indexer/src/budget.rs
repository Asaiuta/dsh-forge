//! UTF-8 byte budgets for protocol v2 output, ported from src/output-budget.ts.
//!
//! Runtime limits count serialized UTF-8 bytes, never estimated model tokens.
//! Every page-bound failure is a [`V2Error`] with a recovery hint, never a
//! panic; the sidecar process must survive any single oversized answer.

use serde_json::Value;

/// `search` rendered page and the files/count/summary lists.
pub const PAGE_BYTES: usize = 32 * 1024;
/// Single-file read window (spec §1 raised the old 50 KiB page to 64 KiB).
pub const READ_WINDOW_BYTES: usize = 64 * 1024;
/// Batch text appears in both channels. Bound each independently, leaving room
/// for Query's source receipt, project ID and (in pipelines) delivered indexes.
#[derive(Clone, Copy)]
pub enum BatchBudget {
    Standalone,
    Composed,
}

impl BatchBudget {
    pub fn fits(self, value: &Value, rendered: &str) -> bool {
        let limit = match self {
            Self::Standalone => READ_WINDOW_BYTES - 512,
            Self::Composed => PAGE_BYTES - 1024,
        };
        rendered.len() <= limit && json_bytes(value) <= limit
    }
}

/// Whole-line cap for a rendered read row; the marker text is part of the
/// built-in contract and must stay byte-identical (src/tools-read-file.ts).
pub const READ_LINE_MAX_CHARS: usize = 2000;
/// Default and maximum lines per read page (src/tools-read-file.ts READ_MAX_LINES).
pub const READ_MAX_LINES: u64 = 2000;
/// Whole-file ceiling before paging for the read path.
pub const READ_SOURCE_BYTES: u64 = 8 * 1024 * 1024;
/// Longest line kept in a grep item (src/core.ts LINE_MAX_CHARS).
pub const GREP_LINE_MAX_CHARS: usize = 500;
/// Per-file match cap for content search (src/core.ts GREP_MAX_MATCHES_PER_FILE).
pub const GREP_MAX_MATCHES_PER_FILE: usize = 2_000;
/// Cursor store: entry TTL and total buffered bytes (spec §2).
pub const CURSOR_TTL_MS: u64 = 30 * 60_000;
pub const CURSOR_TOTAL_BYTES: usize = 8 * 1024 * 1024;

/// A protocol v2 failure: returned as a value, never thrown across a thread.
#[derive(Debug, Clone)]
pub struct V2Error {
    pub code: &'static str,
    pub message: String,
    pub recover: String,
}

impl V2Error {
    pub fn new(code: &'static str, message: impl Into<String>, recover: impl Into<String>) -> Self {
        V2Error {
            code,
            message: message.into(),
            recover: recover.into(),
        }
    }
    pub fn eparam(message: impl Into<String>, recover: impl Into<String>) -> Self {
        Self::new("EPARAM", message, recover)
    }
    pub fn epage(message: impl Into<String>, recover: impl Into<String>) -> Self {
        Self::new("EPAGE", message, recover)
    }
    pub fn ecursor(message: impl Into<String>, recover: impl Into<String>) -> Self {
        Self::new("ECURSOR", message, recover)
    }
    pub fn erev(message: impl Into<String>, recover: impl Into<String>) -> Self {
        Self::new("EREV", message, recover)
    }
    pub fn esyntax(message: impl Into<String>, recover: impl Into<String>) -> Self {
        Self::new("ESYNTAX", message, recover)
    }
    pub fn eio(message: impl Into<String>, recover: impl Into<String>) -> Self {
        Self::new("EIO", message, recover)
    }
    pub fn eambig(message: impl Into<String>, recover: impl Into<String>) -> Self {
        Self::new("EAMBIG", message, recover)
    }

    /// One rendered line: `error: CODE: message` + the recovery hint.
    pub fn rendered(&self) -> String {
        format!(
            "error: {}: {}\nrecover: {}",
            self.code, self.message, self.recover
        )
    }

    pub fn to_value(&self) -> Value {
        serde_json::json!({ "code": self.code, "message": self.message, "recover": self.recover })
    }
}

impl std::fmt::Display for V2Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl From<std::io::Error> for V2Error {
    fn from(e: std::io::Error) -> Self {
        V2Error::eio(
            format!("io: {e}"),
            "retry; if it persists the file or directory may be locked",
        )
    }
}

/// Serialized UTF-8 byte length of a JSON value (src/output-budget.ts jsonBytes).
pub fn json_bytes(value: &Value) -> usize {
    serde_json::to_vec(value).map(|v| v.len()).unwrap_or(0)
}

/// Combined UTF-8 bytes of the rendered text and serialized value channel.
pub fn response_bytes(value: &Value, rendered: &str) -> usize {
    json_bytes(value) + text_bytes(rendered)
}

/// Serialized UTF-8 byte length of a rendered string.
pub fn text_bytes(value: &str) -> usize {
    value.len()
}

/// The host's own per-line rule; the marker is part of the built-in contract.
pub fn truncate_line(line: &str) -> String {
    if line.chars().count() > READ_LINE_MAX_CHARS {
        let head: String = line.chars().take(READ_LINE_MAX_CHARS).collect();
        format!("{head}... (line truncated to {READ_LINE_MAX_CHARS} chars)")
    } else {
        line.to_string()
    }
}

/// The grep item clip (src/core.ts): 500 chars, then an ellipsis.
pub fn clip_line(line: &str) -> String {
    let count = line.chars().count();
    if count > GREP_LINE_MAX_CHARS {
        let head: String = line.chars().take(GREP_LINE_MAX_CHARS).collect();
        format!("{head}\u{2026}")
    } else {
        line.to_string()
    }
}

/// Largest prefix of `items` whose rendered form fits `budget` bytes
/// (src/output-budget.ts outputFit). `render` must be the same renderer the
/// caller uses, so grouping costs count. Returns 0 when even one row exceeds.
pub fn output_fit<T>(items: &[T], render: impl Fn(&[T]) -> String, budget: usize) -> usize {
    let (mut low, mut high) = (0usize, items.len());
    while low < high {
        let middle = (low + high).div_ceil(2);
        if text_bytes(&render(&items[..middle])) <= budget {
            low = middle
        } else {
            high = middle - 1
        }
    }
    low
}

/// Largest prefix of `source` starting at `offset` (in chars) whose UTF-8
/// encoding fits `max_bytes` (src/output-budget.ts outputFragment, over
/// chars instead of UTF-16 units — Rust strings cannot hold lone surrogates).
/// Returns the fragment and the end offset; fails when one code point is
/// already over budget.
pub fn output_fragment(
    source: &str,
    offset: usize,
    max_bytes: usize,
) -> Result<(String, usize), V2Error> {
    let chars: Vec<char> = source.chars().collect();
    let offset = offset.min(chars.len());
    let mut low = 0usize;
    let mut high = chars.len() - offset;
    let mut best = 0usize;
    while low <= high {
        let middle = (low + high) / 2;
        let candidate: String = chars[offset..offset + middle].iter().collect();
        if candidate.len() <= max_bytes {
            best = middle;
            low = middle + 1
        } else if middle == 0 {
            break;
        } else {
            high = middle - 1
        }
    }
    if best == 0 && offset < chars.len() {
        // Even one char over budget: the caller chose a budget too small to
        // hold a code point, which is a bug, not a page.
        let one: String = chars[offset..offset + 1].iter().collect();
        if one.len() > max_bytes {
            return Err(V2Error::epage(
                "output fragment budget cannot fit one code point",
                "narrow the selection or raise the page budget",
            ));
        }
    }
    let text: String = chars[offset..offset + best].iter().collect();
    Ok((text, offset + best))
}

/// A bounded display preview (src/output-budget.ts outputPreview): whole-char
/// (kept for note builders; the v1 pages clip by other rules)
#[allow(dead_code)]
/// cut at `chars` with a byte budget, then an ellipsis when truncated.
pub fn output_preview(source: &str, chars: usize, max_bytes: usize) -> String {
    let count = source.chars().count();
    let cut = count.min(chars);
    let fragment: String = source.chars().take(cut).collect();
    let (text, end) = match output_fragment(&fragment, 0, max_bytes.saturating_sub(3)) {
        Ok(v) => v,
        Err(_) => (String::new(), 0),
    };
    if end < count {
        format!("{text}\u{2026}")
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_bytes_counts_serialized_utf8() {
        assert_eq!(json_bytes(&serde_json::json!("a")), 3); // "a"
                                                            // Multibyte payloads count their encoded width (serde_json does not
                                                            // escape non-ASCII), so the escaped copy can only ever be wider.
        assert_eq!(json_bytes(&serde_json::json!("\u{4e2d}")), 5); // quote + 3 bytes + quote
        assert_eq!(text_bytes("\u{4e2d}"), 3);
    }

    #[test]
    fn response_bytes_counts_both_channels_and_json_escaping() {
        let rendered = "\"\\\n中";
        let value = serde_json::json!({ "text": rendered });
        assert_eq!(
            response_bytes(&value, rendered),
            serde_json::to_vec(&value).unwrap().len() + rendered.len()
        );
        assert!(json_bytes(&value) > rendered.len());
    }

    #[test]
    fn truncate_line_uses_exact_marker() {
        let long = "x".repeat(READ_LINE_MAX_CHARS + 10);
        let out = truncate_line(&long);
        assert_eq!(
            out.chars().count(),
            READ_LINE_MAX_CHARS + "... (line truncated to 2000 chars)".chars().count()
        );
        assert!(out.ends_with("... (line truncated to 2000 chars)"));
        assert_eq!(truncate_line("short"), "short");
    }

    #[test]
    fn output_fit_takes_the_largest_whole_prefix() {
        let items = vec!["aaaa", "bbbb", "cccc", "dddd"];
        let render = |slice: &[&str]| slice.join("\n");
        // "aaaa\nbbbb\ncccc" = 14 bytes.
        assert_eq!(output_fit(&items, render, 14), 3);
        assert_eq!(output_fit(&items, render, 4), 1);
        assert_eq!(output_fit(&items, render, 3), 0);
    }

    #[test]
    fn output_fragment_never_splits_a_char() {
        let src = "\u{4e2d}\u{6587}abc";
        // 3 bytes per CJK char: a 6-byte budget holds two chars, not three.
        let (text, end) = output_fragment(src, 0, 6).unwrap();
        assert_eq!(text, "\u{4e2d}\u{6587}");
        assert_eq!(end, 2);
        // Continuing from the offset resumes exactly.
        let (rest, end2) = output_fragment(src, end, 100).unwrap();
        assert_eq!(rest, "abc");
        assert_eq!(end2, 5);
    }

    #[test]
    fn output_fragment_refuses_a_budget_below_one_code_point() {
        let err = output_fragment("\u{4e2d}", 0, 1).unwrap_err();
        assert_eq!(err.code, "EPAGE");
    }

    #[test]
    fn output_preview_appends_ellipsis_when_cut() {
        assert_eq!(output_preview("abcdef", 3, 1600), "abc\u{2026}");
        assert_eq!(output_preview("abc", 3, 1600), "abc");
    }
}
