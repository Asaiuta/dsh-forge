//! Protocol v2 symbols: exact definitions and explicitly lexical reference candidates.
//! Pages retain the initial scan's rows and revisions; restart after source changes.

use crate::budget::{clip_line, json_bytes, V2Error, CURSOR_TOTAL_BYTES, PAGE_BYTES};
use crate::collect::Collector;
use crate::guard::sha256_hex;
use crate::lang;
use crate::read_v2::read_source;
use crate::symbol::Symbol;
use crate::v2::CursorStore;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn string_arg<'a>(req: &'a Value, name: &str) -> Result<Option<&'a str>, V2Error> {
    match req.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(Some(value.trim())),
        _ => Err(V2Error::eparam(format!("{name} must be a nonempty string"), "omit unused fields")),
    }
}

fn display_path(root: &Path, file: &Path) -> String {
    file.strip_prefix(root).unwrap_or(file).to_string_lossy().replace('\\', "/")
}

fn definition_rows(symbols: &[Symbol], query: Option<&str>, file: &str, revision: &str, lines: &[&str], depth: usize, rows: &mut Vec<Value>) {
    for symbol in symbols {
        let qualified = symbol.qualified_name.replace("::", ".");
        if query.is_none_or(|name| name == symbol.name || name == qualified) {
            rows.push(json!({
                "path": file, "name": symbol.name, "qualifiedName": symbol.qualified_name,
                "kind": symbol.kind, "startLine": symbol.start_line, "endLine": symbol.end_line,
                "commentStartLine": symbol.comment_start_line, "depth": depth,
                "signature": clip_line(lines.get(symbol.start_line.saturating_sub(1) as usize).copied().unwrap_or("")),
                "revision": revision, "evidence": "definition",
            }));
        }
        definition_rows(&symbol.children, query, file, revision, lines, depth + 1, rows);
    }
}

fn identifier_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$' || ('\u{0300}'..='\u{036f}').contains(&c)
}

fn lexical_rows(text: &str, needle: &str, file: &str, revision: &str, rows: &mut Vec<Value>) -> Result<(), V2Error> {
    let mut bytes = 0;
    for (line_index, line) in text.split('\n').enumerate() {
        for (start, _) in line.match_indices(needle) {
            let end = start + needle.len();
            if line[..start].chars().next_back().is_some_and(identifier_char)
                || line[end..].chars().next().is_some_and(identifier_char) { continue; }
            let column = line[..start].chars().count();
            let snippet_start = column.saturating_sub(80);
            let snippet: String = line.chars().skip(snippet_start).take(300).collect();
            let row = json!({
                "path": file, "startLine": line_index + 1, "endLine": line_index + 1,
                "column": column + 1, "text": snippet, "revision": revision,
                "evidence": "lexical_candidate", "matchedName": needle,
            });
            bytes += json_bytes(&row);
            if bytes > CURSOR_TOTAL_BYTES { return Err(result_too_large()); }
            rows.push(row);
        }
    }
    Ok(())
}

fn result_too_large() -> V2Error {
    V2Error::epage("symbol results exceed the cursor buffer", "narrow path or use an exact qualified symbol")
}

fn row_text(row: &Value) -> String {
    if row["evidence"] == "lexical_candidate" {
        format!("{}:{}:{} [lexical candidate] {}", row["path"].as_str().unwrap_or(""), row["startLine"], row["column"], row["text"].as_str().unwrap_or(""))
    } else {
        format!("{}:{}-{} {} {}", row["path"].as_str().unwrap_or(""), row["startLine"], row["endLine"], row["kind"].as_str().unwrap_or(""), row["qualifiedName"].as_str().unwrap_or(""))
    }
}

fn render(rows: &[Value], total: usize, notes: &[Value], next: Option<&str>) -> String {
    let mut lines: Vec<String> = rows.iter().map(row_text).collect();
    lines.extend(notes.iter().filter_map(Value::as_str).map(|note| format!("[{note}]")));
    lines.push(match next {
        Some(cursor) => format!("[{} row(s) on this page; {total} total; incomplete; cursor={cursor}; keep query arguments unchanged]", rows.len()),
        None => format!("[{} row(s) on this page; {total} total; complete]", rows.len()),
    });
    lines.join("\n")
}

