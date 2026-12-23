//! Pure-Rust WebAssembly binary parser (`.wasm`).
//!
//! Validates `\0asm` magic and version 1, parses all standard sections and custom
//! section names using bounded LEB128 decoding, computes per-section Shannon
//! entropy, and lists all imports and exports with best-effort demangling.

use super::demangle::demangle;
use super::entropy::analyze_section_entropy;

const MAX_SECTIONS: usize = 1_024;
const MAX_ITEMS: usize = 50_000;
const MAX_NAME_BYTES: usize = 4_096;

#[derive(Debug, Clone)]
pub struct WasmSection {
    pub id: u8,
    pub name: String,
    pub file_offset: usize,
    pub size: usize,
    pub item_count: Option<u32>,
    pub entropy: f64,
    pub entropy_class: &'static str,
}

#[derive(Debug, Clone)]
pub struct WasmImport {
    pub module: String,
    pub name: String,
    pub kind: &'static str,
    pub demangled: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WasmExport {
    pub name: String,
    pub kind: &'static str,
    pub index: u32,
    pub demangled: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WasmReport {
    pub start_function: Option<u32>,
    pub sections: Vec<WasmSection>,
    pub libraries: Vec<String>,
    pub imports: Vec<WasmImport>,
    pub exports: Vec<WasmExport>,
    pub notes: Vec<String>,
}

/// Parse a WebAssembly binary module from raw bytes.
pub fn parse(data: &[u8]) -> Result<WasmReport, String> {
    if data.len() < 8 {
        return Err(format!(
            "file too small for WebAssembly header ({} < 8 bytes)",
            data.len()
        ));
    }
    if data.get(0..4) != Some(b"\0asm") {
        return Err("missing \\0asm WebAssembly magic".to_string());
    }
    let version = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    if version != 1 {
        return Err(format!(
            "unsupported WebAssembly version {version} (expected 1)"
        ));
    }

    let mut pos = 8usize;
    let mut sections: Vec<WasmSection> = Vec::new();
    let mut libraries: Vec<String> = Vec::new();
    let mut imports: Vec<WasmImport> = Vec::new();
    let mut exports: Vec<WasmExport> = Vec::new();
    let mut start_function: Option<u32> = None;
    let mut notes: Vec<String> = Vec::new();

    while pos < data.len() {
        if sections.len() >= MAX_SECTIONS {
            return Err(format!(
                "WebAssembly section count exceeds safety limit ({MAX_SECTIONS})"
            ));
        }

        let section_id = data[pos];
        pos += 1;
        let payload_len = read_leb_u32(data, &mut pos)? as usize;
        let payload_start = pos;
        let payload_end = payload_start
            .checked_add(payload_len)
            .ok_or_else(|| "WebAssembly section size overflow".to_string())?;
        if payload_end > data.len() {
            return Err(format!(
                "WebAssembly section id={section_id} truncated (need {payload_end} bytes, file has {})",
                data.len()
            ));
        }
        let payload = &data[payload_start..payload_end];
        pos = payload_end;

        let (entropy, entropy_class) = analyze_section_entropy(payload);

        let (name, item_count) = match section_id {
            0 => {
                let mut cpos = 0usize;
                let cname = read_name(payload, &mut cpos).unwrap_or_default();
                let label = if cname.is_empty() {
                    "custom".to_string()
                } else {
                    format!("custom:{cname}")
                };
                (label, None)
            }
            1 => ("type".to_string(), peek_vec_count(payload)),
            2 => {
                let count = parse_import_section(
                    payload,
                    &mut libraries,
                    &mut imports,
                    &mut notes,
                )?;
                ("import".to_string(), Some(count))
            }
            3 => ("function".to_string(), peek_vec_count(payload)),
            4 => ("table".to_string(), peek_vec_count(payload)),
            5 => ("memory".to_string(), peek_vec_count(payload)),
            6 => ("global".to_string(), peek_vec_count(payload)),
            7 => {
                let count = parse_export_section(payload, &mut exports, &mut notes)?;
                ("export".to_string(), Some(count))
            }
            8 => {
                let mut spos = 0usize;
                let idx = read_leb_u32(payload, &mut spos)?;
                start_function = Some(idx);
                ("start".to_string(), Some(1))
            }
            9 => ("element".to_string(), peek_vec_count(payload)),
            10 => ("code".to_string(), peek_vec_count(payload)),
            11 => ("data".to_string(), peek_vec_count(payload)),
            12 => ("datacount".to_string(), peek_vec_count(payload)),
            other => {
                return Err(format!("invalid WebAssembly section id {other}"));
            }
        };

        if entropy_class == "high_entropy_packed_or_encrypted" {
            notes.push(format!(
                "section {name} has high entropy ({entropy:.2}, {entropy_class})"
            ));
        }

        sections.push(WasmSection {
            id: section_id,
            name,
            file_offset: payload_start,
            size: payload_len,
            item_count,
            entropy,
            entropy_class,
        });
    }

    Ok(WasmReport {
        start_function,
        sections,
        libraries,
        imports,
        exports,
        notes,
    })
}

fn parse_import_section(
    payload: &[u8],
    libraries: &mut Vec<String>,
    imports: &mut Vec<WasmImport>,
    notes: &mut Vec<String>,
) -> Result<u32, String> {
    let mut pos = 0usize;
    let count = read_leb_u32(payload, &mut pos)?;
    let capped = (count as usize).min(MAX_ITEMS);
    if (count as usize) > MAX_ITEMS {
        notes.push(format!(
            "wasm import table capped at {MAX_ITEMS} (declared {count})"
        ));
    }

    for _ in 0..capped {
        let module = read_name(payload, &mut pos)?;
        let name = read_name(payload, &mut pos)?;
        let kind_byte = read_u8(payload, &mut pos)?;
        let kind = match kind_byte {
            0x00 => {
                // func: typeidx
                let _ = read_leb_u32(payload, &mut pos)?;
                "func"
            }
            0x01 => {
                // table: reftype (1 byte) + limits
                let _ = read_u8(payload, &mut pos)?;
                skip_limits(payload, &mut pos)?;
                "table"
            }
            0x02 => {
                // memory: limits
                skip_limits(payload, &mut pos)?;
                "memory"
            }
            0x03 => {
                // global: valtype (1 byte) + mutability (1 byte)
                let _ = read_u8(payload, &mut pos)?;
                let _ = read_u8(payload, &mut pos)?;
                "global"
            }
            0x04 => {
                // tag (exception handling): attr (1 byte) + typeidx
                let _ = read_u8(payload, &mut pos)?;
                let _ = read_leb_u32(payload, &mut pos)?;
                "tag"
            }
            other => {
                return Err(format!("invalid WebAssembly import kind 0x{other:02x}"));
            }
        };

        if !module.is_empty() && !libraries.contains(&module) {
            libraries.push(module.clone());
        }
        let demangled = demangle(&name);
        imports.push(WasmImport {
            module,
            name,
            kind,
            demangled,
        });
    }

    Ok(count)
}

fn parse_export_section(
    payload: &[u8],
    exports: &mut Vec<WasmExport>,
    notes: &mut Vec<String>,
) -> Result<u32, String> {
    let mut pos = 0usize;
    let count = read_leb_u32(payload, &mut pos)?;
    let capped = (count as usize).min(MAX_ITEMS);
    if (count as usize) > MAX_ITEMS {
        notes.push(format!(
            "wasm export table capped at {MAX_ITEMS} (declared {count})"
        ));
    }

    for _ in 0..capped {
        let name = read_name(payload, &mut pos)?;
        let kind_byte = read_u8(payload, &mut pos)?;
        let kind = match kind_byte {
            0x00 => "func",
            0x01 => "table",
            0x02 => "memory",
            0x03 => "global",
            0x04 => "tag",
            other => {
                return Err(format!("invalid WebAssembly export kind 0x{other:02x}"));
            }
        };
        let index = read_leb_u32(payload, &mut pos)?;
        let demangled = demangle(&name);
        exports.push(WasmExport {
            name,
            kind,
            index,
            demangled,
        });
    }

    Ok(count)
}

fn peek_vec_count(payload: &[u8]) -> Option<u32> {
    let mut pos = 0usize;
    read_leb_u32(payload, &mut pos).ok()
}

fn skip_limits(data: &[u8], pos: &mut usize) -> Result<(), String> {
    let flags = read_u8(data, pos)?;
    let has_max = (flags & 0x01) != 0;
    let is_mem64 = (flags & 0x04) != 0;
    if is_mem64 {
        let _ = read_leb_u64(data, pos)?;
        if has_max {
            let _ = read_leb_u64(data, pos)?;
        }
    } else {
        let _ = read_leb_u32(data, pos)?;
        if has_max {
            let _ = read_leb_u32(data, pos)?;
        }
    }
    Ok(())
}

fn read_u8(data: &[u8], pos: &mut usize) -> Result<u8, String> {
    let b = *data
        .get(*pos)
        .ok_or_else(|| "unexpected EOF in WebAssembly section".to_string())?;
    *pos += 1;
    Ok(b)
}

fn read_name(data: &[u8], pos: &mut usize) -> Result<String, String> {
    let len = read_leb_u32(data, pos)? as usize;
    if len > MAX_NAME_BYTES {
        return Err(format!(
            "WebAssembly name length ({len}) exceeds safety limit ({MAX_NAME_BYTES})"
        ));
    }
    let end = pos
        .checked_add(len)
        .ok_or_else(|| "WebAssembly name length overflow".to_string())?;
    let bytes = data
        .get(*pos..end)
        .ok_or_else(|| "unexpected EOF reading WebAssembly name".to_string())?;
    *pos = end;
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

/// Bounded unsigned 32-bit LEB128 decoder (at most 5 bytes).
pub fn read_leb_u32(data: &[u8], pos: &mut usize) -> Result<u32, String> {
    let mut result = 0u32;
    let mut shift = 0u32;

    for i in 0..5 {
        let byte = read_u8(data, pos)?;
        if i == 4 && byte >= 0x10 {
            return Err("LEB128 u32 overflow".to_string());
        }
        result |= ((byte & 0x7f) as u32) << shift;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
    }

    Err("unterminated LEB128 u32 (> 5 bytes)".to_string())
}

/// Bounded unsigned 64-bit LEB128 decoder (at most 10 bytes).
fn read_leb_u64(data: &[u8], pos: &mut usize) -> Result<u64, String> {
    let mut result = 0u64;
    let mut shift = 0u32;

    for i in 0..10 {
        let byte = read_u8(data, pos)?;
        if i == 9 && byte >= 0x02 {
            return Err("LEB128 u64 overflow".to_string());
        }
        result |= ((byte & 0x7f) as u64) << shift;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
    }

    Err("unterminated LEB128 u64 (> 10 bytes)".to_string())
}
