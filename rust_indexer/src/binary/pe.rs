//! Pure-Rust PE32 / PE32+ binary parser (`.exe`, `.dll`, `.node`, `.sys`).
//!
//! All offsets, RVA-to-file-offset mappings, string table scans, and directory
//! traversals use checked arithmetic and hard iteration caps so malformed or
//! adversarial PE files return structured errors instead of panicking or OOMing.

use super::demangle::demangle;
use super::entropy::analyze_section_entropy;
use std::collections::{BTreeMap, HashSet};

const MAX_SECTIONS: usize = 256;
const MAX_EXPORTS: usize = 50_000;
const MAX_IMPORT_DLLS: usize = 2_048;
const MAX_IMPORTS_PER_DLL: usize = 20_000;
const MAX_TOTAL_IMPORTS: usize = 50_000;
const MAX_CSTR_BYTES: usize = 512;

const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
const IMAGE_SCN_MEM_READ: u32 = 0x4000_0000;
const IMAGE_SCN_MEM_WRITE: u32 = 0x8000_0000;

const IMAGE_DLLCHAR_HIGH_ENTROPY_VA: u16 = 0x0020;
const IMAGE_DLLCHAR_DYNAMIC_BASE: u16 = 0x0040;
const IMAGE_DLLCHAR_NX_COMPAT: u16 = 0x0100;
const IMAGE_DLLCHAR_GUARD_CF: u16 = 0x4000;

#[derive(Debug, Clone)]
pub struct PeSection {
    pub name: String,
    pub virtual_address: u32,
    pub virtual_size: u32,
    pub raw_offset: u32,
    pub raw_size: u32,
    pub permissions: String,
    pub entropy: f64,
    pub entropy_class: &'static str,
}

