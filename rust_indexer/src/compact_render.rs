//! Single-source compact model-facing rendering in Rust.
//!
//! Query rendering consumes the same revision handles as the SDK and read-dedup.
//! The original representation remains available for lossless fallback.

use crate::dsl::QueryStep;
use crate::revisions::{self, is_sha256};
use crate::symbols_v2::{OutlineDetail, SymbolSpec, SymbolView};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

fn label(s: &str) -> String {
    if s.chars().any(|c| matches!(c, '\r' | '\n' | '\t') || (c as u32) < 0x20) {
        serde_json::to_string(s).unwrap_or_else(|_| s.to_string())
    } else {
        s.to_string()
    }
}

fn inline_text(s: &str) -> String {
    if s.contains('\r') || s.contains('\n') {
        serde_json::to_string(s).unwrap_or_else(|_| s.to_string())
    } else {
        s.to_string()
    }
}

/// Issue query handles before rendering, without replacing the full CAS revision.
pub fn attach_rev_handles(value: &mut Value, scope: &str, root: &str) {
    if scope.is_empty() {
        return;
    }
    let attach = |row: &mut Value| {
        let (Some(path), Some(revision)) = (
            row.get("path").and_then(Value::as_str),
            row.get("revision").and_then(Value::as_str),
        ) else {
            return;
        };
        if row.get("error").is_some() || path.is_empty() || !is_sha256(revision) {
            return;
        }
        let handle = revisions::issue(scope, root, path, revision);
        row["revHandle"] = Value::String(handle);
    };
    if let Some(items) = value.get_mut("items").and_then(Value::as_array_mut) {
        for row in items {
            attach(row);
        }
    }
    attach(value);
}

fn displayed_rev<'a>(row: &'a Value, revision: &'a str) -> &'a str {
    row.get("revHandle").and_then(Value::as_str).unwrap_or(revision)
}

fn complete_page(value: &Value, source: &Value) -> bool {
    value["complete"] == true
        && source["complete"] != false
        && source["scanComplete"] == true
        && source["pageComplete"] == true
        && source["displayTruncated"] != true
        && source["nextCursor"].is_null()
        && source["nextOffset"].is_null()
        && source
            .get("skipReasons")
            .and_then(Value::as_object)
            .is_none_or(Map::is_empty)
        && value["displayTruncated"] != true
        && value["nextCursor"].is_null()
        && value["nextOffset"].is_null()
}

fn render_read(value: &Value, original: &str) -> Option<String> {
    let rows = value.get("items")?.as_array()?;
    if rows.is_empty() {
        return None;
    }
    if original.starts_with("[batch ") {
        let first_nl = original.find('\n')?;
        let head_raw = &original[..first_nl];
        let head = if let Some(idx) = head_raw.find(", snapshot=") {
            if head_raw.ends_with(']') && head_raw.len() - idx == ", snapshot=".len() + 65 {
                format!("{}]", &head_raw[..idx])
            } else {
                head_raw.to_string()
            }
        } else {
            head_raw.to_string()
        };
        let rest = &original[first_nl + 1..];
        let expected_of = |r: &Value| -> Option<String> {
            if r.get("error").is_some() {
                return None;
            }
            let path = r.get("path")?.as_str()?;
            let text = r.get("text")?.as_str()?;
            let rev = r.get("revision")?.as_str()?;
            if !is_sha256(rev) {
                return None;
            }
            let start = r.get("startLine")?.as_u64()?;
            let end = r.get("endLine")?.as_u64()?;
            let offset = r.get("offset")?.as_u64()?;
            let byte_end = r.get("end")?.as_u64()?;
            let total = r.get("total")?.as_u64()?;
            Some(format!(
                "{path} L{start}-{end} [{offset}:{byte_end}/{total}]\n[revision={rev}]\n{text}"
            ))
        };
        let mut out_parts = Vec::with_capacity(rows.len());
        let mut pos = 0usize;
        let mut shortened_any = false;
        for (i, r) in rows.iter().enumerate() {
            if let Some(exp) = expected_of(r) {
                if !rest[pos..].starts_with(&exp) {
                    return None;
                }
                pos += exp.len();
                if i + 1 < rows.len() {
                    if !rest[pos..].starts_with('\n') {
                        return None;
                    }
                    pos += 1;
                }
                let path = r["path"].as_str()?;
                let rev = r["revision"].as_str()?;
                let text = r["text"].as_str()?;
                let start = r["startLine"].as_u64()?;
                let end = r["endLine"].as_u64()?;
                let offset = r["offset"].as_u64()?;
                let byte_end = r["end"].as_u64()?;
                let total = r["total"].as_u64()?;
                let range = if r["complete"] == true && offset == 0 {
                    String::new()
                } else {
                    format!(" [{offset}:{byte_end}/{total}]")
                };
                let short = displayed_rev(r, rev);
                out_parts.push(format!(
                    "{} L{start}-{end}{range} revision={short}\n{text}",
                    label(path)
                ));
                shortened_any = true;
                continue;
            }
            let path = r.get("path").and_then(Value::as_str)?;
            if r.get("error").is_none() || !rest[pos..].starts_with(&format!("{path}\n")) {
                return None;
            }
            if i + 1 == rows.len() {
                out_parts.push(rest[pos..].to_string());
                pos = rest.len();
                continue;
            }
            let next = &rows[i + 1];
            let needle = if let Some(next_exp) = expected_of(next) {
                format!("\n{next_exp}")
            } else {
                let np = next.get("path")?.as_str()?;
                format!("\n{np}\n")
            };
            let search_from = pos + path.len() + 1;
            let rel_idx = rest.get(search_from..)?.find(&needle)?;
            let next_idx = search_from + rel_idx;
            out_parts.push(rest[pos..next_idx].to_string());
            pos = next_idx + 1;
        }
        if pos != rest.len() || !shortened_any {
            return None;
        }
        let mut all = Vec::with_capacity(out_parts.len() + 1);
        all.push(head);
        all.extend(out_parts);
        return Some(all.join("\n"));
    }

    if rows.len() != 1 {
        return None;
    }
    let r = &rows[0];
    if r.get("error").is_some() {
        return None;
    }
    let path = r.get("path")?.as_str()?;
    let text = r.get("text")?.as_str()?;
    let rev = r.get("revision")?.as_str()?;
    if !is_sha256(rev) {
        return None;
    }
    let suffix = format!("[revision={rev}]");
    if !original.ends_with(&suffix) {
        return None;
    }
    let short = displayed_rev(r, rev);
    if let (Some(start), Some(end), Some(file_lines)) = (
        r.get("startLine").and_then(Value::as_u64),
        r.get("endLine").and_then(Value::as_u64),
        r.get("fileLines").and_then(Value::as_u64),
    ) {
        let range = format!("{start}-{end}");
        let numbered: String = text
            .split('\n')
            .enumerate()
            .map(|(i, s)| format!("{}: {s}", start + i as u64))
            .collect::<Vec<_>>()
            .join("\n");
        let prefix = format!("<path>{path}</path>\n<type>file</type>\n<content>\n{numbered}\n\n");
        let tail = format!("\n</content>\n{suffix}");
        if original.starts_with(&prefix) && original.ends_with(&tail) {
            let middle = &original[prefix.len()..original.len() - tail.len()];
            if !middle.contains("</content>") {
                let sym = r.get("symbol").and_then(Value::as_str);
                let name = match sym {
                    Some(s) => format!("{}#{}", label(path), label(s)),
                    None => label(path),
                };
                let eof = r["eof"] == true;
                let notes_empty = value
                    .get("notes")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty);
                let is_complete_clean = value["complete"] == true
                    && r["complete"] == true
                    && notes_empty
                    && value["nextCursor"].is_null()
                    && r["nextCursor"].is_null()
                    && value["nextOffset"].is_null()
                    && r["nextOffset"].is_null()
                    && value["displayTruncated"] != true
                    && r["displayTruncated"] != true
                    && r["capped"] != true;
                let footer = match sym {
                    Some(s) => format!("(Symbol {s}: lines {range} of {file_lines}.)"),
                    None if eof => format!("(End of file - total {file_lines} lines)"),
                    None => format!("(Requested lines {range} of {file_lines}.)"),
                };
                if is_complete_clean && middle == footer {
                    let eof_tag = if eof { " EOF" } else { "" };
                    return Some(format!(
                        "{name} L{range}/{file_lines}{eof_tag} [revision={short}]\n<content>\n{numbered}\n</content>"
                    ));
                }
                let mut tags = Vec::new();
                if eof {
                    tags.push("EOF".to_string());
                }
                if let Some(off) = value.get("nextOffset").and_then(Value::as_u64) {
                    tags.push(format!("nextOffset={off}"));
                }
                if let Some(cur) = value.get("nextCursor").and_then(Value::as_str) {
                    tags.push(format!("nextCursor={cur}"));
                }
                if r["capped"] == true
                    || value["displayTruncated"] == true
                    || r["displayTruncated"] == true
                {
                    tags.push("[truncated]".to_string());
                }
                let tag_str = if tags.is_empty() {
                    String::new()
                } else {
                    format!(" {}", tags.join(" "))
                };
                return Some(format!(
                    "{name} L{range}/{file_lines}{tag_str} [revision={short}]\n<content>\n{numbered}\n</content>\n{middle}"
                ));
            }
        }
    }
    Some(format!(
        "{}[revision={short}]",
        &original[..original.len() - suffix.len()]
    ))
}

