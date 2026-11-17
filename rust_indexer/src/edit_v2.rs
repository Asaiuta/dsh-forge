//! Tolerant line-edit engine, a faithful port of src/edit-engine.ts.
//!
//! Contract: all step coordinates refer to the ORIGINAL snapshot; steps are
//! compiled to disjoint original-text ranges, overlap is an error (never
//! guessed), and the result is assembled in one ascending pass. `expect`
//! anchors re-anchor within ±20 lines to the nearest match. First/last
//! anchoring recognizes the classic LLM over-quotation. `N | ` line-number
//! prefixes are stripped only when EVERY non-empty line carries one. Target
//! steps match whole blocks: exact, then trim-tolerant with the replacement
//! re-indented to the actual match. Zero matches return the most similar
//! lines; multiple matches produce candidates for a ticket. Atomic mode only:
//! any step failure aborts the whole batch.

use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Step shapes
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct EditStep {
    pub op: Option<String>,
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub after: Option<i64>,
    pub find: Option<String>,
    pub replace_with: Option<String>,
    pub text: Option<String>,
    pub expect: Option<String>,
    pub inline: bool,
}

impl EditStep {
    /// Parse one step object (camelCase keys, matching the legacy schema).
    pub fn from_value(value: &Value) -> Option<EditStep> {
        let obj = value.as_object()?;
        let get = |key: &str| obj.get(key).filter(|v| !v.is_null());
        let num = |key: &str| get(key).and_then(Value::as_i64);
        let text = |key: &str| get(key).and_then(Value::as_str).map(String::from);
        Some(EditStep {
            op: text("op"),
            start: num("start"),
            end: num("end"),
            after: num("after"),
            find: text("find"),
            replace_with: text("replaceWith"),
            text: text("text"),
            expect: text("expect"),
            inline: get("inline").and_then(Value::as_bool).unwrap_or(false),
        })
    }
    pub fn keys(&self) -> Vec<&'static str> {
        let mut keys = Vec::new();
        if self.op.is_some() { keys.push("op"); }
        if self.start.is_some() { keys.push("start"); }
        if self.end.is_some() { keys.push("end"); }
        if self.after.is_some() { keys.push("after"); }
        if self.find.is_some() { keys.push("find"); }
        if self.replace_with.is_some() { keys.push("replaceWith"); }
        if self.text.is_some() { keys.push("text"); }
        if self.expect.is_some() { keys.push("expect"); }
        if self.inline { keys.push("inline"); }
        keys
    }
}

#[derive(Clone, Debug)]
pub struct StepSuggestion {
    pub line: u32,
    pub score: f64,
    pub text: String,
}

// camelCase on the wire: tickets persist candidates through serde and the
// ticket reply reads them back through the same names the protocol uses
// (startOffset/endOffset); snake_case here silently dropped the inline
// offsets and invalidated every pinned candidate.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepCandidate {
    /// 1-based inclusive original range of the candidate block.
    pub start: u32,
    pub end: u32,
    pub start_offset: Option<usize>,
    pub end_offset: Option<usize>,
}

#[derive(Clone, Debug, Default)]
pub struct StepReport {
    pub index: usize,
    pub op: String,
    /// applied | drifted | failed | skipped
    pub status: String,
    pub drift: Option<i64>,
    pub anchors_preserved: bool,
    pub indent_shifted: bool,
    pub symbol: Option<String>,
    pub reason: Option<String>,
    pub suggestions: Vec<StepSuggestion>,
    pub original_range: Option<StepCandidate>,
    pub new_range: Option<StepCandidate>,
}

impl StepReport {
    pub fn to_value(&self) -> Value {
        let mut out = json!({ "index": self.index, "op": self.op, "status": self.status });
        let obj = out.as_object_mut().unwrap();
        if let Some(drift) = self.drift { obj.insert("drift".into(), json!(drift)); }
        if self.anchors_preserved { obj.insert("anchorsPreserved".into(), json!(true)); }
        if self.indent_shifted { obj.insert("indentShifted".into(), json!(true)); }
        if let Some(sym) = &self.symbol { obj.insert("symbol".into(), json!(sym)); }
        if let Some(reason) = &self.reason { obj.insert("reason".into(), json!(reason)); }
        if !self.suggestions.is_empty() {
            obj.insert("suggestions".into(), json!(self.suggestions.iter().map(|s| json!({"line": s.line, "score": s.score, "text": s.text})).collect::<Vec<_>>()));
        }
        if let Some(range) = &self.original_range {
            obj.insert("originalRange".into(), range_value(range));
        }
        if let Some(range) = &self.new_range {
            obj.insert("newRange".into(), range_value(range));
        }
        out
    }
}

fn range_value(range: &StepCandidate) -> Value {
    let mut out = json!({ "start": range.start, "end": range.end });
    let obj = out.as_object_mut().unwrap();
    if let Some(offset) = range.start_offset { obj.insert("startOffset".into(), json!(offset)); }
    if let Some(offset) = range.end_offset { obj.insert("endOffset".into(), json!(offset)); }
    out
}

#[derive(Debug)]
pub enum EditOutcome {
    Applied { text: String, reports: Vec<StepReport> },
    Failed { reason: String, reports: Vec<StepReport> },
    Ambiguous { step_index: usize, candidates: Vec<StepCandidate>, reason: String, reports: Vec<StepReport> },
}

// ---------------------------------------------------------------------------
// Text helpers
// ---------------------------------------------------------------------------

/// Strip `N | ` line-number prefixes — but only when EVERY non-empty line
/// carries one, so markdown tables and quoted prose survive untouched.
pub fn strip_line_prefixes(block: &str) -> (String, bool) {
    let lines: Vec<&str> = block.split('\n').collect();
    let strip_on = |line: &str| -> Option<String> {
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') { i += 1; }
        if i < bytes.len() && bytes[i] == b'>' {
            i += 1;
            while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') { i += 1; }
        }
        let digits_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() { i += 1; }
        if i == digits_start { return None; }
        let spaces_start = i;
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') { i += 1; }
        if i == spaces_start { return None; } // `\d+[ \t]+` requires a gap
        if i >= bytes.len() || bytes[i] != b'|' { return None; }
        i += 1;
        if i < bytes.len() && bytes[i] == b' ' { i += 1; }
        Some(line[i..].to_string())
    };
    let non_empty_ok = lines.iter().filter(|l| !l.trim().is_empty()).all(|l| strip_on(l).is_some());
    let has_non_empty = lines.iter().any(|l| !l.trim().is_empty());
    if !has_non_empty || !non_empty_ok {
        return (block.to_string(), false);
    }
    let stripped: Vec<String> = lines.iter().map(|l| strip_on(l).map(String::from).unwrap_or_else(|| l.to_string())).collect();
    (stripped.join("\n"), true)
}

fn split_block(block: Option<&str>) -> Vec<String> {
    match block {
        None | Some("") => Vec::new(),
        Some(text) => text.split('\n').map(String::from).collect(),
    }
}

fn leading_whitespace(line: &str) -> String {
    line.chars().take_while(|c| *c == ' ' || *c == '\t').collect()
}

fn shift_indent(lines: Vec<String>, delta: i64, sample_indent: &str) -> Vec<String> {
    if delta == 0 { return lines; }
    lines
        .into_iter()
        .map(|line| {
            if line.trim().is_empty() {
                return line;
            }
            if delta > 0 {
                let head: String = sample_indent.chars().take(delta as usize).collect();
                format!("{head}{line}")
            } else {
                let indent_len = line.len() - line.trim_start().len();
                let cut = ((-delta) as usize).min(indent_len);
                line[cut..].to_string()
            }
        })
        .collect()
}

