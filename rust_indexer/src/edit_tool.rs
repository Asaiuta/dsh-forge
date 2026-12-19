//! Edit tool layer (protocol v2 `edit`): CAS revisions, syntax checks,
//! ambiguity tickets, multi-file batches and diff receipts. The pure engine
//! lives in edit_v2.rs; persistence in ledger.rs.

use crate::budget::V2Error;
use crate::edit_v2::{
    apply_edit_steps, apply_literal_edits, apply_literal_replace_all, diff_hunks, enclosing_symbol,
    infer_op, render_hunks, DiffHunk, EditOptions, EditOutcome, EditStep, StepCandidate,
    StepReport,
};
use crate::guard::sha256_hex;
use crate::lang::{self, detect_lang};
use crate::ledger::{self, looks_binary, LedgerNode, StorePaths, TextEncoding};
use crate::read_v2::{normalize, resolve_symbol_exact};
use crate::symbol::Symbol;
use serde_json::{json, Map, Value};
use std::path::Path;

const MAX_STEPS: usize = 50;
const MAX_FILES: usize = 10;
/// Single-file edit cap (legacy literal path's readBoundedFile budget).
const EDIT_SOURCE_BYTES: u64 = 8 * 1024 * 1024;

fn filename_of(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

/// Rel path with forward slashes; falls back to the absolute path.
fn rel_forward(workspace: &str, abs: &str) -> String {
    let normalized = abs.replace('\\', "/");
    if workspace.is_empty() {
        return normalized;
    }
    if let Ok(relative) = Path::new(abs).strip_prefix(Path::new(workspace)) {
        return relative.to_string_lossy().replace('\\', "/");
    }
    #[cfg(windows)]
    {
        let root = workspace.replace('\\', "/");
        let prefix = format!("{}/", root.trim_end_matches('/'));
        if normalized
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(&prefix))
        {
            return normalized[prefix.len()..].to_string();
        }
    }
    normalized
}

// ---------------------------------------------------------------------------
// Diff rendering
// ---------------------------------------------------------------------------

fn hunk_lines_value(hunks: &[DiffHunk]) -> Vec<Value> {
    hunks
        .iter()
        .map(|hunk| {
            json!({
                "header": hunk.header,
                "lines": hunk.lines,
            })
        })
        .collect()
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
    /// Literal mode keeps the raw bytes verbatim (BOM/CRLF untouched);
    /// recorded for the ticket payload and future receipt hints.
    #[allow(dead_code)]
    literal: bool,
}