fn page(rows: Vec<Value>, total: usize, notes: Vec<Value>, key: String, cursors: &mut CursorStore) -> Result<(Value, String), V2Error> {
    // Reserve the largest decimal u64 cursor before selecting rows so the final
    // receipt, its JSON escaping and the actual cursor all fit the same budget.
    let placeholder = "forge_c18446744073709551615";
    let fits = |count: usize| {
        let next = (count < rows.len()).then_some(placeholder);
        let mut value = json!({ "items": &rows[..count], "total": total, "notes": notes });
        if let Some(cursor) = next { value["nextCursor"] = json!(cursor); }
        json_bytes(&value) + render(&rows[..count], total, &notes, next).len() <= PAGE_BYTES
    };
    let (mut low, mut high) = (0, rows.len());
    while low < high {
        let middle = (low + high).div_ceil(2);
        if fits(middle) { low = middle; } else { high = middle - 1; }
    }
    if !fits(low) || (low == 0 && !rows.is_empty()) {
        return Err(V2Error::epage("one symbol row exceeds the 32 KiB output budget", "narrow the symbol query or inspect the source with forge_read"));
    }
    let next = if low < rows.len() {
        Some(cursors.put(key, json!({ "items": &rows[low..], "total": total, "notes": notes }))?)
    } else { None };
    let rendered = render(&rows[..low], total, &notes, next.as_deref());
    let mut value = json!({ "items": &rows[..low], "total": total, "notes": notes });
    if let Some(cursor) = next { value["nextCursor"] = json!(cursor); }
    Ok((value, rendered))
}

