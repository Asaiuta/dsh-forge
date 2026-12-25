//! Edit tool layer (protocol v2 `edit`): CAS revisions, syntax checks,
//! ambiguity tickets, multi-file batches and diff receipts. The pure engine
//! lives in edit_v2.rs; persistence in ledger.rs.

use crate::budget::V2Error;
#[cfg(test)]
use crate::collect::Collector;
use crate::collect::FileSyntax;
use crate::edit_v2::{
    apply_edit_steps, apply_literal_edits, apply_literal_replace_all, diff_hunks, enclosing_symbol,
    infer_op, EditOptions, EditOutcome, EditStep, StepCandidate,
    StepReport,
};
use crate::guard::sha256_hex;
use crate::lang::{self, detect_lang};
use crate::ledger::{self, looks_binary, LedgerNode, StorePaths, TextEncoding};
use crate::paths::rel_forward;
use crate::read_v2::{normalize, resolve_symbol_exact};
use crate::symbol::Symbol;
use serde_json::{json, Map, Value};
use std::path::Path;

pub(crate) const MAX_STEPS: usize = 100;
const MAX_FILES: usize = 64;
/// Single-file edit cap (legacy literal path's readBoundedFile budget).
const EDIT_SOURCE_BYTES: u64 = 8 * 1024 * 1024;
/// Total planned payload cap across all files in one atomic batch.
const MAX_BATCH_BYTES: usize = 32 * 1024 * 1024;

fn filename_of(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

// ---------------------------------------------------------------------------
// One file: read, plan, check
// ---------------------------------------------------------------------------

struct FilePlan {
    path: String,
    steps: Vec<EditStep>,
    /// match=literal + replaceAll: one operation over every occurrence.
    replace_all: bool,
    /// Per-file CAS overrides the optional batch-level fallback.
    revision: Option<String>,
}

struct PlannedFile {
    old_raw: Vec<u8>,
    new_raw: Vec<u8>,
    planned_text: String,
    old_text: String,
    reports: Vec<StepReport>,
    enc: TextEncoding,
    created: bool,
    original_partial: bool,
    original_syntax_errors: Option<crate::collect::SyntaxErrorSet>,
}

struct SyntaxDelta {
    partial: bool,
    added: Option<Vec<crate::collect::SyntaxErrorSite>>,
}

fn syntax_delta(planned: &PlannedFile, path: &str, language: &'static str) -> Option<SyntaxDelta> {
    let syntax = FileSyntax::parse(Path::new(path), &planned.planned_text, language)?;
    let partial = syntax.incomplete || syntax.tree.root_node().has_error();
    let after = syntax.errors(&planned.planned_text);
    let before = planned.original_syntax_errors.as_ref()?;
    Some(SyntaxDelta {
        partial,
        added: crate::collect::diff_syntax_errors(before, &after),
    })
}

fn syntax_site_summary(path: &str, source: &str, site: &crate::collect::SyntaxErrorSite) -> String {
    let line = source.lines().nth(site.row as usize).unwrap_or("");
    let mut chars = line.chars();
    let mut preview = chars.by_ref().take(160).collect::<String>();
    if chars.next().is_some() {
        preview.push('…');
    }
    format!(
        "{path}:{}:{} {}{}: {}",
        site.row + 1,
        site.column + 1,
        site.kind,
        if site.signature.missing {
            " (missing)"
        } else {
            ""
        },
        preview.trim()
    )
}

fn syntax_refusal(path: &str, source: &str, delta: &SyntaxDelta) -> Option<String> {
    if !delta.partial {
        return None;
    }
    match &delta.added {
        Some(added) if added.is_empty() => None,
        Some(added) => {
            let shown = added
                .iter()
                .take(5)
                .map(|site| syntax_site_summary(path, source, site))
                .collect::<Vec<_>>()
                .join("; ");
            let rest = added.len().saturating_sub(5);
            let details = if rest > 0 {
                format!("{shown}; {rest} additional site(s) omitted")
            } else {
                shown
            };
            Some(format!(
                "edit introduces {} syntax error(s): {details} — nothing written",
                added.len()
            ))
        }
        None => Some(
            "syntax error comparison exceeded its bounded scan or has no baseline — nothing written"
                .to_string(),
        ),
    }
}

fn syntax_warning(planned: &PlannedFile, delta: &SyntaxDelta) -> Option<String> {
    if !delta.partial {
        return None;
    }
    Some(match &delta.added {
        Some(added) if added.is_empty() && planned.original_partial => {
            "pre-existing tree-sitter syntax errors remain; no new error signatures were found"
                .to_string()
        }
        Some(added) if !added.is_empty() => {
            "edit introduced tree-sitter syntax errors; content was written because revertOnSyntaxError is false".to_string()
        }
        None => {
            "syntax error comparison exceeded its bounded scan; content was written because revertOnSyntaxError is false".to_string()
        }
        _ => "post-edit tree-sitter parse reports syntax errors; verify the file".to_string(),
    })
}

enum PlanOutcome {
    Planned(PlannedFile),
    Ticket {
        revision: String,
        groups: Vec<Value>,
    },
    Failed {
        reason: String,
        reports: Vec<StepReport>,
    },
}

/// Read + decode + plan one file.
fn plan_file(
    plan: &FilePlan,
    pinned: &[(usize, StepCandidate)],
    expect_window: i64,
    literal: bool,
) -> Result<PlanOutcome, V2Error> {
    let path = &plan.path;
    let exists = Path::new(path).is_file();
    let old_raw = if exists {
        let meta = std::fs::metadata(path)
            .map_err(|e| V2Error::eio(format!("stat {path}: {e}"), "check the file exists"))?;
        if meta.len() > EDIT_SOURCE_BYTES {
            return Err(V2Error::epage(
                format!("{path} exceeds the {}-byte edit cap", EDIT_SOURCE_BYTES),
                "edit narrower regions or split the file",
            ));
        }
        std::fs::read(path).map_err(|e| {
            V2Error::eio(format!("read {path}: {e}"), "retry; the file may be locked")
        })?
    } else {
        Vec::new()
    };
    let decoded = std::str::from_utf8(&old_raw).map_err(|_| {
        V2Error::eparam(
            format!("{path} is not valid UTF-8 — text editing refused"),
            "convert the file to UTF-8 or use a binary-capable tool",
        )
    })?;
    if looks_binary(&decoded) {
        return Err(V2Error::eparam(
            format!(
                "{} looks binary or UTF-16 — text editing refused",
                filename_of(path)
            ),
            "use a binary-capable tool",
        ));
    }
    let enc = ledger::detect_encoding(&decoded);
    let body_text = normalize(&decoded);
    if !exists
        && !literal
        && !plan
            .steps
            .iter()
            .any(|s| matches!(infer_op(s), Some("insert" | "file")))
    {
        return Err(V2Error::eparam(
            format!("file not found: {path}"),
            "create it with an insert step ({\"insertBefore\": 1, \"text\": ...})",
        ));
    }
    if !exists && literal {
        return Err(V2Error::eparam(
            format!("file not found: {path}"),
            "literal edits need an existing file; create it with block steps first",
        ));
    }

    if plan.steps.iter().any(|s| s.node_range.is_some())
        && (literal
            || plan
                .revision
                .as_deref()
                .is_none_or(|rev| sha256_hex(&old_raw) != rev))
    {
        return Err(V2Error::erev(
            "syntax node edit needs the original source revision",
            "rerun the query",
        ));
    }
    // One original parse supplies scope, candidate annotations and the syntax baseline.
    let language = detect_lang(path).filter(|language| lang::supported(language));
    let syntax =
        language.and_then(|language| FileSyntax::parse(Path::new(path), &body_text, language));
    let (symbols, original_partial, original_syntax_errors) = match (&syntax, language) {
        (Some(syntax), Some(lang)) => {
            let (symbols, partial) = syntax.symbols(&body_text, lang);
            (symbols, partial, Some(syntax.errors(&body_text)))
        }
        _ => (Vec::new(), language.is_some(), None),
    };
    // Whole-file overwrite: one explicit step replacing every byte of the
    // normalized text. Creation (absent file) follows the same path.
    if plan.steps.iter().any(|step| step.op.as_deref() == Some("file")) {
        if plan.steps.len() != 1 || literal {
            return Err(V2Error::eparam(
                "target=file must be the only step for this file and cannot use literal matching",
                "send one step {target:\"file\", text:\"<complete new contents>\"}",
            ));
        }
        let step = &plan.steps[0];
        if step.text.is_none()
            || step
                .keys()
                .iter()
                .any(|key| !matches!(*key, "op" | "text"))
        {
            return Err(V2Error::eparam(
                "target=file accepts only text",
                "drop find, line coordinates, symbols, expect and drift",
            ));
        }
        let planned_text = normalize(step.text.as_deref().unwrap_or(""));
        let new_raw = ledger::encode_text(&planned_text, &enc).into_bytes();
        let reports = vec![StepReport {
            index: 0,
            op: "replace".into(),
            status: "applied".into(),
            ..Default::default()
        }];
        return Ok(PlanOutcome::Planned(PlannedFile {
            old_raw,
            new_raw,
            planned_text,
            old_text: body_text,
            reports,
            enc,
            created: !exists,
            original_partial,
            original_syntax_errors,
        }));
    }
    let mut steps = std::borrow::Cow::Borrowed(plan.steps.as_slice());
    if steps
        .iter()
        .any(|step| step.symbol.is_some() || step.anchor.is_some())
    {
        let errors = original_syntax_errors.as_ref().ok_or_else(|| {
            V2Error::eparam(
                "symbol targeting requires a supported source file",
                "use plain text or line coordinates",
            )
        })?;
        for step in steps.to_mut() {
            let Some(name) = step.symbol.as_ref().or(step.anchor.as_ref()) else {
                continue;
            };
            let symbol = resolve_symbol_near(&symbols, name, step.near_line)?;
            check_symbol_window(symbol, errors)?;
            if let Some(operation) = step.operation.as_deref() {
                let (start, end, replacement) = compile_symbol_step(
                    &body_text,
                    &syntax.as_ref().unwrap().tree,
                    symbol,
                    Path::new(path),
                    operation,
                    step.text.as_deref(),
                    step.body_only,
                    true,
                )?;
                step.node_range = Some((start, end));
                step.symbol = Some(symbol.qualified_name.clone());
                step.text = Some(replacement);
                continue;
            }
            if crate::sfc::is_sfc_path(Path::new(path)) {
                let span = symbol.byte_span(&body_text, true);
                if !crate::sfc::contains_span(&body_text, span.0, span.1)
                    || !symbol.occupies_lines(&body_text, true)
                {
                    return Err(V2Error::eparam(
                        "inline component symbol cannot anchor a whole-line step",
                        "use forge_edit with a symbol operation or an exact syntax node",
                    ));
                }
            }
            let start = symbol.comment_start_line.unwrap_or(symbol.start_line);
            if step.anchor.is_some() {
                if step.symbol.is_some()
                    || step.after.is_some()
                    || step.append
                    || step.expect.is_some()
                    || step.start.is_some()
                    || step.end.is_some()
                    || step.find.is_some()
                    || step.inline
                    || step.replace_with.is_some()
                    || step.op.is_some()
                    || step.text.as_deref().is_none_or(str::is_empty)
                {
                    return Err(V2Error::eparam(
                        "symbol insertion requires only one fixed anchor and nonempty text",
                        "remove conflicting step fields",
                    ));
                }
                step.after = Some(if step.before_anchor {
                    i64::from(start) - 1
                } else {
                    i64::from(symbol.end_line)
                });
                step.near_line = None;
            } else {
                step.target_scope = Some((start as usize, symbol.end_line as usize));
                step.symbol = Some(symbol.qualified_name.clone());
            }
        }
    }

    drop(syntax);
    // Plan against the original snapshot.
    let outcome = if literal {
        let result = if plan.replace_all {
            let find = plan
                .steps
                .first()
                .and_then(|s| s.find.clone())
                .unwrap_or_default();
            let replace_with = plan
                .steps
                .first()
                .and_then(|s| s.replace_with.clone())
                .unwrap_or_default();
            apply_literal_replace_all(&decoded, &find, &replace_with)
        } else {
            let pairs: Vec<(String, String)> = plan
                .steps
                .iter()
                .map(|s| {
                    (
                        s.find.clone().unwrap_or_default(),
                        s.replace_with.clone().unwrap_or_default(),
                    )
                })
                .collect();
            apply_literal_edits(&decoded, &pairs)
        };
        match result {
            Ok((text, reports)) => EditOutcome::Applied { text, reports },
            Err(reason) => EditOutcome::Failed {
                reason,
                reports: Vec::new(),
            },
        }
    } else {
        apply_edit_steps(
            &body_text,
            &steps,
            &EditOptions {
                expect_window,
                pinned_targets: pinned,
            },
        )
    };
    let (planned_text, mut reports) = match outcome {
        EditOutcome::Applied { text, reports } => (text, reports),
        EditOutcome::Failed { reason, reports } => {
            return Ok(PlanOutcome::Failed { reason, reports });
        }
        EditOutcome::Ambiguous {
            step_index,
            candidates,
            reports,
            ..
        } => {
            if !pinned.is_empty() {
                return Err(V2Error::eambig(
                    "ticket did not resolve every step",
                    "redo the original edit",
                ));
            }
            let mut groups = Vec::new();
            let lines: Vec<_> = body_text.split('\n').collect();
            let mut record = |index: usize,
                              candidates: Vec<StepCandidate>,
                              reports: Vec<StepReport>| {
                let tier = reports.last().and_then(|r| r.tier).unwrap_or("exact");
                let mut entries = candidates_value(&candidates);
                for (row, c) in entries.iter_mut().zip(candidates) {
                    row["tier"] = json!(tier);
                    if let Some(sym) = enclosing_symbol(&symbols, c.start) {
                        row["scope"] = json!(sym.qualified_name);
                    }
                    if let Some(line) = lines.get(c.start.saturating_sub(1) as usize) {
                        row["preview"] = json!(line.trim().chars().take(100).collect::<String>());
                    }
                }
                groups.push(json!({"stepIndex":index,"tier":tier,"candidates":entries}));
            };
            record(step_index, candidates, reports);
            // Gather the other decisions against the same decoded snapshot. Only
            // ambiguous plans take this path. Final overlap checks run on replay.
            for (i, step) in steps.iter().enumerate() {
                if i == step_index || infer_op(step) != Some("target") {
                    continue;
                }
                match apply_edit_steps(
                    &body_text,
                    std::slice::from_ref(step),
                    &EditOptions {
                        expect_window,
                        pinned_targets: &[],
                    },
                ) {
                    EditOutcome::Ambiguous {
                        candidates,
                        reports,
                        ..
                    } => record(i, candidates, reports),
                    EditOutcome::Failed { reason, reports } => {
                        return Ok(PlanOutcome::Failed {
                            reason: format!("step {i}: {reason}"),
                            reports,
                        })
                    }
                    _ => {}
                }
            }
            groups.sort_by_key(|g| g["stepIndex"].as_u64());
            return Ok(PlanOutcome::Ticket {
                revision: sha256_hex(&old_raw),
                groups,
            });
        }
    };

    let new_raw = if literal {
        planned_text.clone().into_bytes()
    } else {
        ledger::encode_text(&planned_text, &enc).into_bytes()
    };
    for report in &mut reports {
        if let Some(range) = &report.original_range {
            if report.symbol.is_none() {
                report.symbol =
                    enclosing_symbol(&symbols, range.start).map(|sym| sym.qualified_name.clone());
            }
        }
    }
    Ok(PlanOutcome::Planned(PlannedFile {
        old_raw,
        new_raw,
        planned_text,
        old_text: body_text,
        reports,
        enc,
        created: !exists,
        original_partial,
        original_syntax_errors,
    }))
}

// ---------------------------------------------------------------------------
// Symbol spans
// ---------------------------------------------------------------------------

/// Byte span of one symbol in the normalized source, leading comment included
/// unless `include_leading_comment` is false (src/ast.ts symbolSpan).
fn symbol_span(text: &str, symbol: &Symbol, include_leading_comment: bool) -> (usize, usize) {
    let line_start_offset = |line: u32| -> usize {
        if line <= 1 {
            return 0;
        }
        let mut line_no = 1u32;
        for (offset, ch) in text.char_indices() {
            if ch == '\n' {
                line_no += 1;
                if line_no == line {
                    return offset + 1;
                }
            }
        }
        text.len()
    };
    let mut start = line_start_offset(symbol.start_line);
    if include_leading_comment {
        if let Some(comment_line) = symbol.comment_start_line {
            start = line_start_offset(comment_line);
        }
    }
    let end_start = line_start_offset(symbol.end_line);
    let end = text[end_start..]
        .find('\n')
        .map(|rel| end_start + rel)
        .unwrap_or(text.len());
    (start.min(text.len()), end.max(start).min(text.len()))
}

fn check_symbol_window(
    symbol: &Symbol,
    errors: &crate::collect::SyntaxErrorSet,
) -> Result<(), V2Error> {
    let first = symbol.comment_start_line.unwrap_or(symbol.start_line);
    if errors.truncated
        || errors
            .sites
            .iter()
            .any(|site| site.row < symbol.end_line && site.end_row + 1 >= first)
    {
        return Err(V2Error::eparam(
            "symbol overlaps a syntax error or syntax scan is incomplete",
            "repair the affected lines before using a symbol selector",
        ));
    }
    Ok(())
}

fn resolve_symbol_near<'a>(
    symbols: &'a [Symbol],
    name: &str,
    near_line: Option<u32>,
) -> Result<&'a Symbol, V2Error> {
    let Some(near_line) = near_line else {
        return resolve_symbol_exact(symbols, name);
    };
    let wanted = name.trim().replace("::", ".");
    let mut qualified = Vec::new();
    let mut all = Vec::new();
    let mut stack: Vec<&Symbol> = symbols.iter().collect();
    while let Some(symbol) = stack.pop() {
        stack.extend(symbol.children.iter());
        let qname = symbol.qualified_name.replace("::", ".");
        if qname == wanted || symbol.name == wanted {
            all.push(symbol);
            if qname == wanted {
                qualified.push(symbol);
            }
        }
    }
    let candidates = if qualified.is_empty() { all } else { qualified };
    if candidates.is_empty() {
        return resolve_symbol_exact(symbols, name);
    }
    let distance = |symbol: &&Symbol| {
        if near_line < symbol.start_line {
            symbol.start_line - near_line
        } else if near_line > symbol.end_line {
            near_line - symbol.end_line
        } else {
            0
        }
    };
    let nearest = candidates.iter().map(distance).min().unwrap_or(u32::MAX);
    let mut closest = candidates
        .iter()
        .filter(|symbol| distance(symbol) == nearest);
    let selected = closest.next().copied().unwrap();
    if closest.next().is_some() {
        return Err(V2Error::eparam(
            format!("nearLine {near_line} is equally close to multiple matches for {name}"),
            "use a more specific qualified name or a nearer definition line",
        ));
    }
    Ok(selected)
}

