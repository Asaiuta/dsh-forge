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
use crate::render::{
    cap_lines, render_find_items, ContextLine, FindItem, GrepItem as LineGrepItem,
};
use crate::trigram::Literals;
use crate::v2::CursorStore;
use globset::{GlobBuilder, GlobMatcher};
use grep_matcher::Matcher;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Per search mode defaults (spec §1: limit 默认 100，max 500).
const LIMIT_DEFAULT: u64 = 100;
pub(crate) const LIMIT_MAX: u64 = 500;
pub(crate) const CONTEXT_MAX: u64 = 20;
/// Fuzzy coincidence ceiling used by weakNameMatch (src/core.ts).
const WEAK_MAX_ITEMS: usize = 12;
const WEAK_SCORE_FLOOR: f64 = 150.0;
/// Single read cap for one scanned file (src/overlay.ts MAX_FILE_BYTES).
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
pub(crate) const VCS_DIRS: &[&str] = &[".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];

// ---------------------------------------------------------------------------
// File enumeration
// ---------------------------------------------------------------------------

#[derive(Clone, Default, Serialize, Deserialize)]
struct ScanIssues {
    reasons: BTreeMap<String, u64>,
    samples: Vec<String>,
}

impl ScanIssues {
    fn add(&mut self, reason: &str, detail: impl AsRef<str>) {
        *self.reasons.entry(reason.to_string()).or_default() += 1;
        if self.samples.len() < 3 {
            self.samples
                .push(detail.as_ref().chars().take(240).collect());
        }
    }

    fn merge(&mut self, other: Self) {
        for (reason, count) in other.reasons {
            *self.reasons.entry(reason).or_default() += count;
        }
        for sample in other.samples {
            if self.samples.len() < 3 {
                self.samples.push(sample);
            }
        }
    }

    fn complete(&self) -> bool {
        self.reasons.is_empty()
    }

    fn note(&self) -> Option<String> {
        if self.complete() {
            return None;
        }
        let reasons = self
            .reasons
            .iter()
            .map(|(reason, count)| format!("{reason}={count}"))
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!(
            "scan incomplete: {reasons}; counts are lower bounds for the requested scope; {}",
            self.samples.join("; ")
        ))
    }
}

#[derive(Default)]
struct WalkEntries {
    files: Vec<(PathBuf, SystemTime)>,
    issues: ScanIssues,
}

impl WalkEntries {
    fn record(&mut self, entry: Result<ignore::DirEntry, ignore::Error>) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                self.issues.add("walkError", error.to_string());
                return;
            }
        };
        if let Some(error) = entry.error() {
            self.issues.add("walkError", error.to_string());
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            return;
        }
        let modified = match entry
            .metadata()
            .and_then(|m| m.modified().map_err(ignore::Error::from))
        {
            Ok(modified) => modified,
            Err(error) => {
                self.issues.add(
                    "metadataError",
                    format!("{}: {error}", entry.path().display()),
                );
                SystemTime::UNIX_EPOCH
            }
        };
        self.files.push((entry.path().to_path_buf(), modified));
    }
}

// Only capacity hints survive a query. Never reuse the file list. This keeps
// small scopes on the cheaper serial path and new files visible immediately.
fn adaptive_walk(start: &Path, mode: &str) -> WalkEntries {
    const MIN_PARALLEL_FILES: usize = 256;
    const HINT_LIMIT: usize = 32;
    static HINTS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    let parallel = match mode {
        "off" | "filter" => false,
        _ => HINTS.lock().is_ok_and(|paths| paths.iter().any(|p| p == start)),
    };
    let entries = walk_entries(start, parallel);
    if let Ok(mut large) = HINTS.lock() {
        large.retain(|p| p != start);
        if entries.files.len() >= MIN_PARALLEL_FILES {
            if large.len() >= HINT_LIMIT { large.remove(0); }
            large.push(start.to_owned());
        }
    }
    entries
}

/// Shared by plain searches, the trigram index and replacement discovery.
/// Keep the same parent and nested ignore semantics for every enumeration.
pub(crate) fn workspace_walk(
    start: &Path,
    include: impl Fn(&Path) -> bool + Send + Sync + 'static,
) -> ignore::WalkBuilder {
    let mut builder = ignore::WalkBuilder::new(start);
    builder
        .hidden(false)
        .ignore(true)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .parents(true)
        .require_git(false)
        .follow_links(false)
        .filter_entry(move |entry| {
            include(entry.path())
                && (!entry.file_type().is_some_and(|kind| kind.is_dir())
                    || !VCS_DIRS.contains(&entry.file_name().to_string_lossy().as_ref()))
        });
    builder
}

fn walk_entries(start: &Path, parallel: bool) -> WalkEntries {
    let mut out = WalkEntries::default();
    let mut builder = workspace_walk(start, |_| true);
    if !parallel || !start.is_dir() {
        for entry in builder.build() { out.record(entry); }
    } else {
        // Keep enumeration parallel across directories, and keep the sorted
        // file order stable for pagination and for representative error paths.
        let threads = rayon::current_num_threads().clamp(2, 8);
        let shared = std::sync::Mutex::new(WalkEntries::default());
        struct LocalVisitor<'a> {
            local: WalkEntries,
            shared: &'a std::sync::Mutex<WalkEntries>,
        }
        impl Drop for LocalVisitor<'_> {
            fn drop(&mut self) {
                if self.local.files.is_empty() && self.local.issues.complete() {
                    return;
                }
                let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                guard.files.append(&mut self.local.files);
                guard.issues.merge(std::mem::take(&mut self.local.issues));
            }
        }
        builder.threads(threads).build_parallel().run(|| {
            let mut visitor = LocalVisitor {
                local: WalkEntries::default(),
                shared: &shared,
            };
            Box::new(move |entry| {
                visitor.local.record(entry);
                ignore::WalkState::Continue
            })
        });
        out = shared.into_inner().unwrap_or_else(|e| e.into_inner());
        out.files.sort_unstable_by(|l,r| l.0.as_os_str().cmp(r.0.as_os_str()));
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
    if cfg!(windows) {
        path.to_lowercase()
    } else {
        path.to_string()
    }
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
        .map_err(|e| {
            V2Error::eparam(
                format!("invalid glob {pattern:?}: {e}"),
                "check the glob syntax (**, *, ?, {a,b})",
            )
        })?;
    Ok((matcher.compile_matcher(), exclude, basename))
}

pub(crate) fn glob_filters(globs: &[String]) -> Result<Vec<(GlobMatcher, bool, bool)>, V2Error> {
    let mut out = Vec::new();
    for pattern in globs {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (exclude, rest) = if let Some(rest) = trimmed.strip_prefix('!') {
            (true, rest)
        } else {
            (false, trimmed)
        };
        out.push(compile_glob(rest, exclude)?);
    }
    Ok(out)
}

