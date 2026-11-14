//! Protocol v2 `search`: name / path / content in one method (spec §2).
//!
//! Ported semantics: fuzzy name scoring with weak-match annotation
//! (src/core.ts weakNameMatch), grouped content rendering (renderGrepItems),
//! glob includes/excludes, per-file match caps, empty-page absence notes
//! (src/absence.ts), session-write overlay (src/overlay.ts) and cursor
//! pagination over a bounded store.
//!
//! The sidecar reads the live disk for every query — there is no fff index and
//! no frecency database — so `warming` notes and `frecency` scores have no
//! source here; fuzzy content matching is a subsequence match (`c.*r.*e.*a…`)
//! with smart case, and name scores are calibrated so literal hits (>= 240)
//! separate from fuzzy coincidences (< 150), which is what weakNameMatch needs.

use crate::absence;
use crate::budget::{output_fit, text_bytes, V2Error, GREP_MAX_MATCHES_PER_FILE, PAGE_BYTES};
use crate::guard::sha256_hex;
use crate::render::{cap_lines, make_grep_item, render_find_items, render_grep_items, ContextLine, FindItem, GrepItem};
use crate::v2::CursorStore;
use globset::{GlobBuilder, GlobMatcher};
use grep_matcher::Matcher;
use rayon::prelude::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Per search mode defaults (spec §1: limit 默认 100，max 500).
const LIMIT_DEFAULT: u64 = 100;
const LIMIT_MAX: u64 = 500;
const CONTEXT_MAX: u64 = 20;
/// Fuzzy coincidence ceiling used by weakNameMatch (src/core.ts).
const WEAK_MAX_ITEMS: usize = 12;
const WEAK_SCORE_FLOOR: f64 = 150.0;
/// Single read cap for one scanned file (src/overlay.ts MAX_FILE_BYTES).
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const VCS_DIRS: &[&str] = &[".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];

// ---------------------------------------------------------------------------
// File enumeration
// ---------------------------------------------------------------------------

fn walk_entries(start: &Path) -> Vec<(PathBuf, SystemTime)> {
    let mut out = Vec::new();
    let walker = ignore::WalkBuilder::new(start)
        .hidden(false)
        .ignore(true)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .parents(true)
        .require_git(false)
        .follow_links(false)
        .filter_entry(|entry| {
            if !entry.file_type().is_some_and(|t| t.is_dir()) {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            !VCS_DIRS.contains(&name.as_ref())
        })
        .build()
        .flatten();
    for entry in walker {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|m| m.modified().map_err(ignore::Error::from)) else {
            continue;
        };
        out.push((entry.path().to_path_buf(), modified));
    }
    out
}

/// Rel path with forward slashes, relative to `root` (falls back to the full
/// path for anything outside the root).
fn rel_of(root: &Path, file: &Path) -> String {
    file.strip_prefix(root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| file.to_string_lossy().replace('\\', "/"))
}

fn path_sort_key(path: &str) -> String {
    if cfg!(windows) { path.to_lowercase() } else { path.to_string() }
}

// ---------------------------------------------------------------------------
// Glob includes/excludes (src/tools.ts globMatcher, globset semantics)
// ---------------------------------------------------------------------------

fn compile_glob(pattern: &str, exclude: bool) -> Result<(GlobMatcher, bool, bool), V2Error> {
    let basename = !pattern.contains('/');
    let matcher = GlobBuilder::new(pattern)
        .literal_separator(true)
        .case_insensitive(cfg!(windows))
        .build()
        .map_err(|e| V2Error::eparam(format!("invalid glob {pattern:?}: {e}"), "check the glob syntax (**, *, ?, {a,b})"))?;
    Ok((matcher.compile_matcher(), exclude, basename))
}

fn glob_filters(globs: &[String]) -> Result<Vec<(GlobMatcher, bool, bool)>, V2Error> {
    let mut out = Vec::new();
    for pattern in globs {
        let trimmed = pattern.trim();
        if trimmed.is_empty() { continue; }
        let (exclude, rest) = if let Some(rest) = trimmed.strip_prefix('!') { (true, rest) } else { (false, trimmed) };
        out.push(compile_glob(rest, exclude)?);
    }
    Ok(out)
}

fn glob_hits(matcher: &GlobMatcher, basename: bool, rel: &str, file: &Path, any_depth: bool) -> bool {
    if basename {
        return file.file_name().is_some_and(|name| matcher.is_match(name));
    }
    if matcher.is_match(rel) {
        return true;
    }
    // Excludes match at any depth, so the spec's own example `!vendor/**`
    // excludes `src/vendor/...` without a `**/` prefix. Includes stay anchored
    // to the root (old fff constraint behavior): `src/**/*.ts` must not pull
    // in `lib/src/...`.
    if !any_depth {
        return false;
    }
    for (index, _) in rel.match_indices('/') {
        if matcher.is_match(&rel[index + 1..]) {
            return true;
        }
    }
    false
}

fn glob_keeps(matchers: &[(GlobMatcher, bool, bool)], rel: &str, file: &Path) -> bool {
    let has_include = matchers.iter().any(|(_, exclude, _)| !exclude);
    let mut kept = !has_include;
    for (matcher, exclude, basename) in matchers {
        let hit = glob_hits(matcher, *basename, rel, file, *exclude);
        if *exclude && hit { return false; }
        if !*exclude && hit { kept = true; }
    }
    kept
}

// ---------------------------------------------------------------------------
// Fuzzy name scoring + weak match (src/core.ts)
// ---------------------------------------------------------------------------

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = haystack.chars();
    needle.chars().all(|need| chars.any(|have| have == need))
}

/// Score one relative path against the query. Literal occurrences land at
/// >= 240, exact/prefix basename at 480-610, fuzzy coincidences stay < 150 —
/// the separation weakNameMatch's floor of 150 relies on.
fn name_score(rel: &str, query: &str) -> Option<(f64, &'static str)> {
    let q = query.to_lowercase();
    let p = rel.to_lowercase();
    let base = rel.rsplit(['/', '\\']).next().unwrap_or(rel).to_lowercase();
    let base_len = base.chars().count().max(1) as f64;
    let q_len = q.chars().count() as f64;
    if base == q {
        return Some((610.0, "exact"));
    }
    if base.starts_with(&q) {
        return Some((520.0, "prefix"));
    }
    if base.contains(&q) {
        return Some((480.0, "contains"));
    }
    if p.contains(&q) {
        return Some((240.0, "path"));
    }
    if is_subsequence(&q, &base) {
        // Subsequence fuzzy is basename-only: a full-path subsequence would
        // match nearly every query somewhere and turn "empty page" (the one
        // state the absence diagnostics can explain) into weak noise.
        let score = (80.0 + 60.0 * (q_len / base_len)).min(140.0);
        return Some((score, "fuzzy"));
    }
    None
}

/// Detect the "looked in the wrong place" name result: no returned path
/// contains the query literally, at most 12 hits, all below the coincidence
/// floor (src/core.ts weakNameMatch).
fn weak_name_match(query: &str, rows: &[(String, f64)]) -> bool {
    if rows.is_empty() || rows.len() > WEAK_MAX_ITEMS {
        return false;
    }
    let lowered = query.to_lowercase();
    let terms: Vec<&str> = lowered.split_whitespace().filter(|t| !t.is_empty()).collect();
    if terms.is_empty() { return false; }
    let literal = rows.iter().any(|(path, _)| {
        let p = path.to_lowercase();
        terms.iter().all(|term| p.contains(term))
    });
    if literal { return false; }
    rows.iter().all(|(_, score)| *score < WEAK_SCORE_FLOOR)
}

const GLOB_LOOKING_PATTERN_NOTE: &str =
    "[pattern looks like a glob — use what=path for path patterns; name search only matches names fuzzily]";

