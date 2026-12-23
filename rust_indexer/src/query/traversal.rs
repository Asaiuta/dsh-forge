//! Breadth-first walks over the same static edges returned by graph().
use super::{V2Error, MAX_ROWS};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;

pub fn supports(op: &str) -> bool {
    matches!(op, "dependencies" | "dependents" | "impact" | "pathBetween")
}
fn invalid(msg: impl Into<String>) -> V2Error {
    V2Error::eparam(
        msg.into(),
        r#"use impact("src/a.ts", maxDepth=5) or graph() | pathBetween("a.ts","b.ts")"#,
    )
}

pub fn validate(step: &Value, piped: bool) -> Result<(), V2Error> {
    let op = step["op"].as_str().unwrap();
    if step
        .as_object()
        .unwrap()
        .iter()
        .any(|(k, v)| k != "op" && k != "args" && !v.is_null())
    {
        return Err(invalid("unexpected traversal operand"));
    }
    let args = step["args"]
        .as_object()
        .ok_or_else(|| invalid("expected graph traversal arguments"))?;
    let paths: &[&str] = if op == "pathBetween" {
        &["from", "to"]
    } else {
        &["target"]
    };
    if paths.iter().any(|p| {
        args.get(*p)
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty())
    }) {
        return Err(invalid(format!("{op} needs {}", paths.join(" and "))));
    }
    for (k, v) in args {
        let valid = match k.as_str() {
            "maxDepth" if matches!(op, "impact" | "pathBetween") => {
                v.as_u64().is_some_and(|n| (1..=64).contains(&n))
            }
            "files" if !piped => v
                .as_array()
                .is_some_and(|a| !a.is_empty() && a.len() <= 5000),
            _ => paths.contains(&k.as_str()),
        };
        if !valid {
            return Err(invalid(format!("invalid {op} argument {k}")));
        }
    }
    Ok(())
}

pub(super) type Walk = (Vec<Value>, Value, bool);

pub(super) fn reverse(step: &Value) -> bool {
    matches!(step["op"].as_str(), Some("dependents" | "impact"))
}

pub fn walk(
    step: &Value,
    root: &str,
    graph: &[Value],
) -> Result<(Vec<Value>, Value, bool), V2Error> {
    let reverse = reverse(step);
    let mut edges = BTreeMap::<&str, BTreeMap<&str, &Value>>::new();
    let mut unresolved = 0usize;
    for row in graph {
        let Some(from) = row["path"].as_str() else {
            continue;
        };
        edges.entry(from).or_default();
        for edge in row["deps"].as_array().into_iter().flatten() {
            let Some(to) = edge["path"].as_str() else {
                unresolved += 1;
                continue;
            };
            let (src, dst) = if reverse { (to, from) } else { (from, to) };
            edges.entry(src).or_default().entry(dst).or_insert(edge);
        }
    }
    walk_with(step, root, unresolved, |src| edges.remove(src))
}

pub(super) fn walk_with<'a>(
    step: &Value,
    root: &str,
    unresolved: usize,
    mut adjacent: impl FnMut(&str) -> Option<BTreeMap<&'a str, &'a Value>>,
) -> Result<Walk, V2Error> {
    let op = step["op"].as_str().unwrap();
    let args = &step["args"];
    let root = Path::new(root).canonicalize()?;
    let path = |key: &str| -> Result<String, V2Error> {
        let file =
            crate::static_query::canonical_file_for_query(&root, args[key].as_str().unwrap())?;
        Ok(file
            .strip_prefix(&root)
            .map_err(|_| invalid("outside workspace"))?
            .to_string_lossy()
            .replace('\\', "/"))
    };
    let route = op == "pathBetween";
    let start = path(if route { "from" } else { "target" })?;
    let end = route.then(|| path("to")).transpose()?;
    let depth = args["maxDepth"]
        .as_u64()
        .unwrap_or(if matches!(op, "impact" | "pathBetween") {
            64
        } else {
            1
        });
    let mut queue = VecDeque::from([(start.as_str(), 0u64)]);
    let mut seen = HashMap::from([(start.as_str(), (start.as_str(), 0usize))]);
    let mut rows = Vec::new();
    let mut clipped = false;
    while let Some((src, d)) = queue.pop_front() {
        let Some(targets) = adjacent(src) else {
            if d == 0 {
                return Err(invalid("starting file is outside the selected graph"));
            }
            continue;
        };
        if end.as_deref() == Some(src) {
            break;
        }
        for (dst, edge) in targets {
            if seen.contains_key(dst) {
                continue;
            }
            if d >= depth {
                clipped = true;
                continue;
            }
            if rows.len() >= MAX_ROWS {
                return Err(V2Error::epage(
                    "graph traversal exceeds 20000 rows",
                    "narrow files or maxDepth",
                ));
            }
            seen.insert(dst, (src, rows.len()));
            rows.push(
                json!({"path":dst,"depth":d+1,"via":src,"line":edge["line"],"kind":edge["kind"]}),
            );
            if depth > 1 || matches!(op, "impact" | "pathBetween") {
                queue.push_back((dst, d + 1));
            }
        }
    }
    if let Some(mut dst) = end.as_deref() {
        let mut route_rows = Vec::new();
        if seen.contains_key(dst) {
            while dst != start {
                let (parent, index) = seen[dst];
                route_rows.push(rows[index].take());
                dst = parent;
            }
            route_rows.push(json!({"path":start,"depth":0}));
            route_rows.reverse();
            clipped = false;
        }
        rows = route_rows;
    }
    let mut meta = json!({"op":op,"target":start,"maxDepth":depth,"depthLimited":clipped,"unresolvedEdges":unresolved,"semanticComplete":false});
    if let Some(to) = end {
        meta["to"] = json!(to);
        meta["found"] = json!(!rows.is_empty());
    }
    Ok((rows, meta, !clipped))
}
