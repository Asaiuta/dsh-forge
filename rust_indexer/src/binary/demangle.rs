//! Lightweight pure-Rust best-effort symbol demangler (zero external crates).
//!
//! Supports:
//! - Rust legacy mangling (`_ZN...E` with `$LT$`/`$GT$`/`$C$`/`$u20$` escapes and hash stripping)
//! - Itanium C++ basic nested/simple/special names (`_Z...`)
//! - Rust v0 basic paths (`_R...`)
//! - MSVC basic mangled names (`?name@scope@@...`)
//!
//! Strictly bounded against malformed or adversarial inputs:
//! - Input capped at 4096 bytes
//! - Bounded recursion depth and iteration steps
//! - Never panics; returns `None` when unrecognized or unchanged.

const MAX_INPUT_BYTES: usize = 4096;
const MAX_OUTPUT_BYTES: usize = 2048;
const MAX_DEPTH: usize = 32;
const MAX_STEPS: usize = 512;

/// Best-effort symbol demangling. Returns `Some(demangled)` only when the input
/// is recognized and produces a non-empty string distinct from `name`.
pub fn demangle(name: &str) -> Option<String> {
    if name.is_empty() || name.len() > MAX_INPUT_BYTES {
        return None;
    }

    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_INPUT_BYTES {
        return None;
    }

    // Handle optional extra leading underscore on Mach-O / PE C-ABI exports
    // (e.g., `__ZN...`, `__Z...`, `__R...`).
    let result = if let Some(rest) = strip_rust_legacy_prefix(trimmed) {
        demangle_rust_legacy(rest).or_else(|| {
            let itanium_input = trimmed.strip_prefix("__Z").or_else(|| trimmed.strip_prefix("_Z"));
            itanium_input.and_then(demangle_itanium)
        })
    } else if let Some(rest) = trimmed
        .strip_prefix("__R")
        .or_else(|| trimmed.strip_prefix("_R"))
    {
        demangle_rust_v0(rest)
    } else if let Some(rest) = trimmed
        .strip_prefix("__Z")
        .or_else(|| trimmed.strip_prefix("_Z"))
    {
        demangle_itanium(rest)
    } else if trimmed.starts_with('?') {
        demangle_msvc(trimmed)
    } else {
        None
    }?;

    let cleaned = result.trim();
    if cleaned.is_empty() || cleaned == trimmed || cleaned.len() > MAX_OUTPUT_BYTES {
        return None;
    }
    Some(cleaned.to_string())
}

// ---------------------------------------------------------------------------
// Rust Legacy (`_ZN...E` / `ZN...E` / `__ZN...E`)
// ---------------------------------------------------------------------------

fn strip_rust_legacy_prefix(s: &str) -> Option<&str> {
    let rest = s
        .strip_prefix("__ZN")
        .or_else(|| s.strip_prefix("_ZN"))
        .or_else(|| s.strip_prefix("ZN"))?;
    if !rest.ends_with('E') {
        return None;
    }
    // Check if it looks like Rust legacy (contains Rust hash suffix or `$` escapes
    // or pure length-prefixed path ending with `E`).
    // We parse length-prefixed components; if the whole string consumes cleanly to `E`,
    // we distinguish Rust legacy from Itanium nested names by checking for a trailing
    // Rust hash (`h` + 16 hex chars) or Rust `$` escapes; if neither is present, plain
    // `_ZN3foo3barE` produces `foo::bar` identically in both Rust legacy and Itanium!
    Some(&rest[..rest.len() - 1])
}

fn is_rust_hash_component(comp: &str) -> bool {
    if comp.len() != 17 {
        return false;
    }
    let bytes = comp.as_bytes();
    bytes[0] == b'h' && bytes[1..].iter().all(|b| b.is_ascii_hexdigit())
}

