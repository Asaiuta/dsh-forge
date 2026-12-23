//! Pure-Rust ELF32 / ELF64 binary parser (little-endian and big-endian).
//!
//! Parses ELF headers, Program Headers, Section Headers + `.shstrtab`,
//! `.dynsym`/`.symtab` symbols, `PT_DYNAMIC`/`.dynamic` (`DT_NEEDED`,
//! `DT_BIND_NOW`, `DT_FLAGS`, `DT_FLAGS_1`), section Shannon entropy, and
//! security mitigations (DEP, RELRO, PIE, Stack Canary).

use super::demangle::demangle;
use super::entropy::analyze_section_entropy;

const MAX_SECTIONS: usize = 512;
const MAX_PHDRS: usize = 256;
const MAX_SYMBOLS: usize = 50_000;
const MAX_DYNAMIC_ENTRIES: usize = 4_096;
const MAX_CSTR_BYTES: usize = 512;

// ELF types
const ET_REL: u16 = 1;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const ET_CORE: u16 = 4;

// Program header types & flags
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_GNU_STACK: u32 = 0x6474_e551;
const PT_GNU_RELRO: u32 = 0x6474_e552;
const PF_X: u32 = 0x1;

// Section types & flags
const SHT_SYMTAB: u32 = 2;
const SHT_STRTAB: u32 = 3;
const SHT_DYNAMIC: u32 = 6;
const SHT_NOBITS: u32 = 8;
const SHT_DYNSYM: u32 = 11;

const SHF_WRITE: u64 = 0x1;
const SHF_ALLOC: u64 = 0x2;
const SHF_EXECINSTR: u64 = 0x4;

// Dynamic tags & flags
const DT_NULL: u64 = 0;
const DT_NEEDED: u64 = 1;
const DT_STRTAB: u64 = 5;
const DT_STRSZ: u64 = 10;
const DT_BIND_NOW: u64 = 24;
const DT_FLAGS: u64 = 30;
const DT_FLAGS_1: u64 = 0x6fff_fffb;

const DF_BIND_NOW: u64 = 0x8;
const DF_1_NOW: u64 = 0x1;

// Symbol bindings & types
const STB_GLOBAL: u8 = 1;
const STB_WEAK: u8 = 2;
const STT_SECTION: u8 = 3;
const STT_FILE: u8 = 4;

#[derive(Debug, Clone)]
pub struct ElfSection {
    pub name: String,
    pub virtual_address: u64,
    pub file_offset: u64,
    pub size: u64,
    pub permissions: String,
    pub entropy: f64,
    pub entropy_class: &'static str,
}

#[derive(Debug, Clone)]
pub struct ElfSymbol {
    pub name: String,
    pub demangled: Option<String>,
    pub address: u64,
    pub size: u64,
    pub kind: &'static str,
    pub binding: &'static str,
}

#[derive(Debug, Clone)]
pub struct ElfMitigations {
    pub dep: bool,
    pub relro: &'static str,
    pub pie: bool,
    pub canary: bool,
}

