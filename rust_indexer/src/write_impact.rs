//! Fast, bounded post-write impact feedback for edit commits.
//!
//! Computes three lightweight signals under a hard 80 ms wall-clock budget:
//! 1. Exported symbol removals / renames / signature changes and their external callers.
//! 2. Affected test files (changed tests, Rust `#[test]` near edits, same-stem tests,
//!    and tests importing/mentioning changed stems or symbols).
//! 3. Concise, runnable `verify:` command hints, with a 30 s session-level LRU cooldown
//!    that suppresses repeated test reminders while always emitting export-change alerts.

use crate::candidates;
use crate::collect::FileSyntax;
use crate::lang;
use crate::read_v2::normalize;
use crate::symbol::Symbol;
use crate::trigram::Literals;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const IMPACT_BUDGET_MS: u64 = 80;
const MAX_CHANGED_EXPORTS: usize = 3;
const MAX_CALLERS_PER_EXPORT: usize = 3;
const MAX_AFFECTED_TESTS: usize = 3;
const MAX_SCAN_FILES: usize = 500;
const MAX_FILE_BYTES: usize = 256 * 1024;
const RUST_TEST_NEAR_LINES: u32 = 25;
const COOLDOWN_MAX_ENTRIES: usize = 512;
const COOLDOWN_TTL_SECS: u64 = 30;

pub struct ChangedFile<'a> {
    pub rel_path: &'a str,
    pub before: &'a str,
    pub after: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CooldownKey {
    canonical_root: String,
    changed_paths: Vec<String>,
    tests: Vec<String>,
}

struct CooldownEntry {
    emitted_at: Instant,
    last_touch: u64,
}

#[derive(Default)]
struct CooldownCache {
    entries: HashMap<CooldownKey, CooldownEntry>,
    clock: u64,
}

impl CooldownCache {
    fn check_and_record(&mut self, key: CooldownKey, now: Instant) -> bool {
        let ttl = Duration::from_secs(COOLDOWN_TTL_SECS);
        if let Some(entry) = self.entries.get_mut(&key) {
            if now.saturating_duration_since(entry.emitted_at) < ttl {
                self.clock = self.clock.wrapping_add(1);
                entry.last_touch = self.clock;
                return false;
            }
        }
        if self.entries.len() >= COOLDOWN_MAX_ENTRIES && !self.entries.contains_key(&key) {
            self.entries
                .retain(|_, v| now.saturating_duration_since(v.emitted_at) < ttl);
            if self.entries.len() >= COOLDOWN_MAX_ENTRIES {
                if let Some(oldest_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, v)| v.last_touch)
                    .map(|(k, _)| k.clone())
                {
                    self.entries.remove(&oldest_key);
                }
            }
        }
        self.clock = self.clock.wrapping_add(1);
        self.entries.insert(
            key,
            CooldownEntry {
                emitted_at: now,
                last_touch: self.clock,
            },
        );
        true
    }
}

static COOLDOWN: OnceLock<Mutex<CooldownCache>> = OnceLock::new();

fn cooldown_lock() -> &'static Mutex<CooldownCache> {
    COOLDOWN.get_or_init(|| Mutex::new(CooldownCache::default()))
}

#[cfg(test)]
pub fn clear_cooldown() {
    let mut cache = cooldown_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.entries.clear();
    cache.clock = 0;
}

fn should_emit_tests(key: CooldownKey, now: Instant) -> bool {
    let mut cache = cooldown_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.check_and_record(key, now)
}

#[inline]
fn expired(deadline: Instant) -> bool {
    Instant::now() >= deadline
}

fn normalize_rel_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    normalized
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
}

fn path_key(path: &str) -> String {
    if cfg!(windows) {
        path.to_ascii_lowercase()
    } else {
        path.to_string()
    }
}

fn parent_dir(rel: &str) -> &str {
    match rel.rsplit_once('/') {
        Some((dir, _)) => dir,
        None => "",
    }
}

fn file_name_of(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

fn is_generic_stem(stem: &str) -> bool {
    matches!(
        stem,
        "index"
            | "mod"
            | "lib"
            | "main"
            | "__init__"
            | "init"
            | "types"
            | "utils"
            | "util"
            | "common"
            | "helpers"
            | "config"
            | "constants"
    )
}

fn normalize_stem(stem: &str) -> String {
    stem.to_ascii_lowercase().replace('-', "_")
}

fn source_stem(rel: &str) -> Option<String> {
    let file = file_name_of(rel);
    let raw = match file.rfind('.') {
        Some(idx) if idx > 0 => &file[..idx],
        _ => file,
    };
    let lower = raw.to_ascii_lowercase();
    if is_generic_stem(&lower) {
        let dir = parent_dir(rel);
        let dir_name = file_name_of(dir);
        let dir_lower = dir_name.to_ascii_lowercase();
        if !dir_name.is_empty()
            && !matches!(
                dir_lower.as_str(),
                "src" | "lib" | "pkg" | "app" | "internal" | "tests" | "test"
            )
        {
            return Some(dir_name.to_string());
        }
        return None;
    }
    if raw.len() < 2 {
        return None;
    }
    Some(raw.to_string())
}

fn is_test_file(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    let mut parts = lower.rsplit('/');
    let file_name = parts.next().unwrap_or("");
    if parts.any(|dir| matches!(dir, "tests" | "test" | "__tests__" | "scripts-ng")) {
        return true;
    }
    if file_name.contains(".test.") || file_name.contains(".spec.") {
        return true;
    }
    if file_name.ends_with("_test.rs")
        || file_name.ends_with("_test.py")
        || file_name.ends_with("_test.go")
    {
        return true;
    }
    file_name.starts_with("test_") && file_name.ends_with(".py")
}

fn test_file_stem(rel: &str) -> Option<String> {
    let file = file_name_of(rel);
    let lower = file.to_ascii_lowercase();
    let raw = if let Some(idx) = lower.find(".test.") {
        &file[..idx]
    } else if let Some(idx) = lower.find(".spec.") {
        &file[..idx]
    } else if lower.ends_with("_test.rs")
        || lower.ends_with("_test.py")
        || lower.ends_with("_test.go")
    {
        let dot = file.rfind('.').unwrap_or(file.len());
        file[..dot].strip_suffix("_test").unwrap_or(&file[..dot])
    } else if lower.starts_with("test_") && lower.ends_with(".py") {
        let dot = file.rfind('.').unwrap_or(file.len());
        &file[5..dot]
    } else {
        match file.rfind('.') {
            Some(idx) if idx > 0 => &file[..idx],
            _ => file,
        }
    };
    if raw.is_empty() {
        None
    } else {
        Some(normalize_stem(raw))
    }
}

fn is_c_header(rel: &str) -> bool {
    let ext = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(ext.as_str(), "h" | "hpp" | "hh" | "hxx")
}

struct ChangedExport {
    rel_path: String,
    name: String,
    removed: bool,
    callers: Vec<String>,
}

struct ExportEntry {
    name: String,
    signature: String,
}

struct RustTouchedTest {
    rel_path: String,
    qualified_name: String,
    distance: u32,
}

fn line_starts(src: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, b) in src.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn line_at<'a>(src: &'a str, starts: &[usize], one_based: u32) -> &'a str {
    let idx = one_based.saturating_sub(1) as usize;
    let Some(&start) = starts.get(idx) else {
        return "";
    };
    let end = starts
        .get(idx + 1)
        .map(|&n| n.saturating_sub(1))
        .unwrap_or(src.len());
    src.get(start..end).unwrap_or("")
}

