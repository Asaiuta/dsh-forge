//! Protocol v2 `read`: one window per call — single file, path#Symbol, or a
//! 1-20 selection batch with content-bound cursors (ported from
//! src/tools-read-file.ts + src/read-many.ts; the page is 64 KiB per spec §1,
//! raised from the old 50 KiB).
//!
//! Line numbers are absolute and the trailing empty segment of a text ending
//! in a newline counts as a line. The `N: ` prefix counts toward the window
//! budget because it really is in the output.

use crate::budget::{
    truncate_line, BatchBudget, V2Error, READ_LINE_MAX_CHARS, READ_MAX_LINES,
    READ_SOURCE_BYTES, READ_WINDOW_BYTES,
};
use crate::compact_render::read::{batch_bytes, ReadDisplay};
use crate::guard::sha256_hex;
use crate::semantic_index::QueryBatch;
use crate::lang;
use crate::symbol::Symbol;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::io::Read;
use std::path::Path;

/// `<file>#<Symbol>` splits only when the head names a real file and the whole
/// string does not: `a#b.txt` is a legal filename.
pub fn split_target(raw: &str) -> (String, Option<String>) {
    let hash = match raw.rfind('#') {
        Some(h) if h > 0 && h < raw.len() - 1 => h,
        _ => return (raw.to_string(), None),
    };
    let whole = Path::new(raw);
    if whole.is_file() {
        return (raw.to_string(), None);
    }
    let head = &raw[..hash];
    if !Path::new(head).is_file() {
        return (raw.to_string(), None);
    }
    (head.to_string(), Some(raw[hash + 1..].to_string()))
}

/// BOM-stripped, LF-normalized text with a strict UTF-8 gate (`sourceRead`).
pub fn read_source(file: &str) -> Result<(String, String), V2Error> {
    read_source_limited(file, READ_SOURCE_BYTES)
}

/// A file can grow after directory enumeration or even during the read.
/// One probe byte distinguishes a full reservation from a truncated source.
pub(super) fn read_source_limited(file: &str, limit: u64) -> Result<(String, String), V2Error> {
    let limit = limit.min(READ_SOURCE_BYTES);
    let read_error = |e| {
        V2Error::eio(
            format!("read {file}: {e}"),
            "retry; if it persists the file may be locked",
        )
    };
    // On Windows, inspect a grouped input through the same open handle. For
    // regular single-file calls preserve stat errors; on Unix reject FIFOs
    // before opening them even when the walk supplied a size hint.
    let opened = if cfg!(windows) && limit < READ_SOURCE_BYTES {
        Some(std::fs::File::open(file).map_err(read_error)?)
    } else {
        None
    };
    let meta = match &opened {
        Some(input) => input.metadata(),
        None => std::fs::metadata(file),
    }
    .map_err(|e| {
        V2Error::eio(
            format!("stat {file}: {e}"),
            r#"check the workspace-relative path with files("src/*.ts")"#,
        )
    })?;
    if !meta.is_file() {
        return Err(V2Error::eio(
            format!("not a file: {file}"),
            "pass a file path; directories are searched with forge_query search",
        ));
    }
    let too_large = || {
        V2Error::epage(
            format!("{file} exceeds the {limit}-byte AST source cap"),
            r#"only AST symbol reading has this whole-file cap. Use read("a.ts:1-20") for text or read("a.bin", format="hex") for bytes"#,
        )
    };
    if meta.len() > limit {
        return Err(too_large());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize + 1);
    let input = match opened {
        Some(input) => input,
        None => std::fs::File::open(file).map_err(read_error)?,
    };
    input
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(read_error)?;
    if bytes.len() as u64 > limit {
        return Err(too_large());
    }
    decode_source(file, bytes, None).map_err(|(error, _)| error)
}

// Keep invalid bytes available for a mixed batch: the text stream has
// distinct diagnostics for binary magic and an incomplete UTF-8 suffix.
fn decode_source(
    file: &str,
    bytes: Vec<u8>,
    revision: Option<String>,
) -> Result<(String, String), (V2Error, Vec<u8>)> {
    if bytes.contains(&0) {
        let error = V2Error::eparam(
            format!("{file} looks binary (NUL byte) — binary text is unsupported"),
            r#"inspect raw bytes with read("a.bin", format="hex")"#,
        );
        return Err((error, bytes));
    }
    let revision = revision.unwrap_or_else(|| sha256_hex(&bytes));
    let text = String::from_utf8(bytes).map_err(|invalid| {
        let error = V2Error::eparam(
            format!("{file} is not valid UTF-8"),
            r#"inspect raw bytes with read("a.bin", format="hex")"#,
        );
        (error, invalid.into_bytes())
    })?;
    let text = if text.starts_with('\u{feff}') || text.contains('\r') {
        normalize(&text)
    } else {
        text
    };
    Ok((text, revision))
}

/// `normalizeText`: strip the BOM, normalize line endings to LF.
pub fn normalize(text: &str) -> String {
    let no_bom = text.strip_prefix('\u{feff}').unwrap_or(text);
    no_bom.replace("\r\n", "\n").replace('\r', "\n")
}

/// Exact-only symbol resolution (src/ast.ts findSymbol(query, exact=true)),
/// qualified matches preferred; sourceSymbol requires exactly one.
pub fn resolve_symbol_exact<'a>(symbols: &'a [Symbol], name: &str) -> Result<&'a Symbol, V2Error> {
    let dotted = name.trim().replace("::", ".");
    let mut qualified: Vec<&Symbol> = Vec::new();
    let mut all: Vec<&Symbol> = Vec::new();
    let mut stack: Vec<&Symbol> = symbols.iter().collect();
    while let Some(sym) = stack.pop() {
        stack.extend(sym.children.iter());
        let qn = sym.qualified_name.replace("::", ".");
        if qn == dotted || sym.name == dotted {
            all.push(sym);
            if qn == dotted {
                qualified.push(sym);
            }
        }
    }
    let found = if !qualified.is_empty() {
        qualified
    } else {
        all
    };
    match found.len() {
        0 => Err(V2Error::eparam(format!("symbol not found: {name}"), "read the whole file and copy the exact qualified name, or use forge_query symbols")),
        1 => Ok(found[0]),
        n => Err(V2Error::eparam(
            format!("ambiguous symbol ({n} matches)"),
            "use forge_query outline and copy a unique qualified name; if names repeat, use line ranges for reads or start/end steps for edits",
        )),
    }
}

#[derive(Debug)]
pub struct Window {
    pub text: String,
    rendered: String,
    first_clipped: Option<u64>,
    pub end_line: u64,
    /// The window ended on bytes, not on the requested line count.
    pub capped: bool,
}

/// Keep line numbers and truncation markers out of the source text exposed
/// to filters, projections and edit clients.
struct ReadLine {
    number: u64,
    text: String,
    rendered: String,
    clipped: bool,
}

impl ReadLine {
    fn new(number: u64, raw: &str) -> Self {
        let boundary = raw.char_indices().nth(READ_LINE_MAX_CHARS).map(|(i, _)| i);
        Self {
            number,
            text: raw[..boundary.unwrap_or(raw.len())].to_owned(),
            rendered: format!("{number}: {}", truncate_line(raw)),
            clipped: boundary.is_some(),
        }
    }
}

impl Window {
    fn from_lines(lines: impl IntoIterator<Item = ReadLine>, end_line: u64, capped: bool) -> Self {
        let mut text = String::new();
        let mut rendered = String::new();
        let mut first_clipped = None;
        for line in lines {
            if !rendered.is_empty() {
                text.push('\n');
                rendered.push('\n');
            }
            if line.clipped {
                first_clipped.get_or_insert(line.number);
            }
            text.push_str(&line.text);
            rendered.push_str(&line.rendered);
        }
        Self { text, rendered, first_clipped, end_line, capped }
    }
}

/// One window of numbered lines. Budget counts UTF-8 rendered bytes including
/// the `N: ` prefix. The first line alone over budget is an EPAGE.
#[cfg(test)]
fn read_window(
    text: &str,
    range_start: u64,
    range_end: u64,
    from: u64,
    limit: u64,
) -> Result<Window, V2Error> {
    read_window_budget(text, range_start, range_end, from, limit, READ_WINDOW_BYTES)
}

fn read_window_budget(
    text: &str,
    range_start: u64,
    range_end: u64,
    from: u64,
    limit: u64,
    budget: usize,
) -> Result<Window, V2Error> {
    if range_end < range_start {
        return Err(V2Error::eparam(
            "selection range is empty",
            "check startLine <= endLine",
        ));
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let mut body = Vec::new();
    let mut used = 0usize;
    let mut last_line = from.saturating_sub(1);
    let stop = range_end.min(from.saturating_add(limit.saturating_sub(1)));
    for line in from..=stop {
        let raw = lines.get((line - 1) as usize).copied().unwrap_or("");
        let row = ReadLine::new(line, raw);
        let gap = usize::from(!body.is_empty());
        let size = row.rendered.len() + gap;
        if used + size > budget {
            break;
        }
        used += size;
        body.push(row);
        last_line = line;
    }
    if body.is_empty() {
        return Err(V2Error::epage(
            format!("line {from} alone exceeds the {budget}-byte read body budget"),
            "read it with forge_query search content mode or a narrower line range",
        ));
    }
    Ok(Window::from_lines(body, last_line, last_line < stop))
}

// A read always hashes the complete raw stream, even when only its first line
// is requested. Memory is bounded by the transfer buffer and selected output.
fn same_identity(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        left.dev() == right.dev() && left.ino() == right.ino()
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        left.creation_time() == right.creation_time()
            && left.file_attributes() == right.file_attributes()
    }
    #[cfg(not(any(unix, windows)))]
    {
        left.created().ok() == right.created().ok()
    }
}

