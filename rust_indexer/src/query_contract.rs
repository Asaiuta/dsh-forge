//! Validate the entire pipeline before a source scan, cursor consumption or edit.
//! Only transforms carry fields beside op. A dropped selector can widen a scan
//! or turn an explicit read into a fanout over every preceding row.
use crate::budget::V2Error;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Resolve a requested file or directory without allowing an absolute path,
/// parent component or directory link to switch the workspace. Keep a missing
/// leaf for the walker so it still reports incomplete coverage.
pub fn workspace_scope(root: &Path, path: &str) -> Result<PathBuf, V2Error> {
    let outside = || V2Error::eparam(
        "query path must stay inside the workspace",
        "use an existing workspace-relative path or omit path for the whole workspace",
    );
    let path = path.trim();
    if path.is_empty() || path.contains('\0') {
        return Err(outside());
    }
    let base = root.canonicalize()?;
    let candidate = root.join(path);
    let mut existing = candidate.as_path();
    loop {
        match existing.canonicalize() {
            Ok(real) => {
                let rel = real.strip_prefix(&base).map_err(|_| outside())?;
                let suffix = candidate.strip_prefix(existing).map_err(|_| outside())?;
                if suffix.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
                    return Err(outside());
                }
                let mut resolved = root.to_path_buf();
                if !rel.as_os_str().is_empty() { resolved.push(rel); }
                if !suffix.as_os_str().is_empty() { resolved.push(suffix); }
                return Ok(resolved);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if existing.symlink_metadata().is_ok() { return Err(outside()); }
                existing = existing.parent().ok_or_else(outside)?;
            }
            Err(err) => return Err(err.into()),
        }
    }
}


const SEARCH_EXAMPLE: &str = r#"use search("TODO", path="src") or search(["TODO","FIXME"], glob="*.ts") for literal OR"#;
const SEARCH_OPTIONS: &[&str] = &[
    "mode",
    "glob",
    "limit",
    "before",
    "after",
    "outputMode",
    "multiline",
    "cursor",
];

fn hint(op: &str) -> &'static str {
    match op {
        "search" => SEARCH_EXAMPLE,
        "files" => r#"use files("src/**/*.ts", limit=50)"#,
        "read" => r#"use read(["a.ts:1-20","b.ts#render"]) or read("src/a.ts:1-20")"#,
        "diff" => r#"use diff("head", maxFiles=200), diff("staged"), diff("worktree") or diff("b1"). For patches pass 1-20 paths, e.g. diff("worktree", paths=["a.ts","b.ts"], includePatch=true)"#,
        "filter" => r#"use files() | filter(path ^= "src/")"#,
        "limit" => "use files() | limit(20)",
        "project" => r#"use search("TODO") | project(path, line, text)"#,
        "outline" => r#"use outline("a.ts") or files("src/*.ts") | outline()"#,
        "symbols" => r#"use symbols("render", path="src")"#,
        "refs" => r#"use refs("a.ts#render")"#,
        "graph" => r#"use graph("src/**/*.ts")"#,
        "unit" => r#"use unit("a.ts#render")"#,
        "unitCallers" => r#"use unitCallers("a.ts#render", maxFiles=20)"#,
        "slice" => r#"use slice("a.ts:10")"#,
        "history" => "use history(limit=10)",
        "stageEdit" | "stagedEdits" => r#"use stageEdit("a.ts", target="old", replace="new") without reason to stage a preview"#,
        _ => r#"use a pipeline such as files("src/*.ts") | outline() | limit(20)"#,
    }
}