fn push_context_line(ctx: &Value, out: &mut Vec<String>, shown: &mut HashMap<u64, String>) {
    let Some(cl) = ctx.get("line").and_then(Value::as_u64) else {
        return;
    };
    let ct = ctx.get("text").and_then(Value::as_str).unwrap_or("");
    if shown.get(&cl).map(String::as_str) == Some(ct) {
        return;
    }
    out.push(format!("  {cl} | {}", inline_text(ct)));
    shown.insert(cl, ct.to_string());
}

fn render_search(value: &Value, source: &Value, steps: &[QueryStep]) -> Option<String> {
    let items = value.get("items")?.as_array()?;
    let total = source
        .get("matchedObserved")
        .or_else(|| source.get("totalMatched"))
        .and_then(Value::as_u64)?;
    let files_matched = source.get("filesMatched")?.as_u64()?;
    let notes_arr = value.get("notes")?.as_array()?;
    if notes_arr.iter().any(|n| !n.is_string()) {
        return None;
    }
    let redundant_note = format!("{total} match(es) in {files_matched} file(s)");
    let notes: Vec<&str> = notes_arr
        .iter()
        .filter_map(Value::as_str)
        .filter(|n| *n != redundant_note)
        .collect();
    let complete = complete_page(value, source);
    let scoped = steps.iter().any(|s| {
        s.has_cursor_or_limit()
            || matches!(s, QueryStep::Filter(_) | QueryStep::Distinct(_))
    });

    if complete && !scoped && notes.is_empty() {
        if source["op"] == "files"
            && source["mode"] == "glob"
            && items.len() as u64 == total
            && items.iter().all(|r| {
                r.as_object()
                    .is_some_and(|o| o.len() == 1 && o.get("path").and_then(Value::as_str).is_some())
            })
        {
            let mut out: Vec<String> = items
                .iter()
                .map(|r| label(r["path"].as_str().unwrap()))
                .collect();
            out.push(format!("[{total} files · complete]"));
            return Some(out.join("\n"));
        }
        if items.len() == 1
            && total == 1
            && files_matched == 1
            && source["mode"] == "plain"
        {
            if let Some(case_mode) = source.get("caseMode").and_then(Value::as_str) {
                let single = &items[0];
                if let Some(obj) = single.as_object() {
                    if obj.keys().all(|k| matches!(k.as_str(), "path" | "line" | "col" | "text"))
                        && obj.get("path").and_then(Value::as_str).is_some()
                        && obj.get("line").and_then(Value::as_u64).is_some()
                        && obj.get("col").and_then(Value::as_u64).is_some()
                        && obj.get("text").and_then(Value::as_str).is_some()
                    {
                        return Some(format!(
                            "{}:{}:{} {}\n[{case_mode} complete]",
                            label(obj["path"].as_str().unwrap()),
                            obj["line"].as_u64().unwrap(),
                            obj["col"].as_u64().unwrap(),
                            inline_text(obj["text"].as_str().unwrap()),
                        ));
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut previous: Option<&str> = None;
    let mut shown: HashMap<u64, String> = HashMap::new();
    for row in items {
        if row["summary"] == true && source["outputMode"] == "summary" && steps.len() == 1 {
            continue;
        }
        let obj = row.as_object()?;
        let path = obj.get("path")?.as_str()?;
        let file = label(path);
        if obj.get("line").is_none() {
            if obj.get("count").is_some() && obj.len() == 2 {
                out.push(format!("{}  {file}", obj["count"]));
            } else if obj.get("match").is_some() && obj.get("score").is_some() && obj.len() == 3 {
                out.push(format!(
                    "{file}  {} {}",
                    obj["match"].as_str().unwrap_or(""),
                    obj["score"]
                ));
            } else if obj.len() == 1 {
                out.push(file);
            } else {
                return None;
            }
            continue;
        }
        if !obj.keys().all(|k| {
            matches!(
                k.as_str(),
                "path" | "line" | "col" | "text" | "context" | "endLine" | "endCol" | "textClipped"
            )
        }) || (obj.contains_key("endLine") != obj.contains_key("endCol"))
        {
            return None;
        }
        if previous != Some(path) {
            out.push(file);
            previous = Some(path);
            shown.clear();
        }
        let line_no = obj["line"].as_u64()?;
        let context = match obj.get("context") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(arr)) => arr.clone(),
            _ => return None,
        };
        for ctx in &context {
            if ctx.get("line").and_then(Value::as_u64).is_some_and(|l| l < line_no) {
                push_context_line(ctx, &mut out, &mut shown);
            }
        }
        let col_str = obj
            .get("col")
            .and_then(Value::as_u64)
            .map(|c| format!(":{c}"))
            .unwrap_or_default();
        let end_str = match (
            obj.get("endLine").and_then(Value::as_u64),
            obj.get("endCol").and_then(Value::as_u64),
        ) {
            (Some(el), Some(ec)) => format!("-{el}:{ec}"),
            _ => String::new(),
        };
        let clipped = if obj.get("textClipped") == Some(&Value::Bool(true)) {
            " [clipped]"
        } else {
            ""
        };
        let text_str = obj
            .get("text")
            .and_then(Value::as_str)
            .map(|t| format!("  {}", inline_text(t)))
            .unwrap_or_default();
        out.push(format!("  {line_no}{col_str}{end_str}{clipped}{text_str}"));
        if let Some(t) = obj.get("text").and_then(Value::as_str) {
            shown.insert(line_no, t.to_string());
        }
        let after_line = obj
            .get("endLine")
            .and_then(Value::as_u64)
            .unwrap_or(line_no);
        for ctx in &context {
            if ctx
                .get("line")
                .and_then(Value::as_u64)
                .is_some_and(|l| l > after_line)
            {
                push_context_line(ctx, &mut out, &mut shown);
            }
        }
    }

    let mut flags = Vec::new();
    if let Some(mode) = source.get("mode").and_then(Value::as_str) {
        if !(complete && mode == "plain") {
            flags.push(mode.to_string());
        }
    }
    if let Some(cm) = source.get("caseMode").and_then(Value::as_str) {
        flags.push(cm.to_string());
    }
    if scoped {
        flags.push(format!("scoped rows={}", value["count"]));
    }
    if source["scanComplete"] == false {
        flags.push("scan incomplete".to_string());
    }
    if source["displayTruncated"] == true || value["displayTruncated"] == true {
        flags.push("display truncated".to_string());
    }
    if source["pageComplete"] == false {
        flags.push("page incomplete".to_string());
    }
    flags.push(if complete { "complete" } else { "incomplete" }.to_string());
    for key in ["nextCursor", "nextOffset"] {
        let next = source.get(key).filter(|v| !v.is_null()).or_else(|| value.get(key).filter(|v| !v.is_null()));
        if let Some(v) = next {
            let s = v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string());
            flags.push(format!("{key}={s}"));
        }
    }
    if let Some(skips) = source.get("skipReasons").and_then(Value::as_object) {
        if !skips.is_empty() {
            flags.push(format!("skipped={}", Value::Object(skips.clone())));
        }
    }
    let at_least = if source["scanComplete"] == false {
        "at least "
    } else {
        ""
    };
    out.push(format!(
        "[{at_least}{total} matches in {files_matched} files · {}]",
        flags.join(" · ")
    ));
    for n in notes {
        out.push(n.to_string());
    }
    Some(out.join("\n"))
}

const OUTLINE_SCAN_NOTE: &str =
    "1 supported source file(s) scanned; pages retain this scan and its revisions; restart after edits";

fn render_outline(value: &Value, full: bool) -> Option<String> {
    let items = value.get("items")?.as_array()?;
    let mut lines = Vec::new();
    let mut prior = String::new();
    for r in items {
        let path = r.get("path")?.as_str()?;
        let rev = r.get("revision")?.as_str()?;
        let kind = r.get("kind")?.as_str()?;
        let qname = r.get("qualifiedName")?.as_str()?;
        let start = r.get("startLine")?.as_u64()?;
        let end = r.get("endLine")?.as_u64()?;
        let header = format!("{} revision={}", label(path), displayed_rev(r, rev));
        if prior != header {
            lines.push(header.clone());
            prior = header;
        }
        let range = if start == end {
            format!("{start}")
        } else {
            format!("{start}-{end}")
        };
        let ev = r.get("evidence").and_then(Value::as_str).unwrap_or("definition");
        let evidence = if ev == "definition" {
            String::new()
        } else {
            let conf = r.get("confidence").and_then(Value::as_str).unwrap_or("");
            format!(" {ev} {conf}").trim_end().to_string()
        };
        let sig = r
            .get("signature")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("  {}", inline_text(s)))
            .unwrap_or_default();
        lines.push(format!("{range} {kind} {}{evidence}{sig}", label(qname)));
    }
    let mut flags = vec![
        if full { "full" } else { "summary" }.to_string(),
        value["count"].to_string(),
        if value["complete"] == true {
            "complete"
        } else {
            "incomplete"
        }
        .to_string(),
    ];
    if let Some(sources) = value.get("sources").and_then(Value::as_array) {
        for s in sources {
            if s["semanticComplete"] == false {
                flags.push("static candidates only".to_string());
            }
            if let Some(cur) = s.get("nextCursor").and_then(Value::as_str) {
                let p = s
                    .get("path")
                    .and_then(Value::as_str)
                    .map(|p| format!("{} ", label(p)))
                    .unwrap_or_default();
                flags.push(format!("{p}nextCursor={cur}"));
            }
            let skip_nonempty = s
                .get("skipReasons")
                .and_then(Value::as_object)
                .is_some_and(|m| !m.is_empty());
            if s["scanComplete"] == false
                || s["displayTruncated"] == true
                || s["pageComplete"] == false
                || skip_nonempty
            {
                let cov = s.get("coverage").unwrap_or(s);
                lines.push(cov.to_string());
            }
        }
    }
    lines.push(format!("[{}]", flags.join(" · ")));
    let mut seen_notes = HashSet::new();
    if let Some(notes) = value.get("notes").and_then(Value::as_array) {
        for n in notes {
            let s = n.as_str().map(str::to_string).unwrap_or_else(|| n.to_string());
            if s == OUTLINE_SCAN_NOTE && value["complete"] == true {
                continue;
            }
            if seen_notes.insert(s.clone()) {
                lines.push(s);
            }
        }
    }
    Some(lines.join("\n"))
}

fn render_outline_projection(value: &Value, source: &Value, fields: &[String]) -> Option<String> {
    let cov = source.get("coverage")?;
    let unique: HashSet<&str> = fields.iter().map(String::as_str).collect();
    if !complete_page(value, source)
        || source["complete"] != true
        || source["semanticComplete"] == false
        || cov["scanComplete"] != true
        || cov["heuristic"] == true
        || cov["parseErrors"].as_u64().unwrap_or(0) > 0
        || cov["skippedFiles"].as_u64().unwrap_or(0) > 0
        || cov["walkErrors"].as_u64().unwrap_or(0) > 0
        || cov["walkTruncated"] == true
        || cov["moduleLimitHit"] == true
        || cov["nodeLimitFiles"].as_u64().unwrap_or(0) > 0
        || fields.is_empty()
        || unique.len() != fields.len()
    {
        return None;
    }
    let rows = value.get("items")?.as_array()?;
    if rows.is_empty()
        || rows.iter().any(|r| {
            r.as_object()
                .is_none_or(|o| o.len() != fields.len() || !fields.iter().all(|k| o.contains_key(k)))
        })
    {
        return None;
    }
    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push(serde_json::to_string(fields).ok()?);
    for r in rows {
        let vals: Vec<&Value> = fields.iter().map(|k| &r[k]).collect();
        lines.push(serde_json::to_string(&vals).ok()?);
    }
    let detail = cov.get("detail").and_then(Value::as_str).unwrap_or("summary");
    lines.push(format!(
        "[{detail} {}/{} complete]",
        value["count"], source["total"]
    ));
    if let Some(notes) = value.get("notes").and_then(Value::as_array) {
        for n in notes {
            let s = n.as_str().map(str::to_string).unwrap_or_else(|| n.to_string());
            if s != OUTLINE_SCAN_NOTE {
                lines.push(s);
            }
        }
    }
    Some(lines.join("\n"))
}

fn render_symbols(value: &Value, source: &Value) -> Option<String> {
    let items = value.get("items")?.as_array()?;
    let mut out = Vec::new();
    let mut prior = String::new();
    for r in items {
        let path = r.get("path")?.as_str()?;
        let rev = r.get("revision")?.as_str()?;
        let start = r.get("startLine")?.as_u64()?;
        let kind = r.get("kind")?.as_str()?;
        let key = format!("{} revision={}", label(path), displayed_rev(r, rev));
        if key != prior {
            out.push(key.clone());
            prior = key;
        }
        let loc = if let Some(col) = r.get("column").and_then(Value::as_u64) {
            format!("{start}:{col}")
        } else {
            let end = r.get("endLine").and_then(Value::as_u64).unwrap_or(start);
            format!("{start}-{end}")
        };
        let mut parts = vec![loc, kind.to_string()];
        if let Some(n) = r
            .get("qualifiedName")
            .or_else(|| r.get("name"))
            .or_else(|| r.get("matchedName"))
            .and_then(Value::as_str)
        {
            parts.push(n.to_string());
        }
        if let Some(ev) = r.get("evidence").and_then(Value::as_str) {
            parts.push(ev.to_string());
        }
        if let Some(conf) = r.get("confidence").and_then(Value::as_str) {
            parts.push(conf.to_string());
        }
        if let Some(rel) = r.get("importRelation").and_then(Value::as_str) {
            parts.push(rel.to_string());
        }
        if let Some(il) = r.get("importLine").and_then(Value::as_u64) {
            parts.push(format!("import@{il}"));
        }
        if let Some(ms) = r.get("matchScore") {
            if !ms.is_null() {
                parts.push(format!("score={ms}"));
            }
        }
        if let Some(sig) = r
            .get("signature")
            .or_else(|| r.get("text"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            parts.push(inline_text(sig));
        }
        out.push(format!("  {}", parts.join(" ")));
    }
    let mut flags = vec![
        format!("{}/{}", value["count"], source["total"]),
        if value["complete"] == true {
            "complete"
        } else {
            "incomplete"
        }
        .to_string(),
    ];
    if source["semanticComplete"] == false {
        flags.push("static candidates only".to_string());
    }
    if let Some(cur) = source.get("nextCursor").and_then(Value::as_str) {
        flags.push(format!("nextCursor={cur}"));
    }
    out.push(format!("[{}]", flags.join(" · ")));
    if source["scanComplete"] == false {
        out.push(source["coverage"].to_string());
    }
    if let Some(notes) = value.get("notes").and_then(Value::as_array) {
        for n in notes {
            out.push(n.as_str().map(str::to_string).unwrap_or_else(|| n.to_string()));
        }
    }
    Some(out.join("\n"))
}

fn render_diagnostics(value: &Value) -> Option<String> {
    let rows = value.get("items")?.as_array()?;
    if rows.is_empty() {
        return None;
    }
    let mut lines = Vec::new();
    for r in rows {
        let path = r.get("path")?.as_str()?;
        let status = r.get("status")?.as_str()?;
        let rev = r
            .get("revision")
            .and_then(Value::as_str)
            .filter(|s| is_sha256(s))
            .map(|s| format!(" rev={}", displayed_rev(r, s)))
            .unwrap_or_default();
        let checker = r
            .get("checker")
            .and_then(Value::as_str)
            .map(|c| format!(" ({c})"))
            .unwrap_or_default();
        let trunc = if r["truncated"] == true {
            " [truncated]"
        } else {
            ""
        };
        lines.push(format!("{}{checker}{trunc}{rev} {status}", label(path)));
        if let Some(issues) = r.get("issues").and_then(Value::as_array) {
            for issue in issues {
                let l = issue.get("line").and_then(Value::as_u64).unwrap_or(1);
                let c = issue.get("column").and_then(Value::as_u64).unwrap_or(1);
                let tag: Vec<&str> = [
                    issue
                        .get("tool")
                        .or_else(|| issue.get("language"))
                        .and_then(Value::as_str),
                    issue.get("rule").and_then(Value::as_str),
                    issue.get("severity").and_then(Value::as_str),
                ]
                .into_iter()
                .flatten()
                .collect();
                let msg = issue.get("message").and_then(Value::as_str).unwrap_or("");
                lines.push(format!("  {l}:{c} {}: {}", tag.join(" "), inline_text(msg)));
            }
        }
    }
    let mut flags = vec![
        format!("{} files", rows.len()),
        if value["complete"] == true {
            "complete"
        } else {
            "incomplete"
        }
        .to_string(),
    ];
    if value
        .get("sources")
        .and_then(Value::as_array)
        .is_some_and(|s| s.iter().any(|x| x["scanComplete"] == false))
    {
        flags.push("scan incomplete".to_string());
    }
    lines.push(format!("[{}]", flags.join(" · ")));
    if let Some(notes) = value.get("notes").and_then(Value::as_array) {
        for n in notes {
            lines.push(n.as_str().map(str::to_string).unwrap_or_else(|| n.to_string()));
        }
    }
    Some(lines.join("\n"))
}

fn render_stat(value: &Value) -> Option<String> {
    let rows = value.get("items")?.as_array()?;
    let mut lines = Vec::with_capacity(rows.len() + 1);
    for r in rows {
        let path = r.get("path")?.as_str()?;
        let exists = r["exists"] == true;
        if !exists {
            lines.push(format!("{} exists=false revision=absent", label(path)));
            continue;
        }
        let rev = r
            .get("revision")
            .and_then(Value::as_str)
            .map(|s| displayed_rev(r, s))
            .unwrap_or_default();
        let bytes = r.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        let ro = if r["readonly"] == true {
            " readonly=true"
        } else {
            ""
        };
        lines.push(format!(
            "{} exists=true bytes={bytes}{ro} revision={rev}",
            label(path)
        ));
    }
    if rows.len() > 1 {
        lines.push(format!(
            "[{} files · {}]",
            rows.len(),
            if value["complete"] == true {
                "complete"
            } else {
                "incomplete"
            }
        ));
    }
    Some(lines.join("\n"))
}

fn render_static_query(value: &Value, source: &Value) -> Option<String> {
    let rows = value.get("items")?.as_array()?;
    let op = source.get("op")?.as_str()?;
    let mut lines = Vec::new();
    match op {
        "unitCallers" => {
            let mut prior = String::new();
            for r in rows {
                let path = r.get("path")?.as_str()?;
                let header = match r.get("revision").and_then(Value::as_str) {
                    Some(rev) if is_sha256(rev) => {
                        format!("{} rev={}", label(path), displayed_rev(r, rev))
                    }
                    _ => label(path),
                };
                if header != prior {
                    lines.push(header.clone());
                    prior = header;
                }
                let loc = if let Some(l) = r.get("line").and_then(Value::as_u64) {
                    match r.get("column").and_then(Value::as_u64) {
                        Some(c) => format!("{l}:{c}"),
                        None => format!("{l}"),
                    }
                } else {
                    r.get("startLine")
                        .and_then(Value::as_u64)
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "?".to_string())
                };
                let caller = r
                    .get("caller")
                    .and_then(Value::as_str)
                    .map(|s| format!(" in {}", label(s)))
                    .unwrap_or_default();
                let callee = r
                    .get("callee")
                    .and_then(Value::as_str)
                    .map(|s| format!(" -> {}", label(s)))
                    .unwrap_or_default();
                let meta: Vec<&str> = ["evidence", "importRelation", "confidence"]
                    .into_iter()
                    .filter_map(|k| r.get(k).and_then(Value::as_str))
                    .collect();
                let meta_s = if meta.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", meta.join(" "))
                };
                let snip = r
                    .get("snippet")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("  {}", inline_text(s)))
                    .unwrap_or_default();
                lines.push(format!("  {loc}{caller}{callee}{meta_s}{snip}"));
            }
        }
        "unit" => {
            for r in rows {
                let path = r.get("path")?.as_str()?;
                let rev = r
                    .get("revision")
                    .and_then(Value::as_str)
                    .filter(|s| is_sha256(s))
                    .map(|s| format!(" rev={}", displayed_rev(r, s)))
                    .unwrap_or_default();
                let range = match (
                    r.get("startLine").and_then(Value::as_u64),
                    r.get("endLine").and_then(Value::as_u64),
                ) {
                    (Some(s), Some(e)) => format!(" L{s}-{e}"),
                    _ => String::new(),
                };
                let name = r
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|n| format!("#{}", label(n)))
                    .unwrap_or_default();
                lines.push(format!("{}{name}{range}{rev}", label(path)));
                if let Some(sig) = r.get("signature").and_then(Value::as_str) {
                    lines.push(format!("  sig: {}", inline_text(sig)));
                }
                if let Some(params) = r.get("params").and_then(Value::as_array) {
                    if !params.is_empty() {
                        let joined: Vec<String> = params
                            .iter()
                            .map(|p| {
                                p.get("text")
                                    .or_else(|| p.get("name"))
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                                    .unwrap_or_else(|| p.to_string())
                            })
                            .collect();
                        lines.push(format!("  params: {}", joined.join(", ")));
                    }
                }
                if let Some(calls) = r.get("calls").and_then(Value::as_array) {
                    if !calls.is_empty() {
                        let joined: Vec<String> = calls
                            .iter()
                            .take(12)
                            .map(|c| {
                                let node = c.get("node").and_then(Value::as_str).unwrap_or("");
                                let target = c
                                    .get("callee")
                                    .or_else(|| c.get("text"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                format!("{node}:{target}")
                            })
                            .collect();
                        lines.push(format!("  calls({}): {}", calls.len(), joined.join(", ")));
                    }
                }
                if let Some(returns) = r.get("returns").and_then(Value::as_array) {
                    if !returns.is_empty() {
                        let joined: Vec<String> = returns
                            .iter()
                            .take(8)
                            .map(|ret| {
                                let node = ret.get("node").and_then(Value::as_str).unwrap_or("");
                                let text = ret.get("text").and_then(Value::as_str).unwrap_or("");
                                format!("{node}:{}", inline_text(text))
                            })
                            .collect();
                        lines.push(format!(
                            "  returns({}): {}",
                            returns.len(),
                            joined.join(", ")
                        ));
                    }
                }
                if let Some(snip) = r
                    .get("snippet")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    lines.push(snip.to_string());
                }
            }
        }
        "slice" => {
            for r in rows {
                let path = r.get("path")?.as_str()?;
                let loc = r
                    .get("line")
                    .and_then(Value::as_u64)
                    .map(|l| format!(":{l}"))
                    .unwrap_or_default();
                let mut tags = Vec::new();
                if r["entry"] == true {
                    tags.push("entry");
                }
                for k in ["role", "object", "property"] {
                    if let Some(v) = r.get(k).and_then(Value::as_str) {
                        tags.push(v);
                    }
                }
                let txt = r
                    .get("text")
                    .and_then(Value::as_str)
                    .map(|t| format!("  {}", inline_text(t)))
                    .unwrap_or_default();
                lines.push(format!("{}{loc} {}{txt}", label(path), tags.join(" ")));
            }
        }
        _ => return None,
    }
    let mut flags = vec![
        format!("{op} {} rows", value["count"]),
        if value["complete"] == true {
            "complete"
        } else {
            "incomplete"
        }
        .to_string(),
    ];
    if source["semanticComplete"] == false {
        flags.push("static candidates only".to_string());
    }
    if let Some(cur) = source.get("nextCursor").and_then(Value::as_str) {
        flags.push(format!("nextCursor={cur}"));
    }
    lines.push(format!("[{}]", flags.join(" · ")));
    if let Some(notes) = value.get("notes").and_then(Value::as_array) {
        for n in notes {
            lines.push(n.as_str().map(str::to_string).unwrap_or_else(|| n.to_string()));
        }
    }
    Some(lines.join("\n"))
}

