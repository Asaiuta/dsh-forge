//! Single-pass geometric arch outline extractor for non-grammar languages and
//! broken-AST fallback (docs/projectforge-parity/03-query-graph-and-languages.md §2.2).
//!
//! Tracks both indentation and brace/block balance while skipping comments and
//! string literals. Emits honest confidence grades (`"geo_green"` when keyword
//! and block boundaries agree cleanly, `"geo_yellow"` for heuristic or unclosed
//! fallback blocks). Never panics or emits out-of-bounds coordinates.

use crate::symbol::Symbol;

const MAX_GEO_SYMBOLS: usize = 10_000;

#[derive(Debug, Clone)]
pub struct GeoSymbol {
    pub symbol: Symbol,
    pub confidence: &'static str,
}

/// Extension -> non-grammar outline language family.
pub fn detect_geo_lang(path: &str) -> Option<&'static str> {
    let ext = path.rsplit('.').next()?.to_ascii_lowercase();
    match ext.as_str() {
        "sh" | "bash" | "zsh" => Some("shell"),
        "ps1" | "psm1" | "psd1" => Some("powershell"),
        "zig" => Some("zig"),
        "wgsl" | "glsl" | "vert" | "frag" | "comp" | "hlsl" => Some("wgsl"),
        "css" | "scss" | "less" => Some("css"),
        "sql" => Some("sql"),
        "yaml" | "yml" => Some("yaml"),
        "toml" => Some("toml"),
        "json" => Some("json"),
        "md" | "markdown" => Some("markdown"),
        _ => None,
    }
}

struct LineMeta<'a> {
    text: &'a str,
    indent: usize,
    start_utf16: u32,
    end_utf16: u32,
}

fn line_table(text: &str) -> Vec<LineMeta<'_>> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut utf16 = 0u32;
    for raw in text.split('\n') {
        let stripped = raw.strip_suffix('\r').unwrap_or(raw);
        let indent = stripped
            .bytes()
            .take_while(|b| *b == b' ' || *b == b'\t')
            .fold(0usize, |acc, b| acc + if b == b'\t' { 4 } else { 1 });
        let start_utf16 = utf16;
        let len_utf16: u32 = stripped.chars().map(|c| c.len_utf16() as u32).sum();
        let end_utf16 = start_utf16.saturating_add(len_utf16);
        lines.push(LineMeta {
            text: stripped,
            indent,
            start_utf16,
            end_utf16,
        });
        let raw_utf16: u32 = raw.chars().map(|c| c.len_utf16() as u32).sum();
        utf16 = start_utf16.saturating_add(raw_utf16).saturating_add(1);
    }
    lines
}

fn comment_prefix_for(family: &str) -> &'static str {
    match family {
        "shell" | "powershell" | "yaml" | "toml" => "#",
        "sql" => "--",
        _ => "//",
    }
}

fn is_comment_line(trimmed: &str, family: &str) -> bool {
    if trimmed.is_empty() || trimmed.starts_with("#!") {
        return false;
    }
    let prefix = comment_prefix_for(family);
    trimmed.starts_with(prefix)
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || (family == "powershell" && trimmed.starts_with("<#"))
}

