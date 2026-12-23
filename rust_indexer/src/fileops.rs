//! Protocol v2 file operations: stat plus ledger-backed create/copy/remove/move.
//! Copy transfers raw bytes with source CAS and atomic no-clobber publication.
//!
//! Discipline carried over from the legacy tool:
//! - create makes missing parents; every other write requires an existing
//!   parent directory.
//! - create with overwrite=false refuses an existing target (the legacy
//!   "file already exists; explicit overwrite=true required" conflict).
//! - symbolic link identities are refused; operations stay inside the
//!   workspace root; binary content is refused for create.
//! - every action records one ledger batch (`kind:"edit"`, legacy-compatible)
//!   with before/after blobs, so rollback covers fileops like any edit.
//!
//! v2 additions (aligned with edit): `revision` CAS on the destructive paths —
//! remove and move require it; create requires it when overwriting an existing
//! file. Move is strictly no-clobber in v2 (the legacy overwrite=true on move
//! is not carried over; a move that replaces a file must go through remove
//! + create with their own CAS checks).

use crate::budget::V2Error;
use crate::collect::Collector;
use crate::edit_v2::{apply_edit_steps, EditOptions, EditOutcome, EditStep};
use crate::guard::sha256_hex;
use crate::lang::detect_lang;
use crate::ledger::{self, DshLedgerOrigin, LedgerNode, StorePaths, TextEncoding};
use crate::read_v2::{normalize, resolve_symbol_exact};
use crate::symbol::Symbol;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Single create cap (legacy ff_file).
const CREATE_MAX_BYTES: usize = 8 * 1024 * 1024;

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

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

/// Resolve one operation path: absolute as-is, else resolved against the
/// root; then it must stay inside the workspace.
fn resolve_target(root: &str, raw: &str, label: &str) -> Result<PathBuf, V2Error> {
    if raw.trim().is_empty() {
        return Err(V2Error::eparam(
            format!("{label} is required"),
            "pass an absolute path inside the workspace",
        ));
    }
    let candidate = Path::new(raw);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        Path::new(root).join(candidate)
    };
    let rel = rel_forward(root, &resolved.to_string_lossy());
    // rel_forward answers the workspace-relative form for anything inside the
    // root; the absolute fallback (or an escape) means the target is outside.
    if rel.is_empty()
        || rel.starts_with("..")
        || rel == resolved.to_string_lossy().replace('\\', "/")
    {
        return Err(V2Error::eparam(
            "file operations must stay inside the workspace",
            format!("{label} must be inside the workspace root"),
        ));
    }
    Ok(resolved)
}

fn require_parent(source: &str) -> Result<(), V2Error> {
    let parent = Path::new(source).parent().unwrap_or(Path::new("."));
    if !parent.is_dir() {
        return Err(V2Error::eio(
            format!("destination parent must be an existing directory: {}", parent.display()),
            "create the file with action=create (it makes missing parents), or create the directory first",
        ));
    }
    Ok(())
}

fn read_file(path: &Path) -> Result<Vec<u8>, V2Error> {
    std::fs::read(path).map_err(|e| {
        V2Error::eio(
            format!("read {}: {e}", path.display()),
            "retry; the file may be locked",
        )
    })
}

/// CAS revision check against the bytes on disk (protocol v2 EREV contract).
fn cas_check(path: &Path, revision: &str) -> Result<Vec<u8>, V2Error> {
    let bytes = read_file(path)?;
    let actual = sha256_hex(&bytes);
    if actual != revision.to_lowercase() {
        return Err(V2Error::erev(
            format!("revision mismatch: {} changed since the read; its actual revision is {actual}", path.display()),
            format!("re-read {} with forge_query read and redo the operation against the new content, or re-send with revision=\"{actual}\"", path.display()),
        ));
    }
    Ok(bytes)
}

/// External-modification tripwire, shared with edit: disk content differing
/// from the ledger's last-known state is snapshotted before any write.
fn external_tripwire(
    store: &StorePaths,
    rel: &str,
    old_raw: &[u8],
) -> Result<Option<u64>, V2Error> {
    let current = sha256_hex(old_raw);
    let known = ledger::read_known_hash(store, rel)?;
    if known.is_some_and(|hash| hash != current) {
        let enc = String::from_utf8(old_raw.to_vec())
            .ok()
            .map(|t| ledger::detect_encoding(&t));
        let batch = ledger::record_external_state(
            store,
            rel,
            old_raw,
            enc.map(|e| e.eol).unwrap_or("LF"),
            enc.map(|e| e.bom).unwrap_or(false),
        )?;
        return Ok(Some(batch));
    }
    Ok(None)
}

fn node(
    rel: &str,
    op: &str,
    before: Option<String>,
    after: Option<String>,
    bytes: usize,
    enc: Option<TextEncoding>,
) -> LedgerNode {
    LedgerNode {
        file: rel.to_string(),
        op: op.into(),
        before,
        after,
        bytes: bytes as u64,
        eol: enc
            .map(|e| e.eol.to_string())
            .unwrap_or_else(|| "LF".into()),
        bom: enc.map(|e| e.bom).unwrap_or(false),
    }
}

fn line_start(text: &str, line: usize) -> usize {
    if line <= 1 {
        return 0;
    }
    text.match_indices('\n')
        .nth(line - 2)
        .map(|(offset, _)| offset + 1)
        .unwrap_or(text.len())
}

fn line_count(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.split('\n').count()
    }
}

fn full_line_span(text: &str, mut start: usize, mut end: usize) -> (usize, usize) {
    let line_begin = text[..start]
        .rfind('\n')
        .map(|offset| offset + 1)
        .unwrap_or(0);
    let line_end = text[end..]
        .find('\n')
        .map(|offset| end + offset)
        .unwrap_or(text.len());
    if text[line_begin..start].trim().is_empty() {
        start = line_begin;
    }
    if text[end..line_end].trim().is_empty() {
        end = if line_end < text.len() {
            line_end + 1
        } else {
            line_end
        };
    }
    (start, end)
}

fn parse_line_range(raw: &str) -> Option<(usize, usize)> {
    let value = raw.trim().strip_prefix('L').unwrap_or(raw.trim());
    let (start, end) = value.split_once('-').unwrap_or((value, value));
    let start = start.parse::<usize>().ok()?;
    let end = end.parse::<usize>().ok()?;
    (start > 0 && end >= start).then_some((start, end))
}

fn symbol_span(text: &str, symbol: &Symbol, include_comment: bool) -> (usize, usize) {
    let start_line = if include_comment {
        symbol.comment_start_line.unwrap_or(symbol.start_line)
    } else {
        symbol.start_line
    };
    let start = line_start(text, start_line as usize);
    let end_start = line_start(text, symbol.end_line as usize);
    let end = text[end_start..]
        .find('\n')
        .map(|offset| end_start + offset)
        .unwrap_or(text.len());
    full_line_span(text, start.min(text.len()), end.max(start).min(text.len()))
}

fn resolve_symbol<'a>(
    text: &str,
    path: &str,
    name: &str,
) -> Result<(Vec<Symbol>, &'static str, usize, usize), V2Error> {
    let language = detect_lang(path).ok_or_else(|| {
        V2Error::eparam(
            format!(
                "symbol transfer is unsupported for {}",
                Path::new(path)
                    .extension()
                    .and_then(|value| value.to_str())
                    .unwrap_or("this file")
            ),
            "use fromLines for an explicit source range or line anchors for the destination",
        )
    })?;
    let (symbols, partial) = Collector::extract_file(Path::new(path), text, language);
    if partial {
        return Err(V2Error::eparam(
            format!("symbol transfer requires a syntax-valid file: {path}"),
            "repair the parse or use explicit line anchors",
        ));
    }
    let symbol = resolve_symbol_exact(&symbols, name)?;
    let span = if crate::sfc::is_sfc_path(Path::new(path)) {
        let span = symbol.byte_span(text, true);
        if !crate::sfc::contains_span(text, span.0, span.1) || !symbol.occupies_lines(text, true) {
            return Err(V2Error::eparam(
                "symbol is not an isolated whole-line declaration in one script block",
                "select a complete declaration on its own line",
            ));
        }
        span
    } else {
        symbol_span(text, symbol, true)
    };
    Ok((symbols, language, span.0, span.1))
}

