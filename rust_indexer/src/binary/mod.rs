//! Pure-Rust UBAM static binary deconstructor (PE32/PE32+, ELF32/ELF64, WebAssembly).
//!
//! Zero external CLI tool dependencies. All binary parsing is read-only, strictly
//! bounded against malformed inputs, and produces paginated summaries capped at
//! `PAGE_BYTES` (32 KiB) across both JSON value and rendered text channels.

pub mod demangle;
pub mod elf;
pub mod entropy;
pub mod pe;
pub mod wasm;

use crate::budget::{response_bytes, V2Error, PAGE_BYTES};
use crate::guard::sha256_hex;
use serde_json::{json, Value};
use std::path::Path;

/// Hard file size ceiling (128 MiB) to avoid unbounded memory allocation.
pub const MAX_BINARY_BYTES: u64 = 128 * 1024 * 1024;
pub const DEFAULT_LIMIT: usize = 60;
pub const MAX_LIMIT: usize = 200;
const SUMMARY_LIBRARY_CAP: usize = 40;
const MAX_DISPLAY_NAME_CHARS: usize = 256;

/// Detect supported binary format from the leading bytes of a file.
pub fn detect_magic(head: &[u8]) -> Option<&'static str> {
    if head.len() >= 2 && &head[0..2] == b"MZ" {
        return Some("pe");
    }
    if head.len() >= 4 && &head[0..4] == b"\x7fELF" {
        return Some("elf");
    }
    if head.len() >= 4 && &head[0..4] == b"\0asm" {
        return Some("wasm");
    }
    None
}

#[derive(Debug, Clone)]
struct BinaryItem {
    is_export: bool,
    payload: Value,
    rendered_line: String,
}

struct ParsedBinary {
    binary_format: &'static str,
    arch: String,
    bits: u8,
    endian: &'static str,
    entry_point: Option<String>,
    sections: Vec<Value>,
    section_lines: Vec<String>,
    mitigations: Value,
    mitigation_summary: String,
    libraries: Vec<String>,
    items: Vec<BinaryItem>,
    export_count: usize,
    import_count: usize,
    notes: Vec<String>,
}

/// Inspect a PE, ELF, or WebAssembly binary and return `(json_value, rendered_text)`
/// strictly bounded to `PAGE_BYTES` (32 KiB).
pub fn inspect(
    path: &Path,
    root: &str,
    offset: usize,
    limit: Option<usize>,
    expected_revision: Option<&str>,
) -> Result<(Value, String), V2Error> {
    if offset == 0 {
        return Err(V2Error::eparam(
            "offset must be >= 1",
            "offset is 1-based; omit offset or pass offset=1 for the first page",
        ));
    }
    let effective_limit = limit.unwrap_or(DEFAULT_LIMIT);
    if effective_limit == 0 || effective_limit > MAX_LIMIT {
        return Err(V2Error::eparam(
            format!("limit must be 1..={MAX_LIMIT}"),
            "pass limit between 1 and 200 (default 60)",
        ));
    }

    let meta = std::fs::metadata(path).map_err(|e| {
        V2Error::eio(
            format!("stat {}: {e}", path.display()),
            "check the path exists and is readable",
        )
    })?;
    if !meta.is_file() {
        return Err(V2Error::eio(
            format!("not a regular file: {}", path.display()),
            "pass a file path to a PE, ELF, or WebAssembly binary",
        ));
    }
    let file_size = meta.len();
    if file_size > MAX_BINARY_BYTES {
        return Err(V2Error::epage(
            format!(
                "{} is {} bytes, exceeding the {}-byte binary inspection cap",
                path.display(),
                file_size,
                MAX_BINARY_BYTES
            ),
            "use format=\"hex\" with offset/limit to inspect slices of binaries over 128 MiB",
        ));
    }

    let bytes = read_bounded_bytes(path, MAX_BINARY_BYTES, file_size)?;
    let file_size = bytes.len() as u64;
    let revision = sha256_hex(&bytes);
    if expected_revision.is_some_and(|expected| !revision.eq_ignore_ascii_case(expected)) {
        return Err(V2Error::erev(
            "binary revision changed since the previous read",
            "restart at offset 1 without revision to read the current file",
        ));
    }
    let display_path = format_display_path(path, root);

    let magic = detect_magic(&bytes).ok_or_else(|| {
        V2Error::eparam(
            format!(
                "unsupported binary format for {} (expected PE, ELF, or WebAssembly magic)",
                display_path
            ),
            "use format=\"hex\" to inspect raw bytes of unrecognized binary formats",
        )
    })?;

    let parsed = match magic {
        "pe" => parse_pe_unified(&bytes)?,
        "elf" => parse_elf_unified(&bytes)?,
        "wasm" => parse_wasm_unified(&bytes)?,
        _ => unreachable!(),
    };

    paginate_and_render(
        &display_path,
        file_size,
        &revision,
        &parsed,
        offset,
        effective_limit,
    )
}

fn read_bounded_bytes(path: &Path, max_bytes: u64, hint_len: u64) -> Result<Vec<u8>, V2Error> {
    use std::io::Read;

    let file = std::fs::File::open(path).map_err(|e| {
        V2Error::eio(
            format!("read {}: {e}", path.display()),
            "retry; if it persists the file may be locked",
        )
    })?;
    let mut bytes = Vec::with_capacity((hint_len.min(max_bytes) as usize).min(1024 * 1024));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| {
            V2Error::eio(
                format!("read {}: {e}", path.display()),
                "retry; if it persists the file may be locked",
            )
        })?;
    if bytes.len() as u64 > max_bytes {
        return Err(V2Error::epage(
            format!(
                "{} is {}+ bytes, exceeding the {}-byte binary inspection cap",
                path.display(),
                max_bytes,
                max_bytes
            ),
            "use format=\"hex\" with offset/limit to inspect slices of binaries over 128 MiB",
        ));
    }
    Ok(bytes)
}

fn parse_pe_unified(bytes: &[u8]) -> Result<ParsedBinary, V2Error> {
    let report = pe::parse(bytes).map_err(|err| {
        V2Error::eparam(
            format!("malformed PE binary: {err}"),
            "the PE header or tables appear truncated or corrupted; use format=\"hex\" for raw bytes",
        )
    })?;

    let mut sections = Vec::with_capacity(report.sections.len());
    let mut section_lines = Vec::with_capacity(report.sections.len());
    for s in &report.sections {
        let name = clip_str(&s.name, 64);
        sections.push(json!({
            "name": name,
            "virtualAddress": s.virtual_address,
            "virtualSize": s.virtual_size,
            "rawOffset": s.raw_offset,
            "rawSize": s.raw_size,
            "permissions": s.permissions,
            "entropy": s.entropy,
            "entropyClass": s.entropy_class,
        }));
        section_lines.push(format!(
            "  {:<12} va=0x{:08x} vsize={:<8} raw={:<8} {} entropy={:.2} ({})",
            name,
            s.virtual_address,
            s.virtual_size,
            s.raw_size,
            s.permissions,
            s.entropy,
            s.entropy_class
        ));
    }

    let mitigations = json!({
        "aslr": report.mitigations.aslr,
        "highEntropyVa": report.mitigations.high_entropy_va,
        "dep": report.mitigations.dep,
        "cfg": report.mitigations.cfg,
        "hasAuthenticode": report.mitigations.has_authenticode,
    });
    let mitigation_summary = format!(
        "aslr={} highEntropyVa={} dep={} cfg={} authenticode={}",
        report.mitigations.aslr,
        report.mitigations.high_entropy_va,
        report.mitigations.dep,
        report.mitigations.cfg,
        report.mitigations.has_authenticode
    );

    let mut items = Vec::with_capacity(report.exports.len() + report.imports.len());
    for exp in &report.exports {
        let name = clip_str(&exp.name, MAX_DISPLAY_NAME_CHARS);
        let demangled = exp
            .demangled
            .as_deref()
            .map(|d| clip_str(d, MAX_DISPLAY_NAME_CHARS));
        let forwarder = exp
            .forwarder
            .as_deref()
            .map(|f| clip_str(f, MAX_DISPLAY_NAME_CHARS));
        let mut line = format!("export {name}");
        if let Some(ref d) = demangled {
            line.push_str(&format!(" -> {d}"));
        }
        line.push_str(&format!(" @0x{:x} ord={}", exp.rva, exp.ordinal));
        if let Some(ref fwd) = forwarder {
            line.push_str(&format!(" fwd={fwd}"));
        }
        items.push(BinaryItem {
            is_export: true,
            payload: json!({
                "rowType": "export",
                "name": name,
                "demangled": demangled,
                "rva": exp.rva,
                "ordinal": exp.ordinal,
                "forwarder": forwarder,
            }),
            rendered_line: line,
        });
    }

    for imp in &report.imports {
        let lib = clip_str(&imp.library, 128);
        let name = clip_str(&imp.name, MAX_DISPLAY_NAME_CHARS);
        let demangled = imp
            .demangled
            .as_deref()
            .map(|d| clip_str(d, MAX_DISPLAY_NAME_CHARS));
        let mut line = format!("import {lib}!{name}");
        if let Some(ref d) = demangled {
            line.push_str(&format!(" -> {d}"));
        }
        items.push(BinaryItem {
            is_export: false,
            payload: json!({
                "rowType": "import",
                "library": lib,
                "name": name,
                "demangled": demangled,
                "ordinal": imp.ordinal,
            }),
            rendered_line: line,
        });
    }

    let mut notes = report.notes;
    if report.is_dll {
        notes.insert(0, format!("PE image is a DLL (subsystem={})", report.subsystem));
    }

    Ok(ParsedBinary {
        binary_format: "pe",
        arch: report.arch,
        bits: report.bits,
        endian: "little",
        entry_point: Some(format!("0x{:x}", report.entry_point)),
        sections,
        section_lines,
        mitigations,
        mitigation_summary,
        libraries: report.libraries,
        export_count: report.exports.len(),
        import_count: report.imports.len(),
        items,
        notes,
    })
}

