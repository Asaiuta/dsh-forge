//! Bounded document projections for forge_query read. Parsing is delegated to csv,
//! quick-xml/zip and lopdf (all permissively licensed dependencies). Coordinates
//! refer to source records/paragraphs/pages, not rendered layout or OCR.
mod xlsx;
use crate::budget::{json_bytes, response_bytes, V2Error};
use crate::guard::sha256_hex;
use encoding_rs::{UTF_16BE, UTF_16LE};
use quick_xml::{events::Event, name::ResolveResult, reader::NsReader};
use serde_json::{json, Value};
use std::io::{Cursor, Read};
use std::path::Path;

const INPUT_BYTES: u64 = 32 * 1024 * 1024;
const XML_BYTES: u64 = 64 * 1024 * 1024;
const OUTPUT_BYTES: usize = 64 * 1024;
const PDF_STREAM_BYTES: usize = 64 * 1024 * 1024;
const WORD_NS: &[u8] = b"http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const STRICT_WORD_NS: &[u8] = b"http://purl.oclc.org/ooxml/wordprocessingml/main";

fn document_error(format: &str, error: impl std::fmt::Display) -> V2Error {
    V2Error::eparam(format!("cannot read {format}: {error}"), "check the file format and encoding; encrypted or image-only PDFs need a dedicated reader/OCR")
}

fn number(
    req: &Value,
    key: &str,
    default: usize,
    max: usize,
    allow_zero: bool,
) -> Result<usize, V2Error> {
    let n = match req.get(key) {
        None | Some(Value::Null) => default,
        Some(value) => value
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| {
                V2Error::eparam(
                    format!("{key} must be an integer"),
                    "use the continuation coordinates from the preceding page",
                )
            })?,
    };
    if (!allow_zero && n == 0) || n > max {
        return Err(V2Error::eparam(
            format!("{key} must be {}..={max}", usize::from(!allow_zero)),
            "offset is 1-based; charOffset is a 0-based Unicode character index",
        ));
    }
    Ok(n)
}

fn decode(bytes: &[u8], requested: Option<&str>) -> Result<(String, &'static str), V2Error> {
    let bom = if bytes.starts_with(&[0xff, 0xfe]) {
        Some("utf-16le")
    } else if bytes.starts_with(&[0xfe, 0xff]) {
        Some("utf-16be")
    } else if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
        Some("utf-8")
    } else {
        None
    };
    let encoding = requested.or(bom).unwrap_or("utf-8");
    if bom.is_some_and(|seen| seen != encoding) {
        return Err(document_error(
            "text",
            "encoding conflicts with the byte-order mark",
        ));
    }
    let text = match encoding {
        "utf-8" => std::str::from_utf8(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes))
            .map(str::to_owned)
            .map_err(|e| document_error("UTF-8", e))?,
        "utf-16le" | "utf-16be" => {
            let data = if bom.is_some() { &bytes[2..] } else { bytes };
            let decoder = if encoding == "utf-16le" {
                UTF_16LE
            } else {
                UTF_16BE
            };
            decoder
                .decode_without_bom_handling_and_without_replacement(data)
                .ok_or_else(|| document_error(encoding, "invalid UTF-16 sequence"))?
                .into_owned()
        }
        _ => {
            return Err(document_error(
                "text",
                "encoding must be utf-8, utf-16le or utf-16be",
            ))
        }
    };
    let label = match encoding {
        "utf-16le" => "utf-16le",
        "utf-16be" => "utf-16be",
        _ => "utf-8",
    };
    Ok((text, label))
}

/// All records use 1-based coordinates. Oversized records become JSON fragments:
/// concatenate item.text in charOffset order, then JSON.parse once recordComplete.
/// That preserves huge cells/pages without repeating a huge cells/runs field.
struct Page {
    start: usize,
    limit: usize,
    char_offset: usize,
    total: usize,
    items: Vec<Value>,
    lines: Vec<String>,
    used: usize,
    capacity: usize,
    next: Option<(usize, usize)>,
    stopped: bool,
}

