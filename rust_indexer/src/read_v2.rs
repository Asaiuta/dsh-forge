//! Protocol v2 `read`: one window per call — single file, path#Symbol, or a
//! 1-20 selection batch with content-bound cursors (ported from
//! src/tools-read-file.ts + src/read-many.ts; the page is 64 KiB per spec §1,
//! raised from the old 50 KiB).
//!
//! Line numbers are absolute and the trailing empty segment of a text ending
//! in a newline counts as a line. The `N: ` prefix counts toward the window
//! budget because it really is in the output.

use crate::budget::{
    json_bytes, output_fragment, truncate_line, text_bytes, V2Error, READ_BATCH_BYTES,
    READ_MAX_LINES, READ_SOURCE_BYTES, READ_WINDOW_BYTES,
};
use crate::guard::sha256_hex;
use crate::lang;
use crate::collect::Collector;
use crate::symbol::Symbol;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// `<file>#<Symbol>` splits only when the head names a real file and the whole
/// string does not: `a#b.txt` is a legal filename.
pub fn split_target(raw: &str) -> (String, Option<String>) {
    let hash = match raw.rfind('#') {
        Some(h) if h > 0 && h < raw.len() - 1 => h,
        _ => return (raw.to_string(), None),
    };
    let whole = Path::new(raw);
    if whole.is_file() { return (raw.to_string(), None); }
    let head = &raw[..hash];
    if !Path::new(head).is_file() { return (raw.to_string(), None); }
    (head.to_string(), Some(raw[hash + 1..].to_string()))
}

/// BOM-stripped, LF-normalized text with a strict UTF-8 gate (`sourceRead`).
pub fn read_source(file: &str) -> Result<(String, String), V2Error> {
    let meta = std::fs::metadata(file).map_err(|e| V2Error::eio(format!("stat {file}: {e}"), "check the path exists; reads take absolute paths"))?;
    if !meta.is_file() {
        return Err(V2Error::eio(format!("not a file: {file}"), "pass a file path; directories are searched with forge_search"));
    }
    if meta.len() > READ_SOURCE_BYTES {
        return Err(V2Error::epage(
            format!("{file} exceeds the {}-byte read cap", READ_SOURCE_BYTES),
            "read it with offset/limit windows or use forge_search content mode",
        ));
    }
    let bytes = std::fs::read(file).map_err(|e| V2Error::eio(format!("read {file}: {e}"), "retry; if it persists the file may be locked"))?;
    if bytes.contains(&0) {
        return Err(V2Error::eparam(format!("{file} looks binary (NUL byte) — binary text is unsupported"), "use forge_search to locate text; binary files are refused"));
    }
    let text = String::from_utf8(bytes.clone())
        .map_err(|_| V2Error::eparam(format!("{file} is not valid UTF-8"), "text tools read UTF-8; convert or inspect the file with a binary-capable tool"))?;
    let text = normalize(&text);
    Ok((text, sha256_hex(&bytes)))
}

/// `normalizeText`: strip the BOM, normalize line endings to LF.
pub fn normalize(text: &str) -> String {
    let no_bom = text.strip_prefix('\u{feff}').unwrap_or(text);
    no_bom.replace("\r\n", "\n").replace('\r', "\n")
}

/// Exact-only symbol resolution (src/ast.ts findSymbol(query, exact=true)),
/// qualified matches preferred; sourceSymbol requires exactly one.
pub fn resolve_symbol_exact<'a>(symbols: &'a [Symbol], name: &str) -> Result<&'a Symbol, V2Error> {
    let dotted = name.trim().replace("::", ".");
    let mut qualified: Vec<&Symbol> = Vec::new();
    let mut all: Vec<&Symbol> = Vec::new();
    let mut stack: Vec<&Symbol> = symbols.iter().collect();
    while let Some(sym) = stack.pop() {
        stack.extend(sym.children.iter());
        let qn = sym.qualified_name.replace("::", ".");
        if qn == dotted || sym.name == dotted {
            all.push(sym);
            if qn == dotted { qualified.push(sym); }
        }
    }
    let found = if !qualified.is_empty() { qualified } else { all };
    match found.len() {
        0 => Err(V2Error::eparam(format!("symbol not found: {name}"), "read the whole file and copy the exact qualified name, or use forge_symbols")),
        1 => Ok(found[0]),
        n => Err(V2Error::eparam(
            format!("ambiguous symbol ({n} matches); use its qualified name and declaration line"),
            "prefix the name with its parent scope (a::b) to disambiguate",
        )),
    }
}