fn parse_elf_unified(bytes: &[u8]) -> Result<ParsedBinary, V2Error> {
    let report = elf::parse(bytes).map_err(|err| {
        V2Error::eparam(
            format!("malformed ELF binary: {err}"),
            "the ELF header or tables appear truncated or corrupted; use format=\"hex\" for raw bytes",
        )
    })?;

    let mut sections = Vec::with_capacity(report.sections.len());
    let mut section_lines = Vec::with_capacity(report.sections.len());
    for s in &report.sections {
        let name = clip_str(&s.name, 64);
        sections.push(json!({
            "name": name,
            "virtualAddress": s.virtual_address,
            "fileOffset": s.file_offset,
            "size": s.size,
            "permissions": s.permissions,
            "entropy": s.entropy,
            "entropyClass": s.entropy_class,
        }));
        section_lines.push(format!(
            "  {:<16} addr=0x{:08x} size={:<8} {} entropy={:.2} ({})",
            name, s.virtual_address, s.size, s.permissions, s.entropy, s.entropy_class
        ));
    }

    let mitigations = json!({
        "dep": report.mitigations.dep,
        "relro": report.mitigations.relro,
        "pie": report.mitigations.pie,
        "canary": report.mitigations.canary,
    });
    let mitigation_summary = format!(
        "dep={} relro={} pie={} canary={}",
        report.mitigations.dep,
        report.mitigations.relro,
        report.mitigations.pie,
        report.mitigations.canary
    );

    let mut items = Vec::with_capacity(report.exports.len() + report.imports.len());
    for exp in &report.exports {
        let name = clip_str(&exp.name, MAX_DISPLAY_NAME_CHARS);
        let demangled = exp
            .demangled
            .as_deref()
            .map(|d| clip_str(d, MAX_DISPLAY_NAME_CHARS));
        let mut line = format!("export {name}");
        if let Some(ref d) = demangled {
            line.push_str(&format!(" -> {d}"));
        }
        line.push_str(&format!(
            " @0x{:x} ({}/{})",
            exp.address, exp.kind, exp.binding
        ));
        items.push(BinaryItem {
            is_export: true,
            payload: json!({
                "rowType": "export",
                "name": name,
                "demangled": demangled,
                "address": exp.address,
                "size": exp.size,
                "kind": exp.kind,
                "binding": exp.binding,
            }),
            rendered_line: line,
        });
    }

    let mut import_count = 0usize;
    for imp in &report.imports {
        let name = clip_str(&imp.name, MAX_DISPLAY_NAME_CHARS);
        let demangled = imp
            .demangled
            .as_deref()
            .map(|d| clip_str(d, MAX_DISPLAY_NAME_CHARS));
        let mut line = format!("import {name}");
        if let Some(ref d) = demangled {
            line.push_str(&format!(" -> {d}"));
        }
        line.push_str(&format!(" ({}/{})", imp.kind, imp.binding));
        items.push(BinaryItem {
            is_export: false,
            payload: json!({
                "rowType": "import",
                "name": name,
                "demangled": demangled,
                "kind": imp.kind,
                "binding": imp.binding,
            }),
            rendered_line: line,
        });
        import_count += 1;
    }

    // If an ELF has DT_NEEDED libraries but no symbol table imports, still expose
    // the needed libraries as import rows so `imports` / `items` reflect them.
    if import_count == 0 && !report.libraries.is_empty() {
        for lib in &report.libraries {
            let lib_name = clip_str(lib, 128);
            items.push(BinaryItem {
                is_export: false,
                payload: json!({
                    "rowType": "import",
                    "library": lib_name,
                    "name": lib_name,
                    "demangled": Value::Null,
                    "kind": "library",
                }),
                rendered_line: format!("import library {lib_name}"),
            });
            import_count += 1;
        }
    }

    let mut notes = report.notes;
    notes.insert(0, format!("ELF type: {}", report.elf_type));

    Ok(ParsedBinary {
        binary_format: "elf",
        arch: report.arch,
        bits: report.bits,
        endian: report.endian,
        entry_point: Some(format!("0x{:x}", report.entry_point)),
        sections,
        section_lines,
        mitigations,
        mitigation_summary,
        libraries: report.libraries,
        export_count: report.exports.len(),
        import_count,
        items,
        notes,
    })
}

fn parse_wasm_unified(bytes: &[u8]) -> Result<ParsedBinary, V2Error> {
    let report = wasm::parse(bytes).map_err(|err| {
        V2Error::eparam(
            format!("malformed WebAssembly binary: {err}"),
            "the WebAssembly header or sections appear truncated or corrupted; use format=\"hex\" for raw bytes",
        )
    })?;

    let mut sections = Vec::with_capacity(report.sections.len());
    let mut section_lines = Vec::with_capacity(report.sections.len());
    for s in &report.sections {
        let name = clip_str(&s.name, 64);
        sections.push(json!({
            "id": s.id,
            "name": name,
            "fileOffset": s.file_offset,
            "size": s.size,
            "itemCount": s.item_count,
            "entropy": s.entropy,
            "entropyClass": s.entropy_class,
        }));
        let count_note = s
            .item_count
            .map(|c| format!(" count={c}"))
            .unwrap_or_default();
        section_lines.push(format!(
            "  {:<18} id={:<2} size={:<8}{} entropy={:.2} ({})",
            name, s.id, s.size, count_note, s.entropy, s.entropy_class
        ));
    }

    let mitigations = json!({
        "sandboxed": true,
    });
    let mitigation_summary = "sandboxed=true".to_string();

    let mut items = Vec::with_capacity(report.exports.len() + report.imports.len());
    for exp in &report.exports {
        let name = clip_str(&exp.name, MAX_DISPLAY_NAME_CHARS);
        let demangled = exp
            .demangled
            .as_deref()
            .map(|d| clip_str(d, MAX_DISPLAY_NAME_CHARS));
        let mut line = format!("export {} {name} (#{})", exp.kind, exp.index);
        if let Some(ref d) = demangled {
            line.push_str(&format!(" -> {d}"));
        }
        items.push(BinaryItem {
            is_export: true,
            payload: json!({
                "rowType": "export",
                "name": name,
                "demangled": demangled,
                "kind": exp.kind,
                "index": exp.index,
            }),
            rendered_line: line,
        });
    }

    for imp in &report.imports {
        let module = clip_str(&imp.module, 128);
        let name = clip_str(&imp.name, MAX_DISPLAY_NAME_CHARS);
        let demangled = imp
            .demangled
            .as_deref()
            .map(|d| clip_str(d, MAX_DISPLAY_NAME_CHARS));
        let mut line = format!("import {} {module}.{name}", imp.kind);
        if let Some(ref d) = demangled {
            line.push_str(&format!(" -> {d}"));
        }
        items.push(BinaryItem {
            is_export: false,
            payload: json!({
                "rowType": "import",
                "module": module,
                "name": name,
                "demangled": demangled,
                "kind": imp.kind,
            }),
            rendered_line: line,
        });
    }

    let entry_point = report.start_function.map(|idx| format!("func#{idx}"));

    Ok(ParsedBinary {
        binary_format: "wasm",
        arch: "wasm32".to_string(),
        bits: 32,
        endian: "little",
        entry_point,
        sections,
        section_lines,
        mitigations,
        mitigation_summary,
        libraries: report.libraries,
        export_count: report.exports.len(),
        import_count: report.imports.len(),
        items,
        notes: report.notes,
    })
}

fn compact_item(item: &BinaryItem) -> BinaryItem {
    let row_type = item
        .payload
        .get("rowType")
        .and_then(Value::as_str)
        .unwrap_or(if item.is_export { "export" } else { "import" });
    let name = item
        .payload
        .get("name")
        .and_then(Value::as_str)
        .map(|s| clip_str(s, 64))
        .unwrap_or_default();
    let payload = json!({
        "rowType": row_type,
        "name": name,
        "truncated": true,
    });
    let rendered_line = format!("{} [truncated]", clip_str(&item.rendered_line, 128));
    BinaryItem {
        is_export: item.is_export,
        payload,
        rendered_line,
    }
}

