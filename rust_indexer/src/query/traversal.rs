//! Breadth-first walks over the same static edges returned by graph().
use super::{V2Error, MAX_ROWS};
use crate::dsl::TraversalKind;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;

fn invalid(msg: impl Into<String>) -> V2Error {
    V2Error::eparam(
        msg.into(),
        r#"use impact("src/a.ts", maxDepth=5) or graph() | pathBetween("a.ts","b.ts")"#,
    )
}

pub(super) type Walk = (Vec<Value>, Value, bool);

pub(super) fn is_reverse(kind: &TraversalKind) -> bool {
    matches!(kind, TraversalKind::Dependents | TraversalKind::Impact)
}

pub fn walk(
    kind: &TraversalKind,
    from: &str,
    to: Option<&str>,
    max_depth: Option<u64>,
    root: &str,
    graph: &[Value],
) -> Result<Walk, V2Error> {
    let reverse = is_reverse(kind);
    let mut edges = BTreeMap::<&str, BTreeMap<&str, &Value>>::new();
    let mut unresolved = 0usize;
    for row in graph {
        let Some(src_path) = row["path"].as_str() else {
            continue;
        };
        edges.entry(src_path).or_default();
        for edge in row["deps"].as_array().into_iter().flatten() {
            let Some(dst_path) = edge["path"].as_str() else {
                unresolved += 1;
                continue;
            };
            let (src, dst) = if reverse {
                (dst_path, src_path)
            } else {
                (src_path, dst_path)
            };
            edges.entry(src).or_default().entry(dst).or_insert(edge);
        }
    }
    walk_with(kind, from, to, max_depth, root, unresolved, |src| {
        edges.remove(src)
    })
}

pub(super) fn walk_with<'a>(
    kind: &TraversalKind,
    from: &str,
    to: Option<&str>,
    max_depth: Option<u64>,
    root: &str,
    unresolved: usize,
    mut adjacent: impl FnMut(&str) -> Option<BTreeMap<&'a str, &'a Value>>,
) -> Result<Walk, V2Error> {
    let op = kind.as_str();
    let root = Path::new(root).canonicalize()?;
    let resolve_rel = |raw: &str| -> Result<String, V2Error> {
        let file = crate::static_query::canonical_file_for_query(&root, raw)?;
        Ok(file
            .strip_prefix(&root)
            .map_err(|_| invalid("outside workspace"))?
            .to_string_lossy()
            .replace('\\', "/"))
    };
    let start = resolve_rel(from)?;
    let end = to.map(resolve_rel).transpose()?;
    let depth = max_depth.unwrap_or(if matches!(
        kind,
        TraversalKind::Impact | TraversalKind::PathBetween
    ) {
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
            if depth > 1 || matches!(kind, TraversalKind::Impact | TraversalKind::PathBetween) {
                queue.push_back((dst, d + 1));
            }
        }
    }
    if let Some(mut dst) = end.as_deref() {
        let mut route_rows = Vec::new();
        if seen.contains_key(dst) {
            while dst != start {
                let Some(&(parent, index)) = seen.get(dst) else {
                    break;
                };
                if let Some(row) = rows.get_mut(index) {
                    route_rows.push(row.take());
                }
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