#[derive(Debug)]
pub struct Window {
    pub text: String,
    pub end_line: u64,
    /// The window ended on bytes, not on the requested line count.
    pub capped: bool,
}

/// One window of numbered lines. Budget counts UTF-8 rendered bytes including
/// the `N: ` prefix. The first line alone over budget is an EPAGE.
pub fn read_window(text: &str, range_start: u64, range_end: u64, from: u64, limit: u64) -> Result<Window, V2Error> {
    if range_end < range_start {
        return Err(V2Error::eparam("selection range is empty", "check startLine <= endLine"));
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let mut body: Vec<String> = Vec::new();
    let mut used = 0usize;
    let mut last_line = from.saturating_sub(1);
    let stop = range_end.min(from.saturating_add(limit.saturating_sub(1)));
    for line in from..=stop {
        let raw = lines.get((line - 1) as usize).copied().unwrap_or("");
        let rendered = format!("{}: {}", line, truncate_line(raw));
        let gap = usize::from(!body.is_empty());
        let size = text_bytes(&rendered) + gap;
        if used + size > READ_WINDOW_BYTES { break; }
        used += size;
        body.push(rendered);
        last_line = line;
    }
    if body.is_empty() {
        return Err(V2Error::epage(
            format!("line {from} alone exceeds the {READ_WINDOW_BYTES}-byte read window"),
            "read it with forge_search content mode or a narrower line range",
        ));
    }
    Ok(Window { text: body.join("\n"), end_line: last_line, capped: last_line < stop })
}

fn rel_path(root: Option<&str>, path: &str) -> String {
    let Some(root) = root else { return path.to_string() };
    let norm = path.replace('/', std::path::MAIN_SEPARATOR_STR);
    let root_norm = root.replace('/', std::path::MAIN_SEPARATOR_STR);
    let root_norm = root_norm.trim_end_matches(['/', '\\']);
    match norm.strip_prefix(&format!("{root_norm}")) {
        Some(rest) if rest.starts_with(['/', '\\']) || rest.is_empty() => {
            let rel = rest.trim_start_matches(['/', '\\']);
            if rel.is_empty() { path.to_string() } else { rel.to_string() }
        }
        _ => path.to_string(),
    }
}

/// Mode tag the caller's request resolves to.
#[derive(Debug)]
pub enum ReadMode {
    /// path (+offset/limit, optional symbol).
    Single { path: String, symbol: Option<String>, offset: Option<u64>, limit: Option<u64> },
    /// files:[{path, symbol?, startLine?, endLine?}] with an optional cursor.
    Many { files: Value, cursor: Option<String> },
}

/// Parse a read request into a mode (src/tools-read-file.ts hygiene: `files`
/// and `cursor` decide their own mode).
pub fn parse_request(req: &Value) -> Result<ReadMode, V2Error> {
    // `#` is the spec §2 alias field for the symbol selection (`"#":"Symbol"?`),
    // equivalent to an inline `path#Symbol`.
    let allowed = ["path", "symbol", "#", "offset", "limit", "files", "cursor", "root", "id", "method"];
    if let Some(object) = req.as_object() {
        let foreign: Vec<&String> = object.keys().filter(|k| !allowed.contains(&k.as_str())).collect();
        if let Some(key) = foreign.first() {
            return Err(V2Error::eparam(
                format!("parameter \"{key}\" is not used by read; pass path (+offset/limit), files, or cursor alone"),
                "re-send with only the read parameters",
            ));
        }
    }
    let cursor = req.get("cursor").and_then(Value::as_str).filter(|s| !s.is_empty());
    let files = req.get("files").filter(|f| f.as_array().map(|a| !a.is_empty()).unwrap_or(false));
    if let Some(cursor) = cursor {
        if files.is_some() {
            return Err(V2Error::eparam("continuation requires cursor alone", "drop files when resuming with cursor"));
        }
        return Ok(ReadMode::Many { files: Value::Null, cursor: Some(cursor.to_string()) });
    }
    if let Some(files) = files {
        return Ok(ReadMode::Many { files: files.clone(), cursor: None });
    }
    let raw = req.get("path").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if raw.is_empty() {
        return Err(V2Error::eparam("path or files is required", "pass path (+offset/limit), path#Symbol, or files:[{path,...}]"));
    }
    let (file, hash_symbol) = split_target(raw);
    let explicit = req.get("symbol").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let hash_field = req.get("#").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let symbol = explicit.or(hash_field).or(hash_symbol.as_deref()).map(String::from);
    let offset = req.get("offset").and_then(Value::as_u64);
    let limit = req.get("limit").and_then(Value::as_u64);
    Ok(ReadMode::Single { path: file, symbol, offset, limit })
}

fn read_item_value(base: Map<String, Value>) -> Value {
    Value::Object(base)
}

/// One window of a single file, plus the symbol range when one was selected.
pub fn read_one_file(file: &str, symbol: Option<&str>, offset: Option<u64>, limit: Option<u64>, root: Option<&str>) -> Result<(Value, String), V2Error> {
    let (text, revision) = read_source(file)?;
    let file_lines = text.split('\n').count() as u64;
    let mut range_start = 1u64;
    let mut range_end = file_lines;
    let mut symbol_name: Option<String> = None;
    if let Some(name) = symbol {
        if offset.is_some() || limit.is_some() {
            return Err(V2Error::eparam("symbol selects its own range; drop offset and limit", "re-send with symbol alone"));
        }
        let l = lang::detect_lang(file).ok_or_else(|| {
            V2Error::eparam(format!("unsupported language for symbol reading: {}", filename_of(file)), "read the whole file with offset/limit instead")
        })?;
        if !lang::supported(l) {
            return Err(V2Error::eparam(format!("unsupported language for symbol reading: {l}"), "read the whole file with offset/limit instead"));
        }
        let (symbols, partial) = Collector::extract(&text, l);
        if partial {
            return Err(V2Error::eparam("source has syntax errors; exact symbol selection refused", "fix or read the file with offset/limit"));
        }
        let resolved = resolve_symbol_exact(&symbols, name)?;
        range_start = resolved.comment_start_line.unwrap_or(resolved.start_line) as u64;
        range_end = (resolved.end_line as u64).min(file_lines);
        symbol_name = Some(resolved.qualified_name.clone());
    }
    let total = range_end - range_start + 1;
    let from = offset.unwrap_or(range_start);
    if from < range_start {
        return Err(V2Error::eparam(
            format!("offset must be an integer at least {range_start} for this selection"),
            format!("re-send with offset>={range_start}"),
        ));
    }
    let limit = limit.unwrap_or(READ_MAX_LINES);
    if limit < 1 {
        return Err(V2Error::eparam("limit must be a positive integer", "re-send with limit>=1"));
    }
    let shown_path = rel_path(root, file);
    // Past the last line is a finished read, not an error.
    if from > range_end {
        let rendered = format!(
            "<path>{shown_path}</path>\n<type>file</type>\n<content>\n(offset is past the last line; total {total} lines)\n</content>",
        );
        let value = json!({
            "items": [], "complete": true, "total": total, "snapshot": revision,
            "symbol": symbol_name,
        });
        return Ok((value, rendered));
    }
    let window = read_window(&text, range_start, range_end, from, limit)?;
    let complete = window.end_line >= range_end;
    let mut item = Map::new();
    item.insert("path".into(), json!(shown_path));
    item.insert("revision".into(), json!(revision));
    item.insert("startLine".into(), json!(from));
    item.insert("endLine".into(), json!(window.end_line));
    item.insert("total".into(), json!(total));
    item.insert("text".into(), json!(window.text));
    item.insert("complete".into(), json!(complete));
    if window.capped { item.insert("capped".into(), json!(true)); }
    if let Some(sym) = &symbol_name { item.insert("symbol".into(), json!(sym)); }

    let mut lines = vec![
        format!("<path>{shown_path}</path>"),
        "<type>file</type>".to_string(),
        "<content>".to_string(),
        window.text.clone(),
        String::new(),
    ];
    if window.capped {
        lines.push(format!("(Output capped. Showing lines {}-{}. Use offset={} to continue.)", from, window.end_line, window.end_line + 1));
    } else if !complete {
        lines.push(format!("(Showing lines {}-{} of {total}. Use offset={} to continue.)", from, window.end_line, window.end_line + 1));
    } else if let Some(sym) = &symbol_name {
        lines.push(format!("(Symbol {sym}: lines {}-{} of {total}.)", from, window.end_line));
    } else {
        lines.push(format!("(End of file - total {total} lines)"));
    }
    lines.push("</content>".to_string());
    let mut value = json!({ "items": [read_item_value(item)], "complete": complete, "total": total, "snapshot": revision, "symbol": symbol_name });
    // Page-level continuation: the old ff_read page carried nextOffset on an
    // incomplete page; the harness continues with it directly.
    if !complete {
        value.as_object_mut().unwrap().insert("nextOffset".into(), json!(window.end_line + 1));
    }
    Ok((value, lines.join("\n")))
}

fn filename_of(path: &str) -> String {
    Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_string())
}

