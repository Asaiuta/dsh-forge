//! Dispatch one read surface without changing text/batch cursor contracts.
use crate::{budget::V2Error, documents_v2, read_v2, v2::CursorStore};
use serde_json::Value;
use std::path::Path;

pub fn read(
    req: &Value,
    cursors: &mut CursorStore,
    batch_budget: crate::budget::BatchBudget,
) -> Result<(Value, String), V2Error> {
    let format = match req.get("format") {
        None | Some(Value::Null) => "auto",
        Some(Value::String(value)) => value.as_str(),
        _ => {
            return Err(V2Error::eparam(
                "format must be a string",
                "use auto, text, hex, binary, csv, tsv, docx, xlsx or pdf",
            ))
        }
    };
    if !["auto", "text", "hex", "binary", "csv", "tsv", "docx", "xlsx", "pdf"].contains(&format) {
        return Err(V2Error::eparam(
            "unsupported read format",
            "use auto, text, hex, binary, csv, tsv, docx, xlsx or pdf",
        ));
    }
    let batch = req.get("files").is_some() || req.get("cursor").is_some();
    if batch && !["auto", "text"].contains(&format) {
        return Err(V2Error::eparam(
            "files/cursor reads select UTF-8 text or symbols",
            "read documents, binary or hex with a single path",
        ));
    }
    let path = req.get("path").and_then(Value::as_str).unwrap_or("");
    let extension = Path::new(path)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let selected = if format == "auto" {
        if !batch && ["csv", "tsv", "docx", "xlsx", "pdf"].contains(&extension.as_str()) {
            extension.as_str()
        } else {
            "text"
        }
    } else {
        format
    };
    if selected != "xlsx" && req.get("sheet").is_some() {
        return Err(V2Error::eparam("sheet requires an xlsx workbook", "use a sheet name or 1-based sheet index"));
    }
    if selected == "binary" {
        if req.get("symbol").is_some() || req.get("#").is_some() || req.get("view").is_some() || req.get("tail").is_some() {
            return Err(V2Error::eparam(
                "binary inspection does not accept symbol, view or tail",
                r#"use read("app.exe", format="binary", offset=1, limit=10)"#,
            ));
        }
        let root = req.get("root").and_then(Value::as_str).unwrap_or("");
        let offset = match req.get("offset") {
            None | Some(Value::Null) => 1usize,
            Some(v) => v.as_u64().filter(|n| *n >= 1).ok_or_else(|| {
                V2Error::eparam("offset must be a positive integer", "use 1-based offset >= 1")
            })? as usize,
        };
        let limit = match req.get("limit") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_u64().filter(|n| *n >= 1).ok_or_else(|| {
                V2Error::eparam("limit must be a positive integer", "use limit >= 1")
            })? as usize),
        };
        let revision = match req.get("revision") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_str().filter(|s| {
                s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
            }).ok_or_else(|| V2Error::eparam(
                "binary revision must be a SHA-256 digest",
                "use the revision returned by the previous binary read",
            ))?),
        };
        return crate::binary::inspect(Path::new(path), root, offset, limit, revision);
    }
    let mut forwarded = req.clone();
    let args = forwarded
        .as_object_mut()
        .ok_or_else(|| V2Error::eparam("read request must be an object", "pass a read request"))?;
    if !["csv", "tsv"].contains(&selected)
        && ["encoding", "header"]
            .iter()
            .any(|field| req.get(field).is_some_and(|value| !value.is_null()))
    {
        return Err(V2Error::eparam(
            "encoding and headerMode apply to CSV/TSV reads",
            r#"omit table options or use read("a.csv", format="csv") or read("a.tsv", format="tsv")"#,
        ));
    }
    if ["csv", "tsv", "docx", "xlsx", "pdf"].contains(&selected) {
        if req.get("symbol").is_some() || req.get("#").is_some() || req.get("view").is_some() || req.get("tail").is_some() {
            return Err(V2Error::eparam(
                "document reads do not accept symbol or view",
                r#"use read("a.csv", format="text") for raw source or read("a.csv", format="hex") for bytes"#,
            ));
        }
        args.insert("format".into(), Value::String(selected.into()));
        return documents_v2::read_document(&forwarded);
    }
    if req
        .get("charOffset")
        .is_some_and(|value| value.as_u64() != Some(0))
    {
        return Err(V2Error::eparam(
            "charOffset is a document continuation coordinate",
            "use offset/limit for text or hex",
        ));
    }
    if req.get("revision").is_some() {
        return Err(V2Error::eparam("read revision is a document continuation guard", "omit revision for text or hex"));
    }
    for field in ["format", "encoding", "header", "charOffset"] {
        args.remove(field);
    }
    if selected == "hex" {
        args.insert("view".into(), Value::String("hex".into()));
    }
    read_v2::read(&forwarded, cursors, batch_budget)
}