pub(crate) fn opened_identity(file: &std::fs::File) -> Result<(u64, u64), V2Error> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        Ok((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        #[repr(C)]
        struct FileInformation {
            attributes: u32,
            created: [u32; 2],
            accessed: [u32; 2],
            written: [u32; 2],
            volume: u32,
            size_high: u32,
            size_low: u32,
            links: u32,
            index_high: u32,
            index_low: u32,
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GetFileInformationByHandle(
                handle: *mut std::ffi::c_void,
                info: *mut FileInformation,
            ) -> i32;
        }
        let mut info: FileInformation = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(V2Error::eio(
                format!("read file identity: {}", std::io::Error::last_os_error()),
                "retry the read",
            ));
        }
        Ok((
            info.volume as u64,
            (info.index_high as u64) << 32 | info.index_low as u64,
        ))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Ok((0, 0))
    }
}

struct OpenInput {
    input: std::fs::File,
    before: std::fs::Metadata,
    identity: (u64, u64),
}

impl OpenInput {
    fn open(file: &str) -> Result<Self, V2Error> {
        let input = std::fs::File::open(file).map_err(|e| {
            V2Error::eio(
                format!("open {file}: {e}"),
                "check the file exists and is readable",
            )
        })?;
        let before = input.metadata()?;
        let identity = opened_identity(&input)?;
        if !before.is_file() {
            return Err(V2Error::eio(
                format!("not a file: {file}"),
                "pass a regular file path",
            ));
        }
        Ok(Self {
            input,
            before,
            identity,
        })
    }

    fn verify(&self, file: &str, bytes: u64) -> Result<(), V2Error> {
        let Self {
            input,
            before,
            identity,
        } = self;
        let after = input.metadata()?;
        let current_file = std::fs::File::open(file).map_err(|e| {
            V2Error::erev(
                format!("file disappeared or became unreadable during the read: {e}"),
                "retry the read",
            )
        })?;
        let current = current_file.metadata()?;
        if *identity != opened_identity(&current_file)?
            || bytes != before.len()
            || after.len() != before.len()
            || current.len() != before.len()
            || !same_identity(before, &after)
            || !same_identity(before, &current)
            || after.modified().ok() != before.modified().ok()
            || current.modified().ok() != before.modified().ok()
        {
            return Err(V2Error::erev(
                "file changed while streaming the read",
                "retry before combining this output with another page",
            ));
        }
        Ok(())
    }
}

fn scan_bytes(
    file: &str,
    visit: impl FnMut(&[u8]) -> Result<(), V2Error>,
) -> Result<(String, u64), V2Error> {
    scan_open(file, &mut OpenInput::open(file)?, visit)
}