fn reference_indent(lines: &[&str], after_line: usize, skip: Option<(usize, usize)>) -> String {
    let skipped = |index: usize| skip.is_some_and(|(start, end)| index >= start && index <= end);
    for index in after_line..lines.len() {
        let line = lines[index];
        if skipped(index) || line.trim().is_empty() || line.starts_with('\t') {
            continue;
        }
        if line.trim_start_matches(' ').starts_with(['}', ')', ']']) {
            break;
        }
        return line
            .chars()
            .take_while(|character| *character == ' ')
            .collect();
    }
    for index in (0..after_line.min(lines.len())).rev() {
        let line = lines[index];
        if skipped(index) || line.trim().is_empty() || line.starts_with('\t') {
            continue;
        }
        return line
            .chars()
            .take_while(|character| *character == ' ')
            .collect();
    }
    String::new()
}

fn validate_syntax(text: &str, path: &Path) -> Result<(), V2Error> {
    crate::diagnostics::require_valid(path, text)?;
    let Some(language) = detect_lang(&path.to_string_lossy()) else {
        return Ok(());
    };
    if Collector::extract_file(path, text, language).1 {
        return Err(V2Error::eparam(
            format!(
                "code transfer would produce invalid syntax in {}",
                path.display()
            ),
            "choose an explicit whole-line target that preserves the surrounding declaration",
        ));
    }
    Ok(())
}

fn decode_transfer_text(bytes: &[u8], path: &Path) -> Result<(String, TextEncoding), V2Error> {
    if bytes.len() > CREATE_MAX_BYTES {
        return Err(V2Error::epage(
            format!(
                "code transfer exceeds the {CREATE_MAX_BYTES}-byte text cap: {}",
                path.display()
            ),
            "select smaller files or use line anchors around a narrower transfer",
        ));
    }
    if bytes.contains(&0) {
        return Err(V2Error::eparam(
            format!(
                "code transfer does not support binary content: {}",
                path.display()
            ),
            "use forge_file action=copy for raw file copies",
        ));
    }
    let raw = String::from_utf8(bytes.to_vec()).map_err(|_| {
        V2Error::eparam(
            format!("code transfer requires UTF-8 text: {}", path.display()),
            "convert the file to UTF-8 or use forge_file action=copy",
        )
    })?;
    let encoding = ledger::detect_encoding(&raw);
    Ok((normalize(&raw), encoding))
}