fn glob_hits(
    matcher: &GlobMatcher,
    basename: bool,
    rel: &str,
    file: &Path,
    any_depth: bool,
) -> bool {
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

pub(crate) fn glob_keeps(matchers: &[(GlobMatcher, bool, bool)], rel: &str, file: &Path) -> bool {
    let has_include = matchers.iter().any(|(_, exclude, _)| !exclude);
    let mut kept = !has_include;
    for (matcher, exclude, basename) in matchers {
        let hit = glob_hits(matcher, *basename, rel, file, *exclude);
        if *exclude && hit {
            return false;
        }
        if !*exclude && hit {
            kept = true;
        }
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
fn name_score(rel: &str, query_lower: &str, query_chars: f64) -> Option<(f64, &'static str)> {
    let p = rel.to_lowercase();
    let base = p.rsplit(['/', '\\']).next().unwrap_or(&p);
    let base_len = base.chars().count().max(1) as f64;
    if base == query_lower {
        return Some((610.0, "exact"));
    }
    if base.starts_with(query_lower) {
        return Some((520.0, "prefix"));
    }
    if base.contains(query_lower) {
        return Some((480.0, "contains"));
    }
    if p.contains(query_lower) {
        return Some((240.0, "path"));
    }
    if is_subsequence(query_lower, base) {
        // Subsequence fuzzy is basename-only: a full-path subsequence would
        // match nearly every query somewhere and turn "empty page" (the one
        // state the absence diagnostics can explain) into weak noise.
        let score = (80.0 + 60.0 * (query_chars / base_len)).min(140.0);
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
    let terms: Vec<&str> = lowered
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .collect();
    if terms.is_empty() {
        return false;
    }
    let literal = rows.iter().any(|(path, _)| {
        let p = path.to_lowercase();
        terms.iter().all(|term| p.contains(term))
    });
    if literal {
        return false;
    }
    rows.iter().all(|(_, score)| *score < WEAK_SCORE_FLOOR)
}

const GLOB_LOOKING_PATTERN_NOTE: &str =
    r#"[pattern looks like a glob. Use files("src/*.ts") for paths or search("render", what="name") for fuzzy names]"#;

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

#[derive(Clone, Copy, Debug, PartialEq)]
enum SearchMode {
    Plain,
    Regex,
    Fuzzy,
}

impl SearchMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Regex => "regex",
            Self::Fuzzy => "fuzzy",
        }
    }
}

/// The resolved content query. Multi-literal OR is always plain.
#[derive(Clone, Debug, PartialEq)]
enum ContentQuery {
    Single { pattern: String, mode: SearchMode },
    Multi { patterns: Vec<String> },
}

impl ContentQuery {
    fn literals(&self) -> Option<Literals> {
        match self {
            Self::Single {
                pattern,
                mode: SearchMode::Plain,
            } => Literals::new([pattern.as_str()], self.case_insensitive()),
            Self::Multi { patterns } => {
                Literals::new(patterns.iter().map(String::as_str), self.case_insensitive())
            }
            _ => None,
        }
    }

    fn regex(&self) -> String {
        match self {
            ContentQuery::Single { pattern, mode } => match mode {
                SearchMode::Regex => pattern.clone(),
                // The lazy subsequence finds the earliest end for its start.
                // A later start can yield a tighter, overlapping window.
                SearchMode::Fuzzy => {
                    let mut out = String::new();
                    for ch in pattern.chars() {
                        if "\\^$.|+()[]{}*?".contains(ch) {
                            out.push('\\');
                        }
                        out.push(ch);
                        out.push_str(".*?");
                    }
                    out
                }
                SearchMode::Plain => escape_literal(pattern),
            },
            ContentQuery::Multi { patterns } => patterns
                .iter()
                .map(|p| {
                    let literal = escape_literal(p);
                    if smart_case(p) {
                        format!("(?i:{literal})")
                    } else {
                        format!("(?-i:{literal})")
                    }
                })
                .collect::<Vec<_>>()
                .join("|"),
        }
    }

    /// Index prefilters must allow folding if *any* term needs it. For an OR,
    /// each regex branch explicitly sets its own flag, independent of order.
    fn case_insensitive(&self) -> bool {
        match self {
            ContentQuery::Single { pattern, mode } => {
                *mode != SearchMode::Regex && smart_case(pattern)
            }
            ContentQuery::Multi { patterns } => patterns.iter().any(|p| smart_case(p)),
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
            ContentQuery::Single { pattern, mode } => format!("{}\u{0}{pattern}", mode.as_str()),
            ContentQuery::Multi { patterns } => format!("multi\u{0}{}", patterns.join("\u{1}")),
        }
    }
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

#[derive(Clone, Debug)]
struct GrepItem {
    file: String,
    line: u64,
    col: usize,
    text: String,
    context: Option<Vec<ContextLine>>,
    /// Exclusive end position; present only for whole-file matches.
    end_line: Option<u64>,
    end_col: Option<usize>,
    text_clipped: bool,
}

fn make_grep_item(
    file: &str,
    line: u64,
    col: usize,
    raw: &str,
    context: Option<Vec<ContextLine>>,
) -> GrepItem {
    let item = crate::render::make_grep_item(file, line, col, raw, context);
    GrepItem {
        file: item.file,
        line: item.line,
        col: item.col,
        text: item.text,
        context: item.context,
        end_line: None,
        end_col: None,
        text_clipped: false,
    }
}

fn render_grep_items(items: &[GrepItem], header: &[String]) -> String {
    if items.iter().all(|item| item.end_line.is_none()) {
        let lines: Vec<LineGrepItem> = items
            .iter()
            .map(|item| LineGrepItem {
                file: item.file.clone(),
                line: item.line,
                col: item.col,
                text: item.text.clone(),
                context: item.context.clone(),
            })
            .collect();
        return crate::render::render_grep_items(&lines, header);
    }
    let mut lines = header.to_vec();
    for item in items {
        lines.push(format!(
            "{}:{}:{}-{}:{}{}: {}",
            item.file,
            item.line,
            item.col,
            item.end_line.unwrap_or(item.line),
            item.end_col.unwrap_or(item.col),
            if item.text_clipped {
                " [excerpt clipped]"
            } else {
                ""
            },
            serde_json::to_string(&item.text).expect("string serialization")
        ));
        for context in item.context.iter().flatten() {
            lines.push(format!("  {} | {}", context.line, context.text));
        }
    }
    lines.join("\n")
}

#[derive(Default)]
struct FileScan {
    items: Vec<GrepItem>,
    matched: u64,
    display_clipped: u64,
    issues: ScanIssues,
}

/// Count matching lines to EOF; only retained display rows obey `cap`.
/// Reads are bounded before decoding, including files that grow after stat.
fn scan_file<M: Matcher>(
    path: &Path,
    matcher: &M,
    before: u64,
    after: u64,
    cap: usize,
    guard: FuzzyGuard,
    multiline: bool,
    literals: Option<&Literals>,
) -> FileScan {
    let mut scan = FileScan::default();
    let read = || -> std::io::Result<Vec<u8>> {
        let file = std::fs::File::open(path)?;
        let mut bytes = Vec::new();
        file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    // Reject already-oversized inputs before allocating their contents.
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_FILE_BYTES => {
            scan.issues.add(
                "oversized",
                format!(
                    "{} exceeds the {MAX_FILE_BYTES}-byte search cap",
                    path.display()
                ),
            );
            return scan;
        }
        Err(error) => {
            scan.issues
                .add("readError", format!("{}: {error}", path.display()));
            return scan;
        }
        _ => {}
    }
    let bytes = match read() {
        Ok(bytes) => bytes,
        Err(error) => {
            scan.issues
                .add("readError", format!("{}: {error}", path.display()));
            return scan;
        }
    };
    if bytes.len() as u64 > MAX_FILE_BYTES {
        scan.issues.add(
            "oversized",
            format!(
                "{} exceeds the {MAX_FILE_BYTES}-byte search cap",
                path.display()
            ),
        );
        return scan;
    }
    if bytes.contains(&0) {
        scan.issues.add(
            "binaryNul",
            format!("{} contains NUL bytes", path.display()),
        );
        return scan;
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(error) => {
            scan.issues
                .add("invalidUtf8", format!("{}: {error}", path.display()));
            return scan;
        }
    };
    if literals.is_some_and(|terms| !terms.candidate_bytes(&bytes, None)) {
        return scan;
    }
    if multiline {
        scan_multiline(path, text, matcher, before, after, cap, &mut scan);
        return scan;
    }
    let context_lines: Vec<&str> = if cap > 0 && (before > 0 || after > 0) {
        text.split_terminator('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .collect()
    } else {
        Vec::new()
    };
    'lines: for (index, raw) in text.split_terminator('\n').enumerate() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some((_, max_line_chars)) = guard {
            if line.chars().count() > max_line_chars {
                scan.issues.add("fuzzyLongLine", format!("{}:{} exceeds fuzzy's {max_line_chars}-character line limit; use plain or regex", path.display(), index + 1));
                continue;
            }
        }
        let mut start = 0;
        let m = loop {
            match matcher.find_at(line.as_bytes(), start) {
                Ok(Some(m)) => {
                    if let Some((max_span, _)) = guard {
                        if m.end() - m.start() > max_span {
                            // Later subsequences cannot end any earlier. Keep the
                            // suffix that could still contain a valid match.
                            start = m.end() - max_span;
                            while !line.is_char_boundary(start) { start += 1; }
                            continue;
                        }
                    }
                    break m;
                }
                Ok(None) => continue 'lines,
                Err(error) => {
                    scan.issues.add("matchError", format!("{}:{}: {error}", path.display(), index + 1));
                    continue 'lines;
                }
            }
        };
        scan.matched += 1;
        if scan.items.len() >= cap {
            continue;
        }
        let line_no = index as u64 + 1;
        let mut context = Vec::new();
        if before > 0 {
            let start = line_no.saturating_sub(before).max(1);
            for row in start..line_no {
                let text = context_lines.get((row - 1) as usize).copied().unwrap_or("");
                context.push(ContextLine {
                    line: row,
                    text: crate::budget::clip_line(text),
                });
            }
        }
        if after > 0 {
            let end = (line_no + after).min(context_lines.len() as u64);
            for row in line_no + 1..=end {
                let text = context_lines.get((row - 1) as usize).copied().unwrap_or("");
                context.push(ContextLine {
                    line: row,
                    text: crate::budget::clip_line(text),
                });
            }
        }
        let context = (before > 0 || after > 0).then_some(context);
        scan.items
            .push(make_grep_item("", line_no, m.start(), line, context));
    }
    scan
}

/// Whole-file matching uses the matcher's non-overlapping iterator, including
/// its defined zero-width behavior. Coordinates refer to the original bytes.
fn scan_multiline<M: Matcher>(
    path: &Path,
    text: &str,
    matcher: &M,
    before: u64,
    after: u64,
    cap: usize,
    scan: &mut FileScan,
) {
    let bytes = text.as_bytes();
    let starts: Vec<usize> = if cap > 0 {
        std::iter::once(0)
            .chain(
                bytes
                    .iter()
                    .enumerate()
                    .filter_map(|(i, byte)| (*byte == b'\n').then_some(i + 1)),
            )
            .collect()
    } else {
        Vec::new()
    };
    let position = |offset: usize| {
        let line = starts
            .partition_point(|start| *start <= offset)
            .saturating_sub(1);
        (line, offset - starts[line])
    };
    let result = matcher.find_iter(bytes, |matched| {
        scan.matched += 1;
        if scan.items.len() >= cap {
            return true;
        }
        let (start_line, col) = position(matched.start());
        let (end_line, end_col) = position(matched.end());
        let last_touched = position(if matched.end() > matched.start() {
            matched.end() - 1
        } else {
            matched.end()
        })
        .0;
        // Byte-mode regexes can select part of a code point. Display a valid
        // enclosing UTF-8 excerpt while retaining the exact byte coordinates.
        let mut from = matched.start();
        let mut to = matched.end();
        while !text.is_char_boundary(from) {
            from -= 1;
        }
        while !text.is_char_boundary(to) {
            to += 1;
        }
        let raw = &text[from..to];
        let excerpt = crate::budget::clip_line(raw);
        let mut clipped = from != matched.start() || to != matched.end() || excerpt != raw;
        let mut context = Vec::new();
        let mut used = excerpt.len();
        let context_rows = (start_line.saturating_sub(before as usize)..start_line)
            .chain((last_touched + 1)..(last_touched + 1 + after as usize).min(starts.len()));
        for line in context_rows {
            // A terminating LF does not create an extra physical context row.
            if starts[line] == bytes.len() {
                continue;
            }
            let end = starts.get(line + 1).copied().unwrap_or(bytes.len());
            let raw = text[starts[line]..end].trim_end_matches(['\r', '\n']);
            let shown = crate::budget::clip_line(raw);
            if used + shown.len() + 32 > PAGE_BYTES / 2 {
                clipped = true;
                break;
            }
            clipped |= shown != raw;
            used += shown.len() + 32;
            context.push(ContextLine {
                line: line as u64 + 1,
                text: shown,
            });
        }
        scan.display_clipped += u64::from(clipped);
        scan.items.push(GrepItem {
            file: String::new(),
            line: start_line as u64 + 1,
            col,
            text: excerpt,
            end_line: Some(end_line as u64 + 1),
            end_col: Some(end_col),
            text_clipped: clipped,
            context: (before > 0 || after > 0).then_some(context),
        });
        true
    });
    if let Err(error) = result {
        scan.issues
            .add("matchError", format!("{}: {error}", path.display()));
    }
}

// ---------------------------------------------------------------------------
// Overlay (session writes shadow the walk)
// ---------------------------------------------------------------------------

pub struct Overlay {
    /// (rel path, absolute path), newest first by mtime.
    files: Vec<(String, PathBuf)>,
    /// Every rel path the walk must not be trusted for (written or deleted).
    shadowed: Vec<String>,
    issues: ScanIssues,
}

/// Resolve the request's overlay map (path -> sha256) against the root. A
/// listed file is authoritative for this query regardless of the walk; the
/// sha256 itself is not re-verified — the caller wrote the file this session,
/// and a later external edit still means the disk holds the newest truth.
fn overlay_from(root: &Path, map: Option<&Value>) -> Result<Overlay, V2Error> {
    let Some(map) = map else {
        return Ok(Overlay {
            files: Vec::new(),
            shadowed: Vec::new(),
            issues: ScanIssues::default(),
        });
    };
    let Some(object) = map.as_object() else {
        return Err(V2Error::eparam(
            "overlay must be an object of {path: sha256}",
            "pass overlay:{\"/abs/file\":\"sha256\"} or omit it",
        ));
    };
    let mut files: Vec<(String, PathBuf, SystemTime)> = Vec::new();
    let mut shadowed = Vec::new();
    let mut issues = ScanIssues::default();
    for key in object.keys() {
        let abs = crate::paths::workspace_scope(root, key)?;
        let rel = rel_of(root, &abs);
        shadowed.push(rel.clone());
        match std::fs::metadata(&abs) {
            Ok(meta) if meta.is_file() => {
                files.push((rel, abs, meta.modified().unwrap_or(SystemTime::UNIX_EPOCH)));
            }
            Ok(_) => {}
            // A deleted overlay target intentionally shadows its previous path.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => issues.add("readError", format!("{}: {error}", abs.display())),
        }
    }
    // Newest first: the file just edited is the likeliest answer to "where is it".
    files.sort_by(|a, b| b.2.cmp(&a.2));
    Ok(Overlay {
        files: files.into_iter().map(|(rel, abs, _)| (rel, abs)).collect(),
        shadowed,
        issues,
    })
}

// ---------------------------------------------------------------------------
// Request parsing
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum SearchTarget {
    Content(ContentQuery),
    Name(String),
    Path,
}

impl SearchTarget {
    fn what(&self) -> &'static str {
        match self {
            Self::Content(_) => "content",
            Self::Name(_) => "name",
            Self::Path => "path",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SearchOutput {
    Content,
    FilesWithMatches,
    Count,
    Summary,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SearchReduction {
    Count,
    GroupByPath,
}

/// The compiled query has no workspace or overlay. Explicit page and output
/// defaults are significant: only an unpaged source can push down a reduction.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchSpec {
    target: SearchTarget,
    dir: Option<String>,
    globs: Vec<String>,
    multiline: bool,
    before: u64,
    after: u64,
    output: Option<SearchOutput>,
    limit: Option<u64>,
    cursor: Option<String>,
}

struct SearchRequest {
    root: PathBuf,
    spec: SearchSpec,
    overlay: Option<Value>,
}

fn clamp_u64(
    value: Option<&Value>,
    fallback: u64,
    min: u64,
    max: u64,
    label: &str,
) -> Result<u64, V2Error> {
    match value {
        None | Some(Value::Null) => Ok(fallback),
        Some(Value::Number(n)) => {
            let v = n.as_f64().unwrap_or(fallback as f64);
            if !v.is_finite() {
                return Err(V2Error::eparam(
                    format!("{label} must be a number"),
                    "check the parameter value",
                ));
            }
            Ok((v.trunc() as u64).clamp(min, max))
        }
        Some(_) => Err(V2Error::eparam(
            format!("{label} must be a number"),
            "check the parameter value",
        )),
    }
}

impl SearchSpec {
    pub fn has_cursor_or_limit(&self) -> bool {
        self.cursor.is_some() || self.limit.is_some()
    }

    pub fn can_reduce(&self) -> bool {
        matches!(self.target, SearchTarget::Content(_))
            && self.output.is_none()
            && !self.has_cursor_or_limit()
    }

    fn limit(&self) -> usize {
        self.limit.unwrap_or(LIMIT_DEFAULT) as usize
    }

    fn output(&self) -> SearchOutput {
        self.output.unwrap_or(SearchOutput::Content)
    }

    pub fn paths(
        dir: Option<String>,
        globs: Vec<String>,
        limit: Option<u64>,
        cursor: Option<String>,
    ) -> Self {
        Self {
            target: SearchTarget::Path,
            dir,
            globs,
            multiline: false,
            before: 0,
            after: 0,
            output: None,
            limit: limit.map(|n| n.clamp(1, LIMIT_MAX)),
            cursor,
        }
    }

    /// Shared semantic validation for raw search RPC and normalized DSL.
    pub fn compile(
        args: &serde_json::Map<String, Value>,
        what: &str,
        dir: Option<String>,
        mut globs: Vec<String>,
    ) -> Result<Self, V2Error> {
        let invalid = |message: &str| V2Error::eparam(message, crate::dsl::op_example("search"));
        if !matches!(what, "content" | "path" | "name") {
            return Err(invalid("what must be name, path or content"));
        }
        let multiline = match args.get("multiline") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            _ => return Err(invalid("multiline must be a boolean")),
        };
        let pattern = match args.get("pattern") {
            None => None,
            Some(Value::String(s)) => Some(if multiline { s.as_str() } else { s.trim() }),
            _ => return Err(invalid("search pattern must be a string")),
        };
        if what != "path" && pattern.is_none_or(str::is_empty) && !args.contains_key("patterns") {
            return Err(invalid(
                "pattern is required (or patterns with 2-16 literals)",
            ));
        }
        let mut patterns = Vec::new();
        if let Some(list) = args.get("patterns") {
            if pattern.is_some() {
                return Err(invalid("provide either pattern or patterns, not both"));
            }
            if what != "content" {
                return Err(invalid("multiple literal patterns apply only to content search; use glob for path filters"));
            }
            let list = list
                .as_array()
                .filter(|list| (2..=16).contains(&list.len()))
                .ok_or_else(|| {
                    invalid("patterns requires at least 2 literals and at most 16 patterns")
                })?;
            for value in list {
                let literal = value
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| invalid("search patterns must contain nonblank strings"))?;
                patterns.push(literal.to_owned());
            }
            if args.contains_key("mode") {
                return Err(invalid("patterns is already literal; drop mode"));
            }
        }
        let pattern = pattern.unwrap_or_default();
        let requested = args.get("mode");
        let mode = match requested {
            None => Some(SearchMode::Plain),
            Some(v) => match v.as_str() {
                Some("plain") => Some(SearchMode::Plain),
                Some("fuzzy") => Some(SearchMode::Fuzzy),
                Some("regex") => Some(SearchMode::Regex),
                _ => None,
            },
        };
        let output = args
            .get("outputMode")
            .map(|v| {
                v.as_str()
                    .and_then(|_| SearchOutput::deserialize(v).ok())
                    .ok_or(())
            })
            .transpose();
        let mut errors = Vec::new();
        if mode.is_none() {
            errors.push("mode must be plain (default), fuzzy or regex");
        }
        if output.is_err() {
            errors.push("outputMode must be content, files_with_matches, count or summary");
        }
        let (Some(mode), Ok(output)) = (mode, output) else {
            return Err(invalid(&errors.join(". ")));
        };
        let before = clamp_u64(args.get("before"), 0, 0, CONTEXT_MAX, "before")?;
        let after = clamp_u64(args.get("after"), 0, 0, CONTEXT_MAX, "after")?;
        let has_context = before > 0 || after > 0;
        let tally = output.is_some_and(|o| o != SearchOutput::Content);
        if what != "content" && (requested.is_some() || multiline || has_context || tally) {
            return Err(invalid(
                "mode, multiline, context and outputMode apply to content search only",
            ));
        }
        if multiline && (requested.is_none() || mode == SearchMode::Fuzzy) {
            return Err(invalid(
                "multiline requires one pattern with mode plain or regex",
            ));
        }
        let limit = args
            .get("limit")
            .map(|value| clamp_u64(Some(value), LIMIT_DEFAULT, 1, LIMIT_MAX, "limit"))
            .transpose()?;
        let cursor = args
            .get("cursor")
            .map(|v| {
                v.as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| invalid("search cursor must be a nonempty string"))
            })
            .transpose()?;
        if tally && has_context {
            return Err(invalid(
                "this outputMode returns no lines; drop before and after",
            ));
        }
        if tally && cursor.is_some() {
            return Err(invalid(
                "this outputMode answers the whole tree; drop cursor",
            ));
        }
        let target = match what {
            "path" => {
                if !pattern.is_empty() {
                    globs.push(pattern.to_owned());
                }
                SearchTarget::Path
            }
            "name" => SearchTarget::Name(pattern.to_owned()),
            _ if !patterns.is_empty() => SearchTarget::Content(ContentQuery::Multi { patterns }),
            _ => SearchTarget::Content(ContentQuery::Single {
                pattern: pattern.to_owned(),
                mode,
            }),
        };
        Ok(Self {
            target,
            dir,
            globs,
            multiline,
            before,
            after,
            output,
            limit,
            cursor,
        })
    }

    fn bind(mut self, root: &str, overlay: Option<Value>) -> Result<SearchRequest, V2Error> {
        let root = PathBuf::from(root.trim());
        if !root.is_dir() {
            return Err(V2Error::eio(
                format!("root not found or not a directory: {}", root.display()),
                "pass an existing directory",
            ));
        }
        if let Some(dir) = &self.dir {
            let scope = crate::paths::workspace_scope(&root, dir)?;
            let rel = scope.strip_prefix(&root).map_err(|_| {
                V2Error::eparam(
                    "invalid search scope",
                    "keep the search inside the workspace",
                )
            })?;
            self.dir = (!rel.as_os_str().is_empty()).then(|| rel.to_string_lossy().into_owned());
        }
        Ok(SearchRequest {
            root,
            spec: self,
            overlay,
        })
    }
}