#[derive(Debug, Clone)]
pub struct ElfReport {
    pub arch: String,
    pub bits: u8,
    pub endian: &'static str,
    pub elf_type: String,
    pub entry_point: u64,
    pub sections: Vec<ElfSection>,
    pub mitigations: ElfMitigations,
    pub libraries: Vec<String>,
    pub exports: Vec<ElfSymbol>,
    pub imports: Vec<ElfSymbol>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
struct RawShdr {
    sh_name: u32,
    sh_type: u32,
    sh_flags: u64,
    sh_addr: u64,
    sh_offset: u64,
    sh_size: u64,
    sh_link: u32,
    sh_entsize: u64,
}

#[derive(Debug, Clone)]
struct RawPhdr {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_filesz: u64,
}

/// Parse an ELF32 or ELF64 binary (little- or big-endian) from raw bytes.
pub fn parse(data: &[u8]) -> Result<ElfReport, String> {
    if data.len() < 52 {
        return Err(format!(
            "file too small for ELF header ({} < 52 bytes)",
            data.len()
        ));
    }
    if data.get(0..4) != Some(b"\x7fELF") {
        return Err("missing \\x7fELF magic".to_string());
    }

    let ei_class = data[4];
    let bits: u8 = match ei_class {
        1 => 32,
        2 => 64,
        other => return Err(format!("invalid ELF class {other} (expected 1 or 2)")),
    };
    let is_64 = bits == 64;
    if is_64 && data.len() < 64 {
        return Err(format!(
            "file too small for ELF64 header ({} < 64 bytes)",
            data.len()
        ));
    }

    let ei_data = data[5];
    let (is_le, endian) = match ei_data {
        1 => (true, "little"),
        2 => (false, "big"),
        other => return Err(format!("invalid ELF data encoding {other} (expected 1 or 2)")),
    };
    if data[6] == 0 {
        return Err("invalid ELF ident version 0".to_string());
    }

    let e_type = read_u16(data, 16, is_le)?;
    let e_machine = read_u16(data, 18, is_le)?;
    let (e_entry, e_phoff, e_shoff, e_phentsize, e_phnum, e_shentsize, e_shnum, e_shstrndx) =
        if is_64 {
            (
                read_u64(data, 24, is_le)?,
                read_u64(data, 32, is_le)?,
                read_u64(data, 40, is_le)?,
                read_u16(data, 54, is_le)? as usize,
                read_u16(data, 56, is_le)? as usize,
                read_u16(data, 58, is_le)? as usize,
                read_u16(data, 60, is_le)? as usize,
                read_u16(data, 62, is_le)? as usize,
            )
        } else {
            (
                read_u32(data, 24, is_le)? as u64,
                read_u32(data, 28, is_le)? as u64,
                read_u32(data, 32, is_le)? as u64,
                read_u16(data, 42, is_le)? as usize,
                read_u16(data, 44, is_le)? as usize,
                read_u16(data, 46, is_le)? as usize,
                read_u16(data, 48, is_le)? as usize,
                read_u16(data, 50, is_le)? as usize,
            )
        };

    let mut notes: Vec<String> = Vec::new();

    // Parse Program Headers
    let phdrs = parse_phdrs(data, is_64, is_le, e_phoff, e_phentsize, e_phnum)?;

    // Parse Section Headers
    let raw_shdrs = parse_shdrs(data, is_64, is_le, e_shoff, e_shentsize, e_shnum)?;

    // Resolve `.shstrtab` slice
    let shstrtab: Option<&[u8]> = if e_shstrndx > 0 && e_shstrndx < raw_shdrs.len() {
        section_bytes(data, &raw_shdrs[e_shstrndx])
    } else {
        None
    };

    let mut sections: Vec<ElfSection> = Vec::with_capacity(raw_shdrs.len());
    for (idx, sh) in raw_shdrs.iter().enumerate() {
        let name = shstrtab
            .map(|tab| read_cstr_bounded(tab, sh.sh_name as usize, MAX_CSTR_BYTES))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if idx == 0 {
                    String::new()
                } else {
                    format!("<section#{idx}>")
                }
            });

        // Skip index 0 SHT_NULL empty section from reported list
        if idx == 0 && sh.sh_type == 0 && sh.sh_size == 0 && name.is_empty() {
            continue;
        }

