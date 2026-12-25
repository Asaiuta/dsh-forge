//! Dispatch one read surface without changing text/batch cursor contracts.
use crate::{budget::V2Error, documents_v2, read_v2, v2::CursorStore};
use serde_json::Value;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReadFormat {
    Auto,
    Text,
    Hex,
    Binary,
    Csv,
    Tsv,
    Docx,
    Xlsx,
    Pdf,
}

pub struct FormatOptions {
    pub sheet: bool,
    pub table_options: bool,
    pub revision: bool,
    pub char_offset: bool,
}

impl ReadFormat {
    pub fn parse(value: Option<&Value>) -> Result<Self, V2Error> {
        use serde::Deserialize;
        let Some(value) = value else {
            return Ok(Self::Auto);
        };
        let hint = "use auto, text, hex, binary, csv, tsv, docx, xlsx or pdf";
        if !value.is_string() {
            return Err(V2Error::eparam("format must be a string", hint));
        }
        Self::deserialize(value).map_err(|_| V2Error::eparam("unsupported read format", hint))
    }

    pub fn select(self, path: &Path) -> Self {
        if self != Self::Auto {
            return self;
        }
        let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        match extension.to_ascii_lowercase().as_str() {
            "csv" => Self::Csv,
            "tsv" => Self::Tsv,
            "xlsx" => Self::Xlsx,
            "docx" => Self::Docx,
            "pdf" => Self::Pdf,
            _ => Self::Text,
        }
    }

    pub fn validate_options(self, options: FormatOptions) -> Result<(), V2Error> {
        let FormatOptions {
            sheet,
            table_options,
            revision,
            char_offset,
        } = options;
        if sheet && self != Self::Xlsx {
            return Err(V2Error::eparam(
                "sheet requires an xlsx workbook",
                "use a sheet name or 1-based sheet index",
            ));
        }
        if table_options && !matches!(self, Self::Csv | Self::Tsv) {
            return Err(V2Error::eparam(
                "encoding and headerMode apply to CSV/TSV reads",
                r#"omit table options or use read("a.csv", format="csv") or read("a.tsv", format="tsv")"#,
            ));
        }
        if matches!(self, Self::Text | Self::Hex) {
            if char_offset {
                return Err(V2Error::eparam(
                    "charOffset is a document continuation coordinate",
                    "use offset/limit for text or hex",
                ));
            }
            if revision {
                return Err(V2Error::eparam(
                    "read revision is a document continuation guard",
                    "omit revision for text or hex",
                ));
            }
        }
        Ok(())
    }
}

pub fn read(
    req: &Value,
    cursors: &mut CursorStore,
    batch_budget: crate::budget::BatchBudget,
) -> Result<(Value, String), V2Error> {
    let format = ReadFormat::parse(req.get("format").filter(|v| !v.is_null()))?;
    let batch = req.get("files").is_some() || req.get("cursor").is_some();
    let path = req.get("path").and_then(Value::as_str).unwrap_or("");
    let selected = if batch {
        if !matches!(format, ReadFormat::Auto | ReadFormat::Text) {
            return Err(V2Error::eparam(
                "files/cursor reads select UTF-8 text or symbols",
                "read documents, binary or hex with a single path",
            ));
        }
        ReadFormat::Text
    } else {
        format.select(Path::new(path))
    };
    selected.validate_options(FormatOptions {
        sheet: req.get("sheet").is_some(),
        table_options: ["encoding", "header"]
            .iter()
            .any(|field| req.get(field).is_some_and(|v| !v.is_null())),
        revision: req.get("revision").is_some(),
        char_offset: req.get("charOffset").is_some_and(|v| v.as_u64() != Some(0)),
    })?;
    if matches!(selected, ReadFormat::Text | ReadFormat::Hex) {
        let mut forwarded = req.clone();
        let args = forwarded.as_object_mut().ok_or_else(|| {
            V2Error::eparam("read request must be an object", "pass a read request")
        })?;
        for field in ["format", "encoding", "header", "charOffset"] {
            args.remove(field);
        }
        if selected == ReadFormat::Hex {
            args.insert("view".into(), Value::String("hex".into()));
        }
        return read_v2::read(&forwarded, cursors, batch_budget);
    }
    if ["symbol", "#", "view", "tail"]
        .iter()
        .any(|k| req.get(k).is_some())
    {
        return Err(V2Error::eparam(
            "document and binary reads do not accept symbol, view or tail",
            "use offset/limit",
        ));
    }
    if selected == ReadFormat::Binary {
        let root = req.get("root").and_then(Value::as_str).unwrap_or("");
        let offset = match req.get("offset") {
            None | Some(Value::Null) => 1usize,
            Some(v) => v.as_u64().filter(|n| *n >= 1).ok_or_else(|| {
                V2Error::eparam(
                    "offset must be a positive integer",
                    "use 1-based offset >= 1",
                )
            })? as usize,
        };
        let limit = match req.get("limit") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_u64().filter(|n| *n >= 1).ok_or_else(|| {
                V2Error::eparam("limit must be a positive integer", "use limit >= 1")
            })? as usize),
        };
        let revision = req
            .get("revision")
            .filter(|r| !r.is_null())
            .map(|r| r.as_str().unwrap_or_default());
        return read_binary(Path::new(path), root, offset, limit, revision);
    }
    let mut forwarded = req.clone();
    forwarded["format"] = serde_json::json!(selected);
    documents_v2::read_document(&forwarded)
}

pub fn read_binary(
    path: &Path,
    root: &str,
    offset: usize,
    limit: Option<usize>,
    revision: Option<&str>,
) -> Result<(Value, String), V2Error> {
    if revision.is_some_and(|r| !crate::revisions::is_sha256(r)) {
        return Err(V2Error::eparam(
            "binary revision must be a SHA-256 digest",
            "use the revision returned by the previous binary read",
        ));
    }
    crate::binary::inspect(path, root, offset, limit, revision)
}