// ---------------------------------------------------------------------------
// Batch reader
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Selection {
    pub path: String,
    pub symbol: Option<String>,
    pub start_line: Option<u64>,
    pub end_line: Option<u64>,
}

#[derive(Debug)]
pub struct BatchState {
    pub selections: Vec<Selection>,
    pub snapshot: String,
    pub index: usize,
    pub offset: usize,
}

/// Validate `files` into selections (src/read-many.ts selectionsOf).
pub fn selections_of(value: &Value) -> Result<Vec<Selection>, V2Error> {
    let arr = value.as_array().ok_or_else(|| V2Error::eparam("files must be an array of selections", "files:[{path,...}], 1-20 entries"))?;
    if arr.is_empty() || arr.len() > 20 {
        return Err(V2Error::eparam("files must contain 1-20 selections", "split the batch"));
    }
    let mut out = Vec::with_capacity(arr.len());
    for sel in arr {
        let obj = sel.as_object().ok_or_else(|| V2Error::eparam("each selection must be an object", "files:[{path,...}]"))?;
        let path = obj.get("path").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if path.is_empty() || path.len() > 2048 {
            return Err(V2Error::eparam("each selection needs a path (max 2048 characters)", "check the files list"));
        }
        for key in obj.keys() {
            if !["path", "symbol", "startLine", "endLine"].contains(&key.as_str()) {
                return Err(V2Error::eparam(format!("unknown selection field: {key}"), "selections take path, symbol, startLine, endLine"));
            }
        }
        let symbol = match obj.get("symbol") {
            Some(Value::String(s)) if !s.trim().is_empty() && s.len() <= 512 => Some(s.trim().to_string()),
            Some(Value::String(_)) => return Err(V2Error::eparam("invalid symbol", "symbol must be a nonempty exact qualified name (max 512 chars)")),
            Some(_) => return Err(V2Error::eparam("invalid symbol", "symbol must be a string")),
            None => None,
        };
        let mut lines = [None, None];
        for (i, key) in ["startLine", "endLine"].iter().enumerate() {
            if let Some(n) = obj.get(*key) {
                let n = n.as_u64().filter(|v| *v >= 1).ok_or_else(|| {
                    V2Error::eparam("line numbers must be positive integers", format!("check {key}"))
                })?;
                lines[i] = Some(n);
            }
        }
        let (start_line, end_line) = (lines[0], lines[1]);
        if symbol.is_some() && (start_line.is_some() || end_line.is_some()) {
            return Err(V2Error::eparam("symbol and line range are mutually exclusive", "drop one of them"));
        }
        if let (Some(s), Some(e)) = (start_line, end_line) {
            if e < s {
                return Err(V2Error::eparam("endLine precedes startLine", "swap or fix the range"));
            }
        }
        out.push(Selection { path: path.to_string(), symbol, start_line, end_line });
    }
    Ok(out)
}

