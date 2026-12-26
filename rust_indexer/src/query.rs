//! Pure read-only, strongly typed execution engine for `forge_query({ q })`.
//!
//! Parses DSL once via `crate::dsl::parse_query`, validates everything before
//! touching disk, runs bounded in-process pipelines, and emits compact
//! model-facing text via `crate::compact_render`.

use crate::budget::{json_bytes, BatchBudget, V2Error, PAGE_BYTES};
use crate::compact_render;
use crate::dsl::{
    valid_git_path, BatchTarget, DiffSpec, FilterOp, FilterSpec, GitDiffSpec, GitScope, QueryStep,
    node_source, with_example, NodeSource, MAX_BATCH_TARGETS,
};
use crate::govern::dependencies::BridgeFilter;
use crate::paths::provider_path;
use crate::revisions::is_sha256;
use crate::search_v2::{self, SearchReduction, SearchSpec};
use crate::symbols_v2::{query_symbols, SymbolSpec, SymbolView};
use crate::semantic_index::QueryBatch;
use crate::v2::CursorStore;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

pub(crate) mod adjacency;
mod bridges;
pub(crate) mod transform;
pub(crate) mod traversal;

use bridges::bridge_groups;

pub(crate) const MAX_ROWS: usize = 20_000;
const MAX_GIT_DIFF_ROWS: usize = 2_000;
const MAX_GIT_PATCH_BYTES: usize = 12 * 1024;

pub(crate) fn field<'a>(row: &'a Value, path: &str) -> Option<&'a Value> {
    row.get(path)
        .or_else(|| path.split('.').try_fold(row, |value, key| value.get(key)))
}

pub(crate) fn missing_fields(rows: &[Value], missing: &[&str]) -> V2Error {
    let mut available = std::collections::BTreeSet::new();
    for row in rows.iter().filter_map(Value::as_object) {
        for key in row.keys().filter(|key| crate::dsl::validate_field_path(key)) {
            available.insert(key.as_str());
            if available.len() >= 24 {
                break;
            }
        }
        if available.len() >= 24 {
            break;
        }
    }
    let names = missing
        .iter()
        .take(4)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    let fields = available.into_iter().collect::<Vec<_>>().join(", ");
    V2Error::eparam(
        format!("fields absent from every input row: {names}"),
        format!("use fields present on this page ({fields}) or omit the transform to inspect rows"),
    )
}

pub(crate) fn project_fields(rows: &[Value], fields: &[String]) -> Result<Vec<Value>, V2Error> {
    if !rows.is_empty() {
        let missing: Vec<&str> = fields
            .iter()
            .map(String::as_str)
            .filter(|key| !rows.iter().any(|row| field(row, key).is_some()))
            .collect();
        if !missing.is_empty() {
            return Err(missing_fields(rows, &missing));
        }
    }
    Ok(rows
        .iter()
        .map(|row| {
            let mut out = Map::new();
            for path in fields {
                if let Some(value) = field(row, path) {
                    out.insert(path.clone(), value.clone());
                }
            }
            Value::Object(out)
        })
        .collect())
}

pub(crate) fn filter_rows(rows: Vec<Value>, spec: &FilterSpec) -> Result<Vec<Value>, V2Error> {
    let path = spec.field.as_str();
    if spec.op != FilterOp::Exists
        && !rows.is_empty()
        && !rows.iter().any(|row| field(row, path).is_some())
    {
        return Err(missing_fields(&rows, &[path]));
    }
    let expected = spec.value.as_ref();
    Ok(rows
        .into_iter()
        .filter(|row| {
            let actual = field(row, path);
            match spec.op {
                FilterOp::Exists => actual.is_some(),
                FilterOp::Eq => actual == expected,
                FilterOp::Ne => actual.is_some_and(|value| Some(value) != expected),
                FilterOp::Contains => match actual {
                    Some(Value::String(text)) => expected
                        .and_then(Value::as_str)
                        .is_some_and(|needle| text.contains(needle)),
                    Some(Value::Array(items)) => {
                        expected.is_some_and(|needle| items.iter().any(|item| item == needle))
                    }
                    _ => false,
                },
                FilterOp::Prefix => matches!(
                    (actual.and_then(Value::as_str), expected.and_then(Value::as_str)),
                    (Some(text), Some(prefix)) if text.starts_with(prefix)
                ),
            }
        })
        .collect())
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
                Value::String(path) => json!({"path": path}),
                row => row,
            })
            .collect()
    } else if let Some(Value::Array(counts)) = object.remove("counts") {
        counts
            .into_iter()
            .map(|row| json!({"path": row.get("file"), "count": row.get("count")}))
            .collect()
    } else if object.get("outputMode").and_then(Value::as_str) == Some("summary") {
        vec![json!({
            "summary": true,
            "totalMatched": object.get("totalMatched"),
            "filesMatched": object.get("filesMatched"),
            "scanComplete": object.get("scanComplete")
        })]
    } else if object.get("action").and_then(Value::as_str) == Some("stat") {
        vec![Value::Object(std::mem::take(object))]
    } else {
        return Err(V2Error::eparam(
            "query primitive did not return an item array",
            "use a row-producing search/read/symbols view",
        ));
    };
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