fn parse_request(req: &Value) -> Result<SearchRequest, V2Error> {
    let args = req
        .as_object()
        .ok_or_else(|| V2Error::eparam("invalid search request", "pass an object"))?;
    let what = req.get("what").and_then(Value::as_str).unwrap_or("");
    let root = req
        .get("root")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            V2Error::eparam(
                "root is required (absolute workspace path)",
                "pass the resolved workspace root",
            )
        })?;
    let dir = req.get("rel").and_then(Value::as_str).map(str::to_owned);
    let globs = req
        .get("globs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let overlay = req.get("overlay").filter(|v| !v.is_null()).cloned();
    SearchSpec::compile(args, what, dir, globs)?.bind(root, overlay)
}

fn start_dir(root: &Path, rel: &Option<String>) -> PathBuf {
    match rel {
        Some(sub) => root.join(sub.replace('/', std::path::MAIN_SEPARATOR_STR)),
        None => root.to_path_buf(),
    }
}

/// Hash of everything that decides a page: a changed key invalidates cursors.
fn cursor_key(req: &SearchRequest, query_key: &str) -> String {
    let identity = json!([
        req.root.to_string_lossy(),
        req.spec.dir,
        req.spec.globs,
        query_key,
        req.spec.before,
        req.spec.after,
        req.spec.output(),
        req.spec.limit(),
        req.spec.target.what(),
        req.spec.multiline,
    ]);
    sha256_hex(serde_json::to_string(&identity).unwrap().as_bytes())
}

// ---------------------------------------------------------------------------
// Tree scan (walk + overlay, one pass)
// ---------------------------------------------------------------------------

#[derive(Clone, Default, Serialize, Deserialize)]
struct ScanFacts {
    matched: u64,
    files_matched: usize,
    issues: ScanIssues,
    display_omitted: u64,
    #[serde(default)]
    display_clipped: u64,
    #[serde(default)]
    multiline: bool,
}

impl ScanFacts {
    fn apply(&self, value: &mut Value, page_complete: bool, display_cut: bool) {
        let object = value.as_object_mut().unwrap();
        object.insert("totalMatched".into(), json!(self.matched));
        object.insert("filesMatched".into(), json!(self.files_matched));
        object.insert("scanComplete".into(), json!(self.issues.complete()));
        object.insert("skipReasons".into(), json!(self.issues.reasons));
        object.insert("matchedObserved".into(), json!(self.matched));
        if self.issues.complete() {
            object.insert("matchedTotal".into(), json!(self.matched));
        }
        object.insert("pageComplete".into(), json!(page_complete));
        object.insert(
            "displayTruncated".into(),
            json!(display_cut || self.display_omitted > 0 || self.display_clipped > 0),
        );
    }

    fn total_note(&self) -> String {
        if self.issues.complete() {
            format!(
                "{} match(es) in {} file(s)",
                self.matched, self.files_matched
            )
        } else {
            format!(
                "at least {} {} observed in {} file(s); scan incomplete",
                self.matched,
                if self.multiline {
                    "non-overlapping match(es)"
                } else {
                    "matching line(s)"
                },
                self.files_matched
            )
        }
    }
}

