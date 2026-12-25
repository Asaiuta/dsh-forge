//! Read-only selection for directory-wide literal replacement. Publication stays
//! in edit_tool's existing planner and recoverable file transaction.
use crate::{budget::V2Error, guard::sha256_hex};
use serde_json::{json, Value};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

const DEFAULT_MAX_FILES: usize = 20;
pub(crate) const MAX_FILES_CAP: usize = 64;
pub(crate) const MAX_REPLACEMENTS: u64 = 100_000;
const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;


pub struct ReplacementFile {
    pub path: String,
    pub revision: String,
    pub matches: usize,
}

pub struct ReplacementPlan {
    pub files: Vec<ReplacementFile>,
    pub pattern: String,
    pub replacement: String,
    pub matched: usize,
    pub plan_revision: String,
    pub notes: Vec<String>,
}

fn filters(req: &Value) -> Result<Vec<String>, V2Error> {
    let Some(value) = req.get("glob").filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let rows = value.as_array().ok_or_else(|| {
        V2Error::eparam(
            "glob must be an array",
            "use glob:[\"**/*.ts\",\"!vendor/**\"]",
        )
    })?;
    rows.iter()
        .map(|value| {
            value
                .as_str()
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| {
                    V2Error::eparam(
                        "glob entries must be nonempty strings",
                        "use the same glob filters as forge_query search",
                    )
                })
        })
        .collect()
}