fn code_transfer(
    req: &Value,
    store: &StorePaths,
    source: &Path,
    destination: &Path,
    action: &str,
    reason: &str,
    actor: &str,
    dsh: Option<&DshLedgerOrigin>,
    workspace_root: &str,
) -> Result<(Value, String), V2Error> {
    let moving = action == "move_code";
    let source_raw = match req
        .get("revision")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    {
        Some(revision) => cas_check(source, revision)?,
        None => read_file(source)?,
    };
    let (source_text, source_encoding) = decode_transfer_text(&source_raw, source)?;
    let destination_same = same_target(source, destination);
    let destination_raw = if destination_same {
        Some(source_raw.clone())
    } else {
        ledger::read_optional_file(destination)?
    };
    if let Some(expected) = req
        .get("destinationRevision")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    {
        match (expected, destination_raw.as_ref()) {
            ("absent", None) => {}
            ("absent", Some(_)) => {
                return Err(V2Error::erev(
                    "destination exists but the read revision was absent",
                    "re-read the destination and retry with its current revision",
                ))
            }
            (expected, Some(bytes)) if sha256_hex(bytes) == expected.to_lowercase() => {}
            (expected, None) if expected != "absent" => {
                return Err(V2Error::erev(
                    "destination disappeared after it was read",
                    "re-read the destination and retry",
                ))
            }
            (_expected, Some(bytes)) => {
                return Err(V2Error::erev(
                    format!(
                        "destination revision mismatch; actual revision is {}",
                        sha256_hex(bytes)
                    ),
                    "re-read the destination and retry with its current revision",
                ))
            }
            _ => {
                return Err(V2Error::eparam(
                    "destinationRevision must be a sha256 value or absent",
                    "use the revision returned by forge_query read or forge_file action=stat",
                ))
            }
        }
    }
    let (source_symbol, from_lines) = (
        req.get("sourceSymbol")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty()),
        req.get("fromLines")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty()),
    );
    if usize::from(source_symbol.is_some()) + usize::from(from_lines.is_some()) != 1 {
        return Err(V2Error::eparam(
            "provide exactly one source anchor: sourceSymbol or fromLines",
            "use an exact symbol name or a line range such as L10-20",
        ));
    }
    let include_comment = match req
        .get("includeLeadingComment")
        .filter(|value| !value.is_null())
    {
        None => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return Err(V2Error::eparam(
                "includeLeadingComment must be a boolean",
                "use omitLeadingComment=true with sourceSymbol to leave the comment behind",
            ))
        }
    };
    if source_symbol.is_none()
        && req
            .get("includeLeadingComment")
            .is_some_and(|value| !value.is_null())
    {
        return Err(V2Error::eparam(
            "includeLeadingComment requires sourceSymbol",
            "use sourceSymbol or omit includeLeadingComment",
        ));
    }
    let (mut source_start, mut source_end, source_language) = if let Some(name) = source_symbol {
        let (symbols, language, start, end) =
            resolve_symbol(&source_text, &source.to_string_lossy(), name)?;
        let symbol = resolve_symbol_exact(&symbols, name)?;
        if symbol.shared_declaration == Some(true) {
            return Err(V2Error::eparam(
                "source symbol shares a declaration with other names",
                "use fromLines to include the complete declaration",
            ));
        }
        if moving && symbol.list_member == Some(true) {
            return Err(V2Error::eparam(
                "moving this list member requires separator handling",
                "use fromLines and include the adjacent separator explicitly",
            ));
        }
        let (start, end) = if include_comment {
            (start, end)
        } else if crate::sfc::is_sfc_path(source) {
            symbol.byte_span(&source_text, false)
        } else {
            symbol_span(&source_text, symbol, false)
        };
        (start, end, Some(language))
    } else {
        let (first, last) = parse_line_range(from_lines.unwrap()).ok_or_else(|| {
            V2Error::eparam(
                "fromLines must look like L10-20 or L10",
                "select a 1-based inclusive source line range",
            )
        })?;
        let count = line_count(&source_text);
        if last > count {
            return Err(V2Error::eparam(
                format!("fromLines L{first}-{last} is past EOF ({count} lines)"),
                "select a range within the current source",
            ));
        }
        let end = line_start(&source_text, last + 1);
        (
            line_start(&source_text, first),
            end,
            detect_lang(&source.to_string_lossy()),
        )
    };
    (source_start, source_end) = full_line_span(&source_text, source_start, source_end);
    let mut block = source_text[source_start..source_end].to_string();
    if block.ends_with('\n') {
        block.pop();
    }

    let destination_raw = destination_raw.unwrap_or_default();
    let (destination_text, destination_encoding) =
        decode_transfer_text(&destination_raw, destination)?;
    let destination_lines: Vec<&str> = if destination_text.is_empty() {
        Vec::new()
    } else {
        destination_text.split('\n').collect()
    };
    let anchors = ["after", "before", "afterSymbol", "beforeSymbol"]
        .iter()
        .filter(|key| req.get(**key).is_some_and(|value| !value.is_null()))
        .count();
    if anchors != 1 {
        return Err(V2Error::eparam(
            "provide exactly one destination anchor: after, before, afterSymbol or beforeSymbol",
            "use destinationAnchor=\"after:0\" for the beginning of an empty file",
        ));
    }
    if req
        .get("destinationRevision")
        .is_some_and(|value| !value.is_null() && !value.is_string())
    {
        return Err(V2Error::eparam(
            "destinationRevision must be a sha256 value or absent",
            "use the revision returned by forge_query read or forge_file action=stat",
        ));
    }
    let after_line = if let Some(value) = req.get("after").filter(|value| !value.is_null()) {
        value.as_i64().filter(|line| *line >= 0).ok_or_else(|| {
            V2Error::eparam(
                "after must be a nonnegative line number",
                "after=0 inserts at the beginning",
            )
        })? as usize
    } else if let Some(value) = req.get("before").filter(|value| !value.is_null()) {
        let line = value.as_i64().filter(|line| *line >= 1).ok_or_else(|| {
            V2Error::eparam(
                "before must be a positive line number",
                "before=1 inserts at the beginning",
            )
        })? as usize;
        line - 1
    } else {
        let key = if req.get("afterSymbol").is_some_and(|value| !value.is_null()) {
            "afterSymbol"
        } else {
            "beforeSymbol"
        };
        let name = req[key]
            .as_str()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                V2Error::eparam(
                    format!("{key} must be a nonempty symbol name"),
                    "use a qualified destination symbol",
                )
            })?;
        if destination_raw.is_empty() {
            return Err(V2Error::eparam(
                "symbol anchors need an existing destination file",
                "use destinationAnchor=\"after:0\" to insert into a new file",
            ));
        }
        let (symbols, _, _, _) =
            resolve_symbol(&destination_text, &destination.to_string_lossy(), name)?;
        let symbol = resolve_symbol_exact(&symbols, name)?;
        let span = symbol.byte_span(&destination_text, true);
        let begin = destination_text[..span.0]
            .rfind('\n')
            .map(|offset| offset + 1)
            .unwrap_or(0);
        let line_end = destination_text[span.1..]
            .find('\n')
            .map(|offset| span.1 + offset)
            .unwrap_or(destination_text.len());
        if !destination_text[begin..span.0].trim().is_empty()
            || !destination_text[span.1..line_end].trim().is_empty()
        {
            return Err(V2Error::eparam(
                "inline symbol anchor cannot accept a whole-line insertion",
                "use a line anchor or edit the exact symbol",
            ));
        }
        if key == "afterSymbol" {
            symbol.end_line as usize
        } else {
            symbol
                .comment_start_line
                .unwrap_or(symbol.start_line)
                .saturating_sub(1) as usize
        }
    };
    if after_line > destination_lines.len() {
        return Err(V2Error::eparam(
            "destination anchor is outside the destination file",
            "use a line from the current destination or destinationAnchor=\"after:0\"",
        ));
    }
    let boundary = line_start(&destination_text, after_line + 1);
    if destination_same && boundary > source_start && boundary < source_end {
        return Err(V2Error::eparam(
            "destination anchor lies inside the source block",
            "choose an anchor before or after the selected source",
        ));
    }
    let indent = match req.get("indent").filter(|value| !value.is_null()) {
        None => "auto",
        Some(Value::String(value)) if value.trim().is_empty() => "auto",
        Some(Value::String(value)) => value.as_str(),
        Some(_) => {
            return Err(V2Error::eparam(
                "indent must be auto or none",
                "choose auto or none",
            ))
        }
    };
    if !["auto", "none"].contains(&indent) {
        return Err(V2Error::eparam(
            "indent must be auto or none",
            "choose auto or none",
        ));
    }
    let mut notes = Vec::new();
    if indent == "auto" {
        let skip = if destination_same && moving {
            let first = source_text[..source_start].matches('\n').count();
            let last = source_text[..source_end.saturating_sub(1)]
                .matches('\n')
                .count();
            Some((first, last))
        } else {
            None
        };
        let target_indent = reference_indent(&destination_lines, after_line, skip);
        let block_lines: Vec<&str> = block.split('\n').collect();
        let nonblank: Vec<&str> = block_lines
            .iter()
            .copied()
            .filter(|line| !line.trim().is_empty())
            .collect();
        let tabbed = nonblank.iter().any(|line| line.starts_with('\t'));
        if tabbed {
            notes.push("tab-indented block left as-is".to_string());
        } else if let Some(base) = nonblank
            .iter()
            .map(|line| {
                line.chars()
                    .take_while(|character| *character == ' ')
                    .count()
            })
            .min()
        {
            if base != target_indent.len() {
                block = block_lines
                    .iter()
                    .map(|line| {
                        if line.trim().is_empty() {
                            (*line).to_string()
                        } else {
                            format!("{}{}", target_indent, &line[base.min(line.len())..])
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                notes.push(format!(
                    "indent adjusted: {base} → {} spaces",
                    target_indent.len()
                ));
            }
        }
    }
    let step = EditStep {
        op: Some("insert".into()),
        after: Some(after_line as i64),
        text: Some(block),
        ..Default::default()
    };
    let inserted = match apply_edit_steps(&destination_text, &[step], &EditOptions::default()) {
        EditOutcome::Applied { text, .. } => text,
        EditOutcome::Failed { reason, .. } => {
            return Err(V2Error::eparam(
                format!("destination insertion failed: {reason}"),
                "choose a valid line or symbol anchor",
            ))
        }
        EditOutcome::Ambiguous { .. } => {
            return Err(V2Error::eparam(
                "destination insertion is ambiguous",
                "choose one exact destination anchor",
            ))
        }
    };
    let destination_after = if moving && destination_same {
        let shift = inserted.len().saturating_sub(destination_text.len());
        let offset = if boundary <= source_start { shift } else { 0 };
        let start = source_start + offset;
        let end = source_end + offset;
        format!("{}{}", &inserted[..start], &inserted[end..])
    } else {
        inserted
    };
    let source_after_text = if moving && !destination_same {
        Some(format!(
            "{}{}",
            &source_text[..source_start],
            &source_text[source_end..]
        ))
    } else {
        None
    };
    if let (Some(language), Some(source_after)) = (
        source_language.filter(|_| moving && !destination_same),
        source_after_text.as_deref(),
    ) {
        if Collector::extract_file(source, source_after, language).1 {
            return Err(V2Error::eparam(
                "source removal would produce invalid syntax",
                "select a complete declaration or use copy_code",
            ));
        }
    }
    if let Some(source_after) = &source_after_text {
        crate::diagnostics::require_valid(source, source_after)?;
    }
    validate_syntax(&destination_after, destination)?;

    let destination_after_raw =
        ledger::encode_text(&destination_after, &destination_encoding).into_bytes();
    let source_after_raw = source_after_text
        .as_deref()
        .map(|text| ledger::encode_text(text, &source_encoding).into_bytes());
    let mut changes = vec![ledger::FileChange {
        path: destination.to_path_buf(),
        before: destination_raw.clone().into(),
        after: Some(destination_after_raw.clone()),
    }];
    if let Some(after) = source_after_raw {
        changes.push(ledger::FileChange {
            path: source.to_path_buf(),
            before: Some(source_raw.clone()),
            after: Some(after),
        });
    }
    if changes.iter().all(|change| change.before == change.after) {
        return Err(V2Error::eparam(
            "code transfer produces no file change",
            "choose a different destination anchor or action",
        ));
    }
    let mut nodes = Vec::with_capacity(changes.len());
    for change in &changes {
        let rel = rel_forward(workspace_root, &change.path.to_string_lossy());
        if let Some(before) = &change.before {
            let enc = String::from_utf8(before.clone())
                .ok()
                .map(|raw| ledger::detect_encoding(&raw));
            // The transaction journal persists both blobs under the writer
            // lock. Planning only needs their content addresses.
            let before_id = sha256_hex(before);
            let after_id = change.after.as_deref().map(sha256_hex);
            let after_text = change
                .after
                .as_ref()
                .and_then(|bytes| String::from_utf8(bytes.clone()).ok());
            let after_enc = after_text.as_deref().map(ledger::detect_encoding);
            nodes.push(node(
                &rel,
                "update",
                Some(before_id),
                after_id,
                change.after.as_ref().map_or(0, Vec::len),
                after_enc.or(enc),
            ));
        } else {
            let after = change.after.as_ref().ok_or_else(|| {
                V2Error::eparam(
                    "code transfer cannot create an absent file without content",
                    "choose a nonempty transfer block",
                )
            })?;
            let after_id = sha256_hex(after);
            let text = String::from_utf8(after.clone()).ok();
            nodes.push(node(
                &rel,
                "create",
                None,
                Some(after_id),
                after.len(),
                text.as_deref().map(ledger::detect_encoding),
            ));
        }
    }
    let (batch, ()) = ledger::with_file_transaction(
        store,
        &changes,
        "edit",
        reason,
        actor,
        None,
        dsh,
        |transaction| {
            for (index, change) in changes.iter().enumerate() {
                if let Some(before) = &change.before {
                    external_tripwire(store, &nodes[index].file, before)?;
                }
                transaction.apply(index)?;
            }
            Ok(((), nodes))
        },
    )?;
    let files: Vec<String> = changes
        .iter()
        .map(|change| rel_forward(workspace_root, &change.path.to_string_lossy()))
        .collect();
    let note = if notes.is_empty() {
        None
    } else {
        Some(notes.join("; "))
    };
    let rendered = format!(
        "fileops: ok; action={action}; files={}; batch #{} in the ledger{}",
        files.join(", "),
        batch.id,
        note.as_ref()
            .map(|note| format!(" — {note}"))
            .unwrap_or_default()
    );
    let value = json!({ "status": "ok", "action": action, "batch": batch.id, "files": files, "copied": !moving, "moved": moving, "notes": notes });
    Ok((value, rendered))
}

fn same_target(left: &Path, right: &Path) -> bool {
    let normalize_path = |path: &Path| {
        let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let mut normalized = PathBuf::new();
        for component in absolute.components() {
            match component {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    normalized.pop();
                }
                other => normalized.push(other.as_os_str()),
            }
        }
        let value = normalized.to_string_lossy().into_owned();
        if cfg!(windows) {
            value.to_lowercase()
        } else {
            value
        }
    };
    normalize_path(left) == normalize_path(right)
}

/// Protocol v2 `fileops` entry point.
pub fn fileops(req: &Value, workspace_root: &str) -> Result<(Value, String), V2Error> {
    const ALLOWED: &[&str] = &[
        "id",
        "method",
        "v",
        "root",
        "action",
        "path",
        "content",
        "overwrite",
        "destination",
        "revision",
        "reason",
        "actor",
        "dsh",
        "expectedTargets",
        "sourceSymbol",
        "includeLeadingComment",
        "fromLines",
        "after",
        "before",
        "afterSymbol",
        "beforeSymbol",
        "indent",
        "destinationRevision",
    ];
    if let Some(obj) = req.as_object() {
        if let Some(key) = obj.keys().find(|k| !ALLOWED.contains(&k.as_str())) {
            return Err(V2Error::eparam(
                format!("\"{key}\" is not a parameter of fileops"),
                "fileops takes action, path, content/destination, overwrite, revision, reason",
            ));
        }
    }
    let action = req
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if ![
        "stat",
        "create",
        "copy",
        "remove",
        "move",
        "copy_code",
        "move_code",
        "recover",
    ]
    .contains(&action.as_str())
    {
        return Err(V2Error::eparam(
            "action must be stat, copy, create, remove, move, copy_code, move_code or recover",
            "use copy_code or move_code to transfer a text block across files",
        ));
    }
    if workspace_root.trim().is_empty() {
        return Err(V2Error::eparam(
            "root is required for fileops",
            "pass the resolved workspace root",
        ));
    }
    if action == "recover" {
        let expected = match req.get("expectedTargets").filter(|value| !value.is_null()) {
            None => None,
            Some(Value::Array(values)) => {
                let paths = values
                    .iter()
                    .map(|value| {
                        let raw = value.as_str().ok_or_else(|| {
                            V2Error::eparam(
                                "expectedTargets must contain absolute paths",
                                "refresh recoveryTargets and retry",
                            )
                        })?;
                        let path = PathBuf::from(raw);
                        if !path.is_absolute() {
                            return Err(V2Error::eparam(
                                "expectedTargets must contain absolute paths",
                                "refresh recoveryTargets and retry",
                            ));
                        }
                        Ok(path)
                    })
                    .collect::<Result<Vec<_>, V2Error>>()?;
                Some(paths)
            }
            Some(_) => {
                return Err(V2Error::eparam(
                    "expectedTargets must be an array of absolute paths",
                    "refresh recoveryTargets and retry",
                ))
            }
        };
        let store = ledger::store_for(workspace_root);
        let (targets, restored) = match expected.as_deref() {
            Some(expected) => ledger::recover_store_report_checked(&store, expected)?,
            None => ledger::recover_store_report(&store)?,
        };
        let files: Vec<String> = targets
            .iter()
            .map(|file| file.to_string_lossy().into_owned())
            .collect();
        let restored_files: Vec<String> = restored
            .iter()
            .map(|file| file.to_string_lossy().into_owned())
            .collect();
        let status = if files.is_empty() {
            "clean"
        } else {
            "recovered"
        };
        let rendered = if files.is_empty() {
            "no interrupted Forge transaction".to_string()
        } else {
            format!(
                "recovered interrupted transaction across {} file(s); restored {}",
                files.len(),
                restored_files.len()
            )
        };
        return Ok((
            json!({ "status": status, "action": "recover", "files": files, "restored": restored_files }),
            rendered,
        ));
    }
    if action == "stat" {
        let raw = req
            .get("path")
            .and_then(Value::as_str)
            .filter(|path| !path.trim().is_empty())
            .ok_or_else(|| V2Error::eparam("path is required", "pass the file to inspect"))?;
        let path = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            Path::new(workspace_root).join(raw)
        };
        let store = ledger::store_for(workspace_root);
        return ledger::with_consistent_read(&store, || stat_file(&path, workspace_root));
    }
    let reason = req
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if reason.is_empty() {
        return Err(V2Error::eparam(
            "reason is required for every construction step (development-history ledger)",
            "re-send with e.g. {\"action\": \"create\", \"path\": ..., \"content\": ..., \"reason\": \"scaffold: new module\"}",
        ));
    }
    let actor = req
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let dsh = ledger::parse_dsh_origin(req.get("dsh"))?;
    let overwrite = match req.get("overwrite") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(V2Error::eparam(
                "overwrite must be a boolean",
                "omit it for the default false",
            ))
        }
    };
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
    let path = resolve_target(
        workspace_root,
        req.get("path").and_then(Value::as_str).unwrap_or(""),
        "path",
    )?;
    let destination = match action.as_str() {
        "move" | "copy" | "copy_code" | "move_code" => Some(resolve_target(
            workspace_root,
            req.get("destination").and_then(Value::as_str).unwrap_or(""),
            "destination",
        )?),
        _ => None,
    };

    // Identity discipline (legacy ff_file): a symlink is never an operation
    // target — the caller must address the real file.
    if is_symlink(&path) {
        return Err(V2Error::eparam(
            "file operation refuses symbolic link identity; address the intended real file explicitly",
            format!("resolve {} and operate on the real file", path.display()),
        ));
    }
    if let Some(dest) = &destination {
        if is_symlink(dest) {
            return Err(V2Error::eparam(
                "file operation refuses symbolic link identity; address the intended real file explicitly",
                format!("resolve {} and operate on the real file", dest.display()),
            ));
        }
        if dest == &path && matches!(action.as_str(), "copy" | "move") {
            return Err(V2Error::eparam(
                "source and destination must differ",
                "pick a different destination path",
            ));
        }
    }

    let store = ledger::store_for(workspace_root);
    match action.as_str() {
        "create" => create(
            req,
            &store,
            &path,
            overwrite,
            revision.as_deref(),
            &reason,
            &actor,
            dsh.as_ref(),
            workspace_root,
        ),
        "copy" => {
            if overwrite {
                return Err(V2Error::eparam(
                    "copy never overwrites its destination",
                    "choose an absent destination",
                ));
            }
            copy_file(
                &store,
                &path,
                destination.as_ref().unwrap(),
                revision.as_deref().ok_or_else(|| {
                    V2Error::eparam(
                        "copy requires the source revision",
                        "use forge_file action=stat or forge_query read to obtain the source SHA-256",
                    )
                })?,
                &reason,
                &actor,
                dsh.as_ref(),
                workspace_root,
            )
        }
        "remove" => remove(
            &store,
            &path,
            revision.as_deref().ok_or_else(|| {
                V2Error::eparam(
                    "remove requires revision (the sha256 from the forge_query read receipt)",
                    "read the file with forge_query read first, then re-send with its revision",
                )
            })?,
            &reason,
            &actor,
            dsh.as_ref(),
            workspace_root,
        ),
        "move" => move_file(
            &store,
            &path,
            destination.as_ref().unwrap(),
            revision.as_deref().ok_or_else(|| {
                V2Error::eparam(
                    "move requires revision (the sha256 from the forge_query read receipt)",
                    "read the file with forge_query read first, then re-send with its revision",
                )
            })?,
            &reason,
            &actor,
            dsh.as_ref(),
            workspace_root,
        ),
        "copy_code" | "move_code" => {
            if overwrite {
                return Err(V2Error::eparam(
                    "overwrite is not used for code transfers",
                    "omit overwrite for copy_code or move_code",
                ));
            }
            require_parent(&destination.as_ref().unwrap().to_string_lossy())?;
            code_transfer(
                req,
                &store,
                &path,
                destination.as_ref().unwrap(),
                &action,
                &reason,
                &actor,
                dsh.as_ref(),
                workspace_root,
            )
        }
        _ => unreachable!("action validated above"),
    }
}