        let permissions = format_elf_perms(sh.sh_flags);
        let (entropy, entropy_class) = if sh.sh_type == SHT_NOBITS || sh.sh_size == 0 {
            (0.0, "normal")
        } else {
            match section_bytes_clamped(data, sh) {
                Some((slice, clamped)) => {
                    if clamped {
                        notes.push(format!(
                            "section {name} extends past EOF (clamped to file size)"
                        ));
                    }
                    analyze_section_entropy(slice)
                }
                None => {
                    notes.push(format!(
                        "section {name} offset 0x{:x} is out of file bounds",
                        sh.sh_offset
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

        sections.push(ElfSection {
            name,
            virtual_address: sh.sh_addr,
            file_offset: sh.sh_offset,
            size: sh.sh_size,
            permissions,
            entropy,
            entropy_class,
        });
    }

    // Parse symbols: prefer `.dynsym` + `.dynstr`, fall back to `.symtab` + `.strtab`.
    let (exports, imports) = parse_symbols(data, &raw_shdrs, is_64, is_le, &mut notes);

    // Parse Dynamic section (`.dynamic` or `PT_DYNAMIC`) for DT_NEEDED + BIND_NOW flags.
    let (libraries, bind_now) =
        parse_dynamic(data, &raw_shdrs, &phdrs, is_64, is_le, &mut notes);

    // Security Mitigations
    let mut gnu_stack_seen = false;
    let mut gnu_stack_exec = false;
    let mut has_relro = false;

    for ph in &phdrs {
        if ph.p_type == PT_GNU_STACK {
            gnu_stack_seen = true;
            if (ph.p_flags & PF_X) != 0 {
                gnu_stack_exec = true;
            }
        } else if ph.p_type == PT_GNU_RELRO {
            has_relro = true;
        }
    }

    let dep = gnu_stack_seen && !gnu_stack_exec;
    let relro = if has_relro && bind_now {
        "full"
    } else if has_relro {
        "partial"
    } else {
        "none"
    };
    let pie = e_type == ET_DYN;
    let canary = imports.iter().any(|sym| {
        let base = sym.name.split('@').next().unwrap_or(&sym.name);
        matches!(
            base,
            "__stack_chk_fail" | "__stack_chk_guard" | "__stack_chk_fail_local"
        )
    });

    Ok(ElfReport {
        arch: elf_machine_name(e_machine, bits),
        bits,
        endian,
        elf_type: elf_type_name(e_type),
        entry_point: e_entry,
        sections,
        mitigations: ElfMitigations {
            dep,
            relro,
            pie,
            canary,
        },
        libraries,
        exports,
        imports,
        notes,
    })
}

fn parse_phdrs(
    data: &[u8],
    is_64: bool,
    is_le: bool,
    e_phoff: u64,
    e_phentsize: usize,
    e_phnum: usize,
) -> Result<Vec<RawPhdr>, String> {
    if e_phnum == 0 || e_phoff == 0 {
        return Ok(Vec::new());
    }
    if e_phnum > MAX_PHDRS {
        return Err(format!(
            "program header count ({e_phnum}) exceeds safety limit ({MAX_PHDRS})"
        ));
    }
    let min_ent = if is_64 { 56 } else { 32 };
    if e_phentsize < min_ent {
        return Err(format!(
            "invalid program header entry size {e_phentsize} (need >= {min_ent})"
        ));
    }
    let phoff =
        usize::try_from(e_phoff).map_err(|_| "program header offset overflow".to_string())?;
    let total = e_phnum
        .checked_mul(e_phentsize)
        .ok_or_else(|| "program header table size overflow".to_string())?;
    let end = phoff
        .checked_add(total)
        .ok_or_else(|| "program header table end overflow".to_string())?;
    if end > data.len() {
        return Err(format!(
            "program header table truncated (need {end} bytes, file has {})",
            data.len()
        ));
    }

    let mut out = Vec::with_capacity(e_phnum);
    for i in 0..e_phnum {
        let off = phoff + i * e_phentsize;
        let ph = if is_64 {
            RawPhdr {
                p_type: read_u32(data, off, is_le)?,
                p_flags: read_u32(data, off + 4, is_le)?,
                p_offset: read_u64(data, off + 8, is_le)?,
                p_vaddr: read_u64(data, off + 16, is_le)?,
                p_filesz: read_u64(data, off + 32, is_le)?,
            }
        } else {
            RawPhdr {
                p_type: read_u32(data, off, is_le)?,
                p_offset: read_u32(data, off + 4, is_le)? as u64,
                p_vaddr: read_u32(data, off + 8, is_le)? as u64,
                p_filesz: read_u32(data, off + 16, is_le)? as u64,
                p_flags: read_u32(data, off + 24, is_le)?,
            }
        };
        out.push(ph);
    }
    Ok(out)
}

fn parse_shdrs(
    data: &[u8],
    is_64: bool,
    is_le: bool,
    e_shoff: u64,
    e_shentsize: usize,
    e_shnum: usize,
) -> Result<Vec<RawShdr>, String> {
    if e_shnum == 0 || e_shoff == 0 {
        return Ok(Vec::new());
    }
    if e_shnum > MAX_SECTIONS {
        return Err(format!(
            "section header count ({e_shnum}) exceeds safety limit ({MAX_SECTIONS})"
        ));
    }
    let min_ent = if is_64 { 64 } else { 40 };
    if e_shentsize < min_ent {
        return Err(format!(
            "invalid section header entry size {e_shentsize} (need >= {min_ent})"
        ));
    }
    let shoff =
        usize::try_from(e_shoff).map_err(|_| "section header offset overflow".to_string())?;
    let total = e_shnum
        .checked_mul(e_shentsize)
        .ok_or_else(|| "section header table size overflow".to_string())?;
    let end = shoff
        .checked_add(total)
        .ok_or_else(|| "section header table end overflow".to_string())?;
    if end > data.len() {
        return Err(format!(
            "section header table truncated (need {end} bytes, file has {})",
            data.len()
        ));
    }

    let mut out = Vec::with_capacity(e_shnum);
    for i in 0..e_shnum {
        let off = shoff + i * e_shentsize;
        let sh = if is_64 {
            RawShdr {
                sh_name: read_u32(data, off, is_le)?,
                sh_type: read_u32(data, off + 4, is_le)?,
                sh_flags: read_u64(data, off + 8, is_le)?,
                sh_addr: read_u64(data, off + 16, is_le)?,
                sh_offset: read_u64(data, off + 24, is_le)?,
                sh_size: read_u64(data, off + 32, is_le)?,
                sh_link: read_u32(data, off + 40, is_le)?,
                sh_entsize: read_u64(data, off + 56, is_le)?,
            }
        } else {
            RawShdr {
                sh_name: read_u32(data, off, is_le)?,
                sh_type: read_u32(data, off + 4, is_le)?,
                sh_flags: read_u32(data, off + 8, is_le)? as u64,
                sh_addr: read_u32(data, off + 12, is_le)? as u64,
                sh_offset: read_u32(data, off + 16, is_le)? as u64,
                sh_size: read_u32(data, off + 20, is_le)? as u64,
                sh_link: read_u32(data, off + 24, is_le)?,
                sh_entsize: read_u32(data, off + 36, is_le)? as u64,
            }
        };
        out.push(sh);
    }
    Ok(out)
}

fn parse_symbols(
    data: &[u8],
    shdrs: &[RawShdr],
    is_64: bool,
    is_le: bool,
    notes: &mut Vec<String>,
) -> (Vec<ElfSymbol>, Vec<ElfSymbol>) {
    // Prefer SHT_DYNSYM; fall back to SHT_SYMTAB.
    let target = shdrs
        .iter()
        .find(|s| s.sh_type == SHT_DYNSYM)
        .or_else(|| shdrs.iter().find(|s| s.sh_type == SHT_SYMTAB));

    let Some(sym_sh) = target else {
        return (Vec::new(), Vec::new());
    };

    let str_idx = sym_sh.sh_link as usize;
    let Some(str_sh) = shdrs.get(str_idx) else {
        notes.push(format!(
            "symbol table sh_link ({str_idx}) points outside section table"
        ));
        return (Vec::new(), Vec::new());
    };
    if str_sh.sh_type != SHT_STRTAB {
        notes.push("symbol table sh_link does not reference a SHT_STRTAB section".to_string());
    }
    let Some(strtab) = section_bytes(data, str_sh) else {
        notes.push("symbol string table out of bounds".to_string());
        return (Vec::new(), Vec::new());
    };
    let Some(sym_bytes) = section_bytes(data, sym_sh) else {
        notes.push("symbol table out of bounds".to_string());
        return (Vec::new(), Vec::new());
    };

    let min_ent = if is_64 { 24usize } else { 16usize };
    let entsize = usize::try_from(sym_sh.sh_entsize)
        .ok()
        .filter(|&e| e >= min_ent)
        .unwrap_or(min_ent);

    let total_syms = sym_bytes.len() / entsize;
    let capped_syms = total_syms.min(MAX_SYMBOLS);
    if total_syms > MAX_SYMBOLS {
        notes.push(format!(
            "symbol table capped at {MAX_SYMBOLS} entries (total {total_syms})"
        ));
    }

    let mut exports = Vec::new();
    let mut imports = Vec::new();

    for i in 1..capped_syms {
        let off = i * entsize;
        let parsed = if is_64 {
            (|| -> Result<(u32, u8, u16, u64, u64), String> {
                let st_name = read_u32(sym_bytes, off, is_le)?;
                let st_info = sym_bytes[off + 4];
                let st_shndx = read_u16(sym_bytes, off + 6, is_le)?;
                let st_value = read_u64(sym_bytes, off + 8, is_le)?;
                let st_size = read_u64(sym_bytes, off + 16, is_le)?;
                Ok((st_name, st_info, st_shndx, st_value, st_size))
            })()
        } else {
            (|| -> Result<(u32, u8, u16, u64, u64), String> {
                let st_name = read_u32(sym_bytes, off, is_le)?;
                let st_value = read_u32(sym_bytes, off + 4, is_le)? as u64;
                let st_size = read_u32(sym_bytes, off + 8, is_le)? as u64;
                let st_info = sym_bytes[off + 12];
                let st_shndx = read_u16(sym_bytes, off + 14, is_le)?;
                Ok((st_name, st_info, st_shndx, st_value, st_size))
            })()
        };

        let Ok((st_name, st_info, st_shndx, st_value, st_size)) = parsed else {
            break;
        };

        let bind = st_info >> 4;
        let sym_type = st_info & 0x0f;
        if sym_type == STT_SECTION || sym_type == STT_FILE {
            continue;
        }
        let name = read_cstr_bounded(strtab, st_name as usize, MAX_CSTR_BYTES);
        if name.is_empty() {
            continue;
        }

        let binding = match bind {
            STB_GLOBAL => "global",
            STB_WEAK => "weak",
            _ => "local",
        };
        let kind = match sym_type {
            1 => "object",
            2 => "func",
            5 => "common",
            6 => "tls",
            10 => "ifunc",
            _ => "notype",
        };
        let demangled = demangle(&name);
        let sym = ElfSymbol {
            name,
            demangled,
            address: st_value,
            size: st_size,
            kind,
            binding,
        };

        if st_shndx == 0 {
            imports.push(sym);
        } else if bind == STB_GLOBAL || bind == STB_WEAK {
            exports.push(sym);
        }
    }

    (exports, imports)
}

fn parse_dynamic(
    data: &[u8],
    shdrs: &[RawShdr],
    phdrs: &[RawPhdr],
    is_64: bool,
    is_le: bool,
    notes: &mut Vec<String>,
) -> (Vec<String>, bool) {
    // Locate dynamic table bytes from SHT_DYNAMIC section first, else PT_DYNAMIC phdr.
    let (dyn_bytes, linked_strtab): (Option<&[u8]>, Option<&[u8]>) =
        if let Some(dyn_sh) = shdrs.iter().find(|s| s.sh_type == SHT_DYNAMIC) {
            let strtab = shdrs
                .get(dyn_sh.sh_link as usize)
                .and_then(|s| section_bytes(data, s));
            (section_bytes(data, dyn_sh), strtab)
        } else if let Some(dyn_ph) = phdrs.iter().find(|p| p.p_type == PT_DYNAMIC) {
            let slice = phdr_bytes(data, dyn_ph);
            (slice, None)
        } else {
            (None, None)
        };

    let Some(dyn_slice) = dyn_bytes else {
        return (Vec::new(), false);
    };

    let entry_size = if is_64 { 16usize } else { 8usize };
    let max_entries = (dyn_slice.len() / entry_size).min(MAX_DYNAMIC_ENTRIES);

    let mut needed_offsets: Vec<u64> = Vec::new();
    let mut dt_strtab_vaddr: Option<u64> = None;
    let mut dt_strsz: Option<u64> = None;
    let mut bind_now = false;

    for i in 0..max_entries {
        let off = i * entry_size;
        let (tag, val) = if is_64 {
            let Ok(t) = read_u64(dyn_slice, off, is_le) else {
                break;
            };
            let Ok(v) = read_u64(dyn_slice, off + 8, is_le) else {
                break;
            };
            (t, v)
        } else {
            let Ok(t) = read_u32(dyn_slice, off, is_le) else {
                break;
            };
            let Ok(v) = read_u32(dyn_slice, off + 4, is_le) else {
                break;
            };
            (t as u64, v as u64)
        };

        match tag {
            DT_NULL => break,
            DT_NEEDED => needed_offsets.push(val),
            DT_STRTAB => dt_strtab_vaddr = Some(val),
            DT_STRSZ => dt_strsz = Some(val),
            DT_BIND_NOW => bind_now = true,
            DT_FLAGS => {
                if (val & DF_BIND_NOW) != 0 {
                    bind_now = true;
                }
            }
            DT_FLAGS_1 => {
                if (val & DF_1_NOW) != 0 {
                    bind_now = true;
                }
            }
            _ => {}
        }
    }

    // Resolve dynstr table: linked section, or DT_STRTAB mapped via PT_LOAD.
    let dynstr: Option<&[u8]> = linked_strtab.or_else(|| {
        let vaddr = dt_strtab_vaddr?;
        let file_off = vaddr_to_file_offset(phdrs, vaddr)?;
        let len = dt_strsz
            .and_then(|s| usize::try_from(s).ok())
            .unwrap_or_else(|| data.len().saturating_sub(file_off));
        let end = file_off.checked_add(len)?.min(data.len());
        data.get(file_off..end)
    });

    let mut libraries = Vec::new();
    if let Some(strtab) = dynstr {
        for off in needed_offsets {
            if let Ok(off_usize) = usize::try_from(off) {
                let lib = read_cstr_bounded(strtab, off_usize, MAX_CSTR_BYTES);
                if !lib.is_empty() && !libraries.contains(&lib) {
                    libraries.push(lib);
                }
            }
        }
    } else if !needed_offsets.is_empty() {
        notes.push("DT_NEEDED entries found but dynamic string table could not be resolved".into());
    }

    (libraries, bind_now)
}

fn vaddr_to_file_offset(phdrs: &[RawPhdr], vaddr: u64) -> Option<usize> {
    for ph in phdrs {
        if ph.p_type != PT_LOAD || ph.p_filesz == 0 {
            continue;
        }
        let end = ph.p_vaddr.checked_add(ph.p_filesz)?;
        if vaddr >= ph.p_vaddr && vaddr < end {
            let delta = vaddr - ph.p_vaddr;
            let file_off = ph.p_offset.checked_add(delta)?;
            return usize::try_from(file_off).ok();
        }
    }
    None
}

fn section_bytes<'a>(data: &'a [u8], sh: &RawShdr) -> Option<&'a [u8]> {
    let start = usize::try_from(sh.sh_offset).ok()?;
    let size = usize::try_from(sh.sh_size).ok()?;
    let end = start.checked_add(size)?;
    data.get(start..end)
}

fn section_bytes_clamped<'a>(data: &'a [u8], sh: &RawShdr) -> Option<(&'a [u8], bool)> {
    let start = usize::try_from(sh.sh_offset).ok()?;
    if start >= data.len() {
        return None;
    }
    let size = usize::try_from(sh.sh_size).ok()?;
    let end = start.checked_add(size).unwrap_or(data.len());
    if end > data.len() {
        Some((data.get(start..data.len())?, true))
    } else {
        Some((data.get(start..end)?, false))
    }
}

fn phdr_bytes<'a>(data: &'a [u8], ph: &RawPhdr) -> Option<&'a [u8]> {
    let start = usize::try_from(ph.p_offset).ok()?;
    let size = usize::try_from(ph.p_filesz).ok()?;
    let end = start.checked_add(size)?;
    data.get(start..end)
}