// ---------------------------------------------------------------------------
// Content matching
// ---------------------------------------------------------------------------

/// The engine's smart-case rule (src/overlay.ts matchesCase): an all-lowercase
/// pattern matches case-insensitively; anything else is case-sensitive.
fn smart_case(pattern: &str) -> bool {
    pattern == pattern.to_lowercase()
}

fn escape_literal(needle: &str) -> String {
    let mut out = String::with_capacity(needle.len());
    for ch in needle.chars() {
        if "\\^$.|+()[]{}*?".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// The resolved content query. Multi-literal OR is always plain.
enum ContentQuery {
    Single { pattern: String, mode: String },
    Multi { patterns: Vec<String> },
}

impl ContentQuery {
    fn regex(&self) -> String {
        match self {
            ContentQuery::Single { pattern, mode } => match mode.as_str() {
                "regex" => pattern.clone(),
                // Fuzzy is a subsequence: tolerant, never inventing a row a
                // literal match would not also contain. Lazy `.*?` keeps the
                // reported match window minimal, so the span cap measures the
                // tightest subsequence occurrence instead of a greedy sweep
                // across the whole line.
                "fuzzy" => {
                    let mut out = String::new();
                    for ch in pattern.chars() {
                        if "\\^$.|+()[]{}*?".contains(ch) { out.push('\\'); }
                        out.push(ch);
                        out.push_str(".*?");
                    }
                    out
                }
                _ => escape_literal(pattern),
            },
            ContentQuery::Multi { patterns } => {
                patterns.iter().map(|p| escape_literal(p)).collect::<Vec<_>>().join("|")
            }
        }
    }

    /// Smart case applies to plain and fuzzy; a regex is case-sensitive unless
    /// the pattern itself carries `(?i)`.
    fn case_insensitive(&self) -> bool {
        match self {
            ContentQuery::Single { pattern, mode } => mode != "regex" && smart_case(pattern),
            ContentQuery::Multi { patterns } => patterns.iter().all(|p| smart_case(p)),
        }
    }

    fn display(&self) -> String {
        match self {
            ContentQuery::Single { pattern, .. } => pattern.clone(),
            ContentQuery::Multi { patterns } => patterns.join(" "),
        }
    }

    fn key(&self) -> String {
        match self {
            ContentQuery::Single { pattern, mode } => format!("{mode}\u{0}{pattern}"),
            ContentQuery::Multi { patterns } => format!("multi\u{0}{}", patterns.join("\u{1}")),
        }
    }
}

/// Which matching mode actually runs, and whether the request was upgraded
/// (src/tools.ts resolveGrepMode).
fn resolve_mode(requested: Option<&str>, pattern: &str, context: u64) -> Result<(String, bool), V2Error> {
    if let Some(mode) = requested {
        if !["fuzzy", "plain", "regex"].contains(&mode) {
            return Err(V2Error::eparam("mode must be fuzzy, plain or regex", "use fuzzy (default for a word), plain (literal) or regex"));
        }
        if mode == "fuzzy" && context > 0 {
            return Ok(("plain".into(), true));
        }
        return Ok((mode.to_string(), false));
    }
    if context > 0 { return Ok(("plain".into(), false)); }
    if !pattern.is_ascii() { return Ok(("plain".into(), false)); }
    Ok(("fuzzy".into(), false))
}

/// Fuzzy coincidence guard: a subsequence match may not span more than
/// `max_span` bytes within the line, and lines longer than `max_line_chars`
/// are skipped outright. Minified bundles and source maps are coincidence
/// breeding grounds — `z.*z.*q.*q…` matches almost anything inside a 10 MB
/// `sourcesContent` line, and a coincidence must not read as a hit (the same
/// philosophy as weakNameMatch). plain/regex run without a guard.
const FUZZY_MAX_LINE_CHARS: usize = 10_000;
type FuzzyGuard = Option<(usize, usize)>;

fn fuzzy_guard_for(pattern: &str) -> FuzzyGuard {
    let max_span = (pattern.chars().count() * 4).max(4);
    Some((max_span, FUZZY_MAX_LINE_CHARS))
}

/// Scan one file from disk bytes: binary/NUL files are skipped, lines are
/// LF-split with trailing CR stripped (src/overlay.ts searchOverlay rules).
fn scan_file<M: Matcher>(path: &Path, matcher: &M, before: u64, after: u64, cap: usize, guard: FuzzyGuard) -> Option<Vec<GrepItem>> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() as u64 > MAX_FILE_BYTES || bytes.contains(&0) {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    let mut items = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if items.len() >= cap { break; }
        if let Some((_, max_line_chars)) = guard {
            if line.chars().count() > max_line_chars {
                continue;
            }
        }
        let Some(m) = matcher.find(line.as_bytes()).ok().flatten() else { continue };
        if let Some((max_span, _)) = guard {
            if m.end() - m.start() > max_span {
                continue;
            }
        }
        let line_no = index as u64 + 1;
        let mut context = Vec::new();
        if before > 0 {
            let start = line_no.saturating_sub(before).max(1);
            for row in start..line_no {
                let text = lines.get((row - 1) as usize).copied().unwrap_or("");
                context.push(ContextLine { line: row, text: crate::budget::clip_line(text) });
            }
        }
        if after > 0 {
            let end = (line_no + after).min(lines.len() as u64);
            for row in line_no + 1..=end {
                let text = lines.get((row - 1) as usize).copied().unwrap_or("");
                context.push(ContextLine { line: row, text: crate::budget::clip_line(text) });
            }
        }
        let context = if context.is_empty() { None } else { Some(context) };
        items.push(make_grep_item("", line_no, m.start(), line, context));
    }
    if items.is_empty() { return None; }
    Some(items)
}

// ---------------------------------------------------------------------------
// Overlay (session writes shadow the walk)
// ---------------------------------------------------------------------------

pub struct Overlay {
    /// (rel path, absolute path), newest first by mtime.
    files: Vec<(String, PathBuf)>,
    /// Every rel path the walk must not be trusted for (written or deleted).
    shadowed: Vec<String>,
}

/// Resolve the request's overlay map (path -> sha256) against the root. A
/// listed file is authoritative for this query regardless of the walk; the
/// sha256 itself is not re-verified — the caller wrote the file this session,
/// and a later external edit still means the disk holds the newest truth.
fn overlay_from(root: &Path, map: Option<&Value>) -> Result<Overlay, V2Error> {
    let Some(map) = map else { return Ok(Overlay { files: Vec::new(), shadowed: Vec::new() }) };
    let Some(object) = map.as_object() else {
        return Err(V2Error::eparam("overlay must be an object of {path: sha256}", "pass overlay:{\"/abs/file\":\"sha256\"} or omit it"));
    };
    let mut files: Vec<(String, PathBuf, SystemTime)> = Vec::new();
    let mut shadowed = Vec::new();
    for key in object.keys() {
        let abs = PathBuf::from(key);
        let rel = rel_of(root, &abs);
        shadowed.push(rel.clone());
        if let Ok(meta) = std::fs::metadata(&abs) {
            if meta.is_file() {
                if let Ok(modified) = meta.modified() {
                    files.push((rel, abs, modified));
                }
            }
        }
    }
    // Newest first: the file just edited is the likeliest answer to "where is it".
    files.sort_by(|a, b| b.2.cmp(&a.2));
    Ok(Overlay { files: files.into_iter().map(|(rel, abs, _)| (rel, abs)).collect(), shadowed })
}

// ---------------------------------------------------------------------------
// Request parsing
// ---------------------------------------------------------------------------

pub struct SearchRequest {
    pub what: String,
    pub root: PathBuf,
    pub rel: Option<String>,
    pub globs: Vec<String>,
    pub query: Option<String>,
    pub patterns: Option<Vec<String>>,
    pub mode: Option<String>,
    pub before: u64,
    pub after: u64,
    pub output_mode: String,
    pub limit: u64,
    pub cursor: Option<String>,
    pub overlay: Option<Value>,
}

fn clamp_u64(value: Option<&Value>, fallback: u64, min: u64, max: u64, label: &str) -> Result<u64, V2Error> {
    match value {
        None | Some(Value::Null) => Ok(fallback),
        Some(Value::Number(n)) => {
            let v = n.as_f64().unwrap_or(fallback as f64);
            if !v.is_finite() {
                return Err(V2Error::eparam(format!("{label} must be a number"), "check the parameter value"));
            }
            Ok((v.trunc() as u64).clamp(min, max))
        }
        Some(_) => Err(V2Error::eparam(format!("{label} must be a number"), "check the parameter value")),
    }
}

pub fn parse_request(req: &Value) -> Result<SearchRequest, V2Error> {
    let what = req.get("what").and_then(Value::as_str).unwrap_or("").to_string();
    if !["name", "path", "content"].contains(&what.as_str()) {
        return Err(V2Error::eparam("what must be name, path or content", "name: fuzzy filenames; path: glob patterns; content: line search"));
    }
    let root = req
        .get("root")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| V2Error::eparam("root is required (absolute workspace path)", "pass the resolved workspace root"))?
        .to_string();
    let root_path = PathBuf::from(root.trim());
    if !root_path.is_dir() {
        return Err(V2Error::eio(format!("root not found or not a directory: {}", root.trim()), "pass an existing directory"));
    }
    let rel = req.get("rel").and_then(Value::as_str).map(|s| s.trim().trim_matches(['/', '\\']).to_string()).filter(|s| !s.is_empty());
    let mut globs: Vec<String> = req
        .get("globs")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
        .unwrap_or_default();
    let pattern = req.get("pattern").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let patterns: Vec<String> = req
        .get("patterns")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).filter(|s| !s.trim().is_empty()).map(|s| s.trim().to_string()).collect())
        .unwrap_or_default();
    // what=path takes its glob in `pattern` and/or `globs`; name/content need
    // pattern or patterns.
    let query;
    if what == "path" {
        if !pattern.is_empty() && !patterns.is_empty() {
            return Err(V2Error::eparam("provide either pattern or patterns, not both", "drop one of them"));
        }
        if !pattern.is_empty() {
            globs.push(pattern.clone());
        }
        query = None;
    } else {
        match (pattern.is_empty(), patterns.is_empty()) {
            (false, false) => return Err(V2Error::eparam("provide either pattern or patterns, not both", "drop one of them")),
            (false, true) => query = Some(pattern),
            (true, false) if patterns.len() == 1 => {
                return Err(V2Error::eparam("patterns requires at least 2 literals (use pattern for a single one)", "move the single literal to pattern"));
            }
            (true, false) if patterns.len() > 16 => {
                return Err(V2Error::eparam("patterns accepts at most 16 patterns", "narrow the list"));
            }
            (true, false) => query = None,
            (true, true) => {
                return Err(V2Error::eparam("pattern is required (or patterns with 2-16 literals)", "pass pattern or patterns"));
            }
        }
        if query.is_none() && patterns.is_empty() {
            return Err(V2Error::eparam("pattern is required (or patterns with 2-16 literals)", "pass pattern or patterns"));
        }
    }
    let mode = req.get("mode").and_then(Value::as_str).map(String::from).filter(|s| !s.is_empty());
    if mode.is_some() && !patterns.is_empty() && what != "path" {
        return Err(V2Error::eparam("patterns is already literal; drop mode", "remove mode when using patterns"));
    }
    let before = clamp_u64(req.get("before"), 0, 0, CONTEXT_MAX, "before")?;
    let after = clamp_u64(req.get("after"), 0, 0, CONTEXT_MAX, "after")?;
    let output_mode = req.get("outputMode").and_then(Value::as_str).unwrap_or("content").to_string();
    if !["content", "files_with_matches", "count", "summary"].contains(&output_mode.as_str()) {
        return Err(V2Error::eparam("outputMode must be content, files_with_matches, count or summary", "pick one of the four"));
    }
    if output_mode != "content" && (before > 0 || after > 0) {
        return Err(V2Error::eparam(format!("{output_mode} returns no lines; drop before and after"), "remove the context arguments"));
    }
    let limit = clamp_u64(req.get("limit"), LIMIT_DEFAULT, 1, LIMIT_MAX, "limit")?;
    let cursor = req.get("cursor").and_then(Value::as_str).map(String::from).filter(|s| !s.is_empty());
    if cursor.is_some() && output_mode != "content" {
        return Err(V2Error::eparam(format!("{output_mode} answers the whole tree; drop cursor"), "remove cursor"));
    }
    Ok(SearchRequest {
        what,
        root: root_path,
        rel,
        globs,
        query,
        patterns: if patterns.is_empty() { None } else { Some(patterns) },
        mode,
        before,
        after,
        output_mode,
        limit,
        cursor,
        overlay: req.get("overlay").filter(|v| !v.is_null()).cloned(),
    })
}

