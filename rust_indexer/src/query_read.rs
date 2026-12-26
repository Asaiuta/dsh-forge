//! Shared single-step and composed Query read selector. Keep access rooted,
//! including when a previously missing batch member appears on a later page.
use crate::budget::{BatchBudget, V2Error};
use crate::compact_render::read::ReadDisplay;
use crate::dsl::{ReadSource, ReadSpec, ReadWindow};
use crate::read_dispatch::{self, ReadFormat};
use crate::read_v2::{self, ReadMode};
use crate::{paths::workspace_scope, revisions, v2::CursorStore};
use serde_json::{json, Value};
use std::path::Path;

pub fn read(
    spec: &ReadSpec,
    root: &str,
    rev_scope: &str,
    cursors: Option<&mut CursorStore>,
    batch_budget: BatchBudget,
    batch: &mut crate::semantic_index::QueryBatch,
    inherited: Option<&str>,
) -> Result<(Value, ReadDisplay), V2Error> {
    let base = Path::new(root).canonicalize()?;
    let base_str = base.to_string_lossy();
    let mode = match spec {
        ReadSpec::Cursor(cursor) => ReadMode::Many {
            files: Vec::new(),
            cursor: Some(cursor.clone()),
        },
        ReadSpec::Batch(files) => {
            let mut files = files.clone();
            for selection in &mut files {
                if let Some(symbol) = &selection.symbol {
                    let combined = format!("{}#{symbol}", selection.path);
                    if workspace_scope(&base, &combined).is_ok_and(|path| path.is_file()) {
                        selection.path = combined;
                        selection.symbol = None;
                    }
                }
            }
            ReadMode::Many {
                files,
                cursor: None,
            }
        }
        ReadSpec::Single { source, options } => {
            let mut window = options.window.clone();
            let raw = match source {
                ReadSource::Inherited => inherited.ok_or_else(|| {
                    V2Error::eparam("read needs a path", crate::dsl::op_example("read"))
                })?,
                ReadSource::Path(path) => path.trim(),
                ReadSource::Target(target) => resolve_target(&base, target.trim(), &mut window)?,
            };
            // Strip the range before testing for a literal '#' in the filename.
            let (file, inline) = read_v2::split_target(&base.join(raw.trim()).to_string_lossy());
            if let Some(symbol) = inline {
                if !matches!(
                    window,
                    ReadWindow::Lines {
                        offset: None,
                        limit: None
                    }
                ) {
                    return Err(V2Error::eparam(
                        "conflicting symbol selector",
                        "use either file#Symbol or a single window",
                    ));
                }
                if symbol.trim().is_empty() {
                    return Err(V2Error::eparam("empty symbol selector", "use file#Symbol"));
                }
                window = ReadWindow::Symbol(symbol.trim().to_owned());
            }
            let path = crate::static_query::canonical_file_for_query(&base, &file)?;
            let format = options.format.select(&path);
            if options.format == ReadFormat::Auto || window != options.window {
                options.validate_format(format, &window)?;
            }
            let path = path.to_string_lossy().into_owned();
            let (offset, limit, tail, symbol) = match window {
                ReadWindow::Lines { offset, limit } => (offset, limit, None, None),
                ReadWindow::Tail(n) => (None, None, Some(n), None),
                ReadWindow::Symbol(s) => (None, None, None, Some(s)),
            };
            if !matches!(format, ReadFormat::Text | ReadFormat::Hex) {
                let revision = options
                    .revision
                    .as_deref()
                    .map(|r| revisions::resolve(rev_scope, root, raw, r))
                    .transpose()?;
                if format == ReadFormat::Binary {
                    return read_dispatch::read_binary(
                        Path::new(&path),
                        &base_str,
                        offset.unwrap_or(1) as usize,
                        limit.map(|n| n as usize),
                        revision.as_deref(),
                    ).map(|(value, text)| (value, ReadDisplay::Formatted(text)));
                }
                // The existing document readers consume protocol fields, not DSL selectors.
                let mut req = json!({
                    "format": format,
                    "path": path, "root": base, "offset": offset, "limit": limit,
                    "sheet": options.sheet, "encoding": options.encoding,
                    "header": options.no_header.then_some(false), "revision": revision,
                    "charOffset": options.char_offset,
                });
                if let Some(fields) = req.as_object_mut() {
                    fields.retain(|_, value| !value.is_null());
                }
                return crate::documents_v2::read_document(&req)
                    .map(|(value, text)| (value, ReadDisplay::Formatted(text)));
            }
            let hex = format == ReadFormat::Hex;
            ReadMode::Single {
                path,
                offset,
                limit,
                symbol,
                tail,
                hex,
            }
        }
    };
    read_v2::execute(mode, Some(&base_str), cursors, batch_budget, batch)
}

fn resolve_target<'a>(
    base: &Path,
    target: &'a str,
    window: &mut ReadWindow,
) -> Result<&'a str, V2Error> {
    if base.join(target).is_file() {
        return Ok(target);
    }
    for tag in [":head:", ":tail:"] {
        if let Some((file, count)) = target.rsplit_once(tag) {
            let count = count
                .parse::<u64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| {
                    V2Error::eparam(
                        "q.read head/tail count must be positive",
                        "use file:head:N or file:tail:N",
                    )
                })?;
            *window = if tag == ":head:" {
                ReadWindow::Lines {
                    offset: Some(1),
                    limit: Some(count),
                }
            } else {
                ReadWindow::Tail(count)
            };
            return Ok(file);
        }
    }
    let Some((file, suffix)) = target.rsplit_once(':') else {
        return Ok(target);
    };
    let (start, end) = match suffix.split_once('-') {
        Some((start, end)) if start.bytes().all(|b| b.is_ascii_digit()) => {
            let invalid = |_| V2Error::eparam("q.read line range is invalid", "use file:M-N");
            (
                start.parse::<u64>().map_err(invalid)?,
                end.parse::<u64>().map_err(invalid)?,
            )
        }
        _ => match suffix.parse::<u64>() {
            Ok(n) => (n, n),
            Err(_) => return Ok(target),
        },
    };
    if start == 0 || end < start {
        return Err(V2Error::eparam(
            "q.read line range must be positive and ordered",
            "use file:M-N",
        ));
    }
    *window = ReadWindow::Lines {
        offset: Some(start),
        limit: Some(end - start + 1),
    };
    Ok(file)
}
