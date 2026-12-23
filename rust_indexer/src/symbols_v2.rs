//! Protocol v2 symbols: definitions, syntax evidence and bounded reference candidates.
//! Pages retain the initial scan's rows and revisions; restart after source changes.

use crate::budget::{clip_line, json_bytes, V2Error, CURSOR_TOTAL_BYTES, PAGE_BYTES};
use crate::guard::sha256_hex;
use crate::lang;
use crate::symbol::Symbol;
use crate::v2::CursorStore;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn string_arg<'a>(req: &'a Value, name: &str) -> Result<Option<&'a str>, V2Error> {
    match req.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(Some(value.trim())),
        _ => Err(V2Error::eparam(
            format!("{name} must be a nonempty string"),
            "omit unused fields",
        )),
    }
}

fn display_path(root: &Path, file: &Path) -> String {
    file.strip_prefix(root)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/")
}

fn definition_rows(
    symbols: &[Symbol],
    query: Option<&str>,
    mode: &str,
    file: &str,
    revision: &str,
    lines: &[&str],
    depth: usize,
    summary: bool,
    rows: &mut Vec<Value>,
) {
    for symbol in symbols {
        let qualified = symbol.qualified_name.replace("::", ".");
        let score = query.map(|name| {
            if mode == "fuzzy" {
                fuzzy_symbol_score(name, &symbol.name).max(fuzzy_symbol_score(name, &qualified))
            } else if name == symbol.name || name == qualified {
                Some(1_000)
            } else {
                None
            }
        });
        // Skip ordinary JS fields and object-literal pairs before allocating
        // rows or cursor pages. Still descend into callable children.
        let hidden = summary && (symbol.kind == "field"
            || (symbol.kind == "object" && symbol.list_member == Some(true)));
        if !hidden && (query.is_none() || score.is_some_and(|score| score.is_some())) {
            let mut row = json!({
                "path": file, "name": symbol.name, "qualifiedName": symbol.qualified_name,
                "kind": symbol.kind, "startLine": symbol.start_line, "endLine": symbol.end_line,
                "commentStartLine": symbol.comment_start_line, "depth": depth,
                "signature": clip_line(lines.get(symbol.start_line.saturating_sub(1) as usize).copied().unwrap_or("")),
                "revision": revision, "evidence": "definition",
            });
            if mode == "fuzzy" {
                row["matchScore"] = json!(score.flatten().unwrap_or(0));
            }
            rows.push(row);
        }
        definition_rows(
            &symbol.children,
            query,
            mode,
            file,
            revision,
            lines,
            depth + 1,
            summary,
            rows,
        );
    }
}

fn normalize_symbol_match(value: &str) -> Vec<char> {
    value
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Exact, prefix, substring, then ordered-subsequence matching. The score is
/// deterministic and used only for candidate ordering, never as proof of
/// symbol identity.
fn fuzzy_symbol_score(query: &str, candidate: &str) -> Option<u32> {
    let query = normalize_symbol_match(query);
    let candidate = normalize_symbol_match(candidate);
    if query.is_empty() || candidate.is_empty() {
        return None;
    }
    if query == candidate {
        return Some(1_000);
    }
    if candidate.starts_with(&query) {
        return Some(900 + (100 * query.len() / candidate.len()) as u32);
    }
    if candidate.windows(query.len()).any(|window| window == query) {
        return Some(800 + (100 * query.len() / candidate.len()) as u32);
    }
    let mut cursor = 0usize;
    let mut first = None;
    let mut last = 0usize;
    for wanted in &query {
        let relative = candidate[cursor..].iter().position(|ch| ch == wanted)?;
        let found = cursor + relative;
        first.get_or_insert(found);
        last = found;
        cursor = found + 1;
    }
    let span = last.saturating_sub(first.unwrap_or(last)) + 1;
    let gaps = span.saturating_sub(query.len());
    Some(600u32.saturating_sub((gaps.min(599)) as u32))
}

fn identifier_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$' || ('\u{0300}'..='\u{036f}').contains(&c)
}

fn result_too_large() -> V2Error {
    V2Error::epage(
        "symbol results exceed the cursor buffer",
        "narrow path or use an exact qualified symbol",
    )
}

