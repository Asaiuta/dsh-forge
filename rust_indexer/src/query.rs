//! Bounded, in-process composition for protocol v2 query primitives.
//!
//! Intermediate values stay inside Rust. A query can run one primitive and
//! then filter, project, or limit its rows before returning a single compact
//! result to the host.

use crate::budget::{json_bytes, BatchBudget, V2Error, PAGE_BYTES};
use crate::v2::CursorStore;
use serde_json::{json, Map, Value};
pub(crate) mod transform;
pub(crate) mod traversal;

const MAX_STEPS: usize = 16;
pub(crate) const MAX_ROWS: usize = 20_000;
const MAX_STAGED_EDITS: usize = 256;
const MAX_STAGED_FILES: usize = 64;
const MAX_STEPS_PER_FILE: usize = 100;
const MAX_GIT_DIFF_ROWS: usize = 2_000;

fn dot_git_segment(segment: &str) -> bool {
    let name = segment
        .split(':')
        .next()
        .unwrap_or(segment)
        .trim_end_matches(['.', ' '])
        .to_ascii_lowercase();
    name == ".git"
        || name.strip_prefix("git~").is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn field<'a>(row: &'a Value, path: &str) -> Option<&'a Value> {
    row.get(path).or_else(||path.split('.').try_fold(row, |value, key| value.get(key)))
}

fn validate_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 256
        && path.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
}

fn missing_fields(rows: &[Value], missing: &[&str]) -> V2Error {
    let mut available = std::collections::BTreeSet::new();
    for row in rows.iter().filter_map(Value::as_object) {
        for key in row.keys().filter(|key| validate_path(key)) {
            available.insert(key.as_str());
            if available.len() >= 24 { break; }
        }
        if available.len() >= 24 { break; }
    }
    let names = missing.iter().take(4).copied().collect::<Vec<_>>().join(", ");
    let fields = available.into_iter().collect::<Vec<_>>().join(", ");
    V2Error::eparam(
        format!("fields absent from every input row: {names}"),
        format!("use fields present on this page ({fields}) or omit the transform to inspect rows"),
    )
}

pub(crate) fn project(rows: &[Value], fields: &Value) -> Result<Vec<Value>, V2Error> {
    let fields = fields.as_array().ok_or_else(|| {
        V2Error::eparam(
            "project.fields must be an array",
            r#"use search("TODO") | project(path, line, text)"#,
        )
    })?;
    if fields.is_empty() || fields.len() > 64 {
        return Err(V2Error::eparam(
            "project.fields must contain 1-64 paths",
            "narrow the projected fields",
        ));
    }
    let paths: Vec<&str> = fields
        .iter()
        .map(|value| {
            value
                .as_str()
                .filter(|path| validate_path(path))
                .ok_or_else(|| {
                    V2Error::eparam(
                        "project field paths must be nonempty dotted names",
                        "pass object field paths",
                    )
                })
        })
        .collect::<Result<_, _>>()?;
    if !rows.is_empty() {
        let missing: Vec<_> = paths.iter().copied()
            .filter(|key| !rows.iter().any(|row| field(row, key).is_some())).collect();
        if !missing.is_empty() {
            return Err(missing_fields(rows, &missing));
        }
    }
    Ok(rows
        .iter()
        .map(|row| {
            let mut out = Map::new();
            for path in &paths {
                if let Some(value) = field(row, path) {
                    out.insert((*path).to_string(), value.clone());
                }
            }
            Value::Object(out)
        })
        .collect())
}

pub(crate) fn filter(rows: Vec<Value>, spec: &Value) -> Result<Vec<Value>, V2Error> {
    let path = spec
        .get("field")
        .and_then(Value::as_str)
        .filter(|path| validate_path(path))
        .ok_or_else(|| {
            V2Error::eparam(
                "filter.field must be a dotted field path",
                "pass a field present in the current rows",
            )
        })?;
    let op = spec.get("op").and_then(Value::as_str).unwrap_or("eq");
    let decoded;
    let expected = if let Some(raw) = spec.get("valueJson") {
        if spec.get("value").is_some() {
            return Err(V2Error::eparam(
                "conflicting filter values",
                r#"use files() | filter(path == "a.ts")"#,
            ));
        }
        decoded = serde_json::from_str::<Value>(raw.as_str().unwrap_or("")).map_err(|_| {
            V2Error::eparam(
                "invalid filter valueJson",
                "use a JSON literal, such as 42, true or null",
            )
        })?;
        Some(&decoded)
    } else {
        spec.get("value")
    };
    if op != "exists" && expected.is_none() {
        return Err(V2Error::eparam(
            "filter.value is required for this operator",
            "pass a JSON value",
        ));
    }
    if !["eq", "ne", "contains", "prefix", "exists"].contains(&op) {
        return Err(V2Error::eparam(
            format!("unsupported filter operator: {op}"),
            r#"use ==, !=, ~=, ^= or exists, e.g. files() | filter(path ^= "src/")"#,
        ));
    }
    if op != "exists" && !rows.is_empty() && !rows.iter().any(|row| field(row, path).is_some()) {
        return Err(missing_fields(&rows, &[path]));
    }
    Ok(rows.into_iter().filter(|row| {
        let actual = field(row, path);
        match op {
            "exists" => actual.is_some(),
            "eq" => actual == expected,
            // A missing field is unknown to the projection and cannot prove
            // that the row is unequal to an expected value.
            "ne" => actual.is_some_and(|value| Some(value) != expected),
            "contains" => match actual {
                Some(Value::String(text)) => expected.and_then(Value::as_str).is_some_and(|needle| text.contains(needle)),
                Some(Value::Array(items)) => expected.is_some_and(|needle| items.iter().any(|item| item == needle)),
                _ => false,
            },
            "prefix" => matches!((actual.and_then(Value::as_str), expected.and_then(Value::as_str)), (Some(text), Some(prefix)) if text.starts_with(prefix)),
            _ => false,
        }
    }).collect())
}