fn levenshtein(a: &str, b: &str) -> usize {
    let x: Vec<char> = a.chars().collect();
    let y: Vec<char> = b.chars().collect();
    if x == y { return 0; }
    let (rows, cols) = (x.len(), y.len());
    if rows == 0 { return cols; }
    if cols == 0 { return rows; }
    let mut prev: Vec<usize> = (0..=cols).collect();
    let mut curr = vec![0usize; cols + 1];
    for i in 1..=rows {
        curr[0] = i;
        for j in 1..=cols {
            let cost = usize::from(x[i - 1] != y[j - 1]);
            curr[j] = (curr[j - 1] + 1).min(prev[j] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[cols]
}

/// 0..1 similarity on trimmed lines.
pub fn line_similarity(a: &str, b: &str) -> f64 {
    let x = a.trim();
    let y = b.trim();
    if x == y { return 1.0; }
    let max = x.chars().count().max(y.chars().count());
    if max == 0 { return 1.0; }
    1.0 - levenshtein(x, y) as f64 / max as f64
}

/// Diagnose a block that matched nowhere: find where it *almost* matched and
/// name the first line that diverges.
pub fn diagnose_missing_block(lines: &[&str], find_lines: &[String]) -> Option<String> {
    if find_lines.len() < 2 { return None; }
    let anchor = find_lines.iter().position(|l| !l.trim().is_empty())?;
    let mut best: i64 = -1;
    let mut best_score = 0.0f64;
    for (i, line) in lines.iter().enumerate() {
        let score = line_similarity(line, &find_lines[anchor]);
        if score > best_score {
            best_score = score;
            best = i as i64;
        }
    }
    if best < 0 || best_score < 0.6 { return None; }
    let start = best - anchor as i64;
    for (k, want_line) in find_lines.iter().enumerate() {
        let row = start + k as i64;
        if row < 0 || row as usize >= lines.len() {
            return Some(if row < 0 {
                format!("the block runs past the start of the file ({} lines)", lines.len())
            } else {
                format!("the block runs past the end of the file ({} lines)", lines.len())
            });
        }
        let raw = lines[row as usize];
        let want = want_line.trim().to_string();
        let have = raw.trim().to_string();
        if have == want { continue; }
        let where_at = format!("block line {} vs L{}", k + 1, row + 1);
        let actual: String = raw.trim_end_matches('\r').chars().take(160).collect();
        if !want.is_empty() && have.starts_with(&want) {
            return Some(format!("{where_at} is a truncated quote — the file reads \"{actual}\" (quote it in full, or end the block before it)"));
        }
        if !have.is_empty() && want.starts_with(&have) {
            return Some(format!("{where_at} adds text the file does not have — the file reads \"{actual}\""));
        }
        if want.is_empty() || have.is_empty() {
            let what = if have.is_empty() { "a blank line".to_string() } else { format!("\"{actual}\"") };
            return Some(format!("{where_at} disagrees about a blank line — the file has {what}"));
        }
        let want_head: String = want.chars().take(120).collect();
        return Some(format!("{where_at} differs — expected \"{want_head}\", file has \"{actual}\""));
    }
    None
}

fn suggestions_for(lines: &[&str], probe: &str, exclude: &[u32]) -> Vec<StepSuggestion> {
    let mut scored: Vec<StepSuggestion> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if exclude.contains(&((i + 1) as u32)) { continue; }
        let score = line_similarity(line, probe);
        if score >= 0.4 {
            scored.push(StepSuggestion {
                line: (i + 1) as u32,
                score: (score * 100.0).round() / 100.0,
                text: line.chars().take(200).collect(),
            });
        }
    }
    scored.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal).then(a.line.cmp(&b.line)));
    scored.truncate(3);
    scored
}

// ---------------------------------------------------------------------------
// Step normalization & planning
// ---------------------------------------------------------------------------

struct PlannedRange {
    step_index: usize,
    start: usize,
    end: usize,
    lines: Vec<String>,
    report: StepReport,
}

struct PlannedInsert {
    step_index: usize,
    boundary: usize,
    lines: Vec<String>,
    report: StepReport,
}

enum Planned {
    Range(PlannedRange),
    Ranges(Vec<PlannedRange>),
    Insert(PlannedInsert),
    Failed(StepReport),
    Ambiguous { step_index: usize, candidates: Vec<StepCandidate>, report: StepReport },
}

/// A blank string is the filler a strict function-schema upstream writes into
/// every unused step property. It names nothing, so it must not pick a verb or
/// count as a conflicting field — only real text does.
fn present(value: &Option<String>) -> bool {
    value.as_deref().is_some_and(|text| !text.trim().is_empty())
}

pub fn infer_op(step: &EditStep) -> Option<&'static str> {
    if let Some(op) = &step.op {
        return match op.as_str() {
            "replace" | "insert" | "delete" | "target" => Some(match op.as_str() {
                "replace" => "replace",
                "insert" => "insert",
                "delete" => "delete",
                _ => "target",
            }),
            _ => None,
        };
    }
    if present(&step.find) { return Some("target"); }
    if step.after.is_some() { return Some("insert"); }
    if step.start.is_some() {
        return Some(if step.text.is_some() { "replace" } else { "delete" });
    }
    None
}

/// Validate intent before either the line planner or automatic inline matching.
fn step_shape_error(step: &EditStep, op: &str) -> Option<String> {
    let shapes = [
        ("target", "{find:\"old\",replaceWith:\"new\"}"),
        ("replace", "{start:1,text:\"new\"}"),
        ("insert", "{after:0,text:\"new\"}"),
        ("delete", "{start:1}"),
    ];
    let conflicts: &[&str] = match op {
        "target" => &["start", "end", "after", "text"],
        "insert" => &["find", "replaceWith", "start", "end"],
        "delete" => &["find", "replaceWith", "after", "text"],
        _ => &["find", "replaceWith", "after"],
    };
    let has = |key: &str| -> bool {
        match key {
            "op" => step.op.is_some(),
            "start" => step.start.is_some(),
            "end" => step.end.is_some(),
            "after" => step.after.is_some(),
            "find" => present(&step.find),
            "replaceWith" => present(&step.replace_with),
            "text" => step.text.is_some(),
            "expect" => step.expect.is_some(),
            "inline" => step.inline,
            _ => false,
        }
    };
    let mut foreign: Vec<&str> = conflicts.iter().filter(|key| has(key)).copied().collect();
    if op != "target" && step.inline { foreign.push("inline"); }
    let shapes_line = shapes.iter().map(|(_, s)| *s).collect::<Vec<_>>().join(", ");
    if !shapes.iter().any(|(name, _)| *name == op) {
        return Some(format!("a step is one of {shapes_line}"));
    }
    let help = if op == "target" {
        format!("use {}", shapes.iter().find(|(n, _)| *n == op).unwrap().1)
    } else {
        format!("use {}; text matching uses {}", shapes.iter().find(|(n, _)| *n == op).unwrap().1, shapes[0].1)
    };
    if !foreign.is_empty() {
        return Some(format!("{op} cannot use {}; {help}", foreign.join(", ")));
    }
    let mut missing: Vec<String> = Vec::new();
    if op == "target" {
        if !present(&step.find) { missing.push("nonempty find".into()); }
        if step.replace_with.is_none() { missing.push("explicit replaceWith".into()); }
    } else {
        let coordinate = if op == "insert" { "after" } else { "start" };
        if has(coordinate) && step.start.is_none() && step.after.is_none() {
            missing.push(format!("integer `{coordinate}`"));
        } else if !has(coordinate) {
            missing.push(format!("integer `{coordinate}`"));
        }
        if op != "delete" && step.text.is_none() { missing.push("explicit text".into()); }
    }
    if missing.is_empty() {
        return None;
    }
    Some(format!("{op} requires {}; {help}; empty replacement text is allowed", missing.join(" and ")))
}

