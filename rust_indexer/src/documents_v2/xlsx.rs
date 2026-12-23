//! Read a single OOXML worksheet. Preserve stored strings, coordinates and
//! cached formula values. Do not run macros, fetch links or expand sparse gaps.
use super::{decode, document_error, Page, V2Error, XML_BYTES};
use quick_xml::{
    events::{BytesStart, Event},
    Reader,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use zip::ZipArchive;

type Book<'a> = ZipArchive<Cursor<&'a [u8]>>;
fn invalid(reason: impl std::fmt::Display) -> V2Error {
    document_error("XLSX", reason)
}
fn limit() -> V2Error {
    V2Error::epage(
        "workbook XML or cell data exceeds the inspection limit",
        "export a smaller worksheet as CSV",
    )
}
fn part(book: &mut Book<'_>, name: &str, remaining: &mut u64, cap: u64) -> Result<String, V2Error> {
    let mut file = book.by_name(name).map_err(invalid)?;
    let max = cap.min(*remaining);
    if file.size() > max {
        return Err(limit());
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(invalid)?;
    if bytes.len() as u64 > max {
        return Err(limit());
    }
    *remaining -= bytes.len() as u64;
    Ok(decode(&bytes, None)?.0)
}
fn attr(tag: &BytesStart<'_>, key: &[u8]) -> Result<Option<String>, V2Error> {
    for attr in tag.attributes() {
        let attr = attr.map_err(invalid)?;
        if attr.key.local_name().as_ref() == key {
            return Ok(Some(attr.unescape_value().map_err(invalid)?.into_owned()));
        }
    }
    Ok(None)
}
fn xml_events(
    xml: &str,
    mut handle: impl FnMut(Event<'_>) -> Result<(), V2Error>,
) -> Result<(), V2Error> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().expand_empty_elements = true;
    let mut depth = 0u32;
    loop {
        let event = reader.read_event().map_err(invalid)?;
        match event {
            Event::Eof if depth == 0 => return Ok(()),
            Event::Eof | Event::DocType(_) => {
                return Err(invalid("invalid or unsupported worksheet XML"))
            }
            Event::Start(_) => {
                depth += 1;
                if depth > 128 {
                    return Err(limit());
                }
            }
            Event::End(_) => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| invalid("unexpected close tag"))?
            }
            _ => (),
        }
        handle(event)?;
    }
}
fn strings(xml: &str) -> Result<Vec<String>, V2Error> {
    let mut result = Vec::new();
    let mut text = String::new();
    let (mut inside, mut active, mut phonetic) = (false, false, false);
    xml_events(xml, |event| {
        match event {
            Event::Start(tag) => match tag.local_name().as_ref() {
                b"si" => inside = true,
                b"rPh" => phonetic = true,
                b"t" => active = inside && !phonetic,
                _ => (),
            },
            Event::Text(t) if active => text.push_str(&t.unescape().map_err(invalid)?),
            Event::CData(t) if active => text.push_str(&t.decode().map_err(invalid)?),
            Event::End(tag) => match tag.local_name().as_ref() {
                b"si" => {
                    inside = false;
                    result.push(std::mem::take(&mut text));
                }
                b"rPh" => phonetic = false,
                b"t" => active = false,
                _ => (),
            },
            _ => (),
        }
        if result.len() > 500_000 || text.len() > 256 * 1024 {
            return Err(limit());
        }
        Ok(())
    })?;
    Ok(result)
}