impl Page {
    fn new(req: &Value, limit_max: usize) -> Result<Self, V2Error> {
        Ok(Self {
            start: number(req, "offset", 1, usize::MAX - 1, false)?,
            limit: number(
                req,
                "limit",
                if limit_max == 100 { 10 } else { 200 },
                limit_max,
                false,
            )?,
            char_offset: number(req, "charOffset", 0, usize::MAX - 1, true)?,
            total: 0,
            items: Vec::new(),
            lines: Vec::new(),
            used: 0,
            capacity: OUTPUT_BYTES - 4096,
            next: None,
            stopped: false,
        })
    }

    fn reserve(&mut self, base: &Value, prefix: &str) -> Result<(), V2Error> {
        let overhead = json_bytes(base) + prefix.len() + 1024;
        if overhead >= OUTPUT_BYTES / 2 {
            return Err(V2Error::epage("document metadata exceeds the output budget", "for a very large table header use header=false, so the header is a paged data record"));
        }
        self.capacity = OUTPUT_BYTES - overhead;
        Ok(())
    }

    fn record(&mut self, item: Value) -> Result<(), V2Error> {
        self.total += 1;
        let index = self.total;
        if index < self.start || self.stopped {
            return Ok(());
        }
        if self.items.len() >= self.limit {
            self.next = Some((index, 0));
            self.stopped = true;
            return Ok(());
        }
        let rendered = render_record(&item);
        let cost = json_bytes(&item) + rendered.len() + 4;
        if self.char_offset == 0 && self.used + cost <= self.capacity {
            self.used += cost;
            self.items.push(item);
            self.lines.push(rendered);
            return Ok(());
        }
        if !self.items.is_empty() {
            self.next = Some((index, 0));
            self.stopped = true;
            return Ok(());
        }
        let serialized = serde_json::to_string(&item).expect("JSON value is serializable");
        let total_chars = serialized.chars().count();
        let from = self.char_offset;
        if from >= total_chars {
            return Err(V2Error::eparam(
                "charOffset is past the end of this record",
                "use nextCharOffset with the unchanged offset/format/encoding/header and revision",
            ));
        }
        let from_byte = serialized
            .char_indices()
            .nth(from)
            .map(|(byte, _)| byte)
            .unwrap_or(serialized.len());
        let tail = &serialized[from_byte..];
        let mut boundaries: Vec<usize> = tail
            .char_indices()
            .take(self.capacity + 1)
            .map(|(byte, _)| byte)
            .collect();
        if total_chars - from <= self.capacity {
            boundaries.push(tail.len());
        }
        let make = |end: usize| {
            json!({
                "index": index, "recordEncoding": "json", "charOffset": from, "charEnd": end,
                "recordComplete": end == total_chars, "text": &tail[..boundaries[end - from]],
            })
        };
        let mut low = from + 1;
        let mut high = from + boundaries.len() - 1;
        let mut best = from;
        while low <= high {
            let middle = low + (high - low) / 2;
            let fragment = make(middle);
            if json_bytes(&fragment) + render_record(&fragment).len() + 4 <= self.capacity {
                best = middle;
                low = middle + 1;
            } else {
                high = middle - 1;
            }
        }
        if best == from {
            return Err(V2Error::epage(
                "one document character does not fit the output budget",
                "reduce document metadata or use header=false",
            ));
        }
        let fragment = make(best);
        self.lines.push(render_record(&fragment));
        self.items.push(fragment);
        self.next = Some(if best == total_chars {
            (index + 1, 0)
        } else {
            (index, best)
        });
        self.stopped = true;
        Ok(())
    }

    fn finish(self, mut base: Value, prefix: String) -> Result<(Value, String), V2Error> {
        if self.char_offset > 0 && self.start > self.total {
            return Err(V2Error::eparam(
                "offset is past the last document record",
                "restart from offset=1 without charOffset",
            ));
        }
        let next = self.next.filter(|(index, _)| *index <= self.total);
        let complete = next.is_none();
        base["items"] = Value::Array(self.items);
        base["total"] = json!(self.total);
        base["complete"] = json!(complete);
        if let Some((index, chars)) = next {
            base["nextOffset"] = json!(index);
            if chars != 0 {
                base["nextCharOffset"] = json!(chars);
            }
        }
        let mut rendered = prefix;
        if !self.lines.is_empty() {
            rendered.push('\n');
            rendered.push_str(&self.lines.join("\n"));
        }
        rendered.push_str(&format!("\n[total={} complete={complete}", self.total));
        if let Some((index, chars)) = next {
            rendered.push_str(&format!(" nextOffset={index} nextCharOffset={chars}"));
        }
        rendered.push(']');
        if response_bytes(&base, &rendered) > OUTPUT_BYTES {
            return Err(V2Error::epage(
                "document output exceeded 64 KiB",
                "reduce limit or use header=false",
            ));
        }
        Ok((base, rendered))
    }
}