pub fn resolve(req: &Value, workspace_root: &str) -> Result<ReplacementPlan, V2Error> {
    for field in [
        "files",
        "steps",
        "sourceSymbol",
        "ticket",
        "find",
        "replaceWith",
        "replaceAll",
        "revision",
    ] {
        if req.get(field).is_some() {
            return Err(V2Error::eparam(
                format!("directory replacement is exclusive with {field}"),
                "use path, pattern, replacement, glob, maxReplacements and dryRun",
            ));
        }
    }
    if req
        .get("match")
        .and_then(Value::as_str)
        .is_some_and(|value| value != "literal")
    {
        return Err(V2Error::eparam(
            "directory replacement is literal only",
            "omit match or use match=literal",
        ));
    }
    let pattern = req
        .get("pattern")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            V2Error::eparam(
                "pattern must be a nonempty literal string",
                "use pattern and explicit replacement; empty replacement deletes matches",
            )
        })?;
    let replacement = req
        .get("replacement")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            V2Error::eparam(
                "replacement must be a string",
                "use an empty string to delete literal matches",
            )
        })?;
    if pattern == replacement {
        return Err(V2Error::eparam(
            "pattern and replacement must differ",
            "choose a replacement that changes the content",
        ));
    }
    let maximum = match req.get("maxReplacements") {
        None | Some(Value::Null) => 100,
        Some(value) => value
            .as_u64()
            .filter(|value| (1..=MAX_REPLACEMENTS).contains(value))
            .ok_or_else(|| {
                V2Error::eparam(
                    "maxReplacements must be 1..=100000",
                    "narrow path/glob or use a deliberate replacement limit",
                )
            })? as usize,
    };
    let max_files = match req.get("maxFiles") {
        None | Some(Value::Null) => DEFAULT_MAX_FILES,
        Some(value) => value
            .as_u64()
            .filter(|value| (1..=MAX_FILES_CAP as u64).contains(value))
            .ok_or_else(|| {
                V2Error::eparam(
                    format!("maxFiles must be 1..={MAX_FILES_CAP}"),
                    "narrow path/glob or set maxFiles up to 64",
                )
            })? as usize,
    };
    let raw_path = req
        .get("path")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(".");
    let root = Path::new(workspace_root);
    let scope = std::path::absolute(if Path::new(raw_path).is_absolute() {
        PathBuf::from(raw_path)
    } else {
        root.join(raw_path)
    })?;
    let metadata = std::fs::symlink_metadata(&scope).map_err(|error| {
        V2Error::eio(
            format!(
                "cannot inspect replacement scope {}: {error}",
                scope.display()
            ),
            "correct path before replacing",
        )
    })?;
    if metadata.file_type().is_symlink() {
        return Err(V2Error::eparam(
            "replacement scope must not be a symlink",
            "address the intended real directory or file",
        ));
    }
    if !metadata.is_dir() && !metadata.is_file() {
        return Err(V2Error::eparam(
            "replacement scope must be a directory or regular file",
            "correct path before replacing",
        ));
    }
    let filter_root = if metadata.is_dir() {
        scope.as_path()
    } else {
        scope.parent().unwrap_or(root)
    };
    let compiled = crate::search_v2::glob_filters(&filters(req)?)?;
    let walker = crate::search_v2::workspace_walk(&scope, |_| true).build();
    let mut files = Vec::new();
    let mut matched = 0usize;
    let mut binary = 0usize;
    let mut invalid_utf8 = 0usize;
    for entry in walker {
        let entry = entry.map_err(|error| {
            V2Error::eio(
                format!("replacement enumeration failed: {error}"),
                "narrow path/glob; nothing written",
            )
        })?;
        if let Some(error) = entry.error() {
            return Err(V2Error::eio(
                format!("replacement ignore rules failed: {error}"),
                "repair the ignore rule; nothing written",
            ));
        }
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(filter_root)
            .unwrap_or(entry.path())
            .to_string_lossy()
            .replace('\\', "/");
        if !crate::search_v2::glob_keeps(&compiled, &relative, entry.path()) {
            continue;
        }
        let mut input = std::fs::File::open(entry.path()).map_err(|error| {
            V2Error::eio(
                format!("cannot read {}: {error}", entry.path().display()),
                "narrow path/glob or make the selected file readable; nothing written",
            )
        })?;
        let before = input.metadata()?;
        if before.len() > MAX_SOURCE_BYTES {
            return Err(V2Error::epage(
                format!(
                    "selected file {} exceeds the 8 MiB edit cap",
                    entry.path().display()
                ),
                "exclude it with glob or narrow path; no files have been changed",
            ));
        }
        let mut bytes = Vec::with_capacity(before.len() as usize);
        (&mut input)
            .take(MAX_SOURCE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        let after = input.metadata()?;
        if bytes.len() as u64 > MAX_SOURCE_BYTES
            || bytes.len() as u64 != before.len()
            || before.len() != after.len()
            || before.modified().ok() != after.modified().ok()
        {
            return Err(V2Error::erev(
                format!(
                    "{} changed while scanning replacements",
                    entry.path().display()
                ),
                "retry after the writer finishes; nothing written",
            ));
        }
        if bytes.contains(&0) {
            binary += 1;
            continue;
        }
        let text = match std::str::from_utf8(&bytes) {
            Ok(text) => text,
            Err(_) => {
                invalid_utf8 += 1;
                continue;
            }
        };
        let count = text.match_indices(pattern).count();
        if count == 0 {
            continue;
        }
        let projected = text
            .len()
            .checked_sub(count * pattern.len())
            .and_then(|length| {
                count
                    .checked_mul(replacement.len())
                    .and_then(|replacement_bytes| length.checked_add(replacement_bytes))
            });
        if projected.is_none_or(|bytes| bytes as u64 > MAX_SOURCE_BYTES) {
            return Err(V2Error::epage(
                format!(
                    "replacement would expand {} beyond the 8 MiB edit cap",
                    entry.path().display()
                ),
                "narrow the literal replacement or split the file; nothing written",
            ));
        }
        matched = matched
            .checked_add(count)
            .ok_or_else(|| V2Error::epage("replacement count overflow", "narrow path/glob"))?;
        if matched > maximum {
            return Err(V2Error::epage(format!("replacement scope exceeds maxReplacements={maximum} (at least {matched} occurrences)"), "narrow path/glob or raise maxReplacements; nothing written"));
        }
        files.push(ReplacementFile {
            path: entry.path().to_string_lossy().into_owned(),
            revision: sha256_hex(&bytes),
            matches: count,
        });
        if files.len() > max_files {
            return Err(V2Error::epage(
                format!("replacement scope matches more than {max_files} files"),
                "narrow path/glob or raise maxFiles (up to 64); the operation is not split into partial commits",
            ));
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let identity = json!({ "scope": scope, "pattern": pattern, "replacement": replacement, "glob": req.get("glob"),
        "maxReplacements": maximum, "maxFiles": max_files, "revertOnSyntaxError": req.get("revertOnSyntaxError").and_then(Value::as_bool).unwrap_or(true),
        "files": files.iter().map(|file| json!([file.path, file.revision, file.matches])).collect::<Vec<_>>() });
    let plan_revision = sha256_hex(serde_json::to_string(&identity).unwrap().as_bytes());
    if let Some(expected) = req.get("expectedPlan") {
        if expected.as_str() != Some(plan_revision.as_str()) {
            return Err(V2Error::erev(
                "replacement scope or content changed since planning",
                "re-plan the targets before taking locks; nothing written",
            ));
        }
    }
    let mut notes = vec!["Literal replacement in UTF-8 files; glob matches forge_query search (basename patterns and exclusions match at any depth), ignore files honored, VCS directories and links excluded.".into()];
    if binary > 0 || invalid_utf8 > 0 {
        notes.push(format!("Skipped {binary} binary and {invalid_utf8} invalid UTF-8 file(s); not text replacement targets."));
    }
    Ok(ReplacementPlan {
        files,
        pattern: pattern.into(),
        replacement: replacement.into(),
        matched,
        plan_revision,
        notes,
    })
}