/// `outline` reads one source file; definitions/references scan a file or scope.
/// References are token-boundary text matches, including declarations, comments
/// and strings. They do not resolve bindings, aliases, dispatch or call graphs.
pub fn symbols(req: &Value, cursors: &mut CursorStore) -> Result<(Value, String), V2Error> {
    let object = req.as_object().ok_or_else(|| V2Error::eparam("symbols request must be an object", "pass view and path/symbol"))?;
    for key in object.keys() {
        if !["id", "method", "v", "root", "view", "path", "symbol", "cursor"].contains(&key.as_str()) {
            return Err(V2Error::eparam(format!("unknown symbols field: {key}"), "symbols takes view, path, symbol and cursor"));
        }
    }
    let view = string_arg(req, "view")?.unwrap_or("");
    if !["outline", "definitions", "references"].contains(&view) {
        return Err(V2Error::eparam("view must be outline, definitions or references", "pick one symbol view"));
    }
    let root_arg = string_arg(req, "root")?.ok_or_else(|| V2Error::eparam("root is required", "pass the workspace root"))?;
    let root = PathBuf::from(root_arg);
    if !root.is_absolute() { return Err(V2Error::eparam("root must be absolute", "pass the resolved workspace root")); }
    let path_arg = string_arg(req, "path")?;
    let query = string_arg(req, "symbol")?;
    if view == "outline" && (path_arg.is_none() || query.is_some()) {
        return Err(V2Error::eparam("outline requires path and takes no symbol", "use path for one source file"));
    }
    if view != "outline" && query.is_none() {
        return Err(V2Error::eparam("definitions/references require symbol", "pass an exact name or qualified name"));
    }
    if query.is_some_and(|name| name.len() > 512) {
        return Err(V2Error::eparam("symbol exceeds 512 bytes", "pass a shorter exact name"));
    }
    let key = format!("symbols:{}", sha256_hex(json!([root_arg, view, path_arg, query]).to_string().as_bytes()));
    if let Some(cursor) = string_arg(req, "cursor")? {
        let payload = cursors.take(cursor, &key)?;
        let rows = payload["items"].as_array().cloned().ok_or_else(|| V2Error::ecursor("invalid symbols cursor", "restart the query"))?;
        let notes = payload["notes"].as_array().cloned().unwrap_or_default();
        return page(rows, payload["total"].as_u64().unwrap_or(0) as usize, notes, key, cursors);
    }
    let scope = path_arg.map(|p| root.join(p)).unwrap_or_else(|| root.clone());
    if !scope.exists() { return Err(V2Error::eio(format!("scope not found: {}", scope.display()), "check path or use forge_search")); }
    if view == "outline" && !scope.is_file() { return Err(V2Error::eparam("outline requires a regular source file", "definitions/references accept a directory")); }
    let mut files = if scope.is_file() { vec![scope.to_string_lossy().into_owned()] } else { crate::walk_code_files(&scope.to_string_lossy()) };
    files.sort(); files.dedup();
    let normalized_query = query.map(|name| name.replace("::", "."));
    let needle = normalized_query.as_deref().unwrap_or("").rsplit('.').next().unwrap_or("");
    if view == "references" && (needle.is_empty() || !needle.chars().all(identifier_char)) {
        return Err(V2Error::eparam("references needs an identifier or qualified identifier", "pass the symbol name without a call or signature"));
    }
    let mut rows = Vec::new();
    let (mut scanned, mut skipped, mut partial) = (0, 0, 0);
    let mut bytes = 0;
    for file in files {
        let Some(language) = lang::detect_lang(&file).filter(|language| lang::supported(language)) else {
            if scope.is_file() { return Err(V2Error::eparam("unsupported source language", "use forge_read or forge_search for this file")); }
            continue;
        };
        let (text, revision) = match read_source(&file) {
            Ok(source) => source,
            Err(error) if scope.is_file() => return Err(error),
            Err(_) => { skipped += 1; continue; }
        };
        scanned += 1;
        let shown = display_path(&root, Path::new(&file));
        let previous = rows.len();
        if view == "references" {
            lexical_rows(&text, needle, &shown, &revision, &mut rows)?;
        } else {
            let (symbols, is_partial) = Collector::extract(&text, language);
            partial += usize::from(is_partial);
            let lines: Vec<&str> = text.split('\n').collect();
            definition_rows(&symbols, normalized_query.as_deref(), &shown, &revision, &lines, 0, &mut rows);
        }
        bytes += rows[previous..].iter().map(json_bytes).sum::<usize>();
        if bytes > CURSOR_TOTAL_BYTES { return Err(result_too_large()); }
    }
    let mut notes = vec![json!(format!("{scanned} supported source file(s) scanned; pages retain this scan and its revisions; restart after edits"))];
    if skipped > 0 { notes.push(json!(format!("{skipped} source file(s) skipped because they were unreadable, binary, non-UTF-8 or above the read cap; results are incomplete"))); }
    if partial > 0 { notes.push(json!(format!("{partial} source file(s) had parse errors; definitions may be incomplete"))); }
    if view == "references" { notes.push(json!(format!("lexical candidates for {needle:?}; includes declarations, comments and strings; bindings and aliases are not resolved"))); }
    let total = rows.len();
    page(rows, total, notes, key, cursors)
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Workspace(PathBuf);
    impl Workspace {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("forge-symbols-{}", crate::ledger::ticket_counter()));
            std::fs::create_dir_all(&root).unwrap(); Self(root)
        }
        fn request(&self, body: Value) -> Value { let mut request = body; request["root"] = json!(self.0); request }
    }
    impl Drop for Workspace { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

    #[test]
    fn outline_and_exact_qualified_definitions_share_collector() {
        let ws = Workspace::new();
        std::fs::write(ws.0.join("a.py"), "class Worker:\n    def run(self):\n        pass\n\ndef rerun():\n    pass\n").unwrap();
        let mut cursors = CursorStore::default();
        let (outline, _) = symbols(&ws.request(json!({"view":"outline","path":"a.py"})), &mut cursors).unwrap();
        assert!(outline["items"].as_array().unwrap().iter().any(|row| row["name"] == "run" && row["depth"] == 1));
        let (definitions, _) = symbols(&ws.request(json!({"view":"definitions","symbol":"Worker::run"})), &mut cursors).unwrap();
        assert_eq!(definitions["total"], 1);
        assert_eq!(definitions["items"][0]["startLine"], 2);
        let (simple, _) = symbols(&ws.request(json!({"view":"definitions","symbol":"run"})), &mut cursors).unwrap();
        assert_eq!(simple["total"], 1);
    }

    #[test]
    fn references_are_lexical_and_respect_identifier_boundaries() {
        let ws = Workspace::new();
        std::fs::write(ws.0.join("a.ts"), "function target() {}\ntarget(); target_more();\n// target\nconst s = 'target';\n").unwrap();
        let (value, rendered) = symbols(&ws.request(json!({"view":"references","symbol":"scope.target"})), &mut CursorStore::default()).unwrap();
        assert_eq!(value["total"], 4);
        assert!(value["items"].as_array().unwrap().iter().all(|row| row["evidence"] == "lexical_candidate"));
        assert!(rendered.contains("comments and strings"));
    }

    #[test]
    fn pages_are_bounded_complete_and_query_bound() {
        let ws = Workspace::new();
        let body: String = (0..600).map(|i| format!("def symbol_{i}():\n    pass\n")).collect();
        std::fs::write(ws.0.join("large.py"), body).unwrap();
        let mut request = ws.request(json!({"view":"outline","path":"large.py"}));
        let mut cursors = CursorStore::default();
        let mut names = std::collections::HashSet::new();
        let mut page_count = 0;
        loop {
            let (value, rendered) = symbols(&request, &mut cursors).unwrap();
            assert!(json_bytes(&value) + rendered.len() <= PAGE_BYTES);
            assert_eq!(value["total"], 600);
            for row in value["items"].as_array().unwrap() { assert!(names.insert(row["name"].as_str().unwrap().to_string())); }
            page_count += 1;
            if let Some(cursor) = value["nextCursor"].as_str() {
                let wrong = ws.request(json!({"view":"outline","path":"other.py","cursor":cursor}));
                assert_eq!(symbols(&wrong, &mut cursors).unwrap_err().code, "ECURSOR");
                request["cursor"] = json!(cursor);
            } else { break; }
        }
        assert!(page_count > 1);
        assert_eq!(names.len(), 600);
    }

    #[test]
    fn oversized_single_row_returns_recoverable_error() {
        let row = json!({"path":"x.py","name":"x","qualifiedName":"x".repeat(PAGE_BYTES),"evidence":"definition"});
        let result = page(vec![row], 1, vec![], "test".into(), &mut CursorStore::default());
        assert_eq!(result.unwrap_err().code, "EPAGE");
    }
}