fn render_record(item: &Value) -> String {
    if item.get("recordEncoding").is_some() {
        format!(
            "record {} chars {}..{}{}: {}",
            item["index"],
            item["charOffset"],
            item["charEnd"],
            if item["recordComplete"] == true {
                " (JSON fragment end)"
            } else {
                " (JSON fragment)"
            },
            item["text"].as_str().unwrap_or("")
        )
    } else if let Some(cells) = item.get("cells") {
        format!("row {}: {cells}", item["row"])
    } else {
        let location = if item.get("page").is_some() {
            format!("page {}", item["page"])
        } else if item.get("table").is_some() {
            format!(
                "paragraph {} [table {} row {} cell {}]",
                item["block"], item["table"], item["row"], item["cell"]
            )
        } else {
            format!("paragraph {}", item["block"])
        };
        format!("{location}: {}", item["text"].as_str().unwrap_or(""))
    }
}

/// CSV/TSV: the csv crate owns quoting and escaped/multiline fields. Values stay
/// lexical strings, including duplicate/empty headers and leading zeroes.
fn read_table(
    bytes: &[u8],
    req: &Value,
    format: &str,
    base: &mut Value,
    page: &mut Page,
    prefix: &mut String,
) -> Result<(), V2Error> {
    let (text, encoding) = decode(bytes, req.get("encoding").and_then(Value::as_str))?;
    let header = match req.get("header") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(v)) => *v,
        _ => return Err(document_error(format, "header must be a boolean")),
    };
    base["encoding"] = json!(encoding);
    base["header"] = json!(header);
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(if format == "tsv" { b'\t' } else { b',' })
        .has_headers(false)
        .flexible(true)
        .from_reader(text.as_bytes());
    let mut record = csv::StringRecord::new();
    let mut first = true;
    let mut row = 0usize;
    let mut counted_until = 0usize;
    let mut physical_line = 1u64;
    while reader
        .read_record(&mut record)
        .map_err(|e| document_error(format, e))?
    {
        if first && header {
            base["columns"] = json!(record.iter().collect::<Vec<_>>());
            prefix.push_str(&format!("\ncolumns: {}", base["columns"]));
            page.reserve(base, prefix)?;
            first = false;
            continue;
        }
        first = false;
        row += 1;
        let raw_start = record.position().map(|p| p.byte() as usize).unwrap_or(0);
        let end_byte = (reader.position().byte() as usize).min(text.len());
        let source = text.as_bytes();
        // csv snapshots the next record position before consuming the LF of
        // the previous CRLF (and before skipped blank records). Derive physical
        // LF coordinates from source bytes instead of the parser's line field.
        let skipped = source[raw_start..end_byte]
            .iter()
            .take_while(|b| matches!(**b, b'\r' | b'\n'))
            .count();
        let start_byte = raw_start + skipped;
        physical_line += source[counted_until..start_byte]
            .iter()
            .filter(|b| **b == b'\n')
            .count() as u64;
        counted_until = start_byte;
        let span = &source[start_byte..end_byte];
        let content_len = span
            .iter()
            .rposition(|b| !matches!(*b, b'\r' | b'\n'))
            .map_or(0, |i| i + 1);
        let line_end =
            physical_line + span[..content_len].iter().filter(|b| **b == b'\n').count() as u64;
        page.record(json!({ "index": row, "row": row, "cells": record.iter().collect::<Vec<_>>(), "lineStart": physical_line, "lineEnd": line_end }))?;
    }
    if first && header {
        base["columns"] = json!([]);
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct TablePosition {
    table: usize,
    row: usize,
    cell: usize,
}

fn read_docx(bytes: &[u8], page: &mut Page) -> Result<(), V2Error> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| document_error("DOCX ZIP", e))?;
    let mut entry = archive
        .by_name("word/document.xml")
        .map_err(|e| document_error("DOCX", format!("word/document.xml is missing: {e}")))?;
    if entry.size() > XML_BYTES {
        return Err(V2Error::epage(
            "DOCX main XML exceeds 64 MiB",
            "split the document into smaller files",
        ));
    }
    let mut xml_bytes = Vec::new();
    (&mut entry)
        .take(XML_BYTES + 1)
        .read_to_end(&mut xml_bytes)
        .map_err(|e| document_error("DOCX ZIP", e))?;
    if xml_bytes.len() as u64 > XML_BYTES {
        return Err(V2Error::epage(
            "DOCX main XML expands beyond 64 MiB",
            "split the document into smaller files",
        ));
    }
    let (xml, _) = decode(&xml_bytes, None)?;
    read_word_xml(&xml, page)
}