fn render_traversal(value: &Value, source: &Value) -> Option<String> {
    let rows = value.get("items")?.as_array()?;
    let op = source.get("op")?.as_str()?;
    let mut lines = Vec::new();
    if op == "pathBetween" {
        if rows.is_empty() {
            lines.push(format!(
                "no path {} -> {}",
                label(source.get("target").and_then(Value::as_str).unwrap_or("")),
                label(source.get("to").and_then(Value::as_str).unwrap_or("")),
            ));
        } else {
            let chain: Vec<String> = rows
                .iter()
                .map(|r| label(r.get("path").and_then(Value::as_str).unwrap_or("")))
                .collect();
            lines.push(chain.join(" -> "));
        }
    } else {
        for r in rows {
            let path = r.get("path")?.as_str()?;
            let depth = r.get("depth").and_then(Value::as_u64).unwrap_or(1);
            let via = r
                .get("via")
                .and_then(Value::as_str)
                .map(|v| {
                    let l = r
                        .get("line")
                        .and_then(Value::as_u64)
                        .map(|n| format!(":{n}"))
                        .unwrap_or_default();
                    format!(" <- {}{l}", label(v))
                })
                .unwrap_or_default();
            let kind = r
                .get("kind")
                .and_then(Value::as_str)
                .map(|k| format!(" ({k})"))
                .unwrap_or_default();
            lines.push(format!("d{depth} {}{kind}{via}", label(path)));
        }
    }
    let mut flags = vec![
        format!("{op} {} rows", value["count"]),
        if value["complete"] == true {
            "complete"
        } else {
            "incomplete"
        }
        .to_string(),
    ];
    if source["depthLimited"] == true {
        flags.push(format!("depthLimited (maxDepth={})", source["maxDepth"]));
    }
    if source.get("unresolvedEdges").and_then(Value::as_u64).unwrap_or(0) > 0 {
        flags.push(format!("unresolvedEdges={}", source["unresolvedEdges"]));
    }
    if source["semanticComplete"] == false {
        flags.push("static candidates only".to_string());
    }
    lines.push(format!("[{}]", flags.join(" · ")));
    if let Some(notes) = value.get("notes").and_then(Value::as_array) {
        for n in notes {
            lines.push(n.as_str().map(str::to_string).unwrap_or_else(|| n.to_string()));
        }
    }
    Some(lines.join("\n"))
}