fn start_dir(root: &Path, rel: &Option<String>) -> PathBuf {
    match rel {
        Some(sub) => {
            let joined = root.join(sub.replace('/', std::path::MAIN_SEPARATOR_STR));
            if joined.is_dir() { joined } else { root.to_path_buf() }
        }
        None => root.to_path_buf(),
    }
}

/// Hash of everything that decides a page: a changed key invalidates cursors.
fn cursor_key(req: &SearchRequest, query_key: &str) -> String {
    let identity = json!([
        req.root.to_string_lossy(), req.rel, req.globs, query_key, req.before, req.after,
        req.output_mode, req.limit, req.what,
    ]);
    sha256_hex(serde_json::to_string(&identity).unwrap().as_bytes())
}

// ---------------------------------------------------------------------------
// Tree scan (walk + overlay, one pass)
// ---------------------------------------------------------------------------

struct FullScan {
    /// Walk hits in (path, line) order, overlay files excluded (they are
    /// shadowed); paths still empty — filled per consumer.
    walk_items: Vec<GrepItem>,
    /// Overlay files scanned live, in overlay (newest-first) order.
    live_items: Vec<GrepItem>,
    live_hits: usize,
    /// Per-file counts over the whole scanned tree (walk files + live files).
    counts: Vec<(String, u64)>,
    total_matched: u64,
    capped_files: Vec<String>,
}

