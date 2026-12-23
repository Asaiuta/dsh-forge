//! Equal-length script extraction for Vue, Svelte, and HTML source files.
//!
//! Markup is replaced with spaces while line breaks and script bytes stay at
//! their original offsets. Tree-sitter nodes can therefore address the source
//! file directly without a line or byte-position translation layer.

use std::borrow::Cow;
use std::ops::Range;
use std::path::Path;

#[derive(Default)]
struct Scan {
    scripts: Vec<Range<usize>>,
    external: Vec<(usize, Range<usize>, bool)>,
    external_clipped: bool,
    partial: bool,
}

fn starts_ascii_case_insensitive(source: &[u8], at: usize, needle: &[u8]) -> bool {
    source
        .get(at..at.saturating_add(needle.len()))
        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(needle))
}

fn tag_boundary(source: &[u8], at: usize, name_len: usize) -> bool {
    source
        .get(at + name_len)
        .is_none_or(|byte| byte.is_ascii_whitespace() || matches!(byte, b'>' | b'/'))
}

fn is_open_tag(source: &[u8], at: usize, name: &[u8]) -> bool {
    starts_ascii_case_insensitive(source, at, name) && tag_boundary(source, at, name.len())
}

fn find_tag_end(source: &[u8], mut at: usize) -> Option<usize> {
    let start = at;
    let mut quote = None;
    while let Some(&byte) = source.get(at) {
        if let Some(delimiter) = quote {
            if byte == delimiter {
                quote = None;
            }
        } else if matches!(byte, b'\'' | b'"') {
            quote = Some(byte);
        } else if byte == b'<' && at > start {
            // A comparison inside a template is not an opening tag.
            return None;
        } else if byte == b'>' {
            return Some(at + 1);
        }
        at += 1;
    }
    None
}

fn find_comment_end(source: &[u8], at: usize) -> Option<usize> {
    source[at.saturating_add(4)..]
        .windows(3)
        .position(|window| window == b"-->")
        .map(|offset| at + 4 + offset + 3)
}

fn inline_script(source: &[u8], start: usize, end: usize, scan: &mut Scan) -> bool {
    let mut at = start + b"<script".len();
    let mut external = None;
    let mut blocking = true;
    let limit = end.saturating_sub(1);
    while at < limit {
        while at < limit && (source[at].is_ascii_whitespace() || source[at] == b'/') {
            at += 1;
        }
        if at >= limit {
            break;
        }
        let key_start = at;
        while at < limit
            && !source[at].is_ascii_whitespace()
            && !matches!(source[at], b'=' | b'/' | b'>')
        {
            at += 1;
        }
        if at == key_start {
            at += 1;
            continue;
        }
        let key = &source[key_start..at];
        while at < limit && source[at].is_ascii_whitespace() {
            at += 1;
        }
        let value = if source.get(at) == Some(&b'=') {
            at += 1;
            while at < limit && source[at].is_ascii_whitespace() {
                at += 1;
            }
            let quote = source
                .get(at)
                .copied()
                .filter(|byte| matches!(byte, b'\'' | b'"'));
            if let Some(quote) = quote {
                at += 1;
                let value_start = at;
                while at < limit && source[at] != quote {
                    at += 1;
                }
                let value = &source[value_start..at];
                at = at.saturating_add(1);
                Some(value)
            } else {
                let value_start = at;
                while at < limit && !source[at].is_ascii_whitespace() && source[at] != b'>' {
                    at += 1;
                }
                Some(&source[value_start..at])
            }
        } else {
            None
        };
        if key.eq_ignore_ascii_case(b"async") || key.eq_ignore_ascii_case(b"defer")
            || key.eq_ignore_ascii_case(b"nomodule")
            || (key.eq_ignore_ascii_case(b"type") && value.is_some_and(|v| v.trim_ascii().eq_ignore_ascii_case(b"module"))) {
            blocking = false;
        }
        if key.eq_ignore_ascii_case(b"src") {
            let Some(value) = value else {return false;};
            if external.is_some() {return false;}
            let value = value.trim_ascii();
            let offset = value.as_ptr() as usize - source.as_ptr() as usize;
            external = Some(offset..offset+value.len());
            continue;
        }
        let supported: &[&[u8]] = if key.eq_ignore_ascii_case(b"type") {
            &[
                b"",
                b"module",
                b"text/javascript",
                b"application/javascript",
                b"text/ecmascript",
                b"application/ecmascript",
                b"text/typescript",
                b"application/typescript",
                b"text/jsx",
                b"text/tsx",
                b"jsx",
                b"tsx",
            ]
        } else if key.eq_ignore_ascii_case(b"lang") {
            &[b"js", b"javascript", b"jsx", b"ts", b"typescript", b"tsx"]
        } else {
            continue;
        };
        let Some(value) = value else { return false };
        if !supported
            .iter()
            .any(|supported| value.trim_ascii().eq_ignore_ascii_case(supported))
        {
            return false;
        }
    }
    if let Some(range) = external {
        if scan.external.len() >= 512 || range.len()>2048 {
            scan.external_clipped = true;
        } else if !range.is_empty() {
            scan.external.push((start,range,blocking));
        }
        // Collect source locations only. Never parse an external script's fallback body.
        return false;
    }
    true
}