struct FullScan {
    /// Walk hits in (path, line) order, overlay files excluded (they are
    /// shadowed); paths still empty — filled per consumer.
    walk_items: Vec<GrepItem>,
    /// Overlay files scanned live, in overlay (newest-first) order.
    live_items: Vec<GrepItem>,
    live_hits: usize,
    /// Per-file matching-line counts, independent of retained display rows.
    counts: Vec<(String, u64)>,
    total_matched: u64,
    capped_files: Vec<String>,
    facts: ScanFacts,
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
    retain_items: bool,
    multiline: bool,
    walk_issues: &ScanIssues,
    literals: Option<&Literals>,
) -> FullScan {
    let shadow: std::collections::HashSet<&str> =
        overlay.shadowed.iter().map(|s| s.as_str()).collect();
    let scoped: Vec<&(PathBuf, SystemTime)> = files
        .iter()
        .filter(|(file, _)| {
            let rel = rel_of(root, file);
            glob_keeps(matchers, &rel, file) && !shadow.contains(rel.as_str())
        })
        .collect();
    let cap = if retain_items {
        GREP_MAX_MATCHES_PER_FILE
    } else {
        0
    };
    let per_file: Vec<(String, FileScan)> = scoped
        .par_iter()
        .map(|(file, _)| {
            (
                rel_of(root, file),
                scan_file(file, matcher, before, after, cap, guard, multiline, literals),
            )
        })
        .collect();
    let live: Vec<(String, FileScan)> = overlay
        .files
        .iter()
        .filter(|(rel, file)| glob_keeps(matchers, rel, file))
        .map(|(rel, file)| {
            (
                rel.clone(),
                scan_file(file, matcher, before, after, cap, guard, multiline, literals),
            )
        })
        .collect();
    let mut facts = ScanFacts {
        issues: walk_issues.clone(),
        multiline,
        ..ScanFacts::default()
    };
    facts.issues.merge(overlay.issues.clone());
    let mut counts = Vec::new();
    let mut capped_files = Vec::new();
    let mut walk_items = Vec::new();
    let mut live_items = Vec::new();
    for (is_live, results) in [(false, per_file), (true, live)] {
        for (rel, mut result) in results {
            facts.issues.merge(result.issues);
            facts.display_clipped += result.display_clipped;
            if result.matched > 0 {
                counts.push((rel.clone(), result.matched));
            }
            if retain_items && result.matched > result.items.len() as u64 {
                facts.display_omitted += result.matched - result.items.len() as u64;
                capped_files.push(rel.clone());
            }
            for item in &mut result.items {
                item.file = rel.clone();
            }
            if is_live {
                live_items.append(&mut result.items);
            } else {
                walk_items.append(&mut result.items);
            }
        }
    }
    let total_matched = counts.iter().map(|(_, count)| count).sum::<u64>();
    facts.matched = total_matched;
    facts.files_matched = counts.len();
    walk_items.sort_by(|a, b| {
        path_sort_key(&a.file)
            .cmp(&path_sort_key(&b.file))
            .then(a.line.cmp(&b.line))
            .then(a.col.cmp(&b.col))
    });
    counts.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
    });
    let live_hits = live_items.len();
    FullScan {
        walk_items,
        live_items,
        live_hits,
        counts,
        total_matched,
        capped_files,
        facts,
    }
}

fn item_value(item: &GrepItem) -> Value {
    let mut out =
        json!({ "path": item.file, "line": item.line, "col": item.col, "text": item.text });
    if let Some(end_line) = item.end_line {
        out["endLine"] = json!(end_line);
        out["endCol"] = json!(item.end_col.unwrap_or(item.col));
        out["textClipped"] = json!(item.text_clipped);
    }
    if let Some(context) = &item.context {
        let rows: Vec<Value> = context
            .iter()
            .map(|c| json!({ "line": c.line, "text": c.text }))
            .collect();
        out.as_object_mut()
            .unwrap()
            .insert("context".into(), Value::Array(rows));
    }
    out
}