fn scan_tree<M: Matcher + Sync>(
    root: &Path,
    files: &[(PathBuf, SystemTime)],
    matchers: &[(GlobMatcher, bool, bool)],
    overlay: &Overlay,
    matcher: &M,
    before: u64,
    after: u64,
    guard: FuzzyGuard,
) -> FullScan {
    let shadow: std::collections::HashSet<&str> = overlay.shadowed.iter().map(|s| s.as_str()).collect();
    let scoped: Vec<&(PathBuf, SystemTime)> = files
        .iter()
        .filter(|(file, _)| {
            let rel = rel_of(root, file);
            glob_keeps(matchers, &rel, file) && !shadow.contains(rel.as_str())
        })
        .collect();
    let mut per_file: Vec<(String, Vec<GrepItem>)> = scoped
        .par_iter()
        .filter_map(|(file, _)| {
            let rel = rel_of(root, file);
            let items = scan_file(file, matcher, before, after, GREP_MAX_MATCHES_PER_FILE, guard)?;
            Some((rel, items))
        })
        .collect();
    // Live content of files this session wrote is authoritative for the same
    // reason content pages drop their walk hits: searched from current disk
    // bytes, ahead of everything the walk produced.
    let mut live_items: Vec<GrepItem> = Vec::new();
    let mut live_counts: Vec<(String, u64)> = Vec::new();
    for (rel, abs) in &overlay.files {
        if let Some(mut hits) = scan_file(abs, matcher, before, after, GREP_MAX_MATCHES_PER_FILE, guard) {
            let count = hits.len() as u64;
            for item in hits.iter_mut() {
                item.file = rel.clone();
            }
            live_items.append(&mut hits);
            if count > 0 { live_counts.push((rel.clone(), count)); }
        }
    }
    let mut counts: Vec<(String, u64)> = per_file
        .iter()
        .map(|(rel, hits)| (rel.clone(), hits.len() as u64))
        .collect();
    counts.extend(live_counts);
    let total_matched = counts.iter().map(|(_, c)| c).sum::<u64>();
    let capped_files: Vec<String> = per_file
        .iter()
        .filter(|(_, hits)| hits.len() >= GREP_MAX_MATCHES_PER_FILE)
        .map(|(rel, _)| rel.clone())
        .collect();
    let mut walk_items: Vec<GrepItem> = Vec::new();
    for (rel, hits) in per_file.iter_mut() {
        for item in hits.iter_mut() {
            item.file = rel.clone();
        }
        walk_items.append(hits);
    }
    walk_items.sort_by(|a, b| path_sort_key(&a.file).cmp(&path_sort_key(&b.file)).then(a.line.cmp(&b.line)));
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
    let live_hits = live_items.len();
    FullScan { walk_items, live_items, live_hits, counts, total_matched, capped_files }
}

fn item_value(item: &GrepItem) -> Value {
    let mut out = json!({ "path": item.file, "line": item.line, "col": item.col, "text": item.text });
    if let Some(context) = &item.context {
        let rows: Vec<Value> = context.iter().map(|c| json!({ "line": c.line, "text": c.text })).collect();
        out.as_object_mut().unwrap().insert("context".into(), Value::Array(rows));
    }
    out
}

fn capped_note(capped_files: &[String]) -> Option<String> {
    if capped_files.is_empty() { return None; }
    let head = capped_files.iter().take(3).map(|f| format!("\"{f}\"")).collect::<Vec<_>>().join(", ");
    let more = if capped_files.len() > 3 { format!(" and {} more file(s)", capped_files.len() - 3) } else { String::new() };
    Some(format!("{head}{more} at the {GREP_MAX_MATCHES_PER_FILE}-per-file cap — rest not paged; narrow the pattern or read the file"))
}

// ---------------------------------------------------------------------------
// Content pages
// ---------------------------------------------------------------------------

/// Content search with four output modes, cursor pagination and overlay merge.
fn search_content(
    req: &SearchRequest,
    root: &Path,
    files: &[(PathBuf, SystemTime)],
    matchers: &[(GlobMatcher, bool, bool)],
    cursors: &mut CursorStore,
) -> Result<(Value, String), V2Error> {
    let raw_query = match (&req.query, &req.patterns) {
        (Some(p), _) => ContentQuery::Single { pattern: p.clone(), mode: req.mode.clone().unwrap_or_default() },
        (_, Some(ps)) => ContentQuery::Multi { patterns: ps.clone() },
        _ => return Err(V2Error::eparam("pattern is required", "pass pattern or patterns")),
    };
    let context = req.before.max(req.after);
    let query = match raw_query {
        ContentQuery::Multi { patterns } => ContentQuery::Multi { patterns },
        ContentQuery::Single { pattern, mode } => {
            let (resolved, _) = resolve_mode(if mode.is_empty() { None } else { Some(mode.as_str()) }, &pattern, context)?;
            ContentQuery::Single { pattern, mode: resolved }
        }
    };
    let upgraded_note = matches!(query, ContentQuery::Single { mode: ref m, .. } if m == "plain")
        && req.mode.as_deref() == Some("fuzzy")
        && context > 0;
    let regex_src = query.regex();
    let matcher = grep_regex::RegexMatcherBuilder::new()
        .case_insensitive(query.case_insensitive())
        .build(&regex_src)
        .map_err(|e| V2Error::eparam(format!("regex failed to compile: {e}"), "check the pattern syntax; use mode=plain for literal text"))?;

    let overlay = overlay_from(root, req.overlay.as_ref())?;
    // Fuzzy-only coincidence guard (see FuzzyGuard): a subsequence match may
    // not span more than 4× the pattern inside its line, and very long lines
    // are skipped outright. plain/regex search long lines untouched.
    let guard = match &query {
        ContentQuery::Single { pattern, mode } if mode == "fuzzy" => fuzzy_guard_for(pattern),
        _ => None,
    };
    let scan = scan_tree(root, files, matchers, &overlay, &matcher, req.before, req.after, guard);

    if req.output_mode != "content" {
        return Ok(tally_page(req, &scan, upgraded_note));
    }

    let mut notes: Vec<String> = Vec::new();
    if upgraded_note {
        notes.push("mode=fuzzy cannot carry context lines; answered with plain".to_string());
    }

    // Live hits first (the file just edited is the likeliest answer), then the
    // walk hits in (path, line) order.
    let mut items = scan.live_items.clone();
    items.extend(scan.walk_items.iter().cloned());

    if items.is_empty() {
        if let Some(note) = absence::explain_absence(root, &query.display(), None) {
            notes.push(note);
        }
        notes.push("no matches".to_string());
        let rendered = notes.iter().map(|n| format!("[{n}]")).collect::<Vec<_>>().join("\n");
        let value = json!({ "items": [], "totalMatched": 0, "filesMatched": 0, "notes": notes });
        return Ok((value, rendered));
    }

    if let Some(note) = capped_note(&scan.capped_files) {
        notes.push(note);
    }
    if scan.live_hits > 0 {
        notes.push(format!(
            "{} hit(s) come from live content of file(s) written by this session — the index has not caught up yet",
            scan.live_hits,
        ));
    }
    let header: Vec<String> = notes.iter().map(|n| format!("[{n}]")).collect();
    let render = |slice: &[GrepItem]| render_grep_items(slice, &header);
    let text_fit = output_fit(&items, |slice| render(slice), PAGE_BYTES);
    let mut page_notes = notes.clone();
    let take = (req.limit as usize).min(items.len());
    if text_fit == 0 {
        page_notes.push(format!(
            "one hit renders {} bytes, over the {PAGE_BYTES}-byte page budget — reduce before and after context",
            text_bytes(&render(&items[..1])),
        ));
        let header: Vec<String> = page_notes.iter().map(|n| format!("[{n}]")).collect();
        let rendered = render_grep_items(&items[..1], &header);
        let value = json!({
            "items": items[..1].iter().map(item_value).collect::<Vec<_>>(),
            "totalMatched": 1,
            "filesMatched": 1,
            "notes": page_notes,
        });
        return Ok((value, rendered));
    }
    let take = take.min(text_fit);
    let shown = &items[..take];
    let rendered = render(shown);
    let files_matched = shown.iter().map(|i| i.file.as_str()).collect::<std::collections::BTreeSet<_>>().len();
    let mut value = json!({
        "items": shown.iter().map(item_value).collect::<Vec<_>>(),
        "totalMatched": shown.len(),
        "filesMatched": files_matched,
        "notes": page_notes,
    });
    let rest = &items[take..];
    if !rest.is_empty() {
        let payload = json!({ "items": rest.iter().map(item_value).collect::<Vec<_>>() });
        let cursor = cursors.put(cursor_key(req, &query.key()), payload);
        value.as_object_mut().unwrap().insert("nextCursor".into(), json!(cursor));
    }
    Ok((value, rendered))
}

