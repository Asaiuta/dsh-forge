//! Shared single-step and composed Query read selector. Keep access rooted,
//! including when a previously missing batch member appears on a later page.
use crate::{budget::V2Error, read_v2, v2::CursorStore};
use serde_json::{json, Map, Value};
use std::path::Path;

pub fn read(
    args: &Value,
    root: &str,
    cursors: &mut CursorStore,
    batch_budget: crate::budget::BatchBudget,
) -> Result<(Value, String), V2Error> {
    let base = Path::new(root).canonicalize()?;
    let mut req = Map::new();
    req.insert("method".into(), json!("read"));
    req.insert("root".into(), json!(base));
    for key in [
        "path",
        "symbol",
        "offset",
        "limit",
        "tail",
        "format",
        "sheet",
        "files",
        "cursor",
        "revision",
        "charOffset",
    ] {
        if let Some(value) = args.get(key) {
            req.insert(key.into(), value.clone());
        }
    }
    if ["target", "path", "files", "cursor"]
        .iter()
        .filter(|k| args.get(**k).is_some())
        .count()
        != 1
    {
        return Err(V2Error::eparam(
            "q.read requires exactly one of target, path, files or cursor",
            r#"use read(["a.ts:1-20","b.ts#render"]) or read("file:1-20")"#,
        ));
    }
    if args.get("target").is_some()
        && ["symbol", "tail", "offset", "limit"]
            .iter()
            .any(|key| args.get(*key).is_some())
    {
        return Err(V2Error::eparam(
            "q.read target already selects a range or symbol",
            "use path with offset/limit, tail or symbol",
        ));
    }
    if let Some(files) = args.get("files") {
        read_v2::selections_of(files)?;
    }
    if let Some(target) = args.get("target").and_then(Value::as_str).map(str::trim) {
        let full = base.join(target);
        if full.is_file() {
            req.insert("path".into(), json!(target));
        } else if let Some((file, symbol)) = target.rsplit_once('#') {
            req.insert("path".into(), json!(file));
            req.insert("symbol".into(), json!(symbol));
        } else if let Some((file, count)) = target.rsplit_once(":head:") {
            let count: u64 = count.parse().map_err(|_| {
                V2Error::eparam("q.read head count must be positive", "use file:head:N")
            })?;
            if count == 0 {
                return Err(V2Error::eparam(
                    "q.read head count must be positive",
                    "use file:head:N",
                ));
            }
            req.insert("path".into(), json!(file));
            req.insert("offset".into(), json!(1));
            req.insert("limit".into(), json!(count));
        } else if let Some((file, count)) = target.rsplit_once(":tail:") {
            let count: u64 = count.parse().map_err(|_| {
                V2Error::eparam("q.read tail count must be positive", "use file:tail:N")
            })?;
            if count == 0 {
                return Err(V2Error::eparam(
                    "q.read tail count must be positive",
                    "use file:tail:N",
                ));
            }
            req.insert("path".into(), json!(file));
            req.insert("tail".into(), json!(count));
        } else if let Some((file, suffix)) = target.rsplit_once(':') {
            if let Some((start, end)) = suffix
                .split_once('-')
                .filter(|(start, _)| start.bytes().all(|b| b.is_ascii_digit()))
            {
                let start: u64 = start
                    .parse()
                    .map_err(|_| V2Error::eparam("q.read line range is invalid", "use file:M-N"))?;
                let end: u64 = end
                    .parse()
                    .map_err(|_| V2Error::eparam("q.read line range is invalid", "use file:M-N"))?;
                if start == 0 || end < start {
                    return Err(V2Error::eparam(
                        "q.read line range must be positive and ordered",
                        "use file:M-N",
                    ));
                }
                req.insert("path".into(), json!(file));
                req.insert("offset".into(), json!(start));
                req.insert("limit".into(), json!(end - start + 1));
            } else if let Ok(line) = suffix.parse::<u64>() {
                if line == 0 {
                    return Err(V2Error::eparam(
                        "q.read line must be positive",
                        "use file:M",
                    ));
                }
                req.insert("path".into(), json!(file));
                req.insert("offset".into(), json!(line));
                req.insert("limit".into(), json!(1));
            } else {
                req.insert("path".into(), json!(target));
            }
        } else {
            req.insert("path".into(), json!(target));
        }
    }

    if let Some(raw) = req.get("path").and_then(Value::as_str) {
        let (path, inline) = read_v2::split_target(&base.join(raw.trim()).to_string_lossy());
        if let Some(symbol) = inline {
            if req.contains_key("symbol") {
                return Err(V2Error::eparam(
                    "duplicate symbol selector",
                    "use either path#Symbol or symbol",
                ));
            }
            req.insert("symbol".into(), json!(symbol));
        }
        if req
            .get("symbol")
            .and_then(Value::as_str)
            .is_some_and(|symbol| symbol.trim().is_empty())
        {
            return Err(V2Error::eparam("empty symbol selector", "use file#Symbol"));
        }
        let path = crate::static_query::canonical_file_for_query(&base, &path)?;
        req.insert("path".into(), json!(path));
    }
    if let Some(encoding) = args.get("encoding").filter(|e| *e != "auto") {
        req.insert("encoding".into(), encoding.clone());
    }
    if let Some(header) = args.get("headerMode") {
        match header.as_str() {
            Some("no-header") => {
                req.insert("header".into(), json!(false));
            }
            Some("first-row-header") => {}
            _ => {
                return Err(V2Error::eparam(
                    "unknown headerMode",
                    "use first-row-header or no-header",
                ))
            }
        }
    }
    crate::read_dispatch::read(&Value::Object(req), cursors, batch_budget)
}