fn self_closing(source: &[u8], end: usize) -> bool {
    source[..end - 1].trim_ascii_end().ends_with(b"/")
}

fn looks_like_tag(source: &[u8], at: usize) -> bool {
    source.get(at) == Some(&b'<')
        && source
            .get(at + 1)
            .is_some_and(|b| b.is_ascii_alphabetic() || matches!(b, b'/' | b'!' | b'?'))
}

fn trailing_line_comment(source: &[u8], range: &Range<usize>) -> Option<Range<usize>> {
    let mut at = range.start;
    let mut quote = None;
    let mut block_comment = false;
    while at < range.end {
        let byte = source[at];
        if let Some(delimiter) = quote {
            if byte == b'\\' {
                at = (at + 2).min(range.end);
                continue;
            }
            if byte == delimiter {
                quote = None;
            }
        } else if block_comment {
            if byte == b'*' && source.get(at + 1) == Some(&b'/') {
                block_comment = false;
                at += 2;
                continue;
            }
        } else if matches!(byte, b'\'' | b'"' | b'`') {
            quote = Some(byte);
        } else if byte == b'/' && source.get(at + 1) == Some(&b'*') {
            block_comment = true;
            at += 2;
            continue;
        } else if byte == b'/' && source.get(at + 1) == Some(&b'/') {
            let mut end = at + 2;
            while end < range.end && !matches!(source[end], b'\n' | b'\r') {
                end += 1;
            }
            if end == range.end {
                return Some(at..end);
            }
            at = end;
            continue;
        }
        at += 1;
    }
    None
}

fn find_raw_close(source: &[u8], from: usize, name: &[u8]) -> Option<(usize, usize)> {
    let mut at = from;
    while at < source.len() {
        if starts_ascii_case_insensitive(source, at, b"</")
            && starts_ascii_case_insensitive(source, at + 2, name)
            && tag_boundary(source, at + 2, name.len())
        {
            return find_tag_end(source, at).map(|end| (at, end));
        }
        at += 1;
    }
    None
}