fn leading_comment(lines: &[LineMeta<'_>], idx: usize, family: &str) -> (Option<u32>, Option<u32>) {
    if idx == 0 {
        return (None, None);
    }
    let target_indent = lines[idx].indent;
    let mut first = None;
    let mut cur = idx;
    while cur > 0 {
        cur -= 1;
        let trimmed = lines[cur].text.trim();
        if trimmed.is_empty() {
            break;
        }
        if lines[cur].indent == target_indent && is_comment_line(trimmed, family) {
            first = Some(cur);
        } else {
            break;
        }
    }
    match first {
        Some(line_idx) => (Some((line_idx + 1) as u32), Some(lines[line_idx].start_utf16)),
        None => (None, None),
    }
}

/// Mask comments and string literals on each line so brace/keyword scanning
/// never reacts to fake syntax inside strings or comments.
fn strip_code_lines(lines: &[LineMeta<'_>], family: &str) -> Vec<String> {
    let hash_comments = matches!(family, "shell" | "powershell" | "yaml" | "toml");
    let slash_comments = !hash_comments && family != "sql";
    let dash_comments = family == "sql";
    let block_comments = slash_comments || family == "css" || family == "sql";

    let mut out = Vec::with_capacity(lines.len());
    let mut in_block = false;
    let mut in_ps_block = false;

    for meta in lines {
        let bytes = meta.text.as_bytes();
        let mut clean = String::with_capacity(bytes.len());
        let mut i = 0usize;
        let mut quote: Option<u8> = None;

        while i < bytes.len() {
            let b = bytes[i];
            if in_block {
                if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    in_block = false;
                    clean.push_str("  ");
                    i += 2;
                } else {
                    clean.push(' ');
                    i += 1;
                }
                continue;
            }
            if in_ps_block {
                if b == b'#' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
                    in_ps_block = false;
                    clean.push_str("  ");
                    i += 2;
                } else {
                    clean.push(' ');
                    i += 1;
                }
                continue;
            }
            if let Some(q) = quote {
                if b == b'\\' && i + 1 < bytes.len() && q != b'\'' {
                    clean.push_str("  ");
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
                clean.push(' ');
                i += 1;
                continue;
            }
            if family == "powershell" && b == b'<' && i + 1 < bytes.len() && bytes[i + 1] == b'#' {
                in_ps_block = true;
                clean.push_str("  ");
                i += 2;
                continue;
            }
            if block_comments && b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                in_block = true;
                clean.push_str("  ");
                i += 2;
                continue;
            }
            if slash_comments && b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                break;
            }
            if hash_comments && b == b'#' {
                break;
            }
            if dash_comments && b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
                break;
            }
            if b == b'"' || b == b'\'' || (b == b'`' && family != "powershell") {
                quote = Some(b);
                clean.push(' ');
                i += 1;
                continue;
            }
            let ch = meta.text[i..].chars().next().unwrap();
            clean.push(ch);
            i += ch.len_utf8();
        }
        out.push(clean);
    }
    out
}

fn take_ident(s: &str, allow_hyphen: bool) -> Option<&str> {
    let s = s.trim_start();
    let end = s
        .char_indices()
        .take_while(|&(idx, ch)| {
            if idx == 0 {
                ch.is_alphabetic() || ch == '_' || ch == '$'
            } else {
                ch.is_alphanumeric() || ch == '_' || ch == '$' || (allow_hyphen && ch == '-')
            }
        })
        .last()
        .map(|(idx, ch)| idx + ch.len_utf8())?;
    (end > 0).then_some(&s[..end])
}