#[cfg(test)]
thread_local! {
    static STREAM_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn scan_open(
    file: &str,
    opened: &mut OpenInput,
    mut visit: impl FnMut(&[u8]) -> Result<(), V2Error>,
) -> Result<(String, u64), V2Error> {
    #[cfg(test)]
    STREAM_SCANS.set(STREAM_SCANS.get() + 1);
    let input = &mut opened.input;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut bytes = 0u64;
    loop {
        let count = input
            .read(&mut buffer)
            .map_err(|e| V2Error::eio(format!("read {file}: {e}"), "retry the read"))?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        bytes += count as u64;
        visit(&buffer[..count])?;
    }
    opened.verify(file, bytes)?;
    Ok((format!("{:x}", hasher.finalize()), bytes))
}

/// Incremental strict UTF-8 decoding with the same BOM/CRLF/CR normalization
/// as normalize(). A split code point needs at most three retained bytes.
fn scan_text(file: &str, visit: impl FnMut(char)) -> Result<String, V2Error> {
    scan_text_open(file, &mut OpenInput::open(file)?, visit)
}

fn scan_text_open(
    file: &str,
    opened: &mut OpenInput,
    visit: impl FnMut(char),
) -> Result<String, V2Error> {
    decode_text(
        file,
        |chunk| scan_open(file, opened, chunk).map(|r| r.0),
        visit,
    )
}

type ChunkVisitor<'a> = dyn FnMut(&[u8]) -> Result<(), V2Error> + 'a;

fn decode_text(
    file: &str,
    scan: impl FnOnce(&mut ChunkVisitor<'_>) -> Result<String, V2Error>,
    mut visit: impl FnMut(char),
) -> Result<String, V2Error> {
    let mut pending = Vec::with_capacity(64 * 1024 + 4);
    let mut first = true;
    let mut after_cr = false;
    let revision = scan(&mut |chunk| {
        pending.extend_from_slice(chunk);
        let valid = match std::str::from_utf8(&pending) {
            Ok(_) => pending.len(),
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(_) => {
                return Err(V2Error::eparam(
                    format!("{file} is not valid UTF-8"),
                    r#"inspect raw bytes with read("a.bin", format="hex")"#,
                ))
            }
        };
        for ch in std::str::from_utf8(&pending[..valid])
            .expect("validated prefix")
            .chars()
        {
            if first {
                first = false;
                if ch == '\u{feff}' {
                    continue;
                }
            }
            if ch == '\0' {
                let mut magic = [0u8; 4];
                let hint = if std::fs::File::open(file)
                    .and_then(|mut f| f.read_exact(&mut magic))
                    .is_ok()
                    && crate::binary::detect_magic(&magic).is_some()
                {
                    r#"use read("a.exe", format="binary") to inspect sections/exports/imports or read("a.exe", format="hex") for raw bytes"#
                } else {
                    r#"inspect raw bytes with read("a.bin", format="hex")"#
                };
                return Err(V2Error::eparam(
                    format!("{file} looks binary (NUL byte) — text view is unsupported"),
                    hint,
                ));
            }
            if ch == '\n' && after_cr {
                after_cr = false;
                continue;
            }
            after_cr = ch == '\r';
            visit(if after_cr { '\n' } else { ch });
        }
        pending.drain(..valid);
        Ok(())
    })?;
    if !pending.is_empty() {
        return Err(V2Error::eparam(
            format!("{file} ends with incomplete UTF-8"),
            r#"inspect raw bytes with read("a.bin", format="hex")"#,
        ));
    }
    Ok(revision)
}

struct LineWindow {
    from: u64,
    stop: u64,
    line: u64,
    prefix: String,
    prefix_chars: usize,
    body: Vec<ReadLine>,
    used: usize,
    budget: usize,
    end: u64,
    blocked: bool,
}

impl LineWindow {
    fn new(from: u64, limit: u64, budget: usize) -> Self {
        Self {
            from,
            stop: from.saturating_add(limit - 1),
            line: 1,
            prefix: String::new(),
            prefix_chars: 0,
            body: Vec::new(),
            used: 0,
            budget,
            end: from - 1,
            blocked: false,
        }
    }
    fn push(&mut self, ch: char) {
        if ch == '\n' {
            self.finish_line();
            self.line += 1;
            return;
        }
        if !self.blocked
            && self.line >= self.from
            && self.line <= self.stop
            && self.prefix_chars <= crate::budget::READ_LINE_MAX_CHARS
        {
            self.prefix.push(ch);
            self.prefix_chars += 1;
        }
    }
    fn finish_line(&mut self) {
        if !self.blocked && self.line >= self.from && self.line <= self.stop {
            let row = ReadLine::new(self.line, &self.prefix);
            let size = row.rendered.len() + usize::from(!self.body.is_empty());
            if self.used + size <= self.budget {
                self.used += size;
                self.body.push(row);
                self.end = self.line;
            } else {
                self.blocked = true;
            }
        }
        self.prefix.clear();
        self.prefix_chars = 0;
    }
}

/// A bounded ring containing the requested trailing lines. The number of
/// retained rows is bounded by both the requested count and the response byte
/// budget, including the separators used when rendering the result.
struct TailWindow {
    limit: u64,
    line: u64,
    prefix: String,
    prefix_chars: usize,
    rows: VecDeque<ReadLine>,
    used: usize,
    budget: usize,
}

impl TailWindow {
    fn new(limit: u64, budget: usize) -> Self {
        Self {
            limit,
            line: 1,
            prefix: String::new(),
            prefix_chars: 0,
            rows: VecDeque::new(),
            used: 0,
            budget,
        }
    }

    fn push(&mut self, ch: char) {
        if ch == '\n' {
            self.finish_line();
            self.line += 1;
            return;
        }
        if self.prefix_chars <= crate::budget::READ_LINE_MAX_CHARS {
            self.prefix.push(ch);
            self.prefix_chars += 1;
        }
    }

    fn finish_line(&mut self) {
        let row = ReadLine::new(self.line, &self.prefix);
        self.used += row.rendered.len() + usize::from(!self.rows.is_empty());
        self.rows.push_back(row);
        self.prefix.clear();
        self.prefix_chars = 0;

        while self.rows.len() as u64 > self.limit || self.used > self.budget {
            let Some(removed) = self.rows.pop_front() else {
                break;
            };
            self.used = self.used.saturating_sub(removed.rendered.len());
            if !self.rows.is_empty() {
                self.used = self.used.saturating_sub(1);
            }
        }
    }
}

fn stream_tail(
    file: &str,
    limit: u64,
    budget: usize,
) -> Result<(String, u64, u64, Window), V2Error> {
    let mut rows = TailWindow::new(limit, budget);
    let revision = scan_text(file, |ch| rows.push(ch))?;
    rows.finish_line(); // Empty files and trailing newlines each retain an empty line.
    if rows.rows.is_empty() {
        return Err(V2Error::epage(
            "one displayed line exceeds the read output budget",
            "shorten the path or request fewer trailing lines",
        ));
    }

    let total = rows.line;
    let expected_start = total.saturating_sub(limit).saturating_add(1).max(1);
    let start = rows.rows.front().map(|row| row.number).unwrap_or(total);
    let window = Window::from_lines(rows.rows, total, start > expected_start);
    Ok((revision, total, start, window))
}

fn stream_window(
    file: &str,
    from: u64,
    limit: u64,
    budget: usize,
) -> Result<(String, u64, Window), V2Error> {
    let mut rows = LineWindow::new(from, limit, budget);
    let revision = scan_text(file, |ch| rows.push(ch))?;
    rows.finish_line(); // Empty files and a trailing newline each retain an empty line.
    if rows.body.is_empty() && from <= rows.line {
        return Err(V2Error::epage(
            "one displayed line exceeds the read output budget",
            "shorten the path or selected range",
        ));
    }
    let window = Window::from_lines(rows.body, rows.end, rows.end < rows.stop.min(rows.line));
    Ok((revision, rows.line, window))
}

fn symbol_language(file: &str) -> Result<&'static str, V2Error> {
    lang::detect_lang(file)
        .filter(|l| lang::supported(l))
        .ok_or_else(|| {
            V2Error::eparam(
                format!(
                    "unsupported language for symbol reading: {}",
                    filename_of(file)
                ),
                "use a line range instead",
            )
        })
}

fn symbol_lines(
    parsed: &crate::source_index::Summary,
    name: &str,
) -> Result<(u64, u64, String), V2Error> {
    if parsed.partial {
        return Err(V2Error::eparam(
            "source has syntax errors; exact symbol selection refused",
            "fix or read the file with a line range",
        ));
    }
    let resolved = resolve_symbol_exact(&parsed.symbols, name)?;
    let start = resolved.comment_start_line.unwrap_or(resolved.start_line) as u64;
    Ok((
        start,
        resolved.end_line as u64,
        resolved.qualified_name.clone(),
    ))
}

fn symbol_range(
    file: &str,
    name: &str,
    batch: Option<&mut crate::semantic_index::Batch>,
) -> Result<
    (
        std::sync::Arc<crate::source_index::Summary>,
        u64,
        u64,
        String,
    ),
    V2Error,
> {
    let language = symbol_language(file)?;
    let parsed = match batch {
        Some(cache) => {
            cache
                .load(&Path::new(file).canonicalize()?, language, false)?
                .0
        }
        None => crate::source_index::load(Path::new(file), language)?
            .summary
            .clone(),
    };
    let (start, end, qualified) = symbol_lines(&parsed, name)?;
    let end = end.min(parsed.source.split('\n').count() as u64);
    Ok((parsed, start, end, qualified))
}

fn rel_path(root: Option<&str>, path: &str) -> String {
    let Some(root) = root else {
        return path.to_string();
    };
    crate::paths::rel_forward(root, path)
}

/// Mode tag the caller's request resolves to.
#[derive(Debug)]
pub enum ReadMode {
    /// path (+offset/limit, optional symbol).
    Single {
        path: String,
        symbol: Option<String>,
        offset: Option<u64>,
        limit: Option<u64>,
        tail: Option<u64>,
        hex: bool,
    },
    /// files:[{path, symbol?, startLine?, endLine?}] with an optional cursor.
    Many {
        files: Vec<Selection>,
        cursor: Option<String>,
    },
}

/// Validate before looking up a cursor or reading any file. Batch selections
/// already carry their own coordinates, including on continuation pages.
pub(crate) fn validate_batch_args(args: &Map<String, Value>) -> Result<(), V2Error> {
    if !args.contains_key("files") && !args.contains_key("cursor") {
        return Ok(());
    }
    if args.contains_key("files") && args.contains_key("cursor") {
        return Err(V2Error::eparam(
            "continuation requires cursor alone",
            r#"resume with read(cursor="...")"#,
        ));
    }
    for key in ["offset", "limit", "path", "target", "symbol", "#", "tail", "view",
                "revision", "charOffset", "encoding", "headerMode", "header", "sheet"] {
        if args.contains_key(key) {
            return Err(V2Error::eparam(
                format!("{key} applies to a single path only, not a batch or cursor"),
                r#"use read(["a.ts:50","b.ts:1-20"]) for per-file ranges or read(cursor="...") alone to continue"#,
            ));
        }
    }
    Ok(())
}

/// Parse a read request into a mode.
pub fn parse_request(req: &Value) -> Result<ReadMode, V2Error> {
    // `#` is the spec §2 alias field for the symbol selection (`"#":"Symbol"?`),
    // equivalent to an inline `path#Symbol`.
    let allowed = [
        "path", "symbol", "#", "offset", "limit", "tail", "view", "files", "cursor", "root", "id",
        "method",
    ];
    if let Some(object) = req.as_object() {
        validate_batch_args(object)?;
        let foreign: Vec<&String> = object
            .keys()
            .filter(|k| !allowed.contains(&k.as_str()))
            .collect();
        if let Some(key) = foreign.first() {
            return Err(V2Error::eparam(
                format!("parameter \"{key}\" is not used by read; pass path (+offset/limit), files, or cursor alone"),
                "re-send with only the read parameters",
            ));
        }
    }
    let cursor = req
        .get("cursor")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let files = req
        .get("files")
        .filter(|f| f.as_array().map(|a| !a.is_empty()).unwrap_or(false));
    let view = match req.get("view") {
        None => "text",
        Some(Value::String(view)) if view == "text" || view == "hex" => view,
        _ => {
            return Err(V2Error::eparam(
                "view must be text or hex",
                "omit view for UTF-8 text",
            ))
        }
    };
    if let Some(cursor) = cursor {
        return Ok(ReadMode::Many {
            files: Vec::new(),
            cursor: Some(cursor.to_string()),
        });
    }
    if let Some(files) = files {
        return Ok(ReadMode::Many {
            files: selections_of(files)?,
            cursor: None,
        });
    }
    let raw = req
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if raw.is_empty() {
        return Err(V2Error::eparam(
            "path or files is required",
            r#"use read("a.ts:1-20") or read(["a.ts:1-20","b.ts#render"])"#,
        ));
    }
    let (file, hash_symbol) = split_target(raw);
    let explicit = req
        .get("symbol")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let hash_field = req
        .get("#")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let symbol = explicit
        .or(hash_field)
        .or(hash_symbol.as_deref())
        .map(String::from);
    let integer = |key: &str| -> Result<Option<u64>, V2Error> {
        req.get(key)
            .map(|value| {
                value.as_u64().filter(|n| *n >= 1).ok_or_else(|| {
                    V2Error::eparam(
                        format!("{key} must be a positive integer"),
                        format!("use {key}>=1"),
                    )
                })
            })
            .transpose()
    };
    let offset = integer("offset")?;
    let limit = integer("limit")?;
    let tail = integer("tail")?;
    if tail.is_some() && (offset.is_some() || limit.is_some() || symbol.is_some()) {
        return Err(V2Error::eparam(
            "tail cannot be combined with offset, limit, or symbol",
            "use tail alone for the last lines, or use offset/limit for a line range",
        ));
    }
    if view == "hex" && symbol.is_some() {
        return Err(V2Error::eparam(
            "hex view cannot select a symbol",
            r#"omit symbol or use read("a.ts#render", format="text")"#,
        ));
    }
    if view == "hex" && tail.is_some() {
        return Err(V2Error::eparam(
            "hex view cannot select trailing text lines",
            r#"omit tail or use read("a.ts", tail=10, format="text")"#,
        ));
    }
    Ok(ReadMode::Single {
        path: file,
        symbol,
        offset,
        limit,
        tail,
        hex: view == "hex",
    })
}

fn read_item_value(base: Map<String, Value>) -> Value {
    Value::Object(base)
}

/// One window of a single file, plus the symbol range when one was selected.
#[cfg(test)]
fn read_one_file(
    file: &str,
    symbol: Option<&str>,
    offset: Option<u64>,
    limit: Option<u64>,
    root: Option<&str>,
) -> Result<(Value, String), V2Error> {
    read_one_file_mode(file, symbol, offset, limit, None, root, &mut QueryBatch::default()).map(ReadDisplay::rpc)
}

#[cfg(test)]
fn read_one_file_tail(
    file: &str,
    tail: u64,
    root: Option<&str>,
) -> Result<(Value, String), V2Error> {
    read_one_file_mode(file, None, None, None, Some(tail), root, &mut QueryBatch::default()).map(ReadDisplay::rpc)
}

fn read_one_file_mode(
    file: &str,
    symbol: Option<&str>,
    offset: Option<u64>,
    limit: Option<u64>,
    tail: Option<u64>,
    root: Option<&str>,
    batch: &mut QueryBatch,
) -> Result<(Value, ReadDisplay), V2Error> {
    let requested_limit = limit.unwrap_or(READ_MAX_LINES).min(READ_MAX_LINES);
    if requested_limit == 0 || offset == Some(0) || tail == Some(0) {
        return Err(V2Error::eparam(
            "offset, limit, and tail must be positive integers",
            "use offset>=1, limit>=1, or tail>=1",
        ));
    }
    let shown_path = rel_path(root, file);
    let (revision, range_start, range_end, file_lines, symbol_name, window, tail_start) =
        if let Some(name) = symbol {
            if offset.is_some() || limit.is_some() || tail.is_some() {
                return Err(V2Error::eparam(
                    "symbol selects its own range; drop offset, limit, and tail",
                    "re-send with symbol alone",
                ));
            }
            let cache = root.and_then(|r| Path::new(r).canonicalize().ok()).map(|r| batch.get(&r));
            let (parsed, start, end, qualified) = symbol_range(file, name, cache)?;
            let text = parsed.source.as_str();
            let revision = parsed.revision.clone();
            let overhead = shown_path.len() + qualified.len() + 512;
            let window = read_window_budget(
                &text,
                start,
                end,
                start,
                requested_limit,
                READ_WINDOW_BYTES.saturating_sub(overhead),
            )?;
            (revision, start, end, text.split('\n').count() as u64, Some(qualified), window, None)
        } else if let Some(tail) = tail {
            let (revision, total, start, window) = stream_tail(
                file,
                tail,
                READ_WINDOW_BYTES.saturating_sub(shown_path.len() + 512),
            )?;
            (revision, 1, total, total, None, window, Some(start))
        } else {
            let from = offset.unwrap_or(1);
            let (revision, total, window) = stream_window(
                file,
                from,
                requested_limit,
                READ_WINDOW_BYTES.saturating_sub(shown_path.len() + 512),
            )?;
            (revision, 1, total, total, None, window, None)
        };
    let total = range_end - range_start + 1;
    let from = tail_start.unwrap_or_else(|| offset.unwrap_or(range_start));
    let display = ReadDisplay::Text { path: shown_path.clone(), numbered: window.rendered, tail: tail.is_some() };
    // Past the last line is a finished read, not an error.
    if from > range_end {
        let value = json!({
            "items": [], "complete": true, "total": total, "snapshot": revision,
            "fileLines": file_lines, "eof": true,
            "displayTruncated": false, "symbol": symbol_name,
        });
        return Ok((value, display));
    }
    // An explicit range can be complete before EOF. Only the unserved
    // portion of this selection should prompt the caller to continue.
    let requested_end = limit.map_or(range_end, |n| from.saturating_add(n - 1).min(range_end));
    let remaining = window.end_line < requested_end;
    let eof = window.end_line == file_lines;
    let clipped = window.first_clipped.is_some();
    let complete = !remaining && !window.capped && !clipped;
    let mut item = Map::new();
    item.insert("path".into(), json!(shown_path));
    item.insert("revision".into(), json!(revision));
    item.insert("startLine".into(), json!(from));
    item.insert("endLine".into(), json!(window.end_line));
    item.insert("total".into(), json!(total));
    item.insert("fileLines".into(), json!(file_lines));
    item.insert("eof".into(), json!(eof));
    item.insert("displayTruncated".into(), json!(clipped));
    item.insert("text".into(), json!(window.text));
    item.insert("complete".into(), json!(complete));
    if window.capped || remaining {
        item.insert("capped".into(), json!(true));
    }
    if let Some(sym) = &symbol_name {
        item.insert("symbol".into(), json!(sym));
    }

    let mut notes = Vec::new();
    if let Some(line) = window.first_clipped {
        let selection = json!([format!("{shown_path}:{line}")]);
        let note = format!("Text clipped at {READ_LINE_MAX_CHARS} characters per line. First clipped line {line}. Read it in full with read(files={selection}).");
        // Avoid repeating a very long or heavily escaped path in a receipt.
        let note = if note.len() <= 256 { note } else {
            format!(r#"Text clipped at {READ_LINE_MAX_CHARS} characters per line. Use read(files=["file:{line}"]) with this path for the first clipped line."#)
        };
        notes.push(note);
    }
    let mut value = json!({ "items": [read_item_value(item)], "complete": complete, "total": total,
        "snapshot": revision, "symbol": symbol_name, "fileLines": file_lines,
        "eof": eof, "displayTruncated": clipped, "notes": notes });
    if remaining {
        value
            .as_object_mut()
            .unwrap()
            .insert("nextOffset".into(), json!(window.end_line + 1));
    }
    Ok((value, display))
}

fn read_hex(
    file: &str,
    offset: Option<u64>,
    limit: Option<u64>,
    root: Option<&str>,
) -> Result<(Value, ReadDisplay), V2Error> {
    let from = offset.unwrap_or(1);
    let limit = limit.unwrap_or(READ_MAX_LINES).min(READ_MAX_LINES);
    if from == 0 || limit == 0 {
        return Err(V2Error::eparam(
            "offset and limit must be positive integers",
            "hex offsets are 1-based 16-byte rows",
        ));
    }
    let shown_path = rel_path(root, file);
    let budget = READ_WINDOW_BYTES.saturating_sub(shown_path.len() + 512);
    let stop = from.saturating_add(limit - 1);
    let mut row = [0u8; 16];
    let mut filled = 0usize;
    let mut row_number = 1u64;
    let mut rows = Vec::new();
    let mut used = 0usize;
    let mut end = from - 1;
    let mut blocked = false;
    let mut emit = |bytes: &[u8], number: u64| {
        if blocked || number < from || number > stop {
            return;
        }
        let hex = bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join(" ");
        let ascii: String = bytes
            .iter()
            .map(|byte| {
                if (32..=126).contains(byte) {
                    *byte as char
                } else {
                    '.'
                }
            })
            .collect();
        let text = format!("{number}: {:016x}  {hex:<47}  |{ascii}|", (number - 1) * 16);
        let size = text.len() + usize::from(!rows.is_empty());
        if used + size <= budget {
            used += size;
            end = number;
            rows.push(text);
        } else {
            blocked = true;
        }
    };
    let (revision, bytes) = scan_bytes(file, |chunk| {
        for byte in chunk {
            row[filled] = *byte;
            filled += 1;
            if filled == 16 {
                emit(&row, row_number);
                row_number += 1;
                filled = 0;
            }
        }
        Ok(())
    })?;
    if filled > 0 {
        emit(&row[..filled], row_number);
    }
    drop(emit);
    let total = bytes.div_ceil(16);
    if rows.is_empty() && from <= total {
        return Err(V2Error::epage(
            "one hex row exceeds the read output budget",
            "shorten the path",
        ));
    }
    let complete = from > total || end >= total;
    let text = rows.join("\n");
    let items = if rows.is_empty() {
        vec![]
    } else {
        vec![json!({
            "path": shown_path, "revision": revision, "view": "hex", "startLine": from,
            "endLine": end, "total": total, "text": text, "complete": complete,
        })]
    };
    let mut value =
        json!({ "items": items, "complete": complete, "total": total, "snapshot": revision });
    if !complete {
        value
            .as_object_mut()
            .unwrap()
            .insert("nextOffset".into(), json!(end + 1));
    }
    Ok((value, ReadDisplay::Hex { path: shown_path, bytes }))
}

fn filename_of(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

// ---------------------------------------------------------------------------
// Batch reader
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Selection {
    pub path: String,
    pub symbol: Option<String>,
    pub start_line: Option<u64>,
    pub end_line: Option<u64>,
}

#[derive(Debug)]
pub struct BatchState {
    pub selections: Vec<Selection>,
    pub snapshot: String,
    pub index: usize,
    pub offset: usize,
    pub revisions: BTreeMap<String, String>,
    pub failed: usize,
}

/// Validate `files` into selections (src/read-many.ts selectionsOf).
pub fn selections_of(value: &Value) -> Result<Vec<Selection>, V2Error> {
    let arr = value.as_array().ok_or_else(|| {
        V2Error::eparam(
            "files must be an array of selections",
            r#"use read(["a.ts:1-20","b.ts#render"]) with 1-20 selections"#,
        )
    })?;
    if arr.is_empty() || arr.len() > 20 {
        return Err(V2Error::eparam(
            "files must contain 1-20 selections",
            "split the batch",
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    for (index, sel) in arr.iter().enumerate() {
        let obj = sel.as_object().ok_or_else(|| {
            V2Error::eparam("invalid batch selection", r#"use read(["a.ts:1-20","b.ts#render"])"#)
        })?;
        let path = obj
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if path.is_empty() || path.len() > 2048 {
            return Err(V2Error::eparam(
                "each selection needs a path (max 2048 characters)",
                "check the files list",
            ));
        }
        for key in obj.keys() {
            if !["path", "symbol", "startLine", "endLine"].contains(&key.as_str()) {
                return Err(V2Error::eparam(
                    format!("unknown selection field: {key}"),
                    "selections take path, symbol, startLine, endLine",
                ));
            }
        }
        let symbol = match obj.get("symbol") {
            Some(Value::String(s)) if !s.trim().is_empty() && s.len() <= 512 => {
                Some(s.trim().to_string())
            }
            Some(Value::String(_)) => {
                return Err(V2Error::eparam(
                    "invalid symbol",
                    "symbol must be a nonempty exact qualified name (max 512 chars)",
                ))
            }
            Some(_) => return Err(V2Error::eparam("invalid symbol", "symbol must be a string")),
            None => None,
        };
        let mut lines = [None, None];
        for (i, key) in ["startLine", "endLine"].iter().enumerate() {
            if let Some(n) = obj.get(*key) {
                let n = n.as_u64().filter(|v| *v >= 1).ok_or_else(|| {
                    V2Error::eparam(
                        "line numbers must be positive integers",
                        format!("check {key}"),
                    )
                })?;
                lines[i] = Some(n);
            }
        }
        let (start_line, end_line) = (lines[0], lines[1]);
        if symbol.is_some() && (start_line.is_some() || end_line.is_some()) {
            return Err(V2Error::eparam(
                "symbol and line range are mutually exclusive",
                "drop one of them",
            ));
        }
        if let (Some(s), Some(e)) = (start_line, end_line) {
            if e < s {
                return Err(V2Error::eparam(
                    format!("files[{index}] ({path:?}): endLine ({e}) precedes startLine ({s})"),
                    "startLine/endLine are 1-based absolute inclusive line numbers; set endLine >= startLine. For N lines, use endLine = startLine + N - 1. Top-level offset/limit do not apply to files batches",
                ));
            }
        }
        out.push(Selection {
            path: path.to_string(),
            symbol,
            start_line,
            end_line,
        });
    }
    Ok(out)
}

/// Keep presentation fields out of the serialized value budget.
fn batch_page(
    items: &[Value],
    total: usize,
    snapshot: &str,
    page_complete: bool,
    cursor: Option<&str>,
    failed: usize,
) -> Value {
    let success = page_complete && failed == 0;
    let mut value = json!({ "items": items, "complete": success, "pageComplete": page_complete,
        "total": total, "snapshot": snapshot, "failed": failed, "successComplete": success });
    if let Some(id) = cursor {
        value["nextCursor"] = json!(id);
    }
    value
}

mod batch;

struct SelectionRead {
    path: String,
    revision: String,
    file_lines: u64,
    start_line: u64,
    end_line: u64,
    total: usize,
    fragment: String,
}

/// One shared page across the selections, with a separate cap per channel.
/// Successful sources bind cursors to their raw revision. Unreadable selections
/// remain per-item errors and do not prevent their neighbors from being read.
#[cfg(test)]
fn read_many(
    selections: &[Selection],
    prior: Option<&BatchState>,
    root: Option<&str>,
    budget: BatchBudget,
) -> Result<(Value, String, BatchState), V2Error> {
    let (value, state) = read_many_in(selections, prior, root, budget, &mut QueryBatch::default())?;
    let (value, rendered) = ReadDisplay::rpc((value, ReadDisplay::Batch));
    assert_eq!(batch_bytes(&value), rendered.len());
    Ok((value, rendered, state))
}

fn read_many_in(
    selections: &[Selection],
    prior: Option<&BatchState>,
    root: Option<&str>,
    budget: BatchBudget,
    batch: &mut QueryBatch,
) -> Result<(Value, BatchState), V2Error> {
    let (mut index, mut offset) = prior.map(|p| (p.index, p.offset)).unwrap_or((0, 0));
    let mut failed = prior.map_or(0, |p| p.failed);
    let mut revisions = prior.map(|p| p.revisions.clone()).unwrap_or_default();
    let (prepared, fatal) = batch::prepare(selections, root, batch, index, offset);
    for (selection, result) in selections.iter().zip(&prepared) {
        if result.is_err() && prior.is_some_and(|p| p.revisions.contains_key(&selection.path)) {
            return Err(V2Error::ecursor("a previously readable batch file is unavailable", "restart with files"));
        }
        if let Ok(source) = result {
            if revisions
                .get(&selection.path)
                .is_some_and(|known| known != &source.revision)
            {
                return Err(V2Error::ecursor(
                    "read snapshot changed — SEARCH_STALE: a successful selection's content changed since the cursor was issued",
                    "restart with files; failed selections can also be retried independently",
                ));
            }
            revisions.insert(selection.path.clone(), source.revision.clone());
        }
    }
    if let Some(error) = fatal {
        return Err(error);
    }
    let identity: Vec<Value> = revisions
        .iter()
        .map(|(file, revision)| json!([file, revision]))
        .collect();
    let snapshot = sha256_hex(serde_json::to_string(&identity).unwrap().as_bytes());
    let mut items: Vec<Value> = Vec::new();
    let cursor_reserve = format!("forge_c{}", u64::MAX);
    while index < selections.len() && items.len() < 20 {
        let selection = &selections[index];
        let source = match &prepared[index] {
            Ok(source) => source,
            Err(error) => {
                let shown_path = rel_path(root, &selection.path);
                let item = json!({ "index": index, "path": shown_path, "error": error.to_value() });
                items.push(item);
                let complete = index + 1 == selections.len();
                let value = batch_page(
                    &items,
                    selections.len(),
                    &snapshot,
                    complete,
                    (!complete).then_some(cursor_reserve.as_str()),
                    failed + 1,
                );
                if !budget.fits_bytes(&value, batch_bytes(&value)) {
                    items.pop();
                    if items.is_empty() {
                        return Err(V2Error::epage(
                            "error item exceeds the batch output budget",
                            "shorten the selection path",
                        ));
                    }
                    break;
                }
                failed += 1;
                index += 1;
                offset = 0;
                continue;
            }
        };
        let shown_path = rel_path(root, &source.path);
        let start_line = source.start_line;
        let end_line = source.end_line;
        let revision = &source.revision;
        let total = source.total;
        let chars: Vec<char> = source.fragment.chars().collect();
        let mut candidate = |count: usize| {
            let end = offset + count;
            let fragment: String = chars[..count].iter().collect();
            let complete = end == total;
            let item = json!({
                "index": index, "path": shown_path, "revision": revision,
                "startLine": start_line, "endLine": end_line,
                "fileLines": source.file_lines, "eof": complete && end_line == source.file_lines,
                "displayTruncated": false,
                "offset": offset, "end": end, "total": total,
                "text": fragment, "complete": complete,
            });
            items.push(item);
            let page_complete = complete && index + 1 == selections.len();
            let value = batch_page(
                &items,
                selections.len(),
                &snapshot,
                page_complete,
                (!page_complete).then_some(cursor_reserve.as_str()),
                failed,
            );
            (items.pop().unwrap(), budget.fits_bytes(&value, batch_bytes(&value)))
        };
        let mut count = chars.len();
        let mut selected = candidate(count);
        if !selected.1 {
            let (mut low, mut high) = (0usize, count.saturating_sub(1));
            while low < high {
                let middle = (low + high).div_ceil(2);
                if candidate(middle).1 {
                    low = middle
                } else {
                    high = middle - 1
                }
            }
            count = low;
            selected = candidate(count);
        }
        let (item, fits) = selected;
        if !fits || (count == 0 && offset < total) {
            if items.is_empty() {
                return Err(V2Error::epage(
                    "selection identity and one character exceed the batch output budget",
                    "narrow files",
                ));
            }
            break;
        }
        let end = offset + count;
        items.push(item);
        if end != total {
            offset = end;
            break;
        }
        index += 1;
        offset = 0;
    }
    let complete = index == selections.len();
    let state = BatchState {
        selections: selections.to_vec(),
        snapshot: snapshot.clone(),
        index,
        offset,
        revisions,
        failed,
    };
    let value = batch_page(&items, selections.len(), &snapshot, complete, None, failed);
    Ok((value, state))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_file(tag: &str, body: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("dsh-read-{}-{tag}", std::process::id()));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn split_target_splits_only_on_real_files() {
        let dir = std::env::temp_dir().join(format!("dsh-read-split-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.rs");
        std::fs::write(&file, "fn a() {}\n").unwrap();
        let p = file.to_string_lossy().into_owned();
        assert_eq!(
            split_target(&format!("{p}#main")),
            (p.clone(), Some("main".into()))
        );
        assert_eq!(split_target(&p), (p.clone(), None));
        // A trailing `#` is not a split (the whole string does not name a file,
        // but neither does the head minus the delimiter being empty).
        assert_eq!(split_target(&format!("{p}#")), (format!("{p}#"), None));
        assert_eq!(
            split_target("no/such#thing"),
            ("no/such#thing".into(), None)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_window_numbers_absolute_lines_and_reports_capped() {
        let text = (1..=30)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        // Window over lines 5.., 10 lines max but byte-capped to fewer.
        let w = read_window(&text, 1, 30, 5, 10).unwrap();
        assert!(w.rendered.starts_with("5: line 5"));
        assert!(w.rendered.contains("\n14: line 14"));
        assert!(w.text.starts_with("line 5\nline 6"));
        assert!(!w.capped, "10 short lines fit the 64 KiB window");
        assert_eq!(w.end_line, 14);
        // Byte cap: 4000 long lines exceed 64 KiB after a few rows.
        let long = (1..=4000)
            .map(|_| "x".repeat(100))
            .collect::<Vec<_>>()
            .join("\n");
        let w = read_window(&long, 1, 4000, 1, 2000).unwrap();
        assert!(w.capped);
        assert!(w.end_line < 2000);
    }

    #[test]
    fn read_window_truncates_long_lines_with_the_exact_marker() {
        let long = "y".repeat(3000);
        let w = read_window(&long, 1, 1, 1, 5).unwrap();
        assert!(w.rendered.contains("... (line truncated to 2000 chars)"));
        assert_eq!(w.text.chars().count(), 2000);
        assert_eq!(w.first_clipped, Some(1));
    }

    #[test]
    fn read_window_truncated_first_line_still_fits_the_budget() {
        // The per-line truncation happens before the budget check (the host's
        // own order), so even a pathological first line renders whole.
        let long = "z".repeat(READ_WINDOW_BYTES + 10);
        let w = read_window(&long, 1, 1, 1, 5).unwrap();
        assert!(w.rendered.contains("... (line truncated to 2000 chars)"));
        assert!(w.rendered.len() <= READ_WINDOW_BYTES);
        // The EPAGE path stays reserved for a budget that cannot hold one
        // truncated row.
        assert_eq!(read_window(&long, 1, 1, 1, 5).unwrap().end_line, 1);
    }

    #[test]
    fn read_one_file_renders_tags_and_end_footer_verbatim() {
        let file = temp_file("golden", "alpha\nbeta\ngamma");
        let (value, rendered) =
            read_one_file(file.to_str().unwrap(), None, None, None, None).unwrap();
        assert_eq!(
            rendered,
            format!(
                "<path>{}</path>\n<type>file</type>\n<content>\n1: alpha\n2: beta\n3: gamma\n\n(End of file - total 3 lines)\n</content>\n[revision={}]",
                file.to_string_lossy(), value["snapshot"].as_str().unwrap()
            ),
        );
        let item = &value["items"][0];
        assert_eq!(item["total"], json!(3));
        assert_eq!(item["complete"], json!(true));
        assert_eq!(item["revision"].as_str().unwrap().len(), 64);
        assert_eq!(value["snapshot"], item["revision"]);
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn read_one_file_range_finishes_before_eof() {
        let file = temp_file("offset", "a\nb\nc\nd\ne");
        let (value, rendered) =
            read_one_file(file.to_str().unwrap(), None, Some(2), Some(2), None).unwrap();
        assert!(rendered.contains("2: b\n3: c"), "{rendered}");
        assert!(
            rendered.contains("(Requested lines 2-3 of 5.)"),
            "{rendered}"
        );
        assert!(value.get("nextOffset").is_none());
        assert_eq!(value["complete"], true);
        assert_eq!(value["eof"], false);
        assert_eq!(value["displayTruncated"], false);
        assert_eq!(value["items"][0]["text"], "b\nc");
        // A one-line file read with limit=1 completes: the end footer shows,
        // and a complete page carries no nextOffset.
        let one = temp_file("one", "solo");
        let (done_value, done) =
            read_one_file(one.to_str().unwrap(), None, None, Some(1), None).unwrap();
        assert!(done.contains("(End of file - total 1 lines)"), "{done}");
        assert!(done_value.get("nextOffset").is_none());
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_file(&one);
    }

    #[test]
    fn read_tail_keeps_absolute_lines_and_marks_budget_capping() {
        let file = temp_file("tail", "alpha\nbeta\ngamma\n");
        let (value, rendered) = read_one_file_tail(file.to_str().unwrap(), 3, None).unwrap();
        assert_eq!(value["items"][0]["startLine"], json!(2));
        assert_eq!(value["items"][0]["endLine"], json!(4));
        assert_eq!(value["items"][0]["text"], "beta\ngamma\n");
        assert_eq!(value["items"][0]["complete"], json!(true));
        assert!(rendered.contains("(End of file - total 4 lines)"));

        let (_, total, start, window) = stream_tail(file.to_str().unwrap(), 4, 12).unwrap();
        assert_eq!(total, 4);
        assert_eq!(start, 3);
        assert_eq!(window.end_line, 4);
        assert!(window.capped);
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn read_protocol_accepts_tail_field() {
        let file = temp_file("tail-protocol", "one\ntwo\nthree");
        let mut cursors = CursorStore::default();
        let (value, _) = read(
            &json!({"path":file.to_string_lossy(),"tail":2}),
            &mut cursors,
            BatchBudget::Standalone,
        )
        .unwrap();
        assert_eq!(value["items"][0]["startLine"], json!(2));
        assert_eq!(value["items"][0]["text"], "two\nthree");
        let _ = std::fs::remove_file(file);
    }

    /// S08: `#` is the spec §2 alias field for a symbol selection.
    #[test]
    fn read_parses_hash_field_as_symbol() {
        let req = json!({ "path": "whatever.ts", "#": "target", "root": "ignored" });
        match parse_request(&req).unwrap() {
            ReadMode::Single { symbol, .. } => assert_eq!(symbol.as_deref(), Some("target")),
            other => panic!("expected single mode, got {other:?}"),
        }
        let req = json!({ "path": "whatever.ts#target" });
        match parse_request(&req).unwrap() {
            // No such file in cwd: the inline `#` must NOT split (a literal
            // name wins over a symbol guess).
            ReadMode::Single { path, symbol, .. } => {
                assert_eq!(symbol, None);
                assert_eq!(path, "whatever.ts#target");
            }
            other => panic!("expected single mode, got {other:?}"),
        }
        // Inline path#Symbol splits when the head names a real file, and the
        // explicit symbol field wins over the alias field.
        let dir = std::env::temp_dir().join(format!("dsh-read-hashparse-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("whatever.ts");
        std::fs::write(&file, "fn target() {}\n").unwrap();
        let req = json!({ "path": file.to_string_lossy() + "#target" });
        match parse_request(&req).unwrap() {
            ReadMode::Single { path, symbol, .. } => {
                assert_eq!(symbol.as_deref(), Some("target"));
                assert_eq!(path, file.to_string_lossy());
            }
            other => panic!("expected single mode, got {other:?}"),
        }
        let req = json!({ "path": file.to_string_lossy(), "symbol": "explicit" });
        match parse_request(&req).unwrap() {
            ReadMode::Single { symbol, .. } => assert_eq!(symbol.as_deref(), Some("explicit")),
            other => panic!("expected single mode, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_one_file_capped_footer_when_bytes_run_out() {
        let body: String = (0..3000)
            .map(|i| format!("{i} {}", "x".repeat(80)))
            .collect::<Vec<_>>()
            .join("\n");
        let file = temp_file("capped", &body);
        let (value, rendered) =
            read_one_file(file.to_str().unwrap(), None, None, Some(2000), None).unwrap();
        assert_eq!(value["items"][0]["capped"], json!(true));
        assert!(rendered.len() <= READ_WINDOW_BYTES, "{}", rendered.len());
        assert!(rendered.contains(&format!(
            "[revision={}]",
            value["snapshot"].as_str().unwrap()
        )));
        let end = value["items"][0]["endLine"].as_u64().unwrap();
        assert!(
            rendered.contains(&format!(
                "(Output capped. Showing lines 1-{end}. Use offset={} to continue.)",
                end + 1
            )),
            "{rendered}"
        );
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn read_one_file_past_the_last_line_is_complete_not_an_error() {
        let file = temp_file("past", "a\nb");
        let (value, rendered) =
            read_one_file(file.to_str().unwrap(), None, Some(9), None, None).unwrap();
        assert_eq!(value["complete"], json!(true));
        assert!(rendered.contains("(offset is past the last line; total 2 lines)"));
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn read_one_file_symbol_uses_comment_range() {
        let dir = std::env::temp_dir().join(format!("dsh-read-sym-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sym.ts");
        std::fs::write(
            &file,
            "// leading doc\nfunction target() {\n  return 1;\n}\n\nfunction other() {}\n",
        )
        .unwrap();
        let (value, rendered) =
            read_one_file(file.to_str().unwrap(), Some("target"), None, None, None).unwrap();
        assert_eq!(
            value["items"][0]["total"],
            json!(4),
            "comment line included"
        );
        assert_eq!(value["items"][0]["symbol"], json!("target"));
        assert!(
            rendered.contains("(Symbol target: lines 1-4 of 7.)"),
            "{rendered}"
        );
        let err =
            read_one_file(file.to_str().unwrap(), Some("missing"), None, None, None).unwrap_err();
        assert_eq!(err.code, "EPARAM");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_symbol_read_bounds_clipped_and_escaped_labels_without_changing_rpc() {
        let long = "A".repeat(34_000);
        let clipped = format!("class {long} {{\nf(){{ //{}\n}}\n}}", "x".repeat(2_001));
        let escaped = format!("class A {{\n[`{}`]() {{\nfunction f(){{}}\n}}\n}}", "\t".repeat(34_000));
        for (tag, source) in [("clipped.js", clipped), ("escaped.js", escaped)] {
            let file = temp_file(tag, &source);
            let path = file.to_str().unwrap();
            let (value, display) = read_one_file_mode(
                path, Some("f"), None, None, None, None, &mut QueryBatch::default(),
            ).unwrap();
            let compact = display.query(&value);
            let (raw, rpc) = read_one_file(path, Some("f"), None, None, None).unwrap();
            let _ = std::fs::remove_file(file);
            assert_eq!(raw, value);
            let name = value["items"][0]["symbol"].as_str().unwrap();
            assert!(rpc.contains(&format!("(Symbol {name}: lines ")));
            assert!(compact.len() <= READ_WINDOW_BYTES, "{tag}: {} bytes", compact.len());
            assert!(compact.contains(value["snapshot"].as_str().unwrap()));
            if tag == "clipped.js" {
                assert_eq!(compact.matches(name).count(), 1);
                assert!(compact.contains("First clipped line 2"));
                assert!(compact.contains("... (line truncated to 2000 chars)"));
            } else {
                assert!(compact.contains("escaped.js#[symbol omitted]"));
                assert!(compact.contains("3: function f(){}"));
                assert!(!compact.contains('\t'));
            }
        }
    }

    #[test]
    fn read_one_file_rel_path_output_when_inside_root() {
        let dir = std::env::temp_dir().join(format!("dsh-read-root-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("in.rs");
        std::fs::write(&file, "x\n").unwrap();
        let (_, rendered) = read_one_file(
            file.to_str().unwrap(),
            None,
            None,
            None,
            Some(dir.to_str().unwrap()),
        )
        .unwrap();
        assert!(rendered.starts_with("<path>in.rs</path>"), "{rendered}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn selections_validate_ranges_and_fields() {
        let ok = json!([{ "path": "a.rs" }, { "path": "b.rs", "startLine": 2, "endLine": 4 }]);
        assert_eq!(selections_of(&ok).unwrap().len(), 2);
        let empty = json!([]);
        assert!(selections_of(&empty).is_err());
        let bad_range = json!([
            { "path": "a.rs", "startLine": 150, "endLine": 235 },
            { "path": "queue.rs", "startLine": 1070, "endLine": 290 },
        ]);
        let error = selections_of(&bad_range).unwrap_err();
        assert_eq!(error.code, "EPARAM");
        assert_eq!(
            error.message,
            "files[1] (\"queue.rs\"): endLine (290) precedes startLine (1070)"
        );
        assert!(error.recover.contains("absolute inclusive line numbers"));
        assert!(error.recover.contains("endLine = startLine + N - 1"));
        assert!(error.recover.contains("offset/limit do not apply"));
        let bad_field = json!([{ "path": "a.rs", "wat": 1 }]);
        assert!(selections_of(&bad_field).is_err());
        let both = json!([{ "path": "a.rs", "symbol": "x", "startLine": 1 }]);
        assert!(selections_of(&both).is_err());
    }

    #[test]
    fn read_many_batches_with_a_shared_budget_and_snapshot() {
        let dir = std::env::temp_dir().join(format!("dsh-read-many-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, "a1\na2\na3").unwrap();
        std::fs::write(&b, "b1\nb2").unwrap();
        let files = json!([
            { "path": a.to_string_lossy() },
            { "path": b.to_string_lossy() },
        ]);
        let selections = selections_of(&files).unwrap();
        let (value, rendered, state) = read_many(&selections, None, None, BatchBudget::Standalone).unwrap();
        assert_eq!(value["complete"], json!(true));
        assert_eq!(value["total"], json!(2));
        assert!(
            rendered.contains(&format!("{} L1-3 [0:8/8]", a.to_string_lossy())),
            "{rendered}"
        );
        assert!(rendered.contains("\na1\na2\na3"), "{rendered}");
        assert!(rendered.contains(&format!(
            "[revision={}]",
            value["items"][0]["revision"].as_str().unwrap()
        )));
        assert!(rendered.starts_with("[batch deliveredThisPage=2, failed=0, more=false"), "{rendered}");
        assert_eq!(state.index, 2);
        // Line-range selection.
        let files = json!([{ "path": a.to_string_lossy(), "startLine": 2, "endLine": 3 }]);
        let (value, rendered, _) = read_many(&selections_of(&files).unwrap(), None, None, BatchBudget::Standalone).unwrap();
        assert!(
            rendered.contains("L2-3 [0:5/5]") && rendered.contains("\na2\na3"),
            "{rendered}"
        );
        assert_eq!(value["items"][0]["total"], json!(5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_many_paged_fragments_are_lossless() {
        let dir = std::env::temp_dir().join(format!("dsh-read-page-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.txt");
        std::fs::write(&big, "x".repeat(READ_WINDOW_BYTES + 4096) + "\ntail").unwrap();
        let files = json!([{ "path": big.to_string_lossy() }]);
        let selections = selections_of(&files).unwrap();
        let (value, rendered, state) = read_many(&selections, None, None, BatchBudget::Standalone).unwrap();
        assert_eq!(value["complete"], json!(false));
        let first = value["items"][0]["text"].as_str().unwrap();
        assert_eq!(
            first.chars().count(),
            value["items"][0]["end"].as_u64().unwrap() as usize
        );
        assert!(rendered.starts_with("[batch deliveredThisPage=1, failed=0, more=true"), "{rendered}");
        assert_eq!(state.offset, first.chars().count());
        // Escaping can require additional pages. Check the
        // reconstructed source rather than encoding the old over-budget size.
        let mut reconstructed = first.to_string();
        let mut state = state;
        while state.index < selections.len() {
            let (page, rendered, next) = read_many(&selections, Some(&state), None, BatchBudget::Standalone).unwrap();
            assert!(BatchBudget::Standalone.fits(&page, &rendered));
            reconstructed.push_str(page["items"][0]["text"].as_str().unwrap());
            assert!(next.index > state.index || next.offset > state.offset);
            state = next;
        }
        assert_eq!(reconstructed, "x".repeat(READ_WINDOW_BYTES + 4096) + "\ntail");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_protocol_pages_escaped_unicode_with_final_channel_budget() {
        let body = "\"\\\t中😀".repeat(8_000);
        let file = temp_file("escaped-pages", &body);
        let second = temp_file("escaped-tail", "tail");
        let mut cursors = CursorStore::default();
        let mut request = json!({ "files": [
            { "path": file.to_string_lossy() }, { "path": second.to_string_lossy() },
        ] });
        let mut collected = [String::new(), String::new()];
        let mut page_count = 0;
        loop {
            let (value, rendered) = read(&request, &mut cursors, BatchBudget::Standalone).unwrap();
            assert!(
                BatchBudget::Standalone.fits(&value, &rendered),
                "{}",
                crate::budget::json_bytes(&value)
            );
            for item in value["items"].as_array().unwrap() {
                let index = item["index"].as_u64().unwrap() as usize;
                assert_eq!(
                    item["offset"].as_u64().unwrap() as usize,
                    collected[index].chars().count()
                );
                collected[index].push_str(item["text"].as_str().unwrap());
            }
            page_count += 1;
            assert!(page_count < 30, "pagination must make progress");
            if value["complete"] == true {
                assert!(value.get("nextCursor").is_none());
                break;
            }
            let cursor = value["nextCursor"]
                .as_str()
                .expect("first and intermediate pages expose a cursor");
            assert!(rendered.contains(cursor));
            request = json!({ "cursor": cursor });
        }
        assert!(page_count > 1);
        assert_eq!(collected, [body, "tail".to_string()]);
        let _ = std::fs::remove_file(file);
        let _ = std::fs::remove_file(second);
    }

    #[test]
    fn streaming_read_exceeds_ast_cap_with_full_raw_revision() {
        let body = "abc\n".repeat((READ_SOURCE_BYTES / 4 + 1) as usize);
        let file = temp_file("stream-large", &body);
        let (value, rendered) =
            read_one_file(file.to_str().unwrap(), None, Some(2), Some(1), None).unwrap();
        assert_eq!(value["items"][0]["text"], "abc");
        assert_eq!(value["total"], json!(body.len() / 4 + 1));
        assert_eq!(value["snapshot"], sha256_hex(body.as_bytes()));
        assert_eq!(value["complete"], true);
        assert_eq!(value["eof"], false);
        assert!(value.get("nextOffset").is_none());
        assert!(rendered.len() < 1000);
        let selections = selections_of(
            &json!([{ "path": file.to_string_lossy(), "startLine": 2, "endLine": 2 }]),
        )
        .unwrap();
        let (batch, _, _) = read_many(&selections, None, None, BatchBudget::Standalone).unwrap();
        assert_eq!(batch["items"][0]["text"], "abc");
        assert_eq!(batch["items"][0]["revision"], value["snapshot"]);
        let error = read_source(file.to_str().unwrap()).unwrap_err();
        assert_eq!(error.code, "EPAGE");
        assert!(error.recover.contains("only AST symbol"));
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn streaming_normalization_handles_split_utf8_crlf_and_trailing_empty_lines() {
        // BOM plus this prefix places a four-byte code point across the 64 KiB boundary.
        let body = format!("\u{feff}{}😀\r\nbeta\rgamma\n", "x".repeat(65_532));
        let file = temp_file("stream-boundaries", &body);
        let (first, rendered) =
            read_one_file(file.to_str().unwrap(), None, Some(1), Some(1), None).unwrap();
        assert!(rendered.contains("line truncated to 2000 chars"));
        assert_eq!(first["complete"], false);
        assert_eq!(first["displayTruncated"], true);
        assert_eq!(first["items"][0]["displayTruncated"], true);
        assert!(first.get("nextOffset").is_none());
        assert!(rendered.contains("read(files=["));
        assert_eq!(first["total"], 4);
        assert_eq!(first["snapshot"], sha256_hex(body.as_bytes()));
        let (tail, _) =
            read_one_file(file.to_str().unwrap(), None, Some(2), Some(3), None).unwrap();
        assert_eq!(tail["items"][0]["text"], "beta\ngamma\n");
        assert_eq!(tail["snapshot"], first["snapshot"]);
        assert_eq!(tail["complete"], true);
        // Decoding validates the whole source even if the requested first line is valid.
        std::fs::write(&file, b"valid\n\xf0\x9f").unwrap();
        let error =
            read_one_file(file.to_str().unwrap(), None, Some(1), Some(1), None).unwrap_err();
        assert_eq!(error.code, "EPARAM");
        assert!(error.recover.contains(r#"format="hex""#));
        std::fs::write(&file, "").unwrap();
        let (empty, _) = read_one_file(file.to_str().unwrap(), None, None, None, None).unwrap();
        assert_eq!(empty["items"][0]["text"], "");
        assert_eq!(empty["total"], 1);
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn hex_read_pages_raw_bytes_with_full_hash_and_empty_eof() {
        let file = temp_file("hex", "");
        let bytes: Vec<u8> = (0..35).collect();
        std::fs::write(&file, &bytes).unwrap();
        let mut cursors = CursorStore::default();
        let (first, rendered) = read(
            &json!({ "path": file.to_string_lossy(), "view": "hex", "limit": 1 }),
            &mut cursors,
            BatchBudget::Standalone,
        )
        .unwrap();
        assert_eq!(first["snapshot"], sha256_hex(&bytes));
        assert_eq!(first["items"][0]["view"], "hex");
        assert_eq!(first["total"], 3);
        assert_eq!(first["nextOffset"], 2);
        assert!(rendered.contains("00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f"));
        let (last, rendered) = read_hex(file.to_str().unwrap(), Some(3), Some(1), None).map(ReadDisplay::rpc).unwrap();
        assert!(rendered.contains("20 21 22"));
        assert_eq!(last["complete"], true);
        assert_eq!(last["snapshot"], first["snapshot"]);
        std::fs::write(&file, b"").unwrap();
        let (empty, _) = read_hex(file.to_str().unwrap(), None, None, None).unwrap();
        assert_eq!(empty["total"], 0);
        assert_eq!(empty["complete"], true);
        assert_eq!(empty["snapshot"], sha256_hex(b""));
        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn mixed_batch_errors_preserve_neighbors_and_finish_without_retry_loop() {
        let good = temp_file("mixed-good", "healthy\n");
        let binary = temp_file("mixed-binary", "");
        let invalid = temp_file("mixed-invalid", "");
        let missing = good.with_extension("missing");
        std::fs::write(&binary, [0, 1, 2]).unwrap();
        std::fs::write(&invalid, [0xff]).unwrap();
        let selections = selections_of(&json!([
            { "path": good.to_string_lossy() }, { "path": missing.to_string_lossy() },
            { "path": binary.to_string_lossy() }, { "path": invalid.to_string_lossy() },
            { "path": good.to_string_lossy(), "symbol": "missing" },
            { "path": good.to_string_lossy(), "startLine": 1, "endLine": 1 },
        ]))
        .unwrap();
        let (value, rendered, state) = read_many(&selections, None, None, BatchBudget::Standalone).unwrap();
        assert_eq!(value["items"].as_array().unwrap().len(), 6);
        assert_eq!(value["items"][0]["text"], "healthy\n");
        assert_eq!(value["items"][5]["text"], "healthy");
        for index in 1..5 {
            assert!(value["items"][index]["error"]["code"].is_string());
        }
        assert_eq!(value["failed"], 4);
        assert_eq!(value["complete"], false);
        assert_eq!(value["pageComplete"], true);
        assert!(rendered.starts_with("[batch deliveredThisPage=2, failed=4, more=false"));
        assert_eq!(value["successComplete"], false);
        assert_eq!(state.index, 6);
        assert!(BatchBudget::Standalone.fits(&value, &rendered));
        let _ = std::fs::remove_file(good);
        let _ = std::fs::remove_file(binary);
        let _ = std::fs::remove_file(invalid);
    }

    #[test]
    fn not_yet_delivered_error_can_recover_without_invalidating_batch_cursor() {
        let big = temp_file("recover-big", &"x".repeat(READ_WINDOW_BYTES + 4096));
        let missing = big.with_extension("recovering");
        let selections = selections_of(&json!([
            { "path": big.to_string_lossy() }, { "path": missing.to_string_lossy() },
        ]))
        .unwrap();
        let (_, _, mut state) = read_many(&selections, None, None, BatchBudget::Standalone).unwrap();
        assert_eq!(state.index, 0);
        std::fs::write(&missing, "recovered").unwrap();
        let mut found = false;
        while state.index < selections.len() {
            let (page, _, next) = read_many(&selections, Some(&state), None, BatchBudget::Standalone).unwrap();
            for item in page["items"].as_array().unwrap() {
                if item["index"] == 1 {
                    assert_eq!(item["text"], "recovered");
                    found = true;
                }
            }
            assert!(next.index > state.index || next.offset > state.offset);
            state = next;
        }
        assert!(found);
        assert_eq!(state.failed, 0);
        let _ = std::fs::remove_file(big);
        let _ = std::fs::remove_file(missing);
    }

    #[test]
    #[cfg(any(windows, unix))]
    fn mixed_batch_scans_once_per_physical_file_and_page() {
        let raw = "\u{feff}export function first() {}\r\nexport function last() {}\r\n";
        let file = temp_file("batch-source.ts", raw);
        let alias = file.with_extension("alias.ts");
        std::fs::hard_link(&file, &alias).unwrap();
        let bad = temp_file("batch-bad.ts", "");
        std::fs::write(&bad, [0xe3, 0x80]).unwrap();
        let selections = selections_of(&json!([
            {"path":file,"startLine":2,"endLine":2},
            {"path":bad,"symbol":"invalid"},
            {"path":alias,"symbol":"first"},
            {"path":bad},
            {"path":file,"symbol":"last"},
            {"path":file,"startLine":2,"endLine":2},
            {"path":alias,"startLine":3}
        ]))
        .unwrap();
        for text in [raw.to_owned(), raw.replace("first", "other")] {
            std::fs::write(&file, &text).unwrap();
            STREAM_SCANS.set(0);
            let (page, _, state) =
                read_many(&selections, None, None, BatchBudget::Standalone).unwrap();
            assert_eq!(STREAM_SCANS.get(), 2);
            let rows = &page["items"];
            assert_eq!(rows[0]["text"], "export function last() {}");
            assert_eq!(rows[0]["text"], rows[4]["text"]);
            assert_eq!(rows[0]["text"], rows[5]["text"]);
            assert_eq!(rows[6]["text"], "");
            assert_eq!(rows[6]["fileLines"], 3);
            assert_eq!(rows[2].get("error").is_some(), text != raw);
            assert!(rows[1]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not valid UTF-8"));
            assert!(rows[3]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("incomplete UTF-8"));
            assert_eq!(state.revisions.len(), 2);
            for name in [&file, &alias] {
                assert_eq!(
                    state.revisions[name.to_str().unwrap()],
                    sha256_hex(text.as_bytes())
                );
            }
        }
        for path in [alias, file, bad] {
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn duplicate_ranges_keep_independent_offsets_on_continuation() {
        let text = "🙂λ".repeat(14_000);
        let file = temp_file("batch-repeat", &text);
        let selections = selections_of(&json!([{"path":file},{"path":file}])).unwrap();
        let mut state = None;
        let mut joined = [String::new(), String::new()];
        for _ in 0..8 {
            STREAM_SCANS.set(0);
            let (page, _, next) =
                read_many(&selections, state.as_ref(), None, BatchBudget::Standalone).unwrap();
            assert_eq!(STREAM_SCANS.get(), 1);
            for row in page["items"].as_array().unwrap() {
                let target = &mut joined[row["index"].as_u64().unwrap() as usize];
                assert_eq!(row["offset"], target.chars().count());
                target.push_str(row["text"].as_str().unwrap());
            }
            if next.index == 2 {
                break;
            }
            state = Some(next);
        }
        assert_eq!(joined, [text.clone(), text]);
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn read_many_rejects_changed_snapshot_on_continuation() {
        let dir = std::env::temp_dir().join(format!("dsh-read-stale-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("f.txt");
        std::fs::write(&f, "x".repeat(READ_WINDOW_BYTES + 4096) + "\ntail").unwrap();
        let files = json!([{ "path": f.to_string_lossy() }]);
        let selections = selections_of(&files).unwrap();
        let (_, _, state) = read_many(&selections, None, None, BatchBudget::Standalone).unwrap();
        std::fs::write(&f, "changed entirely").unwrap();
        let err = read_many(&selections, Some(&state), None, BatchBudget::Standalone).unwrap_err();
        assert_eq!(err.code, "ECURSOR");
        assert!(err.message.contains("SEARCH_STALE"), "{}", err.message);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---------------------------------------------------------------------------
// Protocol entry point
// ---------------------------------------------------------------------------

use crate::v2::CursorStore;

/// Protocol v2 `read`: single-file windows and cursor-paged batch selections.
pub fn read(
    req: &Value,
    cursors: &mut CursorStore,
    batch_budget: BatchBudget,
) -> Result<(Value, String), V2Error> {
    let root = req
        .get("root")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    execute(parse_request(req)?, root, Some(cursors), batch_budget, &mut QueryBatch::default())
        .map(ReadDisplay::rpc)
}

pub fn execute(
    mode: ReadMode,
    root: Option<&str>,
    cursors: Option<&mut CursorStore>,
    batch_budget: BatchBudget,
    batch: &mut QueryBatch,
) -> Result<(Value, ReadDisplay), V2Error> {
    match mode {
        ReadMode::Single {
            path,
            symbol,
            offset,
            limit,
            tail,
            hex,
        } => {
            let (mut value, display) = if hex {
                read_hex(&path, offset, limit, root)?
            } else {
                read_one_file_mode(&path, symbol.as_deref(), offset, limit, tail, root, batch)?
            };
            if let Some(obj) = value.as_object_mut() {
                if obj.get("symbol").map(Value::is_null).unwrap_or(false) {
                    obj.remove("symbol");
                }
            }
            Ok((value, display))
        }
        ReadMode::Many { files, cursor } => {
            let cursors = CursorStore::require(cursors)?;
            let cursor_key = format!("read:{}", root.unwrap_or_default());
            let prior = match &cursor {
                Some(id) => {
                    let payload = cursors.take(id, &cursor_key)?;
                    let state = BatchState::from_json(&payload).ok_or_else(|| {
                        V2Error::ecursor(
                            "read cursor payload is unreadable — SEARCH_STALE: restart with files",
                            "re-run the original batch read",
                        )
                    })?;
                    Some(state)
                }
                None => None,
            };
            let selections = match &prior {
                Some(state) => &state.selections,
                None => &files,
            };
            let (mut value, state) = read_many_in(selections, prior.as_ref(), root, batch_budget, batch)?;
            if value["pageComplete"] == false {
                let next = cursors.put(cursor_key, state.to_json())?;
                value
                    .as_object_mut()
                    .unwrap()
                    .insert("nextCursor".into(), json!(next));
            }
            if !batch_budget.fits_bytes(&value, batch_bytes(&value)) {
                return Err(V2Error::epage(
                    "batch output exceeds its serialized budget",
                    r#"read smaller ranges, e.g. read(["a.ts:1-20"])"#,
                ));
            }
            Ok((value, ReadDisplay::Batch))
        }
    }
}

impl BatchState {
    fn to_json(&self) -> Value {
        json!({
            "selections": self.selections.iter().map(|s| json!({
                "path": s.path, "symbol": s.symbol, "startLine": s.start_line, "endLine": s.end_line,
            })).collect::<Vec<_>>(),
            "snapshot": self.snapshot,
            "index": self.index,
            "offset": self.offset,
            "revisions": self.revisions,
            "failed": self.failed,
        })
    }
    fn from_json(value: &Value) -> Option<BatchState> {
        let selections: Vec<Selection> = value["selections"]
            .as_array()?
            .iter()
            .map(|s| {
                Some(Selection {
                    path: s["path"].as_str()?.to_string(),
                    symbol: s["symbol"].as_str().map(String::from),
                    start_line: s["startLine"].as_u64(),
                    end_line: s["endLine"].as_u64(),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(BatchState {
            selections,
            snapshot: value["snapshot"].as_str()?.to_string(),
            index: value["index"].as_u64()? as usize,
            offset: value["offset"].as_u64()? as usize,
            revisions: value["revisions"]
                .as_object()?
                .iter()
                .map(|(path, revision)| Some((path.clone(), revision.as_str()?.to_string())))
                .collect::<Option<BTreeMap<_, _>>>()?,
            failed: value["failed"].as_u64()? as usize,
        })
    }
}