fn read_word_xml(xml: &str, page: &mut Page) -> Result<(), V2Error> {
    let mut reader = NsReader::from_str(xml);
    reader.config_mut().expand_empty_elements = true;
    let mut in_body = false;
    let mut saw_body = false;
    let mut text_active = false;
    let mut paragraph: Option<(String, Option<TablePosition>)> = None;
    let mut tables: Vec<TablePosition> = Vec::new();
    let mut table_count = 0;
    let mut depth = 0usize;
    let mut skip_depth: Option<usize> = None;
    loop {
        let (namespace, event) = reader
            .read_resolved_event()
            .map_err(|e| document_error("DOCX XML", e))?;
        let word = matches!(namespace, ResolveResult::Bound(ns) if ns.as_ref() == WORD_NS || ns.as_ref() == STRICT_WORD_NS);
        match event {
            Event::Start(tag) => {
                depth += 1;
                if !word || skip_depth.is_some() {
                    continue;
                }
                match tag.local_name().as_ref() {
                    b"body" => {
                        in_body = true;
                        saw_body = true;
                    }
                    b"del" | b"txbxContent" if in_body => skip_depth = Some(depth),
                    b"tbl" if in_body => {
                        table_count += 1;
                        tables.push(TablePosition {
                            table: table_count,
                            row: 0,
                            cell: 0,
                        });
                    }
                    b"tr" if in_body => {
                        if let Some(pos) = tables.last_mut() {
                            pos.row += 1;
                            pos.cell = 0;
                        }
                    }
                    b"tc" if in_body => {
                        if let Some(pos) = tables.last_mut() {
                            pos.cell += 1;
                        }
                    }
                    b"p" if in_body => {
                        paragraph = Some((String::new(), tables.last().copied()));
                    }
                    b"t" if paragraph.is_some() => text_active = true,
                    b"tab" if paragraph.is_some() => paragraph.as_mut().unwrap().0.push('\t'),
                    b"br" | b"cr" if paragraph.is_some() => {
                        paragraph.as_mut().unwrap().0.push('\n')
                    }
                    _ => {}
                }
            }
            Event::End(tag) => {
                if skip_depth == Some(depth) {
                    skip_depth = None;
                } else if skip_depth.is_none() && word {
                    match tag.local_name().as_ref() {
                        b"body" => in_body = false,
                        b"tbl" => {
                            tables.pop();
                        }
                        b"t" => text_active = false,
                        b"p" if in_body => {
                            if let Some((text, table)) = paragraph.take() {
                                let index = page.total + 1;
                                let mut item = json!({ "index": index, "block": index, "type": "paragraph", "text": text });
                                if let Some(pos) = table {
                                    item["table"] = json!(pos.table);
                                    item["row"] = json!(pos.row);
                                    item["cell"] = json!(pos.cell);
                                }
                                page.record(item)?;
                            }
                        }
                        _ => {}
                    }
                }
                depth = depth.saturating_sub(1);
            }
            Event::Text(text) if text_active && skip_depth.is_none() => {
                if let Some((body, _)) = paragraph.as_mut() {
                    body.push_str(&text.unescape().map_err(|e| document_error("DOCX XML", e))?);
                }
            }
            Event::CData(text) if text_active && skip_depth.is_none() => {
                if let Some((body, _)) = paragraph.as_mut() {
                    body.push_str(&text.decode().map_err(|e| document_error("DOCX XML", e))?);
                }
            }
            Event::DocType(_) => return Err(document_error("DOCX XML", "DOCTYPE is unsupported")),
            Event::Eof => break,
            _ => {}
        }
    }
    if !saw_body || in_body || paragraph.is_some() || depth != 0 {
        return Err(document_error(
            "DOCX XML",
            "missing or incomplete Word main body",
        ));
    }
    Ok(())
}