fn format_elf_perms(flags: u64) -> String {
    let r = if (flags & SHF_ALLOC) != 0 { 'R' } else { '-' };
    let w = if (flags & SHF_WRITE) != 0 { 'W' } else { '-' };
    let x = if (flags & SHF_EXECINSTR) != 0 {
        'X'
    } else {
        '-'
    };
    format!("{r}{w}{x}")
}

fn elf_type_name(e_type: u16) -> String {
    match e_type {
        ET_REL => "ET_REL".to_string(),
        ET_EXEC => "ET_EXEC".to_string(),
        ET_DYN => "ET_DYN".to_string(),
        ET_CORE => "ET_CORE".to_string(),
        other => format!("unknown(0x{other:04x})"),
    }
}

fn elf_machine_name(machine: u16, bits: u8) -> String {
    match machine {
        0x03 => "x86".to_string(),
        0x08 => "mips".to_string(),
        0x14 => "ppc".to_string(),
        0x15 => "ppc64".to_string(),
        0x16 => "s390x".to_string(),
        0x28 => "arm".to_string(),
        0x3e => "x86_64".to_string(),
        0xb7 => "aarch64".to_string(),
        0xf3 => {
            if bits == 64 {
                "riscv64".to_string()
            } else {
                "riscv32".to_string()
            }
        }
        0x102 => "loongarch".to_string(),
        other => format!("unknown(0x{other:04x})"),
    }
}