fn paginate_and_render(
    display_path: &str,
    file_size: u64,
    revision: &str,
    parsed: &ParsedBinary,
    offset: usize,
    limit: usize,
) -> Result<(Value, String), V2Error> {
    let limit = limit.max(1);
    let total = parsed.items.len();
    let start = offset.saturating_sub(1).min(total);
    let max_take = total.saturating_sub(start).min(limit);

    let mut sec_cap = parsed.sections.len();
    let mut lib_cap = parsed.libraries.len().min(SUMMARY_LIBRARY_CAP);
    let mut note_cap = parsed.notes.len().min(32);

    // Ensure metadata alone leaves room for at least 1 symbol when symbols remain,
    // and never exceeds PAGE_BYTES.
    loop {
        let min_needed = usize::from(max_take > 0);
        let (probe_val, probe_txt) = build_page(
            display_path,
            file_size,
            revision,
            parsed,
            offset,
            limit,
            start,
            &parsed.items[start..start + min_needed],
            sec_cap,
            lib_cap,
            note_cap,
            false,
        );
        if response_bytes(&probe_val, &probe_txt) <= PAGE_BYTES {
            break;
        }
        if sec_cap > 16 {
            sec_cap /= 2;
        } else if lib_cap > 10 {
            lib_cap /= 2;
        } else if note_cap > 4 {
            note_cap /= 2;
        } else if sec_cap > 0 {
            sec_cap = 0;
        } else if lib_cap > 0 {
            lib_cap = 0;
        } else if note_cap > 0 {
            note_cap = 0;
        } else {
            break;
        }
    }

    // Binary search for the largest item count in `0..=max_take` that fits `PAGE_BYTES`.
    let mut low = 0usize;
    let mut high = max_take;
    while low < high {
        let mid = (low + high).div_ceil(2);
        let (val, txt) = build_page(
            display_path,
            file_size,
            revision,
            parsed,
            offset,
            limit,
            start,
            &parsed.items[start..start + mid],
            sec_cap,
            lib_cap,
            note_cap,
            false,
        );
        if response_bytes(&val, &txt) <= PAGE_BYTES {
            low = mid;
        } else {
            high = mid - 1;
        }
    }

    // Never emit a stalled page (`complete=false` with `nextOffset == offset`):
    // if items remain but even one full item exceeds `PAGE_BYTES`, emit a
    // compacted single entry so pagination advances, or fail with EPAGE if
    // even the compacted page cannot fit.
    let (value, rendered) = if max_take > 0 && low == 0 {
        let compact = compact_item(&parsed.items[start]);
        build_page(
            display_path,
            file_size,
            revision,
            parsed,
            offset,
            limit,
            start,
            std::slice::from_ref(&compact),
            sec_cap,
            lib_cap,
            note_cap,
            true,
        )
    } else {
        build_page(
            display_path,
            file_size,
            revision,
            parsed,
            offset,
            limit,
            start,
            &parsed.items[start..start + low],
            sec_cap,
            lib_cap,
            note_cap,
            false,
        )
    };

    if response_bytes(&value, &rendered) > PAGE_BYTES {
        return Err(V2Error::epage(
            "binary inspection metadata exceeds the 32 KiB page budget",
            "use format=\"hex\" to inspect raw bytes of this file",
        ));
    }

    Ok((value, rendered))
}

#[allow(clippy::too_many_arguments)]
fn build_page(
    display_path: &str,
    file_size: u64,
    revision: &str,
    parsed: &ParsedBinary,
    offset: usize,
    limit: usize,
    start: usize,
    page_slice: &[BinaryItem],
    sec_cap: usize,
    lib_cap: usize,
    note_cap: usize,
    entry_truncated: bool,
) -> (Value, String) {
    let total = parsed.items.len();
    let take = page_slice.len();
    let end = start + take;
    let complete = end >= total;
    let next_offset: Option<usize> = if complete { None } else { Some(end + 1) };

    let mut page_items: Vec<Value> = Vec::with_capacity(take);
    let mut page_exports: Vec<Value> = Vec::new();
    let mut page_imports: Vec<Value> = Vec::new();
    let mut symbol_lines: Vec<String> = Vec::with_capacity(take);

    for (rel_idx, item) in page_slice.iter().enumerate() {
        let abs_index = start + rel_idx + 1;
        let mut obj = item.payload.clone();
        if let Some(map) = obj.as_object_mut() {
            map.insert("index".to_string(), json!(abs_index));
        }
        if item.is_export {
            page_exports.push(obj.clone());
        } else {
            page_imports.push(obj.clone());
        }
        page_items.push(obj);
        symbol_lines.push(format!("  [{abs_index}] {}", item.rendered_line));
    }

    let sections_slice = &parsed.sections[..sec_cap];
    let libs_slice: Vec<&str> = parsed
        .libraries
        .iter()
        .take(lib_cap)
        .map(String::as_str)
        .collect();
    let mut notes_out: Vec<String> = parsed.notes.iter().take(note_cap).cloned().collect();
    if sec_cap < parsed.sections.len() {
        notes_out.push(format!(
            "sections trimmed from {} to {} to fit 32 KiB page budget",
            parsed.sections.len(),
            sec_cap
        ));
    }
    if lib_cap < parsed.libraries.len() {
        notes_out.push(format!(
            "libraries summary trimmed from {} to {}",
            parsed.libraries.len(),
            lib_cap
        ));
    }
    if entry_truncated {
        notes_out.push(format!(
            "symbol entry at offset {offset} was truncated to fit 32 KiB page budget"
        ));
    }

    let entry_disp = parsed
        .entry_point
        .as_deref()
        .unwrap_or("none");
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "binary: {display_path} ({}, {}, {}-bit, {}-endian, {} bytes, entry {entry_disp})",
        parsed.binary_format, parsed.arch, parsed.bits, parsed.endian, file_size
    ));
    lines.push(format!("revision: {revision}"));
    lines.push(format!("mitigations: {}", parsed.mitigation_summary));
    lines.push(format!(
        "sections ({}/{}):",
        sec_cap,
        parsed.sections.len()
    ));
    for sl in &parsed.section_lines[..sec_cap] {
        lines.push(sl.clone());
    }
    if !libs_slice.is_empty() {
        lines.push(format!(
            "libraries ({}/{}): {}",
            libs_slice.len(),
            parsed.libraries.len(),
            libs_slice.join(", ")
        ));
    }
    if total == 0 {
        lines.push("symbols: none (exports=0, imports=0, complete=true)".to_string());
    } else if take == 0 {
        lines.push(format!(
            "symbols: 0 shown at offset {offset} of {total} (exports={}, imports={}, complete={complete})",
            parsed.export_count, parsed.import_count
        ));
    } else {
        lines.push(format!(
            "symbols: showing {}..={} of {} (exports={}, imports={}, complete={complete})",
            start + 1,
            end,
            total,
            parsed.export_count,
            parsed.import_count
        ));
        lines.extend(symbol_lines);
    }
    if let Some(next) = next_offset {
        lines.push(format!(
            "more: pass offset={next} to inspect remaining symbols"
        ));
    }
    if !notes_out.is_empty() {
        lines.push("notes:".to_string());
        for n in &notes_out {
            lines.push(format!("  - {n}"));
        }
    }

    let rendered = lines.join("\n");
    let mut value = json!({
        "path": display_path,
        "bytes": file_size,
        "revision": revision,
        "format": "binary",
        "binaryFormat": parsed.binary_format,
        "arch": parsed.arch,
        "bits": parsed.bits,
        "endian": parsed.endian,
        "sections": sections_slice,
        "mitigations": parsed.mitigations,
        "libraries": libs_slice,
        "imports": page_imports,
        "exports": page_exports,
        "items": page_items,
        "exportCount": parsed.export_count,
        "importCount": parsed.import_count,
        "offset": offset,
        "limit": limit,
        "total": total,
        "complete": complete,
        "notes": notes_out,
    });
    if let Some(ref entry) = parsed.entry_point {
        value["entryPoint"] = json!(entry);
    }
    if let Some(next) = next_offset {
        value["nextOffset"] = json!(next);
    }

    (value, rendered)
}

fn format_display_path(path: &Path, root: &str) -> String {
    if !root.is_empty() {
        if let Ok(rel) = path.strip_prefix(Path::new(root)) {
            let s = rel.to_string_lossy().replace('\\', "/");
            if !s.is_empty() {
                return s;
            }
        }
    }
    path.to_string_lossy().replace('\\', "/")
}