fn function_kind(kind: &str) -> bool {
    matches!(
        kind,
        "function_declaration"
            | "generator_function_declaration"
            | "function"
            | "generator_function"
            | "function_expression"
            | "arrow_function"
            | "method_definition"
            | "method_declaration"
            | "constructor_declaration"
            | "local_function_statement"
            | "function_definition"
            | "function_item"
    )
}

/// Locate the body node contained in one already-resolved callable symbol.
/// The target is pinned by the symbol collector's byte span, so nested
/// functions inside the body cannot steal the selection.
fn symbol_body_span(
    text: &str,
    tree: &tree_sitter::Tree,
    symbol: &Symbol,
) -> Result<(usize, usize), V2Error> {
    let (start, end) = symbol.byte_span(text, false);
    let mut stack = vec![tree.root_node()];
    let mut visited = 0usize;
    let mut selected: Option<(usize, usize, usize, usize)> = None;
    while let Some(node) = stack.pop() {
        visited += 1;
        if visited > 200_000 {
            return Err(V2Error::epage(
                "syntax-node budget reached while locating a function body",
                "narrow the edit to a smaller source file",
            ));
        }
        if function_kind(node.kind()) && node.start_byte() >= start && node.end_byte() <= end {
            if let Some(body) = node.child_by_field_name("body") {
                let candidate = (
                    node.start_byte(),
                    node.end_byte(),
                    body.start_byte(),
                    body.end_byte(),
                );
                if selected.is_none_or(|current| {
                    candidate.0 < current.0 || (candidate.0 == current.0 && candidate.1 > current.1)
                }) {
                    selected = Some(candidate);
                }
            }
        }
        for index in (0..node.child_count()).rev() {
            if let Some(child) = node.child(index) {
                stack.push(child);
            }
        }
    }
    let Some((_, _, body_start, body_end)) = selected else {
        return Err(V2Error::eparam(
            "selected symbol has no statically located function body",
            "use scope=full or edit the body with text steps",
        ));
    };
    Ok((body_start, body_end))
}

/// Resolve against the same original parse as the other selectors. Replacements
/// own the selected span, inserts own an empty interval at its boundary.
#[allow(clippy::too_many_arguments)]
fn compile_symbol_step(
    text: &str,
    tree: &tree_sitter::Tree,
    symbol: &Symbol,
    path: &Path,
    operation: &str,
    content: Option<&str>,
    body_only: bool,
    include_comment: bool,
) -> Result<(usize, usize, String), V2Error> {
    if body_only && operation != "replace" {
        return Err(V2Error::eparam(
            "scope=body supports replace only",
            "use operation=replace or scope=full",
        ));
    }
    let (start, end) = if body_only {
        symbol_body_span(text, tree, symbol)?
    } else {
        let span = symbol.byte_span(text, include_comment);
        let component = crate::sfc::is_sfc_path(path);
        if symbol.shared_declaration == Some(true)
            || (component && !crate::sfc::contains_span(text, span.0, span.1))
        {
            return Err(V2Error::eparam(
                "symbol is not an isolated declaration",
                "select an exact syntax node or edit text",
            ));
        }
        if component || !symbol.occupies_lines(text, include_comment) {
            span
        } else {
            symbol_span(text, symbol, include_comment)
        }
    };
    if start >= end || text.get(start..end).is_none() {
        return Err(V2Error::eparam(
            "symbol boundaries are invalid",
            "inspect the original definition",
        ));
    }
    if operation == "delete" && content.is_none() {
        return Ok((start, end, String::new()));
    }
    let content = normalize(content.filter(|s| !s.trim().is_empty()).ok_or_else(|| {
        V2Error::eparam(
            "symbol operation requires nonempty text",
            "use delete without text to remove a symbol",
        )
    })?);
    match operation {
        "replace" => Ok((start, end, content)),
        "insert_before" => {
            let separator = if content.ends_with('\n') { "" } else { "\n" };
            Ok((start, start, format!("{content}{separator}")))
        }
        "insert_after" => {
            let separator = if content.starts_with('\n') { "" } else { "\n" };
            Ok((end, end, format!("{separator}{content}")))
        }
        _ => Err(V2Error::eparam(
            "invalid symbol operation or text on delete",
            "use replace, delete, insert_before or insert_after",
        )),
    }
}

#[cfg(test)]
fn plan_symbol_edit(
    text: &str,
    language: &'static str,
    source_symbol: &str,
    edit: &str,
    content: Option<&str>,
    include_leading_comment: bool,
) -> Result<(String, StepReport, crate::collect::SyntaxErrorSet), V2Error> {
    plan_symbol_edit_scoped(
        text,
        language,
        source_symbol,
        edit,
        content,
        include_leading_comment,
        "full",
        None,
        None,
    )
}

#[cfg(test)]
fn plan_symbol_edit_scoped(
    text: &str,
    language: &'static str,
    source_symbol: &str,
    edit: &str,
    content: Option<&str>,
    include_leading_comment: bool,
    scope: &str,
    near_line: Option<u32>,
    path: Option<&str>,
) -> Result<(String, StepReport, crate::collect::SyntaxErrorSet), V2Error> {
    if !["full", "body"].contains(&scope) {
        return Err(V2Error::eparam(
            "symbol edit scope must be full or body",
            "use scope=full or scope=body",
        ));
    }
    if scope == "body" && edit != "replace" {
        return Err(V2Error::eparam(
            "scope=body supports replace only",
            "use operation=replace or scope=full",
        ));
    }
    let path = Path::new(path.unwrap_or(""));
    let syntax = FileSyntax::parse(path, text, language).ok_or_else(|| {
        V2Error::eparam(
            "syntax parser is unavailable for symbol editing",
            "use text steps or literal match instead",
        )
    })?;
    let (symbols, _) = syntax.symbols(text, language);
    let syntax_errors = syntax.errors(text);
    let symbol = resolve_symbol_near(&symbols, source_symbol, near_line)?;
    check_symbol_window(symbol, &syntax_errors)?;
    let (start, end, replacement) = compile_symbol_step(
        text,
        &syntax.tree,
        symbol,
        path,
        edit,
        content,
        scope == "body",
        include_leading_comment,
    )?;
    let result = format!("{}{}{}", &text[..start], replacement, &text[end..]);
    let report_op = edit;
    let line = |at: usize| text[..at].split('\n').count() as u32;
    let report = StepReport {
        index: 0,
        op: report_op.into(),
        status: "applied".into(),
        symbol: Some(symbol.qualified_name.clone()),
        original_range: Some(StepCandidate {
            start: line(start),
            end: line(end),
            start_offset: Some(start),
            end_offset: Some(end),
        }),
        ..Default::default()
    };
    Ok((result, report, syntax_errors))
}

// ---------------------------------------------------------------------------
// Commit: write files, append one ledger batch
// ---------------------------------------------------------------------------

struct CommitFile {
    path: String,
    old_raw: Vec<u8>,
    new_raw: Vec<u8>,
    enc: TextEncoding,
    created: bool,
}

/// One committed file's identity for the receipt.
pub struct CommittedFile {
    pub rel: String,
    pub revision: String,
    pub created: bool,
}

#[allow(clippy::too_many_arguments)]
fn commit_files(
    store: &StorePaths,
    files: Vec<CommitFile>,
    reason: &str,
    actor: &str,
    dsh: Option<&ledger::DshLedgerOrigin>,
) -> Result<(u64, Vec<CommittedFile>, Option<u64>), V2Error> {
    let changes: Vec<ledger::FileChange> = files
        .iter()
        .map(|file| ledger::FileChange {
            path: file.path.clone().into(),
            before: (!file.created).then(|| file.old_raw.clone()),
            after: Some(file.new_raw.clone()),
        })
        .collect();
    let (batch, (committed, external)) = ledger::with_file_transaction(
        store,
        &changes,
        "edit",
        reason,
        actor,
        None,
        dsh,
        |transaction| {
            let mut nodes = Vec::new();
            let mut committed = Vec::new();
            let mut external = None;
            // Prepare every blob before writing any target.
            for file in &files {
                let rel = rel_forward(&store.root, &file.path);
                let current = sha256_hex(&file.old_raw);
                let known = ledger::read_known_hash(store, &rel)?;
                if known.is_some_and(|hash| hash != current) && !file.created {
                    external = Some(ledger::record_external_state(
                        store,
                        &rel,
                        &file.old_raw,
                        file.enc.eol,
                        file.enc.bom,
                    )?);
                }
                let before = if file.created {
                    None
                } else {
                    Some(ledger::put_blob(store, &file.old_raw)?)
                };
                let after = ledger::put_blob(store, &file.new_raw)?;
                committed.push(CommittedFile {
                    rel: rel.clone(),
                    revision: after.clone(),
                    created: file.created,
                });
                nodes.push(LedgerNode {
                    file: rel,
                    op: if file.created {
                        "create".into()
                    } else {
                        "update".into()
                    },
                    before,
                    after: Some(after),
                    bytes: file.new_raw.len() as u64,
                    eol: file.enc.eol.to_string(),
                    bom: file.enc.bom,
                });
            }
            for index in 0..changes.len() {
                transaction.apply(index)?;
            }
            Ok(((committed, external), nodes))
        },
    )?;
    Ok((batch.id, committed, external))
}

// ---------------------------------------------------------------------------
// Request parsing
// ---------------------------------------------------------------------------