fn stat_file(path: &Path, workspace_root: &str) -> Result<(Value, String), V2Error> {
    let shown = rel_forward(workspace_root, &path.to_string_lossy());
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((
                json!({ "status": "ok", "action": "stat", "path": shown, "exists": false, "revision": "absent" }),
                format!("fileops: ok; action=stat; path={shown}; exists=false; revision=absent"),
            ));
        }
        Err(error) => return Err(error.into()),
        Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => {
            return Err(V2Error::eparam(
                "stat expects a regular file, not a directory or symbolic link",
                "address the intended file directly",
            ));
        }
        Ok(_) => {}
    }
    let (revision, bytes, meta) = ledger::file_digest(path)?;
    let mut value = json!({ "status": "ok", "action": "stat", "path": shown, "exists": true,
        "revision": revision, "bytes": bytes, "readonly": meta.permissions().readonly() });
    if let Ok(modified) = meta.modified() {
        if let Ok(since_epoch) = modified.duration_since(std::time::UNIX_EPOCH) {
            value["modifiedMs"] = json!(since_epoch.as_millis() as u64);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        value["mode"] = json!(meta.permissions().mode() & 0o7777);
    }
    let rendered = format!("fileops: ok; action=stat; path={shown}; revision={revision}; bytes={bytes}; readonly={}; modifiedMs={}",
        meta.permissions().readonly(), value.get("modifiedMs").map(Value::to_string).unwrap_or_else(|| "unavailable".into()));
    Ok((value, rendered))
}