fn clip_str(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push('\u{2026}');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::demangle::demangle;
    use super::*;
    use std::path::PathBuf;

    fn write_temp_bin(name: &str, bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("dsh-bin-test-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn push_u16_le(buf: &mut Vec<u8>, v: u16) {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    fn push_u32_le(buf: &mut Vec<u8>, v: u32) {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    fn push_u64_le(buf: &mut Vec<u8>, v: u64) {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    fn push_u16_be(buf: &mut Vec<u8>, v: u16) {
        buf.extend_from_slice(&v.to_be_bytes());
    }
    fn push_u32_be(buf: &mut Vec<u8>, v: u32) {
        buf.extend_from_slice(&v.to_be_bytes());
    }

    fn write_u16_le(buf: &mut [u8], off: usize, v: u16) {
        buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn write_u32_le(buf: &mut [u8], off: usize, v: u32) {
        buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn write_u64_le(buf: &mut [u8], off: usize, v: u64) {
        buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }

    fn encode_leb_u32(mut v: u32, out: &mut Vec<u8>) {
        loop {
            let mut byte = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if v == 0 {
                break;
            }
        }
    }

    /// Build a minimal valid synthetic PE32+ image with `.text` and `.rdata`,
    /// configurable export names, a forwarder export, and an import table.
    fn build_synthetic_pe64(extra_exports: &[String], include_forwarder: bool) -> Vec<u8> {
        let mut rdata = Vec::<u8>::new();
        let rdata_rva: u32 = 0x2000;
        let rdata_raw: u32 = 0x400;

        // Reserve 40 bytes for IMAGE_EXPORT_DIRECTORY at rdata[0..40]
        rdata.resize(40, 0);

        let mut all_names: Vec<String> = vec![
            "init_plugin".to_string(),
            "_ZN4demo6widget4init17h0123456789abcdefE".to_string(),
        ];
        all_names.extend(extra_exports.iter().cloned());
        if include_forwarder {
            all_names.push("fwd_alloc".to_string());
        }
        // Plus one ordinal-only export at the end
        let num_named = all_names.len();
        let num_funcs = num_named + 1;

        let eat_off = rdata.len();
        let eat_rva = rdata_rva + eat_off as u32;
        rdata.resize(eat_off + num_funcs * 4, 0);

        let ent_off = rdata.len();
        let ent_rva = rdata_rva + ent_off as u32;
        rdata.resize(ent_off + num_named * 4, 0);

        let eot_off = rdata.len();
        let eot_rva = rdata_rva + eot_off as u32;
        rdata.resize(eot_off + num_named * 2, 0);

        let mut fwd_rva = 0u32;
        if include_forwarder {
            fwd_rva = rdata_rva + rdata.len() as u32;
            rdata.extend_from_slice(b"NTDLL.RtlAllocateHeap\0");
        }

        for (i, name) in all_names.iter().enumerate() {
            let name_rva = rdata_rva + rdata.len() as u32;
            rdata.extend_from_slice(name.as_bytes());
            rdata.push(0);

            write_u32_le(&mut rdata, ent_off + i * 4, name_rva);
            write_u16_le(&mut rdata, eot_off + i * 2, i as u16);

            let fn_rva = if include_forwarder && i == num_named - 1 {
                fwd_rva
            } else {
                0x1000 + (i as u32) * 16
            };
            write_u32_le(&mut rdata, eat_off + i * 4, fn_rva);
        }
        // Ordinal-only export
        write_u32_le(&mut rdata, eat_off + num_named * 4, 0x10f0);

        let export_dir_size = rdata.len() as u32;
        // Fill IMAGE_EXPORT_DIRECTORY
        write_u32_le(&mut rdata, 16, 1); // OrdinalBase = 1
        write_u32_le(&mut rdata, 20, num_funcs as u32);
        write_u32_le(&mut rdata, 24, num_named as u32);
        write_u32_le(&mut rdata, 28, eat_rva);
        write_u32_le(&mut rdata, 32, ent_rva);
        write_u32_le(&mut rdata, 36, eot_rva);

        // Align to 8 bytes for Import Directory
        while rdata.len() % 8 != 0 {
            rdata.push(0);
        }
        let imp_dir_rva = rdata_rva + rdata.len() as u32;
        let imp_desc_off = rdata.len();
        // 2 descriptors (1 real + 1 null terminator) = 40 bytes
        rdata.resize(imp_desc_off + 40, 0);

        let dll_name_rva = rdata_rva + rdata.len() as u32;
        rdata.extend_from_slice(b"KERNEL32.dll\0");
        while rdata.len() % 8 != 0 {
            rdata.push(0);
        }

        let hn_rva = rdata_rva + rdata.len() as u32;
        push_u16_le(&mut rdata, 0); // hint
        rdata.extend_from_slice(b"GetLastError\0");
        while rdata.len() % 8 != 0 {
            rdata.push(0);
        }

        let thunk_rva = rdata_rva + rdata.len() as u32;
        push_u64_le(&mut rdata, hn_rva as u64); // named import
        push_u64_le(&mut rdata, 0x8000_0000_0000_002au64); // ordinal #42
        push_u64_le(&mut rdata, 0); // terminator

        write_u32_le(&mut rdata, imp_desc_off, thunk_rva); // OriginalFirstThunk
        write_u32_le(&mut rdata, imp_desc_off + 12, dll_name_rva); // Name
        write_u32_le(&mut rdata, imp_desc_off + 16, thunk_rva); // FirstThunk
        let imp_dir_size = (rdata.len() - imp_desc_off) as u32;

        // Build full PE file
        let mut buf = vec![0u8; 0x400];
        buf[0..2].copy_from_slice(b"MZ");
        let pe_off = 0x80usize;
        write_u32_le(&mut buf, 0x3c, pe_off as u32);
        buf[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");

        // COFF header (pe_off + 4 .. pe_off + 24)
        let coff = pe_off + 4;
        write_u16_le(&mut buf, coff, 0x8664); // x86_64
        write_u16_le(&mut buf, coff + 2, 2); // 2 sections
        write_u32_le(&mut buf, coff + 4, 0x6500_0000); // timestamp
        write_u16_le(&mut buf, coff + 16, 240); // PE32+ optional header size
        write_u16_le(&mut buf, coff + 18, 0x2022); // DLL + executable

        // Optional header (pe_off + 24 .. +240)
        let opt = pe_off + 24;
        write_u16_le(&mut buf, opt, 0x020b); // PE32+
        write_u32_le(&mut buf, opt + 16, 0x1000); // EntryPoint
        write_u64_le(&mut buf, opt + 24, 0x1_8000_0000); // ImageBase
        write_u32_le(&mut buf, opt + 60, 0x200); // SizeOfHeaders
        write_u16_le(&mut buf, opt + 68, 3); // Console subsystem
        // ASLR | HIGH_ENTROPY_VA | DEP | GUARD_CF
        write_u16_le(&mut buf, opt + 70, 0x0040 | 0x0020 | 0x0100 | 0x4000);
        write_u32_le(&mut buf, opt + 108, 16); // NumberOfRvaAndSizes

        // Data directories start at opt + 112
        let dd = opt + 112;
        write_u32_le(&mut buf, dd, rdata_rva); // Export RVA
        write_u32_le(&mut buf, dd + 4, export_dir_size);
        write_u32_le(&mut buf, dd + 8, imp_dir_rva); // Import RVA
        write_u32_le(&mut buf, dd + 12, imp_dir_size);
        write_u32_le(&mut buf, dd + 32, 0x9000); // Security dir offset (non-zero)
        write_u32_le(&mut buf, dd + 36, 128); // Security dir size > 0 => hasAuthenticode

        // Section table at opt + 240
        let sec = opt + 240;
        // Section 0: .text at file 0x200..0x400, RVA 0x1000
        buf[sec..sec + 5].copy_from_slice(b".text");
        write_u32_le(&mut buf, sec + 8, 0x200); // VirtualSize
        write_u32_le(&mut buf, sec + 12, 0x1000); // VirtualAddress
        write_u32_le(&mut buf, sec + 16, 0x200); // SizeOfRawData
        write_u32_le(&mut buf, sec + 20, 0x200); // PointerToRawData
        write_u32_le(&mut buf, sec + 36, 0x6000_0020); // R-X code

        // Fill .text with simple machine-code-like pattern
        for i in 0..0x200 {
            buf[0x200 + i] = ((i * 7 + 3) & 0xff) as u8;
        }

        // Section 1: .rdata at file 0x400.., RVA 0x2000
        let sec1 = sec + 40;
        buf[sec1..sec1 + 6].copy_from_slice(b".rdata");
        write_u32_le(&mut buf, sec1 + 8, rdata.len() as u32);
        write_u32_le(&mut buf, sec1 + 12, rdata_rva);
        write_u32_le(&mut buf, sec1 + 16, rdata.len() as u32);
        write_u32_le(&mut buf, sec1 + 20, rdata_raw);
        write_u32_le(&mut buf, sec1 + 36, 0x4000_0040); // R--

        buf.extend_from_slice(&rdata);
        buf
    }

    /// Build a minimal valid synthetic ELF64 LE shared object (`ET_DYN`) with:
    /// - Program headers: `PT_GNU_STACK` (non-exec), `PT_GNU_RELRO`, `PT_DYNAMIC`
    /// - Sections: `.text`, `.shstrtab`, `.dynstr`, `.dynsym`, `.dynamic`, `.bss`
    fn build_synthetic_elf64() -> Vec<u8> {
        let mut buf = vec![0u8; 64]; // ELF64 header placeholder

        // Program headers right after header (3 entries * 56 bytes = 168 bytes)
        let phoff = 64usize;
        let phnum = 3usize;
        buf.resize(phoff + phnum * 56, 0);

        // .text section
        let text_off = buf.len();
        buf.extend_from_slice(&[0x55, 0x48, 0x89, 0xe5, 0xb8, 0x2a, 0x00, 0x00, 0x00, 0x5d, 0xc3]);
        let text_size = buf.len() - text_off;

        // .shstrtab
        let shstr_off = buf.len();
        let mut shstr = vec![0u8];
        let name_text = shstr.len() as u32;
        shstr.extend_from_slice(b".text\0");
        let name_shstr = shstr.len() as u32;
        shstr.extend_from_slice(b".shstrtab\0");
        let name_dynstr = shstr.len() as u32;
        shstr.extend_from_slice(b".dynstr\0");
        let name_dynsym = shstr.len() as u32;
        shstr.extend_from_slice(b".dynsym\0");
        let name_dynamic = shstr.len() as u32;
        shstr.extend_from_slice(b".dynamic\0");
        let name_bss = shstr.len() as u32;
        shstr.extend_from_slice(b".bss\0");
        buf.extend_from_slice(&shstr);
        let shstr_size = shstr.len();

        // .dynstr
        let dynstr_off = buf.len();
        let mut dynstr = vec![0u8];
        let s_libc = dynstr.len() as u32;
        dynstr.extend_from_slice(b"libc.so.6\0");
        let s_libm = dynstr.len() as u32;
        dynstr.extend_from_slice(b"libm.so.6\0");
        let s_exp1 = dynstr.len() as u32;
        dynstr.extend_from_slice(b"_ZN3app6Widget4drawEv\0");
        let s_exp2 = dynstr.len() as u32;
        dynstr.extend_from_slice(b"weak_hook\0");
        let s_imp1 = dynstr.len() as u32;
        dynstr.extend_from_slice(b"__stack_chk_fail\0");
        let s_imp2 = dynstr.len() as u32;
        dynstr.extend_from_slice(b"printf\0");
        buf.extend_from_slice(&dynstr);
        let dynstr_size = dynstr.len();

        // Align 8
        while buf.len() % 8 != 0 {
            buf.push(0);
        }

        // .dynsym (5 entries * 24 bytes: null, exp1, exp2, imp1, imp2)
        let dynsym_off = buf.len();
        let push_sym64 = |b: &mut Vec<u8>, name: u32, info: u8, shndx: u16, val: u64, sz: u64| {
            push_u32_le(b, name);
            b.push(info);
            b.push(0);
            push_u16_le(b, shndx);
            push_u64_le(b, val);
            push_u64_le(b, sz);
        };
        push_sym64(&mut buf, 0, 0, 0, 0, 0); // null
        push_sym64(&mut buf, s_exp1, (1 << 4) | 2, 1, 0x1000, 11); // GLOBAL FUNC
        push_sym64(&mut buf, s_exp2, (2 << 4) | 2, 1, 0x1010, 4); // WEAK FUNC
        push_sym64(&mut buf, s_imp1, (1 << 4) | 2, 0, 0, 0); // UNDEF __stack_chk_fail
        push_sym64(&mut buf, s_imp2, (1 << 4) | 2, 0, 0, 0); // UNDEF printf
        let dynsym_size = buf.len() - dynsym_off;

        // .dynamic (DT_NEEDED x2, DT_FLAGS DF_BIND_NOW, DT_NULL)
        let dynamic_off = buf.len();
        push_u64_le(&mut buf, 1); // DT_NEEDED
        push_u64_le(&mut buf, s_libc as u64);
        push_u64_le(&mut buf, 1); // DT_NEEDED
        push_u64_le(&mut buf, s_libm as u64);
        push_u64_le(&mut buf, 30); // DT_FLAGS
        push_u64_le(&mut buf, 0x8); // DF_BIND_NOW
        push_u64_le(&mut buf, 0); // DT_NULL
        push_u64_le(&mut buf, 0);
        let dynamic_size = buf.len() - dynamic_off;

        // Section headers (7 entries * 64 bytes: NULL, .text, .shstrtab, .dynstr, .dynsym, .dynamic, .bss)
        let shoff = buf.len();
        let push_sh64 = |b: &mut Vec<u8>,
                         name: u32,
                         ty: u32,
                         flags: u64,
                         addr: u64,
                         off: u64,
                         sz: u64,
                         link: u32,
                         entsz: u64| {
            push_u32_le(b, name);
            push_u32_le(b, ty);
            push_u64_le(b, flags);
            push_u64_le(b, addr);
            push_u64_le(b, off);
            push_u64_le(b, sz);
            push_u32_le(b, link);
            push_u32_le(b, 0); // sh_info
            push_u64_le(b, 8); // sh_addralign
            push_u64_le(b, entsz);
        };
        push_sh64(&mut buf, 0, 0, 0, 0, 0, 0, 0, 0); // 0: NULL
        push_sh64(&mut buf, name_text, 1, 0x6, 0x1000, text_off as u64, text_size as u64, 0, 0); // 1: .text
        push_sh64(&mut buf, name_shstr, 3, 0, 0, shstr_off as u64, shstr_size as u64, 0, 0); // 2: .shstrtab
        push_sh64(&mut buf, name_dynstr, 3, 0x2, 0x2000, dynstr_off as u64, dynstr_size as u64, 0, 0); // 3: .dynstr
        push_sh64(&mut buf, name_dynsym, 11, 0x2, 0x2200, dynsym_off as u64, dynsym_size as u64, 3, 24); // 4: .dynsym
        push_sh64(&mut buf, name_dynamic, 6, 0x3, 0x3000, dynamic_off as u64, dynamic_size as u64, 3, 16); // 5: .dynamic
        push_sh64(&mut buf, name_bss, 8, 0x3, 0x4000, 0, 4096, 0, 0); // 6: .bss (SHT_NOBITS)

        // Fill Program Headers
        // 0: PT_GNU_STACK (RW, non-exec -> DEP=true)
        write_u32_le(&mut buf, phoff, 0x6474_e551);
        write_u32_le(&mut buf, phoff + 4, 0x6); // PF_R | PF_W
        // 1: PT_GNU_RELRO
        write_u32_le(&mut buf, phoff + 56, 0x6474_e552);
        write_u32_le(&mut buf, phoff + 56 + 4, 0x4);
        // 2: PT_DYNAMIC
        write_u32_le(&mut buf, phoff + 112, 2);
        write_u32_le(&mut buf, phoff + 112 + 4, 0x6);
        write_u64_le(&mut buf, phoff + 112 + 8, dynamic_off as u64);
        write_u64_le(&mut buf, phoff + 112 + 16, 0x3000);
        write_u64_le(&mut buf, phoff + 112 + 32, dynamic_size as u64);

        // Fill ELF64 Header
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 2; // 64-bit
        buf[5] = 1; // little-endian
        buf[6] = 1; // EV_CURRENT
        write_u16_le(&mut buf, 16, 3); // ET_DYN (PIE / shared object)
        write_u16_le(&mut buf, 18, 0x3e); // x86_64
        write_u32_le(&mut buf, 20, 1); // version
        write_u64_le(&mut buf, 24, 0x1000); // e_entry
        write_u64_le(&mut buf, 32, phoff as u64);
        write_u64_le(&mut buf, 40, shoff as u64);
        write_u16_le(&mut buf, 52, 64); // e_ehsize
        write_u16_le(&mut buf, 54, 56); // e_phentsize
        write_u16_le(&mut buf, 56, phnum as u16);
        write_u16_le(&mut buf, 58, 64); // e_shentsize
        write_u16_le(&mut buf, 60, 7); // e_shnum
        write_u16_le(&mut buf, 62, 2); // e_shstrndx -> .shstrtab

        buf
    }

    /// Build a minimal valid ELF32 big-endian executable (`ET_EXEC`, MIPS).
    fn build_synthetic_elf32_be() -> Vec<u8> {
        let mut buf = Vec::with_capacity(52);
        buf.extend_from_slice(b"\x7fELF");
        buf.push(1); // 32-bit
        buf.push(2); // big-endian
        buf.push(1); // version
        buf.resize(16, 0);
        push_u16_be(&mut buf, 2); // ET_EXEC
        push_u16_be(&mut buf, 0x08); // MIPS
        push_u32_be(&mut buf, 1); // e_version
        push_u32_be(&mut buf, 0x0040_1000); // e_entry
        push_u32_be(&mut buf, 0); // e_phoff
        push_u32_be(&mut buf, 0); // e_shoff
        push_u32_be(&mut buf, 0); // e_flags
        push_u16_be(&mut buf, 52); // e_ehsize
        push_u16_be(&mut buf, 32); // e_phentsize
        push_u16_be(&mut buf, 0); // e_phnum
        push_u16_be(&mut buf, 40); // e_shentsize
        push_u16_be(&mut buf, 0); // e_shnum
        push_u16_be(&mut buf, 0); // e_shstrndx
        buf
    }

    /// Build a minimal valid WebAssembly binary with Type, Import, Function,
    /// Export, Start, Code, and Custom ("name") sections.
    fn build_synthetic_wasm(extra_exports: usize) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"\0asm");
        out.extend_from_slice(&1u32.to_le_bytes());

        let push_sec = |dst: &mut Vec<u8>, id: u8, payload: &[u8]| {
            dst.push(id);
            encode_leb_u32(payload.len() as u32, dst);
            dst.extend_from_slice(payload);
        };

        // Type section: 1 func type () -> ()
        push_sec(&mut out, 1, &[1, 0x60, 0, 0]);

        // Import section: 2 imports (env.log func, env.memory memory)
        let mut imp = Vec::new();
        encode_leb_u32(2, &mut imp);
        // import 0: env.log (func, type 0)
        imp.push(3);
        imp.extend_from_slice(b"env");
        imp.push(3);
        imp.extend_from_slice(b"log");
        imp.push(0x00);
        imp.push(0);
        // import 1: env.memory (memory, min=1, max=16)
        imp.push(3);
        imp.extend_from_slice(b"env");
        imp.push(6);
        imp.extend_from_slice(b"memory");
        imp.push(0x02);
        imp.push(0x01); // has max
        imp.push(1);
        imp.push(16);
        push_sec(&mut out, 2, &imp);

        // Function section: 1 defined func (type 0)
        push_sec(&mut out, 3, &[1, 0]);

        // Export section
        let mut exp = Vec::new();
        encode_leb_u32((2 + extra_exports) as u32, &mut exp);
        // export 0: _Z3addii (func 1)
        let n0 = b"_Z3addii";
        encode_leb_u32(n0.len() as u32, &mut exp);
        exp.extend_from_slice(n0);
        exp.push(0x00);
        encode_leb_u32(1, &mut exp);
        // export 1: main_entry (func 1)
        let n1 = b"main_entry";
        encode_leb_u32(n1.len() as u32, &mut exp);
        exp.extend_from_slice(n1);
        exp.push(0x00);
        encode_leb_u32(1, &mut exp);
        for i in 0..extra_exports {
            let nm = format!("exported_symbol_with_descriptive_name_{i:05}");
            encode_leb_u32(nm.len() as u32, &mut exp);
            exp.extend_from_slice(nm.as_bytes());
            exp.push(0x00);
            encode_leb_u32(1, &mut exp);
        }
        push_sec(&mut out, 7, &exp);

        // Start section: func index 1
        push_sec(&mut out, 8, &[1]);

        // Code section: 1 empty function body
        push_sec(&mut out, 10, &[1, 2, 0, 0x0b]);

        // Custom section: "name"
        let mut custom = Vec::new();
        custom.push(4);
        custom.extend_from_slice(b"name");
        custom.extend_from_slice(&[0x01, 0x02, 0x00, 0x00]);
        push_sec(&mut out, 0, &custom);

        out
    }

    #[test]
    fn detect_magic_identifies_pe_elf_wasm_and_rejects_other() {
        assert_eq!(detect_magic(b"MZ\x90\x00"), Some("pe"));
        assert_eq!(detect_magic(b"\x7fELF\x02\x01"), Some("elf"));
        assert_eq!(detect_magic(b"\0asm\x01\x00\x00\x00"), Some("wasm"));
        assert_eq!(detect_magic(b"PK\x03\x04"), None);
        assert_eq!(detect_magic(b""), None);
    }

    #[test]
    fn demangle_handles_rust_legacy_itanium_rust_v0_msvc_and_bounds() {
        // Rust legacy with hash + escapes
        assert_eq!(
            demangle("_ZN3std2io5stdio6_print17h1234567890abcdefE").as_deref(),
            Some("std::io::stdio::_print")
        );
        assert_eq!(
            demangle("_ZN40_$LT$T$u20$as$u20$core..fmt..Display$GT$3fmt17h0123456789abcdefE")
                .as_deref(),
            Some("<T as core::fmt::Display>::fmt")
        );
        assert_eq!(
            demangle("_ZN3foo12bar$C$$u20$x17h0000000000000000E").as_deref(),
            Some("foo::bar, x")
        );

        // Itanium C++
        assert_eq!(demangle("_Z3fooi").as_deref(), Some("foo(int)"));
        assert_eq!(demangle("_Z3barv").as_deref(), Some("bar()"));
        assert_eq!(demangle("_Z4testPKc").as_deref(), Some("test(const char*)"));
        assert_eq!(
            demangle("_ZN3app6Widget4drawEv").as_deref(),
            Some("app::Widget::draw()")
        );
        assert_eq!(
            demangle("_ZTV6Widget").as_deref(),
            Some("vtable for Widget")
        );

        // Rust v0 (RFC 2603)
        assert_eq!(
            demangle("_RNvNtCs1234_4core3fmt5write").as_deref(),
            Some("core::fmt::write")
        );
        assert_eq!(
            demangle("_RINvNtCs1_3std3vec3newlE").as_deref(),
            Some("std::vec::new<i32>")
        );

        // MSVC
        assert_eq!(
            demangle("?draw@Widget@app@@QEAAXXZ").as_deref(),
            Some("app::Widget::draw")
        );
        assert_eq!(
            demangle("??0Widget@app@@QEAA@XZ").as_deref(),
            Some("app::Widget::Widget")
        );
        assert_eq!(
            demangle("??1Widget@app@@UEAA@XZ").as_deref(),
            Some("app::Widget::~Widget")
        );

        // Unrecognized / unchanged / adversarial bounds
        assert_eq!(demangle("printf"), None);
        assert_eq!(demangle(""), None);
        assert_eq!(demangle(&format!("_Z{}", "1a".repeat(3000))), None);
        assert_eq!(demangle("_Z9999999999999999foo"), None);
        assert_eq!(demangle("_RBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"), None);
    }

    #[test]
    fn inspect_synthetic_pe64_extracts_sections_mitigations_exports_imports() {
        let bytes = build_synthetic_pe64(&[], true);
        let file = write_temp_bin("sample.dll", &bytes);
        let root = file.parent().unwrap().to_string_lossy().to_string();

        let (val, rendered) = inspect(&file, &root, 1, None, None).unwrap();
        let _ = std::fs::remove_file(&file);

        assert_eq!(val["format"], "binary");
        assert_eq!(val["binaryFormat"], "pe");
        assert_eq!(val["arch"], "x86_64");
        assert_eq!(val["bits"], 64);
        assert_eq!(val["endian"], "little");
        assert_eq!(val["entryPoint"], "0x1000");
        assert_eq!(val["revision"], sha256_hex(&bytes));
        assert_eq!(val["complete"], true);
        assert_eq!(val["nextOffset"], Value::Null);
        assert!(response_bytes(&val, &rendered) <= PAGE_BYTES);

        // Mitigations
        assert_eq!(val["mitigations"]["aslr"], true);
        assert_eq!(val["mitigations"]["highEntropyVa"], true);
        assert_eq!(val["mitigations"]["dep"], true);
        assert_eq!(val["mitigations"]["cfg"], true);
        assert_eq!(val["mitigations"]["hasAuthenticode"], true);

        // Sections
        let secs = val["sections"].as_array().unwrap();
        assert_eq!(secs.len(), 2);
        assert_eq!(secs[0]["name"], ".text");
        assert_eq!(secs[0]["permissions"], "R-X");
        assert_eq!(secs[1]["name"], ".rdata");
        assert_eq!(secs[1]["permissions"], "R--");

        // Exports: init_plugin, demangled rust export, forwarder, ordinal-only
        let exports = val["exports"].as_array().unwrap();
        assert_eq!(exports.len(), 4);
        assert_eq!(exports[0]["name"], "init_plugin");
        assert_eq!(exports[1]["demangled"], "demo::widget::init");
        assert_eq!(exports[2]["forwarder"], "NTDLL.RtlAllocateHeap");
        assert_eq!(exports[3]["name"], "#4");

        // Imports: KERNEL32.dll (GetLastError + #42)
        let imports = val["imports"].as_array().unwrap();
        assert_eq!(imports.len(), 2);
        assert_eq!(imports[0]["library"], "KERNEL32.dll");
        assert_eq!(imports[0]["name"], "GetLastError");
        assert_eq!(imports[1]["name"], "#42");
        assert_eq!(imports[1]["ordinal"], 42);
        assert_eq!(val["items"].as_array().unwrap().len(), 6);
    }

    #[test]
    fn inspect_synthetic_elf64_and_elf32_be() {
        let bytes = build_synthetic_elf64();
        let file = write_temp_bin("sample.so", &bytes);
        let root = file.parent().unwrap().to_string_lossy().to_string();

        let (val, rendered) = inspect(&file, &root, 1, None, None).unwrap();
        let _ = std::fs::remove_file(&file);

        assert_eq!(val["binaryFormat"], "elf");
        assert_eq!(val["arch"], "x86_64");
        assert_eq!(val["bits"], 64);
        assert_eq!(val["endian"], "little");
        assert_eq!(val["mitigations"]["dep"], true);
        assert_eq!(val["mitigations"]["relro"], "full");
        assert_eq!(val["mitigations"]["pie"], true);
        assert_eq!(val["mitigations"]["canary"], true);
        assert!(response_bytes(&val, &rendered) <= PAGE_BYTES);

        let libs = val["libraries"].as_array().unwrap();
        assert_eq!(libs.len(), 2);
        assert_eq!(libs[0], "libc.so.6");
        assert_eq!(libs[1], "libm.so.6");

        let exports = val["exports"].as_array().unwrap();
        assert_eq!(exports.len(), 2);
        assert_eq!(exports[0]["demangled"], "app::Widget::draw()");
        assert_eq!(exports[1]["binding"], "weak");

        let imports = val["imports"].as_array().unwrap();
        assert_eq!(imports.len(), 2);
        assert_eq!(imports[0]["name"], "__stack_chk_fail");

        // ELF32 big-endian check
        let be_bytes = build_synthetic_elf32_be();
        let rep = elf::parse(&be_bytes).unwrap();
        assert_eq!(rep.bits, 32);
        assert_eq!(rep.endian, "big");
        assert_eq!(rep.arch, "mips");
        assert_eq!(rep.elf_type, "ET_EXEC");
        assert_eq!(rep.entry_point, 0x0040_1000);
        assert!(!rep.mitigations.pie);
        assert_eq!(rep.mitigations.relro, "none");
    }

    #[test]
    fn inspect_synthetic_wasm_extracts_sections_imports_exports_start() {
        let bytes = build_synthetic_wasm(0);
        let file = write_temp_bin("sample.wasm", &bytes);
        let root = file.parent().unwrap().to_string_lossy().to_string();

        let (val, rendered) = inspect(&file, &root, 1, None, None).unwrap();
        let _ = std::fs::remove_file(&file);

        assert_eq!(val["binaryFormat"], "wasm");
        assert_eq!(val["arch"], "wasm32");
        assert_eq!(val["bits"], 32);
        assert_eq!(val["entryPoint"], "func#1");
        assert!(response_bytes(&val, &rendered) <= PAGE_BYTES);

        let secs = val["sections"].as_array().unwrap();
        assert!(secs.iter().any(|s| s["name"] == "custom:name"));
        assert!(secs.iter().any(|s| s["name"] == "import"));
        assert!(secs.iter().any(|s| s["name"] == "export"));

        let exports = val["exports"].as_array().unwrap();
        assert_eq!(exports.len(), 2);
        assert_eq!(exports[0]["name"], "_Z3addii");
        assert_eq!(exports[0]["demangled"], "add(int, int)");

        let imports = val["imports"].as_array().unwrap();
        assert_eq!(imports.len(), 2);
        assert_eq!(imports[0]["module"], "env");
        assert_eq!(imports[0]["name"], "log");
        assert_eq!(imports[0]["kind"], "func");
        assert_eq!(imports[1]["kind"], "memory");
    }

    #[test]
    fn malformed_truncated_and_overflow_inputs_return_eparam_without_panic() {
        let root = std::env::temp_dir().to_string_lossy().to_string();

        // 1. Unknown magic
        let f1 = write_temp_bin("bad-magic.bin", b"NOT_A_BINARY_HEADER_1234567890");
        assert_eq!(inspect(&f1, &root, 1, None, None).unwrap_err().code, "EPARAM");
        let _ = std::fs::remove_file(&f1);

        // 2. Truncated PE
        let f2 = write_temp_bin("trunc.exe", b"MZ\x90\x00\x03\x00");
        assert_eq!(inspect(&f2, &root, 1, None, None).unwrap_err().code, "EPARAM");
        let _ = std::fs::remove_file(&f2);

        // 3. PE with overflowing e_lfanew = u32::MAX
        let mut bad_lfanew = vec![0u8; 64];
        bad_lfanew[0..2].copy_from_slice(b"MZ");
        write_u32_le(&mut bad_lfanew, 0x3c, u32::MAX);
        assert!(pe::parse(&bad_lfanew).is_err());

        // 4. PE with excessive section count (> 256)
        let mut huge_sec = build_synthetic_pe64(&[], false);
        write_u16_le(&mut huge_sec, 0x80 + 4 + 2, 1000);
        assert!(pe::parse(&huge_sec).is_err());

        // 5. PE with illegal export directory RVA
        let mut bad_rva = build_synthetic_pe64(&[], false);
        write_u32_le(&mut bad_rva, 0x80 + 24 + 112, 0xdead_beef);
        assert!(pe::parse(&bad_rva).is_err());

        // 6. Truncated ELF / invalid class / overflowing shnum
        assert!(elf::parse(b"\x7fELF\x02\x01").is_err());
        let mut bad_elf = build_synthetic_elf64();
        bad_elf[4] = 9; // invalid class
        assert!(elf::parse(&bad_elf).is_err());
        let mut huge_elf_sh = build_synthetic_elf64();
        write_u16_le(&mut huge_elf_sh, 60, 5000); // e_shnum > MAX_SECTIONS
        assert!(elf::parse(&huge_elf_sh).is_err());

        // 7. Malformed Wasm: bad version, invalid section id, overflowing LEB128, truncated payload
        assert!(wasm::parse(b"\0asm\x02\x00\x00\x00").is_err());
        assert!(wasm::parse(b"\0asm\x01\x00\x00\x00\x63\x00").is_err());
        assert!(wasm::parse(b"\0asm\x01\x00\x00\x00\x01\x80\x80\x80\x80\x80\x00").is_err());
        assert!(wasm::parse(b"\0asm\x01\x00\x00\x00\x01\x7f\x00").is_err());

        // 8. Invalid offset / limit parameters
        let ok_wasm = write_temp_bin("ok-param.wasm", &build_synthetic_wasm(0));
        assert_eq!(inspect(&ok_wasm, &root, 0, None, None).unwrap_err().code, "EPARAM");
        assert_eq!(
            inspect(&ok_wasm, &root, 1, Some(0), None).unwrap_err().code,
            "EPARAM"
        );
        assert_eq!(
            inspect(&ok_wasm, &root, 1, Some(201), None).unwrap_err().code,
            "EPARAM"
        );
        let _ = std::fs::remove_file(&ok_wasm);
    }

    #[test]
    fn pagination_enforces_32kib_budget_and_advances_honestly() {
        // Generate a Wasm binary with 400 long exports so a single limit=200 page
        // must be trimmed to satisfy response_bytes <= PAGE_BYTES (32 KiB).
        let bytes = build_synthetic_wasm(400);
        let file = write_temp_bin("large-exports.wasm", &bytes);
        let root = file.parent().unwrap().to_string_lossy().to_string();

        let mut offset = 1usize;
        let mut seen_indices = Vec::new();
        let mut pages = 0usize;

        loop {
            pages += 1;
            assert!(pages <= 50, "pagination failed to terminate");
            let (val, rendered) = inspect(&file, &root, offset, Some(200), None).unwrap();
            let total_bytes = response_bytes(&val, &rendered);
            assert!(
                total_bytes <= PAGE_BYTES,
                "page {pages} exceeded 32 KiB budget: {total_bytes} > {PAGE_BYTES}"
            );

            let items = val["items"].as_array().unwrap();
            assert!(!items.is_empty(), "page {pages} made zero forward progress");
            for item in items {
                seen_indices.push(item["index"].as_u64().unwrap() as usize);
            }

            let complete = val["complete"].as_bool().unwrap();
            if complete {
                assert_eq!(val["nextOffset"], Value::Null);
                break;
            } else {
                let next = val["nextOffset"].as_u64().unwrap() as usize;
                assert_eq!(next, offset + items.len());
                offset = next;
            }
        }

        let _ = std::fs::remove_file(&file);
        // 402 exports + 2 imports = 404 total items
        assert_eq!(seen_indices.len(), 404);
        assert!(pages >= 3, "expected 32 KiB budget to split across multiple pages");
        let expected: Vec<usize> = (1..=404).collect();
        assert_eq!(seen_indices, expected);
    }

    #[test]
    fn pe_circular_forwarder_and_large_export_pagination_are_safe() {
        // 1. Self-referential / circular forwarder inside export directory must
        //    terminate immediately and record the forwarder string safely.
        let mut pe = build_synthetic_pe64(&[], true);
        // Replace "NTDLL.RtlAllocateHeap" bytes with "SELF.fwd_alloc\0\0\0\0\0\0\0"
        if let Some(pos) = pe
            .windows(b"NTDLL.RtlAllocateHeap".len())
            .position(|w| w == b"NTDLL.RtlAllocateHeap")
        {
            pe[pos..pos + 15].copy_from_slice(b"SELF.fwd_alloc\0");
        }
        let rep = pe::parse(&pe).unwrap();
        let fwd = rep.exports.iter().find(|e| e.name == "fwd_alloc").unwrap();
        assert_eq!(fwd.forwarder.as_deref(), Some("SELF.fwd_alloc"));

        // 2. Large PE export table pagination stays strictly <= 32 KiB
        let extra: Vec<String> = (0..250)
            .map(|i| format!("exported_native_api_function_with_long_name_{i:04}"))
            .collect();
        let big_pe = build_synthetic_pe64(&extra, false);
        let file = write_temp_bin("big-exports.dll", &big_pe);
        let root = file.parent().unwrap().to_string_lossy().to_string();

        let (val, rendered) = inspect(&file, &root, 1, Some(200), None).unwrap();
        let _ = std::fs::remove_file(&file);
        assert!(response_bytes(&val, &rendered) <= PAGE_BYTES);
        assert_eq!(val["complete"], false);
        assert_eq!(val["total"], 255); // 2 base + 250 extra + 1 ordinal + 2 imports
        let first_len = val["items"].as_array().unwrap().len();
        assert!(first_len > 0 && first_len < 255);
        assert_eq!(val["nextOffset"], (first_len + 1) as u64);
    }

    #[test]
    fn pe32_32bit_header_and_imports_parse_cleanly() {
        let mut rdata = Vec::<u8>::new();
        let rdata_rva: u32 = 0x2000;
        let rdata_raw: u32 = 0x200;

        // 2 descriptors (1 real + 1 null) = 40 bytes
        rdata.resize(40, 0);
        let dll_rva = rdata_rva + rdata.len() as u32;
        rdata.extend_from_slice(b"USER32.dll\0");
        while rdata.len() % 4 != 0 {
            rdata.push(0);
        }
        let hn_rva = rdata_rva + rdata.len() as u32;
        push_u16_le(&mut rdata, 0);
        rdata.extend_from_slice(b"MessageBoxA\0");
        while rdata.len() % 4 != 0 {
            rdata.push(0);
        }
        let thunk_rva = rdata_rva + rdata.len() as u32;
        push_u32_le(&mut rdata, hn_rva);
        push_u32_le(&mut rdata, 0x8000_0007); // PE32 ordinal #7
        push_u32_le(&mut rdata, 0);

        write_u32_le(&mut rdata, 0, thunk_rva);
        write_u32_le(&mut rdata, 12, dll_rva);
        write_u32_le(&mut rdata, 16, thunk_rva);

        let mut buf = vec![0u8; 0x200];
        buf[0..2].copy_from_slice(b"MZ");
        let pe_off = 0x40usize;
        write_u32_le(&mut buf, 0x3c, pe_off as u32);
        buf[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");

        let coff = pe_off + 4;
        write_u16_le(&mut buf, coff, 0x014c); // x86
        write_u16_le(&mut buf, coff + 2, 1); // 1 section
        write_u16_le(&mut buf, coff + 16, 224); // PE32 optional header size

        let opt = pe_off + 24;
        write_u16_le(&mut buf, opt, 0x010b); // PE32
        write_u32_le(&mut buf, opt + 16, 0x1000); // entry
        write_u32_le(&mut buf, opt + 28, 0x0040_0000); // image base
        write_u32_le(&mut buf, opt + 60, 0x200);
        write_u16_le(&mut buf, opt + 70, 0x0040 | 0x0100); // ASLR + DEP
        write_u32_le(&mut buf, opt + 92, 16);

        let dd = opt + 96;
        write_u32_le(&mut buf, dd + 8, rdata_rva);
        write_u32_le(&mut buf, dd + 12, rdata.len() as u32);

        let sec = opt + 224;
        buf[sec..sec + 6].copy_from_slice(b".rdata");
        write_u32_le(&mut buf, sec + 8, rdata.len() as u32);
        write_u32_le(&mut buf, sec + 12, rdata_rva);
        write_u32_le(&mut buf, sec + 16, rdata.len() as u32);
        write_u32_le(&mut buf, sec + 20, rdata_raw);
        write_u32_le(&mut buf, sec + 36, 0x4000_0040);

        buf.extend_from_slice(&rdata);

        let rep = pe::parse(&buf).unwrap();
        assert_eq!(rep.arch, "x86");
        assert_eq!(rep.bits, 32);
        assert!(rep.mitigations.aslr);
        assert!(rep.mitigations.dep);
        assert!(!rep.mitigations.cfg);
        assert!(!rep.mitigations.has_authenticode);
        assert_eq!(rep.imports.len(), 2);
        assert_eq!(rep.imports[0].library, "USER32.dll");
        assert_eq!(rep.imports[0].name, "MessageBoxA");
        assert_eq!(rep.imports[1].name, "#7");
        assert_eq!(rep.imports[1].ordinal, Some(7));
    }

    #[test]
    fn elf64_symtab_fallback_and_partial_relro() {
        let mut buf = build_synthetic_elf64();
        // Change .dynsym (shdr index 4) type from SHT_DYNSYM(11) to SHT_SYMTAB(2)
        // and remove DF_BIND_NOW from .dynamic to exercise .symtab fallback + partial RELRO.
        let shoff = u64::from_le_bytes(buf[40..48].try_into().unwrap()) as usize;
        let sym_sh_off = shoff + 4 * 64;
        write_u32_le(&mut buf, sym_sh_off + 4, 2); // SHT_SYMTAB

        let dyn_sh_off = shoff + 5 * 64;
        let dyn_file_off = u64::from_le_bytes(buf[dyn_sh_off + 24..dyn_sh_off + 32].try_into().unwrap()) as usize;
        // Zero out the 3rd dynamic entry (DT_FLAGS / DF_BIND_NOW at dyn_file_off + 32)
        write_u64_le(&mut buf, dyn_file_off + 32, 0);
        write_u64_le(&mut buf, dyn_file_off + 40, 0);

        let rep = elf::parse(&buf).unwrap();
        assert_eq!(rep.mitigations.relro, "partial");
        assert_eq!(rep.exports.len(), 2);
        assert_eq!(rep.imports.len(), 2);
    }

    #[test]
    fn read_bounded_bytes_rejects_file_exceeding_cap_even_with_stale_hint() {
        let file = write_temp_bin("bounded-cap.bin", &[0xAB; 64]);
        let ok = read_bounded_bytes(&file, 64, 0).unwrap();
        assert_eq!(ok.len(), 64);

        let err = read_bounded_bytes(&file, 32, 0).unwrap_err();
        let _ = std::fs::remove_file(&file);
        assert_eq!(err.code, "EPAGE");
    }

    #[test]
    fn paginate_and_render_never_stalls_when_single_item_exceeds_page_budget() {
        let huge = "X".repeat(16 * 1024);
        let parsed = ParsedBinary {
            binary_format: "elf",
            arch: "x86_64".to_string(),
            bits: 64,
            endian: "little",
            entry_point: Some("0x1000".to_string()),
            sections: Vec::new(),
            section_lines: Vec::new(),
            mitigations: json!({ "dep": true }),
            mitigation_summary: "dep=true".to_string(),
            libraries: Vec::new(),
            export_count: 2,
            import_count: 0,
            items: vec![
                BinaryItem {
                    is_export: true,
                    payload: json!({ "rowType": "export", "name": huge }),
                    rendered_line: format!("export {}", "Y".repeat(16 * 1024)),
                },
                BinaryItem {
                    is_export: true,
                    payload: json!({ "rowType": "export", "name": "normal_symbol" }),
                    rendered_line: "export normal_symbol".to_string(),
                },
            ],
            notes: Vec::new(),
        };

        // Page 1: item 0 alone exceeds PAGE_BYTES, so it is compacted instead of stalling at offset 1.
        let (p1, r1) = paginate_and_render("libdemo.so", 1024, "rev1", &parsed, 1, 10).unwrap();
        assert!(response_bytes(&p1, &r1) <= PAGE_BYTES);
        assert_eq!(p1["items"].as_array().unwrap().len(), 1);
        assert_eq!(p1["items"][0]["truncated"], true);
        assert_eq!(p1["complete"], false);
        assert_eq!(p1["nextOffset"], 2);

        // Page 2 advances cleanly to the remaining normal item and completes.
        let (p2, r2) = paginate_and_render("libdemo.so", 1024, "rev1", &parsed, 2, 10).unwrap();
        assert!(response_bytes(&p2, &r2) <= PAGE_BYTES);
        assert_eq!(p2["items"].as_array().unwrap().len(), 1);
        assert_eq!(p2["items"][0]["name"], "normal_symbol");
        assert_eq!(p2["complete"], true);
        assert_eq!(p2["nextOffset"], Value::Null);

        // If even metadata + compacted entry cannot fit PAGE_BYTES, return EPAGE instead of stalling.
        let huge_path = "p".repeat(PAGE_BYTES);
        let err = paginate_and_render(&huge_path, 1024, "rev1", &parsed, 1, 10).unwrap_err();
        assert_eq!(err.code, "EPAGE");
    }
}