/// expect drift correction: returns lines moved (0 = in place), or None.
fn reanchor(lines: &[&str], anchor: i64, expect: &str, window: i64) -> Option<i64> {
    let want = expect.trim();
    if anchor >= 1 && (anchor as usize) <= lines.len() && lines[(anchor - 1) as usize].trim() == want {
        return Some(0);
    }
    for r in 1..=window {
        let up = anchor - r;
        if up >= 1 && (up as usize) <= lines.len() && lines[(up - 1) as usize].trim() == want {
            return Some(-r);
        }
        let down = anchor + r;
        if down >= 1 && (down as usize) <= lines.len() && lines[(down - 1) as usize].trim() == want {
            return Some(r);
        }
    }
    None
}

struct TargetMatch {
    candidates: Vec<StepCandidate>,
    /// indent delta measured on the (first) trim-tolerant match.
    indent_delta: i64,
    indent_sample: String,
}

/// Elided-segment helpers (`...` between fixed runs). Module-level so they can
/// recurse without capturing the enclosing scope.
fn seg_fits(lines: &[&str], segments: &[Vec<&String>], start: usize, segment: usize) -> bool {
    let run = &segments[segment];
    start + run.len() <= lines.len() && run.iter().enumerate().all(|(index, line)| lines[start + index].trim() == line.trim())
}

fn seg_extend(
    lines: &[&str],
    segments: &[Vec<&String>],
    start: usize,
    cursor: usize,
    index: usize,
    work: &mut usize,
    candidates: &mut Vec<StepCandidate>,
) {
    if index == segments.len() {
        candidates.push(StepCandidate { start: (start + 1) as u32, end: cursor as u32, start_offset: None, end_offset: None });
        return;
    }
    let mut row = cursor;
    while row < lines.len() && *work < 100_000 && candidates.len() < 100 {
        *work += 1;
        if seg_fits(lines, segments, row, index) {
            seg_extend(lines, segments, start, row + segments[index].len(), index + 1, work, candidates);
        }
        row += 1;
    }
}

fn match_target(lines: &[&str], find_lines: &[String]) -> Result<Option<TargetMatch>, String> {
    if find_lines.is_empty() || find_lines.iter().all(|l| l.trim().is_empty()) {
        return Ok(None);
    }
    let mut candidates: Vec<StepCandidate> = Vec::new();
    let mut indent_delta = 0i64;
    let mut indent_sample = String::new();
    let span = find_lines.len();
    for i in 0..=lines.len().saturating_sub(span) {
        if (0..span).all(|k| lines[i + k] == find_lines[k]) {
            candidates.push(StepCandidate { start: (i + 1) as u32, end: (i + span) as u32, start_offset: None, end_offset: None });
        }
    }
    if !candidates.is_empty() {
        return Ok(Some(TargetMatch { candidates, indent_delta: 0, indent_sample: String::new() }));
    }
    // trim-tolerant pass
    for i in 0..=lines.len().saturating_sub(span) {
        if !(0..span).all(|k| lines[i + k].trim() == find_lines[k].trim()) {
            continue;
        }
        candidates.push(StepCandidate { start: (i + 1) as u32, end: (i + span) as u32, start_offset: None, end_offset: None });
        if candidates.len() == 1 {
            let actual = leading_whitespace(lines[i]);
            let wanted = leading_whitespace(&find_lines[0]);
            indent_delta = actual.chars().count() as i64 - wanted.chars().count() as i64;
            indent_sample = actual;
        }
    }
    if candidates.is_empty() && find_lines.iter().any(|line| ["...", "…"].contains(&line.trim())) {
        let mut segments: Vec<Vec<&String>> = vec![Vec::new()];
        for line in find_lines {
            if ["...", "…"].contains(&line.trim()) {
                segments.push(Vec::new());
            } else {
                segments.last_mut().unwrap().push(line);
            }
        }
        if segments.iter().any(|segment| segment.is_empty()) {
            return Ok(None);
        }
        let mut work = 0usize;
        let mut start = 0usize;
        while start < lines.len() && work < 100_000 && candidates.len() < 100 {
            if seg_fits(lines, &segments, start, 0) {
                seg_extend(lines, &segments, start, start + segments[0].len(), 1, &mut work, &mut candidates);
            }
            start += 1;
        }
        if work >= 100_000 || candidates.len() >= 100 {
            return Err("elided target exceeds candidate/search budget; use a narrower anchor".to_string());
        }
        if let Some(first) = candidates.first() {
            let actual = leading_whitespace(lines[(first.start - 1) as usize]);
            let wanted = leading_whitespace(&find_lines[0]);
            indent_delta = actual.chars().count() as i64 - wanted.chars().count() as i64;
            indent_sample = actual;
        }
    }
    if candidates.is_empty() {
        return Ok(None);
    }
    Ok(Some(TargetMatch { candidates, indent_delta, indent_sample }))
}

pub fn target_candidate_matches(lines: &[&str], find: &str, start: usize, end: usize) -> bool {
    let (text, _) = strip_line_prefixes(find);
    let find_lines = split_block(Some(&text));
    let slice: Vec<&str> = lines[(start - 1).min(lines.len())..end.min(lines.len())].to_vec();
    match match_target(&slice, &find_lines) {
        Ok(Some(m)) => m.candidates.iter().any(|c| c.start == 1 && c.end == (end - start + 1) as u32),
        _ => false,
    }
}

pub enum TargetResolution {
    Unique { start: usize, end: usize, replacement: Vec<String>, indent_shifted: bool },
    Ambiguous { candidates: Vec<StepCandidate> },
    Missing { suggestions: Vec<StepSuggestion> },
    Budget(String),
}

/// Resolve one target step against current content — shared by the planner
/// and by the ticket's pinned-candidate verification.
pub fn resolve_target(lines: &[&str], find: &str, replace_with: &str) -> TargetResolution {
    let (text, _) = strip_line_prefixes(find);
    let find_lines = split_block(Some(&text));
    let matched = match match_target(lines, &find_lines) {
        Ok(m) => m,
        Err(e) => return TargetResolution::Budget(e),
    };
    let Some(matched) = matched else {
        return TargetResolution::Missing { suggestions: suggestions_for(lines, find_lines.first().map(String::as_str).unwrap_or(""), &[]) };
    };
    if matched.candidates.len() > 1 {
        return TargetResolution::Ambiguous { candidates: matched.candidates };
    }
    let (replace_text, _) = strip_line_prefixes(replace_with);
    let mut replacement = split_block(Some(&replace_text));
    let mut indent_shifted = false;
    if matched.indent_delta != 0 && !replacement.is_empty() {
        replacement = shift_indent(replacement, matched.indent_delta, &matched.indent_sample);
        indent_shifted = true;
    }
    TargetResolution::Unique {
        start: matched.candidates[0].start as usize,
        end: matched.candidates[0].end as usize,
        replacement,
        indent_shifted,
    }
}

struct PlanOptions<'a> {
    expect_window: i64,
    pinned_targets: &'a [(usize, StepCandidate)],
}