fn allowed_arg(op: &str, key: &str) -> bool {
    match op {
        "files" => matches!(key, "glob" | "limit" | "cursor" | "rel" | "path"),
        "search" => {
            SEARCH_OPTIONS.contains(&key)
                || matches!(
                    key,
                    "query"
                        | "pattern"
                        | "patterns"
                        | "what"
                        | "path"
                        | "options"
                        | "beforeContext"
                        | "afterContext"
                )
        }
        "read" => matches!(
            key,
            "path"
                | "target"
                | "symbol"
                | "offset"
                | "limit"
                | "tail"
                | "files"
                | "cursor"
                | "format"
                | "sheet"
                | "encoding"
                | "headerMode"
                | "revision"
                | "charOffset"
        ),
        "outline" => matches!(key, "path" | "cursor" | "detail"),
        "refs" => matches!(key, "name" | "target" | "path" | "cursor"),
        "symbols" => matches!(key, "name" | "query" | "path" | "cursor" | "view" | "mode" | "detail"),
        "graph" => matches!(key, "glob" | "files" | "includeBridges"),
        "bridges" => matches!(key, "kind" | "key" | "files" | "view"),
        "diagnostics" => matches!(key,"path"|"files"),
        "unit" => matches!(key, "target" | "path" | "symbol" | "deep" | "snippet"),
        "unitCallers" => matches!(
            key,
            "target"
                | "path"
                | "symbol"
                | "files"
                | "includeTests"
                | "maxFiles"
                | "maxCalls"
                | "snippet"
        ),
        "slice" => matches!(
            key,
            "target"
                | "entry"
                | "line"
                | "offset"
                | "col"
                | "files"
                | "prop"
                | "maxFiles"
                | "budget"
        ),
        "history" => matches!(
            key,
            "batch"
                | "content" | "since" | "until" | "todoId" | "projectId" | "node"
                | "pathContains"
                | "keyword"
                | "actor"
                | "kind"
                | "limit"
                | "teamId"
                | "teamTaskId"
                | "agentName"
                | "parentAgentName"
        ),
        "diff" => matches!(
            key,
            "target" | "paths" | "glob" | "maxFiles" | "includePatch" | "_dshGitDiff" | "view"
        ),
        "stageEdit" => matches!(key, "step" | "node" | "path" | "revision"),
        _ => false,
    }
}