fn read_pdf(bytes: &[u8], page: &mut Page) -> Result<(), V2Error> {
    let options = lopdf::LoadOptions::with_max_decompressed_size(PDF_STREAM_BYTES);
    let document = lopdf::Document::load_mem_with_options(bytes, options)
        .map_err(|e| document_error("PDF", e))?;
    if document.is_encrypted() {
        return Err(document_error(
            "PDF",
            "encrypted document; export a decrypted copy before reading",
        ));
    }
    let pages = document.get_pages();
    for (number, _) in pages {
        if (number as usize) < page.start || page.stopped {
            page.total += 1;
            continue;
        }
        let text = document
            .extract_text_with_limit(&[number], PDF_STREAM_BYTES)
            .map_err(|e| document_error("PDF text layer", format!("page {number}: {e}")))?;
        if text.len() > PDF_STREAM_BYTES {
            return Err(V2Error::epage(
                format!("PDF page {number} text exceeds 64 MiB"),
                "split the PDF or export that page as text",
            ));
        }
        page.record(json!({ "index": number, "page": number, "text": text }))?;
    }
    Ok(())
}

/// Reads csv/tsv/docx/xlsx/pdf only; text and hex are routed by the caller.
pub fn read_document(req: &Value) -> Result<(Value, String), V2Error> {
    let raw = req
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| V2Error::eparam("path is required", "pass a document file path"))?;
    let root = req.get("root").and_then(Value::as_str).unwrap_or(".");
    let path = if Path::new(raw).is_absolute() {
        Path::new(raw).to_path_buf()
    } else {
        Path::new(root).join(raw)
    };
    let selected = req.get("format").and_then(Value::as_str).unwrap_or("auto");
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let format = if selected == "auto" {
        extension.as_str()
    } else {
        selected
    };
    if !matches!(format, "csv" | "tsv" | "docx" | "xlsx" | "pdf") {
        return Err(V2Error::eparam(
            "document format must be csv, tsv, docx, xlsx or pdf",
            r#"use read("a.txt", format="text") or read("a.bin", format="hex") for other files"#,
        ));
    }
    if matches!(format, "docx" | "xlsx" | "pdf")
        && (req.get("encoding").is_some() || req.get("header").is_some())
    {
        return Err(V2Error::eparam(
            "encoding/header are table options",
            "omit encoding and header for DOCX/PDF",
        ));
    }
    let mut file = std::fs::File::open(&path).map_err(|e| document_error(format, e))?;
    let meta = file.metadata().map_err(|e| document_error(format, e))?;
    if !meta.is_file() {
        return Err(document_error(format, "path is not a regular file"));
    }
    if meta.len() > INPUT_BYTES {
        return Err(V2Error::epage(
            "document exceeds 32 MiB",
            "split or export a smaller document",
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    (&mut file)
        .take(INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| document_error(format, e))?;
    if bytes.len() as u64 > INPUT_BYTES {
        return Err(V2Error::epage(
            "document grew beyond 32 MiB while reading",
            "retry with a stable smaller file",
        ));
    }
    let after = file.metadata().map_err(|e| document_error(format, e))?;
    let current = std::fs::metadata(&path).map_err(|_| {
        V2Error::erev(
            "document path changed while reading",
            "retry after the writer finishes",
        )
    })?;
    let stamp = |m: &std::fs::Metadata| (m.len(), m.modified().ok(), m.created().ok());
    let stable = bytes.len() as u64 == meta.len()
        && stamp(&meta) == stamp(&after)
        && stamp(&meta) == stamp(&current);
    #[cfg(unix)]
    let stable = {
        use std::os::unix::fs::MetadataExt;
        stable && meta.dev() == current.dev() && meta.ino() == current.ino()
    };
    if !stable {
        return Err(V2Error::erev(
            "document changed while reading",
            "retry after the writer finishes; restart paged reads at offset=1",
        ));
    }
    let revision = sha256_hex(&bytes);
    if let Some(expected) = req.get("revision").and_then(Value::as_str) {
        if expected != revision {
            return Err(V2Error::erev(
                "document changed between pages",
                "restart at offset=1 without charOffset",
            ));
        }
    }
    let display = path
        .strip_prefix(root)
        .unwrap_or(&path)
        .to_string_lossy()
        .replace('\\', "/");
    let notes = match format {
        "xlsx" => vec!["Sparse cells keyed by address. Formula values are cached, formulas are never evaluated. Dates retain their stored values. Offsets count physical row records."],
        "docx" => vec!["Main-body paragraphs and physical table/row/cell coordinates; excludes layout, headers, footers, notes, deleted text and text boxes."],
        "pdf" => vec!["PDF text layer in content order; not visual layout or OCR. Image-only pages may have empty text."],
        _ => vec!["Cells are lexical strings; no formula evaluation or type coercion. Offsets exclude the header when header=true."],
    };
    let mut base = json!({ "format": format, "path": display, "revision": revision, "bytes": bytes.len(), "items": [], "total": 0, "complete": false, "notes": notes });
    let mut prefix = format!(
        "{display} [{format}]\n[revision={revision}]\n{}",
        notes.join(" ")
    );
    let mut page = Page::new(req, if format == "pdf" { 100 } else { 1000 })?;
    page.reserve(&base, &prefix)?;
    match format {
        "csv" | "tsv" => read_table(&bytes, req, format, &mut base, &mut page, &mut prefix)?,
        "xlsx" => xlsx::read(&bytes, req, &mut base, &mut page, &mut prefix)?,
        "docx" => read_docx(&bytes, &mut page)?,
        "pdf" => read_pdf(&bytes, &mut page)?,
        _ => unreachable!(),
    }
    page.finish(base, prefix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fixture(extension: &str, bytes: &[u8]) -> std::path::PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let file = std::env::temp_dir().join(format!(
            "forge-document-{}-{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            extension
        ));
        std::fs::write(&file, bytes).unwrap();
        file
    }

    #[test]
    fn csv_multiline_utf16_and_header_coordinates() {
        let text = "name,note\r\n\"甲\",\"line 1\nline 2\"\r\nB,\"a\"\"b\"\r\n";
        for (format, little) in [("utf-16le", true), ("utf-16be", false)] {
            let mut bytes = if little {
                vec![0xff, 0xfe]
            } else {
                vec![0xfe, 0xff]
            };
            for c in text.encode_utf16() {
                bytes.extend_from_slice(&if little {
                    c.to_le_bytes()
                } else {
                    c.to_be_bytes()
                });
            }
            let file = fixture("csv", &bytes);
            let (value, rendered) = read_document(
                &json!({ "path": file, "format": "csv", "encoding": format, "limit": 1 }),
            )
            .unwrap();
            assert_eq!(value["revision"], sha256_hex(&bytes));
            assert_eq!(value["columns"], json!(["name", "note"]));
            assert_eq!(value["items"][0]["cells"], json!(["甲", "line 1\nline 2"]));
            assert_eq!(value["items"][0]["lineStart"], 2);
            assert_eq!(value["items"][0]["lineEnd"], 3);
            assert_eq!(value["total"], 2);
            assert_eq!(value["nextOffset"], 2);
            assert!(response_bytes(&value, &rendered) <= OUTPUT_BYTES);
            let (second, _) = read_document(&json!({ "path": file, "offset": 2 })).unwrap();
            assert_eq!(second["items"][0]["cells"][1], "a\"b");
            std::fs::remove_file(file).unwrap();
        }
        assert!(decode(&[0xff, 0xfe, 0x00, 0xd8], Some("utf-16le")).is_err());
        assert!(decode(&[0xff, 0xfe, 0x41, 0], Some("utf-16be")).is_err());
    }

    #[test]
    fn docx_body_unicode_whitespace_and_table_coordinates() {
        let xml = format!(
            r#"<x:document xmlns:x="{}"><x:body><x:p><x:r><x:t xml:space="preserve">  甲 &amp; B </x:t><x:tab/><x:t>tail</x:t></x:r></x:p><x:tbl><x:tr><x:tc><x:p><x:r><x:t>cell</x:t></x:r></x:p></x:tc></x:tr></x:tbl><x:p><x:del><x:r><x:delText>gone</x:delText></x:r></x:del><x:r><x:t>kept</x:t></x:r></x:p></x:body></x:document>"#,
            std::str::from_utf8(WORD_NS).unwrap()
        );
        let mut output = Cursor::new(Vec::new());
        {
            let mut archive = zip::ZipWriter::new(&mut output);
            archive
                .start_file(
                    "word/document.xml",
                    zip::write::FileOptions::default()
                        .compression_method(zip::CompressionMethod::Deflated),
                )
                .unwrap();
            archive.write_all(xml.as_bytes()).unwrap();
            archive.finish().unwrap();
        }
        let file = fixture("docx", output.get_ref());
        let (value, _) = read_document(&json!({ "path": file })).unwrap();
        assert_eq!(value["total"], 3);
        assert_eq!(value["items"][0]["text"], "  甲 & B \ttail");
        assert_eq!(value["items"][1]["table"], 1);
        assert_eq!(value["items"][1]["row"], 1);
        assert_eq!(value["items"][1]["cell"], 1);
        assert_eq!(value["items"][2]["text"], "kept");
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn large_csv_record_fragments_round_trip_without_lost_characters() {
        let text = format!("a\n\"{}\"\n", "甲\\\"".replace('"', "\"\"").repeat(12000));
        let file = fixture("csv", text.as_bytes());
        let mut offset = 1;
        let mut char_offset = 0;
        let mut fragments = String::new();
        let mut calls = 0;
        loop {
            let (value, rendered) = read_document(
                &json!({ "path": file, "offset": offset, "charOffset": char_offset }),
            )
            .unwrap();
            assert!(response_bytes(&value, &rendered) <= OUTPUT_BYTES);
            assert_eq!(value["items"][0]["recordEncoding"], "json");
            fragments.push_str(value["items"][0]["text"].as_str().unwrap());
            calls += 1;
            if value["complete"] == true {
                break;
            }
            offset = value["nextOffset"].as_u64().unwrap();
            char_offset = value["nextCharOffset"].as_u64().unwrap_or(0);
            assert!(calls < 100);
        }
        let record: Value = serde_json::from_str(&fragments).unwrap();
        assert_eq!(record["cells"][0], "甲\\\"".repeat(12000));
        assert!(calls > 1);
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn pdf_text_layer_pages_and_revision() {
        use lopdf::{
            content::{Content, Operation},
            dictionary, Document, Object, Stream,
        };
        let mut document = Document::with_version("1.5");
        let pages_id = document.new_object_id();
        let font_id = document.add_object(
            dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" },
        );
        let resources =
            document.add_object(dictionary! { "Font" => dictionary! { "F1" => font_id } });
        let mut kids = Vec::new();
        for text in ["First page", "Second page"] {
            let content = Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 12.into()]),
                    Operation::new("Tj", vec![Object::string_literal(text)]),
                    Operation::new("ET", vec![]),
                ],
            };
            let content_id =
                document.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
            let page_id = document.add_object(
                dictionary! { "Type" => "Page", "Parent" => pages_id, "Contents" => content_id },
            );
            kids.push(page_id.into());
        }
        document.objects.insert(pages_id, dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => 2, "Resources" => resources, "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()] }.into());
        let catalog = document.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        document.trailer.set("Root", catalog);
        document.compress();
        let mut bytes = Vec::new();
        document.save_to(&mut bytes).unwrap();
        let file = fixture("pdf", &bytes);
        let (value, rendered) =
            read_document(&json!({ "path": file, "offset": 2, "limit": 1 })).unwrap();
        assert_eq!(value["total"], 2);
        assert_eq!(value["complete"], true);
        assert_eq!(value["items"][0]["page"], 2);
        assert!(value["items"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Second page"));
        assert_eq!(value["revision"], sha256_hex(&bytes));
        assert!(response_bytes(&value, &rendered) <= OUTPUT_BYTES);
        std::fs::remove_file(file).unwrap();
    }
}