fn column(mut n: u32) -> String {
    let mut s = String::new();
    while n > 0 {
        n -= 1;
        s.insert(0, (b'A' + (n % 26) as u8) as char);
        n /= 26;
    }
    s
}
fn coordinate(raw: &str, row: u32) -> Option<u32> {
    let split = raw.bytes().position(|b| !b.is_ascii_uppercase())?;
    if !(1..=3).contains(&split) || raw[split..].parse::<u32>().ok()? != row {
        return None;
    }
    Some(
        raw[..split]
            .bytes()
            .fold(0u32, |n, b| 26 * n + u32::from(b - b'A' + 1)),
    )
}
fn worksheet(xml: &str, shared: &[String], page: &mut Page) -> Result<(), V2Error> {
    let (mut row, mut col) = (0u32, 0u32);
    let mut cells = Map::new();
    let (mut value, mut formula, mut kind) = (String::new(), String::new(), String::new());
    let (
        mut in_row,
        mut in_cell,
        mut in_value,
        mut in_formula,
        mut has_formula,
        mut data,
        mut saw_data,
        mut phonetic,
    ) = (false, false, false, false, false, false, false, false);
    let mut row_bytes = 0;
    let mut expanded = 0usize;
    xml_events(xml, |event| {
        match event {
            Event::Start(t) => match t.local_name().as_ref() {
                b"sheetData" => {
                    data = true;
                    saw_data = true;
                }
                b"row" if data => {
                    let n = attr(&t, b"r")?
                        .map(|r| r.parse::<u32>().map_err(invalid))
                        .transpose()?
                        .unwrap_or(row + 1);
                    if in_row || n <= row || n > 1_048_576 {
                        return Err(invalid("invalid row coordinate"));
                    }
                    row = n;
                    col = 0;
                    in_row = true;
                    row_bytes = 0;
                }
                b"c" if in_row => {
                    let n = match attr(&t, b"r")? {
                        Some(r) => {
                            coordinate(&r, row).ok_or_else(|| invalid("invalid cell address"))?
                        }
                        None => col + 1,
                    };
                    if in_cell || n <= col || n > 16384 {
                        return Err(invalid("invalid cell order"));
                    }
                    col = n;
                    in_cell = true;
                    kind = attr(&t, b"t")?.unwrap_or_else(|| "n".into());
                    value.clear();
                    formula.clear();
                    has_formula = false;
                }
                b"rPh" => phonetic = true,
                b"t" if in_cell && kind == "inlineStr" && !phonetic => in_value = true,
                b"v" if in_cell => in_value = true,
                b"f" if in_cell => {
                    in_formula = true;
                    has_formula = true;
                }
                _ => (),
            },
            Event::Text(text) if in_cell && (in_value || in_formula) => {
                let target = if in_formula { &mut formula } else { &mut value };
                target.push_str(&text.unescape().map_err(invalid)?);
            }
            Event::CData(text) if in_cell && (in_value || in_formula) => {
                let target = if in_formula { &mut formula } else { &mut value };
                target.push_str(&text.decode().map_err(invalid)?);
            }
            Event::End(t) => match t.local_name().as_ref() {
                b"sheetData" => data = false,
                b"v" | b"t" => in_value = false,
                b"rPh" => phonetic = false,
                b"f" => in_formula = false,
                b"c" if in_cell => {
                    in_cell = false;
                    let content = if kind == "s" {
                        let trimmed = value.trim();
                        if trimmed.is_empty() {
                            ""
                        } else {
                            shared
                                .get(trimmed.parse::<usize>().map_err(invalid)?)
                                .ok_or_else(|| invalid("invalid shared string index"))?
                                .as_str()
                        }
                    } else {
                        value.as_str()
                    };
                    let size = content.len() + formula.len() + kind.len() + 32;
                    row_bytes += size;
                    expanded += size;
                    if row_bytes > 2 * 1024 * 1024 || expanded > 128 * 1024 * 1024 {
                        return Err(limit());
                    }
                    if !page.stopped && page.total + 1 >= page.start {
                        let mut cell = json!({"type":kind,"value":content});
                        if has_formula {
                            cell["formula"] = json!(formula);
                        }
                        cells.insert(format!("{}{row}", column(col)), cell);
                    }
                }
                b"row" if in_row => {
                    in_row = false;
                    let mut item = json!({"index":page.total+1,"row":row});
                    item["cells"] = Value::Object(std::mem::take(&mut cells));
                    page.record(item)?;
                }
                _ => (),
            },
            _ => (),
        }
        if value.len() + formula.len() > 512 * 1024 {
            return Err(limit());
        }
        Ok(())
    })?;
    if !saw_data {
        return Err(invalid("worksheet has no sheetData"));
    }
    Ok(())
}