#[derive(Debug, Clone)]
pub struct PeExport {
    pub name: String,
    pub demangled: Option<String>,
    pub rva: u32,
    pub ordinal: u32,
    pub forwarder: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PeImportSymbol {
    pub library: String,
    pub name: String,
    pub demangled: Option<String>,
    pub ordinal: Option<u16>,
}

#[derive(Debug, Clone)]
pub struct PeMitigations {
    pub aslr: bool,
    pub high_entropy_va: bool,
    pub dep: bool,
    pub cfg: bool,
    pub has_authenticode: bool,
}

#[derive(Debug, Clone)]
pub struct PeReport {
    pub arch: String,
    pub bits: u8,
    pub is_dll: bool,
    pub entry_point: u32,
    pub subsystem: u16,
    pub sections: Vec<PeSection>,
    pub mitigations: PeMitigations,
    pub libraries: Vec<String>,
    pub exports: Vec<PeExport>,
    pub imports: Vec<PeImportSymbol>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct DataDir {
    rva: u32,
    size: u32,
}

/// Parse a PE32 or PE32+ image from raw bytes.
pub fn parse(data: &[u8]) -> Result<PeReport, String> {
    if data.len() < 64 {
        return Err("file too small for DOS header (< 64 bytes)".to_string());
    }
    if data.get(0..2) != Some(b"MZ") {
        return Err("missing MZ DOS signature".to_string());
    }

    let e_lfanew = read_u32_le(data, 0x3c)? as usize;
    let coff_off = e_lfanew
        .checked_add(4)
        .ok_or_else(|| "e_lfanew overflow".to_string())?;
    let opt_off = coff_off
        .checked_add(20)
        .ok_or_else(|| "COFF header offset overflow".to_string())?;
    if opt_off > data.len() {
        return Err(format!(
            "e_lfanew (0x{e_lfanew:x}) points past end of file ({} bytes)",
            data.len()
        ));
    }
    if data.get(e_lfanew..coff_off) != Some(b"PE\0\0") {
        return Err("missing PE\\0\\0 signature at e_lfanew".to_string());
    }

    // COFF File Header (20 bytes)
    let machine = read_u16_le(data, coff_off)?;
    let num_sections = read_u16_le(data, coff_off + 2)? as usize;
    let ptr_symtab = read_u32_le(data, coff_off + 8)? as usize;
    let num_symbols = read_u32_le(data, coff_off + 12)? as usize;
    let size_of_opt = read_u16_le(data, coff_off + 16)? as usize;
    let characteristics = read_u16_le(data, coff_off + 18)?;

    if num_sections > MAX_SECTIONS {
        return Err(format!(
            "section count ({num_sections}) exceeds safety limit ({MAX_SECTIONS})"
        ));
    }

    let sec_table_off = opt_off
        .checked_add(size_of_opt)
        .ok_or_else(|| "optional header size overflow".to_string())?;
    if sec_table_off > data.len() {
        return Err("optional header extends past end of file".to_string());
    }
    if size_of_opt < 2 {
        return Err("missing PE optional header".to_string());
    }

    // Optional Header
    let opt_magic = read_u16_le(data, opt_off)?;
    let (bits, dd_rel_off, num_rva_rel_off) = match opt_magic {
        0x010b => {
            if size_of_opt < 96 {
                return Err(format!(
                    "PE32 optional header too small ({size_of_opt} < 96 bytes)"
                ));
            }
            (32u8, 96usize, 92usize)
        }
        0x020b => {
            if size_of_opt < 112 {
                return Err(format!(
                    "PE32+ optional header too small ({size_of_opt} < 112 bytes)"
                ));
            }
            (64u8, 112usize, 108usize)
        }
        other => {
            return Err(format!(
                "unsupported PE optional header magic 0x{other:04x} (expected 0x010b or 0x020b)"
            ));
        }
    };

    let entry_point = read_u32_le(data, opt_off + 16)?;
    let size_of_headers = read_u32_le(data, opt_off + 60)?;
    let subsystem = read_u16_le(data, opt_off + 68)?;
    let dll_characteristics = read_u16_le(data, opt_off + 70)?;
    let num_rva_and_sizes = read_u32_le(data, opt_off + num_rva_rel_off)? as usize;

    let dd_start = opt_off
        .checked_add(dd_rel_off)
        .ok_or_else(|| "data directory offset overflow".to_string())?;
    let max_dd_fit = sec_table_off.saturating_sub(dd_start) / 8;
    let dd_count = num_rva_and_sizes.min(16).min(max_dd_fit);

    let mut data_dirs = [DataDir { rva: 0, size: 0 }; 16];
    for (i, slot) in data_dirs.iter_mut().take(dd_count).enumerate() {
        let off = dd_start + i * 8;
        slot.rva = read_u32_le(data, off)?;
        slot.size = read_u32_le(data, off + 4)?;
    }

    // Section Table (40 bytes per entry)
    let sec_table_bytes = num_sections
        .checked_mul(40)
        .ok_or_else(|| "section table size overflow".to_string())?;
    let sec_table_end = sec_table_off
        .checked_add(sec_table_bytes)
        .ok_or_else(|| "section table end overflow".to_string())?;
    if sec_table_end > data.len() {
        return Err(format!(
            "section table truncated (need {sec_table_end} bytes, file has {})",
            data.len()
        ));
    }

    // Optional COFF string table (for long `/NNN` section names, e.g. MinGW/GCC).
    let coff_strtab_off = if ptr_symtab > 0 && num_symbols > 0 {
        num_symbols
            .checked_mul(18)
            .and_then(|sym_bytes| ptr_symtab.checked_add(sym_bytes))
            .filter(|&off| off < data.len())
    } else {
        None
    };

    let mut notes: Vec<String> = Vec::new();
    let mut sections: Vec<PeSection> = Vec::with_capacity(num_sections);

    for i in 0..num_sections {
        let off = sec_table_off + i * 40;
        let name_raw = data
            .get(off..off + 8)
            .ok_or_else(|| "section header out of bounds".to_string())?;
        let name = decode_section_name(name_raw, data, coff_strtab_off);
        let virtual_size = read_u32_le(data, off + 8)?;
        let virtual_address = read_u32_le(data, off + 12)?;
        let raw_size = read_u32_le(data, off + 16)?;
        let raw_offset = read_u32_le(data, off + 20)?;
        let sec_chars = read_u32_le(data, off + 36)?;

        let permissions = format_pe_perms(sec_chars);

        let (entropy, entropy_class) = if raw_size == 0 {
            (0.0, "normal")
        } else {
            let start = raw_offset as usize;
            let end = start.checked_add(raw_size as usize);
            match end {
                Some(e) if start < data.len() => {
                    let clamped_end = e.min(data.len());
                    if clamped_end < e {
                        notes.push(format!(
                            "section {name} raw data extends past EOF (clamped from {e} to {})",
                            data.len()
                        ));
                    }
                    let slice = &data[start..clamped_end];
                    analyze_section_entropy(slice)
                }
                _ => {
                    notes.push(format!(
                        "section {name} raw offset 0x{raw_offset:x} is out of file bounds"
                    ));
                    (0.0, "normal")
                }
            }
        };

        if entropy_class == "high_entropy_packed_or_encrypted" {
            notes.push(format!(
                "section {name} has high entropy ({entropy:.2}, {entropy_class})"
            ));
        }

        sections.push(PeSection {
            name,
            virtual_address,
            virtual_size,
            raw_offset,
            raw_size,
            permissions,
            entropy,
            entropy_class,
        });
    }

    // Security Mitigations
    let cert_dir = data_dirs[4];
    let mitigations = PeMitigations {
        aslr: (dll_characteristics & IMAGE_DLLCHAR_DYNAMIC_BASE) != 0,
        high_entropy_va: (dll_characteristics & IMAGE_DLLCHAR_HIGH_ENTROPY_VA) != 0,
        dep: (dll_characteristics & IMAGE_DLLCHAR_NX_COMPAT) != 0,
        cfg: (dll_characteristics & IMAGE_DLLCHAR_GUARD_CF) != 0,
        has_authenticode: cert_dir.size > 0,
    };

    // Export Directory (DataDirectory[0])
    let exports = parse_exports(data, &sections, size_of_headers, data_dirs[0], &mut notes)?;

    // Import Directory (DataDirectory[1])
    let (libraries, imports) = parse_imports(
        data,
        &sections,
        size_of_headers,
        bits == 64,
        data_dirs[1],
        &mut notes,
    )?;

    Ok(PeReport {
        arch: pe_machine_name(machine),
        bits,
        is_dll: (characteristics & 0x2000) != 0,
        entry_point,
        subsystem,
        sections,
        mitigations,
        libraries,
        exports,
        imports,
        notes,
    })
}

/// Safely translate a PE RVA into a file offset using checked arithmetic.
pub fn rva_to_offset(
    sections: &[PeSection],
    size_of_headers: u32,
    file_len: usize,
    rva: u32,
) -> Option<usize> {
    for sec in sections {
        if rva < sec.virtual_address {
            continue;
        }
        let delta = rva - sec.virtual_address;
        let span = sec.virtual_size.max(sec.raw_size);
        if delta < span && delta < sec.raw_size {
            let file_off = (sec.raw_offset as usize).checked_add(delta as usize)?;
            if file_off < file_len {
                return Some(file_off);
            }
        }
    }
    if rva < size_of_headers && (rva as usize) < file_len {
        return Some(rva as usize);
    }
    None
}

fn parse_exports(
    data: &[u8],
    sections: &[PeSection],
    size_of_headers: u32,
    dir: DataDir,
    notes: &mut Vec<String>,
) -> Result<Vec<PeExport>, String> {
    if dir.rva == 0 || dir.size == 0 {
        return Ok(Vec::new());
    }
    let dir_off = rva_to_offset(sections, size_of_headers, data.len(), dir.rva)
        .ok_or_else(|| format!("export directory RVA 0x{:x} does not map to file", dir.rva))?;
    if dir_off.checked_add(40).is_none_or(|e| e > data.len()) {
        return Err("export directory header truncated".to_string());
    }

    let ordinal_base = read_u32_le(data, dir_off + 16)?;
    let num_functions = read_u32_le(data, dir_off + 20)? as usize;
    let num_names = read_u32_le(data, dir_off + 24)? as usize;
    let addr_functions = read_u32_le(data, dir_off + 28)?;
    let addr_names = read_u32_le(data, dir_off + 32)?;
    let addr_name_ords = read_u32_le(data, dir_off + 36)?;

    if num_functions == 0 {
        return Ok(Vec::new());
    }

    let capped_funcs = num_functions.min(MAX_EXPORTS);
    if num_functions > MAX_EXPORTS {
        notes.push(format!(
            "export function table capped at {MAX_EXPORTS} (declared {num_functions})"
        ));
    }
    let capped_names = num_names.min(MAX_EXPORTS);
    if num_names > MAX_EXPORTS {
        notes.push(format!(
            "export name table capped at {MAX_EXPORTS} (declared {num_names})"
        ));
    }

    let eat_off = rva_to_offset(sections, size_of_headers, data.len(), addr_functions)
        .ok_or_else(|| format!("AddressOfFunctions RVA 0x{addr_functions:x} invalid"))?;

    // Map function index -> list of exported names (handles aliases cleanly).
    let mut names_by_idx: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    if capped_names > 0 {
        let ent_off = rva_to_offset(sections, size_of_headers, data.len(), addr_names)
            .ok_or_else(|| format!("AddressOfNames RVA 0x{addr_names:x} invalid"))?;
        let eot_off = rva_to_offset(sections, size_of_headers, data.len(), addr_name_ords)
            .ok_or_else(|| format!("AddressOfNameOrdinals RVA 0x{addr_name_ords:x} invalid"))?;

        for i in 0..capped_names {
            let Some(name_rva_off) = i.checked_mul(4).and_then(|d| ent_off.checked_add(d)) else {
                break;
            };
            let Some(ord_off) = i.checked_mul(2).and_then(|d| eot_off.checked_add(d)) else {
                break;
            };
            let Ok(name_rva) = read_u32_le(data, name_rva_off) else {
                notes.push("export name pointer table truncated".to_string());
                break;
            };
            let Ok(func_idx) = read_u16_le(data, ord_off) else {
                notes.push("export ordinal table truncated".to_string());
                break;
            };
            let idx = func_idx as usize;
            if idx >= capped_funcs {
                continue;
            }
            if let Some(str_off) = rva_to_offset(sections, size_of_headers, data.len(), name_rva) {
                let sym_name = read_cstr_bounded(data, str_off, MAX_CSTR_BYTES);
                if !sym_name.is_empty() {
                    names_by_idx.entry(idx).or_default().push(sym_name);
                }
            }
        }
    }

    let dir_end_rva = dir.rva.checked_add(dir.size).unwrap_or(u32::MAX);
    let mut exports = Vec::with_capacity(capped_funcs.min(256));

    for idx in 0..capped_funcs {
        let Some(entry_off) = idx.checked_mul(4).and_then(|d| eat_off.checked_add(d)) else {
            break;
        };
        let Ok(func_rva) = read_u32_le(data, entry_off) else {
            notes.push("export address table truncated".to_string());
            break;
        };
        if func_rva == 0 {
            continue;
        }
        let ordinal = ordinal_base.wrapping_add(idx as u32);

        // Forwarder check: RVA points inside the export directory range.
        // We read the forwarder string directly without recursive resolution,
        // so circular forwarders cannot cause infinite loops.
        let forwarder = if func_rva >= dir.rva && func_rva < dir_end_rva {
            rva_to_offset(sections, size_of_headers, data.len(), func_rva)
                .map(|off| read_cstr_bounded(data, off, MAX_CSTR_BYTES))
                .filter(|s| !s.is_empty())
        } else {
            None
        };

        if let Some(names) = names_by_idx.remove(&idx) {
            for name in names {
                let demangled = demangle(&name);
                exports.push(PeExport {
                    name,
                    demangled,
                    rva: func_rva,
                    ordinal,
                    forwarder: forwarder.clone(),
                });
                if exports.len() >= MAX_EXPORTS {
                    return Ok(exports);
                }
            }
        } else {
            exports.push(PeExport {
                name: format!("#{ordinal}"),
                demangled: None,
                rva: func_rva,
                ordinal,
                forwarder,
            });
            if exports.len() >= MAX_EXPORTS {
                return Ok(exports);
            }
        }
    }

    Ok(exports)
}

fn parse_imports(
    data: &[u8],
    sections: &[PeSection],
    size_of_headers: u32,
    is_pe64: bool,
    dir: DataDir,
    notes: &mut Vec<String>,
) -> Result<(Vec<String>, Vec<PeImportSymbol>), String> {
    if dir.rva == 0 || dir.size == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let desc_base = rva_to_offset(sections, size_of_headers, data.len(), dir.rva)
        .ok_or_else(|| format!("import directory RVA 0x{:x} does not map to file", dir.rva))?;

    let mut libraries: Vec<String> = Vec::new();
    let mut imports: Vec<PeImportSymbol> = Vec::new();
    let mut seen_thunk_tables: HashSet<usize> = HashSet::new();
    let thunk_size = if is_pe64 { 8usize } else { 4usize };

    for i in 0..MAX_IMPORT_DLLS {
        let Some(desc_off) = i.checked_mul(20).and_then(|d| desc_base.checked_add(d)) else {
            break;
        };
        if desc_off.checked_add(20).is_none_or(|e| e > data.len()) {
            notes.push("import descriptor table truncated before null terminator".to_string());
            break;
        }

        let orig_first_thunk = read_u32_le(data, desc_off)?;
        let time_stamp = read_u32_le(data, desc_off + 4)?;
        let forwarder_chain = read_u32_le(data, desc_off + 8)?;
        let name_rva = read_u32_le(data, desc_off + 12)?;
        let first_thunk = read_u32_le(data, desc_off + 16)?;

        if orig_first_thunk == 0
            && time_stamp == 0
            && forwarder_chain == 0
            && name_rva == 0
            && first_thunk == 0
        {
            break;
        }
        if name_rva == 0 {
            break;
        }

        let dll_name = match rva_to_offset(sections, size_of_headers, data.len(), name_rva) {
            Some(off) => {
                let s = read_cstr_bounded(data, off, MAX_CSTR_BYTES);
                if s.is_empty() {
                    "<unnamed>".to_string()
                } else {
                    s
                }
            }
            None => {
                notes.push(format!("import DLL name RVA 0x{name_rva:x} unmappable"));
                continue;
            }
        };

        if !libraries.contains(&dll_name) {
            libraries.push(dll_name.clone());
        }

        let thunk_rva = if orig_first_thunk != 0 {
            orig_first_thunk
        } else {
            first_thunk
        };
        if thunk_rva == 0 {
            continue;
        }
        let Some(thunk_base) = rva_to_offset(sections, size_of_headers, data.len(), thunk_rva)
        else {
            notes.push(format!(
                "import thunk table RVA 0x{thunk_rva:x} for {dll_name} unmappable"
            ));
            continue;
        };
        if !seen_thunk_tables.insert(thunk_base) {
            notes.push(format!(
                "duplicate/cyclic import thunk table at 0x{thunk_base:x} for {dll_name}"
            ));
            continue;
        }

        for j in 0..MAX_IMPORTS_PER_DLL {
            if imports.len() >= MAX_TOTAL_IMPORTS {
                notes.push(format!("import list capped at {MAX_TOTAL_IMPORTS} symbols"));
                return Ok((libraries, imports));
            }
            let Some(entry_off) = j
                .checked_mul(thunk_size)
                .and_then(|d| thunk_base.checked_add(d))
            else {
                break;
            };
            let entry_val = if is_pe64 {
                match read_u64_le(data, entry_off) {
                    Ok(v) => v,
                    Err(_) => break,
                }
            } else {
                match read_u32_le(data, entry_off) {
                    Ok(v) => v as u64,
                    Err(_) => break,
                }
            };
            if entry_val == 0 {
                break;
            }

            let is_ordinal = if is_pe64 {
                (entry_val & 0x8000_0000_0000_0000) != 0
            } else {
                (entry_val & 0x8000_0000) != 0
            };

            if is_ordinal {
                let ord = (entry_val & 0xffff) as u16;
                imports.push(PeImportSymbol {
                    library: dll_name.clone(),
                    name: format!("#{ord}"),
                    demangled: None,
                    ordinal: Some(ord),
                });
            } else {
                let hint_name_rva = (entry_val & 0x7fff_ffff) as u32;
                if let Some(hn_off) =
                    rva_to_offset(sections, size_of_headers, data.len(), hint_name_rva)
                {
                    if let Some(name_off) = hn_off.checked_add(2) {
                        let sym_name = read_cstr_bounded(data, name_off, MAX_CSTR_BYTES);
                        if !sym_name.is_empty() {
                            let demangled = demangle(&sym_name);
                            imports.push(PeImportSymbol {
                                library: dll_name.clone(),
                                name: sym_name,
                                demangled,
                                ordinal: None,
                            });
                        }
                    }
                }
            }
        }
    }

    Ok((libraries, imports))
}

fn decode_section_name(raw: &[u8], data: &[u8], coff_strtab_off: Option<usize>) -> String {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let base = String::from_utf8_lossy(&raw[..end]).into_owned();
    if let (Some(digits), Some(strtab)) = (base.strip_prefix('/'), coff_strtab_off) {
        if let Ok(rel) = digits.parse::<usize>() {
            if let Some(off) = strtab.checked_add(rel) {
                let long = read_cstr_bounded(data, off, MAX_CSTR_BYTES);
                if !long.is_empty() {
                    return long;
                }
            }
        }
    }
    base
}

fn format_pe_perms(chars: u32) -> String {
    let r = if (chars & IMAGE_SCN_MEM_READ) != 0 {
        'R'
    } else {
        '-'
    };
    let w = if (chars & IMAGE_SCN_MEM_WRITE) != 0 {
        'W'
    } else {
        '-'
    };
    let x = if (chars & IMAGE_SCN_MEM_EXECUTE) != 0 {
        'X'
    } else {
        '-'
    };
    format!("{r}{w}{x}")
}

fn pe_machine_name(machine: u16) -> String {
    match machine {
        0x014c => "x86".to_string(),
        0x8664 => "x86_64".to_string(),
        0x01c0 | 0x01c4 => "arm".to_string(),
        0xaa64 => "aarch64".to_string(),
        0x0200 => "ia64".to_string(),
        0x5032 => "riscv32".to_string(),
        0x5064 => "riscv64".to_string(),
        other => format!("unknown(0x{other:04x})"),
    }
}

fn read_u16_le(data: &[u8], off: usize) -> Result<u16, String> {
    let end = off
        .checked_add(2)
        .ok_or_else(|| "u16 offset overflow".to_string())?;
    let bytes = data
        .get(off..end)
        .ok_or_else(|| format!("unexpected EOF reading u16 at 0x{off:x}"))?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_u32_le(data: &[u8], off: usize) -> Result<u32, String> {
    let end = off
        .checked_add(4)
        .ok_or_else(|| "u32 offset overflow".to_string())?;
    let bytes = data
        .get(off..end)
        .ok_or_else(|| format!("unexpected EOF reading u32 at 0x{off:x}"))?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_u64_le(data: &[u8], off: usize) -> Result<u64, String> {
    let end = off
        .checked_add(8)
        .ok_or_else(|| "u64 offset overflow".to_string())?;
    let bytes = data
        .get(off..end)
        .ok_or_else(|| format!("unexpected EOF reading u64 at 0x{off:x}"))?;
    Ok(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

fn read_cstr_bounded(data: &[u8], start: usize, max_len: usize) -> String {
    let Some(slice) = data.get(start..) else {
        return String::new();
    };
    let limit = slice.len().min(max_len);
    let end = slice[..limit]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(limit);
    String::from_utf8_lossy(&slice[..end]).into_owned()
}