fn plan_step(lines: &[&str], step: &EditStep, index: usize, options: &PlanOptions) -> Planned {
    let window = options.expect_window;
    let op = infer_op(step);
    let mut report = StepReport { index, op: op.unwrap_or("replace").to_string(), status: "failed".into(), ..Default::default() };
    let Some(op) = op else {
        report.reason = Some("cannot infer op — provide op, or find (target), after (insert), or start (replace/delete)".into());
        return Planned::Failed(report);
    };
    report.op = op.to_string();

    if let Some(shape_error) = step_shape_error(step, op) {
        report.reason = Some(shape_error);
        return Planned::Failed(report);
    }

    if op == "insert" {
        let mut after = step.after.unwrap_or(0);
        if let Some(expect) = &step.expect {
            match reanchor(lines, after, expect, window) {
                None => {
                    let head: String = expect.chars().take(120).collect();
                    report.reason = Some(format!("expect anchor not found within ±{window} of line {after}: \"{head}\""));
                    return Planned::Failed(report);
                }
                Some(drift) => {
                    after += drift;
                    report.drift = Some(drift);
                    report.status = "applied".into();
                }
            }
        }
        if after < 0 || after as usize > lines.len() {
            report.reason = Some(format!("insert boundary {after} outside file (0-{})", lines.len()));
            return Planned::Failed(report);
        }
        report.status = "applied".into();
        let (text, stripped) = strip_line_prefixes(step.text.as_deref().unwrap_or(""));
        let insert_lines = split_block(Some(&text));
        if stripped {
            report.reason = Some(format!("stripped N |  prefixes from {} inserted lines", insert_lines.len()));
        }
        return Planned::Insert(PlannedInsert { step_index: index, boundary: after as usize, lines: insert_lines, report });
    }

    if op == "target" {
        let find_raw = step.find.clone().unwrap_or_default();
        let pins: Vec<&StepCandidate> = options.pinned_targets.iter().filter(|(i, _)| *i == index).map(|(_, c)| c).collect();
        if pins.len() > 1 {
            let mut ops: Vec<PlannedRange> = Vec::new();
            for pin in &pins {
                let single = vec![(index, (*pin).clone())];
                match plan_step(lines, step, index, &PlanOptions { expect_window: window, pinned_targets: &single }) {
                    Planned::Range(inner) => ops.push(inner),
                    other => return other,
                }
            }
            return Planned::Ranges(ops);
        }
        if let Some(pin) = pins.first() {
            let (find_text, _) = strip_line_prefixes(&find_raw);
            let find_lines = split_block(Some(&find_text));
            let still_matches = target_candidate_matches(lines, &find_raw, pin.start as usize, pin.end as usize);
            if !still_matches {
                report.reason = Some(format!("pinned candidate (lines {}-{}) no longer matches current content", pin.start, pin.end));
                return Planned::Failed(report);
            }
            let (replace_text, _) = strip_line_prefixes(step.replace_with.as_deref().unwrap_or(""));
            let mut replacement = split_block(Some(&replace_text));
            let mut indent_shifted = false;
            if !replacement.is_empty() {
                let actual = leading_whitespace(lines[(pin.start - 1) as usize]);
                let wanted = leading_whitespace(&find_lines[0]);
                let delta = actual.chars().count() as i64 - wanted.chars().count() as i64;
                if delta != 0 {
                    replacement = shift_indent(replacement, delta, &actual);
                    indent_shifted = true;
                }
            }
            report.status = "applied".into();
            if indent_shifted { report.indent_shifted = true; }
            return Planned::Range(PlannedRange {
                step_index: index,
                start: pin.start as usize,
                end: pin.end as usize,
                lines: replacement,
                report,
            });
        }
        return match resolve_target(lines, &find_raw, step.replace_with.as_deref().unwrap_or("")) {
            TargetResolution::Budget(e) => {
                report.reason = Some(e);
                Planned::Failed(report)
            }
            TargetResolution::Missing { suggestions } => {
                let (find_text, _) = strip_line_prefixes(&find_raw);
                let find_lines = split_block(Some(&find_text));
                let diagnosis = diagnose_missing_block(lines, &find_lines);
                let head: String = find_lines.first().map(|l| l.trim().chars().take(120).collect()).unwrap_or_default();
                report.reason = Some(match diagnosis {
                    Some(d) => format!("target block not found (exact or trim-tolerant): \"{head}\" — {d}"),
                    None => format!("target block not found (exact or trim-tolerant): \"{head}\""),
                });
                report.suggestions = suggestions;
                Planned::Failed(report)
            }
            TargetResolution::Ambiguous { candidates } => {
                report.reason = Some(format!("target block matches {} locations", candidates.len()));
                Planned::Ambiguous { step_index: index, candidates, report }
            }
            TargetResolution::Unique { start, end, replacement, indent_shifted } => {
                report.status = "applied".into();
                if indent_shifted { report.indent_shifted = true; }
                Planned::Range(PlannedRange { step_index: index, start, end, lines: replacement, report })
            }
        };
    }

    // replace / delete — numbered ranges with optional expect drift correction
    let mut start = step.start.unwrap_or(0);
    let mut end = step.end.unwrap_or(start);
    if end < start {
        report.reason = Some("`end` must be an integer ≥ start".into());
        return Planned::Failed(report);
    }
    if let Some(expect) = &step.expect {
        match reanchor(lines, start, expect, window) {
            None => {
                let head: String = expect.chars().take(120).collect();
                report.reason = Some(format!("expect anchor not found within ±{window} of line {start}: \"{head}\""));
                return Planned::Failed(report);
            }
            Some(drift) if drift != 0 => {
                start += drift;
                end += drift;
                report.drift = Some(drift);
                report.status = "drifted".into();
            }
            Some(_) => report.status = "applied".into(),
        }
    } else {
        report.status = "applied".into();
    }
    if start < 1 || end as usize > lines.len() {
        report.reason = Some(format!("range {start}-{end} outside file (1-{})", lines.len()));
        return Planned::Failed(report);
    }

    let mut replacement: Vec<String> = Vec::new();
    if op == "replace" {
        let (text, stripped) = strip_line_prefixes(step.text.as_deref().unwrap_or(""));
        replacement = split_block(Some(&text));
        // First/last anchoring: the replacement quotes the range's own boundary
        // lines — keep the boundaries, replace only the interior.
        let anchored = replacement.len() >= 2
            && replacement[0].trim() == lines[(start - 1) as usize].trim()
            && replacement[replacement.len() - 1].trim() == lines[(end - 1) as usize].trim();
        if anchored {
            let interior: Vec<String> = replacement[1..replacement.len() - 1].to_vec();
            report.anchors_preserved = true;
            if end - start <= 1 {
                // No interior lines to replace: splice the interior between/after
                // the anchored boundary lines.
                return Planned::Insert(PlannedInsert { step_index: index, boundary: start as usize, lines: interior, report });
            }
            start += 1;
            end -= 1;
            replacement = interior;
        }
        if stripped && report.reason.is_none() {
            report.reason = Some("stripped N |  prefixes".into());
        }
    }
    Planned::Range(PlannedRange { step_index: index, start: start as usize, end: end as usize, lines: replacement, report })
}

// ---------------------------------------------------------------------------
// Overlap validation + assembly
// ---------------------------------------------------------------------------

pub struct EditOptions<'a> {
    pub expect_window: i64,
    pub pinned_targets: &'a [(usize, StepCandidate)],
}

impl<'a> Default for EditOptions<'a> {
    fn default() -> Self {
        EditOptions { expect_window: 20, pinned_targets: &[] }
    }
}

