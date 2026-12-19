//! Dispatch one read surface without changing text/batch cursor contracts.
use crate::{budget::V2Error, documents_v2, read_v2, v2::CursorStore};
use serde_json::Value;
use std::path::Path;

pub fn read(req: &Value, cursors: &mut CursorStore) -> Result<(Value, String), V2Error> {
    let format = match req.get("format") {
        None | Some(Value::Null) => "auto",
        Some(Value::String(value)) => value.as_str(),
        _ => return Err(V2Error::eparam("format must be a string", "use auto, text, hex, csv, tsv, docx or pdf")),
    };
    if !["auto", "text", "hex", "csv", "tsv", "docx", "pdf"].contains(&format) {
        return Err(V2Error::eparam("unsupported read format", "use auto, text, hex, csv, tsv, docx or pdf"));
    }
    let batch = req.get("files").is_some() || req.get("cursor").is_some();
    if batch && !["auto", "text"].contains(&format) {
        return Err(V2Error::eparam("files/cursor reads select UTF-8 text or symbols", "read documents or hex with a single path"));
    }
    let path = req.get("path").and_then(Value::as_str).unwrap_or("");
    let extension = Path::new(path).extension().and_then(|value| value.to_str()).unwrap_or("").to_ascii_lowercase();
    let selected = if format == "auto" {
        if !batch && ["csv", "tsv", "docx", "pdf"].contains(&extension.as_str()) { extension.as_str() } else { "text" }
    } else { format };
    let mut forwarded = req.clone();
    let args = forwarded.as_object_mut().ok_or_else(|| V2Error::eparam("read request must be an object", "pass a read request"))?;
    if !["csv", "tsv"].contains(&selected)
        && ["encoding", "header"].iter().any(|field| req.get(field).is_some_and(|value| !value.is_null()))
    {
        return Err(V2Error::eparam("encoding and headerMode apply to CSV/TSV reads", "omit the table options or use format=csv or tsv"));
    }
    if ["csv", "tsv", "docx", "pdf"].contains(&selected) {
        if req.get("symbol").is_some() || req.get("#").is_some() || req.get("view").is_some() {
            return Err(V2Error::eparam("document reads do not accept symbol or view", "use format=text for raw source, or format=hex for bytes"));
        }
        args.insert("format".into(), Value::String(selected.into()));
        return documents_v2::read_document(&forwarded);
    }
    if req.get("charOffset").is_some_and(|value| value.as_u64() != Some(0)) {
        return Err(V2Error::eparam("charOffset is a document continuation coordinate", "use offset/limit for text or hex"));
    }
    for field in ["format", "encoding", "header", "charOffset"] { args.remove(field); }
    if selected == "hex" { args.insert("view".into(), Value::String("hex".into())); }
    read_v2::read(&forwarded, cursors)
}