fn match_brace_decl(clean: &str, family: &str) -> Option<(String, &'static str, bool)> {
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return None;
    }
    match family {
        "powershell" => {
            let lower = trimmed.to_ascii_lowercase();
            for (kw, kind) in [
                ("function ", "function"),
                ("filter ", "function"),
                ("workflow ", "function"),
                ("class ", "class"),
                ("enum ", "enum"),
            ] {
                if lower.starts_with(kw) {
                    let rest = trimmed[kw.len()..].trim_start();
                    let rest = rest
                        .strip_prefix("global:")
                        .or_else(|| rest.strip_prefix("script:"))
                        .or_else(|| rest.strip_prefix("local:"))
                        .unwrap_or(rest);
                    if let Some(name) = take_ident(rest, true) {
                        return Some((name.to_owned(), kind, true));
                    }
                }
            }
            None
        }
        "shell" => {
            if let Some(rest) = trimmed.strip_prefix("function ") {
                if let Some(name) = take_ident(rest.trim_start(), true) {
                    return Some((name.to_owned(), "function", true));
                }
            }
            if let Some((left, right)) = trimmed.split_once("()") {
                let name = left.trim();
                let right = right.trim();
                if !name.is_empty()
                    && take_ident(name, true) == Some(name)
                    && (right.is_empty() || right.starts_with('{'))
                {
                    return Some((name.to_owned(), "function", true));
                }
            }
            None
        }
        "zig" => {
            let rest = trimmed.strip_prefix("pub ").unwrap_or(trimmed).trim_start();
            let rest = rest
                .strip_prefix("export ")
                .or_else(|| rest.strip_prefix("inline "))
                .or_else(|| rest.strip_prefix("extern "))
                .unwrap_or(rest)
                .trim_start();
            if let Some(after) = rest.strip_prefix("fn ") {
                if let Some(name) = take_ident(after, false) {
                    return Some((name.to_owned(), "function", true));
                }
            }
            if let Some(after) = rest.strip_prefix("const ") {
                if let Some(name) = take_ident(after, false) {
                    if rest.contains("struct") {
                        return Some((name.to_owned(), "struct", true));
                    }
                    if rest.contains("enum") {
                        return Some((name.to_owned(), "enum", true));
                    }
                    if rest.contains("union") {
                        return Some((name.to_owned(), "union", true));
                    }
                }
            }
            if let Some(after) = rest.strip_prefix("test ") {
                let label = after.trim_end_matches('{').trim();
                if !label.is_empty() {
                    return Some((format!("test:{label}"), "function", false));
                }
            }
            None
        }
        "wgsl" => {
            let mut rest = trimmed;
            while rest.starts_with('@') {
                if let Some(sp) = rest.find(char::is_whitespace) {
                    rest = rest[sp..].trim_start();
                } else {
                    return None;
                }
            }
            if let Some(after) = rest.strip_prefix("fn ") {
                if let Some(name) = take_ident(after, false) {
                    return Some((name.to_owned(), "function", true));
                }
            }
            if let Some(after) = rest.strip_prefix("struct ") {
                if let Some(name) = take_ident(after, false) {
                    return Some((name.to_owned(), "struct", true));
                }
            }
            // GLSL/HLSL function signature: `<ret> <name>(...)`
            if let Some(paren) = rest.find('(') {
                let before = rest[..paren].trim();
                let words: Vec<&str> = before.split_whitespace().collect();
                if words.len() >= 2 {
                    let candidate = *words.last().unwrap();
                    if !matches!(candidate, "if" | "for" | "while" | "switch" | "return")
                        && take_ident(candidate, false) == Some(candidate)
                    {
                        return Some((candidate.to_owned(), "function", false));
                    }
                }
            }
            None
        }
        "css" => {
            if !trimmed.contains('{') || trimmed.starts_with('}') {
                return None;
            }
            let head = trimmed.split('{').next().unwrap_or("").trim();
            if head.is_empty() || head.len() > 160 {
                return None;
            }
            let kind = if head.starts_with("@media")
                || head.starts_with("@keyframes")
                || head.starts_with("@supports")
                || head.starts_with("@layer")
            {
                "section"
            } else if head.starts_with("@mixin") || head.starts_with("@function") {
                "function"
            } else {
                "rule"
            };
            Some((head.to_owned(), kind, head.starts_with('@')))
        }
        _ => {
            // Generic C-brace fallback for broken AST files (.ts/.js/.rs/.go/.java/.cs/.c/.cpp)
            let mut rest = trimmed;
            for prefix in [
                "export default ",
                "export ",
                "pub(crate) ",
                "pub(super) ",
                "pub ",
                "async ",
                "public ",
                "private ",
                "protected ",
                "static ",
                "const ",
                "unsafe ",
            ] {
                if let Some(next) = rest.strip_prefix(prefix) {
                    rest = next.trim_start();
                }
            }
            for (kw, kind) in [
                ("function ", "function"),
                ("fn ", "function"),
                ("func ", "function"),
                ("def ", "function"),
                ("class ", "class"),
                ("struct ", "struct"),
                ("interface ", "interface"),
                ("trait ", "trait"),
                ("enum ", "enum"),
                ("impl ", "impl"),
                ("mod ", "module"),
            ] {
                if let Some(after) = rest.strip_prefix(kw) {
                    if let Some(name) = take_ident(after, false) {
                        return Some((name.to_owned(), kind, true));
                    }
                }
            }
            None
        }
    }
}