fn apply_line_steps(original_text: &str, steps: &[EditStep], options: &EditOptions) -> EditOutcome {
    // An empty string is ZERO lines (a fresh file), not one empty line.
    let lines: Vec<&str> = if original_text.is_empty() { Vec::new() } else { original_text.split('\n').collect() };
    let line_count = lines.len();
    let mut reports: Vec<StepReport> = Vec::new();
    let mut ranges: Vec<PlannedRange> = Vec::new();
    let mut inserts: Vec<PlannedInsert> = Vec::new();

    for (i, step) in steps.iter().enumerate() {
        let planned = plan_step(&lines, step, i, &PlanOptions { expect_window: options.expect_window, pinned_targets: options.pinned_targets });
        match planned {
            Planned::Failed(report) => {
                let reason = report.reason.clone().unwrap_or_else(|| "unknown error".into());
                reports.push(report);
                return EditOutcome::Failed { reason: format!("step {i} failed: {reason}"), reports };
            }
            Planned::Ambiguous { step_index, candidates, report } => {
                let reason = report.reason.clone().unwrap_or_default();
                reports.push(report);
                return EditOutcome::Ambiguous {
                    step_index,
                    candidates,
                    reason: format!("step {step_index}: {reason} — resend edit with the ticket and a choice"),
                    reports,
                };
            }
            Planned::Ranges(ops) => {
                for mut op in ops {
                    reports.push(std::mem::take(&mut op.report));
                    ranges.push(op);
                }
            }
            Planned::Insert(op) => {
                let boundary = op.boundary;
                if let Some(existing) = inserts.iter().find(|i| i.boundary == boundary) {
                    let mut report = op.report;
                    report.reason = Some(format!(
                        "two insert steps share the same boundary (after line {boundary}: steps {} and {}) — merge them into one insert step whose text joins both blocks with \\n, or move one to a different after=",
                        existing.step_index, op.step_index,
                    ));
                    let reason = report.reason.clone().unwrap_or_default();
                    reports.push(report);
                    return EditOutcome::Failed { reason: format!("step {i} failed: {reason}"), reports };
                }
                reports.push(op.report.clone());
                inserts.push(op);
            }
            Planned::Range(op) => {
                reports.push(op.report.clone());
                ranges.push(op);
            }
        }
    }

    ranges.sort_by_key(|r| (r.start, r.end));
    for window in ranges.windows(2) {
        if window[1].start <= window[0].end {
            let reason = format!(
                "steps {} and {} overlap on lines {}-{}",
                window[0].step_index,
                window[1].step_index,
                window[1].start,
                window[1].end.min(window[0].end),
            );
            return EditOutcome::Failed { reason, reports };
        }
    }
    // An insert that lands inside a replaced range is skipped, not guessed.
    let inside: Vec<usize> = inserts
        .iter()
        .filter(|ins| ranges.iter().any(|r| ins.boundary >= r.start && ins.boundary < r.end))
        .map(|ins| ins.step_index)
        .collect();
    for step_index in inside {
        if let Some(insert) = inserts.iter_mut().find(|i| i.step_index == step_index) {
            insert.report.status = "skipped".into();
            insert.report.reason = Some(format!(
                "insert after line {} (step {step_index}) lands inside another step's range — skipped",
                insert.boundary,
            ));
        }
        if let Some(report) = reports.iter_mut().find(|r| r.index == step_index) {
            report.status = "skipped".into();
        }
    }

    // One ascending pass over the original lines; inserts at boundary B are
    // emitted right before original line B+1 (boundary lineCount = EOF).
    let mut result_lines: Vec<String> = Vec::new();
    let mut skip_until = 0usize;
    for i in 1..=line_count {
        if i <= skip_until {
            continue;
        }
        let before_boundary = i - 1;
        if let Some(position) = inserts.iter().position(|ins| ins.boundary == before_boundary) {
            let start_index = result_lines.len() + 1;
            let insert = &mut inserts[position];
            insert.report.new_range = Some(StepCandidate {
                start: start_index as u32,
                end: (start_index + insert.lines.len().saturating_sub(1)) as u32,
                start_offset: None,
                end_offset: None,
            });
            result_lines.extend(insert.lines.iter().cloned());
        }
        if let Some(position) = ranges.iter().position(|r| r.start == i) {
            let start_index = result_lines.len() + 1;
            let range = &mut ranges[position];
            range.report.original_range = Some(StepCandidate { start: range.start as u32, end: range.end as u32, start_offset: None, end_offset: None });
            range.report.new_range = Some(StepCandidate {
                start: start_index as u32,
                end: (start_index + range.lines.len().saturating_sub(1)) as u32,
                start_offset: None,
                end_offset: None,
            });
            result_lines.extend(range.lines.iter().cloned());
            skip_until = range.end;
            continue;
        }
        result_lines.push(lines[i - 1].to_string());
    }
    if let Some(position) = inserts.iter().position(|ins| ins.boundary == line_count) {
        let start_index = result_lines.len() + 1;
        let tail = &mut inserts[position];
        tail.report.new_range = Some(StepCandidate {
            start: start_index as u32,
            end: (start_index + tail.lines.len().saturating_sub(1)) as u32,
            start_offset: None,
            end_offset: None,
        });
        result_lines.extend(tail.lines.iter().cloned());
    }

    // Skipped inserts keep their diagnostics in the report list.
    EditOutcome::Applied { text: result_lines.join("\n"), reports }
}

/// Character targets share the same original snapshot and overlap contract.
pub fn apply_edit_steps(original_text: &str, steps: &[EditStep], options: &EditOptions) -> EditOutcome {
    // Single-line targets that the block matcher cannot find but the raw text
    // contains verbatim become inline character edits automatically.
    let steps: Vec<EditStep> = steps
        .iter()
        .map(|step| {
            let auto = !step.inline
                && infer_op(step) == Some("target")
                && step_shape_error(step, "target").is_none()
                && step.find.as_deref().is_some_and(|f| !f.contains('\n'))
                && step.replace_with.is_some()
                && matches!(resolve_target(&original_text.split('\n').collect::<Vec<_>>(), step.find.as_deref().unwrap_or(""), step.replace_with.as_deref().unwrap_or("")), TargetResolution::Missing { .. })
                && original_text.contains(step.find.as_deref().unwrap_or(""));
            if auto { EditStep { inline: true, ..step.clone() } } else { step.clone() }
        })
        .collect();
    if !steps.iter().any(|s| s.inline) {
        return apply_line_steps(original_text, &steps, options);
    }
    // Atomic only; whole-line steps plan independently.
    let line_steps: Vec<Option<&EditStep>> = steps.iter().map(|s| if s.inline { None } else { Some(s) }).collect();
    let mut plans: Vec<(usize, usize, String, StepReport)> = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        if !step.inline { continue; }
        let mut report = StepReport { index, op: "target".into(), status: "failed".into(), ..Default::default() };
        if let Some(shape_error) = step_shape_error(step, infer_op(step).unwrap_or("target")) {
            report.reason = Some(shape_error.clone());
            return EditOutcome::Failed { reason: format!("step {index} failed: {shape_error}"), reports: vec![report] };
        }
        let find = step.find.clone().unwrap_or_default();
        let Some(replace_with) = step.replace_with.clone() else {
            report.reason = Some("inline target requires nonempty single-line find and explicit replaceWith".into());
            return EditOutcome::Failed { reason: "inline target requires nonempty single-line find and explicit replaceWith".into(), reports: vec![report] };
        };
        if find.is_empty() || find.contains('\n') {
            report.reason = Some("inline target requires nonempty single-line find and explicit replaceWith".into());
            return EditOutcome::Failed { reason: "inline target requires nonempty single-line find and explicit replaceWith".into(), reports: vec![report] };
        }
        let mut candidates: Vec<StepCandidate> = Vec::new();
        let mut byte_cursor = 0usize;
        while byte_cursor <= original_text.len().saturating_sub(find.len()) {
            let Some(start) = original_text[byte_cursor..].find(&find) else { break };
            let start = byte_cursor + start;
            if candidates.len() >= 100 {
                report.reason = Some("inline target exceeds 100 candidates; use a narrower anchor".into());
                return EditOutcome::Failed { reason: "inline target exceeds 100 candidates; use a narrower anchor".into(), reports: vec![report] };
            }
            let end = start + find.len();
            let line = original_text[..start].split('\n').count() as u32;
            candidates.push(StepCandidate { start: line, end: line, start_offset: Some(start), end_offset: Some(end) });
            byte_cursor = start + 1;
        }
        let pins: Vec<&StepCandidate> = options.pinned_targets.iter().filter(|(i, _)| *i == index).map(|(_, c)| c).collect();
        let selected: Vec<StepCandidate> = if pins.is_empty() {
            candidates.clone()
        } else {
            candidates
                .iter()
                .filter(|c| pins.iter().any(|pin| c.start_offset == pin.start_offset && c.end_offset == pin.end_offset))
                .cloned()
                .collect()
        };
        let ok = if pins.is_empty() { selected.len() == 1 } else { selected.len() == pins.len() };
        if !ok || selected.is_empty() {
            if selected.len() > 1 {
                let count = selected.len();
                return EditOutcome::Ambiguous {
                    step_index: index,
                    candidates: selected,
                    reason: format!("step {index}: inline target matches {count} locations — resend edit with the ticket and a choice"),
                    reports: vec![report],
                };
            }
            report.reason = Some(if pins.is_empty() { "inline target not found at the original coordinates".into() } else { "pinned inline candidates no longer match".into() });
            return EditOutcome::Failed { reason: report.reason.clone().unwrap_or_default(), reports: vec![report] };
        }
        for candidate in &selected {
            plans.push((
                candidate.start_offset.unwrap_or(0),
                candidate.end_offset.unwrap_or(0),
                replace_with.clone(),
                StepReport { status: "applied".into(), original_range: Some(candidate.clone()), ..report.clone() },
            ));
        }
    }
    // Compile line steps independently against the same original snapshot.
    for (index, maybe_step) in line_steps.iter().enumerate() {
        let Some(step) = maybe_step else { continue };
        let pins: Vec<(usize, StepCandidate)> = options
            .pinned_targets
            .iter()
            .filter(|(i, _)| *i == index)
            .map(|(_, c)| (0usize, c.clone()))
            .collect();
        let outcome = apply_line_steps(original_text, std::slice::from_ref(step), &EditOptions { expect_window: options.expect_window, pinned_targets: &pins });
        match outcome {
            EditOutcome::Failed { reason, reports } => {
                return EditOutcome::Failed { reason, reports: reports.into_iter().map(|r| StepReport { index, ..r }).collect() };
            }
            EditOutcome::Ambiguous { step_index: _, candidates, reason, mut reports } => {
                for r in reports.iter_mut() { r.index = index; }
                return EditOutcome::Ambiguous { step_index: index, candidates, reason, reports };
            }
            EditOutcome::Applied { text, mut reports } => {
                for r in reports.iter_mut() { r.index = index; }
                // A longest common prefix/suffix identifies the changed span.
                let a: Vec<char> = original_text.chars().collect();
                let b: Vec<char> = text.chars().collect();
                let mut prefix = 0usize;
                while prefix < a.len().min(b.len()) && a[prefix] == b[prefix] { prefix += 1; }
                let mut suffix = 0usize;
                while suffix < a.len().min(b.len()) - prefix && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix] { suffix += 1; }
                let start_char = prefix;
                let end_char = a.len() - suffix;
                // Convert char indices to byte offsets for splice planning.
                let byte_start: usize = a[..start_char].iter().map(|c| c.len_utf8()).sum();
                let byte_end: usize = a[..end_char].iter().map(|c| c.len_utf8()).sum();
                let replacement: String = b[start_char..b.len() - suffix].iter().collect();
                plans.push((byte_start, byte_end, replacement, reports.remove(0)));
            }
        }
    }
    plans.sort_by_key(|(start, end, _, _)| (*start, *end));
    for window in plans.windows(2) {
        let prev_end = window[0].1;
        let next_start = window[1].0;
        if next_start < prev_end {
            return EditOutcome::Failed { reason: "original character edit spans overlap".into(), reports: plans.iter().map(|(_, _, _, r)| r.clone()).collect() };
        }
    }
    let mut text = String::new();
    let mut cursor = 0usize;
    for (start, end, replacement, _) in &plans {
        text.push_str(&original_text[cursor..*start]);
        text.push_str(replacement);
        cursor = *end;
    }
    text.push_str(&original_text[cursor..]);
    let mut reports: Vec<StepReport> = plans.into_iter().map(|(_, _, _, r)| r).collect();
    reports.sort_by_key(|r| r.index);
    EditOutcome::Applied { text, reports }
}