#[allow(clippy::too_many_arguments)]
fn copy_file(
    store: &StorePaths,
    source: &Path,
    destination: &Path,
    revision: &str,
    reason: &str,
    actor: &str,
    dsh: Option<&DshLedgerOrigin>,
    workspace_root: &str,
) -> Result<(Value, String), V2Error> {
    require_parent(&destination.to_string_lossy())?;
    if destination.exists() {
        return Err(V2Error::eambig(
            format!("destination exists: {}", destination.display()),
            "copy never overwrites; choose another destination",
        ));
    }
    let source_rel = rel_forward(workspace_root, &source.to_string_lossy());
    let destination_rel = rel_forward(workspace_root, &destination.to_string_lossy());
    let (batch, actual, bytes) = ledger::copy_file_recorded(
        store,
        source,
        destination,
        revision,
        |actual, bytes, transaction| {
            let nodes = vec![node(
                &destination_rel,
                "create",
                None,
                Some(actual.to_string()),
                bytes as usize,
                None,
            )];
            let batch = ledger::append_transaction_batch(
                store,
                "edit",
                reason,
                actor,
                None,
                dsh,
                nodes,
                transaction,
            )?
            .id;
            Ok((batch, actual.to_string(), bytes))
        },
    )?;
    let notes = vec!["Copied raw bytes and its visible attributes; modification time and access rights follow the destination.".to_string()];
    let value = json!({ "status": "ok", "action": "copy", "batch": batch, "path": source_rel,
        "destination": destination_rel, "revision": actual, "bytes": bytes, "copied": true, "notes": notes });
    let rendered = format!("fileops: ok; action=copy; path={source_rel}; destination={destination_rel}; revision={actual}; bytes={bytes} — batch #{batch} in the ledger");
    Ok((value, rendered))
}

#[allow(clippy::too_many_arguments)]
fn create(
    req: &Value,
    store: &StorePaths,
    path: &Path,
    overwrite: bool,
    revision: Option<&str>,
    reason: &str,
    actor: &str,
    dsh: Option<&DshLedgerOrigin>,
    workspace_root: &str,
) -> Result<(Value, String), V2Error> {
    let Some(content) = req.get("content").and_then(Value::as_str) else {
        return Err(V2Error::eparam(
            "content is required for create",
            "pass the literal UTF-8 text (an empty string creates an empty file)",
        ));
    };
    if content.contains('\0') {
        return Err(V2Error::eparam(
            "create content looks binary (NUL byte) — binary content is refused",
            "write text; binary artifacts do not belong in the ledger",
        ));
    }
    let new_raw = content.as_bytes();
    if new_raw.len() > CREATE_MAX_BYTES {
        return Err(V2Error::epage(
            format!("create exceeds the {CREATE_MAX_BYTES}-byte cap"),
            "write the file in parts with forge_edit, or split the content",
        ));
    }
    let rel = rel_forward(workspace_root, &path.to_string_lossy());
    let exists = path.is_file();
    let old_raw = if exists { Some(read_file(path)?) } else { None };
    if path.is_dir() {
        return Err(V2Error::eio(
            format!("target exists and is a directory: {}", path.display()),
            "pick a file path inside it",
        ));
    }
    let mut notes: Vec<String> = Vec::new();
    if let Some(old) = &old_raw {
        if !overwrite {
            return Err(V2Error::eambig(
                format!("file already exists: {} ({} bytes)", path.display(), old.len()),
                "re-send with overwrite=true (it CAS-checks the revision you read), or forge_edit the existing content",
            ));
        }
        if let Some(expected) = revision {
            if sha256_hex(old) != expected.to_lowercase() {
                let actual = sha256_hex(old);
                return Err(V2Error::erev(
                    format!("revision mismatch: {} changed since the read; its actual revision is {actual}", path.display()),
                    format!("re-read {} with forge_query read and redo the create against the new content, or re-send with revision=\"{actual}\"", path.display()),
                ));
            }
            notes.push(format!("overwrote existing file ({} bytes)", old.len()));
        } else {
            notes.push("overwrote existing file without a revision CAS — pass the forge_query read revision to pin the overwrite".to_string());
        }
    } else if revision.is_some() {
        return Err(V2Error::erev(
            format!("revision mismatch: {} does not exist", path.display()),
            "drop revision to create a new file, or re-read if you expected existing content",
        ));
    }
    crate::diagnostics::require_valid(path,content)?;
    let after = sha256_hex(new_raw);
    let before = old_raw.as_deref().map(sha256_hex);
    let enc = ledger::detect_encoding(content);
    // Legacy semantics: create makes missing parents; every other write
    // requires an existing parent (checked in remove/move).
    let changes = [ledger::FileChange {
        path: path.to_path_buf(),
        before: old_raw,
        after: Some(new_raw.to_vec()),
    }];
    let nodes = vec![node(
        &rel,
        if exists { "update" } else { "create" },
        before,
        Some(after.clone()),
        new_raw.len(),
        Some(enc),
    )];
    let (batch, external) = ledger::with_file_transaction(
        store,
        &changes,
        "edit",
        reason,
        actor,
        None,
        dsh,
        |transaction| {
            let external = match &changes[0].before {
                Some(old) => external_tripwire(store, &rel, old)?,
                None => None,
            };
            transaction.apply(0)?;
            Ok((external, nodes))
        },
    )?;
    if let Some(external_batch) = external {
        notes.push(format!(
            "an external change was snapshotted first as batch #{external_batch}"
        ));
    }
    let rel_display = rel.clone();
    let mut lines = vec![format!(
        "fileops: ok; action=create; path={rel_display}; revision={after}; bytes={} — batch #{} in the ledger",
        new_raw.len(), batch.id,
    )];
    for note in &notes {
        lines.push(format!("[{note}]"));
    }
    let mut value = json!({
        "status": "ok",
        "action": "create",
        "batch": batch.id,
        "path": rel,
        "revision": after,
        "bytes": new_raw.len(),
        "created": true,
        "overwritten": exists,
        "notes": notes,
    });
    if !exists {
        // The created-parent note is discoverable afterwards; keep the value
        // honest about the fact that parents may have been made.
        let parent = path.parent().unwrap_or(Path::new("."));
        if parent.is_dir() && !parent.to_string_lossy().is_empty() {
            let _ = value
                .as_object_mut()
                .unwrap()
                .insert("parentsMade".into(), json!(true));
        }
    }
    Ok((value, lines.join("\n")))
}

fn remove(
    store: &StorePaths,
    path: &Path,
    revision: &str,
    reason: &str,
    actor: &str,
    dsh: Option<&DshLedgerOrigin>,
    workspace_root: &str,
) -> Result<(Value, String), V2Error> {
    if !path.exists() {
        return Err(V2Error::eparam(
            format!("file not found: {}", path.display()),
            "read the workspace with forge_query files to locate the file",
        ));
    }
    if path.is_dir() {
        return Err(V2Error::eio(
            format!("refusing to remove a directory: {}", path.display()),
            "directories are not ledger-managed; remove the files inside first",
        ));
    }
    require_parent(&path.to_string_lossy())?;
    let old_raw = cas_check(path, revision)?;
    let rel = rel_forward(workspace_root, &path.to_string_lossy());
    let before = sha256_hex(&old_raw);
    let enc = String::from_utf8(old_raw.clone())
        .ok()
        .map(|t| ledger::detect_encoding(&t));
    let changes = [ledger::FileChange {
        path: path.to_path_buf(),
        before: Some(old_raw.clone()),
        after: None,
    }];
    let nodes = vec![node(&rel, "delete", Some(before), None, 0, enc)];
    let (batch, external) = ledger::with_file_transaction(
        store,
        &changes,
        "edit",
        reason,
        actor,
        None,
        dsh,
        |transaction| {
            let external = external_tripwire(store, &rel, &old_raw)?;
            transaction.apply(0)?;
            Ok((external, nodes))
        },
    )?;
    let mut notes: Vec<String> = Vec::new();
    if let Some(external_batch) = external {
        notes.push(format!(
            "an external change was snapshotted first as batch #{external_batch}"
        ));
    }
    let rel_display = rel.clone();
    let mut lines = vec![format!(
        "fileops: ok; action=remove; path={rel_display}; revision={}; bytes={} — batch #{} in the ledger",
        sha256_hex(&old_raw),
        old_raw.len(), batch.id,
    )];
    for note in &notes {
        lines.push(format!("[{note}]"));
    }
    let value = json!({
        "status": "ok",
        "action": "remove",
        "batch": batch.id,
        "path": rel,
        "revision": sha256_hex(&old_raw),
        "bytes": old_raw.len(),
        "removed": true,
        "notes": notes,
    });
    Ok((value, lines.join("\n")))
}