fn render_table(value: &Value, steps: &[QueryStep]) -> Option<String> {
    let rows = value.get("items")?.as_array()?;
    let sources = value.get("sources")?.as_array()?;
    let source = sources.first()?;
    let direct_count = steps.len() == 2
        && matches!(steps[1], QueryStep::Count)
        && sources.len() == 1
        && !steps[0].has_cursor_or_limit()
        && complete_page(value, source);

    let mut flags = vec![if value["complete"] == true {
        "complete"
    } else {
        "incomplete"
    }
    .to_string()];
    let mut notes: Vec<String> = value
        .get("notes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|n| n.as_str().map(str::to_string).unwrap_or_else(|| n.to_string()))
                .collect()
        })
        .unwrap_or_default();

    for s in sources {
        let skip_nonempty = s
            .get("skipReasons")
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty());
        let bg_nonempty = s
            .get("bridgeGroups")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let skipped_nonempty = s
            .get("skipped")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        if s["scanComplete"] == false
            || s["pageComplete"] == false
            || s["complete"] == false
            || !s["nextCursor"].is_null()
            || !s["nextOffset"].is_null()
            || s["displayTruncated"] == true
            || s["truncated"] == true
            || s["bridgeFactsTruncated"] == true
            || s["depthLimited"] == true
            || s["joinRight"] == true
            || skip_nonempty
            || bg_nonempty
            || skipped_nonempty
        {
            flags.push(s.to_string());
            continue;
        }
        if s["semanticComplete"] == false {
            flags.push("static candidates only".to_string());
        }
        if let Some(scanned) = s.get("stats").and_then(|st| st.get("scanned")).and_then(Value::as_u64) {
            flags.push(format!("scanned={scanned}"));
        }
        if let Some(ue) = s.get("unresolvedEdges").and_then(Value::as_u64) {
            if ue > 0 {
                flags.push(format!("unresolvedEdges={ue}"));
            }
        }
        if let Some(md) = s.get("maxDepth").and_then(Value::as_u64) {
            if md > 0 {
                flags.push(format!("maxDepth={md}"));
            }
        }
        if s["op"] == "search" && !s["filesMatched"].is_null() {
            let tm = s["totalMatched"].as_u64().unwrap_or(0);
            let fm = s["filesMatched"].as_u64().unwrap_or(0);
            let redundant = format!("{tm} match(es) in {fm} file(s)");
            notes.retain(|n| n != &redundant);
            if direct_count
                && s["outputMode"] == "summary"
                && rows.first().and_then(|r| r.get("count")).and_then(Value::as_u64) == Some(tm)
            {
                let mut out = vec![format!("{tm} matches · {fm} files · complete")];
                out.extend(notes);
                return Some(out.join("\n"));
            }
            flags.push(format!("{tm} matches in {fm} files"));
        }
        if direct_count
            && s["op"] == "files"
            && rows.first().and_then(|r| r.get("count")).and_then(Value::as_u64)
                == s.get("totalMatched").and_then(Value::as_u64)
        {
            let mut out = vec![format!("{} files · complete", s["totalMatched"])];
            out.extend(notes);
            return Some(out.join("\n"));
        }
    }

    let mut lines = Vec::new();
    let first_keys: Vec<String> = rows
        .first()
        .and_then(Value::as_object)
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();
    let non_count_key = first_keys.iter().find(|k| k.as_str() != "count");

    if !rows.is_empty()
        && rows.iter().all(|r| {
            r.as_object()
                .is_some_and(|o| o.len() == 1 && o.get("path").and_then(Value::as_str).is_some())
        })
    {
        for r in rows {
            lines.push(label(r["path"].as_str().unwrap()));
        }
    } else if let Some(key) = non_count_key.filter(|_| {
        rows.iter().all(|r| {
            r.as_object().is_some_and(|o| {
                o.len() == 2
                    && o.contains_key(non_count_key.unwrap().as_str())
                    && o.get("count").is_some_and(Value::is_number)
            })
        })
    }) {
        lines.push(format!("count  {}", label(key)));
        for r in rows {
            let val = if key == "path" {
                r.get("path")
                    .and_then(Value::as_str)
                    .map(label)
                    .unwrap_or_else(|| r[key].to_string())
            } else {
                r[key].to_string()
            };
            lines.push(format!("{}  {val}", r["count"]));
        }
    } else if rows.len() == 1
        && rows[0]
            .as_object()
            .is_some_and(|o| o.len() == 1 && o.get("count").is_some_and(Value::is_number))
    {
        lines.push(format!("count={}", rows[0]["count"]));
    } else if !rows.is_empty()
        && steps.len() == 1
        && source["op"] == "history"
        && rows.iter().all(|r| {
            r.get("batch").and_then(Value::as_u64).is_some()
                && r.get("files").and_then(Value::as_array).is_some()
                && r.get("reason").and_then(Value::as_str).is_some()
        })
    {
        for r in rows {
            let mut origin = vec![label(r.get("actor").and_then(Value::as_str).unwrap_or(""))];
            if let Some(dsh) = r.get("dsh").and_then(Value::as_object) {
                if let Some(an) = dsh.get("agentName").and_then(Value::as_str) {
                    if Some(an) != r.get("actor").and_then(Value::as_str) {
                        origin.push(format!("agent={}", label(an)));
                    }
                }
                if let Some(pa) = dsh.get("parentAgentName").and_then(Value::as_str) {
                    origin.push(format!("parent={}", label(pa)));
                }
                if let Some(tid) = dsh.get("teamId").and_then(Value::as_str) {
                    origin.push(format!("team={}", label(tid)));
                }
                if let Some(task_id) = dsh
                    .get("task")
                    .and_then(|t| t.get("id"))
                    .and_then(Value::as_str)
                {
                    origin.push(format!("task={}", label(task_id)));
                }
            }
            let reverted = r
                .get("reverted")
                .and_then(Value::as_u64)
                .map(|b| format!(" reverts #{b}"))
                .unwrap_or_default();
            let ts = r
                .get("ts")
                .and_then(Value::as_u64)
                .map(format_iso_millis)
                .unwrap_or_default();
            let kind = r.get("kind").and_then(Value::as_str).unwrap_or("edit");
            let reason = inline_text(r["reason"].as_str().unwrap_or(""));
            lines.push(format!(
                "#{} {ts} {kind} {}{reverted} {reason}",
                r["batch"],
                origin.join(" ")
            ));
            let files_str: Vec<String> = r["files"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .map(label)
                .collect();
            lines.push(format!("  {}", files_str.join(", ")));
        }
    } else if rows.len() > 1
        && !first_keys.is_empty()
        && rows.iter().all(|r| {
            r.as_object()
                .is_some_and(|o| o.len() == first_keys.len() && first_keys.iter().zip(o.keys()).all(|(a, b)| a == b))
        })
    {
        lines.push(serde_json::to_string(&first_keys).ok()?);
        for r in rows {
            let obj = r.as_object().unwrap();
            let vals: Vec<&Value> = first_keys.iter().map(|k| &obj[k]).collect();
            lines.push(serde_json::to_string(&vals).ok()?);
        }
    } else {
        for r in rows {
            lines.push(r.to_string());
        }
    }

    if steps.iter().any(QueryStep::has_cursor_or_limit) {
        flags.push("scoped result".to_string());
    }
    let mut uniq_flags = Vec::new();
    let mut seen = HashSet::new();
    for f in flags {
        if seen.insert(f.clone()) {
            uniq_flags.push(f);
        }
    }
    lines.push(format!(
        "[{} rows · {}]",
        value["count"],
        uniq_flags.join(" · ")
    ));
    lines.extend(notes);
    Some(lines.join("\n"))
}