fn rows_from(value: Value) -> Result<(Vec<Value>, bool), V2Error> {
    let complete = value.get("nextCursor").is_none()
        && value.get("complete").and_then(Value::as_bool) != Some(false)
        && value.get("successComplete").and_then(Value::as_bool) != Some(false)
        && value.get("truncated").and_then(Value::as_bool) != Some(true)
        && value.get("scanComplete").and_then(Value::as_bool) != Some(false)
        && value.get("pageComplete").and_then(Value::as_bool) != Some(false)
        && (value.get("complete").is_some()
            || value.get("scanComplete").is_some()
            || !value
                .get("notes")
                .and_then(Value::as_array)
                .is_some_and(|notes| {
                    notes.iter().any(|note| {
                        note.as_str().is_some_and(|text| {
                            text.contains("incomplete") || text.contains("parse errors")
                        })
                    })
                }));
    let mut value = value;
    let object = value.as_object_mut().ok_or_else(|| {
        V2Error::eparam(
            "query primitive returned a non-object",
            "compose search, read, or symbols results",
        )
    })?;
    let rows = if let Some(Value::Array(rows)) = object.remove("items") {
        rows
    } else if let Some(Value::Array(rows)) = object.remove("calls") {
        rows
    } else if let Some(Value::Array(rows)) = object.remove("hunks") {
        rows
    } else if let Some(Value::Array(files)) = object.remove("files") {
        files
            .into_iter()
            .map(|file| match file {
                Value::String(path) => json!({"path":path}),
                row => row,
            })
            .collect()
    } else if let Some(Value::Array(counts)) = object.remove("counts") {
        counts
            .into_iter()
            .map(|row| json!({"path":row.get("file"),"count":row.get("count")}))
            .collect()
    } else if object.get("outputMode").and_then(Value::as_str) == Some("summary") {
        vec![
            json!({"summary":true,"totalMatched":object.get("totalMatched"),"filesMatched":object.get("filesMatched"),"scanComplete":object.get("scanComplete")}),
        ]
    } else {
        return Err(V2Error::eparam(
            "query primitive did not return an item array",
            "use a row-producing search/read/symbols view",
        ));
    };
    // The underlying content-search primitive calls this field `file`, while
    // the ProjectForge Query row contract uses `path`. Keep the original field
    // for callers that need the primitive shape and add the common path key so
    // a following outline/read/unit step can fan out over search results.
    let rows: Vec<Value> = rows
        .into_iter()
        .map(|mut row| {
            if let Value::Object(fields) = &mut row {
                if !fields.contains_key("path") {
                    if let Some(file) = fields.get("file").and_then(Value::as_str) {
                        fields.insert("path".into(), json!(file));
                    }
                }
            }
            row
        })
        .collect();
    if rows.len() > MAX_ROWS {
        return Err(V2Error::epage(
            "query intermediate exceeds the row limit",
            "narrow the primitive query before composing it",
        ));
    }
    Ok((rows, complete))
}

/// Keep evidence metadata that cannot be represented by rows alone. In
/// particular, `slice`'s unknown/presence/source status and bounded scan
/// coverage must survive Query composition.
fn source_metadata(op: &str, value: &Value) -> Option<Value> {
    let mut metadata = Map::new();
    metadata.insert("op".into(), json!(op));
    for key in [
        "status",
        "coverage",
        "scanComplete",
        "skipReasons",
        "matchedObserved",
        "matchedTotal",
        "totalMatched",
        "filesMatched",
        "outputMode",
        "mode",
        "caseMode",
        "displayTruncated",
        "eof",
        "fileLines",
        "stats",
        "complete",
        "successComplete",
        "symbolChanges",
        "skipped",
        "view",
        "revision",
        "format",
        "sheet",
        "path",
        "failed",
        "nextCharOffset",
        "target",
        "semanticComplete",
        "truncated",
        "property",
        "entry",
        "snapshot",
        "total",
        "nextCursor",
        "nextOffset",
        "pageComplete",
        "symbol",
        "bridgeGroups",
        "bridgeFactsTruncated",
    ] {
        if let Some(item) = value.get(key) {
            metadata.insert(key.into(), item.clone());
        }
    }
    (metadata.len() > 1).then_some(Value::Object(metadata))
}