/// files/count/summary: the whole-tree answer, byte-capped list, no cursor.
/// The page still states its scope, so it renders as one block and never as
/// "no matches": an empty list is a real answer here.
fn tally_page(req: &SearchRequest, scan: &FullScan, upgraded_note: bool) -> (Value, String) {
    let mut notes: Vec<String> = Vec::new();
    if upgraded_note {
        notes.push("mode=fuzzy cannot carry context lines; answered with plain".to_string());
    }
    let total_matched = scan.total_matched;
    let files_matched = scan.counts.len();
    if req.output_mode == "summary" {
        notes.push(format!("{total_matched} match(es) in {files_matched} file(s)"));
        let rendered = notes.iter().map(|n| format!("[{n}]")).collect::<Vec<_>>().join("\n");
        // Tally modes carry no items key at all: the totals are the value.
        let value = json!({ "totalMatched": total_matched, "filesMatched": files_matched, "outputMode": req.output_mode, "notes": notes });
        return (value, rendered);
    }
    let body = match req.output_mode.as_str() {
        "files_with_matches" => scan.counts.iter().map(|(f, _)| f.clone()).collect::<Vec<_>>().join("\n"),
        _ => scan.counts.iter().map(|(f, c)| format!("{c}  {f}")).collect::<Vec<_>>().join("\n"),
    };
    let footer = format!("[{total_matched} match(es) in {files_matched} file(s)]");
    let mut header: Vec<String> = notes.iter().map(|n| format!("[{n}]")).collect();
    let budget = PAGE_BYTES.saturating_sub(text_bytes(&footer) + 2 + header.iter().map(|h| text_bytes(h) + 1).sum::<usize>());
    let (kept, cut) = cap_lines(&body, budget);
    let kept_files = if kept.is_empty() { 0 } else { kept.split('\n').count() };
    if cut {
        notes.push(format!("listed {kept_files} of {files_matched} files within the {PAGE_BYTES}-byte page budget"));
        header = notes.iter().map(|n| format!("[{n}]")).collect();
    }
    let mut lines = header.clone();
    if kept.is_empty() {
        lines.push("no files matched".to_string());
    } else {
        lines.push(kept.clone());
    }
    if req.output_mode == "count" {
        lines.push(footer);
    }
    let rendered = lines.join("\n");
    // Tally modes omit the items key entirely: files carry `files`, count
    // carries `counts`, and an empty items array would read as a truthy
    // result to clients that only test presence.
    let mut value = json!({
        "totalMatched": total_matched,
        "filesMatched": files_matched,
        "outputMode": req.output_mode,
        "notes": notes,
    });
    if req.output_mode == "files_with_matches" {
        let files: Vec<&str> = kept.split('\n').filter(|l| !l.is_empty()).collect();
        value.as_object_mut().unwrap().insert("files".into(), json!(files));
    } else {
        let shown_rows: Vec<Value> = kept
            .split('\n')
            .filter(|l| !l.is_empty())
            .filter_map(|line| {
                let (count, file) = line.split_once("  ")?;
                Some(json!({ "file": file, "count": count.trim().parse::<u64>().ok()? }))
            })
            .collect();
        value.as_object_mut().unwrap().insert("counts".into(), json!(shown_rows));
    }
    (value, rendered)
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Entry point: parse, dispatch, paginate.
pub fn search(req: &Value, cursors: &mut CursorStore) -> Result<(Value, String), V2Error> {
    let req = parse_request(req)?;
    let root = req.root.clone();
    let start = start_dir(&root, &req.rel);
    let files = walk_entries(&start);
    let matchers = glob_filters(&req.globs)?;

    // Continuation: the stored page carries the remaining items and the exact
    // query key; any change answers SEARCH_STALE.
    if let Some(id) = &req.cursor {
        let query = continuation_query(&req)?;
        let key = cursor_key(&req, &query.key());
        let payload = cursors.take(id, &key)?;
        let items: Vec<GrepItem> = payload["items"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .map(|row| GrepItem {
                        file: row["path"].as_str().unwrap_or("").to_string(),
                        line: row["line"].as_u64().unwrap_or(0),
                        col: row["col"].as_u64().unwrap_or(0) as usize,
                        text: row["text"].as_str().unwrap_or("").to_string(),
                        context: row["context"].as_array().map(|rows| {
                            rows.iter()
                                .map(|c| ContextLine {
                                    line: c["line"].as_u64().unwrap_or(0),
                                    text: c["text"].as_str().unwrap_or("").to_string(),
                                })
                                .collect()
                        }),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let take = (req.limit as usize).min(items.len());
        let text_fit = output_fit(&items, |slice| render_grep_items(slice, &[]), PAGE_BYTES);
        let take = if text_fit == 0 { 1.min(items.len()) } else { take.min(text_fit) };
        let shown = &items[..take];
        let rest_len = items.len() - shown.len();
        let rendered = render_grep_items(shown, &[]);
        let mut value = json!({
            "items": shown.iter().map(item_value).collect::<Vec<_>>(),
            "totalMatched": shown.len(),
            "notes": [],
        });
        if rest_len > 0 {
            let rest_items: Vec<Value> = items[shown.len()..].iter().map(item_value).collect();
            let payload = json!({ "items": rest_items });
            let cursor = cursors.put(key, payload);
            value.as_object_mut().unwrap().insert("nextCursor".into(), json!(cursor));
        }
        return Ok((value, rendered));
    }

    match req.what.as_str() {
        "name" => search_name(&req, &root, &files),
        "path" => search_path(&req, &root, &files),
        _ => search_content(&req, &root, &files, &matchers, cursors),
    }
}

/// The content-mode cursor key needs the resolved mode, which the request does
/// not carry; recompute it exactly as the first page did.
fn continuation_query(req: &SearchRequest) -> Result<ContentQuery, V2Error> {
    if let Some(patterns) = &req.patterns {
        return Ok(ContentQuery::Multi { patterns: patterns.clone() });
    }
    let pattern = req.query.clone().unwrap_or_default();
    let context = req.before.max(req.after);
    let (mode, _) = resolve_mode(req.mode.as_deref(), &pattern, context)?;
    Ok(ContentQuery::Single { pattern, mode })
}

/// Character-overlap score for the no-subsequence fallback: the share of the
/// query's characters (as a multiset) that the basename (preferred) or the
/// full path contains. Always below the literal band and below the weak floor,
/// so a fallback page is by construction a weak-match page.
fn overlap_score(rel: &str, query: &str) -> Option<f64> {
    let q = query.to_lowercase();
    let q_len = q.chars().count();
    if q_len == 0 {
        return None;
    }
    let overlap = |hay: &str| -> usize {
        let mut hay: Vec<char> = hay.chars().collect();
        let mut matched = 0usize;
        for c in q.chars() {
            if let Some(position) = hay.iter().position(|h| *h == c) {
                matched += 1;
                hay.remove(position);
            }
        }
        matched
    };
    let base = rel.rsplit(['/', '\\']).next().unwrap_or(rel);
    let base_ratio = overlap(base) as f64 / q_len as f64;
    let path_ratio = overlap(rel) as f64 / q_len as f64;
    let score = if base_ratio > 0.0 {
        40.0 + 100.0 * base_ratio
    } else if path_ratio > 0.0 {
        20.0 + 60.0 * path_ratio
    } else {
        return None;
    };
    Some(score.min(140.0))
}

/// Weak-note text (harness parity with old ff_find's "no file name contains"
/// family). Rendered inside brackets like every other note.
fn weak_note_text(pattern: &str) -> String {
    format!("no file name contains \"{pattern}\" — fuzzy coincidences only. For file contents, symbols or config values use forge_search what=content.")
}

/// Fuzzy file-name search with weak-match annotation.
fn search_name(req: &SearchRequest, root: &Path, files: &[(PathBuf, SystemTime)]) -> Result<(Value, String), V2Error> {
    let pattern = req.query.clone().unwrap_or_default();
    let mut rows: Vec<(String, f64, &'static str)> = Vec::new();
    for (file, _) in files {
        let rel = rel_of(root, file);
        if let Some((score, kind)) = name_score(&rel, &pattern) {
            rows.push((rel, score, kind));
        }
    }
    rows.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| path_sort_key(&a.0).cmp(&path_sort_key(&b.0)))
    });
    // No subsequence match at all: fall back to a ranked character-overlap
    // coincidence list (the old fffind "scattered coincidences" page). Capped
    // at the weak window — beyond a dozen rows the ranking IS the answer, and
    // a coincidence page is weak by construction.
    let mut fallback = false;
    if rows.is_empty() {
        fallback = true;
        for (file, _) in files {
            let rel = rel_of(root, file);
            if let Some(score) = overlap_score(&rel, &pattern) {
                rows.push((rel, score, "overlap"));
            }
        }
        rows.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| path_sort_key(&a.0).cmp(&path_sort_key(&b.0)))
        });
        rows.truncate(WEAK_MAX_ITEMS.min(req.limit as usize));
    }
    let total_matched = rows.len();
    let take = (req.limit as usize).min(rows.len());
    let kept = &rows[..take];

    let mut notes: Vec<String> = Vec::new();
    let mut header: Vec<String> = Vec::new();
    let push_note = |notes: &mut Vec<String>, header: &mut Vec<String>, note: String| {
        // Absence clauses already carry their own brackets.
        if note.starts_with('[') {
            header.push(note.clone());
        } else {
            header.push(format!("[{note}]"));
        }
        notes.push(note);
    };
    if kept.is_empty() {
        if pattern.chars().any(|c| matches!(c, '*' | '?' | '[')) {
            push_note(&mut notes, &mut header, GLOB_LOOKING_PATTERN_NOTE.to_string());
        }
        let walk = absence::walk_for_name(root, &absence::literal_needle(&pattern));
        if let Some(note) = absence::explain_absence(root, &pattern, Some(&walk)) {
            push_note(&mut notes, &mut header, note);
        }
        notes.push("no files matched".to_string());
        let value = json!({ "items": [], "totalMatched": 0, "notes": notes });
        return Ok((value, header.join("\n")));
    }
    if fallback || weak_name_match(&pattern, &kept.iter().map(|(p, s, _)| (p.clone(), *s)).collect::<Vec<_>>()) {
        push_note(&mut notes, &mut header, weak_note_text(&pattern));
        // A weak page runs the absence walk too: a directory named like the
        // needle is the evidence that fixes the call (old ff_find behavior).
        let needle = absence::literal_needle(&pattern);
        if !needle.is_empty() {
            let walk = absence::walk_for_name(root, &needle);
            if let Some(note) = absence::explain_absence(root, &pattern, Some(&walk)) {
                push_note(&mut notes, &mut header, note);
            }
        }
    }
    if pattern.chars().any(|c| matches!(c, '*' | '?' | '[')) {
        push_note(&mut notes, &mut header, GLOB_LOOKING_PATTERN_NOTE.to_string());
    }
    if total_matched > kept.len() {
        push_note(&mut notes, &mut header, format!("showing {} of {total_matched} name matches", kept.len()));
    }
    let items: Vec<FindItem> = kept
        .iter()
        .map(|(path, score, kind)| FindItem {
            path: path.clone(),
            score: *score,
            frecency: 0.0,
            git: String::new(),
            match_kind: kind.to_string(),
            modified: String::new(),
        })
        .collect();
    let rendered = render_find_items(&items, &header);
    let value_items: Vec<Value> = items
        .iter()
        .map(|item| json!({ "path": item.path, "score": item.score, "match": item.match_kind }))
        .collect();
    let value = json!({ "items": value_items, "totalMatched": total_matched, "notes": notes });
    Ok((value, rendered))
}