/// (plans, literal, reason, expect_window, revert_on_syntax, receipt_diff, revision)
#[allow(clippy::type_complexity)]
fn parse_edit_request(
    req: &Value,
) -> Result<(Vec<FilePlan>, bool, String, i64, bool, bool, Option<String>), V2Error> {
    let literal = req
        .get("match")
        .and_then(Value::as_str)
        .map(|m| m == "literal")
        .unwrap_or(false);
    if req
        .get("match")
        .and_then(Value::as_str)
        .is_some_and(|m| m != "block" && m != "literal")
    {
        return Err(V2Error::eparam(
            "match must be block or literal",
            "block matches whole lines with indentation tolerance; literal is an exact substring",
        ));
    }
    let expect_window = if req
        .get("expectReanchor")
        .and_then(Value::as_bool)
        .unwrap_or(true)
    {
        20
    } else {
        0
    };
    let revert_on_syntax = req
        .get("revertOnSyntaxError")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let receipt_diff = req.get("receipt").and_then(Value::as_str) == Some("diff");
    if req
        .get("receipt")
        .and_then(Value::as_str)
        .is_some_and(|r| r != "summary" && r != "diff")
    {
        return Err(V2Error::eparam(
            "receipt must be summary or diff",
            "summary is the default",
        ));
    }
    let reason = req
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(
            if req.get("dryRun").and_then(Value::as_bool) == Some(true) {
                "preview"
            } else {
                ""
            },
        )
        .to_string();
    if reason.is_empty() {
        return Err(V2Error::eparam(
            "reason is required for every construction step (development-history ledger)",
            "re-send with e.g. {\"path\": ..., \"steps\": [...], \"reason\": \"fix: guard empty token\"}",
        ));
    }
    let revision = req
        .get("revision")
        .filter(|v| !v.is_null())
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    if req.get("revision").is_some() && revision.is_none() {
        return Err(V2Error::eparam(
            "revision must be a sha256 hex string (or null)",
            "copy the revision from the forge_query read receipt, or omit it",
        ));
    }
    let steps_from = |value: &Value| -> Result<Vec<EditStep>, V2Error> {
        let arr = value.as_array().ok_or_else(|| {
            V2Error::eparam("steps must be an array", "steps:[{...}], 1-100 entries")
        })?;
        if arr.is_empty() || arr.len() > MAX_STEPS {
            return Err(V2Error::eparam(
                format!("steps requires 1-{MAX_STEPS} step objects"),
                "split the batch",
            ));
        }
        let mut out = Vec::new();
        for step in arr {
            if step.get("operation").is_some() || step.get("scope").is_some() {
                if literal
                    || !matches!(
                        step["operation"].as_str(),
                        Some("replace" | "delete" | "insert_before" | "insert_after")
                    )
                    || step
                        .get("scope")
                        .is_some_and(|scope| !matches!(scope.as_str(), Some("full" | "body")))
                    || step.get("symbol").is_none()
                    || step.get("text").is_some_and(|text| !text.is_string())
                    || step.as_object().is_none_or(|s| {
                        s.keys().any(|k| {
                            !matches!(
                                k.as_str(),
                                "operation" | "symbol" | "scope" | "nearLine" | "text"
                            )
                        })
                    })
                {
                    return Err(V2Error::eparam(
                        "invalid symbol operation or mixed selectors",
                        "use symbol, operation and optional scope, nearLine, text",
                    ));
                }
            }
            if step.get("nodeStart").is_some() || step.get("nodeEnd").is_some() {
                if step.as_object().is_none_or(|o| o.len() != 3)
                    || !step["nodeStart"].is_u64()
                    || !step["nodeEnd"].is_u64()
                    || !step["text"].is_string()
                    || literal
                {
                    return Err(V2Error::eparam(
                        "invalid syntax-node step",
                        "use forge_ops rewrite",
                    ));
                }
            }
            if step.get("beforeSymbol").is_some() && step.get("afterSymbol").is_some() {
                return Err(V2Error::eparam(
                    "conflicting symbol anchors",
                    "choose one symbol boundary",
                ));
            }
            if let Some(value) = step.get("drift") {
                if !value.as_u64().is_some_and(|d| d <= 200)
                    || step
                        .get("expect")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                {
                    return Err(V2Error::eparam(
                        "drift requires expect and an integer from 0 to 200",
                        "omit drift for the default window",
                    ));
                }
            }
            for value in ["symbol", "beforeSymbol", "afterSymbol"]
                .iter()
                .filter_map(|key| step.get(key))
            {
                if value.as_str().is_none_or(|name| name.trim().is_empty()) {
                    return Err(V2Error::eparam(
                        "step symbol must be a nonempty exact qualified name",
                        "copy the name from forge_query symbols",
                    ));
                }
            }
            if let Some(value) = step.get("nearLine").filter(|value| !value.is_null()) {
                if !value
                    .as_u64()
                    .is_some_and(|line| line > 0 && line <= u32::MAX as u64)
                {
                    return Err(V2Error::eparam(
                        "step nearLine must be a positive 32-bit line number",
                        "pass the 1-based line of the intended definition or match",
                    ));
                }
            }
            let parsed = EditStep::from_value(step).ok_or_else(|| {
                V2Error::eparam(
                    "every step must be an object",
                    "steps take find/replaceWith, start/end/text, after/text",
                )
            })?;
            if literal {
                let ok_keys = parsed
                    .keys()
                    .iter()
                    .all(|k| ["find", "replaceWith"].contains(k))
                    && (parsed.op.is_none() || parsed.op.as_deref() == Some("target"));
                if !ok_keys {
                    return Err(V2Error::eparam("match=literal takes {find,replaceWith} (op omitted or target); line operations use match=block", "drop the extra step fields"));
                }
                if parsed.find.as_deref().map(str::is_empty).unwrap_or(true)
                    || parsed.replace_with.is_none()
                {
                    return Err(V2Error::eparam(
                        "match=literal requires nonempty find and explicit replaceWith",
                        "empty replaceWith deletes the match",
                    ));
                }
            }
            out.push(parsed);
        }
        Ok(out)
    };
    if req.get("pattern").is_some() {
        return Ok((
            Vec::new(),
            true,
            reason,
            expect_window,
            revert_on_syntax,
            receipt_diff,
            revision,
        ));
    }
    let mut plans = Vec::new();
    if let Some(files) = req.get("files").and_then(Value::as_array) {
        if files.is_empty() || files.len() > MAX_FILES {
            return Err(V2Error::eparam(
                format!("files requires 1-{MAX_FILES} file entries"),
                "split the batch",
            ));
        }
        if req.get("path").is_some() || req.get("steps").is_some() {
            return Err(V2Error::eparam(
                "provide either files or path/steps, not both",
                "multi-file batches use files alone",
            ));
        }
        for entry in files {
            let obj = entry.as_object().ok_or_else(|| {
                V2Error::eparam(
                    "each files entry must be {path, steps}",
                    "files:[{path, steps}]",
                )
            })?;
            let path = obj
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if path.is_empty() {
                return Err(V2Error::eparam(
                    "each files entry needs a path",
                    "files:[{path, steps}]",
                ));
            }
            for key in obj.keys() {
                if !["path", "steps", "revision"].contains(&key.as_str()) {
                    return Err(V2Error::eparam(
                        format!("unknown files entry field: {key}"),
                        "entries take path, steps and optional revision",
                    ));
                }
            }
            let steps = steps_from(obj.get("steps").unwrap_or(&Value::Null))?;
            let file_revision = match obj.get("revision") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) if value == "absent" || !value.trim().is_empty() => {
                    Some(value.trim().to_string())
                }
                _ => {
                    return Err(V2Error::eparam(
                        "files entry revision must be a sha256 string",
                        "copy that file's revision from forge_query read",
                    ))
                }
            };
            plans.push(FilePlan {
                path: path.to_string(),
                steps,
                replace_all: false,
                revision: file_revision,
            });
        }
    } else if let Some(path) = req
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(find) = req.get("find").and_then(Value::as_str).map(str::to_string) {
            if req.get("steps").is_some() {
                return Err(V2Error::eparam(
                    "provide either steps or the find/replaceWith single-step shorthand, not both",
                    "drop one of them",
                ));
            }
            let replace_with = req.get("replaceWith").and_then(Value::as_str).unwrap_or("");
            if req.get("replaceWith").is_none() {
                return Err(V2Error::eparam(
                    "replaceWith is required with find",
                    "use an empty string to delete the matched block",
                ));
            }
            let step = EditStep {
                find: Some(find.clone()),
                replace_with: Some(replace_with.to_string()),
                ..Default::default()
            };
            let replace_all = literal
                && req
                    .get("replaceAll")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            plans.push(FilePlan {
                path: path.to_string(),
                steps: vec![step],
                replace_all,
                revision: None,
            });
        } else {
            let steps = steps_from(req.get("steps").unwrap_or(&Value::Null))?;
            if req.get("replaceWith").is_some() || req.get("replaceAll").is_some() {
                return Err(V2Error::eparam(
                    "replaceAll requires the single find/replaceWith shorthand",
                    "batch distinct changes with steps",
                ));
            }
            plans.push(FilePlan {
                path: path.to_string(),
                steps,
                replace_all: false,
                revision: None,
            });
        }
    } else {
        return Err(V2Error::eparam(
            "path is required",
            "use files:[{path, steps}] for text, line or symbol operations",
        ));
    }
    Ok((
        plans,
        literal,
        reason,
        expect_window,
        revert_on_syntax,
        receipt_diff,
        revision,
    ))
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Read-only replacement target discovery for the host's locks and write intents.
pub fn replacement_targets(req: &Value, workspace_root: &str) -> Result<(Value, String), V2Error> {
    let plan = crate::replace_v2::resolve(req, workspace_root)?;
    let value = json!({ "files": plan.files.iter().map(|file| &file.path).collect::<Vec<_>>(),
        "planRevision": plan.plan_revision, "matched": plan.matched, "filesMatched": plan.files.len(), "notes": plan.notes });
    Ok((
        value,
        format!(
            "{} literal occurrence(s) in {} file(s); no writes",
            plan.matched,
            plan.files.len()
        ),
    ))
}

/// Protocol v2 `edit` entry point. Preview uses exactly the same planning and
/// syntax checks, but never enters ticket persistence or file publication.
pub fn edit(req: &Value, workspace_root: &str) -> Result<(Value, String), V2Error> {
    // The SDK can deliver a valid diagnostic as a successful invocation. State
    // the business outcome once, after ticket/capsule handling has finished.
    let (mut value, body) = run_edit(req, workspace_root)?;
    let written = value["status"] == "ok" && value["batch"].as_u64().is_some_and(|n| n > 0);
    value["written"] = json!(written);
    if !written {
        value["applied"] = json!(0);
        if let Some(reports) = value.get_mut("reports").and_then(Value::as_array_mut) {
            for report in reports {
                if matches!(report["status"].as_str(), Some("applied" | "drifted")) {
                    report["status"] = json!("not_applied");
                }
            }
        }
    }
    let status = value["status"].as_str().unwrap_or("unknown");
    let header = format!("[status={status} written={written}]");
    let rendered = match status {
        "staged" => format!(
            "{header} Staged {} step(s) across {} file(s). Capsule {} expires in 15 minutes. Commit once with forge_ops commit(capsuleId=\"{}\", reason=\"...\").{body}",
            value["wouldApply"], value["staged"]["files"], value["capsuleId"], value["capsuleId"],
        ),
        "preview" => format!(
            "{header} Would apply {} step(s). No capsule issued.{body}", value["wouldApply"],
        ),
        _ => format!("{header} {body}"),
    };
    Ok((value, rendered))
}

fn run_edit(req: &Value, workspace_root: &str) -> Result<(Value, String), V2Error> {
    let dry_run = match req.get("dryRun") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        _ => {
            return Err(V2Error::eparam(
                "dryRun must be a boolean",
                "use dryRun=true for a read-only preview",
            ))
        }
    };
    if let Some(capsule_id) = req
        .get("capsuleId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if dry_run {
            return Err(V2Error::eparam(
                "capsuleId cannot be combined with dryRun",
                "commit a reviewed capsule with reason, or preview the original edit again",
            ));
        }
        return commit_edit_capsule(req, capsule_id, workspace_root);
    }
    if !dry_run
        && req.get("reason").is_some_and(|value| !value.is_null())
        && !req
            .get("reason")
            .and_then(Value::as_str)
            .is_some_and(|reason| !reason.trim().is_empty())
        && req.get("ticket").is_none()
    {
        return Err(V2Error::eparam(
            "reason must be a nonempty string when supplied",
            "omit reason to preview and stage a capsule, or pass a nonempty reason to commit directly",
        ));
    }
    let reason = req
        .get("reason")
        .and_then(Value::as_str)
        .is_some_and(|reason| !reason.trim().is_empty());
    if !dry_run && !reason && req.get("ticket").is_none() {
        return stage_edit_capsule(req, workspace_root);
    }
    let replacement = if req.get("pattern").is_some() {
        Some(crate::replace_v2::resolve(req, workspace_root)?)
    } else {
        None
    };
    let (mut value, mut rendered) =
        edit_inner(req, workspace_root, dry_run, replacement.as_ref(), &[])?;
    if dry_run {
        value["dryRun"] = json!(true);
    }
    if let Some(plan) = replacement {
        value["planRevision"] = json!(plan.plan_revision);
        value["matched"] = json!(plan.matched);
        value["filesMatched"] = json!(plan.files.len());
        let notes = value
            .as_object_mut()
            .unwrap()
            .entry("notes")
            .or_insert_with(|| json!([]));
        if let Some(notes) = notes.as_array_mut() {
            notes.extend(plan.notes.iter().cloned().map(Value::String));
        }
        rendered.push_str(&format!(
            "\n[{} literal occurrence(s) in {} file(s); planRevision={}]",
            plan.matched,
            plan.files.len(),
            plan.plan_revision
        ));
        for note in plan.notes {
            rendered.push_str(&format!("\n[{note}]"));
        }
    }
    Ok((value, rendered))
}

fn resolved_edit_path(root: &Path, raw: &str) -> Result<std::path::PathBuf, V2Error> {
    let given = Path::new(raw);
    let candidate = if given.is_absolute() {
        given.to_path_buf()
    } else {
        root.join(given)
    };
    if let Ok(file) = candidate.canonicalize() {
        return Ok(file);
    }
    let parent = candidate.parent().ok_or_else(|| {
        V2Error::eparam(
            "edit path has no parent directory",
            "use a workspace file path",
        )
    })?;
    let name = candidate.file_name().ok_or_else(|| {
        V2Error::eparam("edit path has no file name", "use a workspace file path")
    })?;
    let parent = parent.canonicalize().map_err(|error| {
        V2Error::eio(
            format!("cannot resolve edit parent directory: {error}"),
            "check the path and retry",
        )
    })?;
    Ok(parent.join(name))
}

/// Pin the reviewed source revisions into the persisted request. The capsule
/// stores only the original edit request and these hashes, so commit replans
/// through the same transactional edit kernel and refuses source drift.
fn pin_capsule_revisions(
    request: &mut Value,
    preview: &Value,
    workspace_root: &str,
) -> Result<(), V2Error> {
    let root = Path::new(workspace_root).canonicalize().map_err(|error| {
        V2Error::eio(
            format!("cannot resolve edit capsule workspace: {error}"),
            "pass an existing workspace root",
        )
    })?;
    let files = preview
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            V2Error::eparam(
                "edit preview did not include file revisions",
                "redo the preview",
            )
        })?;
    let mut revisions = std::collections::HashMap::new();
    for item in files {
        let raw = item.get("path").and_then(Value::as_str).unwrap_or("");
        let revision = item.get("revision").and_then(Value::as_str).unwrap_or("");
        if raw.is_empty() || revision.is_empty() {
            return Err(V2Error::eparam(
                "edit preview is missing a path revision",
                "narrow the edit and preview it again",
            ));
        }
        let path = resolved_edit_path(&root, raw)?;
        revisions.insert(path.to_string_lossy().into_owned(), revision.to_string());
    }
    let object = request.as_object_mut().ok_or_else(|| {
        V2Error::eparam(
            "edit capsule request must be an object",
            "redo the edit request",
        )
    })?;
    if let Some(entries) = object.get_mut("files").and_then(Value::as_array_mut) {
        for entry in entries {
            let raw = entry.get("path").and_then(Value::as_str).unwrap_or("");
            let path = resolved_edit_path(&root, raw)?;
            let revision = revisions
                .get(&path.to_string_lossy().into_owned())
                .ok_or_else(|| {
                    V2Error::erev(
                        format!("edit preview did not pin {raw}"),
                        "redo the edit preview against the current files",
                    )
                })?;
            entry["revision"] = json!(revision);
        }
    } else if let Some(raw) = object.get("path").and_then(Value::as_str) {
        let path = resolved_edit_path(&root, raw)?;
        let revision = revisions
            .get(&path.to_string_lossy().into_owned())
            .ok_or_else(|| {
                V2Error::erev(
                    format!("edit preview did not pin {raw}"),
                    "redo the edit preview against the current files",
                )
            })?;
        object.insert("revision".into(), json!(revision));
    } else {
        return Err(V2Error::eparam(
            "edit capsule request is missing file targets",
            "redo the edit with path or files",
        ));
    }
    Ok(())
}