fn skip_template(source: &[u8], start: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut at = find_tag_end(source, start)?;
    if self_closing(source, at) {
        return Some(at);
    }
    while at < source.len() {
        if starts_ascii_case_insensitive(source, at, b"<!--") {
            at = find_comment_end(source, at)?;
        } else if starts_ascii_case_insensitive(source, at, b"</template")
            && tag_boundary(source, at + 2, b"template".len())
        {
            depth -= 1;
            at = find_tag_end(source, at)?;
            if depth == 0 {
                return Some(at);
            }
        } else if is_open_tag(source, at, b"<template") {
            at = find_tag_end(source, at)?;
            if !self_closing(source, at) {
                depth = depth.saturating_add(1);
            }
        } else if is_open_tag(source, at, b"<script") {
            let body_start = find_tag_end(source, at)?;
            at = if self_closing(source, body_start) {
                body_start
            } else {
                find_raw_close(source, body_start, b"script")?.1
            };
        } else if is_open_tag(source, at, b"<style") {
            let body_start = find_tag_end(source, at)?;
            at = if self_closing(source, body_start) {
                body_start
            } else {
                find_raw_close(source, body_start, b"style")?.1
            };
        } else if looks_like_tag(source, at) {
            at = find_tag_end(source, at).unwrap_or(at + 1);
        } else {
            at += 1;
        }
    }
    None
}

fn scan(source: &[u8]) -> Scan {
    let mut result = Scan::default();
    let mut at = 0usize;
    while at < source.len() {
        if starts_ascii_case_insensitive(source, at, b"<!--") {
            match find_comment_end(source, at) {
                Some(end) => at = end,
                None => {
                    result.partial = true;
                    break;
                }
            }
        } else if is_open_tag(source, at, b"<template") {
            match skip_template(source, at) {
                Some(end) => at = end,
                None => {
                    result.partial = true;
                    break;
                }
            }
        } else if is_open_tag(source, at, b"<script") {
            let Some(body_start) = find_tag_end(source, at) else {
                result.partial = true;
                break;
            };
            let is_code = inline_script(source, at, body_start, &mut result);
            if self_closing(source, body_start) {
                at = body_start;
                continue;
            }
            match find_raw_close(source, body_start, b"script") {
                Some((body_end, tag_end)) => {
                    if is_code && body_end > body_start {
                        result.scripts.push(body_start..body_end);
                    }
                    at = tag_end;
                }
                None => {
                    if is_code && body_start < source.len() {
                        result.scripts.push(body_start..source.len());
                    }
                    result.partial = true;
                    break;
                }
            }
        } else if is_open_tag(source, at, b"<style") {
            let Some(body_start) = find_tag_end(source, at) else {
                result.partial = true;
                break;
            };
            if self_closing(source, body_start) {
                at = body_start;
                continue;
            }
            match find_raw_close(source, body_start, b"style") {
                Some((_, tag_end)) => at = tag_end,
                None => {
                    result.partial = true;
                    break;
                }
            }
        } else if looks_like_tag(source, at) {
            match find_tag_end(source, at) {
                Some(end) => at = end,
                None => {
                    at += 1;
                }
            }
        } else {
            at += 1;
        }
    }
    result
}

pub fn external_scripts(source: &str) -> (Vec<(usize, &str, bool)>, bool) {
    let result = scan(source.as_bytes());
    let (mut offset, mut line) = (0, 1);
    let rows = result.external.into_iter().map(|(start,range,blocking)| {
        line += source.as_bytes()[offset..start].iter().filter(|&&b|b==b'\n').count();
        offset = start;
        (line, &source[range], blocking)
    }).collect();
    (rows, result.external_clipped)
}

pub fn is_sfc_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "vue" | "svelte" | "html" | "htm"
            )
        })
}

/// Return an equal-length TSX view for an SFC, retaining source bytes only in
/// script blocks. Non-SFC inputs are borrowed unchanged.
pub fn syntax_source<'a>(path: &Path, source: &'a str) -> (Cow<'a, str>, bool) {
    if !is_sfc_path(path) {
        return (Cow::Borrowed(source), false);
    }
    let scanned = scan(source.as_bytes());
    let mut masked = vec![b' '; source.len()];
    for (index, &byte) in source.as_bytes().iter().enumerate() {
        if matches!(byte, b'\n' | b'\r') {
            masked[index] = byte;
        }
    }
    for range in scanned.scripts {
        // Independent script elements can share an original line. Mask a
        // line comment at a block boundary instead of injecting a newline,
        // which would shift every following Tree-sitter row.
        masked[range.clone()].copy_from_slice(&source.as_bytes()[range.clone()]);
        if let Some(comment) = trailing_line_comment(source.as_bytes(), &range) {
            masked[comment].fill(b' ');
        }
    }
    // Every byte outside a script has been replaced with ASCII whitespace, so
    // the result remains UTF-8 and has exactly the original source length.
    (
        Cow::Owned(String::from_utf8(masked).expect("SFC mask is valid UTF-8")),
        scanned.partial,
    )
}