/// Group consecutive rows that share identical `path`/`revision`/`evidence`
/// metadata when falling back to JSON rendering.
fn group_json_rows(value: &Value, original: &str) -> String {
    let Some(obj) = value.as_object() else {
        return original.to_string();
    };
    let Some(items) = obj.get("items").and_then(Value::as_array) else {
        return original.to_string();
    };
    if !original.starts_with('{')
        || items.len() < 2
        || obj.contains_key("common")
        || obj.contains_key("groups")
    {
        return original.to_string();
    }
    const SHARED: [&str; 3] = ["path", "revision", "evidence"];
    let mut groups: Vec<(Map<String, Value>, Vec<Value>)> = Vec::new();
    for row in items {
        let Some(ro) = row.as_object() else {
            return original.to_string();
        };
        if ro.get("path").and_then(Value::as_str).is_none() {
            return original.to_string();
        }
        let mut common = Map::new();
        for key in SHARED {
            if let Some(v) = ro.get(key) {
                let Some(s) = v.as_str() else {
                    return original.to_string();
                };
                common.insert(key.to_string(), Value::String(s.to_string()));
            }
        }
        let mut fields = Map::new();
        for (k, v) in ro {
            if !SHARED.contains(&k.as_str()) {
                fields.insert(k.clone(), v.clone());
            }
        }
        if fields.is_empty() {
            return original.to_string();
        }
        if let Some((last_common, last_items)) = groups.last_mut() {
            if *last_common == common {
                last_items.push(Value::Object(fields));
                continue;
            }
        }
        groups.push((common, vec![Value::Object(fields)]));
    }
    if groups.len() == items.len() {
        return original.to_string();
    }
    let mut page = obj.clone();
    page.remove("items");
    if groups.len() == 1 {
        let (common, gitems) = groups.into_iter().next().unwrap();
        page.insert("common".into(), Value::Object(common));
        page.insert("items".into(), Value::Array(gitems));
    } else {
        let gval: Vec<Value> = groups
            .into_iter()
            .map(|(common, gitems)| json!({ "common": common, "items": gitems }))
            .collect();
        page.insert("groups".into(), Value::Array(gval));
    }
    let compact = Value::Object(page).to_string();
    if compact.len() + 48 < original.len() {
        compact
    } else {
        original.to_string()
    }
}