fn stage_edit_capsule(req: &Value, workspace_root: &str) -> Result<(Value, String), V2Error> {
    let mut preview_req = req.clone();
    let preview_object = preview_req
        .as_object_mut()
        .ok_or_else(|| V2Error::eparam("edit request must be an object", "pass an edit request"))?;
    preview_object.insert("reason".into(), json!("preview"));
    preview_object.insert("dryRun".into(), json!(true));
    preview_object.remove("capsuleId");
    let (mut preview, rendered) = run_edit(&preview_req, workspace_root)?;
    if preview.get("status").and_then(Value::as_str) != Some("preview")
        || preview
            .get("wouldApply")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            == 0
        || preview.pointer("/diff/complete").and_then(Value::as_bool) != Some(true)
    {
        return Ok((preview, rendered));
    }
    let mut saved_request = req.clone();
    let saved = saved_request
        .as_object_mut()
        .ok_or_else(|| V2Error::eparam("edit request must be an object", "pass an edit request"))?;
    saved.remove("reason");
    saved.remove("dryRun");
    saved.remove("capsuleId");
    saved.remove("teamTaskId");
    if saved.get("pattern").is_some() {
        let expected_plan = preview
            .get("planRevision")
            .and_then(Value::as_str)
            .filter(|revision| !revision.is_empty())
            .ok_or_else(|| {
                V2Error::eparam(
                    "replacement preview did not include its plan revision",
                    "redo the preview with a narrower scope",
                )
            })?;
        saved.insert("expectedPlan".into(), json!(expected_plan));
    } else {
        pin_capsule_revisions(&mut saved_request, &preview, workspace_root)?;
    }
    let root = Path::new(workspace_root).canonicalize().map_err(|error| {
        V2Error::eio(
            format!("cannot resolve edit capsule workspace: {error}"),
            "pass an existing workspace root",
        )
    })?;
    let capsule_id = ledger::create_edit_capsule(&json!({
        "kind":"edit_capsule",
        "workspace":root.to_string_lossy(),
        "actor":req.get("actor").and_then(Value::as_str).unwrap_or("unknown"),
        "dsh":req.get("dsh").cloned().unwrap_or(Value::Null),
        "request":saved_request,
    }))?;
    let file_count = preview["files"].as_array().map_or(0, Vec::len);
    let step_count = preview["wouldApply"].as_u64().unwrap_or(0);
    preview["status"] = json!("staged");
    preview["dryRun"] = json!(false);
    preview["capsuleId"] = json!(capsule_id);
    preview["staged"] = json!({"count":step_count,"files":file_count});
    if let Some(notes) = preview.get_mut("notes").and_then(Value::as_array_mut) {
                notes.push(json!("A one-time 15-minute capsule was issued. No project files written. Commit with forge_ops commit(capsuleId, reason). Source drift invalidates the capsule."));
    }
    Ok((preview, rendered))
}

fn commit_edit_capsule(
    req: &Value,
    capsule_id: &str,
    workspace_root: &str,
) -> Result<(Value, String), V2Error> {
    const ALLOWED: &[&str] = &[
        "capsuleId",
        "reason",
        "receipt",
        "actor",
        "dsh",
        "root",
        "id",
        "method",
        "v",
        "teamTaskId",
    ];
    if let Some(key) = req
        .as_object()
        .into_iter()
        .flat_map(|object| object.keys())
        .find(|key| !ALLOWED.contains(&key.as_str()))
    {
        return Err(V2Error::eparam(
            format!(
                "an edit capsule commit takes capsuleId, reason and optional receipt; drop {key:?}"
            ),
            "re-send with capsuleId and a nonempty reason",
        ));
    }
    let reason = req
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .ok_or_else(|| {
            V2Error::eparam(
                "reason is required to commit an edit capsule",
                "pass capsuleId and a nonempty reason",
            )
        })?;
    let capsule = ledger::load_ticket(capsule_id)?;
    let payload = capsule.get("payload").ok_or_else(|| {
        V2Error::eambig("edit capsule payload is missing", "redo the edit preview")
    })?;
    if payload.get("kind").and_then(Value::as_str) != Some("edit_capsule") {
        return Err(V2Error::eparam(
            "the supplied id is not an edit capsule",
            "pass capsuleId returned by a staged edit preview",
        ));
    }
    let requested_root = Path::new(workspace_root).canonicalize().map_err(|error| {
        V2Error::eio(
            format!("cannot resolve workspace root: {error}"),
            "retry from the active workspace",
        )
    })?;
    if payload.get("workspace").and_then(Value::as_str)
        != Some(requested_root.to_string_lossy().as_ref())
    {
        return Err(V2Error::eambig(
            "edit capsule belongs to a different workspace",
            "return to the original workspace or redo the preview",
        ));
    }
    let actor = req
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if payload.get("actor").and_then(Value::as_str) != Some(actor)
        || payload.get("dsh").unwrap_or(&Value::Null) != req.get("dsh").unwrap_or(&Value::Null)
    {
        return Err(V2Error::eambig(
            "edit capsule belongs to a different DSH Agent or Team task",
            "commit it from the originating Agent or redo the preview",
        ));
    }
    let mut saved = payload.get("request").cloned().ok_or_else(|| {
        V2Error::eambig("edit capsule request is missing", "redo the edit preview")
    })?;
    let saved_object = saved.as_object_mut().ok_or_else(|| {
        V2Error::eambig("edit capsule request is invalid", "redo the edit preview")
    })?;
    saved_object.insert("reason".into(), json!(reason));
    saved_object.insert("actor".into(), json!(actor));
    saved_object.insert("dsh".into(), req.get("dsh").cloned().unwrap_or(Value::Null));
    if let Some(receipt) = req.get("receipt") {
        saved_object.insert("receipt".into(), receipt.clone());
    }
    // Consume before entering the writer so even an error cannot replay a
    // previously authorized capsule against a later workspace state.
    ledger::delete_ticket(capsule_id);
    run_edit(&saved, workspace_root)
}