/// Return the original script body containing a byte range. A recovered
/// declaration must never allow a write across closing and opening tags.
pub fn contains_span(source: &str, start: usize, end: usize) -> bool {
    scan(source.as_bytes())
        .scripts
        .iter()
        .any(|script| start >= script.start && end <= script.end && start <= end)
}

/// Separate script elements can form a single valid program when concatenated
/// (e.g. an unmatched brace in each). Treat cross-element nodes as incomplete.
pub fn crosses_blocks(source: &str, root: tree_sitter::Node<'_>) -> bool {
    let scripts = scan(source.as_bytes()).scripts;
    if scripts.len() < 2 {
        return false;
    }
    let mut cursor = root.walk();
    let mut ranges = scripts.iter().peekable();
    for node in root.named_children(&mut cursor) {
        while ranges
            .peek()
            .is_some_and(|range| range.end <= node.start_byte())
        {
            ranges.next();
        }
        if ranges
            .peek()
            .is_none_or(|range| node.start_byte() < range.start || node.end_byte() > range.end)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect::Collector;

    #[test]
    fn masks_template_and_comment_examples_without_shifting_script_positions() {
        let source = "<template>\n<pre data-example=\"<template><script>attribute()</script></template>\">&lt;script&gt;fake&lt;/script&gt;</pre>\n<script>fake()</script>\n</template>\n<!-- <script>commented()</script> --> <script type=\"application/ld+json\">{ \"metadata\": true }</script>\n<script>\nexport function plain() {}\n</script>\n<script setup lang=\"ts\">\nexport const setupValue: number = 1\n</script>\n<style>.x { color: red }</style>\n";
        let (masked, partial) = syntax_source(Path::new("Page.vue"), source);
        assert!(!partial);
        assert_eq!(masked.len(), source.len());
        assert_eq!(masked.lines().count(), source.lines().count());
        assert!(masked.contains("export function plain() {}"));
        assert!(masked.contains("export const setupValue: number = 1"));
        assert!(!masked.contains("fake()"));
        assert!(!masked.contains("attribute()"));
        assert!(!masked.contains("commented()"));
        assert!(!masked.contains("metadata"));

        let (symbols, partial, _) =
            Collector::extract_file_with_errors(Path::new("Page.vue"), source, "tsx");
        assert!(!partial);
        let plain = symbols
            .iter()
            .find(|symbol| symbol.name == "plain")
            .unwrap();
        let setup = symbols
            .iter()
            .find(|symbol| symbol.name == "setupValue")
            .unwrap();
        assert_eq!(plain.start_line, 7);
        assert_eq!(setup.start_line, 10);
        assert!(
            source[plain.start_offset as usize..plain.end_offset as usize]
                .contains("function plain")
        );
    }

    #[test]
    fn malformed_script_is_reported_and_html_scripts_are_supported() {
        let (masked, partial) = syntax_source(Path::new("page.HTML"), "<script>const value = 1");
        assert!(partial);
        assert!(masked.contains("const value = 1"));
        assert!(is_sfc_path(Path::new("Component.svelte")));
        assert!(!is_sfc_path(Path::new("component.tsx")));
    }

    #[test]
    fn unicode_markup_and_script_map_to_original_byte_spans() {
        let source = "<template>🧭 中文 <div>fake()</div></template>\r\n<script lang=\"ts\">\r\nconst label = \"雪🧭\";\r\nexport function render() { return label; }\r\n</script>";
        let (symbols, partial, errors) =
            Collector::extract_file_with_errors(Path::new("Page.vue"), source, "tsx");
        assert!(!partial);
        assert!(errors.is_some_and(|errors| !errors.truncated));
        let render = symbols
            .iter()
            .find(|symbol| symbol.name == "render")
            .unwrap();
        let span = render.byte_span(source, false);
        assert!(source[span.0..span.1].starts_with("export function render"));
        assert!(render.start_offset < span.0 as u32);
        assert_eq!(
            &source[span.0..span.1],
            "export function render() { return label; }"
        );

        let inline = "<script>export function render(){return 1}</script>";
        let (symbols, partial) = Collector::extract_file(Path::new("Page.vue"), inline, "tsx");
        assert!(!partial);
        let render = symbols
            .iter()
            .find(|symbol| symbol.name == "render")
            .unwrap();
        let span = render.byte_span(inline, false);
        assert_eq!(
            &inline[span.0..span.1],
            "export function render(){return 1}"
        );
        assert!(contains_span(inline, span.0, span.1));
    }

    #[test]
    fn parser_marks_cross_script_declarations_incomplete() {
        let source = "<script>{</script><script>}</script>";
        let parsed =
            crate::collect::FileSyntax::parse(Path::new("Page.vue"), source, "tsx").unwrap();
        assert!(parsed.incomplete);
    }

    #[test]
    fn script_tags_reject_external_unknown_and_self_closing_bodies() {
        let source = "<script src=\"./app.js\">fallback()</script><script lang=\"coffee\">coffee()</script><script type=\"application/ld+json\">{\"ok\":true}</script><script src=\"./main.js\" />\n<script lang=\"ts\">export function real() {}</script>";
        let (masked, partial) = syntax_source(Path::new("Page.vue"), source);
        assert!(!partial);
        assert!(!masked.contains("fallback"));
        assert!(!masked.contains("coffee"));
        assert!(!masked.contains("{\"ok\""));
        assert!(masked.contains("export function real"));
    }

    #[test]
    fn adjacent_same_line_scripts_preserve_rows_and_terminate_trailing_comments() {
        let source = "<script>export function first() {}// trailing</script><script>export function second() {}</script>";
        let (symbols, partial) = Collector::extract_file(Path::new("Page.vue"), source, "tsx");
        assert!(!partial);
        let first = symbols
            .iter()
            .find(|symbol| symbol.name == "first")
            .unwrap();
        let second = symbols
            .iter()
            .find(|symbol| symbol.name == "second")
            .unwrap();
        assert_eq!(first.start_line, 1);
        assert_eq!(second.start_line, 1);
        let span = second.byte_span(source, false);
        assert_eq!(&source[span.0..span.1], "export function second() {}");
    }

    #[test]
    fn source_index_loads_sfc_symbols_at_original_offsets() {
        let path = std::env::temp_dir().join(format!(
            "forge-sfc-index-{}.vue",
            crate::ledger::ticket_counter()
        ));
        let source = "<template>\n<div>ignored()</div>\n</template>\n<script setup lang=\"ts\">\nexport function render() { return 1; }\n</script>\n";
        std::fs::write(&path, source).unwrap();
        let language = crate::lang::detect_lang(&path.to_string_lossy()).unwrap();
        assert_eq!(language, "tsx");
        let parsed = crate::source_index::load(&path, language).unwrap();
        assert_eq!(parsed.source, source);
        assert!(!parsed.partial);
        let render = parsed
            .symbols
            .iter()
            .find(|symbol| symbol.name == "render")
            .unwrap();
        assert_eq!(render.start_line, 5);
        assert!(
            source[render.byte_span(source, false).0..render.byte_span(source, false).1]
                .starts_with("export function render")
        );
        let _ = std::fs::remove_file(path);
    }
}