/// replaceAll is one operation with one bounded receipt, over the raw bytes
/// (src/edit-literal.ts applyLiteralEdit).
pub fn apply_literal_replace_all(raw: &str, find: &str, replace_with: &str) -> Result<(String, Vec<StepReport>), String> {
    if find.is_empty() {
        return Err("literal find must not be empty".into());
    }
    if find == replace_with {
        return Err("literal find and replaceWith must differ".into());
    }
    let mut count = 0usize;
    let mut first = None;
    let mut cursor = 0usize;
    while let Some(at) = raw[cursor..].find(find) {
        let at = cursor + at;
        if first.is_none() { first = Some(at); }
        count += 1;
        cursor = at + find.len();
    }
    if count == 0 {
        return Err("literal text not found; whitespace and line endings must match exactly".into());
    }
    let text = raw.replace(find, replace_with);
    let line_at = |at: usize| raw[..at.min(raw.len())].replace("\r\n", "\n").replace('\r', "\n").split('\n').count() as u32;
    let start = line_at(first.unwrap_or(0));
    let report = StepReport {
        index: 0,
        op: "target".into(),
        status: "applied".into(),
        reason: Some(format!("{count} literal occurrence(s) replaced")),
        original_range: if count == 1 {
            Some(StepCandidate { start, end: start + find.split('\n').count() as u32 - 1, start_offset: first, end_offset: None })
        } else {
            None
        },
        ..Default::default()
    };
    Ok((text, vec![report]))
}

/// Literal mode: strict UTF-8 string replacement — no whitespace, newline or
/// BOM normalization (src/edit-literal.ts). One occurrence per pair.
pub fn apply_literal_edits(raw: &str, edits: &[(String, String)]) -> Result<(String, Vec<StepReport>), String> {
    if edits.is_empty() || edits.len() > 50 {
        return Err("literal steps requires 1-50 find/replaceWith pairs".into());
    }
    let mut plans: Vec<(usize, usize, usize, String)> = Vec::new(); // (index, start, end, replacement)
    for (index, (find, replace_with)) in edits.iter().enumerate() {
        if find.is_empty() {
            return Err(format!("step {index}: literal step requires nonempty find and explicit replaceWith"));
        }
        if find == replace_with {
            return Err(format!("step {index}: literal find and replaceWith must differ"));
        }
        let start = match raw.find(find) {
            Some(start) => start,
            None => return Err(format!("step {index}: literal text not found in original snapshot; whitespace and line endings must match exactly")),
        };
        if raw[start + find.len()..].contains(find) {
            return Err(format!("step {index}: literal text occurs more than once; narrow find (replaceAll is a single-pattern operation)"));
        }
        plans.push((index, start, start + find.len(), replace_with.clone()));
    }
    plans.sort_by_key(|(_, start, _, _)| *start);
    let mut parts: Vec<String> = Vec::new();
    let mut offset = 0usize;
    for (position, (index, start, end, text)) in plans.iter().enumerate() {
        if *start < offset {
            return Err(format!("literal steps {} and {} overlap in original snapshot; nothing written", plans[position - 1].0, index));
        }
        parts.push(raw[offset..*start].to_string());
        parts.push(text.clone());
        offset = *end;
    }
    parts.push(raw[offset..].to_string());
    let text = parts.join("");
    let line_at = |value: &str, at: usize| {
        value[..at.min(value.len())].replace("\r\n", "\n").replace('\r', "\n").split('\n').count() as u32
    };
    let mut delta = 0i64;
    let mut reports = Vec::new();
    for (index, start, end, replacement) in &plans {
        let new_start = (*start as i64 + delta).max(0) as usize;
        let new_end = new_start + replacement.chars().count();
        delta += replacement.chars().count() as i64 - (*end - *start) as i64;
        reports.push(StepReport {
            index: *index,
            op: "target".into(),
            status: "applied".into(),
            reason: Some("1 literal occurrence replaced".into()),
            original_range: Some(StepCandidate { start: line_at(raw, *start), end: line_at(raw, *end), start_offset: Some(*start), end_offset: Some(*end) }),
            new_range: Some(StepCandidate { start: line_at(&text, new_start), end: line_at(&text, new_end), start_offset: None, end_offset: None }),
            ..Default::default()
        });
    }
    Ok((text, reports))
}

#[cfg(test)]
mod engine_tests {
    use super::*;

    fn steps(values: &[Value]) -> Vec<EditStep> {
        values.iter().filter_map(EditStep::from_value).collect()
    }