fn find_brace_block_end(clean_lines: &[String], lines: &[LineMeta<'_>], start: usize) -> (usize, bool) {
    let mut depth = 0i32;
    let mut opened = false;
    let max_lookahead = (start + 4).min(clean_lines.len());
    for i in start..clean_lines.len() {
        for b in clean_lines[i].bytes() {
            if b == b'{' {
                depth += 1;
                opened = true;
            } else if b == b'}' {
                depth -= 1;
                if opened && depth <= 0 {
                    return (i, true);
                }
            }
        }
        if !opened && i + 1 >= max_lookahead {
            // Indent-based fallback when no opening brace appeared (e.g. Python broken AST or one-liner).
            let base_indent = lines[start].indent;
            let mut end = start;
            for j in (start + 1)..lines.len() {
                if lines[j].text.trim().is_empty() {
                    continue;
                }
                if lines[j].indent > base_indent {
                    end = j;
                } else {
                    break;
                }
            }
            return (end, false);
        }
    }
    // Unclosed brace block: clamp conservatively to last line with yellow confidence.
    (lines.len().saturating_sub(1).max(start), false)
}

fn extract_brace_family(lines: &[LineMeta<'_>], family: &str) -> Vec<GeoSymbol> {
    let clean = strip_code_lines(lines, family);
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut i = 0usize;
    while i < lines.len() && out.len() < MAX_GEO_SYMBOLS {
        let line_depth = depth;
        if line_depth == 0 || family == "css" || family == "powershell" {
            if let Some((name, kind, strong_kw)) = match_brace_decl(&clean[i], family) {
                let (end_idx, balanced) = find_brace_block_end(&clean, lines, i);
                let (comment_start_line, comment_start_offset) = leading_comment(lines, i, family);
                let confidence = if strong_kw && balanced {
                    "geo_green"
                } else {
                    "geo_yellow"
                };
                out.push(GeoSymbol {
                    symbol: Symbol {
                        name: name.clone(),
                        qualified_name: name,
                        kind: kind.to_owned(),
                        start_line: (i + 1) as u32,
                        end_line: (end_idx + 1) as u32,
                        start_offset: lines[i].start_utf16,
                        end_offset: lines[end_idx].end_utf16,
                        children: Vec::new(),
                        comment_start_line,
                        comment_start_offset,
                        shared_declaration: None,
                        list_member: None,
                    },
                    confidence,
                });
                // Advance past top-level block unless it's a container (class/struct/impl/section)
                if balanced && !matches!(kind, "class" | "struct" | "impl" | "section") {
                    i = end_idx + 1;
                    depth = 0;
                    continue;
                }
            }
        }
        for b in clean[i].bytes() {
            if b == b'{' {
                depth += 1;
            } else if b == b'}' {
                depth = (depth - 1).max(0);
            }
        }
        i += 1;
    }
    out
}

fn extract_markdown(lines: &[LineMeta<'_>]) -> Vec<GeoSymbol> {
    let mut headings: Vec<(usize, usize, String)> = Vec::new();
    let mut in_fence = false;
    for (idx, meta) in lines.iter().enumerate() {
        let trimmed = meta.text.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let level = trimmed.bytes().take_while(|b| *b == b'#').count();
        if (1..=6).contains(&level) {
            let rest = &trimmed[level..];
            if rest.starts_with(' ') || rest.starts_with('\t') {
                let title = rest.trim().trim_end_matches('#').trim();
                if !title.is_empty() && headings.len() < MAX_GEO_SYMBOLS {
                    headings.push((idx, level, title.to_owned()));
                }
            }
        }
    }
    let mut last_line = lines.len().saturating_sub(1);
    while last_line > 0 && lines[last_line].text.trim().is_empty() {
        last_line -= 1;
    }
    let mut out = Vec::with_capacity(headings.len());
    for pos in 0..headings.len() {
        let (start_idx, level, ref title) = headings[pos];
        let end_idx = headings[(pos + 1)..]
            .iter()
            .find(|(_, next_level, _)| *next_level <= level)
            .map(|(next_idx, _, _)| next_idx.saturating_sub(1))
            .unwrap_or(last_line)
            .max(start_idx);
        out.push(GeoSymbol {
            symbol: Symbol {
                name: title.clone(),
                qualified_name: title.clone(),
                kind: format!("h{level}"),
                start_line: (start_idx + 1) as u32,
                end_line: (end_idx + 1) as u32,
                start_offset: lines[start_idx].start_utf16,
                end_offset: lines[end_idx].end_utf16,
                children: Vec::new(),
                comment_start_line: None,
                comment_start_offset: None,
                shared_declaration: None,
                list_member: None,
            },
            confidence: "geo_green",
        });
    }
    out
}

fn extract_toml(lines: &[LineMeta<'_>]) -> Vec<GeoSymbol> {
    let mut sections: Vec<(usize, String, &'static str)> = Vec::new();
    for (idx, meta) in lines.iter().enumerate() {
        let trimmed = meta.text.trim();
        if trimmed.starts_with("[[") {
            if let Some(close) = trimmed[2..].find("]]") {
                let name = trimmed[2..(2 + close)].trim();
                if !name.is_empty() && sections.len() < MAX_GEO_SYMBOLS {
                    sections.push((idx, name.to_owned(), "array_table"));
                }
            }
        } else if trimmed.starts_with('[') {
            if let Some(close) = trimmed[1..].find(']') {
                let name = trimmed[1..(1 + close)].trim();
                if !name.is_empty() && sections.len() < MAX_GEO_SYMBOLS {
                    sections.push((idx, name.to_owned(), "table"));
                }
            }
        }
    }
    let last_line = lines.len().saturating_sub(1);
    let mut out = Vec::with_capacity(sections.len());
    for pos in 0..sections.len() {
        let (start_idx, ref name, kind) = sections[pos];
        let mut end_idx = sections
            .get(pos + 1)
            .map(|(next_idx, _, _)| next_idx.saturating_sub(1))
            .unwrap_or(last_line);
        while end_idx > start_idx && lines[end_idx].text.trim().is_empty() {
            end_idx -= 1;
        }
        let (comment_start_line, comment_start_offset) = leading_comment(lines, start_idx, "toml");
        out.push(GeoSymbol {
            symbol: Symbol {
                name: name.clone(),
                qualified_name: name.clone(),
                kind: kind.to_owned(),
                start_line: (start_idx + 1) as u32,
                end_line: (end_idx + 1) as u32,
                start_offset: lines[start_idx].start_utf16,
                end_offset: lines[end_idx].end_utf16,
                children: Vec::new(),
                comment_start_line,
                comment_start_offset,
                shared_declaration: None,
                list_member: None,
            },
            confidence: "geo_green",
        });
    }
    out
}

fn extract_yaml(lines: &[LineMeta<'_>]) -> Vec<GeoSymbol> {
    let mut keys: Vec<(usize, String)> = Vec::new();
    for (idx, meta) in lines.iter().enumerate() {
        if meta.indent != 0 {
            continue;
        }
        let trimmed = meta.text.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with("---")
            || trimmed.starts_with("...")
            || trimmed.starts_with('-')
        {
            continue;
        }
        if let Some((raw_key, _)) = trimmed.split_once(':') {
            let key = raw_key.trim().trim_matches(['"', '\'']);
            if !key.is_empty() && key.len() <= 128 && keys.len() < MAX_GEO_SYMBOLS {
                keys.push((idx, key.to_owned()));
            }
        }
    }
    let last_line = lines.len().saturating_sub(1);
    let mut out = Vec::with_capacity(keys.len());
    for pos in 0..keys.len() {
        let (start_idx, ref name) = keys[pos];
        let mut end_idx = keys
            .get(pos + 1)
            .map(|(next_idx, _)| next_idx.saturating_sub(1))
            .unwrap_or(last_line);
        while end_idx > start_idx && lines[end_idx].text.trim().is_empty() {
            end_idx -= 1;
        }
        let (comment_start_line, comment_start_offset) = leading_comment(lines, start_idx, "yaml");
        out.push(GeoSymbol {
            symbol: Symbol {
                name: name.clone(),
                qualified_name: name.clone(),
                kind: "key".to_owned(),
                start_line: (start_idx + 1) as u32,
                end_line: (end_idx + 1) as u32,
                start_offset: lines[start_idx].start_utf16,
                end_offset: lines[end_idx].end_utf16,
                children: Vec::new(),
                comment_start_line,
                comment_start_offset,
                shared_declaration: None,
                list_member: None,
            },
            confidence: "geo_green",
        });
    }
    out
}

fn extract_json(lines: &[LineMeta<'_>]) -> Vec<GeoSymbol> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut idx = 0usize;
    while idx < lines.len() && out.len() < MAX_GEO_SYMBOLS {
        let raw = lines[idx].text;
        let trimmed = raw.trim();
        let line_depth = depth;
        if line_depth == 1 && trimmed.starts_with('"') {
            if let Some(close_q) = trimmed[1..].find('"') {
                let key = &trimmed[1..(1 + close_q)];
                let after = trimmed[(2 + close_q)..].trim_start();
                if after.starts_with(':') && !key.is_empty() {
                    let mut end_idx = idx;
                    let mut local_depth = 0i32;
                    let mut started_nested = false;
                    for j in idx..lines.len() {
                        let mut in_str = false;
                        let bytes = lines[j].text.as_bytes();
                        let mut k = 0;
                        while k < bytes.len() {
                            let b = bytes[k];
                            if in_str {
                                if b == b'\\' {
                                    k += 2;
                                    continue;
                                }
                                if b == b'"' {
                                    in_str = false;
                                }
                                k += 1;
                                continue;
                            }
                            if b == b'"' {
                                in_str = true;
                            } else if b == b'{' || b == b'[' {
                                local_depth += 1;
                                started_nested = true;
                            } else if b == b'}' || b == b']' {
                                if local_depth > 0 {
                                    local_depth -= 1;
                                }
                            }
                            k += 1;
                        }
                        end_idx = j;
                        if !started_nested || local_depth == 0 {
                            break;
                        }
                    }
                    out.push(GeoSymbol {
                        symbol: Symbol {
                            name: key.to_owned(),
                            qualified_name: key.to_owned(),
                            kind: "property".to_owned(),
                            start_line: (idx + 1) as u32,
                            end_line: (end_idx + 1) as u32,
                            start_offset: lines[idx].start_utf16,
                            end_offset: lines[end_idx].end_utf16,
                            children: Vec::new(),
                            comment_start_line: None,
                            comment_start_offset: None,
                            shared_declaration: None,
                            list_member: None,
                        },
                        confidence: "geo_green",
                    });
                    if end_idx > idx {
                        idx = end_idx + 1;
                        continue;
                    }
                }
            }
        }
        let mut in_str = false;
        let bytes = raw.as_bytes();
        let mut k = 0;
        while k < bytes.len() {
            let b = bytes[k];
            if in_str {
                if b == b'\\' {
                    k += 2;
                    continue;
                }
                if b == b'"' {
                    in_str = false;
                }
                k += 1;
                continue;
            }
            if b == b'"' {
                in_str = true;
            } else if b == b'{' || b == b'[' {
                depth += 1;
            } else if b == b'}' || b == b']' {
                depth = (depth - 1).max(0);
            }
            k += 1;
        }
        idx += 1;
    }
    out
}

fn extract_sql(lines: &[LineMeta<'_>]) -> Vec<GeoSymbol> {
    let clean = strip_code_lines(lines, "sql");
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < lines.len() && out.len() < MAX_GEO_SYMBOLS {
        let trimmed = clean[i].trim();
        let upper = trimmed.to_ascii_uppercase();
        if upper.starts_with("CREATE ") {
            let tokens: Vec<&str> = trimmed.split_whitespace().collect();
            let mut pos = 1;
            while pos < tokens.len()
                && matches!(
                    tokens[pos].to_ascii_uppercase().as_str(),
                    "OR" | "REPLACE" | "TEMP" | "TEMPORARY" | "UNIQUE" | "MATERIALIZED"
                )
            {
                pos += 1;
            }
            if pos < tokens.len() {
                let kind_word = tokens[pos].to_ascii_uppercase();
                let kind = match kind_word.as_str() {
                    "TABLE" => Some("table"),
                    "VIEW" => Some("view"),
                    "FUNCTION" => Some("function"),
                    "PROCEDURE" => Some("function"),
                    "TRIGGER" => Some("trigger"),
                    "INDEX" => Some("index"),
                    _ => None,
                };
                if let Some(kind) = kind {
                    pos += 1;
                    while pos < tokens.len()
                        && matches!(
                            tokens[pos].to_ascii_uppercase().as_str(),
                            "IF" | "NOT" | "EXISTS"
                        )
                    {
                        pos += 1;
                    }
                    if let Some(raw_name) = tokens.get(pos) {
                        let name = raw_name
                            .split('(')
                            .next()
                            .unwrap_or(raw_name)
                            .trim_matches(['"', '`', '[', ']', ';']);
                        if !name.is_empty() {
                            let mut end_idx = i;
                            let mut closed = false;
                            for j in i..clean.len() {
                                end_idx = j;
                                if clean[j].contains(';') {
                                    closed = true;
                                    break;
                                }
                            }
                            let (comment_start_line, comment_start_offset) =
                                leading_comment(lines, i, "sql");
                            out.push(GeoSymbol {
                                symbol: Symbol {
                                    name: name.to_owned(),
                                    qualified_name: name.to_owned(),
                                    kind: kind.to_owned(),
                                    start_line: (i + 1) as u32,
                                    end_line: (end_idx + 1) as u32,
                                    start_offset: lines[i].start_utf16,
                                    end_offset: lines[end_idx].end_utf16,
                                    children: Vec::new(),
                                    comment_start_line,
                                    comment_start_offset,
                                    shared_declaration: None,
                                    list_member: None,
                                },
                                confidence: if closed { "geo_green" } else { "geo_yellow" },
                            });
                            i = end_idx + 1;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    out
}

/// Extract geometric outline symbols with per-symbol confidence (`geo_green` / `geo_yellow`).
/// Works for non-grammar languages (`detect_geo_lang`) and as a C-brace/indent fallback
/// when Tree-sitter fails on severely broken source files.
pub fn extract(path: &str, text: &str) -> Vec<GeoSymbol> {
    let lines = line_table(text);
    if lines.is_empty() {
        return Vec::new();
    }
    match detect_geo_lang(path) {
        Some("markdown") => extract_markdown(&lines),
        Some("toml") => extract_toml(&lines),
        Some("yaml") => extract_yaml(&lines),
        Some("json") => extract_json(&lines),
        Some("sql") => extract_sql(&lines),
        Some(family) => extract_brace_family(&lines, family),
        None => extract_brace_family(&lines, "fallback"),
    }
}

/// Convenience helper returning plain `Symbol` trees and aggregate confidence.
pub fn extract_symbols(path: &str, text: &str) -> (Vec<Symbol>, &'static str) {
    let geo = extract(path, text);
    let confidence = if geo.is_empty() || geo.iter().all(|g| g.confidence == "geo_green") {
        "geo_green"
    } else {
        "geo_yellow"
    };
    (geo.into_iter().map(|g| g.symbol).collect(), confidence)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_powershell_and_shell_functions_ignoring_comments_and_strings() {
        let ps = "# Deploy helper\nfunction Deploy-Service {\n  $msg = \"fake } brace\"\n  Write-Host $msg\n}\nclass Runner {\n  [void] Run() {}\n}\n";
        let syms = extract("deploy.ps1", ps);
        assert_eq!(syms.len(), 2);
        assert_eq!(syms[0].symbol.name, "Deploy-Service");
        assert_eq!(syms[0].symbol.comment_start_line, Some(1));
        assert_eq!(syms[0].symbol.start_line, 2);
        assert_eq!(syms[0].symbol.end_line, 5);
        assert_eq!(syms[0].confidence, "geo_green");
        assert_eq!(syms[1].symbol.name, "Runner");
        assert_eq!(syms[1].symbol.kind, "class");

        let sh = "#!/usr/bin/env bash\n# build step\nbuild_all() {\n  echo \"not } end\"\n}\nfunction clean-up {\n  rm -rf tmp\n}\n";
        let sh_syms = extract("build.sh", sh);
        assert_eq!(sh_syms.len(), 2);
        assert_eq!(sh_syms[0].symbol.name, "build_all");
        assert_eq!(sh_syms[0].symbol.comment_start_line, Some(2));
        assert_eq!(sh_syms[0].symbol.start_line, 3);
        assert_eq!(sh_syms[0].symbol.end_line, 5);
        assert_eq!(sh_syms[1].symbol.name, "clean-up");
    }

    #[test]
    fn extracts_zig_wgsl_css_and_sql() {
        let zig = "pub fn add(a: i32, b: i32) i32 {\n    return a + b;\n}\npub const Vec2 = struct {\n    x: f32,\n};\n";
        let z = extract("math.zig", zig);
        assert_eq!(z.iter().map(|g| g.symbol.name.as_str()).collect::<Vec<_>>(), vec!["add", "Vec2"]);
        assert_eq!(z[1].symbol.kind, "struct");

        let wgsl = "struct Uniforms {\n  mvp: mat4x4<f32>,\n};\n@vertex\nfn vs_main() -> @builtin(position) vec4<f32> {\n  return vec4<f32>(0.0);\n}\n";
        let w = extract("shader.wgsl", wgsl);
        assert_eq!(w.iter().map(|g| g.symbol.name.as_str()).collect::<Vec<_>>(), vec!["Uniforms", "vs_main"]);

        let css = ".card {\n  color: red;\n}\n@media (max-width: 600px) {\n  .card { color: blue; }\n}\n";
        let c = extract("style.css", css);
        assert!(c.iter().any(|g| g.symbol.name == ".card" && g.symbol.kind == "rule"));
        assert!(c.iter().any(|g| g.symbol.name == "@media (max-width: 600px)" && g.symbol.kind == "section"));

        let sql = "-- users table\nCREATE TABLE IF NOT EXISTS users (\n  id INT PRIMARY KEY\n);\nCREATE OR REPLACE VIEW active_users AS SELECT * FROM users;\n";
        let s = extract("schema.sql", sql);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].symbol.name, "users");
        assert_eq!(s[0].symbol.comment_start_line, Some(1));
        assert_eq!(s[1].symbol.name, "active_users");
        assert_eq!(s[1].symbol.kind, "view");
    }

    #[test]
    fn extracts_markdown_toml_yaml_and_json_with_unicode_utf16_offsets() {
        let md = "# 标题🧭\n正文\n```rust\n# fake heading\n```\n## 子节\n内容\n";
        let m = extract("README.md", md);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].symbol.name, "标题🧭");
        assert_eq!(m[0].symbol.start_line, 1);
        assert_eq!(m[0].symbol.end_line, 7);
        assert_eq!(m[1].symbol.name, "子节");
        assert_eq!(m[1].symbol.start_line, 6);
        // Verify UTF-16 byte_span matches exact substring
        let (s, e) = m[1].symbol.byte_span(md, false);
        assert!(md[s..e].starts_with("## 子节"));

        let toml = "# pkg\n[package]\nname = \"demo\"\n\n[[bin]]\nname = \"cli\"\n";
        let t = extract("Cargo.toml", toml);
        assert_eq!(t.iter().map(|g| g.symbol.name.as_str()).collect::<Vec<_>>(), vec!["package", "bin"]);
        assert_eq!(t[0].symbol.comment_start_line, Some(1));

        let yaml = "name: ci\njobs:\n  build:\n    runs-on: ubuntu-latest\n";
        let y = extract("ci.yml", yaml);
        assert_eq!(y.iter().map(|g| g.symbol.name.as_str()).collect::<Vec<_>>(), vec!["name", "jobs"]);

        let json = "{\n  \"name\": \"demo\",\n  \"scripts\": {\n    \"test\": \"node\"\n  }\n}\n";
        let j = extract("package.json", json);
        assert_eq!(j.iter().map(|g| g.symbol.name.as_str()).collect::<Vec<_>>(), vec!["name", "scripts"]);
        assert_eq!(j[1].symbol.start_line, 3);
        assert_eq!(j[1].symbol.end_line, 5);
    }

    #[test]
    fn malformed_unclosed_blocks_never_panic_and_mark_geo_yellow() {
        let broken = "function broken() {\n  if (x) {\n    return 1;\n";
        let syms = extract("broken.ps1", broken);
        assert_eq!(syms.len(), 1);
        assert_eq!(syms[0].confidence, "geo_yellow");
        assert_eq!(syms[0].symbol.start_line, 1);
        assert!(syms[0].symbol.end_line >= syms[0].symbol.start_line);
    }
}
