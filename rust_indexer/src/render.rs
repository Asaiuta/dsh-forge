//! Rendered-text shaping for search results, ported from src/core.ts
//! renderGrepItems / renderFindItems. The grouping is a byte trade: a file with
//! two or more hits drops its path from every row after the first; a lone hit
//! keeps the inline `path:line: text` form.

use crate::budget::{clip_line, text_bytes};

/// One shaped content hit. `col` is a 0-based byte offset within the line.
#[derive(Debug, Clone)]
pub struct GrepItem {
    pub file: String,
    pub line: u64,
    pub col: usize,
    pub text: String,
    pub context: Option<Vec<ContextLine>>,
}

#[derive(Debug, Clone)]
pub struct ContextLine {
    pub line: u64,
    pub text: String,
}

/// Grouped content page: same-file 2+ hits print the path once and indent the
/// following rows; single hits stay `path:line: text`. Context lines render as
/// `  N | text` under their hit.
pub fn render_grep_items(items: &[GrepItem], header: &[String]) -> String {
    let mut lines: Vec<String> = header.to_vec();
    let mut per_file: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for item in items {
        *per_file.entry(item.file.as_str()).or_insert(0) += 1;
    }
    let mut heading: Option<&str> = None;
    for item in items {
        let grouped = per_file.get(item.file.as_str()).copied().unwrap_or(0) > 1;
        if !grouped {
            heading = None;
            lines.push(format!("{}:{}: {}", item.file, item.line, item.text));
        } else {
            if heading != Some(item.file.as_str()) {
                heading = Some(item.file.as_str());
                lines.push(item.file.clone());
            }
            lines.push(format!("  {}: {}", item.line, item.text));
        }
        for ctx in item.context.iter().flatten() {
            lines.push(format!("  {} | {}", ctx.line, ctx.text));
        }
    }
    lines.join("\n")
}

/// One fuzzy name row: the ranked fields are part of a fuzzy answer.
#[derive(Debug, Clone)]
pub struct FindItem {
    pub path: String,
    pub git: String,
    pub match_kind: String,
    pub modified: String,
}

/// Name page: `path  (match, git, modified)` — the parenthetical only when it
/// has content (src/core.ts renderFindItems).
pub fn render_find_items(items: &[FindItem], header: &[String]) -> String {
    let mut lines: Vec<String> = header.to_vec();
    for item in items {
        let bits: Vec<&str> = [
            if item.match_kind.is_empty() {
                None
            } else {
                Some(item.match_kind.as_str())
            },
            if item.git.is_empty() {
                None
            } else {
                Some(item.git.as_str())
            },
            if item.modified.is_empty() {
                None
            } else {
                Some(item.modified.as_str())
            },
        ]
        .into_iter()
        .flatten()
        .collect();
        lines.push(if bits.is_empty() {
            item.path.clone()
        } else {
            format!("{}  ({})", item.path, bits.join(", "))
        });
    }
    lines.join("\n")
}

/// Path (glob) page: one relative path per line.
pub fn render_path_items(paths: &[String], header: &[String]) -> String {
    let mut lines: Vec<String> = header.to_vec();
    lines.extend(paths.iter().cloned());
    lines.join("\n")
}

/// Trim a rendered page to whole lines within `budget` bytes, returning the
/// kept body and whether anything was cut. Notes/headers stay intact: they are
/// the page's facts, the rows are its payload.
pub fn cap_lines(body: &str, budget: usize) -> (String, bool) {
    if text_bytes(body) <= budget {
        return (body.to_string(), false);
    }
    let mut used = 0usize;
    let mut kept = 0usize;
    for (index, line) in body.split('\n').enumerate() {
        let size = text_bytes(line) + usize::from(index > 0);
        if used + size > budget {
            break;
        }
        used += size;
        kept = index + 1;
    }
    let lines: Vec<&str> = body.split('\n').take(kept).collect();
    (lines.join("\n"), kept < body.split('\n').count())
}

/// Build a grep item from pieces, applying the shared line clip.
pub fn make_grep_item(
    file: &str,
    line: u64,
    col: usize,
    raw_line: &str,
    context: Option<Vec<ContextLine>>,
) -> GrepItem {
    GrepItem {
        file: file.to_string(),
        line,
        col,
        text: clip_line(raw_line),
        context,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(file: &str, line: u64, text: &str) -> GrepItem {
        make_grep_item(file, line, 0, text, None)
    }

    #[test]
    fn single_hit_keeps_the_inline_form() {
        let items = [item("src/a.rs", 3, "let x = 1;")];
        let out = render_grep_items(&items, &[]);
        assert_eq!(out, "src/a.rs:3: let x = 1;");
    }

    #[test]
    fn multi_hits_group_under_one_path_heading() {
        let items = [
            item("src/a.rs", 3, "first"),
            item("src/a.rs", 9, "second"),
            item("src/b.rs", 1, "lone"),
        ];
        let out = render_grep_items(&items, &[]);
        assert_eq!(out, "src/a.rs\n  3: first\n  9: second\nsrc/b.rs:1: lone");
    }

    #[test]
    fn context_lines_render_under_their_hit() {
        let mut hit = item("a.rs", 2, "needle");
        hit.context = Some(vec![ContextLine {
            line: 1,
            text: "before".into(),
        }]);
        let out = render_grep_items(&[hit], &["[note]".to_string()]);
        assert_eq!(out, "[note]\na.rs:2: needle\n  1 | before");
    }

    #[test]
    fn find_items_shape_the_parenthetical() {
        let items = [
            FindItem {
                path: "src/a.rs".into(),
                git: "".into(),
                match_kind: "exact".into(),
                modified: "2026-01-02".into(),
            },
            FindItem {
                path: "b.rs".into(),
                git: "".into(),
                match_kind: "".into(),
                modified: "".into(),
            },
        ];
        let out = render_find_items(&items, &[]);
        assert_eq!(out, "src/a.rs  (exact, 2026-01-02)\nb.rs");
    }

    #[test]
    fn cap_lines_cuts_whole_rows_only() {
        let body = "aaaa\nbbbb\ncccc";
        let (kept, cut) = cap_lines(body, 10);
        assert_eq!(kept, "aaaa\nbbbb");
        assert!(cut);
        let (whole, cut) = cap_lines(body, 100);
        assert_eq!(whole, body);
        assert!(!cut);
    }
}