/// Produce the final compact model-facing string for any `forge_query` result.
pub fn render_query(steps: &[QueryStep], value: &Value, original: String) -> String {
    let sources = value.get("sources").and_then(Value::as_array);
    let (Some(sources), Some(_items)) = (sources, value.get("items").and_then(Value::as_array))
    else {
        return original;
    };
    if sources.is_empty() {
        return original;
    }
    let first = &sources[0];
    let last = sources.last().unwrap();
    let first_op = first.get("op").and_then(Value::as_str).unwrap_or("");
    let last_op = last.get("op").and_then(Value::as_str).unwrap_or("");

    let candidate = if steps.len() == 1 && first_op == "read" {
        render_read(value, &original)
    } else if steps.len() == 1 && first_op == "stat" {
        render_stat(value)
    } else if steps.len() == 1 && first_op == "diagnostics" {
        render_diagnostics(value)
    } else if steps.len() == 1 && matches!(first_op, "unit" | "unitCallers" | "slice") {
        render_static_query(value, first)
    } else if matches!(last_op, "dependencies" | "dependents" | "impact" | "pathBetween")
        && steps
            .iter()
            .all(|s| matches!(s, QueryStep::Graph { .. } | QueryStep::Traversal { .. }))
    {
        render_traversal(value, last)
    } else if let Some(QueryStep::Outline { detail, .. } | QueryStep::Symbols(SymbolSpec {
        view: SymbolView::Outline { detail, .. }, ..
    })) = steps.last() {
        render_outline(value, *detail == OutlineDetail::Full)
    } else if steps.len() == 1 && matches!(first_op, "symbols" | "refs") {
        render_symbols(value, first)
    } else if sources.len() == 1
        && matches!(first_op, "search" | "files")
        && steps[1..].iter().all(|s| {
            matches!(
                s,
                QueryStep::Project(_)
                    | QueryStep::Filter(_)
                    | QueryStep::SortBy { .. }
                    | QueryStep::Distinct(_)
                    | QueryStep::Top { .. }
                    | QueryStep::Limit(_)
            )
        })
    {
        render_search(value, first, steps)
    } else if sources.len() == 1
        && first_op == "outline"
        && matches!(steps.last(), Some(QueryStep::Project(_)))
        && steps.iter().all(|s| {
            matches!(
                s,
                QueryStep::Outline { .. }
                    | QueryStep::Filter(_)
                    | QueryStep::Project(_)
                    | QueryStep::SortBy { .. }
            )
        })
        && !steps[0].has_cursor_or_limit()
    {
        if let Some(QueryStep::Project(fields)) = steps.last() {
            render_outline_projection(value, first, fields)
        } else {
            None
        }
    } else if matches!(first_op, "graph" | "bridges" | "history")
        || (matches!(first_op, "search" | "files" | "symbols" | "refs" | "outline")
            && steps.iter().any(|s| {
                matches!(
                    s,
                    QueryStep::GroupBy(_) | QueryStep::Count | QueryStep::Aggregate { .. }
                )
            }))
    {
        render_table(value, steps)
    } else {
        None
    };

    if let Some(compact) = candidate {
        if compact.len() < original.len() {
            return compact;
        }
    }
    group_json_rows(value, &original)
}