fn capped_note(capped_files: &[String], omitted: u64, multiline: bool) -> Option<String> {
    if capped_files.is_empty() {
        return None;
    }
    let head = capped_files
        .iter()
        .take(3)
        .map(|f| format!("\"{f}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let more = if capped_files.len() > 3 {
        format!(" and {} more file(s)", capped_files.len() - 3)
    } else {
        String::new()
    };
    let unit = if multiline {
        "non-overlapping match(es)"
    } else {
        "matching line(s)"
    };
    Some(format!("{head}{more} at the {GREP_MAX_MATCHES_PER_FILE}-per-file cap (display only) — {omitted} further {unit} counted but not retained or paged; narrow the pattern or read the file"))
}

// ---------------------------------------------------------------------------
// Content pages
// ---------------------------------------------------------------------------

/// Content search with four output modes, cursor pagination and overlay merge.
fn search_content(
    req: &SearchRequest,
    query: &ContentQuery,
    root: &Path,
    files: &[(PathBuf, SystemTime)],
    matchers: &[(GlobMatcher, bool, bool)],
    walk_issues: &ScanIssues,
    cursors: &mut CursorStore,
    grouped: bool,
) -> Result<(Value, String), V2Error> {
    let regex_src = query.regex();
    let matcher = grep_regex::RegexMatcherBuilder::new()
        .case_insensitive(query.case_insensitive())
        .multi_line(req.spec.multiline)
        .build(&regex_src)
        .map_err(|e| {
            V2Error::eparam(
                format!("regex failed to compile: {e}"),
                r#"check the regex syntax or search literal text with search("a.b", mode="plain")"#,
            )
        })?;

    let mut overlay = overlay_from(root, req.overlay.as_ref())?;
    let start = start_dir(root, &req.spec.dir);
    overlay.files.retain(|(_, file)| file.starts_with(&start));
    // Fuzzy-only coincidence guard (see FuzzyGuard): a subsequence match may
    // not span more than 4× the pattern inside its line, and very long lines
    // are skipped outright. plain/regex search long lines untouched.
    let guard = match query {
        ContentQuery::Single { pattern, mode: SearchMode::Fuzzy } => fuzzy_guard_for(pattern),
        _ => None,
    };
    // Verified bitmaps currently save little on I/O-bound trees. Retain
    // the bounded filter for opt-in use and differential measurement.
    let literals = if matches!(std::env::var("DSH_FORGE_SEARCH_INDEX").as_deref(), Ok("on" | "filter")) {
        query.literals()
    } else {
        None
    };
    let scan = scan_tree(
        root,
        files,
        matchers,
        &overlay,
        &matcher,
        req.spec.before,
        req.spec.after,
        guard,
        req.spec.output() == SearchOutput::Content,
        req.spec.multiline,
        walk_issues,
        literals.as_ref(),
    );

    if grouped {
        if scan.counts.len()>crate::query::MAX_ROWS {
            return Err(V2Error::epage("search exceeds 20000 groups", "narrow the search scope"));
        }
        let notes:Vec<_>=scan.facts.issues.note().into_iter().collect();
        let mut value=json!({"outputMode":"count", "notes":notes, "counts":scan.counts.iter()
            .map(|(file,count)|json!({"file":file,"count":count})).collect::<Vec<_>>()});
        scan.facts.apply(&mut value,true,false);
        return Ok((value,String::new()));
    }
    if req.spec.output() != SearchOutput::Content {
        return Ok(tally_page(req, &scan));
    }

    let mut notes: Vec<String> = scan.facts.issues.note().into_iter().collect();

    // Live hits first (the file just edited is the likeliest answer), then the
    // walk hits in (path, line) order.
    let mut items = scan.live_items;
    items.extend(scan.walk_items);

    if items.is_empty() {
        if scan.facts.issues.complete() {
            if let Some(note) = absence::explain_absence(root, &query.display(), None) {
                notes.push(note);
            }
            notes.push("no matches".to_string());
        } else {
            notes.push("no matches observed; unscanned content may contain matches".to_string());
        }
        let rendered = notes
            .iter()
            .map(|n| format!("[{n}]"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut value = json!({ "items": [], "notes": notes });
        scan.facts.apply(&mut value, true, false);
        return Ok((value, rendered));
    }

    if let Some(note) = capped_note(
        &scan.capped_files,
        scan.facts.display_omitted,
        req.spec.multiline,
    ) {
        notes.push(note);
    }
    if req.spec.multiline {
        notes.push("multiline counts non-overlapping matches; line/col and endLine/endCol delimit exact bytes (1-based lines, 0-based byte columns, exclusive end); text is a UTF-8 excerpt".into());
    }
    if scan.facts.display_clipped > 0 {
        notes.push(format!("{} match/context excerpt(s) clipped for display; full matches remain counted, use their coordinates with forge_query read", scan.facts.display_clipped));
    }
    if scan.facts.display_omitted > 0 || items.len() > req.spec.limit() {
        notes.push(format!(
            "{}; counts cover all scanned {}, not just this page",
            scan.facts.total_note(),
            if req.spec.multiline {
                "non-overlapping matches"
            } else {
                "matching lines"
            }
        ));
    }
    if scan.live_hits > 0 {
        notes.push(format!(
            "{} hit(s) come from live content of file(s) written by this session — the index has not caught up yet",
            scan.live_hits,
        ));
    }
    content_page(
        req,
        &items,
        notes,
        &scan.facts,
        cursor_key(req, &query.key()),
        cursors,
    )
}

fn continuation_footer(cursor: &str) -> String {
    format!("\n[nextCursor={cursor}]")
}

/// The footer reserves the longest u64 cursor id before any row is selected.
fn content_page(
    req: &SearchRequest,
    items: &[GrepItem],
    notes: Vec<String>,
    facts: &ScanFacts,
    key: String,
    cursors: &mut CursorStore,
) -> Result<(Value, String), V2Error> {
    let header: Vec<String> = notes.iter().map(|n| format!("[{n}]")).collect();
    let reserve = continuation_footer("forge_c18446744073709551615");
    let render = |slice: &[GrepItem]| {
        let mut text = render_grep_items(slice, &header);
        if slice.len() < items.len() {
            text.push_str(&reserve);
        }
        text
    };
    let candidates = &items[..req.spec.limit().min(items.len())];
    let take = output_fit(candidates, render, PAGE_BYTES);
    if take == 0 && !items.is_empty() {
        return Err(V2Error::epage(
            "one hit and its context exceed the search page budget",
            "reduce before/after context or narrow the query",
        ));
    }
    let shown = &items[..take];
    let mut rendered = render_grep_items(shown, &header);
    let mut value =
        json!({ "items": shown.iter().map(item_value).collect::<Vec<_>>(), "notes": notes });
    facts.apply(&mut value, take == items.len(), false);
    if take < items.len() {
        let payload = json!({ "items": items[take..].iter().map(item_value).collect::<Vec<_>>(), "notes": notes, "facts": facts });
        let cursor = cursors.put(key, payload)?;
        rendered.push_str(&continuation_footer(&cursor));
        value
            .as_object_mut()
            .unwrap()
            .insert("nextCursor".into(), json!(cursor));
    }
    Ok((value, rendered))
}

/// files/count/summary: the whole-tree answer, byte-capped list, no cursor.
/// The page still states its scope, so it renders as one block and never as
/// "no matches": an empty list is a real answer here.
fn tally_page(req: &SearchRequest, scan: &FullScan) -> (Value, String) {
    let mut notes: Vec<String> = scan.facts.issues.note().into_iter().collect();
    if req.spec.multiline {
        notes.push("multiline totals count non-overlapping matches, not matching lines".into());
    }
    let total_matched = scan.total_matched;
    let files_matched = scan.counts.len();
    if req.spec.output() == SearchOutput::Summary {
        notes.push(scan.facts.total_note());
        let rendered = notes
            .iter()
            .map(|n| format!("[{n}]"))
            .collect::<Vec<_>>()
            .join("\n");
        // Tally modes carry no items key at all: the totals are the value.
        let mut value = json!({ "outputMode": req.spec.output(), "notes": notes });
        scan.facts.apply(&mut value, true, false);
        return (value, rendered);
    }
    let body = match req.spec.output() {
        SearchOutput::FilesWithMatches => scan
            .counts
            .iter()
            .map(|(f, _)| f.clone())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => scan
            .counts
            .iter()
            .map(|(f, c)| format!("{c}  {f}"))
            .collect::<Vec<_>>()
            .join("\n"),
    };
    let footer = format!("[{}]", scan.facts.total_note());
    let mut header: Vec<String> = notes.iter().map(|n| format!("[{n}]")).collect();
    // Reserve the bounded truncation note before choosing the displayed rows.
    let budget = PAGE_BYTES.saturating_sub(
        text_bytes(&footer) + 162 + header.iter().map(|h| text_bytes(h) + 1).sum::<usize>(),
    );
    let (kept, cut) = cap_lines(&body, budget);
    let kept_files = if kept.is_empty() {
        0
    } else {
        kept.split('\n').count()
    };
    if cut {
        notes.push(format!(
            "listed {kept_files} of {files_matched} files within the {PAGE_BYTES}-byte page budget"
        ));
        header = notes.iter().map(|n| format!("[{n}]")).collect();
    }
    let mut lines = header.clone();
    if kept.is_empty() {
        lines.push(
            if scan.facts.issues.complete() {
                "no files matched"
            } else {
                "no matching files observed; scan incomplete"
            }
            .to_string(),
        );
    } else {
        lines.push(kept.clone());
    }
    if req.spec.output() == SearchOutput::Count {
        lines.push(footer);
    }
    let rendered = lines.join("\n");
    // Tally modes omit the items key entirely: files carry `files`, count
    // carries `counts`, and an empty items array would read as a truthy
    // result to clients that only test presence.
    let mut value = json!({
        "totalMatched": total_matched,
        "filesMatched": files_matched,
        "outputMode": req.spec.output(),
        "notes": notes,
    });
    scan.facts.apply(&mut value, !cut, cut);
    if req.spec.output() == SearchOutput::FilesWithMatches {
        let files: Vec<&str> = kept.split('\n').filter(|l| !l.is_empty()).collect();
        value
            .as_object_mut()
            .unwrap()
            .insert("files".into(), json!(files));
    } else {
        let shown_rows: Vec<Value> = kept
            .split('\n')
            .filter(|l| !l.is_empty())
            .filter_map(|line| {
                let (count, file) = line.split_once("  ")?;
                Some(json!({ "file": file, "count": count.trim().parse::<u64>().ok()? }))
            })
            .collect();
        value
            .as_object_mut()
            .unwrap()
            .insert("counts".into(), json!(shown_rows));
    }
    (value, rendered)
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Entry point: parse, dispatch, paginate.
pub fn search(req: &Value, cursors: &mut CursorStore) -> Result<(Value, String), V2Error> {
    execute_search(parse_request(req)?, cursors, false)
}

/// Only the bounded pipeline can request whole-scan reductions, never raw RPC.
pub fn query_search(
    mut spec: SearchSpec,
    root: &str,
    cursors: &mut CursorStore,
    reduction: Option<SearchReduction>,
) -> Result<(Value, String), V2Error> {
    if let Some(reduction) = reduction {
        spec.before = 0;
        spec.after = 0;
        spec.output = Some(match reduction {
            SearchReduction::Count => SearchOutput::Summary,
            SearchReduction::GroupByPath => SearchOutput::Count,
        });
    }
    execute_search(
        spec.bind(root, None)?,
        cursors,
        reduction == Some(SearchReduction::GroupByPath),
    )
}

fn execute_search(
    req: SearchRequest,
    cursors: &mut CursorStore,
    grouped: bool,
) -> Result<(Value, String), V2Error> {
    let (mut value, rendered) = search_page(&req, cursors, grouped)?;
    value["mode"] = json!(match &req.spec.target {
        SearchTarget::Name(_) => "fuzzy",
        SearchTarget::Path => "glob",
        SearchTarget::Content(ContentQuery::Multi { .. }) => "plain",
        SearchTarget::Content(ContentQuery::Single { mode, .. }) => mode.as_str(),
    });
    if let SearchTarget::Content(query) = &req.spec.target {
        value["caseMode"] = json!(match query {
            ContentQuery::Multi { .. } => "smart-per-literal",
            ContentQuery::Single {
                mode: SearchMode::Regex,
                ..
            } => "regex",
            _ if query.case_insensitive() => "insensitive",
            _ => "sensitive",
        });
    }
    Ok((value, rendered))
}

fn search_page(
    req: &SearchRequest,
    cursors: &mut CursorStore,
    grouped: bool,
) -> Result<(Value, String), V2Error> {
    let root = req.root.clone();

    // Continuations consume stored result pages before any filesystem walk.
    if let Some(id) = &req.spec.cursor {
        let key = search_cursor_key(req);
        let payload = cursors.take(id, &key)?;
        let notes: Vec<String> = payload["notes"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let facts: ScanFacts = serde_json::from_value(payload["facts"].clone()).map_err(|_| {
            V2Error::ecursor("search cursor is missing scan facts", "restart the search")
        })?;
        if !matches!(req.spec.target, SearchTarget::Content(_)) {
            let items = payload["items"].as_array().cloned().unwrap_or_default();
            let total = payload["totalMatched"]
                .as_u64()
                .unwrap_or(items.len() as u64) as usize;
            return listing_page(req, &items, total, notes, &facts, cursors);
        }
        let items: Vec<GrepItem> = payload["items"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .map(|row| GrepItem {
                        file: row["path"].as_str().unwrap_or("").to_string(),
                        line: row["line"].as_u64().unwrap_or(0),
                        col: row["col"].as_u64().unwrap_or(0) as usize,
                        end_line: row["endLine"].as_u64(),
                        end_col: row["endCol"].as_u64().map(|value| value as usize),
                        text_clipped: row["textClipped"].as_bool().unwrap_or(false),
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
        return content_page(req, &items, notes, &facts, key, cursors);
    }

    let start = start_dir(&root, &req.spec.dir);
    let matchers = glob_filters(&req.spec.globs)?;
    let mode = std::env::var("DSH_FORGE_SEARCH_INDEX").unwrap_or_default();
    let indexed_candidates = match &req.spec.target {
        SearchTarget::Content(query) if req.spec.dir.is_none() && mode != "off" => {
            let terms: Vec<&str> = match query {
                ContentQuery::Single {
                    pattern,
                    mode: SearchMode::Plain,
                } => vec![pattern.as_str()],
                ContentQuery::Multi { patterns } => patterns.iter().map(String::as_str).collect(),
                _ => Vec::new(),
            };
            crate::workspace_index::candidate_files(
                &root.to_string_lossy(),
                &terms,
                query.case_insensitive(),
            )
        }
        _ => None,
    };
    let mut files = match indexed_candidates {
        Some(paths) => WalkEntries {
            files: paths
                .into_iter()
                .map(|p| (p, SystemTime::UNIX_EPOCH))
                .collect(),
            issues: ScanIssues::default(),
        },
        None => adaptive_walk(&start, &mode),
    };
    if matches!(req.spec.target, SearchTarget::Name(_)) && !matchers.is_empty() {
        files
            .files
            .retain(|(file, _)| glob_keeps(&matchers, &rel_of(&root, file), file));
    }
    match &req.spec.target {
        SearchTarget::Name(pattern) => {
            search_name(req, pattern, &root, &files.files, &files.issues, cursors)
        }
        SearchTarget::Path => search_path(req, &root, &files.files, &files.issues, cursors),
        SearchTarget::Content(query) => search_content(
            req,
            query,
            &root,
            &files.files,
            &matchers,
            &files.issues,
            cursors,
            grouped,
        ),
    }
}

fn search_cursor_key(req: &SearchRequest) -> String {
    match &req.spec.target {
        SearchTarget::Content(query) => cursor_key(req, &query.key()),
        SearchTarget::Name(pattern) => cursor_key(req, pattern),
        SearchTarget::Path => cursor_key(req, ""),
    }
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
    format!(r#"no file name contains "{pattern}" — fuzzy coincidences only. For contents use search("TODO")."#)
}

/// Fuzzy file-name search with weak-match annotation.
fn search_name(
    req: &SearchRequest,
    pattern: &str,
    root: &Path,
    files: &[(PathBuf, SystemTime)],
    issues: &ScanIssues,
    cursors: &mut CursorStore,
) -> Result<(Value, String), V2Error> {
    let pattern_lower = pattern.to_lowercase();
    let pattern_chars = pattern_lower.chars().count() as f64;
    let mut rows: Vec<(String, f64, &'static str)> = Vec::new();
    for (file, _) in files {
        let rel = rel_of(root, file);
        if let Some((score, kind)) = name_score(&rel, &pattern_lower, pattern_chars) {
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
    let mut display_omitted = 0;
    if rows.is_empty() {
        fallback = true;
        for (file, _) in files {
            let rel = rel_of(root, file);
            if let Some(score) = overlap_score(&rel, pattern) {
                rows.push((rel, score, "overlap"));
            }
        }
        rows.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| path_sort_key(&a.0).cmp(&path_sort_key(&b.0)))
        });
        display_omitted = rows.len().saturating_sub(WEAK_MAX_ITEMS) as u64;
        rows.truncate(WEAK_MAX_ITEMS);
    }
    let total_matched = rows.len() + display_omitted as usize;
    let facts = ScanFacts {
        matched: total_matched as u64,
        files_matched: total_matched,
        issues: issues.clone(),
        display_omitted,
        ..ScanFacts::default()
    };
    let take = req.spec.limit().min(rows.len());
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
    if let Some(note) = issues.note() {
        push_note(&mut notes, &mut header, note);
    }
    if display_omitted > 0 {
        push_note(
            &mut notes,
            &mut header,
            format!("{display_omitted} lower-ranked overlap candidates not retained or paged"),
        );
    }
    if kept.is_empty() {
        if pattern.chars().any(|c| matches!(c, '*' | '?' | '[')) {
            push_note(
                &mut notes,
                &mut header,
                GLOB_LOOKING_PATTERN_NOTE.to_string(),
            );
        }
        let walk = absence::walk_for_name(root, &absence::literal_needle(pattern));
        if let Some(note) = absence::explain_absence(root, pattern, Some(&walk)) {
            push_note(&mut notes, &mut header, note);
        }
        notes.push(
            if issues.complete() {
                "no files matched"
            } else {
                "no matching files observed; scan incomplete"
            }
            .to_string(),
        );
        let mut value = json!({ "items": [], "notes": notes });
        facts.apply(&mut value, true, false);
        return Ok((value, header.join("\n")));
    }
    if fallback
        || weak_name_match(
            pattern,
            &kept
                .iter()
                .map(|(p, s, _)| (p.clone(), *s))
                .collect::<Vec<_>>(),
        )
    {
        push_note(&mut notes, &mut header, weak_note_text(pattern));
        // A weak page runs the absence walk too: a directory named like the
        // needle is the evidence that fixes the call (old ff_find behavior).
        let needle = absence::literal_needle(pattern);
        if !needle.is_empty() {
            let walk = absence::walk_for_name(root, &needle);
            if let Some(note) = absence::explain_absence(root, pattern, Some(&walk)) {
                push_note(&mut notes, &mut header, note);
            }
        }
    }
    if pattern.chars().any(|c| matches!(c, '*' | '?' | '[')) {
        push_note(
            &mut notes,
            &mut header,
            GLOB_LOOKING_PATTERN_NOTE.to_string(),
        );
    }
    let value_items: Vec<Value> = rows
        .iter()
        .map(|(path, score, kind)| json!({ "path": path, "score": score, "match": kind }))
        .collect();
    listing_page(req, &value_items, total_matched, notes, &facts, cursors)
}

/// Glob path listing (globset semantics, `!` excludes, newest first).
fn search_path(
    req: &SearchRequest,
    root: &Path,
    files: &[(PathBuf, SystemTime)],
    issues: &ScanIssues,
    cursors: &mut CursorStore,
) -> Result<(Value, String), V2Error> {
    let matchers = glob_filters(&req.spec.globs)?;
    let mut rels: Vec<(String, SystemTime)> = Vec::new();
    for (file, modified) in files {
        let rel = rel_of(root, file);
        if !glob_keeps(&matchers, &rel, file) {
            continue;
        }
        rels.push((rel, *modified));
    }
    // Old glob order: newest first, then host-equal path order.
    rels.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| path_sort_key(&a.0).cmp(&path_sort_key(&b.0)))
    });
    let total_matched = rels.len();
    let facts = ScanFacts {
        matched: total_matched as u64,
        files_matched: total_matched,
        issues: issues.clone(),
        ..ScanFacts::default()
    };
    let notes: Vec<String> = issues.note().into_iter().collect();
    let kept: Vec<String> = rels.iter().map(|(rel, _)| rel.clone()).collect();
    let mut header: Vec<String> = notes.iter().map(|note| format!("[{note}]")).collect();
    if kept.is_empty() {
        let needle = req.spec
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
        header.push(
            if issues.complete() {
                "no files matched"
            } else {
                "no matching files observed; scan incomplete"
            }
            .to_string(),
        );
        let mut value = json!({ "items": [], "notes": notes });
        facts.apply(&mut value, true, false);
        return Ok((value, header.join("\n")));
    }
    let items: Vec<Value> = kept.iter().map(|path| json!({ "path": path })).collect();
    listing_page(req, &items, total_matched, notes, &facts, cursors)
}

/// Name/path lists use the same rendered budget and cursor store as content.
fn listing_page(
    req: &SearchRequest,
    items: &[Value],
    total: usize,
    notes: Vec<String>,
    facts: &ScanFacts,
    cursors: &mut CursorStore,
) -> Result<(Value, String), V2Error> {
    let header: Vec<String> = notes
        .iter()
        .map(|n| {
            if n.starts_with('[') {
                n.clone()
            } else {
                format!("[{n}]")
            }
        })
        .collect();
    let render = |slice: &[Value]| {
        if matches!(req.spec.target, SearchTarget::Name(_)) {
            let rows: Vec<FindItem> = slice
                .iter()
                .map(|item| FindItem {
                    path: item["path"].as_str().unwrap_or("").to_string(),
                    match_kind: item["match"].as_str().unwrap_or("").to_string(),
                    git: String::new(),
                    modified: String::new(),
                })
                .collect();
            render_find_items(&rows, &header)
        } else {
            let rows: Vec<String> = slice
                .iter()
                .map(|item| item["path"].as_str().unwrap_or("").to_string())
                .collect();
            crate::render::render_path_items(&rows, &header)
        }
    };
    let reserve = continuation_footer("forge_c18446744073709551615");
    let candidates = &items[..req.spec.limit().min(items.len())];
    let take = output_fit(
        candidates,
        |slice| {
            let mut text = render(slice);
            if slice.len() < items.len() {
                text.push_str(&reserve);
            }
            text
        },
        PAGE_BYTES,
    );
    if take == 0 && !items.is_empty() {
        return Err(V2Error::epage(
            "one path and its notes exceed the search page budget",
            "narrow the path or name pattern",
        ));
    }
    let mut rendered = render(&items[..take]);
    let mut value = json!({ "items": items[..take], "totalMatched": total, "notes": notes });
    facts.apply(&mut value, take == items.len(), false);
    if take < items.len() {
        let payload = json!({ "items": items[take..], "totalMatched": total, "notes": notes, "facts": facts });
        let cursor = cursors.put(search_cursor_key(req), payload)?;
        rendered.push_str(&continuation_footer(&cursor));
        value
            .as_object_mut()
            .unwrap()
            .insert("nextCursor".into(), json!(cursor));
    }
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
    fn serial_and_parallel_walk_select_the_same_paths_including_nested_ignores() {
        let root = temp_root("parallel-ignore");
        std::fs::write(root.join(".gitignore"), "build/\n*.tmp\n").unwrap();
        for dir in ["src", "src/子", "build", ".git", "test", ".hidden"] {
            let sub = root.join(dir);
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join(".ignore"), "ignored.rs\n").unwrap();
            for name in ["ok.rs", "ignored.rs", "junk.tmp", "é.rs"] {
                std::fs::write(sub.join(name), "fn main() {}\n").unwrap();
            }
        }
        let collect = |parallel| {
            let mut walk = walk_entries(&root, parallel);
            assert!(walk.issues.complete());
            walk.files.sort();
            walk.files
        };
        let files = collect(false);
        assert_eq!(files, collect(true));
        assert!(files.iter().any(|(p,_)| p.ends_with("é.rs")));
        assert!(!files.iter().any(|(p,_)|p.ends_with("ignored.rs") || p.starts_with(root.join("build"))));
        let _ = std::fs::remove_dir_all(root);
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
        let out = search(
            &req(&root, json!({ "what": "name", "pattern": "guidance" })),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(out.0["items"][0]["path"], json!("guidance.ts"));
        assert_eq!(out.0["totalMatched"], json!(2));
        assert!(!out.1.contains("fuzzy coincidences"), "{}", out.1);
        // Weak: a classic typo ("utls" -> utils.py) matches only as
        // subsequence, no row contains the query literally.
        let out = search(
            &req(&root, json!({ "what": "name", "pattern": "utls" })),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(out.0["totalMatched"], json!(1));
        assert!(out.1.contains("fuzzy coincidences only"), "{}", out.1);
        // Glob-looking pattern gets the steer even with hits.
        let out = search(
            &req(&root, json!({ "what": "name", "pattern": "*.ts" })),
            &mut cursors,
        )
        .unwrap();
        assert!(out.1.contains(r#"files("src/*.ts")"#), "{}", out.1);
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
        let out = search(
            &req(&root, json!({ "what": "name", "pattern": "genout" })),
            &mut cursors,
        )
        .unwrap();
        assert!(out.1.contains("is a directory"), "{}", out.1);
        assert!(out.1.contains("no file name contains"), "{}", out.1);
        assert!(out.1.contains("other.rs"), "{}", out.1);
        assert!(out.0["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n.as_str().unwrap().contains("no file name contains")));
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
        let out = search(
            &req(&root, json!({ "what": "name", "pattern": "forgewok" })),
            &mut cursors,
        )
        .unwrap();
        let items = out.0["items"].as_array().unwrap();
        assert!(!items.is_empty(), "{}", out.1);
        // Literal rows would be impossible here: nothing contains the query.
        assert!(items.iter().all(|i| i["score"].as_f64().unwrap() < 150.0));
        assert!(out.1.contains("no file name contains"), "{}", out.1);
        assert!(out.0["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n.as_str().unwrap().contains("no file name contains")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn path_search_matches_globs_with_exclusions() {
        let root = temp_root("glob");
        std::fs::create_dir_all(root.join("src/vendor")).unwrap();
        std::fs::create_dir_all(root.join("lib")).unwrap();
        let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let mut newest = time;
        for (name, age) in [
            ("src/a.ts", 3u64),
            ("src/b.ts", 2),
            ("src/vendor/v.ts", 1),
            ("lib/c.ts", 0),
        ] {
            std::fs::write(root.join(name), "x").unwrap();
            let stamp = time + std::time::Duration::from_secs(age);
            newest = stamp;
            std::fs::File::options()
                .write(true)
                .open(root.join(name))
                .unwrap()
                .set_modified(stamp)
                .unwrap();
        }
        let _ = newest;
        let mut cursors = CursorStore::default();
        let out = search(
            &req(
                &root,
                json!({ "what": "path", "globs": ["src/**/*.ts", "!vendor/**"] }),
            ),
            &mut cursors,
        )
        .unwrap();
        let paths: Vec<&str> = out.0["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["path"].as_str().unwrap())
            .collect();
        // Newest first (a.ts carries the largest stamp); vendor excluded.
        assert_eq!(paths, ["src/a.ts", "src/b.ts"]);
        // pattern carries the glob too.
        let out = search(
            &req(&root, json!({ "what": "path", "pattern": "lib/*.ts" })),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(out.0["totalMatched"], json!(1));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn content_search_groups_multi_hits_and_inlines_single_ones() {
        let root = temp_root("grep");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/a.rs"),
            "first\nneedle one\nneedle two\nlast\n",
        )
        .unwrap();
        std::fs::write(root.join("b.rs"), "needle solo\n").unwrap();
        let mut cursors = CursorStore::default();
        let out = search(
            &req(
                &root,
                json!({ "what": "content", "pattern": "needle", "mode": "plain" }),
            ),
            &mut cursors,
        )
        .unwrap();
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
        let out = search(
            &req(
                &root,
                json!({ "what": "content", "pattern": "needle", "mode": "regex" }),
            ),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(out.0["totalMatched"], json!(1), "{}", out.1);
        // Plain with smart case: all-lowercase matches everything.
        let out = search(
            &req(
                &root,
                json!({ "what": "content", "pattern": "needle", "mode": "plain" }),
            ),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(out.0["totalMatched"], json!(3));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn later_literal_survives_a_scattered_subsequence_on_the_same_line() {
        let root = temp_root("later-literal");
        let prefix = format!("f{}", "中".repeat(32));
        std::fs::write(root.join("f.txt"), format!("{prefix}forge_query\n{prefix}forgeXquery\n{prefix}forge__query\n")).unwrap();
        for (mode, count) in [(None,1), (Some("plain"),1), (Some("fuzzy"),2)] {
            let mut query = json!({"what":"content", "pattern":"forge_query"});
            if let Some(mode) = mode {query["mode"] = json!(mode);}
            let (result, _) = search(&req(&root,query), &mut CursorStore::default()).unwrap();
            assert_eq!(result["totalMatched"], count, "{result}");
            assert_eq!(result["items"][0]["line"], 1);
            assert_eq!(result["scanComplete"], true);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn content_search_fuzzy_matches_subsequences() {
        let root = temp_root("fuzzy");
        std::fs::write(root.join("f.txt"), "createreadtool\ncreate tool\nnothing\n").unwrap();
        let mut cursors = CursorStore::default();
        let out = search(
            &req(&root, json!({ "what": "content", "pattern": "createtool", "mode":"fuzzy" })),
            &mut cursors,
        )
        .unwrap();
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
        let out = search(
            &req(&root, json!({ "what": "content", "pattern": pattern, "mode":"fuzzy" })),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(
            out.0["totalMatched"],
            json!(0),
            "fuzzy must drop the scattered match: {}",
            out.1
        );
        assert!(out.1.contains("no matches"), "{}", out.1);
        // plain searches the same long line untouched (literal absent -> 0).
        let out = search(
            &req(
                &root,
                json!({ "what": "content", "pattern": pattern, "mode": "plain" }),
            ),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(out.0["totalMatched"], json!(0));
        // A compact occurrence inside the span cap is still a real fuzzy hit,
        // even on the same long line.
        let compact_line = "zzqq_totally_absent_token ".repeat(30);
        std::fs::write(root.join("huge.txt"), format!("prologue\n{compact_line}\n")).unwrap();
        let out = search(
            &req(&root, json!({ "what": "content", "pattern": pattern, "mode":"fuzzy" })),
            &mut cursors,
        )
        .unwrap();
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
        let out = search(
            &req(&root, json!({ "what": "content", "pattern": needle, "mode":"fuzzy" })),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(
            out.0["totalMatched"],
            json!(0),
            "fuzzy skips >10k-char lines: {}",
            out.1
        );
        let out = search(
            &req(
                &root,
                json!({ "what": "content", "pattern": needle, "mode": "plain" }),
            ),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(out.0["totalMatched"], json!(1), "{}", out.1);
        let out = search(
            &req(
                &root,
                json!({ "what": "content", "pattern": "noise", "mode": "plain" }),
            ),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(
            out.0["totalMatched"],
            json!(1),
            "plain still searches long lines: {}",
            out.1
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn content_search_multi_literal_or_matches_any() {
        let root = temp_root("multi");
        std::fs::write(root.join("f.txt"), "alpha\nbeta\ngamma\n").unwrap();
        let mut cursors = CursorStore::default();
        let out = search(
            &req(
                &root,
                json!({ "what": "content", "patterns": ["alpha", "gamma"] }),
            ),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(out.0["totalMatched"], json!(2));
        let err = search(
            &req(&root, json!({ "what": "content", "patterns": ["solo"] })),
            &mut cursors,
        )
        .unwrap_err();
        assert_eq!(err.code, "EPARAM");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn aggregate_counts_exceed_display_cap_and_survive_content_pages() {
        let root = temp_root("full-count");
        std::fs::write(root.join("hits.txt"), "needle\n".repeat(2001)).unwrap();
        std::fs::write(root.join("outside.txt"), "needle\n").unwrap();
        let mut cursors = CursorStore::default();
        for mode in ["summary", "count"] {
            let (value, rendered) = search(&req(&root, json!({
                "what": "content", "rel": "hits.txt", "pattern": "needle", "mode": "plain", "outputMode": mode,
            })), &mut cursors).unwrap();
            assert_eq!(value["totalMatched"], 2001);
            assert_eq!(value["matchedObserved"], 2001);
            assert_eq!(value["matchedTotal"], 2001);
            assert_eq!(value["scanComplete"], true);
            assert_eq!(value["skipReasons"], json!({}));
            assert_eq!(value["pageComplete"], true);
            assert_eq!(value["displayTruncated"], false);
            if mode == "count" {
                assert_eq!(value["counts"][0]["count"], 2001);
            }
            assert!(rendered.contains("2001"), "{rendered}");
        }
        let (value, _) = search(&req(&root, json!({
            "what": "content", "rel": "hits.txt", "pattern": "^", "mode": "regex", "outputMode": "summary",
        })), &mut cursors).unwrap();
        assert_eq!(
            value["matchedTotal"], 2001,
            "a final newline is not an extra matching line"
        );
        let mut request = req(
            &root,
            json!({
                "what": "content", "rel": "hits.txt", "pattern": "needle", "mode": "plain", "limit": 500,
            }),
        );
        let mut shown = 0;
        loop {
            let (value, rendered) = search(&request, &mut cursors).unwrap();
            assert_eq!(value["matchedTotal"], 2001);
            assert_eq!(value["totalMatched"], 2001);
            assert_eq!(value["scanComplete"], true);
            assert_eq!(value["displayTruncated"], true);
            assert!(
                rendered.contains("1 further matching line(s) counted but not retained or paged")
            );
            assert!(rendered.len() <= PAGE_BYTES);
            shown += value["items"].as_array().unwrap().len();
            if let Some(cursor) = value.get("nextCursor") {
                assert_eq!(value["pageComplete"], false);
                request["cursor"] = cursor.clone();
            } else {
                assert_eq!(value["pageComplete"], true);
                break;
            }
        }
        assert_eq!(shown, 2000);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scan_gaps_are_lower_bounds_in_all_modes_and_on_continuations() {
        let root = temp_root("scan-gaps");
        std::fs::write(root.join("ok.txt"), "needle\nneedle\n").unwrap();
        std::fs::write(root.join("no-hit.txt"), "unrelated\n").unwrap();
        std::fs::write(root.join("nul.bin"), b"needle\0").unwrap();
        std::fs::write(root.join("invalid.txt"), b"needle\xff").unwrap();
        std::fs::File::create(root.join("oversized.txt"))
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        let mut cursors = CursorStore::default();
        for mode in ["summary", "count", "files_with_matches", "content"] {
            let mut request = req(
                &root,
                json!({
                    "what": "content", "pattern": "needle", "mode": "plain", "outputMode": mode, "limit": 1,
                }),
            );
            loop {
                let (value, rendered) = search(&request, &mut cursors).unwrap();
                assert_eq!(value["scanComplete"], false);
                assert_eq!(value["matchedObserved"], 2);
                assert_eq!(value["totalMatched"], 2);
                assert!(value.get("matchedTotal").is_none());
                assert_eq!(
                    value["skipReasons"],
                    json!({ "binaryNul": 1, "invalidUtf8": 1, "oversized": 1 })
                );
                assert!(rendered.contains("scan incomplete"), "{rendered}");
                assert!(rendered.contains("lower bounds"), "{rendered}");
                if let Some(cursor) = value.get("nextCursor") {
                    request["cursor"] = cursor.clone();
                } else {
                    break;
                }
            }
        }
        // A file disappearing after enumeration is a read gap, not zero matches.
        let missing = root.join("missing.txt");
        let matcher = grep_regex::RegexMatcher::new("needle").unwrap();
        let overlay = overlay_from(&root, None).unwrap();
        let scan = scan_tree(
            &root,
            &[(missing.clone(), SystemTime::UNIX_EPOCH)],
            &[],
            &overlay,
            &matcher,
            0,
            0,
            None,
            false,
            false,
            &ScanIssues::default(),
            None,
        );
        let request = parse_request(&req(
            &root,
            json!({ "what": "content", "pattern": "needle", "outputMode": "summary" }),
        ))
        .unwrap();
        let (value, rendered) = tally_page(&request, &scan);
        assert_eq!(value["skipReasons"]["readError"], 1);
        assert_eq!(value["scanComplete"], false);
        assert!(value.get("matchedTotal").is_none());
        assert!(rendered.contains("at least 0"));
        // An unreadable/nonexistent walk root must not silently search its parent.
        let (value, rendered) = search(&req(&root, json!({
            "what": "content", "rel": "missing.txt", "pattern": "needle", "mode": "plain", "outputMode": "summary",
        })), &mut cursors).unwrap();
        assert_eq!(value["skipReasons"]["walkError"], 1);
        assert_eq!(value["matchedObserved"], 0);
        assert!(value.get("matchedTotal").is_none());
        assert!(rendered.contains("scan incomplete"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn multiline_match_coordinates_and_context_preserve_source_bytes() {
        let root = temp_root("multiline-context");
        std::fs::write(
            root.join("f.txt"),
            "before\r\n甲 alpha\r\nbeta tail\r\nafter\r\n",
        )
        .unwrap();
        let mut cursors = CursorStore::default();
        let (value, rendered) = search(&req(&root, json!({
            "what": "content", "pattern": "alpha\\r?\\nbeta", "mode": "regex", "multiline": true,
            "before": 1, "after": 1,
        })), &mut cursors).unwrap();
        assert_eq!(value["matchedTotal"], 1);
        let item = &value["items"][0];
        assert_eq!(item["line"], 2);
        assert_eq!(item["endLine"], 3);
        assert_eq!(item["col"], 4);
        assert_eq!(item["endCol"], 4);
        assert_eq!(item["text"], "alpha\r\nbeta");
        assert_eq!(item["textClipped"], false);
        assert_eq!(
            item["context"],
            json!([{ "line": 1, "text": "before" }, { "line": 4, "text": "after" }])
        );
        assert!(rendered.contains("f.txt:2:4-3:4"));
        assert_eq!(value["displayTruncated"], false);
        // A literal ending at a newline keeps the exclusive endpoint but its
        // following context begins on the next physical line, not one later.
        let (value, _) = search(&req(&root, json!({
            "what": "content", "pattern": "alpha\r\n", "mode": "plain", "multiline": true, "after": 1,
        })), &mut cursors).unwrap();
        assert_eq!(value["items"][0]["endLine"], 3);
        assert_eq!(value["items"][0]["endCol"], 0);
        assert_eq!(value["items"][0]["context"][0]["line"], 3);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn multiline_counts_matches_while_default_counts_matching_lines() {
        let root = temp_root("multiline-counts");
        std::fs::write(root.join("f.txt"), "aa aa\nbb\naa\nbb\n").unwrap();
        let mut cursors = CursorStore::default();
        for output in ["content", "count", "summary"] {
            let (value, _) = search(&req(&root, json!({
                "what": "content", "pattern": "aa", "mode": "plain", "multiline": true, "outputMode": output,
            })), &mut cursors).unwrap();
            assert_eq!(value["matchedTotal"], 3);
            if output == "count" {
                assert_eq!(value["counts"][0]["count"], 3);
            }
            if output == "content" {
                assert_eq!(value["items"][0]["col"], 0);
                assert_eq!(value["items"][1]["col"], 3);
                assert_eq!(value["items"][2]["line"], 3);
            }
        }
        let (value, _) = search(&req(&root, json!({ "what": "content", "pattern": "aa", "mode": "plain", "outputMode": "summary" })), &mut cursors).unwrap();
        assert_eq!(value["matchedTotal"], 2);
        let (value, _) = search(
            &req(
                &root,
                json!({ "what": "content", "pattern": "aa\\nbb", "mode": "regex" }),
            ),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(value["matchedTotal"], 0);
        let (value, _) = search(&req(&root, json!({ "what": "content", "pattern": "aa\\nbb", "mode": "regex", "multiline": true })), &mut cursors).unwrap();
        assert_eq!(value["matchedTotal"], 2);
        // Overlapping candidates are not multiple matches; empty matches use
        // the matcher iterator's progress rule rather than a custom loop.
        let (value, _) = search(&req(&root, json!({ "what": "content", "pattern": "a{1,2}", "mode": "regex", "multiline": true, "outputMode": "summary" })), &mut cursors).unwrap();
        assert_eq!(value["matchedTotal"], 3);
        let (value, _) = search(&req(&root, json!({ "what": "content", "pattern": "\\A|\\z", "mode": "regex", "multiline": true, "outputMode": "summary" })), &mut cursors).unwrap();
        assert_eq!(value["matchedTotal"], 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn multiline_totals_survive_display_caps_and_cursor_pages() {
        let root = temp_root("multiline-pages");
        std::fs::write(root.join("f.txt"), "start\nend\n".repeat(2001)).unwrap();
        let mut cursors = CursorStore::default();
        for output in ["summary", "count"] {
            let (value, rendered) = search(&req(&root, json!({
                "what": "content", "pattern": "start\\nend", "mode": "regex", "multiline": true, "outputMode": output,
            })), &mut cursors).unwrap();
            assert_eq!(value["matchedTotal"], 2001);
            assert_eq!(value["displayTruncated"], false);
            assert!(rendered.contains("non-overlapping matches"));
        }
        let mut request = req(
            &root,
            json!({
                "what": "content", "pattern": "start\\nend", "mode": "regex", "multiline": true, "limit": 500,
            }),
        );
        let mut shown = 0u64;
        loop {
            let (value, rendered) = search(&request, &mut cursors).unwrap();
            assert_eq!(value["matchedTotal"], 2001);
            assert_eq!(value["scanComplete"], true);
            assert_eq!(value["displayTruncated"], true);
            assert!(rendered.contains("1 further non-overlapping match(es)"));
            assert!(rendered.len() <= PAGE_BYTES);
            for item in value["items"].as_array().unwrap() {
                assert_eq!(item["line"], shown * 2 + 1);
                assert_eq!(item["endLine"], shown * 2 + 2);
                assert_eq!(item["endCol"], 3);
                shown += 1;
            }
            if let Some(cursor) = value.get("nextCursor") {
                assert_eq!(value["pageComplete"], false);
                let mut changed = request.clone();
                changed["multiline"] = json!(false);
                changed["cursor"] = cursor.clone();
                assert_eq!(search(&changed, &mut cursors).unwrap_err().code, "ECURSOR");
                request["cursor"] = cursor.clone();
            } else {
                assert_eq!(value["pageComplete"], true);
                break;
            }
        }
        assert_eq!(shown, 2000);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn multiline_oversized_excerpt_and_invalid_modes_are_explicit() {
        let root = temp_root("multiline-clip");
        std::fs::write(
            root.join("f.txt"),
            format!("BEGIN\n{}\nEND", "中".repeat(20000)),
        )
        .unwrap();
        let mut cursors = CursorStore::default();
        let request = req(
            &root,
            json!({ "what": "content", "pattern": "(?s)BEGIN.*END", "mode": "regex", "multiline": true }),
        );
        let (value, rendered) = search(&request, &mut cursors).unwrap();
        assert_eq!(value["matchedTotal"], 1);
        assert_eq!(value["scanComplete"], true);
        assert_eq!(value["pageComplete"], true);
        assert_eq!(value["displayTruncated"], true);
        assert_eq!(value["items"][0]["textClipped"], true);
        assert_eq!(value["items"][0]["endLine"], 3);
        assert_eq!(value["items"][0]["endCol"], 3);
        assert!(rendered.contains("excerpt(s) clipped"));
        assert!(rendered.len() < PAGE_BYTES);
        for body in [
            json!({ "what": "content", "pattern": "start", "multiline": true }),
            json!({ "what": "content", "pattern": "start", "mode": "fuzzy", "multiline": true }),
            json!({ "what": "content", "patterns": ["start", "end"], "multiline": true }),
            json!({ "what": "path", "pattern": "*", "multiline": true }),
            json!({ "what": "content", "pattern": "start", "mode": "regex", "multiline": "true" }),
        ] {
            assert_eq!(
                search(&req(&root, body), &mut cursors).unwrap_err().code,
                "EPARAM"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn content_search_output_modes() {
        let root = temp_root("modes");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "hit\nhit\nhit\n").unwrap();
        std::fs::write(root.join("b.rs"), "hit\n").unwrap();
        let mut cursors = CursorStore::default();
        let out = search(
            &req(
                &root,
                json!({ "what": "content", "pattern": "hit", "outputMode": "files_with_matches" }),
            ),
            &mut cursors,
        )
        .unwrap();
        assert!(out.1.contains("src/a.rs"), "{}", out.1);
        assert!(out.1.contains("b.rs"), "{}", out.1);
        assert!(
            out.0.get("items").is_none(),
            "tally modes omit items: {}",
            out.0
        );
        let out = search(
            &req(
                &root,
                json!({ "what": "content", "pattern": "hit", "outputMode": "count" }),
            ),
            &mut cursors,
        )
        .unwrap();
        assert!(out.1.contains("3  src/a.rs"), "{}", out.1);
        assert!(out.1.contains("1  b.rs"), "{}", out.1);
        assert!(out.1.contains("[4 match(es) in 2 file(s)]"), "{}", out.1);
        assert!(
            out.0.get("items").is_none(),
            "tally modes omit items: {}",
            out.0
        );
        assert_eq!(out.0["counts"][0]["count"], json!(3));
        let out = search(
            &req(
                &root,
                json!({ "what": "content", "pattern": "hit", "outputMode": "summary" }),
            ),
            &mut cursors,
        )
        .unwrap();
        assert!(out.1.contains("4 match(es) in 2 file(s)"), "{}", out.1);
        assert!(
            out.0.get("items").is_none(),
            "tally modes omit items: {}",
            out.0
        );
        assert_eq!(out.0["totalMatched"], json!(4));
        // Tally modes refuse context.
        let err = search(
            &req(
                &root,
                json!({ "what": "content", "pattern": "hit", "outputMode": "count", "before": 2 }),
            ),
            &mut cursors,
        )
        .unwrap_err();
        assert_eq!(err.code, "EPARAM");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn content_search_context_lines_preserve_mode() {
        let root = temp_root("ctx");
        std::fs::write(root.join("f.txt"), "top\nneedle here\nbottom\n").unwrap();
        let mut cursors = CursorStore::default();
        let out = search(&req(&root, json!({ "what": "content", "pattern": "needle", "mode": "plain", "before": 1, "after": 1 })), &mut cursors).unwrap();
        assert!(out.1.contains("f.txt:2: needle here"), "{}", out.1);
        assert!(out.1.contains("1 | top"), "{}", out.1);
        assert!(out.1.contains("3 | bottom"), "{}", out.1);
        let item = &out.0["items"][0];
        assert_eq!(item["context"][0]["line"], json!(1));
        let out = search(
            &req(
                &root,
                json!({ "what": "content", "pattern": "needle", "mode": "fuzzy", "before": 1 }),
            ),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(out.0["mode"], "fuzzy");
        assert_eq!(out.0["items"][0]["context"][0]["line"], 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn content_modes_and_case_do_not_depend_on_presentation_or_other_terms() {
        let root = temp_root("literal-default");
        std::fs::write(root.join("f.txt"), "abc\naXbYc\nABC\nAXBYC\nDEF\ndef\nKEY\na.c\n").unwrap();
        let mut cursors = CursorStore::default();
        for (args, mode, lines) in [
            (json!({"pattern":"abc"}), "plain", vec![1, 3]),
            (json!({"pattern":"abc","mode":"plain"}), "plain", vec![1, 3]),
            (json!({"pattern":"abc","mode":"fuzzy"}), "fuzzy", vec![1, 2, 3, 4]),
            (json!({"pattern":"a.c","mode":"regex"}), "regex", vec![1, 8]),
            (json!({"patterns":["abc","DEF"]}), "plain", vec![1, 3, 5]),
            (json!({"patterns":["DEF","abc"]}), "plain", vec![1, 3, 5]),
            (json!({"patterns":["a.c","key","DEF"]}), "plain", vec![5, 7, 8]),
        ] {
            for context in [0, 1] {
                let mut input = args.clone();
                input["what"] = json!("content");
                input["before"] = json!(context);
                input["after"] = json!(context);
                let (value, _) = search(&req(&root, input), &mut cursors).unwrap();
                assert_eq!(value["mode"], mode);
                assert_eq!(value["items"].as_array().unwrap().iter()
                    .map(|row| row["line"].as_u64().unwrap()).collect::<Vec<_>>(), lines, "{args}");
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn content_search_cursor_pages_the_rest_and_stales_on_change() {
        let root = temp_root("cursor");
        let body: String = (0..300)
            .map(|i| format!("needle {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(root.join("big.txt"), &body).unwrap();
        let mut cursors = CursorStore::default();
        let first = search(
            &req(
                &root,
                json!({ "what": "content", "pattern": "needle", "mode": "plain", "limit": 50 }),
            ),
            &mut cursors,
        )
        .unwrap();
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
        assert_eq!(
            out.0["totalMatched"],
            json!(0),
            "pre-write bytes must not surface: {}",
            out.1
        );
        let overlay = json!({ root.join("src/a.rs").to_string_lossy(): "sha" });
        let out = search(&req(&root, json!({ "what": "content", "pattern": "marker", "mode": "plain", "overlay": overlay })), &mut cursors).unwrap();
        assert_eq!(out.0["totalMatched"], json!(1));
        assert!(
            out.1
                .contains("live content of file(s) written by this session"),
            "{}",
            out.1
        );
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
        let out = search(
            &req(
                &root,
                json!({ "what": "content", "pattern": "zzz-absent", "mode": "plain" }),
            ),
            &mut cursors,
        )
        .unwrap();
        assert!(out.1.contains("no matches"), "{}", out.1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn per_file_cap_is_reported_not_hidden() {
        let root = temp_root("cap");
        let body: String = (0..GREP_MAX_MATCHES_PER_FILE + 50)
            .map(|i| format!("needle {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(root.join("huge.txt"), &body).unwrap();
        let mut cursors = CursorStore::default();
        let out = search(
            &req(
                &root,
                json!({ "what": "content", "pattern": "needle", "mode": "plain", "limit": 500 }),
            ),
            &mut cursors,
        )
        .unwrap();
        assert!(out.1.contains("per-file cap"), "{}", out.1);
        assert!(out.0["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n.as_str().unwrap().contains("per-file cap")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn name_and_path_pages_fit_the_budget_and_preserve_all_rows() {
        let root = temp_root("listing-pages");
        for i in 0..200 {
            let name = format!("entry-{i:03}-{}.ts", "x".repeat(180));
            std::fs::write(root.join(name), "x").unwrap();
        }
        for (what, pattern) in [("name", "entry"), ("path", "*.ts")] {
            let mut cursors = CursorStore::default();
            let mut request = req(
                &root,
                json!({ "what": what, "pattern": pattern, "limit": 500 }),
            );
            let mut seen = std::collections::BTreeSet::new();
            let mut pages = 0;
            loop {
                let (value, rendered) = search(&request, &mut cursors).unwrap();
                assert!(rendered.len() <= PAGE_BYTES, "{what}: {}", rendered.len());
                assert_eq!(value["totalMatched"], json!(200));
                let rows = value["items"].as_array().unwrap();
                assert!(!rows.is_empty());
                for item in rows {
                    assert!(seen.insert(item["path"].as_str().unwrap().to_string()));
                }
                pages += 1;
                assert!(pages < 10);
                let Some(cursor) = value["nextCursor"].as_str() else {
                    break;
                };
                assert!(rendered.contains(cursor));
                // Query binding still applies to the new listing cursor type.
                let changed = req(
                    &root,
                    json!({ "what": what, "pattern": "changed", "limit": 500, "cursor": cursor }),
                );
                assert_eq!(search(&changed, &mut cursors).unwrap_err().code, "ECURSOR");
                request["cursor"] = json!(cursor);
            }
            assert!(pages > 1);
            assert_eq!(seen.len(), 200);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn content_search_refuses_unbufferable_remainder_before_issuing_a_cursor() {
        let root = temp_root("oversized-cursor");
        let line = format!("needle {}\n", "x".repeat(480));
        let body = line.repeat(1000);
        for i in 0..18 {
            std::fs::write(root.join(format!("f{i}.txt")), &body).unwrap();
        }
        let mut cursors = CursorStore::default();
        let request = req(
            &root,
            json!({ "what": "content", "pattern": "needle", "mode": "plain", "limit": 1 }),
        );
        let err = search(&request, &mut cursors).unwrap_err();
        assert_eq!(err.code, "EPAGE");
        assert!(err.message.contains("no cursor issued"));
        assert!(err.recover.contains("narrow"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn content_search_refuses_a_single_context_group_over_the_page_budget() {
        let root = temp_root("wide-context");
        let context = "中".repeat(500);
        let mut lines = vec![context; 41];
        lines[20] = "needle".into();
        std::fs::write(root.join("f.txt"), lines.join("\n")).unwrap();
        let mut cursors = CursorStore::default();
        let request = req(
            &root,
            json!({ "what": "content", "pattern": "needle", "mode": "plain", "before": 20, "after": 20 }),
        );
        let err = search(&request, &mut cursors).unwrap_err();
        assert_eq!(err.code, "EPAGE");
        assert!(err.recover.contains("context"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn page_budget_limits_rendered_rows() {
        let root = temp_root("budget");
        let body: String = (0..2000)
            .map(|i| format!("needle {} {}", i, "x".repeat(40)))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(root.join("big.txt"), &body).unwrap();
        let mut cursors = CursorStore::default();
        let out = search(
            &req(
                &root,
                json!({ "what": "content", "pattern": "needle", "mode": "plain", "limit": 500 }),
            ),
            &mut cursors,
        )
        .unwrap();
        assert!(
            text_bytes(&out.1) <= PAGE_BYTES,
            "page rendered {} bytes",
            text_bytes(&out.1)
        );
        assert!(
            out.0["nextCursor"].is_string(),
            "a page this big must paginate"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