fn row_text(row: &Value) -> String {
    if row["matchedName"].is_string() {
        format!(
            "{}:{}:{} [{} {}] {}",
            row["path"].as_str().unwrap_or(""),
            row["startLine"],
            row["column"],
            row["kind"].as_str().unwrap_or(""),row["confidence"].as_str().unwrap_or(""),
            row["text"].as_str().unwrap_or("")
        )
    } else {
        format!(
            "{}:{}-{} {} {}",
            row["path"].as_str().unwrap_or(""),
            row["startLine"],
            row["endLine"],
            row["kind"].as_str().unwrap_or(""),
            row["qualifiedName"].as_str().unwrap_or("")
        )
    }
}

fn render(rows: &[Value], total: usize, notes: &[Value], next: Option<&str>) -> String {
    let mut lines: Vec<String> = rows.iter().map(row_text).collect();
    lines.extend(
        notes
            .iter()
            .filter_map(Value::as_str)
            .map(|note| format!("[{note}]")),
    );
    lines.push(match next {
        Some(cursor) => format!("[{} row(s) on this page; {total} total; incomplete; cursor={cursor}; keep query arguments unchanged]", rows.len()),
        None => format!("[{} row(s) on this page; {total} total; last page]", rows.len()),
    });
    lines.join("\n")
}