/// Resolve capsule targets for the host's write-intent and lock boundary.
/// Identity and workspace checks happen here and again immediately before the
/// Rust transaction consumes the capsule.
pub fn edit_capsule_targets(req: &Value, workspace_root: &str) -> Result<(Value, String), V2Error> {
    const ALLOWED: &[&str] = &["capsuleId", "actor", "dsh", "root", "id", "method", "v"];
    if let Some(key) = req
        .as_object()
        .into_iter()
        .flat_map(|object| object.keys())
        .find(|key| !ALLOWED.contains(&key.as_str()))
    {
        return Err(V2Error::eparam(
            format!("edit capsule target lookup does not accept {key:?}"),
            "pass only capsuleId and active Agent identity",
        ));
    }
    let capsule_id = req
        .get("capsuleId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            V2Error::eparam("capsuleId is required", "pass the staged edit capsule id")
        })?;
    let capsule = ledger::load_ticket(capsule_id)?;
    let payload = capsule.get("payload").ok_or_else(|| {
        V2Error::eambig("edit capsule payload is missing", "redo the edit preview")
    })?;
    let root = Path::new(workspace_root).canonicalize().map_err(|error| {
        V2Error::eio(
            format!("cannot resolve workspace root: {error}"),
            "retry from the active workspace",
        )
    })?;
    if payload.get("kind").and_then(Value::as_str) != Some("edit_capsule")
        || payload.get("workspace").and_then(Value::as_str) != Some(root.to_string_lossy().as_ref())
    {
        return Err(V2Error::eambig(
            "edit capsule belongs to a different workspace or has the wrong type",
            "return to the originating workspace or redo the preview",
        ));
    }
    let actor = req
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    if payload.get("actor").and_then(Value::as_str) != Some(actor)
        || payload.get("dsh").unwrap_or(&Value::Null) != req.get("dsh").unwrap_or(&Value::Null)
    {
        return Err(V2Error::eambig(
            "edit capsule belongs to a different DSH Agent or Team task",
            "resolve it from the originating Agent or redo the preview",
        ));
    }
    let saved = payload.get("request").ok_or_else(|| {
        V2Error::eambig("edit capsule request is missing", "redo the edit preview")
    })?;
    let mut paths = Vec::new();
    if saved.get("pattern").is_some() {
        let plan = crate::replace_v2::resolve(saved, workspace_root)?;
        paths.extend(plan.files.into_iter().map(|file| file.path));
    } else if let Some(entries) = saved.get("files").and_then(Value::as_array) {
        for entry in entries {
            if let Some(path) = entry.get("path").and_then(Value::as_str) {
                paths.push(
                    resolved_edit_path(&root, path)?
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    } else if let Some(path) = saved.get("path").and_then(Value::as_str) {
        paths.push(
            resolved_edit_path(&root, path)?
                .to_string_lossy()
                .into_owned(),
        );
    }
    if paths.is_empty() {
        return Err(V2Error::eambig(
            "edit capsule has no file targets",
            "redo the edit preview",
        ));
    }
    paths.sort();
    paths.dedup();
    Ok((
        json!({"files":paths}),
        format!("{} staged file target(s)", paths.len()),
    ))
}

fn edit_inner(
    req: &Value,
    workspace_root: &str,
    dry_run: bool,
    replacement: Option<&crate::replace_v2::ReplacementPlan>,
    selections: &[Vec<(usize, StepCandidate)>],
) -> Result<(Value, String), V2Error> {
    let actor = req
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let dsh = ledger::parse_dsh_origin(req.get("dsh"))?;
    // Ticket reply: the saved batch is replayed against its original snapshot.
    // Wire-protocol fields (id/method/v) and the caller-resolved root are not
    // business arguments — a flat JSON request carries them on every call.
    if let Some(ticket_id) = req
        .get("ticket")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        const WIRE_FIELDS: &[&str] = &[
            "ticket",
            "choice",
            "receipt",
            "dryRun",
            "root",
            "id",
            "method",
            "v",
            "actor",
            "dsh",
            "teamTaskId",
        ];
        let foreign: Vec<&String> = req
            .as_object()
            .map(|obj| {
                obj.keys()
                    .filter(|k| !WIRE_FIELDS.contains(&k.as_str()))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(key) = foreign.first() {
            return Err(V2Error::eparam(
                format!("a ticket reply takes only {{ticket, choice, receipt?}} — drop \"{key}\""),
                "re-send with ticket, choice (and receipt) alone",
            ));
        }
        return ticket_reply(
            ticket_id,
            req.get("choice"),
            req.get("receipt").and_then(Value::as_str) == Some("diff"),
            workspace_root,
            dry_run,
            &actor,
            dsh.as_ref(),
        );
    }
    let (mut plans, literal, reason, expect_window, revert_on_syntax, receipt_diff, revision) =
        parse_edit_request(req)?;
    if let Some(replacement) = replacement {
        plans = replacement
            .files
            .iter()
            .map(|file| FilePlan {
                path: file.path.clone(),
                steps: vec![EditStep {
                    find: Some(replacement.pattern.clone()),
                    replace_with: Some(replacement.replacement.clone()),
                    ..Default::default()
                }],
                replace_all: true,
                revision: Some(file.revision.clone()),
            })
            .collect();
    }
    let receipt_diff = receipt_diff || dry_run;
    ledger::reject_duplicate_paths(plans.iter().map(|plan| Path::new(&plan.path)))?;
    let store = ledger::store_for(workspace_root);
    if !dry_run {
        ledger::preflight_edit(&store)?;
    }

    // Single file or multi-file batch. Everything plans before anything writes;
    // the optional CAS revision is checked against disk before each plan.
    let mut planned_files: Vec<(FilePlan, PlannedFile)> = Vec::new();
    let mut decisions = Vec::<Value>::new();
    let mut revisions = Vec::new();
    let mut batch_bytes = 0usize;
    for (file_index, plan) in plans.iter().enumerate() {
        let expected = plan.revision.as_deref().or(revision.as_deref());
        cas_check(&plan.path, expected)?;
        let pinned = selections
            .get(file_index)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let outcome = plan_file(plan, pinned, expect_window, literal)?;
        let actual = match &outcome {
            PlanOutcome::Planned(file) if file.created => "absent".to_string(),
            PlanOutcome::Planned(file) => sha256_hex(&file.old_raw),
            PlanOutcome::Ticket { revision, .. } => revision.clone(),
            PlanOutcome::Failed { .. } => String::new(),
        };
        if !actual.is_empty() && expected.is_some_and(|rev| !rev.eq_ignore_ascii_case(&actual)) {
            return Err(V2Error::erev(
                format!("revision changed while reading {}", plan.path),
                "refresh the source",
            ));
        }
        revisions.push(actual);
        match outcome {
            PlanOutcome::Failed { reason, reports } => {
                if plans.len() == 1 {
                    let rendered = failure_render(&reason, &reports);
                    let value = json!({ "status": "error", "reason": reason, "notes": [reason.clone()], "reports": reports.iter().map(|r| r.to_value()).collect::<Vec<_>>() });
                    return Ok((value, rendered));
                }
                return Err(V2Error::eparam(
                    format!("{}: {reason}", plan.path),
                    "fix the failing step; a batch lands whole or writes nothing",
                ));
            }
            PlanOutcome::Ticket { groups, .. } => {
                for mut group in groups {
                    group["fileIndex"] = json!(file_index);
                    group["path"] = json!(rel_forward(workspace_root, &plan.path));
                    decisions.push(group);
                }
            }
            PlanOutcome::Planned(planned) => {
                batch_bytes = batch_bytes
                    .saturating_add(planned.old_raw.len())
                    .saturating_add(planned.new_raw.len());
                if batch_bytes > MAX_BATCH_BYTES {
                    return Err(V2Error::epage(
                        format!(
                            "batch exceeds the {}-byte total planned payload cap",
                            MAX_BATCH_BYTES
                        ),
                        "split the edit into smaller batches; nothing written",
                    ));
                }
                planned_files.push((
                    FilePlan {
                        path: plan.path.clone(),
                        steps: plan.steps.clone(),
                        replace_all: false,
                        revision: plan.revision.clone(),
                    },
                    planned,
                ));
            }
        }
    }

    if !decisions.is_empty() {
        if !selections.is_empty() {
            return Err(V2Error::eambig(
                "a new decision is required",
                "repeat the original edit",
            ));
        }
        let groups = Value::Array(decisions);
        if crate::budget::json_bytes(&groups) > 24 * 1024 {
            return Err(V2Error::epage(
                "choice list exceeds the response budget",
                "narrow the targets using symbol or nearLine",
            ));
        }
        let single = groups.as_array().unwrap().len() == 1;
        let mut result = json!({"status":"ambiguous","applied":0,"dryRun":dry_run});
        if single {
            result["file"] = groups[0]["path"].clone();
            result["candidates"] = groups[0]["candidates"].clone();
        } else {
            result["ambiguities"] = groups.clone();
        }
        let mut rendered = if dry_run {
            result["notes"]=json!(["No files or tickets changed. Refine the edit or request a choice ticket with reason."]);
            "preview: ambiguous target; no ticket was created or consumed".to_owned()
        } else {
            let files:Vec<_>=plans.iter().zip(revisions).map(|(p,revision)|json!({"path":p.path,"revision":revision,"steps":p.steps.iter().map(step_value).collect::<Vec<_>>() })).collect();
            let ticket = ledger::create_ticket(
                &json!({"workdir":workspace_root,"actor":actor,"dsh":dsh,"files":files,"groups":groups,"reason":reason,"expectReanchor":expect_window!=0,"revertOnSyntaxError":revert_on_syntax}),
            )?;
            result["status"] = json!("ticket");
            result["ticket"] = json!(ticket);
            let hint = if single {
                "<index>"
            } else {
                "<file.step:index;file.step:all>"
            };
            format!("ambiguous target or weak match — nothing written. Use forge_ops resolve(ticket=\"{ticket}\", choice=\"{hint}\")")
        };
        for group in groups.as_array().unwrap() {
            rendered.push_str(&format!(
                "\n{}.{} {} ({})",
                group["fileIndex"], group["stepIndex"], group["path"], group["tier"]
            ));
            for c in group["candidates"].as_array().unwrap() {
                rendered.push_str(&format!(
                    "\n  [{}] L{}-{} {} {}",
                    c["index"],
                    c["start"],
                    c["end"],
                    c["scope"].as_str().unwrap_or(""),
                    c["preview"].as_str().unwrap_or("")
                ));
            }
        }
        return Ok((result, rendered));
    }

    // Syntax gate + no-change detection per file, then one ledger batch.
    let mut commits: Vec<CommitFile> = Vec::new();
    let mut applied = 0usize;
    let mut skipped = 0usize;
    let mut all_reports: Vec<StepReport> = Vec::new();
    let mut syntax_warnings: Vec<String> = Vec::new();
    let mut diagnostics = Vec::new();
    let mut diffs: Vec<(String, String, String)> = Vec::new(); // (rel, before, after)
    let mut impact_changes: Vec<(String, String, String)> = Vec::new(); // (rel, before, after)
    let mut changed_any = false;
    let mut created_any = false;
    for (plan, planned) in planned_files.iter_mut() {
        all_reports.extend(planned.reports.iter().cloned());
        let shown = rel_forward(workspace_root, &plan.path);
        if let Some(issue) = crate::diagnostics::change(Path::new(&plan.path),
            (!planned.created).then_some(planned.old_text.as_str()), &planned.planned_text, &shown)? {
            let summary = crate::diagnostics::summary(&issue);
            if revert_on_syntax && issue["introduced"]==true {
                let reason=format!("{summary} — nothing written");
                if plans.len()>1 {return Err(V2Error::esyntax(reason,"correct the proposed edit"));}
                let value=json!({"status":"error","reason":reason,"notes":[reason],"diagnostics":[issue],
                    "reports":planned.reports.iter().map(|r| r.to_value()).collect::<Vec<_>>()});
                return Ok((value,format!("error: ESYNTAX: {reason}\nrecover: correct the proposed edit")));
            }
            let label=if issue["introduced"]==true {"new error allowed by allowSyntaxErrors"}else{"pre-existing error remains"};
            syntax_warnings.push(format!("{summary} ({label})"));
            diagnostics.push(issue);
        }
        // Syntax gate: refuse when the planned text introduces errors into a
        // file, even when the source already contained syntax errors.
        let language = detect_lang(&plan.path).filter(|l| lang::supported(l));
        if let Some(l) = language {
            if let Some(delta) = syntax_delta(planned, &plan.path, l) {
                if let Some(added)=&delta.added {
                    for site in added.iter().take(5) {
                        let mut issue=crate::diagnostics::site(l,site);
                        issue["path"]=json!(shown);
                        issue["introduced"]=json!(true);
                        diagnostics.push(issue);
                    }
                }
                if revert_on_syntax {
                    if let Some(reason) = syntax_refusal(&plan.path, &planned.planned_text, &delta)
                    {
                        if plans.len() == 1 {
                            let value = json!({
                                "status": "error",
                                "reason": reason,
                                "diagnostics": diagnostics,
                                "notes": [reason.clone()],
                                "reports": planned.reports.iter().map(|r| r.to_value()).collect::<Vec<_>>(),
                            });
                            return Ok((
                                value,
                                format!(
                                    "error: ESYNTAX: {reason}\nrecover: correct the proposed edit"
                                ),
                            ));
                        }
                        return Err(V2Error::esyntax(
                            format!("{}: {reason}", plan.path),
                            "correct the proposed edit",
                        ));
                    }
                }
                if let Some(warning) = syntax_warning(planned, &delta) {
                    syntax_warnings.push(warning);
                }
            }
        }
        // Creating an empty file has no byte delta against the absent file but
        // is still a real ledger mutation that must land.
        let no_change = planned.new_raw == planned.old_raw && !planned.created;
        if no_change {
            continue;
        }
        changed_any = true;
        created_any |= planned.created;
        applied += planned
            .reports
            .iter()
            .filter(|r| r.status == "applied" || r.status == "drifted")
            .count();
        skipped += planned
            .reports
            .iter()
            .filter(|r| r.status == "skipped")
            .count();
        let rel = rel_forward(workspace_root, &plan.path);
        impact_changes.push((rel.clone(), planned.old_text.clone(), planned.planned_text.clone()));
        if receipt_diff {
            diffs.push((rel, planned.old_text.clone(), planned.planned_text.clone()));
        }
        commits.push(CommitFile {
            path: plan.path.clone(),
            old_raw: planned.old_raw.clone(),
            new_raw: planned.new_raw.clone(),
            enc: planned.enc,
            created: planned.created,
        });
    }

    if dry_run {
        let notes = syntax_warnings
            .iter()
            .map(|note| {
                note.replace(
                    "content was written because revertOnSyntaxError is false",
                    "preview only; content was not written",
                )
            })
            .collect();
        let (mut value, rendered)=preview_files(&planned_files, workspace_root, notes);
        if !diagnostics.is_empty() {value["diagnostics"]=Value::Array(diagnostics);}
        return Ok((value,rendered));
    }
    if !changed_any {
        let notes = vec!["content identical — nothing written, nothing recorded".to_string()];
        let rendered = format!(
            "applied {} step(s) — content identical, nothing written",
            applied
        );
        let value = json!({
            "status": "ok",
            "applied": applied,
            "skipped": skipped,
            "files": plans.iter().map(|p| json!({ "path": p.path, "changed": false })).collect::<Vec<_>>(),
            "notes": notes,
            "reports": all_reports.iter().map(|r| r.to_value()).collect::<Vec<_>>(),
        });
        return Ok((value, rendered));
    }

    let (batch, committed, external) =
        commit_files(&store, commits, &reason, &actor, dsh.as_ref())?;
    let files: Vec<Value> = committed
        .iter()
        .map(|file| json!({ "path": file.rel, "revision": file.revision, "changed": true, "created": file.created }))
        .collect();
    let mut notes: Vec<String> = syntax_warnings;
    if let Some(external_batch) = external {
        notes.insert(
            0,
            format!("an external change was snapshotted first as batch #{external_batch}"),
        );
    }
    if !impact_changes.is_empty() && !workspace_root.trim().is_empty() {
        let changed_refs: Vec<crate::write_impact::ChangedFile<'_>> = impact_changes
            .iter()
            .map(|(rel, before, after)| crate::write_impact::ChangedFile {
                rel_path: rel.as_str(),
                before: before.as_str(),
                after: after.as_str(),
            })
            .collect();
        notes.extend(crate::write_impact::analyze(workspace_root, &changed_refs));
    }
    // Receipt.
    let mut lines = vec![format!(
        "applied {applied} step(s){} — batch #{batch} in the ledger",
        if skipped > 0 {
            format!(", skipped {skipped}")
        } else {
            String::new()
        },
    )];
    if created_any {
        lines.insert(1, "(file created)".to_string());
    }
    lines.extend(
        committed
            .iter()
            .map(|file| format!("  {} revision={}", file.rel, file.revision)),
    );
    for report in &all_reports {
        let ordinary = receipt_diff
            && report.status == "applied"
            && report.reason.is_none()
            && report.drift.is_none()
            && !report.anchors_preserved
            && !report.indent_shifted
            && report.symbol.is_none();
        if ordinary {
            continue;
        }
        if report.status == "skipped" && report.reason.is_none() {
            continue;
        }
        let mut bits = vec![report.op.clone(), report.status.clone()];
        if let Some(drift) = report.drift {
            bits.push(format!("drift {}{drift}", if drift > 0 { "+" } else { "" }));
        }
        if report.anchors_preserved {
            bits.push("anchors kept".into());
        }
        if report.indent_shifted {
            bits.push("re-indented".into());
        }
        if let Some(sym) = &report.symbol {
            bits.push(format!("in {sym}"));
        }
        if let Some(range) = &report.original_range {
            bits.push(format!("orig L{}-{}", range.start, range.end));
        }
        if let Some(range) = &report.new_range {
            bits.push(format!("new L{}-{}", range.start, range.end));
        }
        let reason_text = report
            .reason
            .as_ref()
            .map(|r| format!(" — {r}"))
            .unwrap_or_default();
        lines.push(format!(
            "  step {}: {}{}",
            report.index,
            bits.join(", "),
            reason_text
        ));
    }
    // Notes render under the receipt: they are facts about the commit.
    for note in &notes {
        lines.push(format!("[{note}]"));
    }
    let mut value = json!({
        "status": "ok",
        "batch": batch,
        "applied": applied,
        "skipped": skipped,
        "files": files,
        "notes": notes,
        "reports": all_reports.iter().map(|r| r.to_value()).collect::<Vec<_>>(),
    });
    if !diagnostics.is_empty() {value["diagnostics"]=Value::Array(diagnostics);}
    if receipt_diff {
        let mut hunks_value: Vec<Value> = Vec::new();
        let mut hunk_lines: Vec<String> = Vec::new();
        let mut total = 0usize;
        let mut complete = true;
        for (rel, before, after) in &diffs {
            let (hunks, coarse) = diff_hunks(before, after);
            total += hunks.len();
            for hunk in hunks {
                if coarse {
                    complete = false;
                }
                hunk_lines.push(format!("{rel} {}", hunk.header));
                for line in &hunk.lines {
                    hunk_lines.push(format!(
                        "{}{}",
                        line["kind"].as_str().unwrap_or(" "),
                        line["text"].as_str().unwrap_or("")
                    ));
                }
                hunks_value
                    .push(json!({ "path": rel, "header": hunk.header, "lines": hunk.lines }));
            }
        }
        value.as_object_mut().unwrap().insert(
            "diff".into(),
            json!({ "hunks": hunks_value, "complete": complete, "total": total }),
        );
        lines.extend(hunk_lines);
    }
    Ok((value, lines.join("\n")))
}

/// A preview never calls commit_files, creates blobs or updates known state.
/// Current and proposed hashes are distinguished so the proposed hash cannot be
/// mistaken for a CAS revision already on disk.
fn preview_files(
    files: &[(FilePlan, PlannedFile)],
    workspace_root: &str,
    mut notes: Vec<String>,
) -> (Value, String) {
    let mut would_apply = 0usize;
    let mut skipped = 0usize;
    let mut identities = Vec::new();
    let mut reports = Vec::new();
    let mut diffs = Vec::new();
    let mut blocks = Vec::new();
    let mut total_hunks = 0usize;
    let mut complete = true;
    let mut budget = 24 * 1024usize;
    for (plan, planned) in files {
        let changed = planned.created || planned.old_raw != planned.new_raw;
        if changed {
            would_apply += planned
                .reports
                .iter()
                .filter(|report| matches!(report.status.as_str(), "applied" | "drifted"))
                .count();
        }
        skipped += planned
            .reports
            .iter()
            .filter(|report| report.status == "skipped")
            .count();
        let relative = rel_forward(workspace_root, &plan.path);
        identities.push(json!({ "path": relative, "revision": if planned.created { "absent".to_string() } else { sha256_hex(&planned.old_raw) },
            "newRevision": sha256_hex(&planned.new_raw), "changed": changed, "created": planned.created }));
        for report in &planned.reports {
            let mut item = report.to_value();
            if matches!(report.status.as_str(), "applied" | "drifted") {
                item["status"] = json!("planned");
            }
            let bytes = crate::budget::json_bytes(&item);
            if bytes < budget {
                budget -= bytes;
                reports.push(item);
            } else {
                complete = false;
            }
        }
        if !changed {
            continue;
        }
        let (hunks, coarse) = diff_hunks(&planned.old_text, &normalize(&planned.planned_text));
        total_hunks += hunks.len();
        complete &= !coarse;
        for hunk in hunks {
            let value = json!({ "path": relative, "header": hunk.header, "lines": hunk.lines });
            let mut block = format!("{relative} {}", value["header"].as_str().unwrap_or(""));
            for line in value["lines"].as_array().unwrap() {
                block.push_str(&format!(
                    "\n{}{}",
                    line["kind"].as_str().unwrap_or(" "),
                    line["text"].as_str().unwrap_or("")
                ));
            }
            let bytes = crate::budget::json_bytes(&value) + block.len();
            if bytes < budget {
                budget -= bytes;
                diffs.push(value);
                blocks.push(block);
            } else {
                complete = false;
            }
        }
    }
    if !complete {
        notes.push("Preview diff/report budget reached or a coarse diff was used; narrow the selection for full detail.".into());
    }
    let value = json!({ "status": "preview", "dryRun": true, "applied": 0, "wouldApply": would_apply,
        "skipped": skipped, "files": identities, "reports": reports, "notes": notes,
        "diff": { "hunks": diffs, "complete": complete, "total": total_hunks } });
    // The caller adds the final header once it knows whether a capsule exists.
    let mut rendered = String::new();
    for item in value["files"].as_array().unwrap() {
        rendered.push_str(&format!(
            "\n  {} revision={} proposed={}",
            item["path"].as_str().unwrap_or(""),
            item["revision"].as_str().unwrap_or(""),
            item["newRevision"].as_str().unwrap_or("")
        ));
    }
    for block in blocks {
        rendered.push('\n');
        rendered.push_str(&block);
    }
    for note in notes {
        rendered.push_str(&format!("\n[{note}]"));
    }
    (value, rendered)
}

/// CAS revision check against the bytes on disk (protocol v2 EREV contract).
fn cas_check(path: &str, revision: Option<&str>) -> Result<(), V2Error> {
    let Some(expected) = revision else {
        return Ok(());
    };
    if expected == "absent" {
        match std::fs::symlink_metadata(path) {
            Ok(_) => {
                return Err(V2Error::erev(
                    format!(
                        "revision mismatch: {path} was absent in the edit preview but now exists"
                    ),
                    "re-read the current file and redo the edit",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(V2Error::eio(
                    format!("cannot verify absent edit target {path}: {error}"),
                    "check the target and redo the preview",
                ));
            }
        }
    }
    let Some(bytes) = std::fs::read(path).ok() else {
        return Err(V2Error::erev(
            format!("revision mismatch: {path} does not exist"),
            "re-read the file with forge_query read to get its current revision",
        ));
    };
    let actual = sha256_hex(&bytes);
    if actual != expected.to_lowercase() {
        return Err(V2Error::erev(
            format!("revision mismatch: {path} changed since the read; its actual revision is {actual}"),
            format!("re-read {path} with forge_query read and redo the edit against the new content, or re-send with revision=\"{actual}\""),
        ));
    }
    Ok(())
}

pub(crate) fn step_value(step: &EditStep) -> Value {
    let mut out = Map::new();
    if let Some(op) = &step.op {
        out.insert("op".into(), json!(op));
    }
    if let Some(start) = step.start {
        out.insert("start".into(), json!(start));
    }
    if let Some(end) = step.end {
        out.insert("end".into(), json!(end));
    }
    if let Some(after) = step.after {
        out.insert("after".into(), json!(after));
    }
    if let Some(find) = &step.find {
        out.insert("find".into(), json!(find));
    }
    if let Some(replace_with) = &step.replace_with {
        out.insert("replaceWith".into(), json!(replace_with));
    }
    if let Some(text) = &step.text {
        out.insert("text".into(), json!(text));
    }
    if let Some(expect) = &step.expect {
        out.insert("expect".into(), json!(expect));
    }
    if step.append {
        out.insert("append".into(), json!(true));
    }
    if let Some(operation) = &step.operation {
        out.insert("operation".into(), json!(operation));
        if step.body_only {
            out.insert("scope".into(), json!("body"));
        }
    }
    if let Some(name) = &step.anchor {
        out.insert(
            if step.before_anchor {
                "beforeSymbol"
            } else {
                "afterSymbol"
            }
            .into(),
            json!(name),
        );
    }
    if let Some(name) = &step.symbol {
        out.insert("symbol".into(), json!(name));
    }
    if let Some(line) = step.near_line {
        out.insert("nearLine".into(), json!(line));
    }
    if let Some(drift) = step.drift {
        out.insert("drift".into(), json!(drift));
    }
    if step.inline {
        out.insert("inline".into(), json!(true));
    }
    Value::Object(out)
}

fn candidates_value(candidates: &[StepCandidate]) -> Vec<Value> {
    candidates
        .iter()
        .enumerate()
        .map(|(index, c)| {
            let mut out = json!({ "index": index, "start": c.start, "end": c.end });
            if let Some(offset) = c.start_offset {
                out.as_object_mut()
                    .unwrap()
                    .insert("startOffset".into(), json!(offset));
            }
            if let Some(offset) = c.end_offset {
                out.as_object_mut()
                    .unwrap()
                    .insert("endOffset".into(), json!(offset));
            }
            out
        })
        .collect()
}

fn failure_render(reason: &str, reports: &[StepReport]) -> String {
    let mut lines = vec![format!("error: {reason}")];
    for report in reports
        .iter()
        .filter(|r| r.status == "failed" || r.status == "skipped")
    {
        if let Some(reason) = &report.reason {
            lines.push(format!(
                "  step {}: {}, {} — {reason}",
                report.index, report.op, report.status
            ));
        }
    }
    lines.join("\n")
}

fn ticket_payload(ticket_id: &str, workspace_root: &str) -> Result<Value, V2Error> {
    let ticket = ledger::load_ticket_readonly(ticket_id)?;
    let payload = ticket["payload"].clone();
    if let Some(root) = payload["workdir"].as_str() {
        if ledger::workspace_key(root) != ledger::workspace_key(workspace_root) {
            return Err(V2Error::eambig(
                "ticket belongs to a different workspace",
                "use the original workspace or issue a new edit",
            ));
        }
    }
    if payload["files"].as_array().is_none_or(Vec::is_empty)
        || payload["groups"].as_array().is_none_or(Vec::is_empty)
    {
        return Err(V2Error::eparam(
            "ticket has no file target",
            "issue a new edit",
        ));
    }
    Ok(payload)
}

fn same_ticket_origin(saved: Option<&Value>, current: Option<&ledger::DshLedgerOrigin>) -> bool {
    let saved = match saved.filter(|value| !value.is_null()) {
        None => return current.is_none(),
        Some(value) => match serde_json::from_value::<ledger::DshLedgerOrigin>(value.clone()) {
            Ok(origin) => origin,
            Err(_) => return false,
        },
    };
    let Some(current) = current else { return false };
    saved.session_id == current.session_id
        && saved.agent_id == current.agent_id
        && saved.team_id == current.team_id
        && saved.task.as_ref().map(|task| (&task.id, &task.owner_id))
            == current.task.as_ref().map(|task| (&task.id, &task.owner_id))
}

/// Resolve persisted targets for the host's write lock without consuming a ticket.
pub fn ticket_paths(ticket_id: &str, workspace_root: &str) -> Result<Vec<String>, V2Error> {
    let payload = ticket_payload(ticket_id, workspace_root)?;
    payload["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| {
            file["path"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| V2Error::eparam("invalid ticket target", "redo the edit"))
        })
        .collect()
}

/// Apply the batch a ticket parked, measured against the snapshot its
/// candidates came from. Changed content invalidates the ticket.
fn ticket_reply(
    ticket_id: &str,
    choice: Option<&Value>,
    receipt_diff: bool,
    workspace_root: &str,
    dry_run: bool,
    actor: &str,
    dsh: Option<&ledger::DshLedgerOrigin>,
) -> Result<(Value, String), V2Error> {
    let payload = ticket_payload(ticket_id, workspace_root)?;
    if payload["actor"].as_str() != Some(actor) || !same_ticket_origin(payload.get("dsh"), dsh) {
        return Err(V2Error::eambig(
            "ticket belongs to a different DSH Agent or Team task",
            "retry the original edit from its active Agent and Team task",
        ));
    }
    let files = payload["files"].as_array().unwrap();
    let groups = payload["groups"].as_array().unwrap();
    let mut choices = std::collections::HashMap::new();
    let invalid = || {
        V2Error::eparam(
            "supply one choice per ambiguous step",
            "use file.step:index;file.step:all, or step:index for one file",
        )
    };
    if groups.len() > 1 {
        for pair in choice
            .and_then(Value::as_str)
            .ok_or_else(invalid)?
            .split(';')
        {
            let (key, selected) = pair.trim().split_once(':').ok_or_else(invalid)?;
            let key = if files.len() == 1 && !key.contains('.') {
                format!("0.{key}")
            } else {
                key.to_string()
            };
            if choices.insert(key, json!(selected)).is_some() {
                return Err(invalid());
            }
        }
        if choices.len() != groups.len() {
            return Err(invalid());
        }
    }
    let mut pins = vec![vec![]; files.len()];
    for group in groups {
        let index = group["fileIndex"].as_u64().ok_or_else(invalid)? as usize;
        let step = group["stepIndex"].as_u64().ok_or_else(invalid)? as usize;
        let key = format!("{index}.{step}");
        let selected = if groups.len() == 1 {
            choice
        } else {
            Some(choices.get(&key).ok_or_else(invalid)?)
        };
        let candidates = group["candidates"].as_array().ok_or_else(invalid)?;
        for i in parse_choice(selected, candidates.len())? {
            let candidate = serde_json::from_value(candidates[i].clone()).map_err(|_| invalid())?;
            pins.get_mut(index)
                .ok_or_else(invalid)?
                .push((step, candidate));
        }
    }
    let request = json!({"files":files,"actor":actor,"dsh":dsh,"reason":payload["reason"],"expectReanchor":payload["expectReanchor"],"revertOnSyntaxError":payload["revertOnSyntaxError"],"receipt":if receipt_diff {"diff"} else {"summary"}});
    let result = edit_inner(&request, workspace_root, dry_run, None, &pins);
    if !dry_run {
        ledger::delete_ticket(ticket_id);
    }
    result
}

/// One index, a comma/space separated list, or `all` (src/tools-edit.ts).
fn parse_choice(raw: Option<&Value>, total: usize) -> Result<Vec<usize>, V2Error> {
    let fail = || {
        Err(V2Error::eparam(
            "choice must be an index, a list of unique indexes (\"2,3\"), or \"all\"",
            format!("pick 0-{}", total.saturating_sub(1)),
        ))
    };
    let indexes: Vec<usize> = match raw {
        Some(Value::Number(n)) => match n.as_u64() {
            Some(n) => vec![n as usize],
            None => return fail(),
        },
        Some(Value::Array(rows)) if rows.iter().all(Value::is_u64) => rows
            .iter()
            .filter_map(Value::as_u64)
            .map(|v| v as usize)
            .collect(),
        Some(Value::String(text)) => {
            let trimmed = text.trim().to_lowercase();
            if trimmed == "all" {
                (0..total).collect()
            } else {
                let parts: Vec<&str> = trimmed
                    .split([',', ' ', '\u{3001}'])
                    .filter(|p| !p.is_empty())
                    .collect();
                let mut out = Vec::new();
                for part in parts {
                    match part.trim_start_matches('#').parse::<usize>() {
                        Ok(v) => out.push(v),
                        Err(_) => return fail(),
                    }
                }
                out
            }
        }
        _ => return fail(),
    };
    if indexes.is_empty()
        || indexes.iter().any(|i| *i >= total)
        || indexes
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len()
            != indexes.len()
    {
        return fail();
    }
    Ok(indexes)
}

#[cfg(test)]
mod tool_tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn temp_ws(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("dsh-edit-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn edit_req(root: &PathBuf, body: Value) -> Value {
        let mut obj = body.as_object().unwrap().clone();
        obj.insert("root".into(), json!(root.to_string_lossy()));
        Value::Object(obj)
    }

    /// The data root is process-global state; every test holds the shared
    /// ledger lock and pins its own directory under it.
    fn setup_data_dir(root: &PathBuf) {
        ledger::use_test_data_dir(&root.join("data"));
    }

    fn data_snapshot(path: &Path) -> Vec<(String, Vec<u8>)> {
        fn visit(root: &Path, path: &Path, out: &mut Vec<(String, Vec<u8>)>) {
            if !path.exists() {
                return;
            }
            for entry in std::fs::read_dir(path).unwrap() {
                let file = entry.unwrap().path();
                if file.is_dir() {
                    visit(root, &file, out);
                } else {
                    out.push((
                        file.strip_prefix(root)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                        std::fs::read(file).unwrap(),
                    ));
                }
            }
        }
        let mut result = Vec::new();
        visit(path, path, &mut result);
        result.sort_by(|a, b| a.0.cmp(&b.0));
        result
    }

    #[test]
    fn symbol_insertions_preserve_definition_boundaries_without_newline_padding() {
        let original = "export function alpha() {}\n";
        let before = "export const before = 1;";
        let after = "export const after = 2;";
        let (inserted, _, _) = plan_symbol_edit(
            original,
            "typescript",
            "alpha",
            "insert_before",
            Some(before),
            true,
        )
        .unwrap();
        assert_eq!(inserted, format!("{before}\n{original}"));
        let (inserted, _, _) = plan_symbol_edit(
            &inserted,
            "typescript",
            "alpha",
            "insert_after",
            Some(after),
            true,
        )
        .unwrap();
        assert_eq!(
            inserted,
            format!("{before}\nexport function alpha() {{}}\n{after}\n")
        );
        let (replaced, _, _) = plan_symbol_edit(
            &inserted,
            "typescript",
            "alpha",
            "replace",
            Some("export function alpha() { return 3; }"),
            true,
        )
        .unwrap();
        assert!(replaced.contains(before));
        assert!(replaced.contains(after));
        let (deleted, _, _) =
            plan_symbol_edit(&replaced, "typescript", "alpha", "delete", None, true).unwrap();
        assert_eq!(deleted, format!("{before}\n\n{after}\n"));
        let (padded, _, _) = plan_symbol_edit(
            original,
            "typescript",
            "alpha",
            "insert_before",
            Some(&format!("{before}\n")),
            true,
        )
        .unwrap();
        assert_eq!(padded, format!("{before}\n{original}"));
        let (padded, _, _) = plan_symbol_edit(
            original,
            "typescript",
            "alpha",
            "insert_after",
            Some(&format!("\n{after}")),
            true,
        )
        .unwrap();
        assert_eq!(padded, format!("export function alpha() {{}}\n{after}\n"));
    }

    #[test]
    fn symbol_body_scope_replaces_only_the_function_body() {
        let source = "const title = \"音\";\n/// keep this doc\nfunction render(value: number) { return value; }\n";
        let (updated, report, _) = plan_symbol_edit_scoped(
            source,
            "typescript",
            "render",
            "replace",
            Some("{ return value + 1; }"),
            true,
            "body",
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            updated,
            "const title = \"音\";\n/// keep this doc\nfunction render(value: number) { return value + 1; }\n"
        );
        assert_eq!(report.symbol.as_deref(), Some("render"));
        assert!(plan_symbol_edit_scoped(
            source,
            "typescript",
            "render",
            "delete",
            None,
            true,
            "body",
            None,
            None,
        )
        .is_err());
    }

    #[test]
    fn sfc_symbol_edit_keeps_original_markup_and_script_offsets() {
        let source = "<template>\n<div>render()</div>\n</template>\n<script setup lang=\"ts\">\nexport function render() { return 1; }\n</script>\n";
        let (updated, report, _) = plan_symbol_edit_scoped(
            source,
            "tsx",
            "render",
            "replace",
            Some("export function render() { return 2; }"),
            true,
            "full",
            None,
            Some("Page.vue"),
        )
        .unwrap();
        assert!(updated.starts_with("<template>\n<div>render()</div>\n</template>\n"));
        assert!(updated.contains("export function render() { return 2; }"));
        assert_eq!(report.symbol.as_deref(), Some("render"));
    }

    #[test]
    fn unicode_sfc_symbol_edits_keep_markup_and_find_body_in_original_coordinates() {
        let source = "<template>中文🧭</template>\r\n<script lang=\"ts\">\r\nconst title = \"雪🧭\";\r\n/// keep this doc\r\nexport function render() { return title; }\r\n</script>";
        let (full, _, _) = plan_symbol_edit_scoped(
            source,
            "tsx",
            "render",
            "replace",
            Some("export function render() { return \"改好🧭\"; }"),
            true,
            "full",
            None,
            Some("Page.vue"),
        )
        .unwrap();
        assert!(full.starts_with(
            "<template>中文🧭</template>\r\n<script lang=\"ts\">\r\nconst title = \"雪🧭\";\r\n"
        ));
        assert!(full.contains("</script>"));
        assert!(full.contains("export function render() { return \"改好🧭\"; }"));

        let (body, _, _) = plan_symbol_edit_scoped(
            source,
            "tsx",
            "render",
            "replace",
            Some("{ return \"身体🧭\"; }"),
            true,
            "body",
            None,
            Some("Page.vue"),
        )
        .unwrap();
        assert!(body.contains(
            "/// keep this doc\r\nexport function render() { return \"身体🧭\"; }\r\n</script>"
        ));
    }

    #[test]
    fn sfc_syntax_gate_compares_script_errors_without_parsing_markup() {
        let original = "<template>\n<div>const invalid: = 1</div>\n</template>\n<script setup lang=\"ts\">\nexport function render() { return 1; }\n</script>\n";
        let (_, original_partial, original_errors) =
            Collector::extract_file_with_errors(Path::new("Page.vue"), original, "tsx");
        assert!(!original_partial);
        let planned_text = original.replace("return 1;", "const broken: = 2; return 1;");
        let planned = PlannedFile {
            old_raw: Vec::new(),
            new_raw: Vec::new(),
            planned_text,
            old_text: original.into(),
            reports: Vec::new(),
            enc: ledger::detect_encoding(original),
            created: false,
            original_partial: false,
            original_syntax_errors: original_errors,
        };
        let delta = syntax_delta(&planned, "Page.vue", "tsx").unwrap();
        assert!(syntax_refusal("Page.vue", &planned.planned_text, &delta).is_some());
    }

    #[test]
    fn symbols_are_editable_only_outside_error_ranges() {
        let source = "function bad() { const x = ; }\nfunction good() { return 2; }\n";
        let (updated, _, baseline) = plan_symbol_edit_scoped(
            source,
            "typescript",
            "good",
            "replace",
            Some("{ return 3; }"),
            true,
            "body",
            None,
            None,
        )
        .unwrap();
        assert!(!baseline.sites.is_empty());
        assert_eq!(updated, source.replace("return 2", "return 3"));
        assert!(plan_symbol_edit_scoped(
            source,
            "typescript",
            "bad",
            "replace",
            Some("{}"),
            true,
            "body",
            None,
            None,
        )
        .is_err());
    }

    #[test]
    fn near_line_selects_only_a_unique_nearest_exact_symbol() {
        let symbol = |start_line, end_line| Symbol {
            name: "render".into(),
            qualified_name: "render".into(),
            kind: "function".into(),
            start_line,
            end_line,
            start_offset: 0,
            end_offset: 0,
            children: Vec::new(),
            comment_start_line: None,
            comment_start_offset: None,
            shared_declaration: None,
            list_member: None,
        };
        let symbols = vec![symbol(10, 12), symbol(30, 32)];
        assert_eq!(
            resolve_symbol_near(&symbols, "render", Some(29))
                .unwrap()
                .start_line,
            30
        );
        assert!(resolve_symbol_near(&symbols, "render", Some(21)).is_err());
        assert!(resolve_symbol_near(&symbols, "render", None).is_err());
    }

    #[test]
    fn literal_failures_preserve_diagnostics_without_writes() {
        let _lock = ledger::test_lock();
        let root = temp_ws("literal-diagnostics");
        setup_data_dir(&root);
        let file = root.join("text.txt");
        let original = b"same\r\nsame\r\nunique tail\r\n";
        std::fs::write(&file, original).unwrap();
        for (steps, expected) in [
            (
                json!([{ "find": "unique tail\n", "replaceWith": "" }]),
                "line endings must match exactly",
            ),
            (
                json!([{ "find": "same", "replaceWith": "new" }]),
                "occurs more than once",
            ),
            (
                json!([{ "find": "unique", "replaceWith": "new" }, { "find": "unique tail", "replaceWith": "new" }]),
                "overlap",
            ),
        ] {
            for dry_run in [true, false] {
                let (value, rendered) = edit(
                    &json!({ "path": file, "steps": steps, "match": "literal",
                    "reason": "diagnostic regression", "dryRun": dry_run }),
                    root.to_str().unwrap(),
                )
                .unwrap();
                assert_eq!(value["status"], "error");
                assert!(
                    value["reason"].as_str().unwrap().contains(expected),
                    "{value}"
                );
                assert!(rendered.contains(expected), "{rendered}");
                assert_eq!(std::fs::read(&file).unwrap(), original);
                assert!(!root.join("data").exists());
            }
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn dry_run_plans_real_edits_without_files_or_persistence() {
        let _lock = ledger::test_lock();
        let root = temp_ws("preview-effects");
        setup_data_dir(&root);
        let file = root.join("code.ts");
        std::fs::write(&file, "export const alpha = 1;\n").unwrap();
        let request = json!({ "path": file, "steps": [{ "find": "alpha = 1", "replaceWith": "alpha = 2" }],
            "match": "literal", "reason": "preview", "dryRun": true });
        let mut without_reason = request.clone();
        without_reason.as_object_mut().unwrap().remove("reason");
        let (preview, rendered) = edit(&without_reason, root.to_str().unwrap()).unwrap();
        assert_eq!(preview["status"], "preview");
        assert_eq!(preview["applied"], 0);
        assert_eq!(preview["wouldApply"], 1);
        assert_eq!(preview["written"], false);
        assert!(rendered.starts_with("[status=preview written=false]"));
        assert!(preview.get("batch").is_none());
        assert!(rendered.contains("alpha = 2"));
        assert_eq!(
            preview["files"][0]["revision"],
            sha256_hex(b"export const alpha = 1;\n")
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"export const alpha = 1;\n");
        assert!(!root.join("data").exists());
        let (bad, _) = edit(
            &json!({ "path": file, "steps": [{ "find": "alpha = 1", "replaceWith": "alpha =" }],
            "match": "literal", "reason": "bad preview", "dryRun": true }),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(bad["status"], "error");
        assert_eq!(bad["written"], false);
        assert_eq!(bad["applied"], 0);
        assert!(bad["reports"].as_array().unwrap().iter().all(|r| r["status"] != "applied"));
        assert!(!root.join("data").exists());
        let mut apply = request.clone();
        apply["dryRun"] = json!(false);
        edit(&apply, root.to_str().unwrap()).unwrap();
        std::fs::write(&file, "export const alpha = 1;\n// external\n").unwrap();
        let before = data_snapshot(&root.join("data"));
        edit(&request, root.to_str().unwrap()).unwrap();
        assert_eq!(
            data_snapshot(&root.join("data")),
            before,
            "preview must not snapshot the external change or update known state"
        );
        let created = root.join("created.txt");
        let (preview, _) = edit(
            &json!({ "path": created, "steps": [{ "after": 0, "text": "new file" }],
            "reason": "create preview", "dryRun": true }),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(preview["files"][0]["revision"], "absent");
        assert!(!created.exists());
        assert_eq!(data_snapshot(&root.join("data")), before);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn reasonless_edit_stages_short_capsule_and_reasoned_commit_consumes_it_once() {
        let _lock = ledger::test_lock();
        let root = temp_ws("edit-capsule");
        setup_data_dir(&root);
        let file = root.join("code.ts");
        std::fs::write(&file, "export const alpha = 1;\n").unwrap();
        let request = json!({
            "path": file,
            "steps": [{"find":"alpha = 1", "replaceWith":"alpha = 2"}],
            "match":"literal",
            "actor":"capsule-agent"
        });
        let (staged, rendered) = edit(&request, root.to_str().unwrap()).unwrap();
        assert_eq!(staged["status"], "staged", "{rendered}");
        assert_eq!(staged["written"], false);
        assert_eq!(staged["dryRun"], false);
        assert!(!rendered.contains("nothing written or recorded"));
        assert!(!staged["notes"].to_string().contains("known state changed"));
        assert_eq!(staged["staged"]["count"], 1);
        assert_eq!(staged["staged"]["files"], 1);
        assert!(rendered.contains("expires in 15 minutes"));
        assert_eq!(std::fs::read(&file).unwrap(), b"export const alpha = 1;\n");
        let capsule_id = staged["capsuleId"].as_str().unwrap();
        let targets = edit_capsule_targets(
            &json!({"capsuleId":capsule_id,"actor":"capsule-agent"}),
            root.to_str().unwrap(),
        )
        .unwrap()
        .0;
        assert_eq!(targets["files"].as_array().unwrap().len(), 1);
        let (committed, _) = edit(
            &json!({"capsuleId":capsule_id,"reason":"update alpha","actor":"capsule-agent"}),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(committed["status"], "ok");
        assert_eq!(committed["written"], true);
        assert_eq!(std::fs::read(&file).unwrap(), b"export const alpha = 2;\n");
        assert!(edit(
            &json!({"capsuleId":capsule_id,"reason":"replay","actor":"capsule-agent"}),
            root.to_str().unwrap(),
        )
        .is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn dry_run_ambiguity_and_ticket_choice_are_read_only() {
        let _lock = ledger::test_lock();
        let root = temp_ws("preview-tickets");
        setup_data_dir(&root);
        let file = root.join("a.txt");
        std::fs::write(&file, "same\nsame\n").unwrap();
        let request = json!({ "path": file, "steps": [{ "find": "same", "replaceWith": "changed" }], "reason": "pick one", "dryRun": true });
        let (ambiguous, _) = edit(&request, root.to_str().unwrap()).unwrap();
        assert_eq!(ambiguous["status"], "ambiguous");
        assert!(ambiguous.get("ticket").is_none());
        assert!(!root.join("data").exists());
        let mut issue = request.clone();
        issue["dryRun"] = json!(false);
        let (ticket, _) = edit(&issue, root.to_str().unwrap()).unwrap();
        let id = ticket["ticket"].as_str().unwrap();
        let before = data_snapshot(&root.join("data"));
        for _ in 0..2 {
            let (preview, _) = edit(
                &json!({ "ticket": id, "choice": "0", "dryRun": true }),
                root.to_str().unwrap(),
            )
            .unwrap();
            assert_eq!(preview["status"], "preview");
            assert_eq!(preview["wouldApply"], 1);
            assert_eq!(data_snapshot(&root.join("data")), before);
            assert_eq!(std::fs::read(&file).unwrap(), b"same\nsame\n");
        }
        let (done, _) = edit(
            &json!({ "ticket": id, "choice": "0" }),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(done["status"], "ok");
        assert_eq!(std::fs::read(&file).unwrap(), b"changed\nsame\n");
        assert!(ledger::load_ticket_readonly(id).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn literal_directory_replace_reuses_atomic_plans_and_refuses_drift_or_limits() {
        let _lock = ledger::test_lock();
        let root = temp_ws("directory-replace");
        setup_data_dir(&root);
        std::fs::create_dir_all(root.join("nested/vendor")).unwrap();
        let a = root.join("a.txt");
        let b = root.join("nested/b.txt");
        std::fs::write(&a, b"\xef\xbb\xbfneedle\r\nneedle\r\n").unwrap();
        std::fs::write(&b, "needle\n").unwrap();
        std::fs::write(root.join("nested/vendor/keep.txt"), "needle").unwrap();
        std::fs::write(root.join("other.rs"), "needle").unwrap();
        let mut request = json!({ "path": root, "pattern": "needle", "replacement": "changed", "glob": ["*.txt", "!vendor/**"],
            "maxReplacements": 3, "reason": "directory literal", "dryRun": true });
        let (preview, _) = edit(&request, root.to_str().unwrap()).unwrap();
        assert_eq!(preview["matched"], 3);
        assert_eq!(preview["filesMatched"], 2);
        assert_eq!(preview["status"], "preview");
        assert!(!root.join("data").exists());
        request["expectedPlan"] = preview["planRevision"].clone();
        request["dryRun"] = json!(false);
        let c = root.join("new.txt");
        std::fs::write(&c, "needle").unwrap();
        assert!(edit(&request, root.to_str().unwrap()).is_err());
        assert_eq!(std::fs::read(&b).unwrap(), b"needle\n");
        std::fs::remove_file(&c).unwrap();
        std::fs::write(&b, "needle changed externally\n").unwrap();
        assert_eq!(
            edit(&request, root.to_str().unwrap()).unwrap_err().code,
            "EREV"
        );
        std::fs::write(&b, "needle\n").unwrap();
        let (done, _) = edit(&request, root.to_str().unwrap()).unwrap();
        assert_eq!(done["status"], "ok");
        assert_eq!(done["matched"], 3);
        assert_eq!(
            std::fs::read(&a).unwrap(),
            b"\xef\xbb\xbfchanged\r\nchanged\r\n"
        );
        assert_eq!(std::fs::read(&b).unwrap(), b"changed\n");
        assert_eq!(
            std::fs::read(root.join("nested/vendor/keep.txt")).unwrap(),
            b"needle"
        );
        assert_eq!(
            ledger::read_ledger(&ledger::store_for(root.to_str().unwrap()))
                .unwrap()
                .len(),
            1
        );
        let before = data_snapshot(&root.join("data"));
        let over = json!({ "path": root, "pattern": "changed", "replacement": "x", "glob": ["*.txt", "!vendor/**"],
            "maxReplacements": 2, "reason": "overlimit" });
        assert_eq!(
            edit(&over, root.to_str().unwrap()).unwrap_err().code,
            "EPAGE"
        );
        assert_eq!(data_snapshot(&root.join("data")), before);
        for i in 0..21 {
            std::fs::write(root.join(format!("extra-{i}.txt")), "wide").unwrap();
        }
        assert_eq!(edit(&json!({ "path": root, "pattern": "wide", "replacement": "narrow", "glob": ["extra-*.txt"], "reason": "file limit" }), root.to_str().unwrap()).unwrap_err().code, "EPAGE");
        assert_eq!(std::fs::read(root.join("extra-0.txt")).unwrap(), b"wide");
        // Raising maxFiles up to 64 allows the 21-file replacement atomically.
        let expanded = edit(&json!({ "path": root, "pattern": "wide", "replacement": "narrow", "glob": ["extra-*.txt"], "maxFiles": 25, "reason": "expanded file limit" }), root.to_str().unwrap()).unwrap();
        assert_eq!(expanded.0["filesMatched"], 21);
        assert_eq!(std::fs::read(root.join("extra-0.txt")).unwrap(), b"narrow");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn duplicate_paths_are_rejected_before_any_write() {
        let _lock = ledger::test_lock();
        let root = temp_ws("duplicate-targets");
        setup_data_dir(&root);
        let file = root.join("a.txt");
        std::fs::write(&file, "alpha\nbeta\n").unwrap();
        let error = edit(&json!({ "files": [
            { "path": file, "steps": [{ "find": "alpha", "replaceWith": "ALPHA" }] },
            { "path": root.join(".").join("a.txt"), "steps": [{ "find": "beta", "replaceWith": "BETA" }] }
        ], "reason": "duplicate" }), root.to_str().unwrap()).unwrap_err();
        assert_eq!(error.code, "EPARAM");
        assert!(error.message.contains("duplicate"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "alpha\nbeta\n");
        assert!(
            ledger::read_ledger(&ledger::store_for(root.to_str().unwrap()))
                .unwrap()
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn per_file_revision_overrides_batch_fallback_and_refuses_stale_batch() {
        let _lock = ledger::test_lock();
        let root = temp_ws("file-revisions");
        setup_data_dir(&root);
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        std::fs::write(&a, "alpha").unwrap();
        std::fs::write(&b, "beta").unwrap();
        let mut request = json!({ "files": [
            { "path": a, "steps": [{ "find": "alpha", "replaceWith": "ALPHA" }] },
            { "path": b, "revision": sha256_hex(b"stale"), "steps": [{ "find": "beta", "replaceWith": "BETA" }] }
        ], "revision": sha256_hex(b"alpha"), "reason": "CAS batch" });
        assert_eq!(
            edit(&request, root.to_str().unwrap()).unwrap_err().code,
            "EREV"
        );
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "alpha");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "beta");
        request["files"][1]["revision"] = json!(sha256_hex(b"beta"));
        let (value, _) = edit(&request, root.to_str().unwrap()).unwrap();
        assert_eq!(value["status"], "ok");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "ALPHA");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "BETA");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unavailable_ledger_blocks_every_edit_before_publication() {
        let _lock = ledger::test_lock();
        let root = temp_ws("ledger-failure");
        setup_data_dir(&root);
        let store = ledger::store_for(root.to_str().unwrap());
        // The ledger is readable but cannot be opened for append on Windows.
        #[cfg(windows)]
        {
            std::fs::create_dir_all(&store.dir).unwrap();
            std::fs::write(&store.ledger_file, b"").unwrap();
            let mut permissions = store.ledger_file.metadata().unwrap().permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(&store.ledger_file,permissions).unwrap();
        }
        #[cfg(not(windows))]
        std::fs::create_dir_all(&store.ledger_file).unwrap();
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        std::fs::write(&a, "alpha").unwrap();
        std::fs::write(&b, "beta").unwrap();
        let error = edit(
            &json!({ "files": [
            { "path": a, "steps": [{ "find": "alpha", "replaceWith": "ALPHA" }] },
            { "path": b, "steps": [{ "find": "beta", "replaceWith": "BETA" }] }
        ], "reason": "ledger failure" }),
            root.to_str().unwrap(),
        )
        .unwrap_err();
        #[cfg(not(windows))]
        assert!(error.message.contains("ledger unavailable before publication"));
        #[cfg(windows)]
        assert_eq!(error.code, "ESTOREACCESS", "{error}");
        assert_eq!(store.dir.join("transaction.lock").metadata().unwrap().len(), 0);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "alpha");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "beta");
        assert!(!store.transaction_file.exists());
        #[cfg(windows)]
        crate::metadata::remove_owned(&store.ledger_file).unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn second_file_write_failure_restores_first_file() {
        let _lock = ledger::test_lock();
        let root = temp_ws("second-write-failure");
        setup_data_dir(&root);
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        std::fs::write(&a, "alpha").unwrap();
        std::fs::write(&b, "beta").unwrap();
        let permissions = std::fs::metadata(&b).unwrap().permissions();
        let mut readonly = permissions.clone();
        readonly.set_readonly(true);
        std::fs::set_permissions(&b, readonly).unwrap();
        let result = edit(
            &json!({ "files": [
            { "path": a, "steps": [{ "find": "alpha", "replaceWith": "ALPHA" }] },
            { "path": b, "steps": [{ "find": "beta", "replaceWith": "BETA" }] }
        ], "reason": "second write failure" }),
            root.to_str().unwrap(),
        );
        std::fs::set_permissions(&b, permissions).unwrap();
        let error = result.unwrap_err();
        assert!(error.message.contains("restored 1"), "{error}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "alpha");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "beta");
        assert!(
            ledger::read_ledger(&ledger::store_for(root.to_str().unwrap()))
                .unwrap()
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn block_edit_applies_and_records_a_ledger_batch() {
        let _lock = ledger::test_lock();
        let root = temp_ws("block");
        setup_data_dir(&root);
        let file = root.join("a.txt");
        std::fs::write(&file, "alpha\nbeta\ngamma").unwrap();
        let (value, rendered) = edit(
            &edit_req(
                &root,
                json!({
                    "path": file.to_string_lossy(),
                    "steps": [{ "find": "beta", "replaceWith": "BETA" }],
                    "reason": "test: uppercase beta",
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], json!("ok"), "{rendered}");
        assert!(value["batch"].as_u64().unwrap() >= 1);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "alpha\nBETA\ngamma"
        );
        assert!(rendered.contains("applied 1 step(s)"), "{rendered}");
        assert!(rendered.contains("in the ledger"), "{rendered}");
        assert!(
            rendered.contains(value["files"][0]["revision"].as_str().unwrap()),
            "{rendered}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cas_revision_mismatch_refuses_with_the_actual_revision() {
        let _lock = ledger::test_lock();
        let root = temp_ws("cas");
        setup_data_dir(&root);
        let file = root.join("a.txt");
        std::fs::write(&file, "v1").unwrap();
        let stale = sha256_hex(b"not the file");
        let err = edit(
            &edit_req(
                &root,
                json!({
                    "path": file.to_string_lossy(),
                    "steps": [{ "start": 1, "text": "v2" }],
                    "reason": "test",
                    "revision": stale,
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap_err();
        assert_eq!(err.code, "EREV");
        let actual = sha256_hex(b"v1");
        assert!(err.message.contains(&actual), "{}", err.message);
        // Matching revision passes.
        let (value, _) = edit(
            &edit_req(
                &root,
                json!({
                    "path": file.to_string_lossy(),
                    "steps": [{ "start": 1, "text": "v2" }],
                    "reason": "test",
                    "revision": actual,
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], json!("ok"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn syntax_error_refusal_writes_nothing() {
        let _lock = ledger::test_lock();
        let root = temp_ws("syntax");
        setup_data_dir(&root);
        let file = root.join("code.rs");
        std::fs::write(&file, "fn main() {\n    let x = 1;\n}").unwrap();
        let (value, rendered) = edit(
            &edit_req(
                &root,
                json!({
                    "path": file.to_string_lossy(),
                    "steps": [{ "start": 2, "end": 2, "text": "    let x = ;" }],
                    "reason": "test: break it",
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], json!("error"), "{rendered}");
        assert!(
            rendered.contains("ESYNTAX") && rendered.contains("code.rs:2:"),
            "{rendered}"
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "fn main() {\n    let x = 1;\n}",
            "nothing written"
        );
        // Opting out writes the broken content and warns.
        let (value, rendered) = edit(
            &edit_req(
                &root,
                json!({
                    "path": file.to_string_lossy(),
                    "steps": [{ "start": 2, "end": 2, "text": "    let x = ;" }],
                    "reason": "test: break it",
                    "revertOnSyntaxError": false,
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], json!("ok"), "{rendered}");
        assert!(
            value["notes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n.as_str().unwrap().contains("syntax errors")),
            "{}",
            rendered
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn syntax_error_gate_rejects_new_errors_when_source_is_already_partial() {
        let _lock = ledger::test_lock();
        let root = temp_ws("syntax-delta");
        setup_data_dir(&root);
        let file = root.join("code.rs");
        let original = "fn main() {\n    let old = ;\n    let good = 1;\n}";
        std::fs::write(&file, original).unwrap();
        let (value, rendered) = edit(
            &edit_req(
                &root,
                json!({
                    "path": file.to_string_lossy(),
                    "steps": [{ "start": 3, "end": 3, "text": "    let added = ;" }],
                    "reason": "test: add a syntax error beside an existing one",
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], json!("error"), "{rendered}");
        assert!(value["reason"].as_str().unwrap().contains("syntax error"));
        assert!(value["reason"]
            .as_str()
            .unwrap()
            .contains("edit introduces"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ambiguity_signs_a_ticket_and_the_reply_applies_the_choice() {
        let _lock = ledger::test_lock();
        let root = temp_ws("ticket");
        setup_data_dir(&root);
        let file = root.join("dup.txt");
        std::fs::write(&file, "dup\nmiddle\ndup").unwrap();
        let (value, rendered) = edit(
            &edit_req(
                &root,
                json!({
                    "path": file.to_string_lossy(),
                    "steps": [{ "find": "dup", "replaceWith": "chosen" }],
                    "reason": "test",
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], json!("ticket"), "{rendered}");
        let ticket = value["ticket"].as_str().unwrap().to_string();
        assert!(rendered.contains("nothing written"), "{rendered}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "dup\nmiddle\ndup",
            "ambiguity writes nothing"
        );
        assert_eq!(
            ticket_paths(&ticket, root.to_str().unwrap()).unwrap(),
            vec![file.to_string_lossy().into_owned()]
        );
        assert_eq!(
            ticket_paths(&ticket, root.join("other").to_str().unwrap())
                .unwrap_err()
                .code,
            "EAMBIG"
        );
        assert!(rendered.contains(&ticket), "{rendered}");
        // Reply: choose the second occurrence. The flat protocol request
        // carries the wire fields on every call; they must not read as
        // business arguments.
        let (value, rendered) = edit(
            &edit_req(
                &root,
                json!({
                    "id": 23,
                    "method": "edit",
                    "ticket": ticket,
                    "choice": 1,
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], json!("ok"), "{rendered}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "dup\nmiddle\nchosen"
        );
        // The ticket is consumed.
        let err = edit(
            &edit_req(&root, json!({ "ticket": ticket, "choice": 0 })),
            root.to_str().unwrap(),
        )
        .unwrap_err();
        assert_eq!(err.code, "EAMBIG");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ambiguity_ticket_is_bound_to_the_same_agent_and_team_task() {
        let _lock = ledger::test_lock();
        let root = temp_ws("ticket-origin");
        setup_data_dir(&root);
        let file = root.join("dup.txt");
        std::fs::write(&file, "dup\nmiddle\ndup").unwrap();
        let origin = json!({ "sessionId": "child-session", "agentId": "child-session", "agentName": "lead/parser",
            "parentAgentName": "lead", "teamId": "root-session",
            "task": { "id": "task-7", "revision": 3, "subject": "Implement parser", "ownerId": "child-session" } });
        let (value, _) = edit(&edit_req(&root, json!({
            "path": file.to_string_lossy(), "steps": [{ "find": "dup", "replaceWith": "chosen" }],
            "reason": "ticket origin", "actor": "child-session", "dsh": origin,
        })), root.to_str().unwrap()).unwrap();
        assert_eq!(value["status"], "ticket");
        let ticket = value["ticket"].as_str().unwrap().to_string();

        let other_origin = json!({ "sessionId": "other-session", "agentId": "other-session", "agentName": "lead/other",
            "teamId": "root-session", "task": { "id": "task-8", "revision": 1, "subject": "Other work", "ownerId": "other-session" } });
        let error = edit(&edit_req(&root, json!({ "ticket": ticket, "choice": 1, "actor": "other-session", "dsh": other_origin })), root.to_str().unwrap()).unwrap_err();
        assert_eq!(error.code, "EAMBIG");

        let (applied, _) = edit(
            &edit_req(
                &root,
                json!({ "ticket": ticket, "choice": 1, "actor": "child-session", "dsh": origin }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(applied["status"], "ok");
        let history = ledger::read_ledger(&ledger::store_for(root.to_str().unwrap())).unwrap();
        assert_eq!(history[0].actor, "child-session");
        assert_eq!(
            history[0].dsh.as_ref().unwrap().task.as_ref().unwrap().id,
            "task-7"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// S13-adjacent regression: an INLINE ambiguous target signs a ticket with
    /// byte offsets; the reply must pin the chosen occurrence (the ticket
    /// payload round-trips the candidates through serde, so the wire names
    /// have to stay camelCase).
    #[test]
    fn inline_ambiguity_ticket_reply_pins_the_chosen_offset() {
        let _lock = ledger::test_lock();
        let root = temp_ws("inline-ticket");
        setup_data_dir(&root);
        let file = root.join("i.txt");
        std::fs::write(
            &file,
            "alpha return beta
gamma return delta",
        )
        .unwrap();
        let (value, rendered) = edit(
            &edit_req(
                &root,
                json!({
                    "id": 7,
                    "method": "edit",
                    "path": file.to_string_lossy(),
                    "steps": [{ "find": "return", "replaceWith": "RETURN" }],
                    "reason": "test",
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], json!("ticket"), "{rendered}");
        let ticket = value["ticket"].as_str().unwrap().to_string();
        let candidates = value["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2);
        assert!(
            candidates[0]["startOffset"].is_u64(),
            "offsets must survive the ticket payload: {candidates:?}"
        );
        let (value, rendered) = edit(
            &edit_req(
                &root,
                json!({
                    "id": 8,
                    "method": "edit",
                    "ticket": ticket,
                    "choice": 1,
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], json!("ok"), "{rendered}");
        let body = std::fs::read_to_string(&file).unwrap();
        assert_eq!(
            body,
            "alpha return beta
gamma RETURN delta",
            "the second occurrence only: {body}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn multi_file_batch_is_atomic() {
        let _lock = ledger::test_lock();
        let root = temp_ws("multi");
        setup_data_dir(&root);
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        std::fs::write(&a, "alpha").unwrap();
        std::fs::write(&b, "beta").unwrap();
        // One good file, one failing file: nothing is written.
        let err = edit(&edit_req(&root, json!({
            "files": [
                { "path": a.to_string_lossy(), "steps": [{ "start": 1, "text": "ALPHA" }] },
                { "path": b.to_string_lossy(), "steps": [{ "find": "missing-block", "replaceWith": "x" }] },
            ],
            "reason": "test",
        })), root.to_str().unwrap()).unwrap_err();
        assert_eq!(err.code, "EPARAM", "{}", err.message);
        assert_eq!(
            std::fs::read_to_string(&a).unwrap(),
            "alpha",
            "atomic: nothing written"
        );
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "beta");
        // Both good: one batch, both files.
        let (value, rendered) = edit(
            &edit_req(
                &root,
                json!({
                    "files": [
                        { "path": a.to_string_lossy(), "steps": [{ "start": 1, "text": "ALPHA" }] },
                        { "path": b.to_string_lossy(), "steps": [{ "start": 1, "text": "BETA" }] },
                    ],
                    "reason": "test: upper both",
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], json!("ok"), "{rendered}");
        assert_eq!(value["files"].as_array().unwrap().len(), 2);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "ALPHA");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "BETA");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn literal_mode_preserves_line_endings_and_replace_all_expands() {
        let _lock = ledger::test_lock();
        let root = temp_ws("literal");
        setup_data_dir(&root);
        let file = root.join("c.txt");
        std::fs::write(&file, "x CAT y\r\nz CAT w").unwrap();
        let (value, rendered) = edit(
            &edit_req(
                &root,
                json!({
                    "path": file.to_string_lossy(),
                    "find": "CAT",
                    "replaceWith": "dog",
                    "match": "literal",
                    "replaceAll": true,
                    "reason": "test",
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], json!("ok"), "{rendered}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "x dog y\r\nz dog w",
            "CRLF preserved"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn diff_receipt_returns_hunks_with_kinds() {
        let _lock = ledger::test_lock();
        let root = temp_ws("diff");
        setup_data_dir(&root);
        let file = root.join("d.txt");
        std::fs::write(&file, "one\ntwo\nthree").unwrap();
        let (value, rendered) = edit(
            &edit_req(
                &root,
                json!({
                    "path": file.to_string_lossy(),
                    "steps": [{ "start": 2, "text": "TWO" }],
                    "reason": "test",
                    "receipt": "diff",
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], json!("ok"), "{rendered}");
        let hunks = value["diff"]["hunks"].as_array().unwrap();
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0]["path"].as_str().unwrap(), "d.txt");
        let kinds: Vec<&str> = hunks[0]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, [" ", "-", "+", " "]);
        assert!(rendered.contains("@@"), "{rendered}");
        assert!(rendered.contains("-two"), "{rendered}");
        assert!(rendered.contains("+TWO"), "{rendered}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn omitted_reason_stages_and_invalid_steps_refuse() {
        let _lock = ledger::test_lock();
        let root = temp_ws("params");
        setup_data_dir(&root);
        let file = root.join("e.txt");
        std::fs::write(&file, "x").unwrap();
        let (preview, _) = edit(
            &edit_req(
                &root,
                json!({
                    "path": file.to_string_lossy(),
                    "steps": [{ "start": 1, "text": "y" }],
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(preview["status"], "staged");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "x");
        ledger::delete_ticket(preview["capsuleId"].as_str().unwrap());
        // A step the engine cannot infer fails as a step-level error value.
        let (value, rendered) = edit(
            &edit_req(
                &root,
                json!({
                    "path": file.to_string_lossy(),
                    "steps": [{ "wat": 1 }],
                    "reason": "r",
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], json!("error"));
        assert!(rendered.contains("cannot infer op"), "{rendered}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn indent_tolerance_reindents_the_replacement() {
        let _lock = ledger::test_lock();
        let root = temp_ws("indent");
        setup_data_dir(&root);
        let file = root.join("f.rs");
        std::fs::write(&file, "fn a() {\n        deep block\n        more\n}").unwrap();
        let (_, rendered) = edit(
            &edit_req(
                &root,
                json!({
                    "path": file.to_string_lossy(),
                    "steps": [{ "find": "deep block\nmore", "replaceWith": "replaced" }],
                    "reason": "test",
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert!(rendered.contains("re-indented"), "{rendered}");
        let body = std::fs::read_to_string(&file).unwrap();
        assert!(body.contains("        replaced"), "{body}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn symbol_edit_replaces_the_whole_definition() {
        let _lock = ledger::test_lock();
        let root = temp_ws("symbol");
        setup_data_dir(&root);
        let file = root.join("g.ts");
        std::fs::write(
            &file,
            "// doc\nfunction target() {\n  return 1;\n}\n\nfunction other() {\n  return 2;\n}\n",
        )
        .unwrap();
        let (value, rendered) = edit(
            &edit_req(
                &root,
                json!({
                    "path": file.to_string_lossy(),
                    "steps": [{"symbol": "target", "operation":"replace",
                    "text": "function target() {\n  return 9;\n}"}],
                    "reason": "test",
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], json!("ok"), "{rendered}");
        let body = std::fs::read_to_string(&file).unwrap();
        assert!(body.contains("return 9;"), "{body}");
        assert!(!body.contains("// doc"), "{body}");
        assert!(body.contains("return 2;"), "{body}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn external_modification_is_snapshotted_before_the_edit() {
        let _lock = ledger::test_lock();
        let root = temp_ws("external");
        setup_data_dir(&root);
        let file = root.join("h.txt");
        std::fs::write(&file, "v1").unwrap();
        edit(
            &edit_req(
                &root,
                json!({
                    "path": file.to_string_lossy(),
                    "steps": [{ "start": 1, "text": "v2" }],
                    "reason": "first",
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        // External change behind the ledger's back.
        std::fs::write(&file, "externally changed").unwrap();
        let (value, rendered) = edit(
            &edit_req(
                &root,
                json!({
                    "path": file.to_string_lossy(),
                    "steps": [{ "start": 1, "text": "v3" }],
                    "reason": "second",
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], json!("ok"), "{rendered}");
        assert!(rendered.contains("external"), "{rendered}");
        let store = ledger::store_for(root.to_str().unwrap());
        let batches = ledger::read_ledger(&store).unwrap();
        assert!(batches.iter().any(|b| b.kind == "external"), "{rendered}");
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Test seam: run an edit against the request's own `root` without going
/// through main.rs dispatch.
#[cfg(test)]
pub fn edit_for_test(req: &Value) -> Result<(Value, String), V2Error> {
    let root = req.get("root").and_then(Value::as_str).unwrap_or("");
    edit(req, root)
}