fn resolve_target(target: &str) -> Option<String> {
    if target.is_empty()
        || target.ends_with('/')
        || target.contains([':', '\\', '\0'])
        || target.starts_with("//")
    {
        return None;
    }
    let (mut parts, rest) = if let Some(abs) = target.strip_prefix('/') {
        (Vec::new(), abs)
    } else {
        (vec!["xl"], target)
    };
    for segment in rest.split('/') {
        match segment {
            "" | "." => (),
            ".." => {
                parts.pop()?;
            }
            name => parts.push(name),
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

pub(super) fn read(
    bytes: &[u8],
    req: &Value,
    base: &mut Value,
    page: &mut Page,
    prefix: &mut String,
) -> Result<(), V2Error> {
    let mut book = ZipArchive::new(Cursor::new(bytes)).map_err(invalid)?;
    if book.len() > 4096 {
        return Err(limit());
    }
    let mut remaining = XML_BYTES;
    let mut sheets = Vec::new();
    let mut targets = BTreeMap::new();
    let mut shared = None;
    let manifest = part(&mut book, "xl/workbook.xml", &mut remaining, 1024 * 1024)?;
    xml_events(&manifest, |event| {
        if let Event::Start(t) = event {
            if t.local_name().as_ref() == b"sheet" {
                let name = attr(&t, b"name")?.ok_or_else(|| invalid("missing sheet name"))?;
                let rid = attr(&t, b"id")?.ok_or_else(|| invalid("missing sheet relationship"))?;
                if sheets.len() >= 256
                    || name.len() > 128
                    || name.is_empty()
                    || name.chars().any(char::is_control)
                {
                    return Err(limit());
                }
                sheets.push((name, rid));
            }
        }
        Ok(())
    })?;
    let rels = part(
        &mut book,
        "xl/_rels/workbook.xml.rels",
        &mut remaining,
        1024 * 1024,
    )?;
    xml_events(&rels, |event| {
        if let Event::Start(t) = event {
            if t.local_name().as_ref() != b"Relationship"
                || attr(&t, b"TargetMode")?.as_deref() == Some("External")
            {
                return Ok(());
            }
            let Some(target) = attr(&t, b"Target")? else {
                return Ok(());
            };
            let Some(path) = resolve_target(&target) else {
                return Ok(());
            };
            let kind = attr(&t, b"Type")?.unwrap_or_default();
            if kind.ends_with("/sharedStrings") {
                shared = Some(path);
            } else if kind.ends_with("/worksheet") {
                let id = attr(&t, b"Id")?.ok_or_else(|| invalid("missing relationship ID"))?;
                if targets.insert(id, path).is_some() {
                    return Err(invalid("duplicate sheet relationship"));
                }
            }
        }
        Ok(())
    })?;
    let selected = match req.get("sheet") {
        None => sheets.first(),
        Some(Value::String(s)) => sheets.iter().find(|(name, _)| name == s),
        Some(n) => n
            .as_u64()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| sheets.get(i as usize)),
    }
    .ok_or_else(|| invalid("sheet not found, use the sheet name or 1-based index"))?;
    let path = targets
        .get(&selected.1)
        .ok_or_else(|| invalid("missing or unsupported worksheet target"))?;
    base["sheet"] = json!(selected.0);
    base["sheets"] = json!(sheets.iter().map(|(name, _)| name).collect::<Vec<_>>());
    prefix.push_str(&format!(
        "\nsheets={} selected={}",
        base["sheets"], base["sheet"]
    ));
    page.reserve(base, prefix)?;
    let shared = if let Some(path) = shared {
        strings(&part(&mut book, &path, &mut remaining, 24 * 1024 * 1024)?)?
    } else {
        vec![]
    };
    let xml = part(&mut book, path, &mut remaining, XML_BYTES)?;
    worksheet(&xml, &shared, page)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn build_xlsx(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut output = Cursor::new(Vec::new());
        {
            let mut archive = zip::ZipWriter::new(&mut output);
            let options = zip::write::FileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, body) in entries {
                archive.start_file(*name, options).unwrap();
                archive.write_all(body.as_bytes()).unwrap();
            }
            archive.finish().unwrap();
        }
        output.into_inner()
    }

    fn read_sheet(bytes: &[u8], req: Value) -> Result<Vec<Value>, V2Error> {
        let mut base = json!({});
        let mut prefix = String::new();
        let mut page = Page::new(&req, 1000)?;
        read(bytes, &req, &mut base, &mut page, &mut prefix)?;
        Ok(page.items)
    }

    #[test]
    fn empty_shared_string_cell_reads_as_empty_string() {
        let workbook = r#"<workbook xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="S1" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
        let rels = r#"<Relationships><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/></Relationships>"#;
        let shared = r#"<sst><si><t>hello</t></si></sst>"#;
        let sheet = r#"<worksheet><sheetData><row r="1"><c r="A1" t="s"/><c r="B1" t="s"><v></v></c><c r="C1" t="s"><v>   </v></c><c r="D1" t="s"><v>0</v></c></row></sheetData></worksheet>"#;

        let bytes = build_xlsx(&[
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", rels),
            ("xl/sharedStrings.xml", shared),
            ("xl/worksheets/sheet1.xml", sheet),
        ]);
        let items = read_sheet(&bytes, json!({})).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["cells"]["A1"], json!({"type": "s", "value": ""}));
        assert_eq!(items[0]["cells"]["B1"], json!({"type": "s", "value": ""}));
        assert_eq!(items[0]["cells"]["C1"], json!({"type": "s", "value": ""}));
        assert_eq!(
            items[0]["cells"]["D1"],
            json!({"type": "s", "value": "hello"})
        );

        let no_shared_rels = r#"<Relationships><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#;
        let empty_only_sheet =
            r#"<worksheet><sheetData><row r="1"><c r="A1" t="s"/></row></sheetData></worksheet>"#;
        let no_shared_bytes = build_xlsx(&[
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", no_shared_rels),
            ("xl/worksheets/sheet1.xml", empty_only_sheet),
        ]);
        let items = read_sheet(&no_shared_bytes, json!({})).unwrap();
        assert_eq!(items[0]["cells"]["A1"], json!({"type": "s", "value": ""}));

        for bad in [
            r#"<worksheet><sheetData><row r="1"><c r="A1" t="s"><v>abc</v></c></row></sheetData></worksheet>"#,
            r#"<worksheet><sheetData><row r="1"><c r="A1" t="s"><v>5</v></c></row></sheetData></worksheet>"#,
        ] {
            let bad_bytes = build_xlsx(&[
                ("xl/workbook.xml", workbook),
                ("xl/_rels/workbook.xml.rels", rels),
                ("xl/sharedStrings.xml", shared),
                ("xl/worksheets/sheet1.xml", bad),
            ]);
            assert!(read_sheet(&bad_bytes, json!({})).is_err());
        }
    }

    #[test]
    fn resolve_target_normalizes_relative_parent_and_absolute_paths() {
        assert_eq!(
            resolve_target("worksheets/sheet1.xml").as_deref(),
            Some("xl/worksheets/sheet1.xml")
        );
        assert_eq!(
            resolve_target("./worksheets/sheet1.xml").as_deref(),
            Some("xl/worksheets/sheet1.xml")
        );
        assert_eq!(
            resolve_target("/xl/worksheets/sheet1.xml").as_deref(),
            Some("xl/worksheets/sheet1.xml")
        );
        assert_eq!(
            resolve_target("/xl/./worksheets/../worksheets/sheet1.xml").as_deref(),
            Some("xl/worksheets/sheet1.xml")
        );
        assert_eq!(
            resolve_target("../xl/worksheets/sheet1.xml").as_deref(),
            Some("xl/worksheets/sheet1.xml")
        );
        assert_eq!(
            resolve_target("../sharedStrings.xml").as_deref(),
            Some("sharedStrings.xml")
        );
        assert_eq!(
            resolve_target("./sharedStrings.xml").as_deref(),
            Some("xl/sharedStrings.xml")
        );

        for invalid_target in [
            "../../outside.xml",
            "/../xl/worksheets/sheet1.xml",
            "//evil/sheet1.xml",
            "https://evil/sheet1.xml",
            "worksheets\\sheet1.xml",
            "/",
            "..",
            "",
            "worksheets/",
        ] {
            assert_eq!(resolve_target(invalid_target), None, "{invalid_target}");
        }
    }

    #[test]
    fn workbook_rels_normalized_targets_for_worksheets_and_shared_strings() {
        let workbook = r#"<workbook xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Dot" sheetId="1" r:id="rId1"/><sheet name="Parent" sheetId="2" r:id="rId2"/><sheet name="Abs" sheetId="3" r:id="rId3"/></sheets></workbook>"#;
        let rels = r#"<Relationships>
            <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="./worksheets/sheet1.xml"/>
            <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="../xl/worksheets/sheet2.xml"/>
            <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="/xl/worksheets/sheet3.xml"/>
            <Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="./sharedStrings.xml"/>
        </Relationships>"#;
        let shared = r#"<sst><si><t>one</t></si><si><t>two</t></si><si><t>three</t></si></sst>"#;
        let s1 = r#"<worksheet><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c></row></sheetData></worksheet>"#;
        let s2 = r#"<worksheet><sheetData><row r="1"><c r="A1" t="s"><v>1</v></c></row></sheetData></worksheet>"#;
        let s3 = r#"<worksheet><sheetData><row r="1"><c r="A1" t="s"><v>2</v></c></row></sheetData></worksheet>"#;

        let bytes = build_xlsx(&[
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", rels),
            ("xl/sharedStrings.xml", shared),
            ("xl/worksheets/sheet1.xml", s1),
            ("xl/worksheets/sheet2.xml", s2),
            ("xl/worksheets/sheet3.xml", s3),
        ]);
        for (name, expected) in [("Dot", "one"), ("Parent", "two"), ("Abs", "three")] {
            let items = read_sheet(&bytes, json!({"sheet": name})).unwrap();
            assert_eq!(items[0]["cells"]["A1"]["value"], expected);
        }

        let parent_shared_rels = r#"<Relationships>
            <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="./worksheets/sheet1.xml"/>
            <Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="../sharedStrings.xml"/>
        </Relationships>"#;
        let parent_shared_bytes = build_xlsx(&[
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", parent_shared_rels),
            ("sharedStrings.xml", shared),
            ("xl/worksheets/sheet1.xml", s1),
        ]);
        let items = read_sheet(&parent_shared_bytes, json!({"sheet": "Dot"})).unwrap();
        assert_eq!(items[0]["cells"]["A1"]["value"], "one");
    }
}