fn host_git_diff_rows(args: &Value, target: &str) -> Result<(Value, String), V2Error> {
    let object = args.as_object().ok_or_else(|| {
        V2Error::eparam(
            "q.diff args must be an object",
            "pass target and optional filters",
        )
    })?;
    // query_contract validates the arguments before any step runs. Recheck
    // workspace boundaries and filter the host snapshot here.
    let include_patch = args["includePatch"] == true;
    let mut exact = std::collections::BTreeSet::new();
    for value in args["paths"].as_array().into_iter().flatten() {
        let path = value.as_str().unwrap_or_default().trim().replace('\\', "/");
        if path.starts_with('/')
            || path.contains('\0')
            || path.as_bytes().get(1) == Some(&b':')
            || path.split('/').any(|part| part == ".." || dot_git_segment(part))
        {
            return Err(V2Error::eparam(
                "q.diff paths must stay inside the active workspace",
                "pass workspace-relative file paths",
            ));
        }
        let normalized = path
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .collect::<Vec<_>>()
            .join("/");
        if normalized.is_empty() || path.ends_with('/') {
            return Err(V2Error::eparam(
                "each entry in q.diff paths must name a file",
                "pass workspace-relative file paths",
            ));
        }
        exact.insert(normalized);
    }
    let max_files = match object.get("maxFiles") {
        None => 40,
        Some(value) => value
            .as_u64()
            .filter(|value| (1..=200).contains(value))
            .ok_or_else(|| {
                V2Error::eparam(
                    "q.diff maxFiles must be from 1 to 200",
                    "use a bounded file count",
                )
            })? as usize,
    };

    let host = object
        .get("_dshGitDiff")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            V2Error::eparam(
                "q.diff Git view requires the DSH host adapter",
                "use the mounted forge_query tool",
            )
        })?;
    if host.get("target").and_then(Value::as_str) != Some(target) {
        return Err(V2Error::eparam(
            "q.diff Git snapshot target did not match the query",
            "rerun the query through the mounted forge tool",
        ));
    }
    let host_complete = host
        .get("complete")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            V2Error::eparam(
                "q.diff Git snapshot completeness is missing",
                "rerun the query through the mounted forge tool",
            )
        })?;
    let mut notes = host
        .get("notes")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            V2Error::eparam(
                "q.diff Git snapshot notes are missing",
                "rerun the query through the mounted forge tool",
            )
        })?
        .iter()
        .map(|note| {
            note.as_str().map(str::to_string).ok_or_else(|| {
                V2Error::eparam(
                    "q.diff Git snapshot note is invalid",
                    "rerun the query through the mounted forge tool",
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let host_rows = host.get("items").and_then(Value::as_array).ok_or_else(|| {
        V2Error::eparam(
            "q.diff Git snapshot items are missing",
            "rerun the query through the mounted forge tool",
        )
    })?;
    if host_rows.len() > MAX_GIT_DIFF_ROWS {
        return Err(V2Error::epage(
            "q.diff Git snapshot exceeds its file cap",
            "narrow the selection with paths or glob and retry",
        ));
    }

    let mut patterns = Vec::new();
    if let Some(glob) = args["glob"].as_str() {
        for raw in glob
            .split(',')
            .map(str::trim)
            .filter(|pattern| !pattern.is_empty())
        {
            let (exclude, pattern) = raw
                .strip_prefix('!')
                .map_or((false, raw), |pattern| (true, pattern));
            let basename = !pattern.contains('/');
            let matcher = globset::GlobBuilder::new(pattern)
                .literal_separator(true)
                .case_insensitive(cfg!(windows))
                .build()
                .map_err(|error| {
                    V2Error::eparam(
                        format!("invalid q.diff glob: {error}"),
                        "fix the glob pattern",
                    )
                })?
                .compile_matcher();
            patterns.push((matcher, exclude, basename));
        }
    }
    let has_positive = patterns.iter().any(|(_, exclude, _)| !exclude);
    let mut rows = Vec::new();
    for row in host_rows {
        let Some(path) = row.get("path").and_then(Value::as_str) else {
            return Err(V2Error::eparam(
                "q.diff Git snapshot row has no path",
                "rerun the query through the mounted forge tool",
            ));
        };
        let path = path.replace('\\', "/");
        if path.is_empty()
            || path.starts_with('/')
            || path.as_bytes().get(1) == Some(&b':')
            || path
                .split('/')
                .any(|part| part == ".." || dot_git_segment(part))
        {
            return Err(V2Error::eparam(
                "q.diff Git snapshot contains an unsafe path",
                "rerun the query through the mounted forge tool",
            ));
        }
        if !exact.is_empty() && !exact.contains(&path) {
            continue;
        }
        if !patterns.is_empty() {
            let include = !has_positive
                || patterns.iter().any(|(matcher, exclude, basename)| {
                    !exclude
                        && matcher.is_match(if *basename {
                            path.rsplit('/').next().unwrap_or(&path)
                        } else {
                            &path
                        })
                });
            let excluded = patterns.iter().any(|(matcher, exclude, basename)| {
                *exclude
                    && matcher.is_match(if *basename {
                        path.rsplit('/').next().unwrap_or(&path)
                    } else {
                        &path
                    })
            });
            if !include || excluded {
                continue;
            }
        }
        rows.push(row.clone());
    }
    let truncated = rows.len() > max_files;
    rows.truncate(max_files);
    let mut complete = host_complete && !truncated;
    if truncated {
        notes.push(format!(
            "q.diff returned {max_files} files. Raise maxFiles or narrow the selection with paths or glob"
        ));
    }
    let (value, rendered) = loop {
        let count = rows.len();
        let value = json!({
            "target": target,
            "items": rows.clone(),
            "count": count,
            "complete": complete,
            "truncated": !complete,
            "notes": notes.clone(),
        });
        let rendered = serde_json::to_string(&value).map_err(|error| {
            V2Error::eio(
                format!("cannot render q.diff rows: {error}"),
                "narrow the query and retry",
            )
        })?;
        // Leave space for the outer Query source receipt and project ID.
        if rendered.len() <= PAGE_BYTES - 512 {
            break (value, rendered);
        }
        complete = false;
        // Keep file identities when a batch of patches outgrows the page.
        // A caller can request just the omitted patches in a smaller batch.
        if include_patch {
            if let Some(row) = rows.iter_mut().rev().find(|row| row.get("patch").is_some()) {
                if let Some(fields) = row.as_object_mut() {
                    fields.remove("patch");
                    fields.insert("patchOmitted".into(), json!(true));
                }
                let note = "q.diff exceeded the 32 KiB page. Retry patchOmitted paths in smaller groups.";
                if !notes.iter().any(|n| n == note) {
                    notes.push(note.into());
                }
                continue;
            }
        }
        if rows.pop().is_none() {
            return Err(V2Error::epage(
                "q.diff metadata exceeds the response budget",
                "remove notes or narrow the Git query",
            ));
        }
        let note = "q.diff rows were capped to the 32768-byte response budget";
        if !notes.iter().any(|n| n == note) {
            notes.push(note.into());
        }
    };
    Ok((value, rendered))
}

fn string_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn staged_file_rows(
    staged: &std::collections::BTreeMap<String, (Option<String>, Vec<Value>)>,
    root: &str,
) -> Vec<Value> {
    staged
        .iter()
        .map(|(path, (_, steps))| {
            let shown = std::path::Path::new(path)
                .strip_prefix(root)
                .map(|relative| relative.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| path.replace('\\', "/"));
            json!({"path":shown,"count":steps.len()})
        })
        .collect()
}

fn stage_row(
    staged: &mut std::collections::BTreeMap<String, (Option<String>, Vec<Value>)>,
    path: String,
    revision: Option<String>,
    step: Value,
) -> Result<(), V2Error> {
    let count = staged.values().map(|(_, steps)| steps.len()).sum::<usize>();
    if count >= MAX_STAGED_EDITS {
        return Err(V2Error::epage(
            format!("stageEdit exceeds the {MAX_STAGED_EDITS}-step limit"),
            "split the edit into smaller batches",
        ));
    }
    if !staged.contains_key(&path) && staged.len() >= MAX_STAGED_FILES {
        return Err(V2Error::epage(
            format!("stageEdit exceeds the {MAX_STAGED_FILES}-file edit-plan limit"),
            "narrow the selected nodes or split the edit into smaller batches",
        ));
    }
    let entry = staged
        .entry(path)
        .or_insert_with(|| (revision.clone(), Vec::new()));
    if entry.1.len() >= MAX_STEPS_PER_FILE {
        return Err(V2Error::epage(
            format!("stageEdit exceeds {MAX_STEPS_PER_FILE} steps for one file"),
            "split the edit into smaller batches",
        ));
    }
    if let (Some(current), Some(next)) = (&entry.0, &revision) {
        if current != next {
            return Err(V2Error::erev(
                "the same file was selected from different source revisions",
                "rerun the source query and stage edits against one revision",
            ));
        }
    } else if entry.0.is_none() {
        entry.0 = revision;
    }
    entry.1.push(step);
    Ok(())
}

pub(crate) mod adjacency;
mod bridges;
use bridges::bridge_groups;

fn source_request(
    op: &str,
    args: &Value,
    root: &str,
    root_session: Option<&Value>,
    cursors: &mut CursorStore,
) -> Result<(Value, String), V2Error> {
    let mut req = serde_json::Map::new();
    req.insert("root".into(), json!(root));
    // The public strict schema has a single selection shape. Only read
    // accepts ranges. Static primitives receive a list of path strings.
    let mut flattened;
    let args = if matches!(op, "unitCallers" | "slice") && args["files"].is_array() {
        let paths = args["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| {
                if let Some(path) = file.as_str() {
                    return Ok(json!(path));
                }
                if file.as_object().is_some_and(|obj| obj.len() == 1) && file["path"].is_string() {
                    return Ok(file["path"].clone());
                }
                Err(V2Error::eparam(
                    format!("q.{op} accepts only paths in files"),
                    r#"pass paths only, e.g. files=["a.ts","b.ts"]"#,
                ))
            })
            .collect::<Result<Vec<_>, _>>()?;
        flattened = args.clone();
        flattened["files"] = Value::Array(paths);
        &flattened
    } else {
        args
    };
    match op {
        "files" => {
            if let Some(path) = args.get("path") {
                req.insert("rel".into(), path.clone());
            }
            for key in ["limit", "cursor", "rel"] {
                if let Some(value) = args.get(key) {
                    req.insert(key.into(), value.clone());
                }
            }
            req.insert("method".into(), json!("search"));
            req.insert("what".into(), json!("path"));
            if let Some(glob) = string_arg(args, "glob") {
                req.insert(
                    "globs".into(),
                    json!(glob
                        .split(',')
                        .map(str::trim)
                        .filter(|part| !part.is_empty())
                        .collect::<Vec<_>>()),
                );
            }
            crate::search_v2::search(&Value::Object(req), cursors)
        }
        "search" => {
            req.insert("method".into(), json!("search"));
            let options = args.get("options").and_then(Value::as_object);
            let what = string_arg(args, "what").unwrap_or("content");
            req.insert("what".into(), json!(what));
            if let Some(path) = string_arg(args, "path") {
                req.insert("rel".into(), json!(path));
            }
            // Do not trim multiline literal data. The search engine normalizes
            // only line-oriented patterns after it has resolved multiline.
            let multiline = args
                .get("multiline")
                .or_else(|| options?.get("multiline"))
                .and_then(Value::as_bool)
                == Some(true);
            if let Some(pattern) = ["query", "pattern"]
                .iter()
                .filter_map(|key| args.get(*key)?.as_str())
                .find(|s| {
                    if multiline {
                        !s.is_empty()
                    } else {
                        !s.trim().is_empty()
                    }
                })
            {
                req.insert("pattern".into(), json!(pattern));
            }
            if let Some(patterns) = args.get("patterns") {
                req.insert("patterns".into(), patterns.clone());
            }
            if let Some(glob) = args
                .get("glob")
                .or_else(|| options.and_then(|o| o.get("glob")))
            {
                req.insert(
                    "globs".into(),
                    match glob {
                        Value::String(value) => json!(value
                            .split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()),
                        Value::Array(values) => Value::Array(values.clone()),
                        _ => {
                            return Err(V2Error::eparam(
                                "q.search glob must be a string or string array",
                                "pass one or more project-relative glob patterns",
                            ))
                        }
                    },
                );
            }
            for (direct, option, target) in [
                ("mode", "mode", "mode"),
                ("limit", "limit", "limit"),
                ("before", "before", "before"),
                ("after", "after", "after"),
                ("beforeContext", "before", "before"),
                ("afterContext", "after", "after"),
                ("outputMode", "outputMode", "outputMode"),
                ("multiline", "multiline", "multiline"),
                ("cursor", "cursor", "cursor"),
            ] {
                if let Some(value) = args
                    .get(direct)
                    .or_else(|| options.and_then(|o| o.get(option)))
                {
                    req.insert(target.into(), value.clone());
                }
            }
            crate::search_v2::query_search(&Value::Object(req), cursors, args["_grouped"]==true)
        }
        "read" => crate::query_read::read(args, root, cursors, BatchBudget::Composed),
        "outline" | "symbols" | "refs" => {
            for key in ["path", "cursor", "mode", "detail"] {
                if let Some(value) = args.get(key) {
                    req.insert(key.into(), value.clone());
                }
            }
            req.insert("method".into(), json!("symbols"));
            let view = match op {
                "outline" => "outline",
                "refs" => "references",
                _ => string_arg(args, "view").unwrap_or("definitions"),
            };
            if !["outline", "definitions", "references"].contains(&view) {
                return Err(V2Error::eparam(
                    "q.symbols view must be outline, definitions, or references",
                    "choose a symbols view",
                ));
            }
            req.insert("view".into(), json!(view));
            if op == "refs" || (op == "symbols" && view == "references") {
                let name=match (string_arg(args,"name"),string_arg(args,"target")) {
                    (Some(name),None)=>name,
                    (None,Some(target))=>{
                        let (file,name)=target.rsplit_once('#').filter(|(file,name)|!file.trim().is_empty() && !name.trim().is_empty())
                            .ok_or_else(||V2Error::eparam("invalid refs target","pass file#symbol"))?;
                        req.insert("targetFile".into(),json!(file));
                        name
                    }
                    _=>return Err(V2Error::eparam("q.refs needs one selector","pass name or target file#symbol")),
                };
                req.insert("symbol".into(),json!(name));
            } else if op == "symbols" && view != "outline" {
                if let Some(name) = string_arg(args, "name").or_else(|| string_arg(args, "query")) {
                    req.insert("symbol".into(), json!(name));
                }
            }
            crate::symbols_v2::symbols(&Value::Object(req), cursors)
        }
        "slice" | "unit" | "unitCallers" => crate::static_query::run(op, args, root),
        "history" => {
            for key in [
                "batch",
                "content", "since", "until", "todoId", "projectId", "node",
                "pathContains",
                "keyword",
                "actor",
                "kind",
                "limit",
                "teamId",
                "teamTaskId",
                "agentName",
                "parentAgentName",
            ] {
                if let Some(value) = args.get(key) {
                    req.insert(key.into(), value.clone());
                }
            }
            req.insert("method".into(), json!("history"));
            if let Some(session) = root_session {
                req.insert("rootSessionId".into(), session.clone());
            }
            crate::govern::history(&Value::Object(req), root)
        }
        "diff" => {
            let target = string_arg(args, "target").ok_or_else(|| {
                V2Error::eparam(
                    "q.diff requires a target",
                    "pass bN, worktree, staged, or head",
                )
            })?;
            if matches!(target, "worktree" | "staged" | "head") {
                return host_git_diff_rows(args, target);
            }
            let batch = if let Some((id, _)) = crate::govern::node_address(target) {
                req.insert("node".into(), json!(target));
                id
            } else {
                target.strip_prefix('b').unwrap_or(target).parse::<u64>().map_err(|_| {
                    V2Error::eparam("invalid q.diff target", "pass bN, bN:nI, worktree, staged, or head")
                })?
            };
            if batch == 0 {
                return Err(V2Error::eparam("q.diff batch must be positive", "pass bN"));
            }
            req.insert("method".into(), json!("history"));
            req.insert("batch".into(), json!(batch));
            if let Some(view) = args.get("view") {
                req.insert("view".into(),view.clone());
            }
            if let Some(session) = root_session {
                req.insert("rootSessionId".into(), session.clone());
            }
            let (mut detail, rendered) = crate::govern::history(&Value::Object(req), root)?;
            if let Some(symbols) = detail.get_mut("symbols").and_then(Value::as_array_mut) {
                let mut rows = std::mem::take(symbols);
                if let Some(lines) = detail.get_mut("hunks").and_then(Value::as_array_mut) {
                    rows.append(lines);
                }
                detail["items"] = Value::Array(rows);
            }
            Ok((detail, rendered))
        }
        "diagnostics" => crate::diagnostics::inspect(args,root),
        "graph" | "bridges" => {
            let issues = match string_arg(args, "view") {
                None | Some("pairs") => false,
                Some("issues") => true,
                _ => return Err(V2Error::eparam("unknown bridges view", "choose pairs or issues")),
            };
            let include_bridges = match args.get("includeBridges") {
                None => true,
                Some(Value::Bool(value)) => *value,
                _ => {
                    return Err(V2Error::eparam(
                        "q.graph includeBridges must be a boolean",
                        "use true or false",
                    ))
                }
            };
            let scan = adjacency::scan(args, root, include_bridges)?;
            let traced = &scan.files;
            if traced.is_empty() {
                let mut value = scan.metadata(false);
                value["items"] = json!([]);
                return Ok((value, String::new()));
            }
            let mut bridge_facts_truncated = scan.bridge_truncated;
            let mut bridge_groups = if issues {
                bridges::bridge_issues(traced, &mut bridge_facts_truncated, string_arg(args,"key"))
            } else if include_bridges {
                bridge_groups(traced, &mut bridge_facts_truncated)
            } else {
                Vec::new()
            };
            if op=="bridges" {
                let kind=match string_arg(args,"kind") {
                    Some("ipc")=>Some("ipc_channel_candidate"),Some("ffi")=>Some("ffi_symbol_candidate"),
                    Some("preload")=>Some("preload_api_candidate"),Some("global")=>Some("global_candidate"),
                    None=>None,_=>return Err(V2Error::eparam("unknown bridge kind", "choose ipc, preload, global or ffi")),
                };
                bridge_groups.retain(|row|kind.is_none_or(|k|row["kind"]==k) && string_arg(args,"key").is_none_or(|k|row["key"]==k));
                let complete=scan.complete && !bridge_facts_truncated;
                return Ok((json!({"items":bridge_groups,"scanComplete":complete,"semanticComplete":false,
                    "bridgeFactsTruncated":bridge_facts_truncated,"stats":{"scanned":traced.len(),"walkErrors":scan.walk_errors}}),String::new()));
            }
            // Graph metadata survives projection. Keep it separately bounded so
            // a large bridge list cannot defeat a narrow path projection.
            let mut bytes=0;
            bridge_groups.retain(|group| {
                bytes+=json_bytes(group)+1;
                if bytes>8192 {bridge_facts_truncated=true;return false;} true
            });
            let mut rows = adjacency::rows(root, traced);
            if let Some(glob) = string_arg(args, "glob") {
                let patterns: Vec<&str> = glob
                    .split(',')
                    .map(str::trim)
                    .filter(|pattern| !pattern.is_empty())
                    .collect();
                let compiled: Vec<_> = patterns
                    .iter()
                    .map(|pattern| {
                        globset::Glob::new(pattern.strip_prefix('!').unwrap_or(pattern))
                            .map(|glob| glob.compile_matcher())
                            .map_err(|error| {
                                V2Error::eparam(
                                    format!("invalid q.graph glob: {error}"),
                                    "fix the glob pattern",
                                )
                            })
                    })
                    .collect::<Result<_, _>>()?;
                rows.retain(|row| {
                    let path = row.get("path").and_then(Value::as_str).unwrap_or("");
                    let positive = patterns
                        .iter()
                        .enumerate()
                        .filter(|(_, pattern)| !pattern.starts_with('!'))
                        .collect::<Vec<_>>();
                    let include = positive.is_empty()
                        || positive
                            .iter()
                            .any(|(index, _)| compiled[*index].is_match(path));
                    include
                        && !patterns.iter().enumerate().any(|(index, pattern)| {
                            pattern.starts_with('!') && compiled[index].is_match(path)
                        })
                });
            }
            let mut value = scan.metadata(bridge_facts_truncated);
            value["items"] = Value::Array(rows);
            value["bridgeGroups"] = Value::Array(bridge_groups);
            Ok((value, String::new()))
        }
        _ => Err(V2Error::eparam(
            format!("unsupported ProjectForge primitive: {op}"),
            "use files/search/read/outline/symbols/refs/graph/history/diff/slice/unit/unitCallers",
        )),
    }
}

fn plan_key(req: &Value) -> String {
    format!(
        "query-edit:{}",
        json!([req["root"], req["actor"], req["dsh"]])
    )
}

pub fn commit(req: &Value, cursors: &mut CursorStore) -> Result<(Value, String), V2Error> {
    let id = string_arg(req, "plan")
        .ok_or_else(|| V2Error::eparam("query plan is required", "rerun the query"))?;
    let plan = cursors.take(id, &plan_key(req))?;
    if plan["files"]
        .as_array()
        .is_none_or(|files| files.is_empty())
        || plan["method"] != "edit"
    {
        return Err(V2Error::eparam(
            "invalid query edit plan",
            "rerun the query",
        ));
    }
    let root = req["root"].as_str().unwrap_or("");
    let project_id=crate::project::project_id(root)?;
    let (mut receipt, _) = crate::edit_tool::edit(&plan, root)?;
    let ok = receipt["status"] == "ok";
    if ok {
        receipt.as_object_mut().unwrap().remove("reports");
    }
    let mut result = json!({"projectId":project_id,"items":[],"count":1,"complete":ok,"notes":[],"sources":[{"op":"stageEdit","direct":true}]});
    result["items"] = Value::Array(vec![receipt]);
    if json_bytes(&result) > PAGE_BYTES {
        let item = &mut result["items"][0];
        item.as_object_mut().unwrap().retain(|key, _| {
            matches!(
                key.as_str(),
                "batch" | "status" | "written" | "applied" | "skipped" | "ticket" | "reason"
            )
        });
        result["complete"] = json!(false);
        result["notes"] =
            json!(["receipt clipped; inspect the recorded batch or refine ambiguous targets"]);
    }
    let rendered = result.to_string();
    Ok((result, rendered))
}

/// Execute a bounded query pipeline. Primitive responses are converted to rows
/// immediately, so their rendered strings and unused metadata are discarded.
pub fn query(req: &Value, cursors: &mut CursorStore) -> Result<(Value, String), V2Error> {
    let steps = req
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| V2Error::eparam("query.steps must be an array", "pass a query pipeline"))?;
    if steps.is_empty() || steps.len() > MAX_STEPS {
        return Err(V2Error::eparam(
            format!("query needs 1-{MAX_STEPS} steps"),
            "shorten the pipeline",
        ));
    }
    crate::query_contract::validate(steps)?;
    let root_arg=string_arg(req,"root").ok_or_else(||V2Error::eparam("query root is required","pass the active workspace root"))?;
    let run = |store: &mut CursorStore| {
        crate::ledger::with_consistent_read(&crate::ledger::store_for(root_arg), || {
            execute_query(req, steps, root_arg, store)
        })
    };
    if steps.iter().any(|step| step["op"] == "stageEdit") {
        run(cursors)
    } else {
        cursors.read_page(run)
    }
}

fn execute_query(
    req: &Value,
    steps: &[Value],
    root_arg: &str,
    cursors: &mut CursorStore,
) -> Result<(Value, String), V2Error> {
    let project_id=crate::project::project_id(root_arg)?;
    let mut rows: Vec<Value> = Vec::new();
    let mut notes: Vec<Value> = Vec::new();
    let mut sources: Vec<Value> = Vec::new();
    let mut staged_files: std::collections::BTreeMap<String, (Option<String>, Vec<Value>)> =
        std::collections::BTreeMap::new();
    let direct = req.get("reason").is_some();
    if direct
        && (string_arg(req, "reason").is_none() || !steps.iter().any(|s| s["op"] == "stageEdit"))
    {
        return Err(V2Error::eparam(
            "reason requires a nonempty string and a stageEdit step",
            "omit reason for read-only queries or capsule review",
        ));
    }
    // Single-step reads, including batches, keep the native renderer. A read
    // feeding transforms shares the smaller composed result budget.
    if steps.len() == 1 && steps[0]["op"] == "read" {
        let root = string_arg(req, "root").ok_or_else(|| {
            V2Error::eparam("query root is required", "pass the active workspace root")
        })?;
        let (mut value, rendered) = crate::query_read::read(
            &steps[0]["args"], root, cursors, BatchBudget::Standalone,
        )?;
        let count = value["items"].as_array().map_or(0, Vec::len);
        let meta = source_metadata("read", &value).unwrap_or_else(|| json!({"op":"read"}));
        value["sources"] = json!([meta]);
        value["count"] = json!(count);
        value["projectId"]=json!(project_id);
        if value.get("notes").is_none() {
            value["notes"] = json!([]);
        }
        return Ok((value, rendered));
    }
    let mut node_source = false;
    let mut node_deep = false;
    let mut node_mode = None;
    let mut started = false;
    let mut complete = true;
    let mut reduced_search = false;
    for (index, step) in steps.iter().enumerate() {
        let op = step.get("op").and_then(Value::as_str).unwrap_or("");
        if index==1 && reduced_search {continue;}
        match op {
            op if traversal::supports(op) => {
                let (items,meta,ok) = if started {
                    // Piped rows may have been filtered or projected.
                    traversal::walk(step,root_arg,&rows)?
                } else {
                    let scan = adjacency::scan(&step["args"],root_arg,false)?;
                    if let Some(meta)=source_metadata("graph",&scan.metadata(false)) {sources.push(meta);}
                    complete &= scan.complete;
                    adjacency::walk(step,root_arg,&scan.files)?
                };
                rows=items;
                complete &= ok;
                sources.push(meta);
                started=true;
                node_source=false;
            }
            "join" => {
                let lookup=&step["args"]["source"];
                let right_op=lookup["op"].as_str().unwrap();
                let (value,_)=source_request(right_op,&lookup["args"],root_arg,None,cursors)?;
                if let Some(source_notes)=value["notes"].as_array(){notes.extend(source_notes.iter().cloned());}
                let mut meta=source_metadata(right_op,&value).unwrap_or_else(||json!({"op":right_op}));
                meta["joinRight"]=json!(true);
                sources.push(meta);
                let (right,ok)=rows_from(value)?;
                complete &= ok;
                rows=transform::join(rows,right,&step["args"])?;
                node_source=false;
            }
            op if transform::supports(op) => {
                rows=transform::reduce(rows,step)?;
                node_source=false;
            }
            "files" | "search" | "read" | "outline" | "symbols" | "refs" | "graph" | "bridges" | "diagnostics" | "history" | "diff" | "slice" | "unit" | "unitCallers" => {
                let empty_args = serde_json::Map::new();
                let args = match step.get("args") {
                    None | Some(Value::Null) => &empty_args,
                    Some(Value::Object(args)) => args,
                    _ => return Err(V2Error::eparam(format!("steps[{index}].args must be an object"), "pass arguments for the selected primitive")),
                };
                let root = req.get("root").and_then(Value::as_str).unwrap_or("");
                if root.is_empty() {
                    return Err(V2Error::eparam("query root is required", "pass the active workspace root"));
                }
                node_source = matches!(op, "unit" | "unitCallers");
                node_deep = args.get("deep").and_then(Value::as_bool)==Some(true);
                // Contract validation guarantees that every subsequent source
                // consumes the previous rows, even when the result is empty.
                if started {
                    let mut seen = std::collections::HashSet::new();
                    let mut paths: Vec<String> = rows.iter().filter_map(|row| row.get("path").and_then(Value::as_str)).filter(|path| seen.insert(*path)).take(201).map(str::to_owned).collect();
                    let fanout_truncated = paths.len() > 200;
                    paths.truncate(200);
                    if fanout_truncated { complete = false; notes.push(json!("per-file fanout stopped after 200 paths; narrow the source first")); }
                    let fanout_count = paths.len();
                    if fanout_count == 0 && !rows.is_empty() {
                        return Err(V2Error::eparam(
                            format!("steps[{index}] {op} needs path values from the preceding rows"),
                            r#"keep path in the projection, e.g. files("src/*.ts") | project(path) | read(limit=10)"#,
                        ));
                    }
                    let mut collected = Vec::new();
                    for path in paths {
                        let mut per_file = args.clone();
                        if op == "unit" { per_file.insert("target".into(), json!(path)); }
                        else { per_file.insert("path".into(), json!(path)); }
                        let (value, _) = source_request(op, &Value::Object(per_file), root, req.get("rootSessionId"), cursors)?;
                        if let Some(source_notes) = value.get("notes").and_then(Value::as_array) { notes.extend(source_notes.iter().cloned()); }
                        if value.get("nextCursor").is_some() || value.get("nextOffset").is_some() {
                            if let Some(mut metadata) = source_metadata(op, &value) {
                                metadata["path"] = json!(path);
                                sources.push(metadata);
                            }
                        }
                        let (mut file_rows, source_complete) = rows_from(value)?;
                        if op == "read" {
                            for row in &mut file_rows {
                                if let Some(object) = row.as_object_mut() {
                                    object.entry("path").or_insert_with(|| json!(path));
                                }
                            }
                        }
                        collected.append(&mut file_rows);
                        complete &= source_complete;
                        if collected.len() > MAX_ROWS { return Err(V2Error::epage("query fanout exceeds the row limit", "narrow files before outline/read")); }
                    }
                    let mut coverage = json!({"op":op,"fanout":true,"files":fanout_count});
                    if op == "read" && rows.iter().any(|row| row.get("line").is_some()) {
                        notes.push(json!(r#"read() inherits distinct paths only. Use search("needle", before=1, after=1) for context around matching lines."#));
                    }
                    if op == "unit" { coverage["semanticComplete"] = json!(false); }
                    sources.push(coverage);
                    rows = collected;
                } else {
                    let mut params=Value::Object(args.clone());
                    // Unpaged search reductions use scan totals, never the retained excerpts.
                    // An explicit cursor or limit intentionally reduces that page only.
                    if op=="search" && steps.len()>1 && params["what"].as_str().unwrap_or("content")=="content"
                        && ["outputMode","limit","cursor"].iter()
                            .all(|k|params.get(*k).is_none() && params["options"].get(*k).is_none()) {
                        if steps[1]["op"]=="count" {
                            params["outputMode"]=json!("summary"); reduced_search=true;
                        } else if steps[1]["op"]=="groupBy" && steps[1]["fields"]==json!(["path"]) {
                            params["outputMode"]=json!("count"); params["_grouped"]=json!(true); reduced_search=true;
                        }
                        if reduced_search {
                            // Counting does not render lines. Context must not switch
                            // a full-scan reduction to a count of the first page.
                            for key in ["before", "after", "beforeContext", "afterContext"] {
                                params.as_object_mut().unwrap().remove(key);
                                if let Some(options) = params.get_mut("options").and_then(Value::as_object_mut) {
                                    options.remove(key);
                                }
                            }
                        }
                    }
                    let (value, _) = source_request(op, &params, root, req.get("rootSessionId"), cursors)?;
                    if let Some(source_notes) = value.get("notes").and_then(Value::as_array) { notes.extend(source_notes.iter().cloned()); }
                    if let Some(mut metadata) = source_metadata(op, &value) {
                        if op == "read" && value.get("successComplete").is_some() {
                            metadata["deliveredIndexes"] = Value::Array(value["items"].as_array()
                                .into_iter().flatten().filter(|item|item.get("error").is_none())
                                .filter_map(|item|item.get("index").cloned()).collect());
                        }
                        sources.push(metadata);
                    }
                    let (source_rows, source_complete) = rows_from(value)?;
                    rows = source_rows;
                    if reduced_search && steps[1]["op"]=="count" {
                        rows=vec![json!({"count":rows[0]["totalMatched"]})];
                    }
                    complete &= source_complete;
                }
                started = true;
            }
            "filter" => {
                if !started {
                    return Err(V2Error::eparam(
                        "filter must follow a source primitive",
                        "move it after search, read, or symbols",
                    ));
                }
                rows = filter(rows, step.get("where").unwrap_or(&Value::Null))?;
            }
            "project" => {
                if !started {
                    return Err(V2Error::eparam(
                        "project must follow a source primitive",
                        "move it after search, read, or symbols",
                    ));
                }
                node_source = false;
                let projected = project(&rows, &step["fields"])?;
                if rows.iter().any(|row| row.get("context").is_some())
                    && !projected.iter().any(|row| row.get("context").is_some()) {
                    notes.push(json!("project removed the requested context. Omit project or use project(path, line, text, context) to keep it."));
                }
                rows = projected;
            }
            "limit" => {
                if !started {
                    return Err(V2Error::eparam(
                        "limit must follow a source primitive",
                        "move it after search, read, or symbols",
                    ));
                }
                let count = step
                    .get("count")
                    .and_then(Value::as_u64)
                    .filter(|count| *count <= MAX_ROWS as u64)
                    .ok_or_else(|| {
                        V2Error::eparam(
                            "limit.count must be an integer from 0 to 20000",
                            "use a bounded row count",
                        )
                    })? as usize;
                rows.truncate(count);
            }
            "stageEdit" => {
                let root = req.get("root").and_then(Value::as_str).unwrap_or("");
                if root.is_empty() {
                    return Err(V2Error::eparam("query root is required", "pass the active workspace root"));
                }
                let empty_args = serde_json::Map::new();
                let args = match step.get("args") {
                    None | Some(Value::Null) => &empty_args,
                    Some(Value::Object(args)) => args,
                    _ => return Err(V2Error::eparam(format!("steps[{index}].args must be an object"), "pass path and step for stageEdit")),
                };
                let use_nodes = !args.contains_key("path");
                if node_mode.replace(use_nodes).is_some_and(|mode| mode != use_nodes) {
                    return Err(V2Error::eparam("cannot mix node and text edits in one query", "use separate batches"));
                }
                if args.keys().any(|key| if use_nodes { !matches!(key.as_str(),"node"|"step") } else { !matches!(key.as_str(),"path"|"step"|"revision") }) { return Err(V2Error::eparam("unexpected stageEdit arguments","use path/step/revision or node/step")); }
                if !use_nodes && args.get("path").and_then(Value::as_str).is_none_or(|s|s.trim().is_empty()) {
                    return Err(V2Error::eparam("stageEdit path must be nonempty", "omit path for a node edit"));
                }
                if args.get("revision").is_some_and(|v|v.as_str().is_none_or(|r|r.len()!=64 || !r.bytes().all(|b|b.is_ascii_hexdigit()))) {
                    return Err(V2Error::eparam("invalid stageEdit revision", "pass the source SHA-256"));
                }
                let step = args
                    .get("step")
                    .ok_or_else(|| V2Error::eparam("stageEdit requires step", "pass one ProjectForge edit step"))?;
                if let Some(path) = args
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                {
                    let file = crate::static_query::canonical_file_for_query(std::path::Path::new(root), path)?;
                    let low_level = if let Some(object) = step.as_object() {
                        if object.keys().any(|key| key == "target" || key == "replace") {
                            if object.keys().any(|key| !matches!(key.as_str(), "target" | "replace" | "symbol" | "nearLine"))
                                || !object.contains_key("target")
                                || !object.contains_key("replace")
                                || object.get("target").and_then(Value::as_str).is_none_or(str::is_empty)
                                || object.get("replace").and_then(Value::as_str).is_none()
                            {
                                return Err(V2Error::eparam(
                                    "path stageEdit target form requires nonempty target and string replace",
                                    r#"use stageEdit("a.ts", target="old", replace="new"). An empty replacement deletes the target"#,
                                ));
                            }
                            let mut mapped = json!({"find":object["target"],"replaceWith":object["replace"]});
                            for key in ["symbol", "nearLine"] { if let Some(value) = object.get(key) { mapped[key] = value.clone(); } }
                            mapped
                        } else {
                            step.clone()
                        }
                    } else {
                        step.clone()
                    };
                    let object = low_level.as_object().ok_or_else(|| {
                        V2Error::eparam("path stageEdit step must be an edit object", "pass find/replaceWith or line fields")
                    })?;
                    if object.is_empty() || object.keys().any(|key| ![
                        "op", "start", "end", "after", "append", "find", "replaceWith", "text", "expect", "inline", "symbol", "nearLine", "drift", "beforeSymbol", "afterSymbol",
                    ].contains(&key.as_str())) {
                        return Err(V2Error::eparam(
                            "path stageEdit step must use the Rust text-edit fields",
                            "use find/replaceWith, start/end/text, or after/text",
                        ));
                    }
                    stage_row(&mut staged_files, file.to_string_lossy().into_owned(), args.get("revision").and_then(Value::as_str).map(str::to_string), low_level)?;
                } else {
                    if !node_source {
                        return Err(V2Error::eparam(
                            "node stageEdit must follow unit or unitCallers rows",
                            "query a definition or static caller before staging a node edit",
                        ));
                    }
                    if !complete {
                        return Err(V2Error::eambig(
                            "cannot stage node edits from an incomplete source scan",
                            "narrow or complete the source query, then inspect its candidates",
                        ));
                    }
                    let selector=args.get("node").map(|v|v.as_str().ok_or_else(||V2Error::eparam("node must be a selector string","omit node to edit the whole definition or call"))).transpose()?;
                    let mut grouped=std::collections::BTreeMap::<&str,Vec<&Value>>::new();
                    if rows.len()>MAX_STAGED_EDITS {return Err(V2Error::epage("too many selected nodes", "filter the query first"));}
                    for row in &rows {
                        let path=row["path"].as_str().ok_or_else(||V2Error::eparam("missing syntax row path","use original rows"))?;
                        grouped.entry(path).or_default().push(row);
                    }
                    for group in grouped.values() {
                        let (path,revision,edits)=crate::static_query::node_edits(group,step,std::path::Path::new(root),selector,node_deep)?;
                        for edit in edits {stage_row(&mut staged_files,path.clone(),Some(revision.clone()),edit)?;}
                    }
                }

                started = true;
            }
            "stagedEdits" => {
                node_source = false;
                let root = req.get("root").and_then(Value::as_str).unwrap_or("");
                rows = vec![json!({"count":staged_files.values().map(|(_, steps)| steps.len()).sum::<usize>(),
                    "files":staged_file_rows(&staged_files, root)})];
                started = true;
            }
            _ => {
                return Err(V2Error::eparam(
                    format!("unsupported query operation: {op}"),
                    "use files/search/read/outline/symbols/refs/graph/history/diff/slice/unit/unitCallers, filter, project, or limit",
                ))
            }
        }
        if rows.len() > MAX_ROWS {
            return Err(V2Error::epage(
                "query exceeds the row limit",
                "add a limit step or narrow the source",
            ));
        }
    }
    let mut staged_capsule: Option<String> = None;
    if node_mode.is_some() && !complete {
        return Err(V2Error::eambig(
            "cannot stage from an incomplete query",
            "narrow the scan before editing",
        ));
    }
    if node_mode.is_some() && staged_files.is_empty() {
        rows = vec![json!({"status":"skipped","written":false,"count":0,"files":[]})];
    }
    if !staged_files.is_empty() {
        let root = req.get("root").and_then(Value::as_str).unwrap_or("");
        let canonical_root = std::path::Path::new(root).canonicalize().map_err(|e| {
            V2Error::eio(
                format!("cannot resolve workspace: {e}"),
                "check the workspace path",
            )
        })?;
        let files = staged_file_rows(&staged_files, &canonical_root.to_string_lossy());
        let stage_count = staged_files
            .values()
            .map(|(_, steps)| steps.len())
            .sum::<usize>();
        let mut file_plans = Vec::with_capacity(staged_files.len());
        for (path, (revision, steps)) in staged_files {
            let rel = std::path::Path::new(&path)
                .strip_prefix(&canonical_root)
                .map_err(|_| V2Error::eparam("edit outside workspace", "use a project file"))?;
            let path = std::path::Path::new(root)
                .join(rel)
                .to_string_lossy()
                .into_owned();
            let revision = match revision {
                Some(rev) => rev,
                None => crate::read_v2::read_source(&path)?.1,
            };
            file_plans.push(json!({"path":path,"steps":steps,"revision":revision}));
        }
        let mut edit_request = json!({
            "method":"edit", "root":root, "actor":req["actor"].as_str().unwrap_or("unknown"), "dsh":req["dsh"]
        });
        edit_request["files"] = Value::Array(file_plans);
        if direct {
            // The host acquires DSH write locks between these RPCs. Never re-run
            // the query against a different set of files or persist a capsule.
            edit_request["reason"] = req["reason"].clone();
            let checks: Vec<_> = edit_request["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| json!({"path":f["path"],"sha256":f["revision"]}))
                .collect();
            let key = plan_key(req);
            let plan = cursors.put(key, edit_request)?;
            return Ok((json!({"plan":plan,"checks":checks}), String::new()));
        }
        if edit_request["dsh"].is_null() {
            edit_request.as_object_mut().unwrap().remove("dsh");
        }
        let (staged, _) = crate::edit_tool::edit(&edit_request, root)?;
        let mut source = json!({"op":"stageEdit","status":staged.get("status"),"staged":{"count":stage_count,"files":files}});
        if let Some(capsule_id) = staged.get("capsuleId").and_then(Value::as_str) {
            staged_capsule = Some(capsule_id.to_string());
            source["capsuleId"] = json!(capsule_id);
            if let Some(pinned) = staged.get("files") {
                source["revisions"] = pinned.clone();
            }
            if let Some(diff) = staged.get("diff") {
                source["preview"] = diff.clone();
            }
            rows = vec![
                json!({"status":"staged","written":false,"capsuleId":capsule_id,"count":stage_count,"files":files}),
            ];
            if let Some(stage_notes) = staged.get("notes").and_then(Value::as_array) {
                notes.extend(stage_notes.iter().cloned());
            }
        } else {
            complete = false;
            if let Some(diff) = staged.get("diff") {
                source["preview"] = diff.clone();
            }
            rows = vec![staged.clone()];
            notes.push(json!(
                "edit plan did not receive a complete preview capsule; no project file was modified"
            ));
        }
        sources.push(source);
    }
    let count = rows.len();
    let value = json!({ "projectId":project_id,"items": rows, "count": count, "complete": complete, "notes": notes, "sources": sources });
    let bytes = json_bytes(&value);
    if bytes > PAGE_BYTES {
        if let Some(capsule_id) = staged_capsule {
            crate::ledger::delete_ticket(&capsule_id);
        }
        let recover = if steps.iter().any(|step| step["op"] == "read") {
            r#"shrink the read itself, e.g. read("a.ts:1-20") or files("src/*.ts") | read(limit=2). A later limit(1) cannot shorten text inside a row"#
        } else {
            r#"project fewer fields or limit rows, e.g. outline("a.ts") | project(name, kind, startLine, endLine) | limit(20)"#
        };
        return Err(V2Error::epage(
            format!("composed result is {bytes} bytes, over the {PAGE_BYTES}-byte response budget"),
            recover,
        ));
    }
    // The model-facing renderer must include the actual selected rows. A
    // summary-only renderer makes a successful Query appear empty even though
    // the structured host value contains the records.
    let rendered = serde_json::to_string(&value).map_err(|error| {
        V2Error::eio(
            format!("cannot render composed query result: {error}"),
            "narrow the query and retry",
        )
    })?;
    Ok((value, rendered))
}

#[cfg(test)]
mod bridge_group_tests {
    use super::*;

    #[test]
    fn graph_bridge_groups_require_static_cross_file_evidence() {
        let files = vec![
            json!({"bridgeFacts":[
                {"factKind":"ipc","path":"main.ts","line":3,"channel":"save","side":"register","method":"handle","via":"literal"},
                {"factKind":"ffi","path":"main.ts","line":7,"name":"native_open","symbol":"open","lang":"rust","kind":"export"},
                {"factKind":"ipc","path":"main.ts","line":9,"channel":"dynamic","side":"register","method":"handle","via":"dynamic"}
            ]}),
            json!({"bridgeFacts":[
                {"factKind":"ipc","path":"renderer.ts","line":5,"channel":"save","side":"call","method":"invoke","via":"const"},
                {"factKind":"ffi","path":"native.rs","line":11,"name":"native_open","symbol":"open","lang":"rust","kind":"import"},
                {"factKind":"ipc","path":"other.ts","line":2,"channel":"dynamic","side":"call","method":"invoke","via":"dynamic"}
            ]}),
        ];
        let groups = bridge_groups(&files, &mut false);
        assert_eq!(groups.len(), 2, "{groups:?}");
        assert!(groups
            .iter()
            .any(|group| { group["kind"] == "ipc_channel_candidate" && group["key"] == "save" }));
        assert!(groups.iter().any(|group| {
            group["kind"] == "ffi_symbol_candidate" && group["key"] == "native_open"
        }));
        assert!(!groups.iter().any(|group| group["key"] == "dynamic"));
    }
}