fn collapse_ws(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(256));
    let mut in_ws = false;
    for ch in text.trim().chars() {
        if ch.is_whitespace() {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    out
}

fn extract_js_explicit_exports(src: &str) -> (HashSet<String>, Vec<ExportEntry>) {
    let mut names = HashSet::new();
    let mut cjs_entries = Vec::new();
    for line in src.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("export") {
            let rest = rest.trim_start();
            if let Some(after_brace) = rest.strip_prefix('{') {
                if let Some((inside, _)) = after_brace.split_once('}') {
                    for part in inside.split(',') {
                        let ident = part
                            .split_whitespace()
                            .next()
                            .unwrap_or("")
                            .trim();
                        if is_valid_ident(ident) {
                            names.insert(ident.to_string());
                        }
                    }
                }
            }
        } else if let Some(rest) = trimmed
            .strip_prefix("module.exports")
            .or_else(|| trimmed.strip_prefix("exports"))
        {
            if let Some(after_dot) = rest.strip_prefix('.') {
                let ident: String = after_dot
                    .chars()
                    .take_while(|&c| is_ident_char(c))
                    .collect();
                if is_valid_ident(&ident) {
                    names.insert(ident.clone());
                    cjs_entries.push(ExportEntry {
                        name: ident,
                        signature: collapse_ws(trimmed),
                    });
                }
            } else if let Some(after_eq) = rest.trim_start().strip_prefix('=') {
                let rhs = after_eq.trim_start();
                if let Some(after_brace) = rhs.strip_prefix('{') {
                    if let Some((inside, _)) = after_brace.split_once('}') {
                        for part in inside.split(',') {
                            let key = part
                                .split(':')
                                .next()
                                .unwrap_or("")
                                .trim();
                            if is_valid_ident(key) {
                                names.insert(key.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    (names, cjs_entries)
}

fn is_valid_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_alphabetic() || c == '_' || c == '$' => chars.all(is_ident_char),
        _ => false,
    }
}

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn is_exported_symbol(
    rel: &str,
    lang: &str,
    sym: &Symbol,
    src: &str,
    starts: &[usize],
    js_explicit: &HashSet<String>,
) -> bool {
    let line = line_at(src, starts, sym.start_line).trim_start();
    match lang {
        "javascript" | "typescript" | "tsx" => {
            if line.starts_with("export ")
                || line.starts_with("export\t")
                || line.starts_with("module.exports")
                || line.starts_with("exports.")
                || js_explicit.contains(&sym.name)
            {
                return true;
            }
            let (start_byte, _) = sym.byte_span(src, false);
            let prefix_start = floor_char_boundary(src, start_byte);
            let prefix_end = floor_char_boundary(src, start_byte.saturating_add(32));
            let prefix = src
                .get(prefix_start..prefix_end)
                .unwrap_or("")
                .trim_start();
            prefix.starts_with("export ")
                || prefix.starts_with("export\t")
                || prefix.starts_with("export\n")
        }
        "rust" => line.starts_with("pub ") || line.starts_with("pub("),
        "go" => sym.name.chars().next().is_some_and(|c| c.is_uppercase()),
        "python" => {
            matches!(sym.kind.as_str(), "function" | "class") && !sym.name.starts_with('_')
        }
        "java" | "c_sharp" => {
            let head = line.split(['{', '(']).next().unwrap_or(line);
            head.starts_with("public ") || head.contains(" public ")
        }
        "c" | "cpp" => {
            is_c_header(rel) && !line.starts_with("static ") && !line.contains(" static ")
        }
        "lua" => matches!(sym.kind.as_str(), "function" | "method") && !line.starts_with("local "),
        _ => false,
    }
}

fn extract_signature(lang: &str, sym: &Symbol, src: &str, starts: &[usize]) -> String {
    let line_idx = sym.start_line.saturating_sub(1) as usize;
    let Some(&line_start) = starts.get(line_idx) else {
        return String::new();
    };
    let (_, sym_end) = sym.byte_span(src, false);
    let end_limit = floor_char_boundary(src, sym_end.min(line_start.saturating_add(512)));
    let slice = src.get(line_start..end_limit).unwrap_or("");

    if matches!(sym.kind.as_str(), "function" | "method") {
        let mut paren_depth: i32 = 0;
        let mut bracket_depth: i32 = 0;
        let mut brace_depth: i32 = 0;
        let mut in_string: Option<u8> = None;
        let mut escaped = false;
        let bytes = slice.as_bytes();
        let mut cut = slice.len();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = in_string {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == q {
                    in_string = None;
                }
                i += 1;
                continue;
            }
            match b {
                b'"' | b'\'' | b'`' => in_string = Some(b),
                b'(' => paren_depth += 1,
                b')' => paren_depth = (paren_depth - 1).max(0),
                b'[' => bracket_depth += 1,
                b']' => bracket_depth = (bracket_depth - 1).max(0),
                b'{' => {
                    if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 && lang != "python"
                    {
                        cut = i;
                        break;
                    }
                    brace_depth += 1;
                }
                b'}' => brace_depth = (brace_depth - 1).max(0),
                b';' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                    cut = i;
                    break;
                }
                b':' if lang == "python"
                    && paren_depth == 0
                    && bracket_depth == 0
                    && brace_depth == 0 =>
                {
                    let rest = slice[i + 1..].trim_start_matches([' ', '\t']);
                    if rest.is_empty()
                        || rest.starts_with('\n')
                        || rest.starts_with('#')
                        || !rest.starts_with('=')
                    {
                        cut = i;
                        break;
                    }
                }
                b'=' if matches!(lang, "javascript" | "typescript" | "tsx")
                    && paren_depth == 0
                    && bracket_depth == 0
                    && brace_depth == 0
                    && bytes.get(i + 1) == Some(&b'>') =>
                {
                    cut = i;
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        return collapse_ws(&slice[..cut]);
    }

    let first_line = line_at(src, starts, sym.start_line);
    let trimmed = if matches!(
        sym.kind.as_str(),
        "class" | "struct" | "enum" | "interface" | "trait"
    ) {
        first_line.split('{').next().unwrap_or(first_line)
    } else {
        first_line
    };
    collapse_ws(trimmed)
}

fn extract_exports(rel: &str, src: &str, lang: &str, symbols: &[Symbol]) -> Vec<ExportEntry> {
    let starts = line_starts(src);
    let (js_explicit, cjs_entries) = if matches!(lang, "javascript" | "typescript" | "tsx") {
        extract_js_explicit_exports(src)
    } else {
        (HashSet::new(), Vec::new())
    };
    let mut out = Vec::new();
    let mut seen_names = HashSet::new();

    for sym in symbols {
        if !is_exported_symbol(rel, lang, sym, src, &starts, &js_explicit) {
            continue;
        }
        let sig = extract_signature(lang, sym, src, &starts);
        seen_names.insert(sym.name.clone());
        out.push(ExportEntry {
            name: sym.name.clone(),
            signature: sig,
        });
        if matches!(lang, "java" | "c_sharp") {
            for child in &sym.children {
                if is_exported_symbol(rel, lang, child, src, &starts, &js_explicit) {
                    let child_sig = extract_signature(lang, child, src, &starts);
                    seen_names.insert(child.name.clone());
                    out.push(ExportEntry {
                        name: child.name.clone(),
                        signature: child_sig,
                    });
                }
            }
        }
    }

    for entry in cjs_entries {
        if !seen_names.contains(&entry.name) {
            seen_names.insert(entry.name.clone());
            out.push(entry);
        }
    }

    out
}

fn collect_changed_exports(
    rel: &str,
    before_exports: &[ExportEntry],
    after_exports: &[ExportEntry],
    out: &mut Vec<ChangedExport>,
) {
    let mut before_order: Vec<&str> = Vec::new();
    let mut before_map: HashMap<&str, Vec<&str>> = HashMap::new();
    for entry in before_exports {
        if !before_map.contains_key(entry.name.as_str()) {
            before_order.push(entry.name.as_str());
        }
        before_map
            .entry(entry.name.as_str())
            .or_default()
            .push(entry.signature.as_str());
    }

    let mut after_map: HashMap<&str, Vec<&str>> = HashMap::new();
    for entry in after_exports {
        after_map
            .entry(entry.name.as_str())
            .or_default()
            .push(entry.signature.as_str());
    }

    for name in before_order {
        if out.len() >= MAX_CHANGED_EXPORTS {
            break;
        }
        let mut before_sigs = before_map.remove(name).unwrap_or_default();
        before_sigs.sort_unstable();
        match after_map.get(name) {
            None => {
                out.push(ChangedExport {
                    rel_path: rel.to_string(),
                    name: name.to_string(),
                    removed: true,
                    callers: Vec::new(),
                });
            }
            Some(after_raw) => {
                let mut after_sigs = after_raw.clone();
                after_sigs.sort_unstable();
                if before_sigs != after_sigs {
                    out.push(ChangedExport {
                        rel_path: rel.to_string(),
                        name: name.to_string(),
                        removed: false,
                        callers: Vec::new(),
                    });
                }
            }
        }
    }
}

fn collect_changed_symbol_names(
    before_src: &str,
    before_syms: &[Symbol],
    after_src: &str,
    after_syms: &[Symbol],
    out: &mut Vec<String>,
) {
    let mut before_bodies: HashMap<&str, &str> = HashMap::new();
    for sym in before_syms {
        let (s, e) = sym.byte_span(before_src, false);
        if let Some(text) = before_src.get(s..e) {
            before_bodies.insert(sym.name.as_str(), text);
        }
    }
    let mut after_bodies: HashMap<&str, &str> = HashMap::new();
    for sym in after_syms {
        let (s, e) = sym.byte_span(after_src, false);
        if let Some(text) = after_src.get(s..e) {
            after_bodies.insert(sym.name.as_str(), text);
        }
    }
    for (name, body) in &before_bodies {
        if name.len() >= 3 && after_bodies.get(name) != Some(body) {
            out.push((*name).to_string());
        }
    }
    for (name, _) in &after_bodies {
        if name.len() >= 3 && !before_bodies.contains_key(name) {
            out.push((*name).to_string());
        }
    }
}

fn changed_line_range(before: &str, after: &str) -> (u32, u32) {
    let b_lines: Vec<&str> = before.lines().collect();
    let a_lines: Vec<&str> = after.lines().collect();
    if a_lines.is_empty() {
        return (1, 1);
    }
    let min_len = b_lines.len().min(a_lines.len());
    let mut prefix = 0usize;
    while prefix < min_len && b_lines[prefix] == a_lines[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < (min_len - prefix)
        && b_lines[b_lines.len() - 1 - suffix] == a_lines[a_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let start = (prefix + 1).min(a_lines.len()) as u32;
    let end = a_lines
        .len()
        .saturating_sub(suffix)
        .max(prefix + 1)
        .min(a_lines.len()) as u32;
    (start, end)
}

fn has_rust_test_attr(sym: &Symbol, src: &str, starts: &[usize]) -> bool {
    let (decl_start, _) = sym.byte_span(src, false);
    let fn_line_idx = sym.start_line.saturating_sub(1) as usize;
    let fn_line_start = starts.get(fn_line_idx).copied().unwrap_or(src.len());
    if decl_start < fn_line_start {
        if let Some(attr_slice) = src.get(decl_start..fn_line_start) {
            if is_rust_test_attr_text(attr_slice) {
                return true;
            }
        }
    }
    let check_from = sym.start_line.saturating_sub(4).max(1);
    for line_no in check_from..sym.start_line {
        let line = line_at(src, starts, line_no).trim();
        if is_rust_test_attr_text(line) {
            return true;
        }
    }
    false
}

fn is_rust_test_attr_text(text: &str) -> bool {
    text.contains("#[test]")
        || text.contains("::test]")
        || text.contains("::test(")
        || text.contains("#[test(")
}

fn find_nearest_rust_test(
    rel: &str,
    before: &str,
    after: &str,
    after_syms: &[Symbol],
) -> Option<RustTouchedTest> {
    let (change_start, change_end) = changed_line_range(before, after);
    let starts = line_starts(after);
    let mut best: Option<RustTouchedTest> = None;
    let mut stack: Vec<&Symbol> = after_syms.iter().collect();

    while let Some(sym) = stack.pop() {
        stack.extend(sym.children.iter());
        if sym.kind != "function" {
            continue;
        }
        if !has_rust_test_attr(sym, after, &starts) {
            continue;
        }
        let dist = if sym.end_line < change_start {
            change_start.saturating_sub(sym.end_line)
        } else if sym.start_line > change_end {
            sym.start_line.saturating_sub(change_end)
        } else {
            0
        };
        if dist <= RUST_TEST_NEAR_LINES {
            let replace = match &best {
                None => true,
                Some(prev) => dist < prev.distance,
            };
            if replace {
                best = Some(RustTouchedTest {
                    rel_path: rel.to_string(),
                    qualified_name: sym.qualified_name.clone(),
                    distance: dist,
                });
            }
        }
    }
    best
}

#[inline]
fn is_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

fn contains_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    let mut start = 0usize;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let before_ok = haystack[..abs]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_char(c));
        let end = abs + needle.len();
        let after_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_ident_char(c));
        if before_ok && after_ok {
            return true;
        }
        let step = haystack[abs..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
        start = abs + step;
        if start >= haystack.len() {
            break;
        }
    }
    false
}

fn is_comment_line(trimmed: &str) -> bool {
    trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with("* ")
        || trimmed == "*"
        || trimmed.starts_with("# ")
        || trimmed == "#"
        || trimmed.starts_with("--")
}

fn is_import_line(trimmed: &str) -> bool {
    trimmed.starts_with("import ")
        || trimmed.starts_with("import{")
        || trimmed.starts_with("from ")
        || trimmed.starts_with("use ")
        || trimmed.starts_with("mod ")
        || trimmed.starts_with("#include")
        || trimmed.contains("require(")
        || trimmed.contains("import(")
}

fn find_word_line(text: &str, needle: &str) -> Option<usize> {
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if is_comment_line(trimmed) {
            continue;
        }
        if contains_word(line, needle) {
            return Some(idx + 1);
        }
    }
    None
}

fn score_test_mentions(
    text: &str,
    export_names: &[String],
    symbol_names: &[String],
    stem_needles: &[String],
) -> u32 {
    let mut best = 0u32;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if is_comment_line(trimmed) {
            continue;
        }
        let import = is_import_line(trimmed);
        for name in export_names {
            if contains_word(line, name) {
                best = best.max(if import { 75 } else { 65 });
                if best >= 75 {
                    return best;
                }
            }
        }
        for stem in stem_needles {
            if contains_word(line, stem) {
                best = best.max(if import { 70 } else { 40 });
            }
        }
        for sym in symbol_names {
            if contains_word(line, sym) {
                best = best.max(if import { 65 } else { 55 });
            }
        }
    }
    best
}

fn nearest_cargo_toml(rs_rel: &str, cargo_files: &[String], root: &Path) -> Option<String> {
    let mut best: Option<(&str, usize)> = None;
    for cargo in cargo_files {
        let norm = normalize_rel_path(cargo);
        let dir = parent_dir(&norm);
        let matches = if dir.is_empty() {
            true
        } else {
            rs_rel.starts_with(&format!("{dir}/"))
        };
        if matches && best.is_none_or(|(_, len)| dir.len() >= len) {
            best = Some((cargo.as_str(), dir.len()));
        }
    }
    if let Some((found, _)) = best {
        return Some(normalize_rel_path(found));
    }
    if root.join("Cargo.toml").is_file() {
        return Some("Cargo.toml".to_string());
    }
    None
}

fn rust_exact_test_path(rs_rel: &str, cargo_toml: Option<&str>, qualified: &str) -> String {
    let crate_rel = match cargo_toml.map(parent_dir) {
        Some(dir) if !dir.is_empty() => rs_rel
            .strip_prefix(&format!("{dir}/"))
            .unwrap_or(rs_rel),
        _ => rs_rel,
    };
    if let Some(after_src) = crate_rel.strip_prefix("src/") {
        let without_ext = after_src.strip_suffix(".rs").unwrap_or(after_src);
        if matches!(without_ext, "lib" | "main" | "mod") {
            return qualified.to_string();
        }
        let mod_path = without_ext
            .strip_suffix("/mod")
            .unwrap_or(without_ext)
            .replace('/', "::");
        return format!("{mod_path}::{qualified}");
    }
    qualified.to_string()
}

fn build_verify_command(
    top_test: &str,
    rust_touched: Option<&RustTouchedTest>,
    cargo_files: &[String],
    root: &Path,
    deadline: Instant,
) -> Option<String> {
    let ext = top_test.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "rs" => {
            let cargo = nearest_cargo_toml(top_test, cargo_files, root);
            if let Some(rt) = rust_touched.filter(|r| path_key(&r.rel_path) == path_key(top_test)) {
                let test_name = rust_exact_test_path(top_test, cargo.as_deref(), &rt.qualified_name);
                return Some(match cargo {
                    Some(manifest) => {
                        format!("cargo test --manifest-path {manifest} {test_name} -- --exact")
                    }
                    None => format!("cargo test {test_name} -- --exact"),
                });
            }
            let stem = file_name_of(top_test)
                .strip_suffix(".rs")
                .unwrap_or(file_name_of(top_test));
            let is_integration = top_test.starts_with("tests/") || top_test.contains("/tests/");
            Some(match (cargo, is_integration) {
                (Some(manifest), true) => {
                    format!("cargo test --manifest-path {manifest} --test {stem}")
                }
                (Some(manifest), false) => {
                    format!("cargo test --manifest-path {manifest} {stem}")
                }
                (None, true) => format!("cargo test --test {stem}"),
                (None, false) => format!("cargo test {stem}"),
            })
        }
        "mjs" | "cjs" | "js" | "jsx" => Some(format!("node --test {top_test}")),
        "ts" | "mts" | "cts" | "tsx" => {
            if !expired(deadline) {
                let pkg = root.join("package.json");
                if let Ok(meta) = std::fs::metadata(&pkg) {
                    if meta.len() <= 64 * 1024 {
                        if let Ok(text) = std::fs::read_to_string(&pkg) {
                            if text.contains("\"vitest\"") {
                                return Some(format!("npx vitest run {top_test}"));
                            }
                            if text.contains("\"jest\"") {
                                return Some(format!("npx jest {top_test}"));
                            }
                        }
                    }
                }
            }
            Some(format!("node --test {top_test}"))
        }
        "py" => Some(format!("pytest {top_test}")),
        "go" => {
            let dir = parent_dir(top_test);
            if dir.is_empty() {
                Some("go test .".to_string())
            } else {
                Some(format!("go test ./{dir}"))
            }
        }
        _ => None,
    }
}

pub fn analyze(workspace_root: &str, changed: &[ChangedFile<'_>]) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_millis(IMPACT_BUDGET_MS);
    if changed.is_empty() || workspace_root.is_empty() {
        return Vec::new();
    }
    let root_path = Path::new(workspace_root);
    if !root_path.is_dir() {
        return Vec::new();
    }

    let mut changed_paths: Vec<String> = Vec::with_capacity(changed.len());
    let mut changed_keys: HashSet<String> = HashSet::with_capacity(changed.len());
    let mut changed_dirs: HashSet<String> = HashSet::new();
    let mut changed_stems: Vec<(String, String, String)> = Vec::new(); // (raw_stem, norm_stem, dir)
    let mut changed_exports: Vec<ChangedExport> = Vec::new();
    let mut changed_symbol_names: Vec<String> = Vec::new();
    let mut test_scores: HashMap<String, u32> = HashMap::new();
    let mut rust_touched_test: Option<RustTouchedTest> = None;

    for cf in changed {
        if expired(deadline) {
            break;
        }
        let rel = normalize_rel_path(cf.rel_path);
        if rel.is_empty() {
            continue;
        }
        let dir = parent_dir(&rel).to_string();
        changed_dirs.insert(dir.clone());
        changed_keys.insert(path_key(&rel));
        changed_paths.push(rel.clone());

        if is_test_file(&rel) {
            test_scores
                .entry(rel.clone())
                .and_modify(|s| *s = (*s).max(100))
                .or_insert(100);
        }

        let Some(language) = lang::detect_lang(&rel) else {
            continue;
        };
        if let Some(stem) = source_stem(&rel) {
            let norm = normalize_stem(&stem);
            changed_stems.push((stem, norm, dir));
        }

        let before_norm = normalize(cf.before);
        let after_norm = normalize(cf.after);
        if before_norm == after_norm {
            continue;
        }

        let (before_syms, before_partial) = if before_norm.is_empty() {
            (Vec::new(), false)
        } else {
            match FileSyntax::parse(Path::new(&rel), &before_norm, language) {
                Some(syntax) => syntax.symbols(&before_norm, language),
                None => continue,
            }
        };

        if expired(deadline) {
            break;
        }

        let (after_syms, after_partial) = if after_norm.is_empty() {
            (Vec::new(), false)
        } else {
            match FileSyntax::parse(Path::new(&rel), &after_norm, language) {
                Some(syntax) => syntax.symbols(&after_norm, language),
                None => continue,
            }
        };

        if language == "rust" && !after_syms.is_empty() {
            if let Some(rt) = find_nearest_rust_test(&rel, &before_norm, &after_norm, &after_syms) {
                let score = if rt.distance == 0 { 95 } else { 85 };
                test_scores
                    .entry(rel.clone())
                    .and_modify(|s| *s = (*s).max(score))
                    .or_insert(score);
                let replace = match &rust_touched_test {
                    None => true,
                    Some(prev) => rt.distance < prev.distance,
                };
                if replace {
                    rust_touched_test = Some(rt);
                }
            }
        }

        if !before_partial && !after_partial {
            if changed_exports.len() < MAX_CHANGED_EXPORTS {
                let before_exp = extract_exports(&rel, &before_norm, language, &before_syms);
                let after_exp = extract_exports(&rel, &after_norm, language, &after_syms);
                collect_changed_exports(&rel, &before_exp, &after_exp, &mut changed_exports);
            }
            collect_changed_symbol_names(
                &before_norm,
                &before_syms,
                &after_norm,
                &after_syms,
                &mut changed_symbol_names,
            );
        }
    }

    let mut cargo_files: Vec<String> = Vec::new();
    if !expired(deadline) {
        let walked = candidates::collect(workspace_root);
        cargo_files = walked.cargo;

        let mut test_candidates: Vec<String> = Vec::new();
        let mut nearby_candidates: Vec<String> = Vec::new();
        let mut other_candidates: Vec<String> = Vec::new();

        for rel in walked.files {
            if lang::detect_lang(&rel).is_none() {
                continue;
            }
            if changed_keys.contains(&path_key(&rel)) {
                continue;
            }
            if is_test_file(&rel) {
                if let Some(t_stem) = test_file_stem(&rel) {
                    let t_dir = parent_dir(&rel);
                    for (_, src_norm, src_dir) in &changed_stems {
                        if t_stem == *src_norm {
                            let bonus = if t_dir == src_dir
                                || t_dir.ends_with("/tests")
                                || t_dir == "tests"
                                || t_dir.ends_with("/__tests__")
                            {
                                10
                            } else {
                                0
                            };
                            let score = 80 + bonus;
                            test_scores
                                .entry(rel.clone())
                                .and_modify(|s| *s = (*s).max(score))
                                .or_insert(score);
                        }
                    }
                }
                test_candidates.push(rel);
            } else if changed_dirs.contains(parent_dir(&rel)) {
                nearby_candidates.push(rel);
            } else {
                other_candidates.push(rel);
            }
        }

        // Prepare deduplicated needles for caller & test-mention scans.
        let export_names: Vec<String> = changed_exports.iter().map(|e| e.name.clone()).collect();
        let export_filter = if export_names.is_empty() {
            None
        } else {
            Literals::new(export_names.iter().map(String::as_str), false)
        };

        let mut stem_needles: Vec<String> = Vec::new();
        let mut seen_needles: HashSet<String> = HashSet::new();
        for (raw, _, _) in &changed_stems {
            if raw.len() >= 3 && seen_needles.insert(raw.clone()) {
                stem_needles.push(raw.clone());
            }
        }
        changed_symbol_names.sort();
        changed_symbol_names.dedup();
        changed_symbol_names.truncate(8);

        let all_test_needles: Vec<&str> = export_names
            .iter()
            .chain(changed_symbol_names.iter())
            .chain(stem_needles.iter())
            .map(String::as_str)
            .collect();
        let test_filter = if all_test_needles.is_empty() {
            None
        } else {
            Literals::new(all_test_needles.iter().copied(), false)
        };

        let scan_iter = test_candidates
            .iter()
            .map(|p| (p, true))
            .chain(nearby_candidates.iter().map(|p| (p, false)))
            .chain(other_candidates.iter().map(|p| (p, false)));

        let mut scanned = 0usize;
        for (cand_rel, is_test) in scan_iter {
            if scanned >= MAX_SCAN_FILES || expired(deadline) {
                break;
            }
            let need_callers = changed_exports
                .iter()
                .any(|e| e.callers.len() < MAX_CALLERS_PER_EXPORT);
            let need_test_match = is_test
                && !all_test_needles.is_empty()
                && test_scores.get(cand_rel).copied().unwrap_or(0) < 75;

            if !need_callers && !need_test_match {
                if !need_callers && !is_test {
                    break;
                }
                continue;
            }

            scanned += 1;
            let abs = root_path.join(cand_rel);
            let Ok(meta) = std::fs::metadata(&abs) else {
                continue;
            };
            if !meta.is_file() || meta.len() as usize > MAX_FILE_BYTES {
                continue;
            }
            let Ok(bytes) = std::fs::read(&abs) else {
                continue;
            };
            if bytes.len() > MAX_FILE_BYTES || bytes.contains(&0) {
                continue;
            }

            let callers_pass = need_callers
                && export_filter
                    .as_ref()
                    .is_none_or(|f| f.candidate_bytes(&bytes, None));
            let test_pass = need_test_match
                && test_filter
                    .as_ref()
                    .is_none_or(|f| f.candidate_bytes(&bytes, None));
            if !callers_pass && !test_pass {
                continue;
            }

            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };

            if callers_pass {
                for exp in &mut changed_exports {
                    if exp.callers.len() >= MAX_CALLERS_PER_EXPORT {
                        continue;
                    }
                    if let Some(line_no) = find_word_line(text, &exp.name) {
                        exp.callers.push(format!("{cand_rel}:{line_no}"));
                    }
                }
            }

            if test_pass {
                let score =
                    score_test_mentions(text, &export_names, &changed_symbol_names, &stem_needles);
                if score > 0 {
                    test_scores
                        .entry(cand_rel.clone())
                        .and_modify(|s| *s = (*s).max(score))
                        .or_insert(score);
                }
            }
        }
    }

    let mut notes = Vec::new();

    for exp in &changed_exports {
        if !exp.callers.is_empty() {
            notes.push(format!(
                "impact: export changed {}#{} -> {}",
                exp.rel_path,
                exp.name,
                exp.callers.join(", ")
            ));
        } else if exp.removed {
            notes.push(format!(
                "impact: export changed {}#{} (removed)",
                exp.rel_path, exp.name
            ));
        } else {
            notes.push(format!(
                "impact: export changed {}#{} (signature changed)",
                exp.rel_path, exp.name
            ));
        }
    }

    if !test_scores.is_empty() {
        let mut ranked: Vec<(String, u32)> = test_scores.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(MAX_AFFECTED_TESTS);
        let affected_tests: Vec<String> = ranked.into_iter().map(|(p, _)| p).collect();

        let canonical_root = std::fs::canonicalize(root_path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| workspace_root.to_string());
        changed_paths.sort();
        changed_paths.dedup();
        let mut sorted_tests = affected_tests.clone();
        sorted_tests.sort();

        let key = CooldownKey {
            canonical_root,
            changed_paths,
            tests: sorted_tests,
        };

        if should_emit_tests(key, Instant::now()) {
            notes.push(format!("affected tests: {}", affected_tests.join(", ")));
            if let Some(top_test) = affected_tests.first() {
                if let Some(cmd) = build_verify_command(
                    top_test,
                    rust_touched_test.as_ref(),
                    &cargo_files,
                    root_path,
                    deadline,
                ) {
                    notes.push(format!("verify: {cmd}"));
                }
            }
        }
    }

    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static FIXTURE_SEQ: AtomicUsize = AtomicUsize::new(0);

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let seq = FIXTURE_SEQ.fetch_add(1, Ordering::Relaxed);
            let base = std::env::var_os("CARGO_TARGET_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("target"));
            let root = base
                .join("write-impact-test")
                .join(format!("{name}-{}-{seq}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            Self { root }
        }

        fn file(&self, rel: &str, content: &str) {
            let path = self.root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, content).unwrap();
        }

        fn root_str(&self) -> String {
            self.root.to_string_lossy().into_owned()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn exported_signature_change_detects_external_callers() {
        let fx = Fixture::new("export-sig-change");
        let before = "export function computeTax(amount: number): number {\n  return amount * 0.1;\n}\n";
        let after = "export function computeTax(amount: number, rate: number): number {\n  return amount * rate;\n}\n";
        fx.file("src/tax.ts", after);
        fx.file(
            "src/checkout.ts",
            "import { computeTax } from './tax';\nexport function total(x: number) {\n  return x + computeTax(x);\n}\n",
        );
        fx.file(
            "src/invoice.ts",
            "// comment mentioning computeTax should be ignored\nconst v = computeTax(42);\n",
        );
        fx.file(
            "src/unrelated.ts",
            "export function computeTaxHelper() { return 0; }\n",
        );

        let notes = analyze(
            &fx.root_str(),
            &[ChangedFile {
                rel_path: "src/tax.ts",
                before,
                after,
            }],
        );

        let impact = notes
            .iter()
            .find(|n| n.starts_with("impact: export changed src/tax.ts#computeTax -> "))
            .unwrap_or_else(|| panic!("expected export impact note, got: {notes:?}"));
        assert!(impact.contains("src/checkout.ts:1"), "impact={impact}");
        assert!(impact.contains("src/invoice.ts:2"), "impact={impact}");
        assert!(
            !impact.contains("src/unrelated.ts"),
            "word-boundary check must reject prefix-only identifier: {impact}"
        );
    }

    #[test]
    fn removed_or_renamed_export_detects_callers_across_languages() {
        let fx = Fixture::new("renamed-export");
        let before = "pub fn legacy_parse(input: &str) -> usize {\n    input.len()\n}\n";
        let after = "pub fn modern_parse(input: &str) -> usize {\n    input.len()\n}\n";
        fx.file("src/parser.rs", after);
        fx.file(
            "src/consumer.rs",
            "fn run(s: &str) -> usize {\n    crate::parser::legacy_parse(s)\n}\n",
        );

        let notes = analyze(
            &fx.root_str(),
            &[ChangedFile {
                rel_path: "src/parser.rs",
                before,
                after,
            }],
        );
        assert!(
            notes.iter().any(|n| {
                n == "impact: export changed src/parser.rs#legacy_parse -> src/consumer.rs:2"
            }),
            "expected renamed Rust pub export caller alert, got: {notes:?}"
        );
    }

    #[test]
    fn body_only_edit_does_not_emit_export_change() {
        let fx = Fixture::new("body-only");
        let before = "export function greet(name: string): string {\n  return 'hi ' + name;\n}\n";
        let after = "export function greet(name: string): string {\n  return 'hello ' + name;\n}\n";
        fx.file("src/greet.ts", after);
        fx.file("src/app.ts", "import { greet } from './greet';\ngreet('a');\n");

        let notes = analyze(
            &fx.root_str(),
            &[ChangedFile {
                rel_path: "src/greet.ts",
                before,
                after,
            }],
        );
        assert!(
            !notes.iter().any(|n| n.starts_with("impact: export changed")),
            "body-only edit should not emit export change: {notes:?}"
        );
    }

    #[test]
    fn discovers_same_stem_and_importing_tests_and_emits_verify_hint() {
        let fx = Fixture::new("test-discovery");
        let before = "export function parseLedger(raw) {\n  return raw.split('\\n');\n}\n";
        let after = "export function parseLedger(raw) {\n  return raw.trim().split('\\n');\n}\n";
        fx.file("src/ledger.mjs", after);
        fx.file(
            "tests/ledger.test.mjs",
            "import test from 'node:test';\ntest('ok', () => {});\n",
        );
        fx.file(
            "tests/integration.test.mjs",
            "import { parseLedger } from '../src/ledger.mjs';\nparseLedger('a');\n",
        );
        fx.file(
            "tests/unrelated.test.mjs",
            "import test from 'node:test';\ntest('other', () => {});\n",
        );

        let notes = analyze(
            &fx.root_str(),
            &[ChangedFile {
                rel_path: "src/ledger.mjs",
                before,
                after,
            }],
        );

        let affected = notes
            .iter()
            .find(|n| n.starts_with("affected tests: "))
            .unwrap_or_else(|| panic!("expected affected tests note, got: {notes:?}"));
        assert!(
            affected.contains("tests/ledger.test.mjs"),
            "same-stem test missing: {affected}"
        );
        assert!(
            affected.contains("tests/integration.test.mjs"),
            "importing test missing: {affected}"
        );
        assert!(
            !affected.contains("tests/unrelated.test.mjs"),
            "unrelated test should not match: {affected}"
        );

        let verify = notes
            .iter()
            .find(|n| n.starts_with("verify: "))
            .unwrap_or_else(|| panic!("expected verify note, got: {notes:?}"));
        assert_eq!(verify, "verify: node --test tests/ledger.test.mjs");
    }

    #[test]
    fn rust_touched_test_emits_exact_cargo_verify_hint() {
        let fx = Fixture::new("rust-test-hint");
        fx.file("Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n");
        let before = "pub fn add(a: i32, b: i32) -> i32 { a + b }\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn adds_positive() {\n        assert_eq!(add(1, 2), 3);\n    }\n}\n";
        let after = "pub fn add(a: i32, b: i32) -> i32 { a + b }\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn adds_positive() {\n        assert_eq!(add(2, 2), 4);\n    }\n}\n";
        fx.file("src/math.rs", after);

        let notes = analyze(
            &fx.root_str(),
            &[ChangedFile {
                rel_path: "src/math.rs",
                before,
                after,
            }],
        );

        assert!(
            notes
                .iter()
                .any(|n| n == "affected tests: src/math.rs"),
            "expected src/math.rs in affected tests, got: {notes:?}"
        );
        assert!(
            notes.iter().any(|n| {
                n == "verify: cargo test --manifest-path Cargo.toml math::tests::adds_positive -- --exact"
            }),
            "expected exact cargo test verify hint, got: {notes:?}"
        );
    }

    #[test]
    fn python_test_emits_pytest_hint() {
        let fx = Fixture::new("python-pytest");
        let before = "def normalize_price(v):\n    return round(v, 2)\n";
        let after = "def normalize_price(v, digits=2):\n    return round(v, digits)\n";
        fx.file("pkg/pricing.py", after);
        fx.file(
            "tests/test_pricing.py",
            "from pkg.pricing import normalize_price\n\ndef test_round():\n    assert normalize_price(1.234) == 1.23\n",
        );

        let notes = analyze(
            &fx.root_str(),
            &[ChangedFile {
                rel_path: "pkg/pricing.py",
                before,
                after,
            }],
        );

        assert!(
            notes
                .iter()
                .any(|n| n.starts_with("impact: export changed pkg/pricing.py#normalize_price -> tests/test_pricing.py:1")),
            "expected python export impact, got: {notes:?}"
        );
        assert!(
            notes.iter().any(|n| n == "verify: pytest tests/test_pricing.py"),
            "expected pytest verify hint, got: {notes:?}"
        );
    }

    #[test]
    fn cooldown_suppresses_duplicate_test_hint_but_keeps_export_alerts() {
        let fx = Fixture::new("cooldown");
        let before = "export function formatId(id: string): string {\n  return id;\n}\n";
        let after = "export function formatId(id: string, prefix: string): string {\n  return prefix + id;\n}\n";
        fx.file("src/id.ts", after);
        fx.file("src/caller.ts", "import { formatId } from './id';\nformatId('1');\n");
        fx.file("tests/id.test.js", "import test from 'node:test';\n");

        let first = analyze(
            &fx.root_str(),
            &[ChangedFile {
                rel_path: "src/id.ts",
                before,
                after,
            }],
        );
        assert!(first.iter().any(|n| n.starts_with("impact: export changed")));
        assert!(first.iter().any(|n| n.starts_with("affected tests: ")));
        assert!(first.iter().any(|n| n.starts_with("verify: ")));

        let second = analyze(
            &fx.root_str(),
            &[ChangedFile {
                rel_path: "src/id.ts",
                before,
                after,
            }],
        );
        assert!(
            second.iter().any(|n| n.starts_with("impact: export changed")),
            "export-change warning must still be emitted during cooldown: {second:?}"
        );
        assert!(
            !second.iter().any(|n| n.starts_with("affected tests: ")),
            "duplicate affected tests must be suppressed within 30s: {second:?}"
        );
        assert!(
            !second.iter().any(|n| n.starts_with("verify: ")),
            "duplicate verify hint must be suppressed within 30s: {second:?}"
        );

        clear_cooldown();
        let third = analyze(
            &fx.root_str(),
            &[ChangedFile {
                rel_path: "src/id.ts",
                before,
                after,
            }],
        );
        assert!(
            third.iter().any(|n| n.starts_with("affected tests: ")),
            "clearing cooldown must re-enable affected tests hint: {third:?}"
        );
    }

    #[test]
    fn cooldown_cache_respects_ttl_and_lru_capacity() {
        let mut cache = CooldownCache::default();
        let t0 = Instant::now();
        let key = |i: usize| CooldownKey {
            canonical_root: "/ws".to_string(),
            changed_paths: vec![format!("src/f{i}.ts")],
            tests: vec![format!("tests/f{i}.test.ts")],
        };

        assert!(cache.check_and_record(key(0), t0));
        assert!(!cache.check_and_record(key(0), t0 + Duration::from_secs(29)));
        assert!(cache.check_and_record(key(0), t0 + Duration::from_secs(30)));

        for i in 1..=(COOLDOWN_MAX_ENTRIES + 10) {
            assert!(cache.check_and_record(key(i), t0 + Duration::from_secs(30)));
        }
        assert!(cache.entries.len() <= COOLDOWN_MAX_ENTRIES);
    }

    #[test]
    fn malformed_unsupported_and_missing_root_degrade_cleanly() {
        let missing = analyze(
            "D:/definitely-does-not-exist-write-impact-root-99999",
            &[ChangedFile {
                rel_path: "src/a.ts",
                before: "export function a() {}",
                after: "export function a(x: number) {}",
            }],
        );
        assert!(missing.is_empty());

        let fx = Fixture::new("malformed-and-unsupported");
        fx.file("README.md", "# hello\n");
        fx.file("src/broken.ts", "export function ((( {\n");

        let notes = analyze(
            &fx.root_str(),
            &[
                ChangedFile {
                    rel_path: "README.md",
                    before: "# old\n",
                    after: "# hello\n",
                },
                ChangedFile {
                    rel_path: "src/broken.ts",
                    before: "export function ok() {}\n",
                    after: "export function ((( {\n",
                },
            ],
        );
        assert!(
            notes.is_empty(),
            "malformed & unsupported files should degrade cleanly without false alerts: {notes:?}"
        );
    }

    #[test]
    fn utf8_boundary_snapping_in_signature_and_export_prefix() {
        // 1. Multi-byte UTF-8 char straddling byte offset line_start + 512 in extract_signature.
        let head = "export function calc(x: number): string {\n  const s = \"";
        let pad = "a".repeat(512 - head.len() - 1);
        let before = format!("{head}{pad}中文说明\";\n  return s;\n}}\n");
        assert!(!before.is_char_boundary(512));

        let syntax = FileSyntax::parse(Path::new("src/calc.ts"), &before, "typescript").unwrap();
        let (syms, partial) = syntax.symbols(&before, "typescript");
        assert!(!partial && !syms.is_empty());
        let starts = line_starts(&before);
        let sig = extract_signature("typescript", &syms[0], &before, &starts);
        assert_eq!(sig, "export function calc(x: number): string");

        // Changing the signature while both snapshots straddle byte 512 still reports the change.
        let fx = Fixture::new("utf8-sig-boundary");
        let after_head = "export function calc(x: number, y: number): string {\n  const s = \"";
        let after_pad = "a".repeat(512 - after_head.len() - 1);
        let after = format!("{after_head}{after_pad}中文说明\";\n  return s;\n}}\n");
        assert!(!after.is_char_boundary(512));
        fx.file("src/calc.ts", &after);
        let notes = analyze(
            &fx.root_str(),
            &[ChangedFile {
                rel_path: "src/calc.ts",
                before: &before,
                after: &after,
            }],
        );
        assert!(
            notes
                .iter()
                .any(|n| n.starts_with("impact: export changed src/calc.ts#calc")),
            "expected signature change alert across UTF-8 boundary, got: {notes:?}"
        );

        // 2. Multi-byte UTF-8 char straddling start_byte + 32 in is_exported_symbol.
        let src = "export\nfunction greet(aaaaaaaa,中文: number) {}\n";
        assert!(!src.is_char_boundary(32));
        let starts = line_starts(src);
        let sym = Symbol {
            name: "greet".to_string(),
            qualified_name: "greet".to_string(),
            kind: "function".to_string(),
            start_line: 2,
            end_line: 2,
            start_offset: 0,
            end_offset: src.encode_utf16().count() as u32,
            children: Vec::new(),
            comment_start_line: None,
            comment_start_offset: None,
            shared_declaration: None,
            list_member: None,
        };
        assert!(is_exported_symbol(
            "src/greet.ts",
            "typescript",
            &sym,
            src,
            &starts,
            &HashSet::new()
        ));
    }
}