/// One batch page over a shared 32 KiB budget (rendered + value combined).
/// `prior` continues a previous page; the source files are re-read and the
/// combined content hash must match — a changed source invalidates the cursor.
pub fn read_many(
    selections: &[Selection],
    prior: Option<&BatchState>,
    root: Option<&str>,
) -> Result<(Value, String, BatchState), V2Error> {
    let mut sources: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut bytes = 0usize;
    for sel in selections {
        if sources.contains_key(&sel.path) { continue; }
        let source = read_source(&sel.path)?;
        bytes += source.0.len();
        if bytes > 16 * 1024 * 1024 {
            return Err(V2Error::epage("batch exceeds 16 MiB input cap", "narrow selections"));
        }
        sources.insert(sel.path.clone(), source);
    }
    let identity: Vec<Value> = sources.iter().map(|(f, (_, rev))| json!([f, rev])).collect();
    let snapshot = sha256_hex(serde_json::to_string(&identity).unwrap().as_bytes());
    if let Some(prior) = prior {
        if prior.snapshot != snapshot {
            return Err(V2Error::ecursor(
                "read snapshot changed — SEARCH_STALE: a selection's content changed since the cursor was issued",
                "restart with files (no continuation was returned)",
            ));
        }
    }
    let (mut index, mut offset) = prior.map(|p| (p.index, p.offset)).unwrap_or((0, 0));
    let mut items: Vec<Value> = Vec::new();
    let mut rendered_parts: Vec<String> = Vec::new();
    let mut used = 0usize;
    let window_bytes = READ_BATCH_BYTES;
    while index < selections.len() && items.len() < 20 {
        let selection = &selections[index];
        let Some((text, revision)) = sources.get(&selection.path) else { break };
        let lines: Vec<&str> = text.split('\n').collect();
        let mut start_line = selection.start_line.unwrap_or(1);
        let mut end_line = (selection.end_line.unwrap_or(lines.len() as u64)).min(lines.len() as u64);
        if let Some(name) = &selection.symbol {
            let l = lang::detect_lang(&selection.path).ok_or_else(|| {
                V2Error::eparam(format!("unsupported language for symbol reading: {}", filename_of(&selection.path)), "use a line range instead")
            })?;
            if !lang::supported(l) {
                return Err(V2Error::eparam(format!("unsupported language for symbol reading: {l}"), "use a line range instead"));
            }
            let (symbols, partial) = Collector::extract(text, l);
            if partial {
                return Err(V2Error::eparam("source has syntax errors; exact symbol selection refused", "fix or read the file with a line range"));
            }
            let resolved = resolve_symbol_exact(&symbols, name)?;
            start_line = resolved.comment_start_line.unwrap_or(resolved.start_line) as u64;
            end_line = (resolved.end_line as u64).min(lines.len() as u64);
        }
        if start_line > lines.len() as u64 {
            return Err(V2Error::eparam(
                format!("startLine exceeds {}'s {} lines", selection.path, lines.len()),
                "check the selection range",
            ));
        }
        let selected: String = lines[(start_line - 1) as usize..end_line as usize].join("\n");
        let shown_path = rel_path(root, &selection.path);
        let base = json!({
            "index": index, "path": shown_path, "revision": revision,
            "startLine": start_line, "endLine": end_line,
            "offset": offset, "end": selected.chars().count(), "total": selected.chars().count(),
            "text": "", "complete": true,
        });
        let available = window_bytes.saturating_sub(used).saturating_sub(json_bytes(&base) + 32);
        if available < 16 {
            if items.is_empty() {
                return Err(V2Error::epage("selection identity exceeds output budget", "narrow files"));
            }
            break;
        }
        let (fragment, end) = output_fragment(&selected, offset, available)?;
        let complete = end == selected.chars().count();
        let item = json!({
            "index": index, "path": shown_path, "revision": revision,
            "startLine": start_line, "endLine": end_line,
            "offset": offset, "end": end, "total": selected.chars().count(),
            "text": fragment, "complete": complete,
        });
        used += json_bytes(&item) + 1;
        rendered_parts.push(format!(
            "{shown_path} L{start_line}-{end_line} [{}:{end}/{}]\n{fragment}",
            offset, selected.chars().count(),
        ));
        items.push(item);
        if !complete { offset = end; break; }
        index += 1;
        offset = 0;
    }
    let complete = index == selections.len();
    let state = BatchState { selections: selections.to_vec(), snapshot: snapshot.clone(), index, offset };
    let rendered = format!(
        "{}\n[{}; snapshot={snapshot}]",
        rendered_parts.join("\n"),
        if complete { "complete".to_string() } else { "incomplete".to_string() },
    );
    let value = json!({ "items": items, "complete": complete, "total": selections.len(), "snapshot": snapshot });
    // A `complete: false` page makes the caller (main) mint and store the
    // continuation cursor from the returned BatchState.
    Ok((value, rendered, state))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_file(tag: &str, body: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("dsh-read-{}-{tag}", std::process::id()));
        if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).unwrap(); }
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn split_target_splits_only_on_real_files() {
        let dir = std::env::temp_dir().join(format!("dsh-read-split-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.rs");
        std::fs::write(&file, "fn a() {}\n").unwrap();
        let p = file.to_string_lossy().into_owned();
        assert_eq!(split_target(&format!("{p}#main")), (p.clone(), Some("main".into())));
        assert_eq!(split_target(&p), (p.clone(), None));
        // A trailing `#` is not a split (the whole string does not name a file,
        // but neither does the head minus the delimiter being empty).
        assert_eq!(split_target(&format!("{p}#")), (format!("{p}#"), None));
        assert_eq!(split_target("no/such#thing"), ("no/such#thing".into(), None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_window_numbers_absolute_lines_and_reports_capped() {
        let text = (1..=30).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        // Window over lines 5.., 10 lines max but byte-capped to fewer.
        let w = read_window(&text, 1, 30, 5, 10).unwrap();
        assert!(w.text.starts_with("5: line 5"));
        assert!(w.text.contains("\n14: line 14"));
        assert!(!w.capped, "10 short lines fit the 64 KiB window");
        assert_eq!(w.end_line, 14);
        // Byte cap: 4000 long lines exceed 64 KiB after a few rows.
        let long = (1..=4000).map(|_| "x".repeat(100)).collect::<Vec<_>>().join("\n");
        let w = read_window(&long, 1, 4000, 1, 2000).unwrap();
        assert!(w.capped);
        assert!(w.end_line < 2000);
    }

    #[test]
    fn read_window_truncates_long_lines_with_the_exact_marker() {
        let long = "y".repeat(3000);
        let w = read_window(&long, 1, 1, 1, 5).unwrap();
        assert!(w.text.contains("... (line truncated to 2000 chars)"));
    }

    #[test]
    fn read_window_truncated_first_line_still_fits_the_budget() {
        // The per-line truncation happens before the budget check (the host's
        // own order), so even a pathological first line renders whole.
        let long = "z".repeat(READ_WINDOW_BYTES + 10);
        let w = read_window(&long, 1, 1, 1, 5).unwrap();
        assert!(w.text.contains("... (line truncated to 2000 chars)"));
        assert!(text_bytes(&w.text) <= READ_WINDOW_BYTES);
        // The EPAGE path stays reserved for a budget that cannot hold one
        // truncated row.
        assert_eq!(read_window(&long, 1, 1, 1, 5).unwrap().end_line, 1);
    }

    #[test]
    fn read_one_file_renders_tags_and_end_footer_verbatim() {
        let file = temp_file("golden", "alpha\nbeta\ngamma");
        let (value, rendered) = read_one_file(file.to_str().unwrap(), None, None, None, None).unwrap();
        assert_eq!(
            rendered,
            format!(
                "<path>{}</path>\n<type>file</type>\n<content>\n1: alpha\n2: beta\n3: gamma\n\n(End of file - total 3 lines)\n</content>",
                file.to_string_lossy()
            ),
        );
        let item = &value["items"][0];
        assert_eq!(item["total"], json!(3));
        assert_eq!(item["complete"], json!(true));
        assert_eq!(item["revision"].as_str().unwrap().len(), 64);
        assert_eq!(value["snapshot"], item["revision"]);
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn read_one_file_offset_continuation_footer() {
        let file = temp_file("offset", "a\nb\nc\nd\ne");
        let (value, rendered) = read_one_file(file.to_str().unwrap(), None, Some(2), Some(2), None).unwrap();
        assert!(rendered.contains("2: b\n3: c"), "{rendered}");
        assert!(rendered.contains("(Showing lines 2-3 of 5. Use offset=4 to continue.)"), "{rendered}");
        // S07: the page-level continuation the harness follows.
        assert_eq!(value["nextOffset"], json!(4), "{}", rendered);
        assert_eq!(value["complete"], json!(false));
        // A one-line file read with limit=1 completes: the end footer shows,
        // and a complete page carries no nextOffset.
        let one = temp_file("one", "solo");
        let (done_value, done) = read_one_file(one.to_str().unwrap(), None, None, Some(1), None).unwrap();
        assert!(done.contains("(End of file - total 1 lines)"), "{done}");
        assert!(done_value.get("nextOffset").is_none());
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(&one);
    }

    /// S08: `#` is the spec §2 alias field for a symbol selection.
    #[test]
    fn read_parses_hash_field_as_symbol() {
        let req = json!({ "path": "whatever.ts", "#": "target", "root": "ignored" });
        match parse_request(&req).unwrap() {
            ReadMode::Single { symbol, .. } => assert_eq!(symbol.as_deref(), Some("target")),
            other => panic!("expected single mode, got {other:?}"),
        }
        let req = json!({ "path": "whatever.ts#target" });
        match parse_request(&req).unwrap() {
            // No such file in cwd: the inline `#` must NOT split (a literal
            // name wins over a symbol guess).
            ReadMode::Single { path, symbol, .. } => {
                assert_eq!(symbol, None);
                assert_eq!(path, "whatever.ts#target");
            }
            other => panic!("expected single mode, got {other:?}"),
        }
        // Inline path#Symbol splits when the head names a real file, and the
        // explicit symbol field wins over the alias field.
        let dir = std::env::temp_dir().join(format!("dsh-read-hashparse-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("whatever.ts");
        std::fs::write(&file, "fn target() {}\n").unwrap();
        let req = json!({ "path": file.to_string_lossy() + "#target" });
        match parse_request(&req).unwrap() {
            ReadMode::Single { path, symbol, .. } => {
                assert_eq!(symbol.as_deref(), Some("target"));
                assert_eq!(path, file.to_string_lossy());
            }
            other => panic!("expected single mode, got {other:?}"),
        }
        let req = json!({ "path": file.to_string_lossy(), "symbol": "explicit" });
        match parse_request(&req).unwrap() {
            ReadMode::Single { symbol, .. } => assert_eq!(symbol.as_deref(), Some("explicit")),
            other => panic!("expected single mode, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_one_file_capped_footer_when_bytes_run_out() {
        let body: String = (0..3000).map(|i| format!("{i} {}", "x".repeat(80))).collect::<Vec<_>>().join("\n");
        let file = temp_file("capped", &body);
        let (value, rendered) = read_one_file(file.to_str().unwrap(), None, None, Some(2000), None).unwrap();
        assert_eq!(value["items"][0]["capped"], json!(true));
        let end = value["items"][0]["endLine"].as_u64().unwrap();
        assert!(rendered.contains(&format!("(Output capped. Showing lines 1-{end}. Use offset={} to continue.)", end + 1)), "{rendered}");
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn read_one_file_past_the_last_line_is_complete_not_an_error() {
        let file = temp_file("past", "a\nb");
        let (value, rendered) = read_one_file(file.to_str().unwrap(), None, Some(9), None, None).unwrap();
        assert_eq!(value["complete"], json!(true));
        assert!(rendered.contains("(offset is past the last line; total 2 lines)"));
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn read_one_file_symbol_uses_comment_range() {
        let dir = std::env::temp_dir().join(format!("dsh-read-sym-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sym.ts");
        std::fs::write(&file, "// leading doc\nfunction target() {\n  return 1;\n}\n\nfunction other() {}\n").unwrap();
        let (value, rendered) = read_one_file(file.to_str().unwrap(), Some("target"), None, None, None).unwrap();
        assert_eq!(value["items"][0]["total"], json!(4), "comment line included");
        assert_eq!(value["items"][0]["symbol"], json!("target"));
        assert!(rendered.contains("(Symbol target: lines 1-4 of 4.)"), "{rendered}");
        let err = read_one_file(file.to_str().unwrap(), Some("missing"), None, None, None).unwrap_err();
        assert_eq!(err.code, "EPARAM");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_one_file_rel_path_output_when_inside_root() {
        let dir = std::env::temp_dir().join(format!("dsh-read-root-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("in.rs");
        std::fs::write(&file, "x\n").unwrap();
        let (_, rendered) = read_one_file(file.to_str().unwrap(), None, None, None, Some(dir.to_str().unwrap())).unwrap();
        assert!(rendered.starts_with("<path>in.rs</path>"), "{rendered}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn selections_validate_ranges_and_fields() {
        let ok = json!([{ "path": "a.rs" }, { "path": "b.rs", "startLine": 2, "endLine": 4 }]);
        assert_eq!(selections_of(&ok).unwrap().len(), 2);
        let empty = json!([]);
        assert!(selections_of(&empty).is_err());
        let bad_range = json!([{ "path": "a.rs", "startLine": 5, "endLine": 2 }]);
        assert!(selections_of(&bad_range).is_err());
        let bad_field = json!([{ "path": "a.rs", "wat": 1 }]);
        assert!(selections_of(&bad_field).is_err());
        let both = json!([{ "path": "a.rs", "symbol": "x", "startLine": 1 }]);
        assert!(selections_of(&both).is_err());
    }

    #[test]
    fn read_many_batches_with_a_shared_budget_and_snapshot() {
        let dir = std::env::temp_dir().join(format!("dsh-read-many-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, "a1\na2\na3").unwrap();
        std::fs::write(&b, "b1\nb2").unwrap();
        let files = json!([
            { "path": a.to_string_lossy() },
            { "path": b.to_string_lossy() },
        ]);
        let selections = selections_of(&files).unwrap();
        let (value, rendered, state) = read_many(&selections, None, None).unwrap();
        assert_eq!(value["complete"], json!(true));
        assert_eq!(value["total"], json!(2));
        assert!(rendered.contains(&format!("{} L1-3 [0:8/8]\na1\na2\na3", a.to_string_lossy())), "{rendered}");
        assert!(rendered.contains("[complete; snapshot="), "{rendered}");
        assert_eq!(state.index, 2);
        // Line-range selection.
        let files = json!([{ "path": a.to_string_lossy(), "startLine": 2, "endLine": 3 }]);
        let (value, rendered, _) = read_many(&selections_of(&files).unwrap(), None, None).unwrap();
        assert!(rendered.contains("L2-3 [0:5/5]\na2\na3"), "{rendered}");
        assert_eq!(value["items"][0]["total"], json!(5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_many_paged_fragments_are_lossless() {
        let dir = std::env::temp_dir().join(format!("dsh-read-page-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.txt");
        std::fs::write(&big, "x".repeat(40_000) + "\ntail").unwrap();
        let files = json!([{ "path": big.to_string_lossy() }]);
        let selections = selections_of(&files).unwrap();
        let (value, rendered, state) = read_many(&selections, None, None).unwrap();
        assert_eq!(value["complete"], json!(false));
        let first = value["items"][0]["text"].as_str().unwrap();
        assert_eq!(first.chars().count(), value["items"][0]["end"].as_u64().unwrap() as usize);
        assert!(rendered.contains("[incomplete; snapshot="), "{rendered}");
        assert_eq!(state.offset, first.chars().count());
        // Continuation from the returned state carries the tail.
        let (value2, _, state2) = read_many(&selections, Some(&state), None).unwrap();
        assert_eq!(value2["complete"], json!(true));
        assert!(value2["items"][0]["text"].as_str().unwrap().ends_with("tail"));
        assert_eq!(state2.index, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_many_rejects_changed_snapshot_on_continuation() {
        let dir = std::env::temp_dir().join(format!("dsh-read-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("f.txt");
        std::fs::write(&f, "x".repeat(40_000) + "\ntail").unwrap();
        let files = json!([{ "path": f.to_string_lossy() }]);
        let selections = selections_of(&files).unwrap();
        let (_, _, state) = read_many(&selections, None, None).unwrap();
        std::fs::write(&f, "changed entirely").unwrap();
        let err = read_many(&selections, Some(&state), None).unwrap_err();
        assert_eq!(err.code, "ECURSOR");
        assert!(err.message.contains("SEARCH_STALE"), "{}", err.message);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---------------------------------------------------------------------------
// Protocol entry point
// ---------------------------------------------------------------------------

use crate::v2::CursorStore;

/// Protocol v2 `read`: single-file windows and cursor-paged batch selections.
pub fn read(req: &Value, cursors: &mut CursorStore) -> Result<(Value, String), V2Error> {
    let root = req.get("root").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    match parse_request(req)? {
        ReadMode::Single { path, symbol, offset, limit } => {
            let (mut value, rendered) = read_one_file(&path, symbol.as_deref(), offset, limit, root)?;
            if let Some(obj) = value.as_object_mut() {
                if obj.get("symbol").map(Value::is_null).unwrap_or(false) {
                    obj.remove("symbol");
                }
            }
            Ok((value, rendered))
        }
        ReadMode::Many { files, cursor } => {
            let (prior, prior_id): (Option<BatchState>, Option<String>) = match &cursor {
                Some(id) => {
                    let payload = cursors.peek(id, "read")?;
                    let state = BatchState::from_json(&payload).ok_or_else(|| {
                        V2Error::ecursor("read cursor payload is unreadable — SEARCH_STALE: restart with files", "re-run the original batch read")
                    })?;
                    (Some(state), Some(id.clone()))
                }
                None => (None, None),
            };
            let selections = match &prior {
                Some(state) => state.selections.clone(),
                None => selections_of(&files)?,
            };
            let (mut value, rendered, state) = read_many(&selections, prior.as_ref(), root)?;
            if let (Some(_id), false) = (&prior_id, value["complete"].as_bool().unwrap_or(true)) {
                // Store the continuation state and mint the next cursor.
                let next = cursors.put("read".to_string(), state.to_json());
                value.as_object_mut().unwrap().insert("nextCursor".into(), json!(next));
                // The rendered line shows the continuation as the batch reader does.
                let rendered = rendered.replace("[incomplete; snapshot=", &format!("[incomplete; cursor={next}; snapshot="));
                return Ok((value, rendered));
            }
            if let Some(id) = &prior_id {
                if value["complete"].as_bool().unwrap_or(true) {
                    cursors.take(id, "read")?; // consumed
                }
            }
            Ok((value, rendered))
        }
    }
}

impl BatchState {
    fn to_json(&self) -> Value {
        json!({
            "selections": self.selections.iter().map(|s| json!({
                "path": s.path, "symbol": s.symbol, "startLine": s.start_line, "endLine": s.end_line,
            })).collect::<Vec<_>>(),
            "snapshot": self.snapshot,
            "index": self.index,
            "offset": self.offset,
        })
    }
    fn from_json(value: &Value) -> Option<BatchState> {
        let selections: Vec<Selection> = value["selections"]
            .as_array()?
            .iter()
            .map(|s| {
                Some(Selection {
                    path: s["path"].as_str()?.to_string(),
                    symbol: s["symbol"].as_str().map(String::from),
                    start_line: s["startLine"].as_u64(),
                    end_line: s["endLine"].as_u64(),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(BatchState {
            selections,
            snapshot: value["snapshot"].as_str()?.to_string(),
            index: value["index"].as_u64()? as usize,
            offset: value["offset"].as_u64()? as usize,
        })
    }
}