fn page(
    rows: Vec<Value>,
    total: usize,
    notes: Vec<Value>,
    coverage:Value,
    key: String,
    cursors: &mut CursorStore,
) -> Result<(Value, String), V2Error> {
    // Reserve the largest decimal u64 cursor before selecting rows so the final
    // receipt, its JSON escaping and the actual cursor all fit the same budget.
    let placeholder = "forge_c18446744073709551615";
    let scan_complete=coverage["scanComplete"].as_bool().unwrap_or(false);
    let page_value=|items:&[Value],last:bool| {
        let mut value=json!({"items":items,"total":total,"notes":notes,"coverage":coverage,"scanComplete":scan_complete,
            "complete":scan_complete && last,"pageComplete":last});
        if coverage["view"]=="references" || coverage["heuristic"]==true {value["semanticComplete"]=json!(false);}
        value
    };
    let fits = |count: usize| {
        let next = (count < rows.len()).then_some(placeholder);
        let mut value=page_value(&rows[..count],next.is_none());
        if let Some(cursor) = next {
            value["nextCursor"] = json!(cursor);
        }
        json_bytes(&value) + render(&rows[..count], total, &notes, next).len() <= PAGE_BYTES
    };
    let (mut low, mut high) = (0, rows.len().min(PAGE_BYTES/64));
    while low < high {
        let middle = (low + high).div_ceil(2);
        if fits(middle) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    if !fits(low) || (low == 0 && !rows.is_empty()) {
        return Err(V2Error::epage(
            "one symbol row exceeds the 32 KiB output budget",
            "narrow the symbol query or inspect the source with forge_query read",
        ));
    }
    let next = if low < rows.len() {
        Some(cursors.put(
            key,
            json!({ "items": &rows[low..], "total": total, "notes": notes,"coverage":coverage }),
        )?)
    } else {
        None
    };
    let rendered = render(&rows[..low], total, &notes, next.as_deref());
    let mut value=page_value(&rows[..low],next.is_none());
    if let Some(cursor) = next {
        value["nextCursor"] = json!(cursor);
    }
    Ok((value, rendered))
}

/// `outline` reads one source file; definitions/references scan a file or scope.
/// References include declarations and static dispatch keys. Alias evidence
/// is scoped, and never a claim that runtime dispatch is fully resolved.
pub fn symbols(req: &Value, cursors: &mut CursorStore) -> Result<(Value, String), V2Error> {
    let object = req.as_object().ok_or_else(|| {
        V2Error::eparam(
            "symbols request must be an object",
            "pass view and path/symbol",
        )
    })?;
    for key in object.keys() {
        if ![
            "id", "method", "v", "root", "view", "path", "symbol", "mode", "cursor", "targetFile", "detail",
        ]
        .contains(&key.as_str())
        {
            return Err(V2Error::eparam(
                format!("unknown symbols field: {key}"),
                "symbols takes view, path, symbol and cursor",
            ));
        }
    }
    let view = string_arg(req, "view")?.unwrap_or("");
    if !["outline", "definitions", "references"].contains(&view) {
        return Err(V2Error::eparam(
            "view must be outline, definitions or references",
            "pick one symbol view",
        ));
    }
    let detail = string_arg(req, "detail")?;
    if detail.is_some() && (view != "outline" || !matches!(detail, Some("summary" | "full"))) {
        return Err(V2Error::eparam("detail is only valid for outline", "choose summary or full"));
    }
    let summary = view == "outline" && detail != Some("full");
    let mode = string_arg(req, "mode")?.unwrap_or("exact");
    if !["exact", "fuzzy"].contains(&mode) {
        return Err(V2Error::eparam(
            "mode must be exact or fuzzy",
            "use exact for identity lookup or fuzzy for ranked candidates",
        ));
    }
    if mode == "fuzzy" && view != "definitions" {
        return Err(V2Error::eparam(
            "fuzzy mode applies only to definitions",
            r#"use symbols("render", view="definitions", mode="fuzzy") or omit mode"#,
        ));
    }
    let root_arg = string_arg(req, "root")?
        .ok_or_else(|| V2Error::eparam("root is required", "pass the workspace root"))?;
    let root = PathBuf::from(root_arg);
    if !root.is_absolute() {
        return Err(V2Error::eparam(
            "root must be absolute",
            "pass the resolved workspace root",
        ));
    }
    let path_arg = string_arg(req, "path")?;
    let query = string_arg(req, "symbol")?;
    let target_file=string_arg(req,"targetFile")?;
    let binding_name=query.map(|symbol|symbol.split(&['.',':'][..]).next().unwrap_or(symbol)).unwrap_or("");

    if target_file.is_some() && view!="references" {
        return Err(V2Error::eparam("targetFile is only valid for references","choose references"));
    }
    if view == "outline" && (path_arg.is_none() || query.is_some()) {
        return Err(V2Error::eparam(
            "outline requires path and takes no symbol",
            "use path for one source file",
        ));
    }
    if view != "outline" && query.is_none() {
        return Err(V2Error::eparam(
            "definitions/references require symbol",
            "pass an exact name or qualified name",
        ));
    }
    if query.is_some_and(|name| name.len() > 512) {
        return Err(V2Error::eparam(
            "symbol exceeds 512 bytes",
            "pass a shorter exact name",
        ));
    }
    let key = format!(
        "symbols:{}",
        sha256_hex(
            json!([root_arg, view, path_arg, query, mode,target_file,summary])
                .to_string()
                .as_bytes()
        )
    );
    if let Some(cursor) = string_arg(req, "cursor")? {
        let payload = cursors.take(cursor, &key)?;
        let rows = payload["items"]
            .as_array()
            .cloned()
            .ok_or_else(|| V2Error::ecursor("invalid symbols cursor", "restart the query"))?;
        let notes = payload["notes"].as_array().cloned().unwrap_or_default();
        return page(
            rows,
            payload["total"].as_u64().unwrap_or(0) as usize,
            notes,
            payload["coverage"].clone(),
            key,
            cursors,
        );
    }
    let scope = path_arg
        .map(|p| crate::query_contract::workspace_scope(&root, p))
        .transpose()?
        .unwrap_or_else(|| root.clone());
    if !scope.exists() {
        return Err(V2Error::eio(
            format!("scope not found: {}", scope.display()),
            r#"check the path with files("src/*.ts")"#,
        ));
    }
    if view == "outline" && !scope.is_file() {
        return Err(V2Error::eparam(
            "outline requires a regular source file",
            "definitions/references accept a directory",
        ));
    }
    let root=root.canonicalize()?;
    let scope=scope.canonicalize()?;
    let target=target_file.map(|file|crate::static_query::canonical_file_for_query(&root,file)).transpose()?;
    let (mut files,walk_errors,walk_truncated)=if scope.is_file() {
        (vec![scope.to_string_lossy().into_owned()],0,false)
    } else { crate::walk_code_files_with_errors(&scope.to_string_lossy()) };
    files.sort();
    files.dedup();
    let normalized_query = query.map(|name| name.replace("::", "."));
    let needle = normalized_query
        .as_deref()
        .unwrap_or("")
        .rsplit('.')
        .next()
        .unwrap_or("");
    if view == "references" && (needle.is_empty() || !needle.chars().all(identifier_char)) {
        return Err(V2Error::eparam(
            "references needs an identifier or qualified identifier",
            "pass the symbol name without a call or signature",
        ));
    }
    let mut rows = Vec::new();
    let (mut scanned, mut skipped, mut partial) = (0, 0, 0);
    let mut heuristic = false;
    let mut bytes = 0;
    let mut syntax_limited=0usize;
    let mut resolver=crate::bindings::Resolver::new(&root,target,&files);
    let mut cache=(view!="references").then(||crate::semantic_index::Batch::new(&root));
    for file in files {
        let shown = display_path(&root, Path::new(&file));
        let previous = rows.len();
        let Some(language) = lang::detect_lang(&file).filter(|language| lang::supported(language))
        else {
            if view != "references" && crate::geo::detect_geo_lang(&file).is_some() {
                match crate::read_v2::read_source(&file) {
                    Ok((text, revision)) => {
                        let lines: Vec<&str> = text.split('\n').collect();
                        let geo_rows = crate::geo::extract(&file, &text);
                        for item in geo_rows {
                            let before_len = rows.len();
                            definition_rows(
                                std::slice::from_ref(&item.symbol),
                                normalized_query.as_deref(),
                                mode,
                                &shown,
                                &revision,
                                &lines,
                                0,
                                false,
                                &mut rows,
                            );
                            for row in &mut rows[before_len..] {
                                row["confidence"] = json!(item.confidence);
                                row["evidence"] = json!("geo_outline");
                            }
                        }
                        heuristic = true;
                        scanned += 1;
                        bytes += rows[previous..].iter().map(json_bytes).sum::<usize>();
                        if bytes > CURSOR_TOTAL_BYTES {
                            return Err(result_too_large());
                        }
                        continue;
                    }
                    Err(error) if scope.is_file() => return Err(error),
                    Err(_) => { skipped += 1; continue; }
                }
            }
            if scope.is_file() {
                return Err(V2Error::eparam(
                    "unsupported source language",
                    r#"use read("a.ts:1-20") or search("TODO", path="a.ts")"#,
                ));
            }
            continue;
        };
        if let Some(cache) = &mut cache {
            let parsed=match cache.load(Path::new(&file),language,false) {
                Ok((summary,_))=>summary,
                Err(error) if scope.is_file()=>return Err(error),
                Err(_)=>{skipped+=1;continue;}
            };
            partial+=usize::from(parsed.partial);
            let text = parsed.source.as_str();
            let revision = parsed.revision.as_str();
            let lines: Vec<&str> = text.split('\n').collect();
            if parsed.partial && parsed.symbols.is_empty() {
                // Broken-AST geometric fallback when Tree-sitter loses all declarations.
                let geo_rows = crate::geo::extract(&file, text);
                if !geo_rows.is_empty() {
                    heuristic = true;
                    for item in geo_rows {
                        let before_len = rows.len();
                        definition_rows(
                            std::slice::from_ref(&item.symbol),
                            normalized_query.as_deref(),
                            mode,
                            &shown,
                            revision,
                            &lines,
                            0,
                            false,
                            &mut rows,
                        );
                        for row in &mut rows[before_len..] {
                            row["confidence"] = json!("geo_yellow");
                            row["evidence"] = json!("geo_fallback");
                        }
                    }
                }
            } else {
                definition_rows(
                    &parsed.symbols,
                    normalized_query.as_deref(),
                    mode,
                    &shown,
                    revision,
                    &lines,
                    0,
                    summary && matches!(language, "javascript" | "typescript" | "tsx"),
                    &mut rows,
                );
            }
        } else {
            let parsed=match crate::source_index::load(Path::new(&file),language) {
                Ok(source)=>source,
                Err(error) if scope.is_file()=>return Err(error),
                Err(_)=>{skipped+=1;continue;}
            };
            partial+=usize::from(parsed.partial);
            let complete=crate::references::rows(&parsed,language,Path::new(&file),&shown,needle,binding_name,target_file.is_some(),&mut resolver,&mut rows,&mut bytes)?;
            syntax_limited+=usize::from(!complete);
        }
        scanned += 1;
        if view!="references" {bytes += rows[previous..].iter().map(json_bytes).sum::<usize>();}
        if bytes > CURSOR_TOTAL_BYTES {
            return Err(result_too_large());
        }
    }
    if mode == "fuzzy" {
        rows.sort_by(|left, right| {
            right["matchScore"]
                .as_u64()
                .cmp(&left["matchScore"].as_u64())
                .then_with(|| left["path"].as_str().cmp(&right["path"].as_str()))
                .then_with(|| {
                    left["qualifiedName"]
                        .as_str()
                        .cmp(&right["qualifiedName"].as_str())
                })
                .then_with(|| left["startLine"].as_u64().cmp(&right["startLine"].as_u64()))
        });
    }
    let mut notes = vec![json!(format!("{scanned} supported source file(s) scanned; pages retain this scan and its revisions; restart after edits"))];
    if skipped > 0 {
        notes.push(json!(format!("{skipped} source file(s) skipped because they were unreadable, binary, non-UTF-8 or above the read cap; results are incomplete")));
    }
    if partial > 0 {
        notes.push(json!(format!(
            "{partial} source file(s) had parse errors; definitions may be incomplete"
        )));
    }
    if view=="references"{
        notes.push(json!("Syntax candidates only. Import evidence follows local JS/TS declarations. Runtime dispatch and absence remain unknown. Use search for comments and strings."));
    }
    let complete=skipped+partial+walk_errors+syntax_limited==0 && !walk_truncated && !resolver.limited;
    if walk_errors+syntax_limited>0 || walk_truncated || resolver.limited {notes.push(json!("Some files or bindings could not be scanned. See coverage."));}
    let mut coverage=json!({"view":view,"scanComplete":complete,"scannedFiles":scanned,"skippedFiles":skipped,"parseErrors":partial,
        "walkErrors":walk_errors,"walkTruncated":walk_truncated,"nodeLimitFiles":syntax_limited,"moduleLimitHit":resolver.limited,"heuristic":heuristic,"scope":path_arg.unwrap_or(".")});
    if view == "outline" {
        coverage["detail"] = json!(if summary { "summary" } else { "full" });
    }
    let total=rows.len();
    page(rows,total,notes,coverage,key,cursors)
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Workspace(PathBuf);
    impl Workspace {
        fn new() -> Self {
            let root = std::env::temp_dir()
                .join(format!("forge-symbols-{}", crate::ledger::ticket_counter()));
            std::fs::create_dir_all(&root).unwrap();
            Self(root)
        }
        fn request(&self, body: Value) -> Value {
            let mut request = body;
            request["root"] = json!(self.0);
            request
        }
    }
    impl Drop for Workspace {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn outline_and_exact_qualified_definitions_share_collector() {
        let ws = Workspace::new();
        std::fs::write(
            ws.0.join("a.py"),
            "class Worker:\n    def run(self):\n        pass\n\ndef rerun():\n    pass\n",
        )
        .unwrap();
        let mut cursors = CursorStore::default();
        let (outline, _) = symbols(
            &ws.request(json!({"view":"outline","path":"a.py"})),
            &mut cursors,
        )
        .unwrap();
        assert!(outline["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "run" && row["depth"] == 1));
        let (definitions, _) = symbols(
            &ws.request(json!({"view":"definitions","symbol":"Worker::run"})),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(definitions["total"], 1);
        assert_eq!(definitions["items"][0]["startLine"], 2);
        let (simple, _) = symbols(
            &ws.request(json!({"view":"definitions","symbol":"run"})),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(simple["total"], 1);
    }

    #[test]
    fn qualified_references_follow_aliases_and_reexports_without_same_name_false_positives() {
        let ws = Workspace::new();
        std::fs::write(
            ws.0.join("target.ts"),
            "export function target() { return 1; }\n",
        )
        .unwrap();
        std::fs::write(
            ws.0.join("reexport.ts"),
            "export { target as alias } from './target';\n",
        )
        .unwrap();
        std::fs::write(
            ws.0.join("other.ts"),
            "export function target() { return 2; }\n",
        )
        .unwrap();
        std::fs::write(
            ws.0.join("consumer.ts"),
            r#"
import { alias as local } from './reexport';
import * as ns from './target';
local();
ns.target();
function shadow(local: number) { local(); }
const text = "local target ns.target";
// local target ns.target
"#,
        )
        .unwrap();
        let mut cursors = CursorStore::default();
        let (value, _) = symbols(
            &ws.request(json!({
                "view": "references",
                "targetFile": "target.ts",
                "symbol": "target"
            })),
            &mut cursors,
        )
        .unwrap();
        let rows = value["items"].as_array().unwrap();
        assert!(rows
            .iter()
            .any(|row| row["path"] == "target.ts" && row["kind"] == "declaration"));
        assert!(rows.iter().any(|row| row["path"] == "consumer.ts"
            && row["matchedName"] == "local"
            && row["startLine"] == 4
            && row["importRelation"] == "reexport"));
        assert!(rows.iter().any(|row| row["path"] == "consumer.ts"
            && row["matchedName"] == "target"
            && row["startLine"] == 5
            && row["importRelation"] == "direct"));
        assert!(!rows.iter().any(|row| row["path"] == "consumer.ts"
            && row["matchedName"] == "local"
            && row["startLine"] == 6));
        assert!(!rows.iter().any(|row| row["path"] == "other.ts"));
        assert!(!rows
            .iter()
            .any(|row| row["path"] == "consumer.ts"
                && matches!(row["startLine"].as_u64(), Some(7 | 8))));
        let (unqualified, _) = symbols(
            &ws.request(json!({"view": "references", "symbol": "target"})),
            &mut cursors,
        )
        .unwrap();
        assert!(unqualified["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["path"] == "other.ts"));
    }

    #[test]
    fn fuzzy_definitions_are_ranked_and_exact_remains_the_default() {
        let ws = Workspace::new();
        std::fs::write(
            ws.0.join("a.ts"),
            "function renderPanel() {}\nfunction panelRender() {}\n",
        )
        .unwrap();
        let (fuzzy, _) = symbols(
            &ws.request(json!({"view":"definitions","symbol":"render","mode":"fuzzy"})),
            &mut CursorStore::default(),
        )
        .unwrap();
        assert_eq!(fuzzy["total"], 2);
        assert_eq!(fuzzy["items"][0]["name"], "renderPanel");
        assert!(
            fuzzy["items"][0]["matchScore"].as_u64().unwrap()
                > fuzzy["items"][1]["matchScore"].as_u64().unwrap()
        );

        let (exact, _) = symbols(
            &ws.request(json!({"view":"definitions","symbol":"render"})),
            &mut CursorStore::default(),
        )
        .unwrap();
        assert_eq!(exact["total"], 0);
    }

    #[test]
    fn references_separate_declarations_identifiers_and_non_code_mentions() {
        let ws = Workspace::new();
        std::fs::write(
            ws.0.join("a.ts"),
            "function target() {}\ntarget(); target_more();\n// target\nconst s = 'target';\n",
        )
        .unwrap();
        let (value, rendered) = symbols(
            &ws.request(json!({"view":"references","symbol":"scope.target"})),
            &mut CursorStore::default(),
        )
        .unwrap();
        assert_eq!(value["total"],2);
        assert_eq!(value["items"][0]["kind"],"declaration");
        assert_eq!(value["items"][1]["kind"],"identifier");
        assert_eq!(value["semanticComplete"],false);
        assert_eq!(value["scanComplete"],true);
        assert!(rendered.contains("comments and strings"));
    }

    #[test]
    fn pages_are_bounded_complete_and_query_bound() {
        let ws = Workspace::new();
        let body: String = (0..600)
            .map(|i| format!("def symbol_{i}():\n    pass\n"))
            .collect();
        std::fs::write(ws.0.join("large.py"), body).unwrap();
        let mut request = ws.request(json!({"view":"outline","path":"large.py"}));
        let mut cursors = CursorStore::default();
        let mut names = std::collections::HashSet::new();
        let mut page_count = 0;
        loop {
            let (value, rendered) = symbols(&request, &mut cursors).unwrap();
            assert!(json_bytes(&value) + rendered.len() <= PAGE_BYTES);
            assert_eq!(value["total"], 600);
            for row in value["items"].as_array().unwrap() {
                assert!(names.insert(row["name"].as_str().unwrap().to_string()));
            }
            page_count += 1;
            if let Some(cursor) = value["nextCursor"].as_str() {
                let wrong = ws.request(json!({"view":"outline","path":"other.py","cursor":cursor}));
                assert_eq!(symbols(&wrong, &mut cursors).unwrap_err().code, "ECURSOR");
                request["cursor"] = json!(cursor);
            } else {
                break;
            }
        }
        assert!(page_count > 1);
        assert_eq!(names.len(), 600);
    }

    #[test]
    fn oversized_single_row_returns_recoverable_error() {
        let row = json!({"path":"x.py","name":"x","qualifiedName":"x".repeat(PAGE_BYTES),"evidence":"definition"});
        let result = page(
            vec![row],
            1,
            vec![],
            json!({"scanComplete":true}),
            "test".into(),
            &mut CursorStore::default(),
        );
        assert_eq!(result.unwrap_err().code, "EPAGE");
    }
}