    #[test]
    fn block_match_finds_exact_then_trim_tolerant() {
        let text = "line one\n    indented block\n    more\nend";
        let out = apply_edit_steps(text, &steps(&[json!({ "find": "indented block\nmore", "replaceWith": "replaced" })]), &Default::default());
        match out {
            EditOutcome::Applied { text, reports } => {
                assert!(text.contains("replaced"), "{text}");
                assert!(!text.contains("indented block"), "{text}");
                assert!(reports[0].indent_shifted, "replacement re-indented");
            }
            other => panic!("expected applied, got {other:?}"),
        }
    }

    #[test]
    fn literal_mode_is_exact_substring() {
        let (text, reports) = apply_literal_edits("a CRLF-kept\r\nb CRLF-ignored", &[("CRLF-kept".into(), "kept".to_string())]).unwrap();
        assert_eq!(text, "a kept\r\nb CRLF-ignored", "no newline normalization");
        assert_eq!(reports.len(), 1);
        // Two occurrences refuse; the tool layer lowers replaceAll.
        let err = apply_literal_edits("x CAT y CAT", &[("CAT".into(), "dog".into())]).unwrap_err();
        assert!(err.contains("more than once"), "{err}");
    }

    #[test]
    fn drift_reanchors_within_twenty_lines() {
        let mut text: Vec<String> = Vec::new();
        for i in 0..30 {
            text.push(if i == 0 { "original anchor".to_string() } else { format!("filler {i}") });
        }
        // The anchor moved up by 2 (a shift happened above it).
        text.insert(0, "inserted a".into());
        text.insert(1, "inserted b".into());
        let text = text.join("\n");
        let out = apply_edit_steps(
            &text,
            &steps(&[json!({ "start": 1, "expect": "original anchor", "text": "replaced anchor" })]),
            &Default::default(),
        );
        match out {
            EditOutcome::Applied { text, reports } => {
                assert!(text.contains("replaced anchor"), "{text}");
                assert_eq!(reports[0].drift, Some(2));
                assert_eq!(reports[0].status, "drifted");
            }
            other => panic!("expected applied, got {other:?}"),
        }
    }

    #[test]
    fn drift_beyond_twenty_lines_fails() {
        let text: String = (0..40).map(|i| if i == 30 { "real anchor".to_string() } else { format!("filler {i}") }).collect::<Vec<_>>().join("\n");
        let out = apply_edit_steps(&text, &steps(&[json!({ "start": 1, "expect": "real anchor", "text": "x" })]), &Default::default());
        assert!(matches!(out, EditOutcome::Failed { .. }));
    }

    #[test]
    fn empty_find_is_filler_not_a_locator() {
        // A strict upstream sends every declared step property, so a range step
        // arrives with `find: ""` and `replaceWith: ""`. An empty string names no
        // locator, so the numbered range must still pick the verb.
        let range = EditStep::from_value(&json!({
            "find": "", "replaceWith": "", "start": 2, "end": 3, "text": "x",
            "expect": "two", "inline": false
        })).unwrap();
        assert_eq!(infer_op(&range), Some("replace"));
        assert_eq!(step_shape_error(&range, "replace"), None);
        // Whitespace-only filler is the same thing.
        let blank = EditStep::from_value(&json!({ "find": "  ", "start": 2, "text": "x" })).unwrap();
        assert_eq!(infer_op(&blank), Some("replace"));
        // `after: 0` on its own stays a real insert at the file start.
        let insert = EditStep::from_value(&json!({ "find": "", "after": 0, "text": "x" })).unwrap();
        assert_eq!(infer_op(&insert), Some("insert"));
        assert_eq!(step_shape_error(&insert, "insert"), None);
        // A real find still wins, and an empty replacement still deletes it.
        let target = EditStep::from_value(&json!({ "find": "dup", "replaceWith": "" })).unwrap();
        assert_eq!(infer_op(&target), Some("target"));
        assert_eq!(step_shape_error(&target, "target"), None);
    }

    #[test]
    fn ambiguity_returns_candidates_not_a_guess() {
        let text = "dup\ndup\nother";
        let out = apply_edit_steps(text, &steps(&[json!({ "find": "dup", "replaceWith": "x" })]), &Default::default());
        match out {
            EditOutcome::Ambiguous { candidates, .. } => {
                assert_eq!(candidates.len(), 2);
                assert_eq!(candidates[0], StepCandidate { start: 1, end: 1, start_offset: None, end_offset: None });
            }
            other => panic!("expected ambiguous, got {other:?}"),
        }
    }

    #[test]
    fn over_quotation_preserves_anchors() {
        let text = "head\nbody\ntail";
        let out = apply_edit_steps(text, &steps(&[json!({ "start": 1, "end": 3, "text": "head\nnew body\ntail" })]), &Default::default());
        match out {
            EditOutcome::Applied { text, reports } => {
                assert_eq!(text, "head\nnew body\ntail");
                assert!(reports[0].anchors_preserved);
            }
            other => panic!("expected applied, got {other:?}"),
        }
    }

    #[test]
    fn numbered_prefixes_strip_only_when_universal() {
        let (text, stripped) = strip_line_prefixes("1 | alpha\n2 | beta");
        assert!(stripped);
        assert_eq!(text, "alpha\nbeta");
        let (text, stripped) = strip_line_prefixes("| a | b |\n| c | d |");
        assert!(!stripped);
        assert_eq!(text, "| a | b |\n| c | d |");
    }

    #[test]
    fn missing_block_gets_a_divergence_diagnosis_and_suggestions() {
        let text = "fn a() {\n    let x = 1;\n}\nfn b() {}";
        let out = apply_edit_steps(
            text,
            &steps(&[json!({ "find": "fn a() {\n    let x = 2;\n}", "replaceWith": "fn a() {}" })]),
            &Default::default(),
        );
        match out {
            EditOutcome::Failed { reason, reports } => {
                assert!(reason.contains("target block not found"), "{reason}");
                assert!(reason.contains("differs"), "{reason}");
                assert!(!reports[0].suggestions.is_empty());
            }
            other => panic!("expected failed, got {other:?}"),
        }
    }

    #[test]
    fn overlap_fails_atomically() {
        let text = "a\nb\nc";
        let out = apply_edit_steps(
            text,
            &steps(&[json!({ "start": 1, "end": 2, "text": "x" }), json!({ "start": 2, "text": "y" })]),
            &Default::default(),
        );
        match out {
            EditOutcome::Failed { reason, .. } => assert!(reason.contains("overlap"), "{reason}"),
            other => panic!("expected failed, got {other:?}"),
        }
    }

    #[test]
    fn insert_steps_join_and_conflict_at_one_boundary() {
        let text = "one\ntwo";
        let out = apply_edit_steps(
            text,
            &steps(&[json!({ "after": 0, "text": "top" }), json!({ "after": 1, "text": "mid" })]),
            &Default::default(),
        );
        match out {
            EditOutcome::Applied { text, .. } => assert_eq!(text, "top\none\nmid\ntwo"),
            other => panic!("expected applied, got {other:?}"),
        }
        let out = apply_edit_steps(
            text,
            &steps(&[json!({ "after": 1, "text": "a" }), json!({ "after": 1, "text": "b" })]),
            &Default::default(),
        );
        assert!(matches!(out, EditOutcome::Failed { .. }));
    }

    #[test]
    fn inline_single_line_target_splices_characters() {
        let text = "value = compute(x);";
        let out = apply_edit_steps(text, &steps(&[json!({ "find": "compute", "replaceWith": "evaluate" })]), &Default::default());
        match out {
            EditOutcome::Applied { text, .. } => assert_eq!(text, "value = evaluate(x);"),
            other => panic!("expected applied, got {other:?}"),
        }
    }