/// Glob path listing (globset semantics, `!` excludes, newest first).
fn search_path(req: &SearchRequest, root: &Path, files: &[(PathBuf, SystemTime)]) -> Result<(Value, String), V2Error> {
    let matchers = glob_filters(&req.globs)?;
    let mut rels: Vec<(String, SystemTime)> = Vec::new();
    for (file, modified) in files {
        let rel = rel_of(root, file);
        if !glob_keeps(&matchers, &rel, file) { continue; }
        rels.push((rel, *modified));
    }
    // Old glob order: newest first, then host-equal path order.
    rels.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| path_sort_key(&a.0).cmp(&path_sort_key(&b.0))));
    let total_matched = rels.len();
    let take = (req.limit as usize).min(rels.len());
    let kept: Vec<String> = rels[..take].iter().map(|(rel, _)| rel.clone()).collect();
    let mut header: Vec<String> = Vec::new();
    if kept.is_empty() {
        let needle = req
            .globs
            .iter()
            .map(|g| absence::literal_needle(g))
            .filter(|n| !n.is_empty())
            .max_by_key(|n| n.chars().count());
        if let Some(needle) = needle {
            let walk = absence::walk_for_name(root, &needle);
            if let Some(note) = absence::explain_absence(root, &needle, Some(&walk)) {
                header.push(note);
            }
        }
        header.push("no files matched".to_string());
        let value = json!({ "items": [], "totalMatched": 0, "notes": [] });
        return Ok((value, header.join("\n")));
    }
    let rendered = crate::render::render_path_items(&kept, &header);
    let items: Vec<Value> = kept.iter().map(|path| json!({ "path": path })).collect();
    let value = json!({ "items": items, "totalMatched": total_matched, "notes": [] });
    Ok((value, rendered))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("dsh-search-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn req(root: &Path, body: Value) -> Value {
        let mut object = body.as_object().unwrap().clone();
        object.insert("root".into(), json!(root.to_string_lossy()));
        Value::Object(object)
    }

    #[test]
    fn name_search_ranks_literal_over_fuzzy_and_flags_weak_pages() {
        let root = temp_root("name");
        std::fs::write(root.join("guidance.ts"), "x").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/guidance-core.ts"), "x").unwrap();
        std::fs::write(root.join("utils.py"), "x").unwrap();
        std::fs::write(root.join("results.ts"), "x").unwrap();
        let mut cursors = CursorStore::default();
        // Literal: no weak note, exact first.
        let out = search(&req(&root, json!({ "what": "name", "pattern": "guidance" })), &mut cursors).unwrap();
        assert_eq!(out.0["items"][0]["path"], json!("guidance.ts"));
        assert_eq!(out.0["totalMatched"], json!(2));
        assert!(!out.1.contains("fuzzy coincidences"), "{}", out.1);
        // Weak: a classic typo ("utls" -> utils.py) matches only as
        // subsequence, no row contains the query literally.
        let out = search(&req(&root, json!({ "what": "name", "pattern": "utls" })), &mut cursors).unwrap();
        assert_eq!(out.0["totalMatched"], json!(1));
        assert!(out.1.contains("fuzzy coincidences only"), "{}", out.1);
        // Glob-looking pattern gets the steer even with hits.
        let out = search(&req(&root, json!({ "what": "name", "pattern": "*.ts" })), &mut cursors).unwrap();
        assert!(out.1.contains("use what=path"), "{}", out.1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn name_search_empty_page_names_what_the_disk_holds() {
        let root = temp_root("absent");
        // An empty directory: name search lists files only. The query matches
        // no name literally, so the page is the weak overlap fallback — and
        // the disk walk still names the directory as the evidence.
        std::fs::create_dir_all(root.join("genout")).unwrap();
        std::fs::write(root.join("other.rs"), "x").unwrap();
        let mut cursors = CursorStore::default();
        let out = search(&req(&root, json!({ "what": "name", "pattern": "genout" })), &mut cursors).unwrap();
        assert!(out.1.contains("is a directory"), "{}", out.1);
        assert!(out.1.contains("no file name contains"), "{}", out.1);
        assert!(out.1.contains("other.rs"), "{}", out.1);
        assert!(out.0["notes"].as_array().unwrap().iter().any(|n| n.as_str().unwrap().contains("no file name contains")));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// S01 parity: a typo query with no subsequence match anywhere still gets
    /// a ranked coincidence page (character overlap), annotated as weak.
    #[test]
    fn name_search_overlap_fallback_ranks_and_annotates_coincidences() {
        let root = temp_root("overlap");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/forge-work.ts"), "x").unwrap();
        std::fs::write(root.join("weak-worker.ts"), "x").unwrap();
        std::fs::write(root.join("unrelated.md"), "x").unwrap();
        let mut cursors = CursorStore::default();
        let out = search(&req(&root, json!({ "what": "name", "pattern": "forgewok" })), &mut cursors).unwrap();
        let items = out.0["items"].as_array().unwrap();
        assert!(!items.is_empty(), "{}", out.1);
        // Literal rows would be impossible here: nothing contains the query.
        assert!(items.iter().all(|i| i["score"].as_f64().unwrap() < 150.0));
        assert!(out.1.contains("no file name contains"), "{}", out.1);
        assert!(out.0["notes"].as_array().unwrap().iter().any(|n| n.as_str().unwrap().contains("no file name contains")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn path_search_matches_globs_with_exclusions() {
        let root = temp_root("glob");
        std::fs::create_dir_all(root.join("src/vendor")).unwrap();
        std::fs::create_dir_all(root.join("lib")).unwrap();
        let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let mut newest = time;
        for (name, age) in [("src/a.ts", 3u64), ("src/b.ts", 2), ("src/vendor/v.ts", 1), ("lib/c.ts", 0)] {
            std::fs::write(root.join(name), "x").unwrap();
            let stamp = time + std::time::Duration::from_secs(age);
            newest = stamp;
            std::fs::File::options().write(true).open(root.join(name)).unwrap().set_modified(stamp).unwrap();
        }
        let _ = newest;
        let mut cursors = CursorStore::default();
        let out = search(&req(&root, json!({ "what": "path", "globs": ["src/**/*.ts", "!vendor/**"] })), &mut cursors).unwrap();
        let paths: Vec<&str> = out.0["items"].as_array().unwrap().iter().map(|i| i["path"].as_str().unwrap()).collect();
        // Newest first (a.ts carries the largest stamp); vendor excluded.
        assert_eq!(paths, ["src/a.ts", "src/b.ts"]);
        // pattern carries the glob too.
        let out = search(&req(&root, json!({ "what": "path", "pattern": "lib/*.ts" })), &mut cursors).unwrap();
        assert_eq!(out.0["totalMatched"], json!(1));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn content_search_groups_multi_hits_and_inlines_single_ones() {
        let root = temp_root("grep");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "first\nneedle one\nneedle two\nlast\n").unwrap();
        std::fs::write(root.join("b.rs"), "needle solo\n").unwrap();
        let mut cursors = CursorStore::default();
        let out = search(&req(&root, json!({ "what": "content", "pattern": "needle", "mode": "plain" })), &mut cursors).unwrap();
        let expected = "b.rs:1: needle solo\nsrc/a.rs\n  2: needle one\n  3: needle two";
        assert_eq!(out.1, expected, "{}", out.1);
        assert_eq!(out.0["totalMatched"], json!(3));
        assert_eq!(out.0["filesMatched"], json!(2));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn content_search_regex_is_case_sensitive_by_default() {
        let root = temp_root("regex");
        std::fs::write(root.join("f.txt"), "Needle\nneedle\nNEEDLE\n").unwrap();
        let mut cursors = CursorStore::default();
        let out = search(&req(&root, json!({ "what": "content", "pattern": "needle", "mode": "regex" })), &mut cursors).unwrap();
        assert_eq!(out.0["totalMatched"], json!(1), "{}", out.1);
        // Plain with smart case: all-lowercase matches everything.
        let out = search(&req(&root, json!({ "what": "content", "pattern": "needle", "mode": "plain" })), &mut cursors).unwrap();
        assert_eq!(out.0["totalMatched"], json!(3));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn content_search_fuzzy_matches_subsequences() {
        let root = temp_root("fuzzy");
        std::fs::write(root.join("f.txt"), "createreadtool\ncreate tool\nnothing\n").unwrap();
        let mut cursors = CursorStore::default();
        let out = search(&req(&root, json!({ "what": "content", "pattern": "createtool" })), &mut cursors).unwrap();
        assert_eq!(out.0["totalMatched"], json!(2), "{}", out.1);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// S05: fuzzy subsequence matches must stay within 4× the pattern length.
    /// A 20 KB line carrying the pattern's characters scattered across filler
    /// is a coincidence, not a hit — minified bundles and source maps made the
    /// unbounded `c.*r.*e…` regex match almost anything.
    #[test]
    fn fuzzy_drops_matches_beyond_the_span_cap() {
        let root = temp_root("span");
        let pattern = "zzqq_totally_absent_token";
        // ~20 KB single line: pattern chars scattered between filler.
        let mut scattered = String::new();
        for c in pattern.chars() {
            scattered.push(c);
            scattered.push_str(" filler ");
        }
        let long_line = scattered.repeat(100);
        assert!(long_line.len() > 20_000);
        std::fs::write(root.join("huge.txt"), format!("prologue\n{long_line}\n")).unwrap();
        let mut cursors = CursorStore::default();
        let out = search(&req(&root, json!({ "what": "content", "pattern": pattern })), &mut cursors).unwrap();
        assert_eq!(out.0["totalMatched"], json!(0), "fuzzy must drop the scattered match: {}", out.1);
        assert!(out.1.contains("no matches"), "{}", out.1);
        // plain searches the same long line untouched (literal absent -> 0).
        let out = search(&req(&root, json!({ "what": "content", "pattern": pattern, "mode": "plain" })), &mut cursors).unwrap();
        assert_eq!(out.0["totalMatched"], json!(0));
        // A compact occurrence inside the span cap is still a real fuzzy hit,
        // even on the same long line.
        let compact_line = "zzqq_totally_absent_token ".repeat(30);
        std::fs::write(root.join("huge.txt"), format!("prologue\n{compact_line}\n")).unwrap();
        let out = search(&req(&root, json!({ "what": "content", "pattern": pattern })), &mut cursors).unwrap();
        assert_eq!(out.0["totalMatched"], json!(1), "{}", out.1);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// S05: fuzzy skips very long lines outright; plain and regex still search
    /// them (a literal hit on a sourcemap line is evidence, not coincidence).
    #[test]
    fn fuzzy_skips_long_lines_but_plain_still_searches_them() {
        let root = temp_root("longline");
        let needle = "compact_marker_9q";
        let long_line = format!("noise {needle} {}", "y".repeat(12_000));
        std::fs::write(root.join("map.txt"), format!("{long_line}\n")).unwrap();
        let mut cursors = CursorStore::default();
        let out = search(&req(&root, json!({ "what": "content", "pattern": needle })), &mut cursors).unwrap();
        assert_eq!(out.0["totalMatched"], json!(0), "fuzzy skips >10k-char lines: {}", out.1);
        let out = search(&req(&root, json!({ "what": "content", "pattern": needle, "mode": "plain" })), &mut cursors).unwrap();
        assert_eq!(out.0["totalMatched"], json!(1), "{}", out.1);
        let out = search(&req(&root, json!({ "what": "content", "pattern": "noise", "mode": "plain" })), &mut cursors).unwrap();
        assert_eq!(out.0["totalMatched"], json!(1), "plain still searches long lines: {}", out.1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn content_search_multi_literal_or_matches_any() {
        let root = temp_root("multi");
        std::fs::write(root.join("f.txt"), "alpha\nbeta\ngamma\n").unwrap();
        let mut cursors = CursorStore::default();
        let out = search(&req(&root, json!({ "what": "content", "patterns": ["alpha", "gamma"] })), &mut cursors).unwrap();
        assert_eq!(out.0["totalMatched"], json!(2));
        let err = search(&req(&root, json!({ "what": "content", "patterns": ["solo"] })), &mut cursors).unwrap_err();
        assert_eq!(err.code, "EPARAM");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn content_search_output_modes() {
        let root = temp_root("modes");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "hit\nhit\nhit\n").unwrap();
        std::fs::write(root.join("b.rs"), "hit\n").unwrap();
        let mut cursors = CursorStore::default();
        let out = search(&req(&root, json!({ "what": "content", "pattern": "hit", "outputMode": "files_with_matches" })), &mut cursors).unwrap();
        assert!(out.1.contains("src/a.rs"), "{}", out.1);
        assert!(out.1.contains("b.rs"), "{}", out.1);
        assert!(out.0.get("items").is_none(), "tally modes omit items: {}", out.0);
        let out = search(&req(&root, json!({ "what": "content", "pattern": "hit", "outputMode": "count" })), &mut cursors).unwrap();
        assert!(out.1.contains("3  src/a.rs"), "{}", out.1);
        assert!(out.1.contains("1  b.rs"), "{}", out.1);
        assert!(out.1.contains("[4 match(es) in 2 file(s)]"), "{}", out.1);
        assert!(out.0.get("items").is_none(), "tally modes omit items: {}", out.0);
        assert_eq!(out.0["counts"][0]["count"], json!(3));
        let out = search(&req(&root, json!({ "what": "content", "pattern": "hit", "outputMode": "summary" })), &mut cursors).unwrap();
        assert!(out.1.contains("4 match(es) in 2 file(s)"), "{}", out.1);
        assert!(out.0.get("items").is_none(), "tally modes omit items: {}", out.0);
        assert_eq!(out.0["totalMatched"], json!(4));
        // Tally modes refuse context.
        let err = search(&req(&root, json!({ "what": "content", "pattern": "hit", "outputMode": "count", "before": 2 })), &mut cursors).unwrap_err();
        assert_eq!(err.code, "EPARAM");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn content_search_context_lines_and_fuzzy_upgrade() {
        let root = temp_root("ctx");
        std::fs::write(root.join("f.txt"), "top\nneedle here\nbottom\n").unwrap();
        let mut cursors = CursorStore::default();
        let out = search(&req(&root, json!({ "what": "content", "pattern": "needle", "mode": "plain", "before": 1, "after": 1 })), &mut cursors).unwrap();
        assert!(out.1.contains("f.txt:2: needle here"), "{}", out.1);
        assert!(out.1.contains("1 | top"), "{}", out.1);
        assert!(out.1.contains("3 | bottom"), "{}", out.1);
        let item = &out.0["items"][0];
        assert_eq!(item["context"][0]["line"], json!(1));
        // fuzzy + context upgrades to plain and says so.
        let out = search(&req(&root, json!({ "what": "content", "pattern": "needle", "mode": "fuzzy", "before": 1 })), &mut cursors).unwrap();
        assert!(out.1.contains("mode=fuzzy cannot carry context lines"), "{}", out.1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn content_search_cursor_pages_the_rest_and_stales_on_change() {
        let root = temp_root("cursor");
        let body: String = (0..300).map(|i| format!("needle {i}")).collect::<Vec<_>>().join("\n");
        std::fs::write(root.join("big.txt"), &body).unwrap();
        let mut cursors = CursorStore::default();
        let first = search(&req(&root, json!({ "what": "content", "pattern": "needle", "mode": "plain", "limit": 50 })), &mut cursors).unwrap();
        let shown = first.0["items"].as_array().unwrap().len();
        assert!(shown <= 50, "{shown}");
        let cursor = first.0["nextCursor"].as_str().unwrap().to_string();
        assert!(!cursor.is_empty(), "{}", first.1);
        // Page 2: same arguments.
        let second = search(&req(&root, json!({ "what": "content", "pattern": "needle", "mode": "plain", "limit": 50, "cursor": cursor })), &mut cursors).unwrap();
        assert!(second.0["items"].as_array().unwrap().len() > 0);
        // Unknown or stale cursor: SEARCH_STALE.
        let err = search(&req(&root, json!({ "what": "content", "pattern": "other", "mode": "plain", "limit": 50, "cursor": "forge_c99999" })), &mut cursors).unwrap_err();
        assert_eq!(err.code, "ECURSOR");
        assert!(err.message.contains("SEARCH_STALE"), "{}", err.message);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn content_search_overlay_shadows_and_notes_live_hits() {
        let root = temp_root("overlay");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "brand new marker\n").unwrap();
        let mut cursors = CursorStore::default();
        let overlay = json!({ root.join("src/a.rs").to_string_lossy(): "sha" });
        let out = search(&req(&root, json!({ "what": "content", "pattern": "old line", "mode": "plain", "overlay": overlay })), &mut cursors).unwrap();
        assert_eq!(out.0["totalMatched"], json!(0), "pre-write bytes must not surface: {}", out.1);
        let overlay = json!({ root.join("src/a.rs").to_string_lossy(): "sha" });
        let out = search(&req(&root, json!({ "what": "content", "pattern": "marker", "mode": "plain", "overlay": overlay })), &mut cursors).unwrap();
        assert_eq!(out.0["totalMatched"], json!(1));
        assert!(out.1.contains("live content of file(s) written by this session"), "{}", out.1);
        // Tally mode counts the live file too.
        let overlay = json!({ root.join("src/a.rs").to_string_lossy(): "sha" });
        let out = search(&req(&root, json!({ "what": "content", "pattern": "marker", "mode": "plain", "outputMode": "count", "overlay": overlay })), &mut cursors).unwrap();
        assert_eq!(out.0["totalMatched"], json!(1), "{}", out.1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn content_search_empty_page_gets_absence_evidence() {
        let root = temp_root("empty");
        std::fs::write(root.join("Helper.py"), "nothing here\n").unwrap();
        let mut cursors = CursorStore::default();
        let out = search(&req(&root, json!({ "what": "content", "pattern": "zzz-absent", "mode": "plain" })), &mut cursors).unwrap();
        assert!(out.1.contains("no matches"), "{}", out.1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn per_file_cap_is_reported_not_hidden() {
        let root = temp_root("cap");
        let body: String = (0..GREP_MAX_MATCHES_PER_FILE + 50).map(|i| format!("needle {i}")).collect::<Vec<_>>().join("\n");
        std::fs::write(root.join("huge.txt"), &body).unwrap();
        let mut cursors = CursorStore::default();
        let out = search(&req(&root, json!({ "what": "content", "pattern": "needle", "mode": "plain", "limit": 500 })), &mut cursors).unwrap();
        assert!(out.1.contains("per-file cap"), "{}", out.1);
        assert!(out.0["notes"].as_array().unwrap().iter().any(|n| n.as_str().unwrap().contains("per-file cap")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn page_budget_limits_rendered_rows() {
        let root = temp_root("budget");
        let body: String = (0..2000).map(|i| format!("needle {} {}", i, "x".repeat(40))).collect::<Vec<_>>().join("\n");
        std::fs::write(root.join("big.txt"), &body).unwrap();
        let mut cursors = CursorStore::default();
        let out = search(&req(&root, json!({ "what": "content", "pattern": "needle", "mode": "plain", "limit": 500 })), &mut cursors).unwrap();
        assert!(text_bytes(&out.1) <= PAGE_BYTES, "page rendered {} bytes", text_bytes(&out.1));
        assert!(out.0["nextCursor"].is_string(), "a page this big must paginate");
        let _ = std::fs::remove_dir_all(&root);
    }
}