fn read_u16(data: &[u8], off: usize, is_le: bool) -> Result<u16, String> {
    let end = off
        .checked_add(2)
        .ok_or_else(|| "u16 offset overflow".to_string())?;
    let b = data
        .get(off..end)
        .ok_or_else(|| format!("unexpected EOF reading u16 at 0x{off:x}"))?;
    Ok(if is_le {
        u16::from_le_bytes([b[0], b[1]])
    } else {
        u16::from_be_bytes([b[0], b[1]])
    })
}

fn read_u32(data: &[u8], off: usize, is_le: bool) -> Result<u32, String> {
    let end = off
        .checked_add(4)
        .ok_or_else(|| "u32 offset overflow".to_string())?;
    let b = data
        .get(off..end)
        .ok_or_else(|| format!("unexpected EOF reading u32 at 0x{off:x}"))?;
    Ok(if is_le {
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    } else {
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    })
}

fn read_u64(data: &[u8], off: usize, is_le: bool) -> Result<u64, String> {
    let end = off
        .checked_add(8)
        .ok_or_else(|| "u64 offset overflow".to_string())?;
    let b = data
        .get(off..end)
        .ok_or_else(|| format!("unexpected EOF reading u64 at 0x{off:x}"))?;
    Ok(if is_le {
        u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    } else {
        u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    })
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