    #[test]
    fn multi_step_batch_all_addresses_original_snapshot() {
        let text = "alpha\nbeta\ngamma";
        let out = apply_edit_steps(
            text,
            &steps(&[json!({ "start": 1, "text": "ALPHA" }), json!({ "start": 3, "text": "GAMMA" }), json!({ "after": 1, "text": "inserted" })]),
            &Default::default(),
        );
        match out {
            EditOutcome::Applied { text, .. } => assert_eq!(text, "ALPHA\ninserted\nbeta\nGAMMA"),
            other => panic!("expected applied, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Structured diff hunks (receipt=diff): a hand-written line diff with
// same/delete/add markers, grouped into 3-line-context hunks.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum DiffOp {
    Same(usize, usize),
    Del(usize),
    Add(usize),
}

/// LCS line diff; falls back to a coarse replace-all when the inputs are too
/// large for the DP table (the caller reports the page as incomplete).
fn line_ops(before: &[&str], after: &[&str]) -> (Vec<DiffOp>, bool) {
    let (a, b) = (before.len(), after.len());
    if a.saturating_mul(b) > 4_000_000 {
        let mut ops: Vec<DiffOp> = (0..a).map(DiffOp::Del).collect();
        ops.extend((0..b).map(DiffOp::Add));
        return (ops, true);
    }
    let mut table = vec![0u32; (a + 1) * (b + 1)];
    let at = |i: usize, j: usize| i * (b + 1) + j;
    for i in (0..a).rev() {
        for j in (0..b).rev() {
            table[at(i, j)] = if before[i] == after[j] {
                table[at(i + 1, j + 1)] + 1
            } else {
                table[at(i + 1, j)].max(table[at(i, j + 1)])
            };
        }
    }
    let mut ops: Vec<DiffOp> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a && j < b {
        if before[i] == after[j] {
            ops.push(DiffOp::Same(i, j));
            i += 1;
            j += 1;
        } else if table[at(i + 1, j)] >= table[at(i, j + 1)] {
            ops.push(DiffOp::Del(i));
            i += 1;
        } else {
            ops.push(DiffOp::Add(j));
            j += 1;
        }
    }
    ops.extend((i..a).map(DiffOp::Del));
    ops.extend((j..b).map(DiffOp::Add));
    (ops, false)
}

pub struct DiffHunk {
    pub header: String,
    /// {kind: ' '|'-'|'+', text} rows, with oldLine/newLine when they exist.
    pub lines: Vec<Value>,
}

/// Unified-diff hunks with 3 lines of context.
pub fn diff_hunks(before: &str, after: &str) -> (Vec<DiffHunk>, bool) {
    let left: Vec<&str> = if before.is_empty() { Vec::new() } else { before.split('\n').collect() };
    let right: Vec<&str> = if after.is_empty() { Vec::new() } else { after.split('\n').collect() };
    let (ops, coarse) = line_ops(&left, &right);
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i < ops.len() {
        if matches!(ops[i], DiffOp::Same(_, _)) {
            i += 1;
            continue;
        }
        let start = i.saturating_sub(3);
        while i < ops.len() && !matches!(ops[i], DiffOp::Same(_, _)) {
            i += 1;
        }
        let end = (i + 3).min(ops.len());
        match ranges.last_mut() {
            Some(last) if start <= last.1 => last.1 = end,
            _ => ranges.push((start, end)),
        }
    }
    let mut hunks = Vec::new();
    for (start, end) in ranges {
        let old_count = ops[start..end].iter().filter(|op| !matches!(op, DiffOp::Add(_))).count();
        let new_count = ops[start..end].iter().filter(|op| !matches!(op, DiffOp::Del(_))).count();
        let first_old = ops[start..end].iter().find_map(|op| match op {
            DiffOp::Same(a, _) | DiffOp::Del(a) => Some(*a),
            _ => None,
        });
        let first_new = ops[start..end].iter().find_map(|op| match op {
            DiffOp::Same(_, b) | DiffOp::Add(b) => Some(*b),
            _ => None,
        });
        let old_line = first_old.map(|a| a + 1).unwrap_or(left.len().max(1));
        let new_line = first_new.map(|b| b + 1).unwrap_or(right.len().max(1));
        let header = format!("@@ -{old_line},{old_count} +{new_line},{new_count} @@");
        let lines: Vec<Value> = ops[start..end]
            .iter()
            .map(|op| match op {
                DiffOp::Same(a, b) => json!({ "kind": " ", "text": left[*a], "oldLine": a + 1, "newLine": b + 1 }),
                DiffOp::Del(a) => json!({ "kind": "-", "text": left[*a], "oldLine": a + 1 }),
                DiffOp::Add(b) => json!({ "kind": "+", "text": right[*b], "newLine": b + 1 }),
            })
            .collect();
        hunks.push(DiffHunk { header, lines });
    }
    (hunks, coarse)
}

/// Rendered form: the header line then one marked line per row.
pub fn render_hunks(hunks: &[DiffHunk]) -> Vec<String> {
    hunks
        .iter()
        .map(|hunk| {
            let mut lines = vec![hunk.header.clone()];
            lines.extend(hunk.lines.iter().map(|l| {
                format!("{}{}", l["kind"].as_str().unwrap_or(" "), l["text"].as_str().unwrap_or(""))
            }));
            lines.join("\n")
        })
        .collect()
}

/// Innermost symbol whose range contains the 1-based line (src/ast.ts).
pub fn enclosing_symbol<'a>(symbols: &'a [crate::symbol::Symbol], line: u32) -> Option<&'a crate::symbol::Symbol> {
    let mut best: Option<&crate::symbol::Symbol> = None;
    let mut stack: Vec<&crate::symbol::Symbol> = symbols.iter().collect();
    while let Some(sym) = stack.pop() {
        stack.extend(sym.children.iter());
        if sym.start_line <= line && line <= sym.end_line {
            let better = match best {
                None => true,
                Some(current) => (sym.end_line - sym.start_line) <= (current.end_line - current.start_line),
            };
            if better {
                best = Some(sym);
            }
        }
    }
    best
}

#[cfg(test)]
mod diff_tests {
    use super::*;

    #[test]
    fn diff_hunks_group_changes_with_context() {
        let before = "a\nb\nc\nd\ne\nf\ng";
        let after = "a\nb\nX\nd\ne\nf\ng";
        let (hunks, coarse) = diff_hunks(before, after);
        assert!(!coarse);
        assert_eq!(hunks.len(), 1);
        // 3 context lines each side of the change, capped by the file start.
        assert_eq!(hunks[0].header, "@@ -1,6 +1,6 @@");
        let kinds: Vec<&str> = hunks[0].lines.iter().map(|l| l["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, [" ", " ", "-", "+", " ", " ", " "]);
    }

    #[test]
    fn diff_hunks_separate_far_apart_changes() {
        let before = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10";
        let after = "1\n2\nX\n4\n5\n6\n7\n8\nY\n10";
        let (hunks, _) = diff_hunks(before, after);
        // Changes 5 lines apart share their 3-line context windows, so git's
        // own rule merges them into one hunk.
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].header, "@@ -1,10 +1,10 @@", "{}", hunks[0].header);
        let kinds: Vec<&str> = hunks[0].lines.iter().map(|l| l["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, [" ", " ", "-", "+", " ", " ", " ", " ", " ", "-", "+", " "]);
    }

    #[test]
    fn diff_hunks_report_creation_and_deletion() {
        let (hunks, _) = diff_hunks("", "new line\nsecond");
        assert_eq!(hunks.len(), 1);
        let kinds: Vec<&str> = hunks[0].lines.iter().map(|l| l["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["+", "+"]);
        let (hunks, _) = diff_hunks("gone\nmore", "");
        let kinds: Vec<&str> = hunks[0].lines.iter().map(|l| l["kind"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["-", "-"]);
    }

    #[test]
    fn diff_coarse_fallback_for_huge_inputs() {
        let before = "x".repeat(1);
        let before = (0..2500).map(|i| format!("{before} {i}")).collect::<Vec<_>>().join("\n");
        let after = (0..2500).map(|i| format!("y {i}")).collect::<Vec<_>>().join("\n");
        let (hunks, coarse) = diff_hunks(&before, &after);
        assert!(coarse);
        assert!(!hunks.is_empty());
    }
}