fn render_preview(
    edit: &Value,
    diff: &Value,
    notes: &[Value],
    files: &[Value],
    scope: &str,
    root: &str,
) -> Option<String> {
    let hunks = diff.get("hunks")?.as_array()?;
    let status = edit.get("status")?.as_str()?;
    let step_count = edit
        .get("wouldApply")
        .or_else(|| edit.get("count"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let head = format!(
        "[status={status} written=false] {step_count} steps, {} files",
        files.len()
    );
    let tail = match edit.get("capsuleId").and_then(Value::as_str) {
        Some(cid) => format!(
            ". Capsule expires in 15 minutes. Commit once with forge_ops commit(capsuleId={cid:?}, reason=\"...\")."
        ),
        None => ". No capsule issued.".to_string(),
    };
    let mut out = vec![format!("{head}{tail}")];
    if let Some(skipped) = edit.get("skipped").and_then(Value::as_u64) {
        if skipped > 0 {
            out.push(format!("Skipped {skipped} steps"));
        }
    }
    let known_paths: HashSet<&str> = files
        .iter()
        .filter_map(|f| f.get("path").and_then(Value::as_str))
        .collect();
    if hunks
        .iter()
        .any(|h| h.get("path").and_then(Value::as_str).is_none_or(|p| !known_paths.contains(p)))
    {
        return None;
    }
    for file in files {
        let path = file.get("path")?.as_str()?;
        let rev = file.get("revision").and_then(Value::as_str).unwrap_or("");
        let created = if file["created"] == true { " [create]" } else { "" };
        let unchanged = if file["changed"] == false {
            " [unchanged]"
        } else {
            ""
        };
        out.push(format!(
            "{} revision={}{created}{unchanged}",
            label(path),
            revisions::issue(scope, root, path, rev)
        ));
        for hunk in hunks {
            if hunk.get("path").and_then(Value::as_str) == Some(path) {
                if let Some(header) = hunk.get("header").and_then(Value::as_str) {
                    out.push(header.to_string());
                }
                if let Some(lines) = hunk.get("lines").and_then(Value::as_array) {
                    for part in lines {
                        let k = part.get("kind").and_then(Value::as_str).unwrap_or("");
                        let t = part.get("text").and_then(Value::as_str).unwrap_or("");
                        out.push(format!("{k}{t}"));
                    }
                }
            }
        }
    }
    if diff["complete"] != true {
        out.push(format!(
            "[Incomplete preview · {}/{} hunks. Narrow the selection before committing.]",
            hunks.len(),
            diff["total"]
        ));
    }
    for note in notes {
        let s = note.as_str().map(str::to_string).unwrap_or_else(|| note.to_string());
        if !s.starts_with("A one-time 15-minute") {
            out.push(s);
        }
    }
    Some(out.join("\n"))
}

fn literal_report(r: &Value) -> Option<String> {
    let obj = r.as_object()?;
    let reason = obj.get("reason")?.as_str()?;
    let count_str = reason
        .strip_suffix(" literal occurrence(s) replaced")
        .or_else(|| reason.strip_suffix(" literal occurrence replaced"))?;
    if count_str.is_empty() || !count_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if obj.get("op").and_then(Value::as_str) != Some("target")
        || obj.get("status").and_then(Value::as_str) != Some("applied")
    {
        return None;
    }
    if !obj.keys().all(|k| {
        matches!(
            k.as_str(),
            "index" | "op" | "status" | "symbol" | "originalRange" | "newRange" | "reason"
        )
    }) {
        return None;
    }
    let loc = |range: Option<&Value>| -> String {
        let Some(ro) = range.and_then(Value::as_object) else {
            return String::new();
        };
        let Some(s) = ro.get("start").and_then(Value::as_u64) else {
            return String::new();
        };
        let e = ro.get("end").and_then(Value::as_u64).unwrap_or(s);
        if s == e {
            format!(" L{s}")
        } else {
            format!(" L{s}-{e}")
        }
    };
    let before = loc(obj.get("originalRange"));
    let after = loc(obj.get("newRange"));
    let arrow = if !after.is_empty() && after != before {
        format!(" ->{after}")
    } else {
        String::new()
    };
    let sym = obj
        .get("symbol")
        .and_then(Value::as_str)
        .map(|s| format!(" {}", label(s)))
        .unwrap_or_default();
    Some(format!(
        "step {}{sym} {count_str} replaced{before}{arrow}",
        obj["index"]
    ))
}

/// Produce the final compact model-facing string for `forge_edit` / `forge_ops` edit receipts.
pub fn render_edit(
    edit: &Value,
    original: String,
    scope: &str,
    root: &str,
    receipt_diff: bool,
) -> String {
    if receipt_diff || scope.is_empty() {
        return original;
    }
    let Some(status) = edit.get("status").and_then(Value::as_str) else {
        return original;
    };
    let candidate = if matches!(status, "staged" | "preview") {
        let diff = edit.get("diff");
        let files = edit.get("files").and_then(Value::as_array);
        let notes = edit
            .get("notes")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        match (diff, files) {
            (Some(d), Some(f)) => render_preview(edit, d, notes, f, scope, root),
            _ => None,
        }
    } else if status == "ticket" {
        let ticket = edit.get("ticket").and_then(Value::as_str);
        let amb = edit.get("ambiguities").and_then(Value::as_array);
        if let (Some(ticket), Some(amb)) = (ticket, amb) {
            let mut out = vec![format!("[status=ticket written=false] ticket={ticket}")];
            for (gi, group) in amb.iter().enumerate() {
                let file = group
                    .get("path")
                    .or_else(|| group.get("file"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let step = group.get("step").and_then(Value::as_u64).unwrap_or(gi as u64);
                let tier = group
                    .get("tier")
                    .and_then(Value::as_str)
                    .map(|t| format!(" ({t})"))
                    .unwrap_or_default();
                out.push(format!("  {file} step {step}{tier}:"));
                if let Some(cands) = group.get("candidates").and_then(Value::as_array) {
                    for (ci, cand) in cands.iter().enumerate() {
                        let loc = match cand.get("start").and_then(Value::as_u64) {
                            Some(s) => match cand.get("end").and_then(Value::as_u64) {
                                Some(e) if e != s => format!("L{s}-{e}"),
                                _ => format!("L{s}"),
                            },
                            None => String::new(),
                        };
                        let sc = cand
                            .get("scope")
                            .and_then(Value::as_str)
                            .map(|s| format!(" in {}", label(s)))
                            .unwrap_or_default();
                        let txt = cand
                            .get("text")
                            .or_else(|| cand.get("preview"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(|s| format!("  {}", inline_text(s)))
                            .unwrap_or_default();
                        out.push(format!("    [{ci}] {loc}{sc}{txt}"));
                    }
                }
            }
            out.push(format!(
                "Resolve with forge_ops resolve(ticket={ticket:?}, choice=\"<index>\")"
            ));
            if let Some(notes) = edit.get("notes").and_then(Value::as_array) {
                let mut seen = HashSet::new();
                for n in notes {
                    let s = n.as_str().map(str::to_string).unwrap_or_else(|| n.to_string());
                    if seen.insert(s.clone()) {
                        out.push(s);
                    }
                }
            }
            Some(out.join("\n"))
        } else {
            None
        }
    } else if status == "ok"
        && edit["written"] == true
        && edit.get("batch").and_then(Value::as_u64).is_some()
        && edit.get("files").and_then(Value::as_array).is_some()
        && edit.get("diff").is_none()
        && edit.get("hunks").is_none()
        && edit.get("reason").is_none()
    {
        let files = edit["files"].as_array().unwrap();
        let batch = edit["batch"].as_u64().unwrap();
        let applied = edit.get("applied").and_then(Value::as_u64).unwrap_or(0);
        let skipped = edit.get("skipped").and_then(Value::as_u64).unwrap_or(0);
        let mut head = format!(
            "[status=ok written=true] batch #{batch} · {applied} applied{}",
            if skipped > 0 {
                format!(" · {skipped} skipped")
            } else {
                String::new()
            }
        );
        if let Some(matched) = edit.get("matched").and_then(Value::as_u64) {
            let fm = edit.get("filesMatched").and_then(Value::as_u64).unwrap_or(0);
            head.push_str(&format!(" · {matched} matches in {fm} files"));
        }
        let mut out = vec![head];
        let mut ok = true;
        for f in files {
            let (Some(p), Some(rev)) = (
                f.get("path").and_then(Value::as_str),
                f.get("revision").and_then(Value::as_str),
            ) else {
                ok = false;
                break;
            };
            let created = if f["created"] == true { " [created]" } else { "" };
            let unchanged = if f["changed"] == false {
                " [unchanged]"
            } else {
                ""
            };
            out.push(format!(
                "{} revision={}{created}{unchanged}",
                label(p),
                revisions::issue(scope, root, p, rev)
            ));
        }
        if ok {
            if let Some(reports) = edit.get("reports").and_then(Value::as_array) {
                for r in reports {
                    if r.get("status").and_then(Value::as_str) != Some("applied")
                        || r.get("reason").is_some()
                        || r.get("drift").is_some()
                        || r["indentShifted"] == true
                        || r["anchorsPreserved"] == true
                    {
                        out.push(literal_report(r).unwrap_or_else(|| r.to_string()));
                    }
                }
            }
            if let Some(diags) = edit.get("diagnostics").and_then(Value::as_array) {
                for d in diags {
                    let loc: Vec<String> = ["path", "line", "column"]
                        .into_iter()
                        .filter_map(|k| {
                            d.get(k).filter(|v| !v.is_null()).map(|v| {
                                v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())
                            })
                        })
                        .collect();
                    let tag: Vec<&str> = [
                        d.get("tool")
                            .or_else(|| d.get("language"))
                            .and_then(Value::as_str),
                        d.get("rule").and_then(Value::as_str),
                        d.get("severity").and_then(Value::as_str),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    let msg = d.get("message").and_then(Value::as_str).unwrap_or("");
                    out.push(format!(
                        "diag {} {}: {}",
                        loc.join(":"),
                        tag.join(" "),
                        inline_text(msg)
                    ));
                }
            }
            if let Some(notes) = edit.get("notes").and_then(Value::as_array) {
                let mut seen = HashSet::new();
                for n in notes {
                    let s = n.as_str().map(str::to_string).unwrap_or_else(|| n.to_string());
                    if seen.insert(s.clone()) {
                        out.push(s);
                    }
                }
            }
            Some(out.join("\n"))
        } else {
            None
        }
    } else {
        None
    };

    match candidate {
        Some(compact) if compact.len() < original.len() => compact,
        _ => original,
    }
}

/// Format epoch milliseconds as an ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SS.mmmZ`)
/// without external date crates.
fn format_iso_millis(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let millis = ms % 1000;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    // Howard Hinnant's civil_from_days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_millis_formats_epoch_and_modern_dates() {
        assert_eq!(format_iso_millis(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_iso_millis(1_700_000_000_123), "2023-11-14T22:13:20.123Z");
    }

    #[test]
    fn query_handles_require_a_scope_and_a_successful_file_revision() {
        let digest = "a".repeat(64);
        let mut page = json!({
            "path": "a.ts", "revision": digest, "snapshot": "f".repeat(64),
            "items": [
                { "path": "a.ts", "revision": digest },
                { "path": "failed.ts", "revision": digest, "error": "unavailable" },
                { "path": "missing.ts", "revision": "absent" },
                { "path": "", "revision": digest },
                { "path": "other.ts", "snapshot": digest },
                { "revision": digest }
            ]
        });
        let original = page.clone();
        attach_rev_handles(&mut page, "", "/repo");
        assert_eq!(page, original);
        attach_rev_handles(&mut page, "compact-page:test", "/repo");
        let handle = page.as_object_mut().unwrap().remove("revHandle").unwrap();
        assert_eq!(page["items"][0].as_object_mut().unwrap().remove("revHandle"), Some(handle));
        assert_eq!(page, original);
    }

    #[test]
    fn render_stat_shortens_revisions() {
        let scope = "compact-stat:test";
        let digest = "b".repeat(64);
        let mut value = json!({
            "items": [{ "path": "src/a.ts", "exists": true, "bytes": 42, "revision": digest, "readonly": false }],
            "count": 1,
            "complete": true,
            "notes": [],
            "sources": [{ "op": "stat" }]
        });
        let steps = crate::dsl::parse_query(r#"stat("src/a.ts")"#).unwrap();
        attach_rev_handles(&mut value, scope, "/repo");
        let handle = value["items"][0]["revHandle"].as_str().unwrap();
        assert_eq!(revisions::resolve(scope, "/repo", "src/a.ts", handle).unwrap(), digest);
        // A rendering pass must not issue a second handle or revive a disposed scope.
        revisions::forget(scope);
        let out = render_query(&steps, &value, value.to_string());
        assert_eq!(out, format!("src/a.ts exists=true bytes=42 revision={handle}"));
        assert!(!out.contains(&digest));
        assert_eq!(value["items"][0]["revision"], digest);
        assert!(revisions::resolve(scope, "/repo", "src/a.ts", handle).is_err());
    }
}