#[allow(clippy::too_many_arguments)]
fn move_file(
    store: &StorePaths,
    source: &Path,
    destination: &Path,
    revision: &str,
    reason: &str,
    actor: &str,
    dsh: Option<&DshLedgerOrigin>,
    workspace_root: &str,
) -> Result<(Value, String), V2Error> {
    if !source.exists() {
        return Err(V2Error::eparam(
            format!("file not found: {}", source.display()),
            "read the workspace with forge_query files to locate the file",
        ));
    }
    if source.is_dir() {
        return Err(V2Error::eio(
            format!("refusing to move a directory: {}", source.display()),
            "directories are not ledger-managed; move the files inside instead",
        ));
    }
    require_parent(&destination.to_string_lossy())?;
    // v2 move is no-clobber.
    if destination.exists() {
        return Err(V2Error::eambig(
            format!("destination exists: {}", destination.display()),
            "v2 move never clobbers: remove the destination with action=remove (and its revision) first, or pick another name",
        ));
    }
    let old_raw = cas_check(source, revision)?;
    let source_rel = rel_forward(workspace_root, &source.to_string_lossy());
    let dest_rel = rel_forward(workspace_root, &destination.to_string_lossy());
    let before = sha256_hex(&old_raw);
    let enc = String::from_utf8(old_raw.clone())
        .ok()
        .map(|t| ledger::detect_encoding(&t));
    let changes = [
        ledger::FileChange {
            path: source.to_path_buf(),
            before: Some(old_raw.clone()),
            after: None,
        },
        ledger::FileChange {
            path: destination.to_path_buf(),
            before: None,
            after: Some(old_raw.clone()),
        },
    ];
    // Two nodes, in the legacy order: the source disappears, the destination
    // appears holding exactly the source bytes.
    let nodes = vec![
        node(&source_rel, "delete", Some(before.clone()), None, 0, enc),
        node(&dest_rel, "create", None, Some(before), old_raw.len(), enc),
    ];
    let (batch, external) = ledger::with_file_transaction(
        store,
        &changes,
        "edit",
        reason,
        actor,
        None,
        dsh,
        |transaction| {
            let external = external_tripwire(store, &source_rel, &old_raw)?;
            transaction.rename(0, 1)?;
            Ok((external, nodes))
        },
    )?;
    let mut notes: Vec<String> = Vec::new();
    if let Some(external_batch) = external {
        notes.push(format!(
            "an external change was snapshotted first as batch #{external_batch}"
        ));
    }
    let src_display = source_rel.clone();
    let dst_display = dest_rel.clone();
    let mut lines = vec![format!(
        "fileops: ok; action=move; path={src_display}; destination={dst_display}; revision={}; bytes={} — batch #{} in the ledger",
        sha256_hex(&old_raw),
        old_raw.len(), batch.id,
    )];
    for note in &notes {
        lines.push(format!("[{note}]"));
    }
    let value = json!({
        "status": "ok",
        "action": "move",
        "batch": batch.id,
        "path": source_rel,
        "destination": dest_rel,
        "revision": sha256_hex(&old_raw),
        "bytes": old_raw.len(),
        "moved": true,
        "notes": notes,
    });
    Ok((value, lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn temp_ws(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("dsh-fileops-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn req(root: &PathBuf, body: Value) -> Value {
        let mut obj = body.as_object().unwrap().clone();
        obj.insert("root".into(), json!(root.to_string_lossy()));
        Value::Object(obj)
    }

    fn run(root: &PathBuf, body: Value) -> Result<(Value, String), V2Error> {
        fileops(&req(root, body), root.to_str().unwrap())
    }

    #[test]
    fn stat_hashes_binary_without_reason_and_missing_is_absent() {
        let root = temp_ws("stat");
        let file = root.join("binary.bin");
        let bytes = [0, 1, 0xff, 0x80];
        std::fs::write(&file, bytes).unwrap();
        let (value, rendered) = run(&root, json!({ "action": "stat", "path": file })).unwrap();
        assert_eq!(value["exists"], true);
        assert_eq!(value["revision"], sha256_hex(&bytes));
        assert_eq!(value["bytes"], 4);
        assert!(value["readonly"].is_boolean());
        assert!(value["modifiedMs"].is_u64());
        assert!(!rendered.contains("00 01"));
        let (missing, _) = run(
            &root,
            json!({ "action": "stat", "path": root.join("absent.bin") }),
        )
        .unwrap();
        assert_eq!(missing["exists"], false);
        assert_eq!(missing["revision"], "absent");
        let outside = root.with_extension("outside.bin");
        std::fs::write(&outside, bytes).unwrap();
        assert_eq!(
            run(&root, json!({ "action": "stat", "path": outside }))
                .unwrap()
                .0["bytes"],
            4
        );
        let _ = std::fs::remove_file(outside);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn binary_copy_pins_source_and_records_only_destination() {
        let _lock = ledger::test_lock();
        let root = temp_ws("binary-copy");
        ledger::use_test_data_dir(&root.join("data"));
        let source = root.join("source.bin");
        let destination = root.join("copy.bin");
        let body = [0, 255, 17, 0, 128].repeat(50_000);
        std::fs::write(&source, &body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o751)).unwrap();
        }
        let request = json!({ "action": "copy", "path": source, "destination": destination, "revision": sha256_hex(&body), "reason": "copy binary",
            "actor": "child-session", "dsh": { "sessionId": "child-session", "agentId": "child-session", "agentName": "lead/copy",
                "parentAgentName": "lead", "teamId": "root-session", "task": { "id": "task-2", "revision": 2, "subject": "Copy artifact", "ownerId": "child-session" } } });
        let mut stale = request.clone();
        stale["revision"] = json!(sha256_hex(b"stale"));
        assert_eq!(run(&root, stale).unwrap_err().code, "EREV");
        assert!(!destination.exists());
        let (value, _) = run(&root, request.clone()).unwrap();
        assert_eq!(value["copied"], true);
        assert_eq!(std::fs::read(&destination).unwrap(), body);
        assert_eq!(std::fs::read(&source).unwrap(), body);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&destination)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777,
                0o751
            );
        }
        let store = ledger::store_for(root.to_str().unwrap());
        let history = ledger::read_ledger(&store).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].nodes.len(), 1);
        assert_eq!(history[0].nodes[0].file, "copy.bin");
        assert_eq!(history[0].actor, "child-session");
        assert_eq!(
            history[0].dsh.as_ref().unwrap().task.as_ref().unwrap().id,
            "task-2"
        );
        assert_eq!(
            ledger::get_blob(&store, value["revision"].as_str().unwrap()).unwrap(),
            body
        );
        std::fs::write(&destination, b"existing").unwrap();
        assert_eq!(run(&root, request).unwrap_err().code, "EAMBIG");
        assert_eq!(std::fs::read(&destination).unwrap(), b"existing");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn copy_ledger_failure_removes_new_readonly_target_and_keeps_source() {
        let _lock = ledger::test_lock();
        let root = temp_ws("copy-rollback");
        ledger::use_test_data_dir(&root.join("data"));
        let source = root.join("source.bin");
        let destination = root.join("destination.bin");
        std::fs::write(&source, [0, 1, 2, 255]).unwrap();
        let mut permissions = std::fs::metadata(&source).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&source, permissions).unwrap();
        let store = ledger::store_for(root.to_str().unwrap());
        std::fs::create_dir_all(&store.ledger_file).unwrap();
        let error = run(
            &root,
            json!({ "action": "copy", "path": source, "destination": destination,
            "revision": sha256_hex(&[0, 1, 2, 255]), "reason": "induced ledger failure" }),
        )
        .unwrap_err();
        assert!(
            error.message.contains("restored newly copied destination"),
            "{error}"
        );
        assert!(!destination.exists());
        assert_eq!(std::fs::read(&source).unwrap(), [0, 1, 2, 255]);
        assert!(std::fs::metadata(&source).unwrap().permissions().readonly());
        crate::metadata::remove_owned(&source).unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ledger_failure_restores_create_remove_and_move() {
        let _lock = ledger::test_lock();
        for action in ["create", "overwrite", "remove", "move"] {
            let root = temp_ws(&format!("ledger-failure-{action}"));
            ledger::use_test_data_dir(&root.join("data"));
            let store = ledger::store_for(root.to_str().unwrap());
            // A readable ledger can still reject the late append. A directory is
        // rejected before publication and is tested separately in ledger.rs.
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
            let file = root.join("a.txt");
            let destination = root.join("b.txt");
            if action != "create" {
                std::fs::write(&file, b"before").unwrap();
            }
            let mut request = json!({ "action": action, "path": file, "reason": "ledger failure", "revision": sha256_hex(b"before") });
            match action {
                "create" => {
                    request.as_object_mut().unwrap().remove("revision");
                    request["content"] = json!("after");
                }
                "overwrite" => {
                    request["action"] = json!("create");
                    request["overwrite"] = json!(true);
                    request["content"] = json!("after");
                }
                "move" => {
                    request["destination"] = json!(destination);
                }
                _ => {}
            }
            let error = run(&root, request).unwrap_err();
            #[cfg(not(windows))]
        assert!(error.message.contains("ledger unavailable before publication"));
        #[cfg(windows)]
        assert!(error.message.contains("restored"), "{action}: {error}");
            if action == "create" {
                assert!(!file.exists());
            } else {
                assert_eq!(std::fs::read(&file).unwrap(), b"before");
            }
            assert!(!destination.exists());
            assert!(!store.transaction_file.exists());
        let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn create_makes_parents_records_batch_and_refuses_existing_without_overwrite() {
        let root = temp_ws("create");
        let _lock = ledger::test_lock();
        ledger::use_test_data_dir(&root.join("data"));
        let file = root.join("deep/nested/new.txt");
        let (value, rendered) = run(
            &root,
            json!({
                "action": "create",
                "path": file.to_string_lossy(),
                "content": "hello fileops\n",
                "reason": "scaffold: new module",
            }),
        )
        .unwrap();
        assert_eq!(value["status"], json!("ok"));
        assert_eq!(value["created"], json!(true));
        assert_eq!(value["bytes"], json!(14));
        assert_eq!(value["revision"].as_str().unwrap().len(), 64);
        assert!(value["batch"].as_u64().unwrap() >= 1);
        assert!(
            rendered.contains("fileops: ok; action=create"),
            "{rendered}"
        );
        assert!(rendered.contains("batch #"), "{rendered}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello fileops\n");
        // Ledger holds the create node.
        let store = ledger::store_for(root.to_str().unwrap());
        let batches = ledger::read_ledger(&store).unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].nodes[0].op, "create");
        assert_eq!(batches[0].nodes[0].file, "deep/nested/new.txt");
        // Existing target without overwrite: conflict refusal.
        let err = run(
            &root,
            json!({
                "action": "create",
                "path": file.to_string_lossy(),
                "content": "other",
                "reason": "again",
            }),
        )
        .unwrap_err();
        assert_eq!(err.code, "EAMBIG", "{}", err.message);
        assert!(
            err.message.contains("file already exists"),
            "{}",
            err.message
        );
        // Overwrite with the correct revision lands and notes it.
        let revision = sha256_hex(b"hello fileops\n");
        let (value, rendered) = run(
            &root,
            json!({
                "action": "create",
                "path": file.to_string_lossy(),
                "content": "replaced\n",
                "overwrite": true,
                "revision": revision,
                "reason": "replace content",
            }),
        )
        .unwrap();
        assert_eq!(value["overwritten"], json!(true));
        assert!(rendered.contains("overwrote existing file"), "{rendered}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "replaced\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn create_requires_reason_and_refuses_binary_and_outside_paths() {
        let root = temp_ws("params");
        let _lock = ledger::test_lock();
        ledger::use_test_data_dir(&root.join("data"));
        let err = run(&root, json!({ "action": "create", "path": root.join("a.txt").to_string_lossy(), "content": "x" })).unwrap_err();
        assert_eq!(err.code, "EPARAM");
        assert!(
            err.message.contains("reason is required"),
            "{}",
            err.message
        );
        let err = run(
            &root,
            json!({
                "action": "create",
                "path": root.join("a.txt").to_string_lossy(),
                "content": "x",
                "reason": "r",
                "wat": 1,
            }),
        )
        .unwrap_err();
        assert_eq!(err.code, "EPARAM");
        assert!(err.message.contains("wat"), "{}", err.message);
        // NUL content refused.
        let err = run(
            &root,
            json!({
                "action": "create",
                "path": root.join("bin.txt").to_string_lossy(),
                "content": "a\u{0000}b",
                "reason": "r",
            }),
        )
        .unwrap_err();
        assert_eq!(err.code, "EPARAM");
        assert!(err.message.contains("binary"), "{}", err.message);
        // Outside the workspace refused.
        let outside = std::env::temp_dir().join("dsh-fileops-outside.txt");
        let err = run(
            &root,
            json!({
                "action": "create",
                "path": outside.to_string_lossy(),
                "content": "x",
                "reason": "r",
            }),
        )
        .unwrap_err();
        assert!(
            err.message.contains("inside the workspace"),
            "{}",
            err.message
        );
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_requires_revision_cas_and_refuses_directories() {
        let root = temp_ws("remove");
        let _lock = ledger::test_lock();
        ledger::use_test_data_dir(&root.join("data"));
        let file = root.join("gone.txt");
        std::fs::write(&file, "to be removed\n").unwrap();
        // Missing revision.
        let err = run(
            &root,
            json!({ "action": "remove", "path": file.to_string_lossy(), "reason": "r" }),
        )
        .unwrap_err();
        assert_eq!(err.code, "EPARAM");
        // CAS mismatch returns the actual revision.
        let err = run(&root, json!({
            "action": "remove", "path": file.to_string_lossy(), "reason": "r", "revision": "0".repeat(64),
        })).unwrap_err();
        assert_eq!(err.code, "EREV");
        assert!(
            err.message.contains(&sha256_hex(b"to be removed\n")),
            "{}",
            err.message
        );
        assert!(file.is_file(), "nothing removed on mismatch");
        // Matching revision removes and records a delete node.
        let revision = sha256_hex(b"to be removed\n");
        let (value, rendered) = run(&root, json!({
            "action": "remove", "path": file.to_string_lossy(), "reason": "cleanup", "revision": revision,
        })).unwrap();
        assert_eq!(value["removed"], json!(true));
        assert_eq!(value["revision"], json!(revision));
        assert!(rendered.contains("action=remove"), "{rendered}");
        assert!(!file.exists());
        let store = ledger::store_for(root.to_str().unwrap());
        let batches = ledger::read_ledger(&store).unwrap();
        assert_eq!(batches.last().unwrap().nodes[0].op, "delete");
        assert_eq!(
            batches.last().unwrap().nodes[0].before.as_deref(),
            Some(revision.as_str())
        );
        // Directories refused.
        std::fs::create_dir_all(root.join("adir")).unwrap();
        let revision = sha256_hex(b"");
        let err = run(&root, json!({ "action": "remove", "path": root.join("adir").to_string_lossy(), "reason": "r", "revision": revision })).unwrap_err();
        assert!(err.message.contains("directory"), "{}", err.message);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn move_is_no_clobber_requires_revision_and_records_two_nodes() {
        let root = temp_ws("move");
        let _lock = ledger::test_lock();
        ledger::use_test_data_dir(&root.join("data"));
        let source = root.join("old.txt");
        std::fs::write(&source, "movable body\n").unwrap();
        // Destination exists: no-clobber conflict.
        let dest = root.join("taken.txt");
        std::fs::write(&dest, "occupied\n").unwrap();
        let revision = sha256_hex(b"movable body\n");
        let err = run(&root, json!({
            "action": "move", "path": source.to_string_lossy(), "destination": dest.to_string_lossy(),
            "reason": "r", "revision": revision,
        })).unwrap_err();
        assert_eq!(err.code, "EAMBIG");
        assert!(
            err.message.contains("destination exists"),
            "{}",
            err.message
        );
        assert!(source.is_file() && dest.is_file());
        // Missing revision refused.
        let err = run(&root, json!({
            "action": "move", "path": source.to_string_lossy(), "destination": root.join("free.txt").to_string_lossy(), "reason": "r",
        })).unwrap_err();
        assert_eq!(err.code, "EPARAM");
        // CAS mismatch refused.
        let err = run(&root, json!({
            "action": "move", "path": source.to_string_lossy(), "destination": root.join("free.txt").to_string_lossy(),
            "reason": "r", "revision": "0".repeat(64),
        })).unwrap_err();
        assert_eq!(err.code, "EREV");
        // Same source and destination refused.
        let err = run(&root, json!({
            "action": "move", "path": source.to_string_lossy(), "destination": source.to_string_lossy(),
            "reason": "r", "revision": revision,
        })).unwrap_err();
        assert!(err.message.contains("must differ"), "{}", err.message);
        // Happy path.
        let (value, rendered) = run(&root, json!({
            "action": "move", "path": source.to_string_lossy(), "destination": root.join("free.txt").to_string_lossy(),
            "reason": "relocate", "revision": revision,
        })).unwrap();
        assert_eq!(value["moved"], json!(true));
        assert_eq!(value["destination"], json!("free.txt"));
        assert!(rendered.contains("action=move"), "{rendered}");
        assert!(!source.exists());
        assert_eq!(
            std::fs::read_to_string(root.join("free.txt")).unwrap(),
            "movable body\n"
        );
        let store = ledger::store_for(root.to_str().unwrap());
        let batches = ledger::read_ledger(&store).unwrap();
        let nodes = &batches.last().unwrap().nodes;
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].op, "delete");
        assert_eq!(nodes[0].file, "old.txt");
        assert_eq!(nodes[1].op, "create");
        assert_eq!(nodes[1].file, "free.txt");
        assert_eq!(
            nodes[1].after, nodes[0].before,
            "the moved bytes are the same blob"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn symbol_code_move_commits_both_files_and_rolls_back_as_one_batch() {
        let _lock = ledger::test_lock();
        let root = temp_ws("code-move-symbol");
        ledger::use_test_data_dir(&root.join("data"));
        let source = root.join("source.rs");
        let destination = root.join("destination.rs");
        let source_before =
            "// moved docs\npub fn moved() {\n    call();\n}\n\npub fn stays() {}\n";
        let destination_before = "pub fn anchor() {}\n\npub fn tail() {}\n";
        std::fs::write(&source, source_before).unwrap();
        std::fs::write(&destination, destination_before).unwrap();

        let (value, _) = run(
            &root,
            json!({
                "action": "move_code", "path": source, "destination": destination,
                "revision": sha256_hex(source_before.as_bytes()),
                "destinationRevision": sha256_hex(destination_before.as_bytes()),
                "sourceSymbol": "moved", "afterSymbol": "anchor", "reason": "relocate function",
                "actor": "root-session",
                "dsh": { "sessionId": "root-session", "agentId": "root-agent", "rootSessionId": "root-session", "agentName": "父代理 (root-agent)" },
            }),
        )
        .unwrap();
        assert_eq!(value["moved"], true);
        let source_after = std::fs::read_to_string(&source).unwrap();
        let destination_after = std::fs::read_to_string(&destination).unwrap();
        assert!(!source_after.contains("fn moved"));
        assert!(destination_after.contains("// moved docs\npub fn moved()"));
        assert!(
            destination_after.find("fn moved").unwrap()
                < destination_after.find("fn tail").unwrap()
        );

        let store = ledger::store_for(root.to_str().unwrap());
        let batches = ledger::read_ledger(&store).unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].nodes.len(), 2);
        let batch = batches[0].id;
        crate::govern::rollback(
            &json!({ "batch": batch, "rootSessionId": "root-session", "dryRun": false, "reason": "undo code move" }),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(source).unwrap(), source_before);
        assert_eq!(
            std::fs::read_to_string(destination).unwrap(),
            destination_before
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn sfc_symbol_copy_uses_original_unicode_spans_and_keeps_markup() {
        let _lock = ledger::test_lock();
        let root = temp_ws("code-copy-sfc-unicode");
        ledger::use_test_data_dir(&root.join("data"));
        let source = root.join("Page.vue");
        let destination = root.join("destination.ts");
        let source_text = "<template>中文🧭</template>\n<script lang=\"ts\">\nconst title = \"雪🧭\";\nexport function render() { return title; }\n</script>\n";
        let destination_text = "export function anchor() {}\n";
        std::fs::write(&source, source_text).unwrap();
        std::fs::write(&destination, destination_text).unwrap();
        let (value, _) = run(
            &root,
            json!({
                "action": "copy_code", "path": source, "destination": destination,
                "revision": sha256_hex(source_text.as_bytes()),
                "destinationRevision": sha256_hex(destination_text.as_bytes()),
                "sourceSymbol": "render", "afterSymbol": "anchor", "reason": "copy component helper"
            }),
        )
        .unwrap();
        assert_eq!(value["copied"], true);
        assert!(std::fs::read_to_string(&destination)
            .unwrap()
            .contains("export function anchor() {}\nexport function render() { return title; }"));
        assert_eq!(std::fs::read_to_string(&source).unwrap(), source_text);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn line_code_copy_reindents_and_records_only_the_new_destination() {
        let _lock = ledger::test_lock();
        let root = temp_ws("code-copy-lines");
        ledger::use_test_data_dir(&root.join("data"));
        let source = root.join("source.rs");
        let destination = root.join("destination.rs");
        let source_before = "fn inner() {\n    call();\n}\n";
        let destination_before = "fn host() {\n    first();\n    last();\n}\n";
        std::fs::write(&source, source_before).unwrap();
        std::fs::write(&destination, destination_before).unwrap();
        let (value, _) = run(
            &root,
            json!({
                "action": "copy_code", "path": source, "destination": destination,
                "revision": sha256_hex(source_before.as_bytes()),
                "destinationRevision": sha256_hex(destination_before.as_bytes()),
                "fromLines": "L1-3", "after": 1, "reason": "copy nested helper",
            }),
        )
        .unwrap();
        assert_eq!(value["copied"], true);
        let result = std::fs::read_to_string(&destination).unwrap();
        assert!(
            result.contains("    fn inner() {\n        call();\n    }"),
            "{result}"
        );
        assert_eq!(std::fs::read_to_string(&source).unwrap(), source_before);
        let history = ledger::read_ledger(&ledger::store_for(root.to_str().unwrap())).unwrap();
        assert_eq!(history[0].nodes.len(), 1);
        assert_eq!(history[0].nodes[0].op, "update");
        assert_eq!(history[0].nodes[0].file, "destination.rs");

        let stale = run(&root, json!({
            "action": "copy_code", "path": source, "destination": destination,
            "revision": sha256_hex(source_before.as_bytes()), "destinationRevision": sha256_hex(b"stale"),
            "fromLines": "L1-3", "after": 0, "reason": "stale destination",
        })).unwrap_err();
        assert_eq!(stale.code, "EREV");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ambiguous_source_symbols_and_stale_source_revisions_write_nothing() {
        let _lock = ledger::test_lock();
        let root = temp_ws("code-transfer-refusal");
        ledger::use_test_data_dir(&root.join("data"));
        let source = root.join("source.rs");
        let destination = root.join("destination.rs");
        let source_body = "fn duplicate() {}\nfn duplicate() {}\n";
        let destination_body = "fn target() {}\n";
        std::fs::write(&source, source_body).unwrap();
        std::fs::write(&destination, destination_body).unwrap();
        let base = json!({
            "action": "move_code", "path": source, "destination": destination,
            "revision": sha256_hex(source_body.as_bytes()),
            "destinationRevision": sha256_hex(destination_body.as_bytes()),
            "sourceSymbol": "duplicate", "afterSymbol": "target", "reason": "move duplicate",
        });
        let ambiguous = run(&root, base.clone()).unwrap_err();
        assert_eq!(ambiguous.code, "EPARAM");
        let mut stale = base;
        stale["revision"] = json!(sha256_hex(b"old"));
        assert_eq!(run(&root, stale).unwrap_err().code, "EREV");
        assert_eq!(std::fs::read_to_string(source).unwrap(), source_body);
        assert_eq!(
            std::fs::read_to_string(destination).unwrap(),
            destination_body
        );
        assert!(
            ledger::read_ledger(&ledger::store_for(root.to_str().unwrap()))
                .unwrap()
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