fn string_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn host_git_diff_rows(
    spec: &GitDiffSpec,
    snapshot: &Value,
) -> Result<(Value, String), V2Error> {
    let target = spec.target.as_str();
    let include_patch = spec.include_patch.unwrap_or(false);
    let max_files = spec.max_files.unwrap_or(40);

    let host = snapshot.as_object().ok_or_else(|| {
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

    let mut rows = Vec::new();
    let mut truncated = false;
    let mut patch_truncated = false;
    for row in host_rows {
        let Some(path) = row.get("path").and_then(Value::as_str) else {
            return Err(V2Error::eparam(
                "q.diff Git snapshot row has no path",
                "rerun the query through the mounted forge tool",
            ));
        };
        let path = crate::paths::forward(path);
        if !valid_git_path(&path)
            || row.get("origPath").is_some_and(|original| {
                original.as_str().is_none_or(|s| !valid_git_path(&crate::paths::forward(s)))
            })
        {
            return Err(V2Error::eparam(
                "q.diff Git snapshot contains an unsafe path",
                "rerun the query through the mounted forge tool",
            ));
        }
        if row.get("target").is_some_and(|value| value != target) {
            return Err(V2Error::eparam(
                "q.diff Git snapshot row target did not match the query",
                "rerun the query through the mounted forge tool",
            ));
        }
        if row.get("patch").is_some_and(|patch| {
            !include_patch || patch.as_str().is_none_or(|s| s.len() > MAX_GIT_PATCH_BYTES)
        }) {
            return Err(V2Error::eparam(
                "q.diff Git snapshot contains an unexpected or invalid patch",
                "request patches for exact paths only, up to 12 KiB per file",
            ));
        }
        match &spec.scope {
            GitScope::Paths(paths) if !paths.contains(&path) => continue,
            GitScope::Glob(globs) if !globs.keeps(&path) => continue,
            _ => {}
        }
        if include_patch && row.get("patch").is_none() {
            return Err(V2Error::eparam(
                "q.diff Git snapshot is missing a requested patch",
                "rerun the query through the mounted forge tool",
            ));
        }
        patch_truncated |= row.get("patchTruncated") == Some(&Value::Bool(true));
        if rows.len() == max_files {
            truncated = true;
            continue;
        }
        rows.push(row.clone());
    }
    let mut complete = host_complete && !truncated && !patch_truncated;
    if truncated {
        notes.push(format!(
            "q.diff returned {max_files} files. Raise maxFiles or narrow the selection with paths or glob"
        ));
    }
    let value = loop {
        let count = rows.len();
        let value = json!({
            "target": target,
            "items": rows.clone(),
            "count": count,
            "complete": complete,
            "truncated": !complete,
            "notes": notes.clone(),
        });
        let bytes = crate::budget::try_json_bytes(&value).map_err(|error| {
            V2Error::eio(
                format!("cannot render q.diff rows: {error}"),
                "narrow the query and retry",
            )
        })?;
        if bytes <= PAGE_BYTES - 512 {
            break value;
        }
        complete = false;
        if include_patch {
            if let Some(row) = rows.iter_mut().rev().find(|row| row.get("patch").is_some()) {
                if let Some(fields) = row.as_object_mut() {
                    fields.remove("patch");
                    fields.insert("patchOmitted".into(), json!(true));
                }
                let note =
                    "q.diff exceeded the 32 KiB page. Retry patchOmitted paths in smaller groups.";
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
    Ok((value, String::new()))
}

struct Sources<'a> {
    root: &'a str,
    rev_scope: &'a str,
    root_session: Option<&'a Value>,
    git_diffs: Option<&'a Map<String, Value>>,
    cursors: Option<&'a mut CursorStore>,
    batch: QueryBatch,
    notes: Vec<Value>,
    metadata: Vec<Value>,
    observed: BTreeMap<String, String>,
}

impl Sources<'_> {
    fn execute_one(
        &mut self,
        step: &QueryStep,
        path: Option<&str>,
        step_index: usize,
        reduction: Option<SearchReduction>,
    ) -> Result<(Value, String), V2Error> {
        let root = self.root;
        let cursors = self.cursors.as_deref_mut();
        let batch = &mut self.batch;
        let target = || {
            path.ok_or_else(|| {
                V2Error::eparam(
                    format!("{} requires a file", step.op_name()),
                    "pass an explicit target",
                )
            })
        };
        match step {
            QueryStep::Files {
                globs,
                dir,
                limit,
                cursor,
            } => search_v2::query_search(
                SearchSpec::paths(dir.clone(), globs.clone(), *limit, cursor.clone()),
                root,
                CursorStore::require(cursors)?,
                None,
            ),
            QueryStep::Search(spec) => search_v2::query_search(spec.clone(), root, CursorStore::require(cursors)?, reduction),
            QueryStep::Read(spec) => crate::query_read::read(
                spec,
                root,
                self.rev_scope,
                cursors,
                BatchBudget::Composed,
                batch,
                path,
            ).map(|(value, _)| (value, String::new())),
            QueryStep::Outline { cursor, detail, .. } => query_symbols(
                &SymbolSpec {
                    view: SymbolView::Outline {
                        path: target()?.to_owned(),
                        detail: *detail,
                    },
                    cursor: cursor.clone(),
                },
                root,
                CursorStore::require(cursors)?,
                batch,
            ),
            QueryStep::Symbols(spec) | QueryStep::Refs(spec) => query_symbols(spec, root, CursorStore::require(cursors)?, batch),
            QueryStep::Diagnostics { targets } => crate::diagnostics::inspect(
                targets
                    .paths()
                    .ok_or_else(|| V2Error::eparam("diagnostics needs files", "pass explicit paths"))?,
                root,
            ),
            QueryStep::Stat { .. } => crate::fileops::stat_for_query(target()?, root),
            QueryStep::Unit {
                targets,
                symbol,
                deep,
                snippet,
            } => {
                let path = target()?;
                // Upstream path values are literal filenames, never inline selectors.
                let (path, wanted) = if targets.is_inherited() {
                    (path, symbol.as_deref())
                } else {
                    path.split_once('#')
                        .map_or((path, symbol.as_deref()), |(file, name)| {
                            (file.trim(), Some(name.trim()))
                        })
                };
                crate::static_query::query_unit(path, wanted, *deep, *snippet, root, batch)
            }
            QueryStep::UnitCallers(spec) => crate::static_query::unit_callers(spec, root),
            QueryStep::Slice(spec) => crate::static_query::slice(spec, root),
            QueryStep::History(spec) => {
                crate::govern::query_history(spec, root, ledger_session(self.root_session)?)
            }
            QueryStep::Diff(DiffSpec::Git(spec)) => {
                let snapshot = self
                    .git_diffs
                    .and_then(|m| m.get(&step_index.to_string()))
                    .ok_or_else(|| {
                        V2Error::eparam(
                            "q.diff Git view requires the DSH host adapter",
                            "use the mounted forge_query tool",
                        )
                    })?;
                host_git_diff_rows(spec, snapshot)
            }
            QueryStep::Diff(DiffSpec::Ledger(spec)) => {
                let (mut detail, rendered) =
                    crate::govern::batch_diff(spec, root, ledger_session(self.root_session)?)?;
                if let Some(symbols) = detail.get_mut("symbols").and_then(Value::as_array_mut) {
                    let mut rows = std::mem::take(symbols);
                    if let Some(lines) = detail.get_mut("hunks").and_then(Value::as_array_mut) {
                        rows.append(lines);
                    }
                    detail["items"] = Value::Array(rows);
                }
                Ok((detail, rendered))
            }
            QueryStep::Bridges {
                scope,
                kind,
                key,
                issues,
            } => {
                let filter = BridgeFilter::new(kind.map(|k| k.as_str()), key.as_deref(), *issues);
                let scan = adjacency::scan(root, scope, Some(filter), batch)?;
                if scan.files.is_empty() {
                    let mut value = scan.metadata(false);
                    value["items"] = json!([]);
                    return Ok((value, String::new()));
                }
                let mut truncated = scan.bridge_truncated;
                let mut groups = if *issues {
                    bridges::bridge_issues(&scan.files, &mut truncated, key.as_deref())
                } else {
                    bridge_groups(&scan.files, &mut truncated)
                };
                groups.retain(|row| {
                    kind.is_none_or(|k| row["kind"] == k.candidate())
                        && key.as_deref().is_none_or(|k| row["key"] == k)
                });
                Ok((
                    json!({
                        "items": groups,
                        "scanComplete": scan.complete && !truncated,
                        "semanticComplete": false,
                        "bridgeFactsTruncated": truncated,
                        "stats": {"scanned": scan.files.len(), "walkErrors": scan.walk_errors}
                    }),
                    String::new(),
                ))
            }
            QueryStep::Graph {
                scope,
                globs,
                include_bridges,
            } => {
                let matchers = crate::search_v2::glob_filters(globs).map_err(|error| {
                    V2Error::eparam(
                        error.message,
                        format!("Example: {}", crate::dsl::op_example("graph")),
                    )
                })?;
                let filter = include_bridges.then(|| BridgeFilter::new(None, None, false));
                let scan = adjacency::scan(root, scope, filter, batch)?;
                let traced = &scan.files;
                if traced.is_empty() {
                    let mut value = scan.metadata(false);
                    value["items"] = json!([]);
                    return Ok((value, String::new()));
                }
                let mut bridge_facts_truncated = scan.bridge_truncated;
                let mut bridge_groups = if *include_bridges {
                    bridge_groups(traced, &mut bridge_facts_truncated)
                } else {
                    Vec::new()
                };
                let mut bytes = 0;
                bridge_groups.retain(|group| {
                    bytes += json_bytes(group) + 1;
                    if bytes > 8192 {
                        bridge_facts_truncated = true;
                        return false;
                    }
                    true
                });
                let mut rows = adjacency::rows(root, traced);
                // Filter after building reverse edges, not before tracing the scan scope.
                if !matchers.is_empty() {
                    rows.retain(|row| {
                        let path = row.get("path").and_then(Value::as_str).unwrap_or("");
                        crate::search_v2::glob_keeps(&matchers, path, Path::new(path))
                    });
                }
                let mut value = scan.metadata(bridge_facts_truncated);
                value["items"] = Value::Array(rows);
                value["bridgeGroups"] = Value::Array(bridge_groups);
                Ok((value, String::new()))
            }
            _ => Err(V2Error::eparam(
                format!("unsupported source primitive: {}", step.op_name()),
                "use a supported query source primitive",
            )),
        }
    }
}

/// Output of running a parsed read-only query pipeline, reused by both
/// `forge_query` and `forge_ops rewrite(from=...)`.
pub(crate) struct PipelineOutput {
    pub rows: Vec<Value>,
    pub notes: Vec<Value>,
    pub sources: Vec<Value>,
    pub complete: bool,
    pub node_source: Option<NodeSource>,
    pub observed_files: BTreeMap<String, String>,
}

fn record_observed(observed: &mut BTreeMap<String, String>, root: &str, rows: &[Value]) {
    for row in rows {
        if row.get("error").is_some() {
            continue;
        }
        let (Some(p), Some(r)) = (
            row.get("path").and_then(Value::as_str),
            row.get("revision").and_then(Value::as_str),
        ) else {
            continue;
        };
        if is_sha256(r) || r == "absent" {
            observed.insert(provider_path(root, p), r.to_ascii_lowercase());
        }
    }
}

impl Sources<'_> {
    /// Explicit paths, inherited paths and join lookups share delivery. An
    /// explicit read batch stays one call with its own budget and cursor.
    fn run(
        &mut self,
        step: &QueryStep,
        index: usize,
        input: &[Value],
        join_right: bool,
        reduction: Option<SearchReduction>,
    ) -> Result<(Vec<Value>, bool), V2Error> {
        let op = step.op_name();
        let mut complete = true;
        let mut collected = Vec::new();
        let targets = step.fanout_targets();
        let fanout = matches!(targets, Some(BatchTarget::Many(_) | BatchTarget::Inherited));
        let many: Vec<_>;
        let paths: &[Option<&str>] = match targets {
            None => &[None],
            Some(BatchTarget::Single(path)) => &[Some(path.as_str())],
            Some(BatchTarget::Many(paths)) => {
                many = paths.iter().map(|s| Some(s.as_str())).collect();
                &many
            }
            Some(BatchTarget::Inherited) => {
                let mut seen = HashSet::new();
                let mut paths = Vec::new();
                for path in input.iter().filter_map(|row| row.get("path")?.as_str()) {
                    if !seen.insert(path) {
                        continue;
                    }
                    if paths.len() == MAX_BATCH_TARGETS {
                        complete = false;
                        self.notes.push(json!(format!("per-file fanout stopped after {MAX_BATCH_TARGETS} paths; narrow the source first")));
                        break;
                    }
                    paths.push(Some(path));
                }
                if paths.is_empty() && !input.is_empty() {
                    return Err(V2Error::eparam(
                        format!("steps[{index}] {op} needs path values from the preceding rows"),
                        "keep path in the projection",
                    ));
                }
                if matches!(step, QueryStep::Read(_)) && input.iter().any(|row| row.get("line").is_some()) {
                    self.notes.push(json!(r#"read() inherits distinct paths only. Use search("needle", before=1, after=1) for context around matching lines."#));
                }
                many = paths;
                &many
            }
        };
        for &path in paths {
            let (value, _) = self.execute_one(step, path, index, reduction)?;
            if let Some(notes) = value.get("notes").and_then(Value::as_array) {
                self.notes.extend(notes.iter().cloned());
            }
            if !fanout || value.get("nextCursor").is_some() || value.get("nextOffset").is_some() {
                let mut meta = source_metadata(op, &value);
                if join_right {
                    meta.get_or_insert_with(|| json!({ "op": op }))["joinRight"] = json!(true);
                }
                if let Some(mut meta) = meta {
                    if fanout {
                        meta["path"] = json!(path);
                    }
                    if matches!(step, QueryStep::Read(_)) && value.get("successComplete").is_some() {
                        meta["deliveredIndexes"] = Value::Array(
                            value["items"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter(|item| item.get("error").is_none())
                                .filter_map(|item| item.get("index").cloned())
                                .collect(),
                        );
                    }
                    self.metadata.push(meta);
                }
            }
            let (mut rows, ok) = rows_from(value)?;
            complete &= ok;
            if fanout && matches!(step, QueryStep::Read(_)) {
                for row in &mut rows {
                    if let Some(fields) = row.as_object_mut() {
                        fields.entry("path").or_insert_with(|| json!(path));
                    }
                }
            }
            if matches!(step, QueryStep::Read(_) | QueryStep::Stat { .. }) {
                record_observed(&mut self.observed, self.root, &rows);
            }
            if collected.len() + rows.len() > MAX_ROWS {
                return Err(V2Error::epage(
                    "query fanout exceeds the row limit",
                    "narrow the source before fanout",
                ));
            }
            if collected.is_empty() {
                collected = rows;
            } else {
                collected.append(&mut rows);
            }
        }
        if fanout {
            let mut coverage = json!({ "op": op, "fanout": true, "files": paths.len() });
            if matches!(step, QueryStep::Unit { .. }) {
                coverage["semanticComplete"] = json!(false);
            }
            if join_right {
                coverage["joinRight"] = json!(true);
            }
            self.metadata.push(coverage);
        }
        Ok((collected, complete))
    }
}

pub(crate) fn run_pipeline(
    steps: &[QueryStep],
    root: &str,
    rev_scope: &str,
    root_session: Option<&Value>,
    git_diffs: Option<&Map<String, Value>>,
    cursors: Option<&mut CursorStore>,
) -> Result<PipelineOutput, V2Error> {
    let mut rows: Vec<Value> = Vec::new();
    let mut sources = Sources {
        root,
        rev_scope,
        root_session,
        git_diffs,
        cursors,
        batch: QueryBatch::default(),
        notes: Vec::new(),
        metadata: Vec::new(),
        observed: BTreeMap::new(),
    };
    let mut complete = true;
    let mut reduced_search = false;

    for (index, step) in steps.iter().enumerate() {
        if index == 1 && reduced_search {
            continue;
        }
        match step {
            QueryStep::Traversal {
                kind,
                from,
                to,
                max_depth,
                scope,
            } => {
                let (items, meta, ok) = if index != 0 {
                    traversal::walk(kind, from, to.as_deref(), *max_depth, root, &rows)
                        .map_err(|e| with_example(step.op_name(), e))?
                } else {
                    let scan = adjacency::scan(root, scope, None, &mut sources.batch)
                        .map_err(|e| with_example(step.op_name(), e))?;
                    if let Some(meta) = source_metadata("graph", &scan.metadata(false)) {
                        sources.metadata.push(meta);
                    }
                    complete &= scan.complete;
                    adjacency::walk(kind, from, to.as_deref(), *max_depth, root, &scan.files)
                        .map_err(|e| with_example(step.op_name(), e))?
                };
                rows = items;
                complete &= ok;
                sources.metadata.push(meta);
            }
            QueryStep::Join {
                source,
                on,
                right,
                kind,
            } => {
                let (right_rows, ok) = sources
                    .run(source, index, &[], true, None)
                    .map_err(|e| with_example(source.op_name(), e))?;
                complete &= ok;
                rows = transform::join(rows, right_rows, on, right.as_deref(), kind)
                    .map_err(|e| with_example(step.op_name(), e))?;
            }
            QueryStep::Filter(spec) => {
                rows = filter_rows(rows, spec).map_err(|e| with_example(step.op_name(), e))?;
            }
            QueryStep::Project(fields) => {
                let had_context = rows.iter().any(|row| row.get("context").is_some());
                let projected = project_fields(&rows, fields).map_err(|e| with_example(step.op_name(), e))?;
                if had_context && !projected.iter().any(|row| row.get("context").is_some()) {
                    sources.notes.push(json!("project removed the requested context. Omit project or use project(path, line, text, context) to keep it."));
                }
                rows = projected;
            }
            QueryStep::Limit(count) => {
                rows.truncate(*count);
            }
            QueryStep::Count
            | QueryStep::Distinct(_)
            | QueryStep::GroupBy(_)
            | QueryStep::SortBy { .. }
            | QueryStep::Top { .. }
            | QueryStep::Aggregate { .. } => {
                rows = transform::reduce(rows, step).map_err(|e| with_example(step.op_name(), e))?;
            }
            _ => {
                let reduction = match (step, steps.get(1)) {
                    (QueryStep::Search(spec), Some(QueryStep::Count)) if spec.can_reduce() => {
                        Some(SearchReduction::Count)
                    }
                    (QueryStep::Search(spec), Some(QueryStep::GroupBy(fields)))
                        if spec.can_reduce() && fields.as_slice() == ["path"] =>
                    {
                        Some(SearchReduction::GroupByPath)
                    }
                    _ => None,
                };
                reduced_search = reduction.is_some();
                let (items, ok) = sources
                    .run(step, index, &rows, false, reduction)
                    .map_err(|e| with_example(step.op_name(), e))?;
                rows = items;
                if reduction == Some(SearchReduction::Count) {
                    rows = vec![json!({ "count": rows[0]["totalMatched"] })];
                }
                complete &= ok;
            }
        }
        if rows.len() > MAX_ROWS {
            return Err(V2Error::epage(
                "query exceeds the row limit",
                "add a limit step or narrow the source",
            ));
        }
    }

    Ok(PipelineOutput {
        rows,
        notes: sources.notes,
        sources: sources.metadata,
        complete,
        node_source: node_source(steps),
        observed_files: sources.observed,
    })
}

/// Only this serialized request crosses the host boundary, not the compiled matchers.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct GitDiffRequest<'a> {
    step_index: usize,
    target: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    paths: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    glob: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_files: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include_patch: Option<bool>,
}

fn missing_git_diffs<'a>(
    steps: &'a [QueryStep],
    git_diffs: Option<&Map<String, Value>>,
) -> Vec<GitDiffRequest<'a>> {
    let mut needed = Vec::new();
    for (step_index, step) in steps.iter().enumerate() {
        let QueryStep::Diff(DiffSpec::Git(spec)) = step else { continue };
        if git_diffs.is_some_and(|m| m.contains_key(&step_index.to_string())) {
            continue;
        }
        let (paths, glob) = match &spec.scope {
            GitScope::All => (None, None),
            GitScope::Paths(paths) => (Some(paths.as_slice()), None),
            GitScope::Glob(patterns) => (None, Some(patterns.csv.as_str())),
        };
        needed.push(GitDiffRequest {
            step_index, target: spec.target.as_str(), paths, glob,
            max_files: spec.max_files, include_patch: spec.include_patch,
        });
    }
    needed
}

fn ledger_session(session: Option<&Value>) -> Result<&str, V2Error> {
    session.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| {
        V2Error::eparam(
            "an active DSH Agent session is required for ledger history and diff",
            "run inside an active DSH session",
        )
    })
}

/// Pure read-only `query` RPC entry point.
pub fn query(req: &Value, cursors: &CursorStore) -> Result<(Value, String), V2Error> {
    run_parsed(req, &parse(req)?, Some(cursors))
}

pub(crate) fn parse(req: &Value) -> Result<Vec<QueryStep>, V2Error> {
    let dsl = req
        .get("dsl")
        .or_else(|| req.get("q"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            V2Error::eparam(
                "query.dsl is required",
                format!("Example: {}", crate::dsl::op_example("")),
            )
        })?;
    crate::dsl::parse_query(dsl)
}

/// Even first pages can publish cursors. A symbol selector also opens a semantic snapshot.
pub(crate) fn is_light(steps: &[QueryStep]) -> bool {
    use crate::dsl::{ReadSource, ReadSpec, ReadWindow};
    use crate::read_dispatch::ReadFormat;
    match steps {
        [QueryStep::Stat { targets: BatchTarget::Single(_) }] => true,
        [QueryStep::Read(ReadSpec::Single {
            source: ReadSource::Target(path) | ReadSource::Path(path), options,
        })] => {
            !path.contains('#') && !matches!(options.window, ReadWindow::Symbol(_))
                && options.revision.is_none() && options.char_offset.is_none()
                && options.sheet.is_none() && options.encoding.is_none() && !options.no_header
                // Range suffixes are resolved against the workspace only during execution.
                && path.split(':').all(|part| options.format.select(Path::new(part.trim())) == ReadFormat::Text)
        }
        _ => false,
    }
}

pub(crate) fn run_parsed(
    req: &Value,
    steps: &[QueryStep],
    cursors: Option<&CursorStore>,
) -> Result<(Value, String), V2Error> {
    if let [QueryStep::BashOutput(slice)] = steps {
        return Ok((json!({ "needsBashOutput": slice }), String::new()));
    }
    let root_arg = string_arg(req, "root").ok_or_else(|| {
        V2Error::eparam("query root is required", "pass the active workspace root")
    })?;
    let rev_scope = req.get("revScope").and_then(Value::as_str).unwrap_or("");
    let git_diffs = req.get("gitDiffs").and_then(Value::as_object);

    // Fast handshake: if any Git diff step needs host git subprocess snapshots,
    // return the exact list without running any workspace scan yet.
    let needed = missing_git_diffs(steps, git_diffs);
    if !needed.is_empty() {
        return Ok((json!({ "needsGitDiff": needed }), String::new()));
    }
    if matches!(steps.first(), Some(QueryStep::History(_) | QueryStep::Diff(DiffSpec::Ledger(_)))) {
        ledger_session(req.get("rootSessionId")).map_err(|e| with_example(steps[0].op_name(), e))?;
    }

    let consistent = |store: Option<&mut CursorStore>| {
        crate::ledger::with_consistent_read(&crate::ledger::store_for(root_arg), || {
            execute_query(req, steps, root_arg, rev_scope, git_diffs, store)
        })
    };
    match cursors {
        Some(store) => store.read_page(|pending| consistent(Some(pending))),
        None if is_light(steps) => consistent(None),
        None => Err(V2Error::eio("unexpected query on light lane", "report an invalid query dispatch")),
    }
}

fn execute_query(
    req: &Value,
    steps: &[QueryStep],
    root_arg: &str,
    rev_scope: &str,
    git_diffs: Option<&Map<String, Value>>,
    cursors: Option<&mut CursorStore>,
) -> Result<(Value, String), V2Error> {
    let project_id = crate::project::project_id(root_arg)?;

    // Single-step standalone read preserves the full standalone byte budget and native reader.
    if steps.len() == 1 {
        if let QueryStep::Read(spec) = &steps[0] {
            let (mut value, display) = crate::query_read::read(
                spec, root_arg, rev_scope, cursors, BatchBudget::Standalone, &mut QueryBatch::default(), None,
            ).map_err(|e| with_example("read", e))?;
            let mut observed = BTreeMap::new();
            if let Some(items) = value.get("items").and_then(Value::as_array) {
                record_observed(&mut observed, root_arg, items);
            }
            let count = value["items"].as_array().map_or(0, Vec::len);
            let mut meta = source_metadata("read", &value).unwrap_or_else(|| json!({"op": "read"}));
            meta["directRead"] = json!(true);
            value["sources"] = json!([meta]);
            value["count"] = json!(count);
            value["projectId"] = json!(project_id);
            if value.get("notes").is_none() {
                value["notes"] = json!([]);
            }
            compact_render::attach_rev_handles(&mut value, rev_scope, root_arg);
            let rendered = display.query(&value);
            if !observed.is_empty() {
                let obs: Vec<Value> = observed
                    .into_iter()
                    .map(|(path, sha256)| json!({ "path": path, "sha256": sha256 }))
                    .collect();
                value["_observedFiles"] = Value::Array(obs);
            }
            return Ok((value, rendered));
        }
    }

    let out = run_pipeline(
        steps,
        root_arg,
        rev_scope,
        req.get("rootSessionId"),
        git_diffs,
        cursors,
    )?;

    let count = out.rows.len();
    // Move pipeline rows into the result; json! would reserialize each owned Value.
    let mut value = Value::Object(Map::from_iter([
        ("projectId".into(), Value::String(project_id)),
        ("items".into(), Value::Array(out.rows)),
        ("count".into(), Value::from(count)),
        ("complete".into(), Value::Bool(out.complete)),
        ("notes".into(), Value::Array(out.notes)),
        ("sources".into(), Value::Array(out.sources)),
    ]));
    let render_error = |error: serde_json::Error| {
        V2Error::eio(
            format!("cannot render composed query result: {error}"),
            "narrow the query and retry",
        )
    };
    let bytes = crate::budget::try_json_bytes(&value).map_err(render_error)?;
    if bytes > PAGE_BYTES {
        let recover = if steps.iter().any(|step| matches!(step, QueryStep::Read(_))) {
            r#"shrink the read itself, e.g. read("a.ts:1-20") or files("src/*.ts") | read(limit=2). A later limit(1) cannot shorten text inside a row"#
        } else {
            r#"project fewer fields or limit rows, e.g. outline("a.ts") | project(name, kind, startLine, endLine) | limit(20)"#
        };
        return Err(V2Error::epage(
            format!("composed result is {bytes} bytes, over the {PAGE_BYTES}-byte response budget"),
            recover,
        ));
    }
    // Budget the original page, but compare renderings against the page with handles.
    let original_len = if compact_render::attach_rev_handles(&mut value, rev_scope, root_arg) {
        crate::budget::try_json_bytes(&value).map_err(render_error)?
    } else {
        bytes
    };
    let rendered = compact_render::render_query_lazy(steps, &value, original_len, || {
        serde_json::to_string(&value).map_err(render_error)
    })?;
    if !out.observed_files.is_empty() {
        let obs: Vec<Value> = out
            .observed_files
            .into_iter()
            .map(|(path, sha256)| json!({ "path": path, "sha256": sha256 }))
            .collect();
        value["_observedFiles"] = Value::Array(obs);
    }
    Ok((value, rendered))
}

#[cfg(test)]
mod history_diff_tests {
    use super::*;

    #[test]
    fn history_and_diff_preflight_separates_host_snapshots_from_session_scope() {
        let mut cursors = CursorStore::default();
        for dsl in ["history()", "history(1)", "diff('b1:n0')"] {
            let request = json!({"root":"missing", "dsl":dsl, "rootSessionId":"  ", "gitDiffs":{"0":{}}});
            let err = query(&request, &mut cursors).unwrap_err();
            assert!(err.message.contains("active DSH Agent session"), "{dsl}: {}", err.message);
        }
        let dsl = r#"diff(target=" staged ",paths=["./b.ts","a.ts","b.ts"],includePatch=true,maxFiles=1) | count()"#;
        let request = json!({"root":"missing", "dsl":dsl, "gitDiffs":{"1":{}}});
        let (value, rendered) = query(&request, &mut cursors).unwrap();
        assert!(rendered.is_empty());
        assert_eq!(value, json!({"needsGitDiff":[{
            "stepIndex":0, "target":"staged", "paths":["b.ts","a.ts"], "includePatch":true, "maxFiles":1
        }]}));
        let steps = crate::dsl::parse_query(dsl).unwrap();
        let snapshots = json!({"0":{"target":"staged", "notes":[], "complete":true,
            "items":[{"path":"b.ts", "patch":"first"},{"path":"a.ts", "patch":"second"}]}});
        let out = run_pipeline(&steps, "missing", "", None, snapshots.as_object(), Some(&mut cursors)).unwrap();
        assert_eq!(out.rows, [json!({"count":1})]);
        assert!(!out.complete && out.node_source.is_none());
        assert_eq!(out.sources[0]["target"], "staged");
        assert_eq!(out.sources[0]["truncated"], true);
    }

    #[test]
    fn history_and_diff_recheck_git_snapshot_paths_patches_and_caps() {
        let steps = crate::dsl::parse_query("diff('head', glob=['*.{ts,js}', '!vendor/**'])").unwrap();
        let QueryStep::Diff(DiffSpec::Git(spec)) = &steps[0] else { panic!() };
        let snapshot = |items: Vec<Value>| json!({"target":"head","complete":true,"notes":[],"items":items});
        let items = ["vendor/a.ts", "src/vendor/a.ts", "src/b.js", "src/c.rs"]
            .map(|path| json!({"path":path}));
        let (value, _) = host_git_diff_rows(spec, &snapshot(items.to_vec())).unwrap();
        assert_eq!(value["items"], json!([items[1], items[2]]));
        for item in [
            json!({"path":"x.ts", "patch":"unsolicited"}), json!({"path":"../bad"}),
            json!({"path":"x.ts", "origPath":".git/config"}), json!({"path":"a\0b.ts"}),
            json!({"path":"x.ts", "target":"worktree"}),
        ] {
            assert_eq!(host_git_diff_rows(spec, &snapshot(vec![item])).unwrap_err().code, "EPARAM");
        }
        let too_many = snapshot(vec![json!({"path":"a.ts"}); 2001]);
        assert_eq!(host_git_diff_rows(spec, &too_many).unwrap_err().code, "EPAGE");
        let steps = crate::dsl::parse_query("diff('head',paths='a.ts',includePatch=true)").unwrap();
        let QueryStep::Diff(DiffSpec::Git(spec)) = &steps[0] else { panic!() };
        let patch = "文".repeat(4096);
        let valid = snapshot(vec![json!({"path":"a.ts", "patch":patch})]);
        assert_eq!(host_git_diff_rows(spec, &valid).unwrap().0["items"], valid["items"]);
        let clipped = snapshot(vec![json!({"path":"a.ts", "patch":patch, "patchTruncated":true})]);
        assert_eq!(host_git_diff_rows(spec, &clipped).unwrap().0["complete"], false);
        let missing = snapshot(vec![json!({"path":"a.ts"})]);
        assert_eq!(host_git_diff_rows(spec, &missing).unwrap_err().code, "EPARAM");
        let oversized = snapshot(vec![json!({"path":"a.ts", "patch":patch + "x"})]);
        assert_eq!(host_git_diff_rows(spec, &oversized).unwrap_err().code, "EPARAM");
    }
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
            .any(|group| group["kind"] == "ipc_channel_candidate" && group["key"] == "save"));
        assert!(groups
            .iter()
            .any(|group| group["kind"] == "ffi_symbol_candidate" && group["key"] == "native_open"));
    }

    #[test]
    fn light_queries_match_the_full_path_without_a_cursor_store() {
        let _lock = crate::ledger::test_lock();
        let root = std::env::temp_dir().join(format!("forge-light-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.ts"), "export const a = 1;\nsecond\nthird").unwrap();
        let mut store = CursorStore::default();
        for dsl in [
            "read('a.ts:1-2')", "q.read(['a.ts'])", "read(path='a.ts',tail=1)",
            "read('a.ts',offset=2,limit=1)", "read('a.ts:90')", "read('missing')",
            "stat('a.ts')", "stat('missing')",
        ] {
            let req = json!({"q":dsl, "root":root, "revScope":"proof:a1"});
            let steps = parse(&req).unwrap();
            assert!(is_light(&steps), "{dsl}");
            let expected = query(&req, &mut store).map_err(|e| e.to_value());
            assert_eq!(expected.is_ok(), dsl != "read('missing')", "{dsl}: {expected:?}");
            assert_eq!(run_parsed(&req, &steps, None).map_err(|e| e.to_value()), expected, "{dsl}");
        }
        for dsl in [
            "read(files=['a.ts'])", "read(['a.ts','a.ts'])", "read(cursor='forge_c1')",
            "read('a.ts#a')", "read(path='a.ts',symbol='a')", "read('a.csv:1')",
            "read('a.ts',format='hex')", "stat(['a.ts','b.ts'])", "stat('a.ts') | count()",
            "files() | read()", "read('a.ts') | project(path)", "refs('a')", "outline('a.ts')",
        ] {
            let req = json!({"dsl":dsl, "root":root});
            let steps = parse(&req).unwrap();
            assert!(!is_light(&steps), "{dsl}");
            assert_eq!(run_parsed(&req, &steps, None).unwrap_err().code, "EIO", "{dsl}");
        }
        crate::revisions::forget("proof:a1");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn outline_and_stat_batch_arrays_execute_end_to_end() {
        let dir = std::env::temp_dir().join(format!("dsh-query-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.ts"), "export function alpha() { return 1 }\n").unwrap();
        std::fs::write(dir.join("b.ts"), "export function beta() { return 2 }\n").unwrap();
        let root = dir.to_string_lossy().into_owned();
        let mut cursors = CursorStore::default();

        let (out_val, out_text) = query(
            &json!({ "root": root, "dsl": r#"outline(["a.ts", "b.ts"])"#, "revScope": "s:a" }),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(out_val["count"], 2, "{out_val}");
        assert!(out_text.contains("alpha") && out_text.contains("beta"), "{out_text}");

        let (stat_val, stat_text) = query(
            &json!({ "root": root, "dsl": r#"stat(["a.ts", "b.ts"])"#, "revScope": "s:a" }),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(stat_val["count"], 2, "{stat_val}");
        assert!(stat_text.contains("a.ts exists=true") && stat_text.contains("b.ts exists=true"), "{stat_text}");
        assert!(stat_val["_observedFiles"].as_array().unwrap().len() == 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