fn demangle_rust_legacy(body: &str) -> Option<String> {
    let bytes = body.as_bytes();
    let mut pos = 0usize;
    let mut parts: Vec<String> = Vec::new();
    let mut steps = 0usize;

    while pos < bytes.len() {
        steps += 1;
        if steps > MAX_STEPS {
            return None;
        }
        let len = parse_decimal_usize(bytes, &mut pos)?;
        if len == 0 || len > bytes.len().saturating_sub(pos) {
            return None;
        }
        let end = pos.checked_add(len)?;
        let raw = std::str::from_utf8(bytes.get(pos..end)?).ok()?;
        pos = end;
        parts.push(unescape_rust_legacy_component(raw));
    }

    if parts.is_empty() {
        return None;
    }

    // Strip trailing Rust disambiguator hash (`17h<16-hex>`).
    if parts.len() > 1 && is_rust_hash_component(parts.last().map(String::as_str).unwrap_or("")) {
        parts.pop();
    }

    let joined = parts.join("::");
    if joined.len() > MAX_OUTPUT_BYTES {
        return None;
    }
    Some(joined)
}

fn unescape_rust_legacy_component(raw: &str) -> String {
    // Rust prepends `_` before `$` when a component starts with a `$` escape
    // (e.g., `_$LT$T$u20$as$u20$Trait$GT$`).
    let s = if raw.starts_with("_$") {
        &raw[1..]
    } else {
        raw
    };
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;

    while i < bytes.len() && out.len() < MAX_OUTPUT_BYTES {
        if bytes[i] == b'.' && bytes.get(i + 1) == Some(&b'.') {
            out.push_str("::");
            i += 2;
            continue;
        }
        if bytes[i] == b'$' {
            if let Some(rel_end) = bytes[i + 1..].iter().position(|&b| b == b'$') {
                let esc = &s[i + 1..i + 1 + rel_end];
                if let Some(decoded) = decode_rust_dollar_escape(esc) {
                    out.push_str(&decoded);
                    i += rel_end + 2;
                    continue;
                }
            }
        }
        // Advance one UTF-8 char safely.
        if let Some(ch) = s[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn decode_rust_dollar_escape(esc: &str) -> Option<String> {
    let fixed = match esc {
        "SP" => "@",
        "BP" => "*",
        "RF" => "&",
        "LT" => "<",
        "GT" => ">",
        "LP" => "(",
        "RP" => ")",
        "C" => ",",
        _ => "",
    };
    if !fixed.is_empty() {
        return Some(fixed.to_string());
    }
    if let Some(hex) = esc.strip_prefix('u') {
        if !hex.is_empty() && hex.len() <= 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let code = u32::from_str_radix(hex, 16).ok()?;
            let ch = char::from_u32(code)?;
            return Some(ch.to_string());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Itanium C++ (`_Z...`)
// ---------------------------------------------------------------------------

struct ItaniumParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    steps: usize,
    subs: Vec<String>,
}

impl<'a> ItaniumParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
            steps: 0,
            subs: Vec::new(),
        }
    }

    fn tick(&mut self) -> Option<()> {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            None
        } else {
            Some(())
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn starts_with(&self, prefix: &[u8]) -> bool {
        self.bytes.get(self.pos..).is_some_and(|s| s.starts_with(prefix))
    }

    fn parse_top(&mut self) -> Option<String> {
        self.tick()?;
        // Special names: vtable, typeinfo, typeinfo name, guard variable
        if self.starts_with(b"TV") {
            self.pos += 2;
            let ty = self.parse_type(0)?;
            return Some(format!("vtable for {ty}"));
        }
        if self.starts_with(b"TI") {
            self.pos += 2;
            let ty = self.parse_type(0)?;
            return Some(format!("typeinfo for {ty}"));
        }
        if self.starts_with(b"TS") {
            self.pos += 2;
            let ty = self.parse_type(0)?;
            return Some(format!("typeinfo name for {ty}"));
        }
        if self.starts_with(b"GV") {
            self.pos += 2;
            let name = self.parse_name(0)?;
            return Some(format!("guard variable for {name}"));
        }

        let name = self.parse_name(0)?;

        // Optional bare function parameter types after name
        if self.pos >= self.bytes.len() {
            return Some(name);
        }
        let mut params = Vec::new();
        while self.pos < self.bytes.len() {
            self.tick()?;
            // Stop at ABI/clone suffixes like `.cold`, `.constprop`, `@GLIBC`
            if matches!(self.peek(), Some(b'.' | b'@')) {
                break;
            }
            let Some(ty) = self.parse_type(0) else {
                // If parameter decoding fails, still return the demangled name cleanly.
                return Some(name);
            };
            params.push(ty);
            if params.len() > 32 {
                break;
            }
        }
        if params.len() == 1 && params[0] == "void" {
            Some(format!("{name}()"))
        } else if params.is_empty() {
            Some(name)
        } else {
            Some(format!("{name}({})", params.join(", ")))
        }
    }

    fn parse_name(&mut self, depth: usize) -> Option<String> {
        if depth >= MAX_DEPTH {
            return None;
        }
        self.tick()?;
        match self.peek()? {
            b'N' => self.parse_nested_name(depth + 1),
            b'S' => {
                let prefix = self.parse_substitution()?;
                if self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    let tail = self.parse_source_name()?;
                    let full = format!("{prefix}::{tail}");
                    self.record_sub(&full);
                    if self.peek() == Some(b'I') {
                        let args = self.parse_template_args(depth + 1)?;
                        return Some(format!("{full}{args}"));
                    }
                    Some(full)
                } else {
                    Some(prefix)
                }
            }
            b'L' => {
                self.pos += 1;
                self.parse_unscoped_name(depth + 1)
            }
            _ => self.parse_unscoped_name(depth + 1),
        }
    }

    fn parse_unscoped_name(&mut self, depth: usize) -> Option<String> {
        if depth >= MAX_DEPTH {
            return None;
        }
        self.tick()?;
        let base = if self.starts_with(b"St") {
            self.pos += 2;
            let ident = self.parse_unqualified_name(None)?;
            format!("std::{ident}")
        } else {
            self.parse_unqualified_name(None)?
        };
        if self.peek() == Some(b'I') {
            self.record_sub(&base);
            let args = self.parse_template_args(depth + 1)?;
            Some(format!("{base}{args}"))
        } else {
            Some(base)
        }
    }

    fn parse_nested_name(&mut self, depth: usize) -> Option<String> {
        if depth >= MAX_DEPTH {
            return None;
        }
        self.tick()?;
        if self.bump()? != b'N' {
            return None;
        }
        // Skip CV / ref qualifiers (`r`, `V`, `K`, `R`, `O`, `L`)
        let mut is_const = false;
        while let Some(b) = self.peek() {
            match b {
                b'K' => {
                    is_const = true;
                    self.pos += 1;
                }
                b'r' | b'V' | b'R' | b'O' | b'L' => {
                    self.pos += 1;
                }
                _ => break,
            }
        }

        let mut parts: Vec<String> = Vec::new();
        while self.pos < self.bytes.len() {
            self.tick()?;
            if self.peek() == Some(b'E') {
                self.pos += 1;
                break;
            }
            if self.peek() == Some(b'I') {
                let args = self.parse_template_args(depth + 1)?;
                if let Some(last) = parts.last_mut() {
                    last.push_str(&args);
                } else {
                    return None;
                }
                let joined = parts.join("::");
                self.record_sub(&joined);
                continue;
            }
            if self.peek() == Some(b'S') {
                let sub = self.parse_substitution()?;
                parts.push(sub);
                continue;
            }
            let last_name = parts.last().map(|s| {
                s.split('<').next().unwrap_or(s).to_string()
            });
            let seg = self.parse_unqualified_name(last_name.as_deref())?;
            parts.push(seg);
            if self.peek() != Some(b'E') {
                let joined = parts.join("::");
                self.record_sub(&joined);
            }
        }

        if parts.is_empty() {
            return None;
        }
        let mut out = parts.join("::");
        if is_const {
            out.push_str(" const");
        }
        Some(out)
    }

    fn parse_unqualified_name(&mut self, enclosing: Option<&str>) -> Option<String> {
        self.tick()?;
        let b = self.peek()?;
        if b.is_ascii_digit() {
            return self.parse_source_name();
        }
        // Constructors / destructors
        if (b == b'C' || b == b'D') && self.pos + 1 < self.bytes.len() {
            let next = self.bytes[self.pos + 1];
            if b == b'C' && matches!(next, b'1' | b'2' | b'3') {
                self.pos += 2;
                return Some(enclosing.unwrap_or("ctor").to_string());
            }
            if b == b'D' && matches!(next, b'0' | b'1' | b'2') {
                self.pos += 2;
                return Some(format!("~{}", enclosing.unwrap_or("dtor")));
            }
        }
        // Common 2-char operator codes
        if self.pos + 2 <= self.bytes.len() {
            let pair = &self.bytes[self.pos..self.pos + 2];
            let op = match pair {
                b"nw" => Some("operator new"),
                b"na" => Some("operator new[]"),
                b"dl" => Some("operator delete"),
                b"da" => Some("operator delete[]"),
                b"pl" => Some("operator+"),
                b"mi" => Some("operator-"),
                b"ml" => Some("operator*"),
                b"dv" => Some("operator/"),
                b"rm" => Some("operator%"),
                b"eq" => Some("operator=="),
                b"ne" => Some("operator!="),
                b"lt" => Some("operator<"),
                b"gt" => Some("operator>"),
                b"le" => Some("operator<="),
                b"ge" => Some("operator>="),
                b"aS" => Some("operator="),
                b"cl" => Some("operator()"),
                b"ix" => Some("operator[]"),
                b"pt" => Some("operator->"),
                b"ls" => Some("operator<<"),
                b"rs" => Some("operator>>"),
                _ => None,
            };
            if let Some(op_name) = op {
                self.pos += 2;
                return Some(op_name.to_string());
            }
        }
        None
    }

    fn parse_source_name(&mut self) -> Option<String> {
        let len = parse_decimal_usize(self.bytes, &mut self.pos)?;
        if len == 0 || len > self.bytes.len().saturating_sub(self.pos) {
            return None;
        }
        let end = self.pos.checked_add(len)?;
        let s = std::str::from_utf8(self.bytes.get(self.pos..end)?).ok()?;
        self.pos = end;
        Some(s.to_string())
    }

    fn parse_template_args(&mut self, depth: usize) -> Option<String> {
        if depth >= MAX_DEPTH || self.bump()? != b'I' {
            return None;
        }
        let mut args = Vec::new();
        while self.pos < self.bytes.len() {
            self.tick()?;
            if self.peek() == Some(b'E') {
                self.pos += 1;
                break;
            }
            let arg = if self.peek() == Some(b'L') {
                // Literal template argument: `L<type><value>E`
                self.pos += 1;
                let _ty = self.parse_type(depth + 1)?;
                let start = self.pos;
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'E' {
                    self.pos += 1;
                }
                let val = std::str::from_utf8(self.bytes.get(start..self.pos)?).ok()?;
                if self.peek() == Some(b'E') {
                    self.pos += 1;
                }
                val.to_string()
            } else {
                self.parse_type(depth + 1)?
            };
            args.push(arg);
            if args.len() > 32 {
                return None;
            }
        }
        Some(format!("<{}>", args.join(", ")))
    }

    fn parse_type(&mut self, depth: usize) -> Option<String> {
        if depth >= MAX_DEPTH {
            return None;
        }
        self.tick()?;
        let b = self.peek()?;
        match b {
            b'P' => {
                self.pos += 1;
                let inner = self.parse_type(depth + 1)?;
                let out = format!("{inner}*");
                self.record_sub(&out);
                Some(out)
            }
            b'R' => {
                self.pos += 1;
                let inner = self.parse_type(depth + 1)?;
                let out = format!("{inner}&");
                self.record_sub(&out);
                Some(out)
            }
            b'O' => {
                self.pos += 1;
                let inner = self.parse_type(depth + 1)?;
                let out = format!("{inner}&&");
                self.record_sub(&out);
                Some(out)
            }
            b'K' => {
                self.pos += 1;
                let inner = self.parse_type(depth + 1)?;
                let out = format!("const {inner}");
                self.record_sub(&out);
                Some(out)
            }
            b'V' => {
                self.pos += 1;
                let inner = self.parse_type(depth + 1)?;
                let out = format!("volatile {inner}");
                self.record_sub(&out);
                Some(out)
            }
            b'r' => {
                self.pos += 1;
                self.parse_type(depth + 1)
            }
            b'N' => {
                let n = self.parse_nested_name(depth + 1)?;
                self.record_sub(&n);
                Some(n)
            }
            b'S' => self.parse_substitution(),
            b'0'..=b'9' => {
                let s = self.parse_source_name()?;
                self.record_sub(&s);
                if self.peek() == Some(b'I') {
                    let args = self.parse_template_args(depth + 1)?;
                    let full = format!("{s}{args}");
                    self.record_sub(&full);
                    Some(full)
                } else {
                    Some(s)
                }
            }
            _ => {
                self.pos += 1;
                let builtin = match b {
                    b'v' => "void",
                    b'w' => "wchar_t",
                    b'b' => "bool",
                    b'c' => "char",
                    b'a' => "signed char",
                    b'h' => "unsigned char",
                    b's' => "short",
                    b't' => "unsigned short",
                    b'i' => "int",
                    b'j' => "unsigned int",
                    b'l' => "long",
                    b'm' => "unsigned long",
                    b'x' => "long long",
                    b'y' => "unsigned long long",
                    b'n' => "__int128",
                    b'o' => "unsigned __int128",
                    b'f' => "float",
                    b'd' => "double",
                    b'e' => "long double",
                    b'z' => "...",
                    _ => return None,
                };
                Some(builtin.to_string())
            }
        }
    }

    fn parse_substitution(&mut self) -> Option<String> {
        if self.bump()? != b'S' {
            return None;
        }
        let next = self.peek()?;
        match next {
            b't' => {
                self.pos += 1;
                Some("std".to_string())
            }
            b'a' => {
                self.pos += 1;
                Some("std::allocator".to_string())
            }
            b'b' => {
                self.pos += 1;
                Some("std::basic_string".to_string())
            }
            b's' => {
                self.pos += 1;
                Some("std::string".to_string())
            }
            b'i' => {
                self.pos += 1;
                Some("std::istream".to_string())
            }
            b'o' => {
                self.pos += 1;
                Some("std::ostream".to_string())
            }
            b'd' => {
                self.pos += 1;
                Some("std::iostream".to_string())
            }
            b'_' => {
                self.pos += 1;
                self.subs.first().cloned()
            }
            b'0'..=b'9' | b'A'..=b'Z' => {
                let mut idx = 0usize;
                while let Some(c) = self.peek() {
                    self.pos += 1;
                    if c == b'_' {
                        return self.subs.get(idx + 1).cloned();
                    }
                    let digit = match c {
                        b'0'..=b'9' => (c - b'0') as usize,
                        b'A'..=b'Z' => (c - b'A' + 10) as usize,
                        _ => return None,
                    };
                    idx = idx.checked_mul(36)?.checked_add(digit)?;
                    if idx > 1024 {
                        return None;
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn record_sub(&mut self, value: &str) {
        if self.subs.len() < 128 {
            self.subs.push(value.to_string());
        }
    }
}

fn demangle_itanium(rest: &str) -> Option<String> {
    let mut parser = ItaniumParser::new(rest);
    let out = parser.parse_top()?;
    if out.len() > MAX_OUTPUT_BYTES {
        return None;
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Rust v0 (`_R...`)
// ---------------------------------------------------------------------------

struct RustV0Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    steps: usize,
}

impl<'a> RustV0Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
            steps: 0,
        }
    }

    fn tick(&mut self) -> Option<()> {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            None
        } else {
            Some(())
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn parse_root(&mut self) -> Option<String> {
        // Optional encoding version digits (current spec omits them for v0).
        if self.peek().is_some_and(|b| b.is_ascii_digit()) {
            return None;
        }
        self.parse_path(0)
    }

    fn parse_path(&mut self, depth: usize) -> Option<String> {
        if depth >= MAX_DEPTH {
            return None;
        }
        self.tick()?;
        let tag = self.bump()?;
        match tag {
            b'C' => {
                // Crate root: C <opt-disambiguator> <identifier>
                let _dis = self.parse_opt_disambiguator()?;
                self.parse_ident()
            }
            b'N' => {
                // Nested path: N <ns> <path> <identifier>
                let ns = self.bump()?;
                let parent = self.parse_path(depth + 1)?;
                let _dis = self.parse_opt_disambiguator()?;
                let ident = self.parse_ident()?;
                if ident.is_empty() {
                    if ns == b'C' {
                        Some(format!("{parent}::{{closure}}"))
                    } else if ns == b'S' {
                        Some(format!("{parent}::{{shim}}"))
                    } else {
                        Some(parent)
                    }
                } else {
                    Some(format!("{parent}::{ident}"))
                }
            }
            b'M' => {
                // Inherent impl: M <impl-path> <type>
                let _ = self.parse_opt_disambiguator()?;
                let _impl_path = self.parse_path(depth + 1)?;
                let ty = self.parse_type(depth + 1)?;
                Some(format!("<{ty}>"))
            }
            b'X' => {
                // Trait impl: X <impl-path> <type> <trait-path>
                let _ = self.parse_opt_disambiguator()?;
                let _impl_path = self.parse_path(depth + 1)?;
                let ty = self.parse_type(depth + 1)?;
                let tr = self.parse_path(depth + 1)?;
                Some(format!("<{ty} as {tr}>"))
            }
            b'Y' => {
                // Trait definition: Y <type> <trait-path>
                let ty = self.parse_type(depth + 1)?;
                let tr = self.parse_path(depth + 1)?;
                Some(format!("<{ty} as {tr}>"))
            }
            b'I' => {
                // Generic instantiation: I <path> <generic-arg>* E
                let base = self.parse_path(depth + 1)?;
                let mut args = Vec::new();
                while self.pos < self.bytes.len() {
                    self.tick()?;
                    if self.peek() == Some(b'E') {
                        self.pos += 1;
                        break;
                    }
                    let arg = match self.peek()? {
                        b'L' => {
                            self.pos += 1;
                            let _ = self.parse_base62()?;
                            "'_".to_string()
                        }
                        b'K' => {
                            self.pos += 1;
                            let _ = self.parse_type(depth + 1)?;
                            "_".to_string()
                        }
                        _ => self.parse_type(depth + 1)?,
                    };
                    args.push(arg);
                    if args.len() > 32 {
                        return None;
                    }
                }
                if args.is_empty() {
                    Some(base)
                } else {
                    Some(format!("{base}<{}>", args.join(", ")))
                }
            }
            b'B' => {
                // Backref: B <base62-offset> (strictly earlier than current pos to prevent loops)
                let cur = self.pos.saturating_sub(1);
                let target = self.parse_base62()?;
                if target >= cur {
                    return None;
                }
                let saved = self.pos;
                self.pos = target;
                let out = self.parse_path(depth + 1);
                self.pos = saved;
                out
            }
            _ => None,
        }
    }

    fn parse_type(&mut self, depth: usize) -> Option<String> {
        if depth >= MAX_DEPTH {
            return None;
        }
        self.tick()?;
        let b = self.peek()?;
        let primitive = match b {
            b'a' => Some("i8"),
            b'b' => Some("bool"),
            b'c' => Some("char"),
            b'd' => Some("f64"),
            b'e' => Some("str"),
            b'f' => Some("f32"),
            b'h' => Some("u8"),
            b'i' => Some("isize"),
            b'j' => Some("usize"),
            b'l' => Some("i32"),
            b'm' => Some("u32"),
            b'n' => Some("i128"),
            b'o' => Some("u128"),
            b's' => Some("i16"),
            b't' => Some("u16"),
            b'u' => Some("()"),
            b'v' => Some("..."),
            b'x' => Some("i64"),
            b'y' => Some("u64"),
            b'z' => Some("!"),
            b'p' => Some("_"),
            _ => None,
        };
        if let Some(p) = primitive {
            self.pos += 1;
            return Some(p.to_string());
        }
        match b {
            b'R' => {
                self.pos += 1;
                if self.peek() == Some(b'L') {
                    self.pos += 1;
                    let _ = self.parse_base62()?;
                }
                let inner = self.parse_type(depth + 1)?;
                Some(format!("&{inner}"))
            }
            b'Q' => {
                self.pos += 1;
                if self.peek() == Some(b'L') {
                    self.pos += 1;
                    let _ = self.parse_base62()?;
                }
                let inner = self.parse_type(depth + 1)?;
                Some(format!("&mut {inner}"))
            }
            b'P' => {
                self.pos += 1;
                let inner = self.parse_type(depth + 1)?;
                Some(format!("*const {inner}"))
            }
            b'O' => {
                self.pos += 1;
                let inner = self.parse_type(depth + 1)?;
                Some(format!("*mut {inner}"))
            }
            b'S' => {
                self.pos += 1;
                let inner = self.parse_type(depth + 1)?;
                Some(format!("[{inner}]"))
            }
            b'T' => {
                self.pos += 1;
                let mut elems = Vec::new();
                while self.pos < self.bytes.len() && self.peek() != Some(b'E') {
                    self.tick()?;
                    elems.push(self.parse_type(depth + 1)?);
                    if elems.len() > 32 {
                        return None;
                    }
                }
                if self.bump()? != b'E' {
                    return None;
                }
                if elems.len() == 1 {
                    Some(format!("({},)", elems[0]))
                } else {
                    Some(format!("({})", elems.join(", ")))
                }
            }
            b'B' => {
                let cur = self.pos;
                self.pos += 1;
                let target = self.parse_base62()?;
                if target >= cur {
                    return None;
                }
                let saved = self.pos;
                self.pos = target;
                let out = self.parse_type(depth + 1);
                self.pos = saved;
                out
            }
            _ => self.parse_path(depth + 1),
        }
    }

    fn parse_opt_disambiguator(&mut self) -> Option<Option<usize>> {
        if self.peek() == Some(b's') {
            self.pos += 1;
            let n = self.parse_base62()?;
            Some(Some(n))
        } else {
            Some(None)
        }
    }

    fn parse_base62(&mut self) -> Option<usize> {
        if self.peek() == Some(b'_') {
            self.pos += 1;
            return Some(0);
        }
        let mut val = 0usize;
        let mut digits = 0usize;
        while let Some(b) = self.bump() {
            if b == b'_' {
                return val.checked_add(1);
            }
            digits += 1;
            if digits > 10 {
                return None;
            }
            let d = match b {
                b'0'..=b'9' => (b - b'0') as usize,
                b'a'..=b'z' => (b - b'a' + 10) as usize,
                b'A'..=b'Z' => (b - b'A' + 36) as usize,
                _ => return None,
            };
            val = val.checked_mul(62)?.checked_add(d)?;
        }
        None
    }

    fn parse_ident(&mut self) -> Option<String> {
        let is_punycode = if self.peek() == Some(b'u') {
            self.pos += 1;
            true
        } else {
            false
        };
        let len = parse_decimal_usize(self.bytes, &mut self.pos)?;
        if self.peek() == Some(b'_') {
            self.pos += 1;
        }
        if len > self.bytes.len().saturating_sub(self.pos) {
            return None;
        }
        let end = self.pos.checked_add(len)?;
        let raw = std::str::from_utf8(self.bytes.get(self.pos..end)?).ok()?;
        self.pos = end;
        if is_punycode {
            // Strip punycode suffix if present for clean ASCII readability.
            if let Some((ascii, _)) = raw.rsplit_once('_') {
                return Some(ascii.to_string());
            }
        }
        Some(raw.to_string())
    }
}

fn demangle_rust_v0(rest: &str) -> Option<String> {
    let mut parser = RustV0Parser::new(rest);
    let out = parser.parse_root()?;
    if out.len() > MAX_OUTPUT_BYTES {
        return None;
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// MSVC (`?name@scope1@scope2@@...`)
// ---------------------------------------------------------------------------

fn demangle_msvc(input: &str) -> Option<String> {
    let rest = input.strip_prefix('?')?;
    if rest.is_empty() {
        return None;
    }

    // Parse unqualified name (or special operator / ctor / dtor code).
    let (special_kind, mut cursor, first_part) = if let Some(after) = rest.strip_prefix('?') {
        let b = after.as_bytes().first().copied()?;
        match b {
            b'0' => (Some("ctor"), &after[1..], None),
            b'1' => (Some("dtor"), &after[1..], None),
            b'2' => (Some("operator new"), &after[1..], None),
            b'3' => (Some("operator delete"), &after[1..], None),
            b'4' => (Some("operator="), &after[1..], None),
            b'8' => (Some("operator=="), &after[1..], None),
            b'9' => (Some("operator!="), &after[1..], None),
            b'A' => (Some("operator[]"), &after[1..], None),
            b'C' => (Some("operator->"), &after[1..], None),
            b'G' => (Some("operator-"), &after[1..], None),
            b'H' => (Some("operator+"), &after[1..], None),
            b'R' => (Some("operator()"), &after[1..], None),
            b'_' => {
                let code = after.as_bytes().get(1).copied()?;
                let label = match code {
                    b'7' => "`vftable'",
                    b'8' => "`vbtable'",
                    b'G' => "`scalar deleting destructor'",
                    b'E' => "`vector deleting destructor'",
                    b'U' => "operator new[]",
                    b'V' => "operator delete[]",
                    _ => return None,
                };
                (Some(label), &after[2..], None)
            }
            b'$' => {
                // Template name `?$Name@...@@`
                let (name, next) = after[1..].split_once('@')?;
                if name.is_empty() {
                    return None;
                }
                // Advance past template arguments to the closing `@` of the template segment.
                // Best-effort: skip until `@` followed by valid scope or `@@`.
                (None, next, Some(format!("{name}<...>")))
            }
            _ => return None,
        }
    } else {
        let (name, next) = rest.split_once('@')?;
        if name.is_empty() {
            return None;
        }
        (None, next, Some(name.to_string()))
    };

    let mut backrefs: Vec<String> = Vec::new();
    let mut scopes: Vec<String> = Vec::new();
    if let Some(ref p) = first_part {
        backrefs.push(p.clone());
    }

    let mut steps = 0usize;
    while !cursor.is_empty() {
        steps += 1;
        if steps > MAX_STEPS {
            return None;
        }
        if cursor.starts_with('@') {
            // Reached `@@` scope terminator.
            break;
        }
        // Single-digit MSVC string backreference `0`..`9`
        let first_byte = cursor.as_bytes()[0];
        if first_byte.is_ascii_digit() {
            let idx = (first_byte - b'0') as usize;
            if let Some(prev) = backrefs.get(idx).cloned() {
                scopes.push(prev);
                cursor = &cursor[1..];
                continue;
            } else {
                break;
            }
        }
        // Nested template scope `?$Name@...@`
        if let Some(after_tpl) = cursor.strip_prefix("?$") {
            let Some((tpl_name, after_name)) = after_tpl.split_once('@') else {
                break;
            };
            if tpl_name.is_empty() {
                break;
            }
            let seg = format!("{tpl_name}<...>");
            if backrefs.len() < 10 {
                backrefs.push(seg.clone());
            }
            scopes.push(seg);
            // Skip ahead to `@@` closing the template argument list if present
            if let Some(idx) = after_name.find("@@") {
                cursor = &after_name[idx + 2..];
                continue;
            } else {
                break;
            }
        }
        let Some((seg, next)) = cursor.split_once('@') else {
            break;
        };
        if seg.is_empty() {
            break;
        }
        if backrefs.len() < 10 {
            backrefs.push(seg.to_string());
        }
        scopes.push(seg.to_string());
        cursor = next;
    }

    // Reverse scopes so outermost namespace/class comes first.
    scopes.reverse();

    let leaf = match special_kind {
        Some("ctor") => scopes
            .last()
            .cloned()
            .unwrap_or_else(|| "ctor".to_string()),
        Some("dtor") => format!(
            "~{}",
            scopes.last().map(String::as_str).unwrap_or("dtor")
        ),
        Some(op) => op.to_string(),
        None => first_part?,
    };

    scopes.push(leaf);
    let out = scopes.join("::");
    if out.is_empty() || out.len() > MAX_OUTPUT_BYTES {
        return None;
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Shared Helpers
// ---------------------------------------------------------------------------

fn parse_decimal_usize(bytes: &[u8], pos: &mut usize) -> Option<usize> {
    let start = *pos;
    let mut val = 0usize;
    while *pos < bytes.len() && bytes[*pos].is_ascii_digit() {
        let d = (bytes[*pos] - b'0') as usize;
        val = val.checked_mul(10)?.checked_add(d)?;
        *pos += 1;
        if *pos - start > 10 {
            return None;
        }
    }
    if *pos == start {
        None
    } else {
        Some(val)
    }
}