enum PlanOutcome {
    Planned(PlannedFile),
    Ticket {
        step_index: usize,
        candidates: Vec<StepCandidate>,
        reason: String,
        reports: Vec<StepReport>,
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
    let decoded = String::from_utf8(old_raw.clone()).map_err(|_| {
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
    if !exists && !literal && !plan.steps.iter().any(|s| infer_op(s) == Some("insert")) {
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
            Err(reason) => EditOutcome::Failed { reason, reports: Vec::new() },
        }
    } else {
        apply_edit_steps(
            &body_text,
            &plan.steps,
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
        EditOutcome::Ambiguous { step_index, candidates, reason, reports } => {
            return Ok(PlanOutcome::Ticket { step_index, candidates, reason, reports });
        }
    };

    let new_raw = if literal {
        planned_text.clone().into_bytes()
    } else {
        ledger::encode_text(&planned_text, &enc).into_bytes()
    };
    // Parse the original once: the syntax baseline for revertOnSyntaxError and
    // the enclosing-symbol annotation for every applied range.
    let original_partial = match detect_lang(path) {
        Some(l) if lang::supported(l) => {
            let (symbols, partial) = crate::collect::Collector::extract(&body_text, l);
            for report in reports.iter_mut() {
                if let Some(range) = &report.original_range {
                    if let Some(sym) = enclosing_symbol(&symbols, range.start) {
                        report.symbol = Some(sym.qualified_name.clone());
                    }
                }
            }
            partial
        }
        _ => false,
    };
    Ok(PlanOutcome::Planned(PlannedFile {
        old_raw,
        new_raw,
        planned_text,
        old_text: body_text,
        reports,
        enc,
        created: !exists,
        original_partial,
        literal,
    }))
}

// ---------------------------------------------------------------------------
// Symbol spans (sourceSymbol edits)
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

/// sourceSymbol edit: replace / delete / insert_before / insert_after.
fn plan_symbol_edit(
    text: &str,
    language: &'static str,
    source_symbol: &str,
    edit: &str,
    content: Option<&str>,
    include_leading_comment: bool,
) -> Result<(String, StepReport), V2Error> {
    let (symbols, partial) = crate::collect::Collector::extract(text, language);
    if partial {
        return Err(V2Error::eparam(
            "symbol edit requires a syntax-valid original parse",
            "fix the file first or edit with text steps",
        ));
    }
    let symbol = resolve_symbol_exact(&symbols, source_symbol)?;
    let (start, end) = symbol_span(text, symbol, include_leading_comment);
    let (result, report_op) = match edit {
        "replace" => {
            let content = content.ok_or_else(|| {
                V2Error::eparam(
                    "symbol replace requires content",
                    "pass content with the new body",
                )
            })?;
            (
                format!("{}{}{}", &text[..start], normalize(content), &text[end..]),
                "replace",
            )
        }
        "delete" => (format!("{}{}", &text[..start], &text[end..]), "delete"),
        "insert_before" => {
            let content = content.ok_or_else(|| {
                V2Error::eparam(
                    "symbol insert_before requires content",
                    "pass content with the new text",
                )
            })?;
            let content = normalize(content);
            let separator = if content.ends_with('\n') { "" } else { "\n" };
            (
                format!("{}{}{}{}", &text[..start], content, separator, &text[start..]),
                "insert",
            )
        }
        "insert_after" => {
            let content = content.ok_or_else(|| {
                V2Error::eparam(
                    "symbol insert_after requires content",
                    "pass content with the new text",
                )
            })?;
            let content = normalize(content);
            let separator = if content.starts_with('\n') { "" } else { "\n" };
            (
                format!("{}{}{}{}", &text[..end], separator, content, &text[end..]),
                "insert",
            )
        }
        other => {
            return Err(V2Error::eparam(
                format!("symbol edit must be replace, delete, insert_before or insert_after — got {other}"),
                "pick one of the four edits",
            ));
        }
    };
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
    Ok((result, report))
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
                let known = ledger::read_known_state(store, &rel);
                if known.is_some_and(|state| state.hash != current) && !file.created {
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
            "copy the revision from the forge_read receipt, or omit it",
        ));
    }
    let steps_from = |value: &Value| -> Result<Vec<EditStep>, V2Error> {
        let arr = value.as_array().ok_or_else(|| {
            V2Error::eparam("steps must be an array", "steps:[{...}], 1-50 entries")
        })?;
        if arr.is_empty() || arr.len() > MAX_STEPS {
            return Err(V2Error::eparam(
                format!("steps requires 1-{MAX_STEPS} step objects"),
                "split the batch",
            ));
        }
        let mut out = Vec::new();
        for step in arr {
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
                Some(Value::String(value)) if !value.trim().is_empty() => {
                    Some(value.trim().to_string())
                }
                _ => {
                    return Err(V2Error::eparam(
                        "files entry revision must be a sha256 string",
                        "copy that file's revision from forge_read",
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
        if req.get("sourceSymbol").is_some() {
            if req.get("steps").is_some() || req.get("find").is_some() {
                return Err(V2Error::eparam(
                    "sourceSymbol is exclusive with steps and find/replaceWith",
                    "drop one of them",
                ));
            }
            if req.get("edit").is_none() {
                return Err(V2Error::eparam(
                    "symbol edit requires edit=replace|delete|insert_before|insert_after",
                    "pick one of the four",
                ));
            }
            plans.push(FilePlan {
                path: path.to_string(),
                steps: Vec::new(),
                replace_all: false,
                revision: None,
            });
        } else if let Some(find) = req.get("find").and_then(Value::as_str).map(str::to_string) {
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
            "edit takes path (+steps), files:[{path, steps}], or path+sourceSymbol",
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
    let replacement = if req.get("pattern").is_some() {
        Some(crate::replace_v2::resolve(req, workspace_root)?)
    } else {
        None
    };
    let (mut value, mut rendered) = edit_inner(req, workspace_root, dry_run, replacement.as_ref())?;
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

fn edit_inner(
    req: &Value,
    workspace_root: &str,
    dry_run: bool,
    replacement: Option<&crate::replace_v2::ReplacementPlan>,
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

    // Symbol edit: sourceSymbol + edit + content on one file.
    if let Some(source_symbol) = req
        .get("sourceSymbol")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let path = &plans[0].path;
        cas_check(path, revision.as_deref())?;
        let edit_kind = req.get("edit").and_then(Value::as_str).unwrap_or("replace");
        if !["replace", "delete", "insert_before", "insert_after"].contains(&edit_kind) {
            return Err(V2Error::eparam(
                "symbol edit requires edit=replace|delete|insert_before|insert_after",
                "pick one of the four",
            ));
        }
        let content = req.get("content").and_then(Value::as_str);
        if edit_kind == "delete" {
            if content.is_some() {
                return Err(V2Error::eparam(
                    "symbol delete takes no content",
                    "drop content",
                ));
            }
        } else if content.is_none() {
            return Err(V2Error::eparam(
                "symbol edit requires content",
                "pass content with the new text",
            ));
        }
        let include_comment = req
            .get("includeLeadingComment")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let raw = std::fs::read(path.as_str())
            .map_err(|e| V2Error::eio(format!("read {path}: {e}"), "retry"))?;
        if revision
            .as_deref()
            .is_some_and(|expected| sha256_hex(&raw) != expected.to_lowercase())
        {
            return Err(V2Error::erev(
                format!("revision changed while reading {path}"),
                "re-read the file and redo the edit",
            ));
        }
        let decoded = String::from_utf8(raw.clone()).map_err(|_| {
            V2Error::eparam(
                format!("{path} is not valid UTF-8"),
                "convert the file to UTF-8",
            )
        })?;
        if looks_binary(&decoded) {
            return Err(V2Error::eparam(
                format!("{} looks binary — text editing refused", filename_of(path)),
                "use a binary-capable tool",
            ));
        }
        let enc = ledger::detect_encoding(&decoded);
        let body = normalize(&decoded);
        let language = detect_lang(path).ok_or_else(|| {
            V2Error::eparam(
                format!(
                    "unsupported language for symbol editing: {}",
                    filename_of(path)
                ),
                "use text steps or literal match instead",
            )
        })?;
        if !lang::supported(language) {
            return Err(V2Error::eparam(
                format!("unsupported language for symbol editing: {language}"),
                "use text steps or literal match instead",
            ));
        }
        let (planned_text, mut report) = plan_symbol_edit(
            &body,
            language,
            source_symbol,
            edit_kind,
            content,
            include_comment,
        )?;
        report.index = 0;
        if let Some(range) = &report.original_range {
            let (symbols, _) = crate::collect::Collector::extract(&body, language);
            if let Some(sym) = enclosing_symbol(&symbols, range.start) {
                report.symbol = Some(sym.qualified_name.clone());
            }
        }
        let planned = PlannedFile {
            old_raw: raw,
            new_raw: ledger::encode_text(&planned_text, &enc).into_bytes(),
            planned_text,
            old_text: body,
            reports: vec![report],
            enc,
            created: false,
            original_partial: false,
            literal: false,
        };
        return finish(
            plans.remove(0),
            planned,
            &store,
            &reason,
            &actor,
            dsh.as_ref(),
            revert_on_syntax,
            receipt_diff,
            true,
            dry_run,
        );
    }

    // Single file or multi-file batch. Everything plans before anything writes;
    // the optional CAS revision is checked against disk before each plan.
    let mut planned_files: Vec<(FilePlan, PlannedFile)> = Vec::new();
    for plan in &plans {
        cas_check(&plan.path, plan.revision.as_deref().or(revision.as_deref()))?;
        let pinned: Vec<(usize, StepCandidate)> = Vec::new();
        match plan_file(plan, &pinned, expect_window, literal)? {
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
            PlanOutcome::Ticket {
                step_index,
                candidates,
                reason,
                reports,
            } => {
                if dry_run {
                    return Ok(ambiguity_preview(
                        &plan.path,
                        &candidates,
                        &reason,
                        &reports,
                    ));
                }
                let file_sha = std::fs::read(&plan.path)
                    .ok()
                    .map(|b| sha256_hex(&b))
                    .unwrap_or_default();
                let ticket = ledger::create_ticket(&json!({
                    "file": plan.path,
                    "steps": plan.steps.iter().map(step_value).collect::<Vec<_>>(),
                    "stepIndex": step_index,
                    "candidates": candidates.iter().map(|c| serde_json::to_value(c).unwrap_or(Value::Null)).collect::<Vec<_>>(),
                    "reason": reason,
                    "mode": "atomic",
                    "revertOnSyntaxError": revert_on_syntax,
                    "literal": literal,
                    "sourceHash": file_sha,
                    "workdir": workspace_root,
                    "actor": actor,
                    "dsh": dsh,
                    "decisions": [],
                }))?;
                let _ = reports;
                let rendered = ticket_render(&ticket, &candidates, &plan.path);
                let value = json!({ "status": "ticket", "ticket": ticket, "file": plan.path, "candidates": candidates_value(&candidates) });
                return Ok((value, rendered));
            }
            PlanOutcome::Planned(planned) => {
                if let Some(expected) = plan.revision.as_deref().or(revision.as_deref()) {
                    if planned.created || sha256_hex(&planned.old_raw) != expected.to_lowercase() {
                        return Err(V2Error::erev(
                            format!("revision changed while reading {}", plan.path),
                            "re-read the file and redo the edit",
                        ));
                    }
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

    // Syntax gate + no-change detection per file, then one ledger batch.
    let mut commits: Vec<CommitFile> = Vec::new();
    let mut applied = 0usize;
    let mut skipped = 0usize;
    let mut all_reports: Vec<StepReport> = Vec::new();
    let mut syntax_warnings: Vec<String> = Vec::new();
    let mut diffs: Vec<(String, String, String)> = Vec::new(); // (rel, before, after)
    let mut changed_any = false;
    let mut created_any = false;
    for (plan, planned) in planned_files.iter_mut() {
        all_reports.extend(planned.reports.iter().cloned());
        // Syntax gate: refuse when the planned text introduces errors into a
        // file that parsed cleanly (or is being created).
        let language = detect_lang(&plan.path).filter(|l| lang::supported(l));
        if let Some(l) = language {
            let planned_partial = crate::collect::Collector::extract(&planned.planned_text, l).1;
            if planned_partial && !planned.original_partial && revert_on_syntax {
                let reason = "the edit introduces syntax errors into a file that previously parsed cleanly — nothing written".to_string();
                if plans.len() == 1 {
                    let value = json!({
                        "status": "error",
                        "reason": reason,
                        "notes": [reason.clone()],
                        "reports": planned.reports.iter().map(|r| r.to_value()).collect::<Vec<_>>(),
                    });
                    return Ok((value, format!("error: ESYNTAX: {reason}\nrecover: correct the proposed edit")));
                }
                return Err(V2Error::esyntax(
                    format!("{}: {reason}", plan.path),
                    "correct the proposed edit",
                ));
            }
            if planned_partial {
                syntax_warnings.push(if planned.created || !planned.original_partial {
                    "edit introduced tree-sitter syntax errors — content was written, verify the file".to_string()
                } else {
                    "post-edit tree-sitter parse reports syntax errors (pre-existing ones may be included) — content was written, verify the file".to_string()
                });
            }
        }
        let no_change = sha256_hex(&planned.new_raw) == sha256_hex(&planned.old_raw);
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
        if receipt_diff {
            let rel = rel_forward(workspace_root, &plan.path);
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
                    "content was written, verify the file",
                    "preview only; content was not written",
                )
            })
            .collect();
        return Ok(preview_files(&planned_files, workspace_root, notes));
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

fn ambiguity_preview(
    path: &str,
    candidates: &[StepCandidate],
    reason: &str,
    reports: &[StepReport],
) -> (Value, String) {
    let notes = vec!["Preview found ambiguous targets; no ticket was created or consumed. Refine the edit, or execute normally to obtain a choice ticket.".to_string()];
    let value = json!({ "status": "ambiguous", "dryRun": true, "applied": 0, "file": path,
        "reason": reason, "candidates": candidates_value(candidates), "notes": notes,
        "reports": reports.iter().map(|report| report.to_value()).collect::<Vec<_>>() });
    let mut rendered =
        format!("preview: ambiguous target in {path}; no files or tickets changed\n{reason}");
    for (index, candidate) in candidates.iter().enumerate() {
        rendered.push_str(&format!(
            "\n  [{index}] L{}-{}",
            candidate.start, candidate.end
        ));
    }
    rendered.push_str(&format!("\n{}", notes.join("\n")));
    (value, rendered)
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
    notes.insert(
        0,
        "Read-only preview; no files, tickets, snapshots, ledger or known state changed.".into(),
    );
    if !complete {
        notes.push("Preview diff/report budget reached or a coarse diff was used; narrow the selection for full detail.".into());
    }
    let value = json!({ "status": "preview", "dryRun": true, "applied": 0, "wouldApply": would_apply,
        "skipped": skipped, "files": identities, "reports": reports, "notes": notes,
        "diff": { "hunks": diffs, "complete": complete, "total": total_hunks } });
    let mut rendered = format!(
        "preview: would apply {would_apply} step(s) in {} file(s); nothing written or recorded",
        files.len()
    );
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
    let Some(bytes) = std::fs::read(path).ok() else {
        return Err(V2Error::erev(
            format!("revision mismatch: {path} does not exist"),
            "re-read the file with forge_read to get its current revision",
        ));
    };
    let actual = sha256_hex(&bytes);
    if actual != expected.to_lowercase() {
        return Err(V2Error::erev(
            format!("revision mismatch: {path} changed since the read; its actual revision is {actual}"),
            format!("re-read {path} with forge_read and redo the edit against the new content, or re-send with revision=\"{actual}\""),
        ));
    }
    Ok(())
}

fn step_value(step: &EditStep) -> Value {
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

fn ticket_render(ticket: &str, candidates: &[StepCandidate], file: &str) -> String {
    let mut lines = vec![format!(
        "ambiguous target in {file} — nothing written; ticket {ticket} signed. Apply it with forge_edit_choice {{ticket: \"{ticket}\", choice: \"<index>\"}} (no path, no steps)"
    )];
    for (index, c) in candidates.iter().enumerate() {
        lines.push(format!("  [{index}] L{}-{}", c.start, c.end));
    }
    lines.join("\n")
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

/// Finish one planned file: syntax gate (already applied by the caller), then
/// commit. `syntax_checked` marks that the gate ran in `edit`.
#[allow(clippy::too_many_arguments)]
fn finish(
    plan: FilePlan,
    mut planned: PlannedFile,
    store: &StorePaths,
    reason: &str,
    actor: &str,
    dsh: Option<&ledger::DshLedgerOrigin>,
    revert_on_syntax: bool,
    receipt_diff: bool,
    syntax_checked: bool,
    dry_run: bool,
) -> Result<(Value, String), V2Error> {
    let _ = syntax_checked;
    let language = detect_lang(&plan.path).filter(|l| lang::supported(l));
    if let Some(l) = language {
        let planned_partial = crate::collect::Collector::extract(&planned.planned_text, l).1;
        if planned_partial && !planned.original_partial && revert_on_syntax {
            let reason = "the edit introduces syntax errors into a file that previously parsed cleanly — nothing written".to_string();
            return Ok((
                json!({ "status": "error", "reason": reason, "notes": [reason.clone()] }),
                format!("error: ESYNTAX: {reason}\nrecover: correct the proposed edit"),
            ));
        }
    }
    if dry_run {
        return Ok(preview_files(&[(plan, planned)], &store.root, Vec::new()));
    }
    let no_change = sha256_hex(&planned.new_raw) == sha256_hex(&planned.old_raw);
    if no_change {
        let applied = planned
            .reports
            .iter()
            .filter(|r| r.status == "applied" || r.status == "drifted")
            .count();
        let rendered = format!("applied {applied} step(s) — content identical, nothing written");
        return Ok((
            json!({
                "status": "ok",
                "applied": applied,
                "skipped": 0,
                "files": [{ "path": rel_forward(store.root.as_str(), &plan.path), "changed": false }],
                "notes": ["content identical — nothing written, nothing recorded"],
            }),
            rendered,
        ));
    }
    let (batch, committed, _external) = commit_files(
        store,
        vec![CommitFile {
            path: plan.path.clone(),
            old_raw: planned.old_raw.clone(),
            new_raw: planned.new_raw.clone(),
            enc: planned.enc,
            created: planned.created,
        }],
        reason,
        actor,
        dsh,
    )?;
    let applied = planned
        .reports
        .iter()
        .filter(|r| r.status == "applied" || r.status == "drifted")
        .count();
    let skipped = planned
        .reports
        .iter()
        .filter(|r| r.status == "skipped")
        .count();
    let mut lines = vec![format!(
        "applied {applied} step(s){} — batch #{batch} in the ledger",
        if skipped > 0 {
            format!(", skipped {skipped}")
        } else {
            String::new()
        },
    )];
    lines.extend(
        committed
            .iter()
            .map(|file| format!("  {} revision={}", file.rel, file.revision)),
    );
    for report in planned.reports.iter_mut() {
        let ordinary = receipt_diff
            && report.status == "applied"
            && report.reason.is_none()
            && report.drift.is_none()
            && !report.anchors_preserved
            && !report.indent_shifted
            && report.symbol.is_none();
        if ordinary || (report.status == "skipped" && report.reason.is_none()) {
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
        let extra = report
            .reason
            .as_ref()
            .map(|r| format!(" — {r}"))
            .unwrap_or_default();
        lines.push(format!(
            "  step {}: {}{}",
            report.index,
            bits.join(", "),
            extra
        ));
    }
    let mut value = json!({
        "status": "ok",
        "batch": batch,
        "applied": applied,
        "skipped": skipped,
        "files": committed.iter().map(|file| json!({ "path": file.rel, "revision": file.revision, "changed": true, "created": file.created })).collect::<Vec<_>>(),
        "reports": planned.reports.iter().map(|r| r.to_value()).collect::<Vec<_>>(),
        "notes": [],
    });
    if receipt_diff {
        let rel = rel_forward(store.root.as_str(), &plan.path);
        let (hunks, coarse) = diff_hunks(&planned.old_text, &planned.planned_text);
        value.as_object_mut().unwrap().insert(
            "diff".into(),
            json!({
                "hunks": hunk_lines_value(&hunks),
                "complete": !coarse,
                "total": hunks.len(),
            }),
        );
        lines.extend(
            render_hunks(&hunks)
                .into_iter()
                .map(|block| format!("{rel} {block}")),
        );
    }
    Ok((value, lines.join("\n")))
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
    if payload["file"].as_str().is_none_or(str::is_empty) {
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
    Ok(vec![payload["file"].as_str().unwrap().to_string()])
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
    let file = payload["file"].as_str().unwrap().to_string();
    let step_index = payload["stepIndex"].as_u64().unwrap_or(0) as usize;
    let candidates: Vec<StepCandidate> = payload["candidates"]
        .as_array()
        .map(|rows| rows.iter().map(candidate_from).collect())
        .unwrap_or_default();
    let choices = parse_choice(choice, candidates.len())?;
    let chosen: Vec<StepCandidate> = choices.iter().map(|i| candidates[*i].clone()).collect();
    let steps: Vec<EditStep> = payload["steps"]
        .as_array()
        .map(|rows| rows.iter().filter_map(EditStep::from_value).collect())
        .unwrap_or_default();
    let reason = payload["reason"].as_str().unwrap_or("").to_string();
    let revert_on_syntax = payload["revertOnSyntaxError"].as_bool().unwrap_or(true);
    let literal = payload["literal"].as_bool().unwrap_or(false);
    let source_hash = payload["sourceHash"].as_str().unwrap_or("").to_string();

    // Same snapshot contract: any drift requires a new decision.
    let current = std::fs::read(&file)
        .ok()
        .map(|b| sha256_hex(&b))
        .unwrap_or_default();
    if current != source_hash {
        if !dry_run {
            ledger::delete_ticket(ticket_id);
        }
        return Err(V2Error::eambig(
            format!("ticket invalidated: {file} changed since the ticket was signed (source hash differs); nothing written"),
            "re-send the original edit against current content",
        ));
    }
    let plan = FilePlan {
        path: file.clone(),
        steps,
        replace_all: literal,
        revision: None,
    };
    let pinned: Vec<(usize, StepCandidate)> =
        chosen.iter().map(|c| (step_index, c.clone())).collect();
    let outcome = plan_file(&plan, &pinned, 20, literal)?;
    match outcome {
        PlanOutcome::Planned(planned) => {
            if planned.created || sha256_hex(&planned.old_raw) != source_hash {
                return Err(V2Error::erev(
                    "ticket source changed while reading",
                    "issue a new edit against the current content",
                ));
            }
            let store = ledger::store_for(workspace_root);
            let result = finish(
                plan,
                planned,
                &store,
                &reason,
                actor,
                dsh,
                revert_on_syntax,
                receipt_diff || dry_run,
                true,
                dry_run,
            );
            // Successful execution consumes the ticket; a preview leaves it reusable.
            if !dry_run && result.is_ok() {
                ledger::delete_ticket(ticket_id);
            }
            result
        }
        PlanOutcome::Failed { reason, reports } => {
            if !dry_run {
                ledger::delete_ticket(ticket_id);
            }
            Ok((
                json!({ "status": "error", "reason": reason, "notes": [reason.clone()], "reports": reports.iter().map(|r| r.to_value()).collect::<Vec<_>>() }),
                failure_render(&reason, &reports),
            ))
        }
        PlanOutcome::Ticket {
            step_index,
            candidates,
            reason,
            reports,
        } => {
            if dry_run {
                return Ok(ambiguity_preview(
                    &plan.path,
                    &candidates,
                    &reason,
                    &reports,
                ));
            }
            // A fresh ambiguity (another target step of the same batch)
            // supersedes the consumed ticket with the full batch payload.
            ledger::delete_ticket(ticket_id);
            let ticket = ledger::create_ticket(&json!({
                "file": plan.path,
                "steps": plan.steps.iter().map(step_value).collect::<Vec<_>>(),
                "stepIndex": step_index,
                "candidates": candidates.iter().map(|c| serde_json::to_value(c).unwrap_or(Value::Null)).collect::<Vec<_>>(),
                "reason": reason,
                "mode": "atomic",
                "revertOnSyntaxError": revert_on_syntax,
                "literal": literal,
                "sourceHash": current,
                "workdir": workspace_root,
                "actor": actor,
                "dsh": dsh,
                "decisions": chosen.iter().map(|c| serde_json::to_value(c).unwrap_or(Value::Null)).collect::<Vec<_>>(),
            }))?;
            Ok((
                json!({ "status": "ticket", "ticket": ticket, "candidates": candidates_value(&candidates) }),
                ticket_render(&ticket, &candidates, &plan.path),
            ))
        }
    }
}

fn candidate_from(row: &Value) -> StepCandidate {
    StepCandidate {
        start: row["start"].as_u64().unwrap_or(0) as u32,
        end: row["end"].as_u64().unwrap_or(0) as u32,
        start_offset: row["startOffset"].as_u64().map(|v| v as usize),
        end_offset: row["endOffset"].as_u64().map(|v| v as usize),
    }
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
        Some(Value::Number(n)) => vec![n.as_u64().unwrap_or(0) as usize],
        Some(Value::Array(rows)) => rows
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
    if indexes.is_empty() || indexes.iter().any(|i| *i >= total) {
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
        let (inserted, _) = plan_symbol_edit(original, "typescript", "alpha", "insert_before", Some(before), true).unwrap();
        assert_eq!(inserted, format!("{before}\n{original}"));
        let (inserted, _) = plan_symbol_edit(&inserted, "typescript", "alpha", "insert_after", Some(after), true).unwrap();
        assert_eq!(inserted, format!("{before}\nexport function alpha() {{}}\n{after}\n"));
        let (replaced, _) = plan_symbol_edit(&inserted, "typescript", "alpha", "replace", Some("export function alpha() { return 3; }"), true).unwrap();
        assert!(replaced.contains(before));
        assert!(replaced.contains(after));
        let (deleted, _) = plan_symbol_edit(&replaced, "typescript", "alpha", "delete", None, true).unwrap();
        assert_eq!(deleted, format!("{before}\n\n{after}\n"));
        let (padded, _) = plan_symbol_edit(original, "typescript", "alpha", "insert_before", Some(&format!("{before}\n")), true).unwrap();
        assert_eq!(padded, format!("{before}\n{original}"));
        let (padded, _) = plan_symbol_edit(original, "typescript", "alpha", "insert_after", Some(&format!("\n{after}")), true).unwrap();
        assert_eq!(padded, format!("export function alpha() {{}}\n{after}\n"));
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
            (json!([{ "find": "unique tail\n", "replaceWith": "" }]), "line endings must match exactly"),
            (json!([{ "find": "same", "replaceWith": "new" }]), "occurs more than once"),
            (json!([{ "find": "unique", "replaceWith": "new" }, { "find": "unique tail", "replaceWith": "new" }]), "overlap"),
        ] {
            for dry_run in [true, false] {
                let (value, rendered) = edit(&json!({ "path": file, "steps": steps, "match": "literal",
                    "reason": "diagnostic regression", "dryRun": dry_run }), root.to_str().unwrap()).unwrap();
                assert_eq!(value["status"], "error");
                assert!(value["reason"].as_str().unwrap().contains(expected), "{value}");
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
        for i in 0..11 {
            std::fs::write(root.join(format!("extra-{i}.txt")), "wide").unwrap();
        }
        assert_eq!(edit(&json!({ "path": root, "pattern": "wide", "replacement": "narrow", "glob": ["extra-*.txt"], "reason": "file limit" }), root.to_str().unwrap()).unwrap_err().code, "EPAGE");
        assert_eq!(std::fs::read(root.join("extra-0.txt")).unwrap(), b"wide");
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
    fn ledger_failure_restores_every_edited_file() {
        let _lock = ledger::test_lock();
        let root = temp_ws("ledger-failure");
        setup_data_dir(&root);
        let store = ledger::store_for(root.to_str().unwrap());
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
        assert!(error.message.contains("restored 2"), "{error}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "alpha");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "beta");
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
        assert!(rendered.contains("syntax errors"), "{rendered}");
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
    fn reason_is_required_and_unknown_step_fields_refuse() {
        let _lock = ledger::test_lock();
        let root = temp_ws("params");
        setup_data_dir(&root);
        let file = root.join("e.txt");
        std::fs::write(&file, "x").unwrap();
        let err = edit(
            &edit_req(
                &root,
                json!({
                    "path": file.to_string_lossy(),
                    "steps": [{ "start": 1, "text": "y" }],
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap_err();
        assert_eq!(err.code, "EPARAM");
        assert!(
            err.message.contains("reason is required"),
            "{}",
            err.message
        );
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
                    "sourceSymbol": "target",
                    "edit": "replace",
                    "content": "function target() {\n  return 9;\n}",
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