pub fn validate(steps: &[Value]) -> Result<(), V2Error> {
    for (index, step) in steps.iter().enumerate() {
        let op = step["op"].as_str().unwrap_or("");
        let err = |field: &str, detail: &str| {
            V2Error::eparam(format!("steps[{index}]{field} (q.{op}) {detail}"), hint(op))
        };
        if crate::query::transform::supports(op) {
            if index==0 || steps[..index].iter().any(|s|s["op"]=="stageEdit") {
                return Err(err("", "requires a preceding read-only source"));
            }
            crate::query::transform::validate(step)?;
            continue;
        }
        if crate::query::traversal::supports(op) {
            if index>0 && !(index==1 && steps[0]["op"]=="graph") {
                return Err(err("", "must start the query or directly follow graph()"));
            }
            crate::query::traversal::validate(step,index>0)?;
            continue;
        }
        let operand = match op {
            "filter" => "where",
            "project" => "fields",
            "limit" => "count",
            "stagedEdits" => "",
            "files" | "search" | "read" | "outline" | "refs" | "symbols" | "graph" | "bridges" | "diagnostics" | "unit"
            | "unitCallers" | "slice" | "history" | "diff" | "stageEdit" => "args",
            _ => return Err(err(".op", "is missing or unsupported")),
        };
        for (key, value) in step.as_object().unwrap() {
            if key != "op" && (operand.is_empty() || key != operand) && !value.is_null() {
                let detail = match key.as_str() {
                    "fields" => "belongs on a separate project step",
                    "count" => "belongs on a separate limit step. Use limit=20 for a source page",
                    "where" => "belongs on a separate filter step",
                    _ => "is misplaced. Use key=value within the operation",
                };
                return Err(err(&format!(".{key}"), detail));
            }
        }
        if operand != "args" {
            if index == 0 {
                return Err(err("", "requires a preceding source"));
            }
            if op == "stagedEdits" && !steps[..index].iter().any(|s| s["op"] == "stageEdit") {
                return Err(err("", "requires a preceding stageEdit"));
            }
            match op {
                "filter" => {
                    let spec = step.get("where").and_then(Value::as_object).ok_or_else(||err(".where","requires an object"))?;
                    if let Some(key) = spec.keys().find(|k| !matches!(k.as_str(), "field" | "op" | "value" | "valueJson")) {
                        return Err(err(&format!(".where.{key}"), "is unknown"));
                    }
                    crate::query::filter(Vec::new(), &step["where"])
                        .map_err(|e|err(".where",&e.message))?;
                }
                "project" => {
                    crate::query::project(&[], &step["fields"])
                        .map_err(|e|err(".fields",&e.message))?;
                }
                "limit" if step["count"].as_u64().is_none_or(|n| n > crate::query::MAX_ROWS as u64) => {
                    return Err(err(".count", "requires an integer from 0 to 20000"));
                }
                _ => {}
            }
            continue;
        }
        let empty = serde_json::Map::new();
        let args = match step.get("args") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(args)) => args,
            _ => return Err(err(".args", "must be an object")),
        };
        if op == "read" {
            crate::read_v2::validate_batch_args(args)?;
        }
        if index > 0 {
            let uses_paths = matches!(op, "read" | "outline" | "unit")
                && !["path", "target", "files", "cursor"].iter().any(|k| args.contains_key(*k));
            let edit = op == "stageEdit" && (!args.contains_key("path")
                || steps[index - 1]["op"] == "stageEdit");
            if !uses_paths && !edit {
                let recover = match op {
                    "search" => r#"select the scope in one search, e.g. search("needle", glob="src/*.ts") or search("needle", path="src")"#,
                    "read" => r#"batch independent reads with read(["a.ts:1-20","b.ts#render"]) or use files("src/*.ts") | read(limit=10)"#,
                    "stageEdit" => r#"use a standalone stageEdit("a.ts", target="old", replace="new") or select nodes with unit("a.ts#render") | stageEdit(node="return:0", replace="x")"#,
                    _ => r#"run independent sources separately. Only read(), outline() and unit() inherit paths, e.g. files("src/*.ts") | outline()"#,
                };
                return Err(V2Error::eparam(
                    format!("steps[{index}] {op} would discard the previous scope"), recover,
                ));
            }
        }
        if op == "diff" {
            let target = args.get("target").and_then(Value::as_str).unwrap_or("").trim();
            let git = matches!(target, "worktree" | "staged" | "head");
            let id = target.strip_prefix('b').unwrap_or(target);
            if !git && crate::govern::node_address(target).is_none() && !(id.bytes().all(|b| b.is_ascii_digit()) && id.parse::<u64>().is_ok_and(|n| n > 0)) {
                return Err(err(".args.target", "must be head, staged, worktree or a positive ledger batch (bN)"));
            }
            if !git && args.keys().any(|key| !matches!(key.as_str(), "target" | "view")) {
                return Err(err(".args", "contains Git-only fields for a ledger diff"));
            }
            if git && args.contains_key("view") {
                return Err(err(".args.view", "is only supported for ledger batches"));
            }
        }
        for (key, value) in args {
            if !allowed_arg(op, key) {
                return Err(err(
                    &format!(".args.{key}"),
                    "is unknown for this operation",
                ));
            }
            let valid = match key.as_str() {
                "glob" if op == "search" => {
                    value.is_string()
                        || value
                            .as_array()
                            .is_some_and(|a| a.iter().all(Value::is_string))
                }
                "glob" | "path" | "rel" | "target" | "symbol" | "query" | "pattern" | "what"
                | "mode" | "name" | "cursor" | "format" | "outputMode" | "view" | "entry"
                | "prop" | "encoding" | "headerMode" | "revision" | "pathContains" | "keyword"
                | "actor" | "kind" | "key" | "teamId" | "teamTaskId" | "agentName" | "parentAgentName"
                | "content" | "projectId" | "detail" | "node" => value.is_string(),
                "sheet" => value.as_u64().is_some_and(|n| n>=1) || value.as_str().is_some_and(|s|!s.is_empty()),
                "includeTests" | "includeBridges" | "includePatch" | "deep" | "multiline" => {
                    value.is_boolean()
                }
                "files" | "patterns" | "paths" => value.is_array(),
                "options" | "step" | "_dshGitDiff" => value.is_object(),
                "snippet" => value.is_boolean() || value.is_u64(),
                _ => value.is_u64(),
            };
            if matches!(key.as_str(), "path" | "rel" | "target" | "cursor" | "symbol" | "name" | "glob")
                && value.as_str().is_some_and(|s| s.trim().is_empty())
            {
                return Err(err(&format!(".args.{key}"), "must not be blank. Omit unused fields"));
            }
            if !valid {
                return Err(err(&format!(".args.{key}"), "has the wrong type"));
            }
        }
        if op == "files" && args.contains_key("rel") && args.contains_key("path") {
            return Err(err(".args.path", "duplicates rel"));
        }
        if op == "search" {
            let options = args.get("options").and_then(Value::as_object);
            if let Some(options) = options {
                for (key, value) in options {
                    if !SEARCH_OPTIONS.contains(&key.as_str()) || args.contains_key(key) {
                        return Err(err(
                            &format!(".args.options.{key}"),
                            "is unknown or duplicated",
                        ));
                    }
                    let valid = match key.as_str() {
                        "limit" | "before" | "after" => value.is_u64(),
                        "multiline" => value.is_boolean(),
                        "glob" if value.is_array() => value.as_array().unwrap().iter().all(Value::is_string),
                        _ => value.as_str().is_some_and(|s| !s.trim().is_empty()),
                    };
                    if !valid {
                        return Err(err(&format!(".args.options.{key}"), "has the wrong type or is empty"));
                    }
                }
            }
            for (key, alias) in [("before", "beforeContext"), ("after", "afterContext")] {
                if args.contains_key(alias) && (args.contains_key(key) || options.is_some_and(|o| o.contains_key(key))) {
                    return Err(err(&format!(".args.{alias}"), &format!("duplicates {key}")));
                }
            }
            let multiple = args.get("patterns").and_then(Value::as_array);
            if multiple.is_some_and(|a| {
                !(2..=16).contains(&a.len())
                    || a.iter()
                        .any(|s| s.as_str().is_none_or(|v| v.trim().is_empty()))
            }) {
                return Err(err(
                    ".args.patterns",
                    "requires 2-16 nonblank literal strings",
                ));
            }
            let what = args
                .get("what")
                .and_then(Value::as_str)
                .unwrap_or("content");
            if multiple.is_some() && what != "content" {
                return Err(err(".args.patterns", "requires content search"));
            }
            let multiline = args
                .get("multiline")
                .or_else(|| args.get("options")?.get("multiline"))
                .and_then(Value::as_bool)
                == Some(true);
            let mode = args.get("mode").or_else(||args.get("options")?.get("mode")).and_then(Value::as_str);
            if multiple.is_some() && mode.is_some() {
                return Err(err(".args.mode", "is unnecessary with literal patterns. Omit mode"));
            }
            if multiline && (!matches!(mode, Some("regex" | "plain")) || what != "content") {
                return Err(err(".args.multiline", "requires a single content pattern and mode plain or regex"));
            }
            let single = ["query", "pattern"]
                .iter()
                .filter(|key| {
                    args.get(**key).and_then(Value::as_str).is_some_and(|s| {
                        if multiline {
                            !s.is_empty()
                        } else {
                            !s.trim().is_empty()
                        }
                    })
                })
                .count();
            if single + usize::from(multiple.is_some()) > 1 {
                return Err(err(
                    ".args",
                    "requires exactly one of query, pattern or patterns",
                ));
            }
            if what != "path" && single == 0 && multiple.is_none() {
                return Err(err(
                    ".args.query",
                    "is required unless the first argument is an array of 2-16 literals",
                ));
            }
        }
        if op == "diff" {
            if let Some(paths) = args.get("paths").and_then(Value::as_array) {
                if args.contains_key("glob") {
                    return Err(err(".args.paths", "cannot be combined with glob"));
                }
                if !(1..=20).contains(&paths.len())
                    || paths.iter().any(|p| p.as_str().is_none_or(|s| s.trim().is_empty()))
                {
                    return Err(err(".args.paths", "requires 1-20 exact paths"));
                }
            } else if args.get("includePatch").and_then(Value::as_bool) == Some(true) {
                return Err(err(".args.includePatch", "requires paths"));
            }
            if !matches!(args.get("view").and_then(Value::as_str), None | Some("lines" | "symbols" | "both")) {
                return Err(err(".args.view", "must be lines, symbols or both"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_batch_windows_and_independent_sources_before_execution() {
        for selector in [json!({"files":[{"path":"a.ts"}]}), json!({"cursor":"forge_c1"})] {
            for key in ["offset", "limit", "tail", "symbol", "revision", "charOffset", "sheet"] {
                let mut args = selector.clone();
                args[key] = json!(1);
                let error = validate(&[json!({"op":"read", "args":args})]).unwrap_err();
                assert_eq!(error.code, "EPARAM");
                assert!(error.recover.contains(r#"read(["a.ts:50""#));
                assert!(crate::read_v2::parse_request(&args).is_err());
            }
        }
        for next in [
            json!({"op":"search","args":{"query":"needle"}}),
            json!({"op":"read","args":{"target":"b.ts"}}),
            json!({"op":"read","args":{"cursor":"c"}}),
            json!({"op":"outline","args":{"path":"b.ts"}}),
            json!({"op":"stageEdit","args":{"path":"b.ts"}}),
            json!({"op":"files"}),
        ] {
            let e = validate(&[json!({"op":"files"}), json!({"op":"limit","count":0}), next]).unwrap_err();
            assert!(e.message.contains("discard the previous scope"));
        }
        for op in ["read", "outline", "unit"] {
            validate(&[json!({"op":"files"}),json!({"op":op})]).unwrap();
        }
    }

    #[test]
    fn projections_and_filters_distinguish_sparse_missing_and_empty() {
        use crate::query::{filter, project};
        let rows = vec![json!({"path":"a", "a":{"b":null}}), json!({"path":"b"})];
        let projected = project(&rows, &json!(["a.b"])).unwrap();
        assert_eq!(projected, vec![json!({"a.b":null}), json!({})]);
        let exists = json!({"field":"a.b", "op":"exists"});
        assert_eq!(filter(projected, &exists).unwrap().len(), 1);
        assert!(filter(rows.clone(), &json!({"field":"absent", "op":"exists"})).unwrap().is_empty());
        let bad = json!({"field":"filename", "op":"eq", "value":"a"});
        assert!(filter(Vec::new(), &bad).unwrap().is_empty());
        assert!(filter(rows.clone(), &bad).unwrap_err().recover.contains("path"));
        let error = project(&rows, &json!(["filename", "lineNumber"])).unwrap_err();
        assert!(error.message.contains("filename, lineNumber"));
        assert!(error.recover.contains("path"));
    }

    #[test]
    fn detects_misplaced_arguments_even_before_a_fanout_or_a_ledger_read() {
        for (op, key) in [
            ("search", "query"),
            ("search", "pattern"),
            ("files", "glob"),
            ("read", "target"),
            ("diff", "target"),
            ("history", "count"),
        ] {
            let e = validate(&[json!({"op":"files"}), json!({"op":op, (key):"x"})]).unwrap_err();
            assert!(e.message.contains(&format!("steps[1].{key}")));
            assert!(e.recover.contains(&format!("{op}(")));
        }
        for bad in [
            json!({"pattern":"docs/**"}),
            json!({"glob":false}),
            json!({"count":20}),
        ] {
            assert!(validate(&[json!({"op":"files", "args": bad})]).is_err());
        }
    }

    #[test]
    fn invalid_diff_targets_precede_git_or_ledger_field_errors() {
        for target in ["HEAD", "index", "b0", "unknown"] {
            let error = validate(&[json!({"op":"diff", "args":{
                "target":target, "includePatch":true, "maxFiles":200
            }})]).unwrap_err();
            assert!(error.message.contains(".args.target"));
            assert!(error.recover.contains(r#"diff("staged")"#));
            assert!(error.recover.contains(r#"paths=["a.ts","b.ts"], includePatch=true"#));
        }
    }

    #[test]
    fn git_paths_are_bounded_and_exclusive() {
        for args in [
            json!({"target":"head","path":"a"}),
            json!({"target":"worktree","path":"a","includePatch":true}),
            json!({"target":"staged","includePatch":true}),
            json!({"target":"head","paths":"a"}),
            json!({"target":"head","paths":[]}),
            json!({"target":"head","paths":["a",null]}),
            json!({"target":"worktree","paths":[" "]}),
            json!({"target":"staged","paths":vec!["a"; 21]}),
            json!({"target":"worktree","paths":["a"],"path":"a"}),
            json!({"target":"head","paths":["a"],"glob":"*"}),
            json!({"target":"b1","paths":["a"]}),
        ] {
            assert!(validate(&[json!({"op":"diff", "args":args})]).is_err());
        }
        for paths in [vec!["a"], vec!["a", "b"], vec!["a"; 20]] {
            validate(&[json!({"op":"diff", "args":{
                "target":"worktree", "paths":paths, "includePatch":true,
            }})]).unwrap();
        }
    }

    #[test]
    fn search_operands_are_unique_and_nonempty() {
        for bad in [
            json!({}),
            json!({"query":"  "}),
            json!({"query":"x","pattern":"y"}),
            json!({"patterns":["x"]}),
            json!({"patterns":["x","y",false]}),
            json!({"patterns":["x","y"," "]}),
            json!({"options":{"query":"x"}}),
        ] {
            let e = validate(&[json!({"op":"search","args":bad})]).unwrap_err();
            assert!(e.message.contains("steps[0].args"));
            assert!(e.recover.contains(r#"search(["TODO","FIXME"]"#));
        }
        for ok in [
            json!({"query":"x"}),
            json!({"patterns":["a","b"]}),
            json!({"pattern":"\n","multiline":true,"mode":"plain"}),
            json!({"what":"path","glob":"src/**"}),
        ] {
            validate(&[json!({"op":"search","args":ok})]).unwrap();
        }
    }
}
