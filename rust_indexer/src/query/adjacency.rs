//! Cache one bounded workspace's forward and reverse dependency lists.
//! Compare freshly resolved imports, so changes to packages, aliases, file
//! membership and previously missing targets invalidate the relevant edges.
use super::{traversal, V2Error};
use crate::dsl::{BatchTarget, GraphScope, TraversalKind};
use crate::govern::dependencies::BridgeFilter;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Mutex;

const MAX_FILES: usize = 8192;
const MAX_EDGES: usize = 32_768;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_WORKSPACES: usize = 4;
static LAST: Mutex<Vec<Index>> = Mutex::new(Vec::new());

pub(super) struct Scan {
    pub files: Vec<Value>,
    pub complete: bool,
    pub walk_errors: usize,
    walk_truncated: bool,
    pub bridge_truncated: bool,
}

impl Scan {
    pub fn metadata(&self, bridge_truncated: bool) -> Value {
        let complete = self.complete && !bridge_truncated;
        if self.files.is_empty() {
            return json!({"truncated":self.walk_truncated,"scanComplete":complete,"semanticComplete":false,
                "bridgeGroups":[],"bridgeFactsTruncated":false,"stats":{"scanned":0}});
        }
        json!({"truncated":!complete, "scanComplete":complete, "semanticComplete":false,
            "bridgeGroups":[],"bridgeFactsTruncated":bridge_truncated,
            "stats":{"scanned":self.files.len(),"walkErrors":self.walk_errors}})
    }
}

pub(super) fn scan(
    root: &str,
    scope: &GraphScope,
    filter: Option<BridgeFilter<'_>>,
    batch: &mut crate::semantic_index::QueryBatch,
) -> Result<Scan, V2Error> {
    let base = Path::new(root);
    let (files, walk_truncated, walk_errors) = if let GraphScope::Files(targets) = scope {
        let selected = match targets {
            BatchTarget::Single(path) => std::slice::from_ref(path),
            BatchTarget::Many(paths) => paths.as_slice(),
            BatchTarget::Inherited => return Err(V2Error::eparam(
                "graph cannot inherit paths", "pass explicit files to graph()",
            )),
        };
        let mut files = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let canonical = base.canonicalize()?;
        for path in selected {
            let file = crate::static_query::canonical_file_for_query(base, path)?;
            let relative = file
                .strip_prefix(&canonical)
                .map_err(|_| V2Error::eparam("file outside workspace", "check files"))?;
            if seen.insert(file.clone()) {
                files.push(base.join(relative).to_string_lossy().into_owned());
            }
        }
        (files, false, 0)
    } else {
        let walked = if let GraphScope::Directory(dir) = scope {
            let start = crate::paths::workspace_scope(base, dir)?;
            if !start.is_dir() {
                return Err(V2Error::eparam("dir must name a workspace directory", "check dir or omit it"));
            }
            crate::candidates::collect_from(base, &start)
        } else {
            crate::candidates::collect(root)
        };
        let files = walked
            .files
            .iter()
            .map(|relative| {
                std::path::Path::new(root)
                    .join(relative)
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>();
        (files, walked.truncated, walked.walk_errors)
    };
    let (files, _, bridge_truncated) = crate::govern::trace_files(&files, root, filter.is_some(), filter, batch)?;
    let complete = !walk_truncated
        && walk_errors == 0
        && files
            .iter()
            .all(|file| file["partial"] != true && file["error"].is_null());
    Ok(Scan {
        files,
        complete,
        walk_errors,
        walk_truncated,
        bridge_truncated,
    })
}

#[derive(Default)]
struct Index {
    root: String,
    forward: HashMap<String, Vec<Value>>,
    reverse: HashMap<String, BTreeMap<String, Vec<Value>>>,
    edges: usize,
    unresolved: usize,
    bytes: usize,
}

fn kind(edge: &Value) -> &str {
    edge["kind"].as_str().unwrap_or("import")
}

fn same(previous: &[Value], imports: &[Value]) -> bool {
    previous.len() == imports.len()
        && previous.iter().zip(imports).all(|(old, new)| {
            old["path"] == new["resolved"]
                && old["line"] == new["line"]
                && old["kind"] == kind(new)
                && old["spec"] == new["spec"]
        })
}

impl Index {
    fn remove(&mut self, path: &str) {
        let Some(edges) = self.forward.remove(path) else {
            return;
        };
        self.edges = self.edges.saturating_sub(edges.len());
        self.bytes = self
            .bytes
            .saturating_sub(path.len() + edges.iter().map(crate::budget::json_bytes).sum::<usize>());
        for edge in edges {
            let Some(target) = edge["path"].as_str() else {
                self.unresolved = self.unresolved.saturating_sub(1);
                continue;
            };
            if let Some(incoming) = self.reverse.get_mut(target) {
                incoming.remove(path);
                if incoming.is_empty() {
                    self.reverse.remove(target);
                }
            }
        }
    }

    fn update(&mut self, files: &[Value], order: &HashMap<&str, usize>) -> usize {
        let removed: Vec<_> = self
            .forward
            .keys()
            .filter(|p| !order.contains_key(p.as_str()))
            .cloned()
            .collect();
        for path in removed {
            self.remove(&path);
        }
        let mut rebuilt = 0;
        for file in files {
            let path = file["path"].as_str().unwrap_or_default();
            let imports = file["imports"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            if self
                .forward
                .get(path)
                .is_some_and(|edges| same(edges, imports))
            {
                continue;
            }
            rebuilt += 1;
            self.remove(path);
            let mut outgoing = Vec::with_capacity(imports.len());
            for edge in imports {
                if let Some(target) = edge["resolved"].as_str() {
                    self.reverse
                        .entry(target.to_owned())
                        .or_default()
                        .entry(path.to_owned())
                        .or_default()
                        .push(json!({"path":path,"line":edge["line"],"kind":kind(edge)}));
                } else {
                    self.unresolved += 1;
                }
                outgoing.push(json!({"path":edge["resolved"],"line":edge["line"],"kind":kind(edge),"spec":edge["spec"]}));
            }
            self.edges += outgoing.len();
            self.bytes += path.len()
                + outgoing
                    .iter()
                    .map(crate::budget::json_bytes)
                    .sum::<usize>();
            self.forward.insert(path.to_owned(), outgoing);
        }
        rebuilt
    }

    fn render(&self, files: &[Value], order: &HashMap<&str, usize>) -> Vec<Value> {
        files.iter().map(|file| {
            let path = file["path"].as_str().unwrap_or_default();
            let mut incoming: Vec<_> = self.reverse.get(path).into_iter().flat_map(|m| m.iter()).collect();
            // Explicit files=[...] controls the original incoming source order.
            incoming.sort_by_key(|(src, _)| order.get(src.as_str()).copied().unwrap_or(usize::MAX));
            let rdeps = incoming.into_iter().flat_map(|(_,sites)|sites.iter().cloned()).collect();
            let mut row = json!({"path":path,"lang":file["lang"],"partial":file["partial"],"error":file["error"]});
            row["deps"] = Value::Array(self.forward.get(path).cloned().unwrap_or_default());
            row["rdeps"] = Value::Array(rdeps);
            row
        }).collect()
    }
}

fn positions(files: &[Value]) -> HashMap<&str, usize> {
    files
        .iter()
        .enumerate()
        .map(|(i, f)| (f["path"].as_str().unwrap_or_default(), i))
        .collect()
}

pub(crate) fn reset() {
    LAST.lock().unwrap_or_else(|err| err.into_inner()).clear();
}

pub fn rows(root: &str, files: &[Value]) -> Vec<Value> {
    with_index(root, files, |idx, order| idx.render(files, order))
}

pub(super) fn walk(
    kind: &TraversalKind,
    from: &str,
    to: Option<&str>,
    max_depth: Option<u64>,
    root: &str,
    files: &[Value],
) -> Result<traversal::Walk, V2Error> {
    let reverse = traversal::is_reverse(kind);
    with_index(root, files, |index, _| {
        traversal::walk_with(kind, from, to, max_depth, root, index.unresolved, |src| {
            if !index.forward.contains_key(src) && !(reverse && index.reverse.contains_key(src)) {
                return None;
            }
            let mut targets = BTreeMap::new();
            if reverse {
                if let Some(sources) = index.reverse.get(src) {
                    for (dst, sites) in sources {
                        if let Some(first) = sites.first() {
                            targets.insert(dst.as_str(), first);
                        }
                    }
                }
            } else if let Some(edges) = index.forward.get(src) {
                for edge in edges {
                    if let Some(dst) = edge["path"].as_str() {
                        targets.entry(dst).or_insert(edge);
                    }
                }
            }
            Some(targets)
        })
    })
}

fn with_index<T>(
    root: &str,
    files: &[Value],
    run: impl FnOnce(&Index, &HashMap<&str, usize>) -> T,
) -> T {
    let order = positions(files);
    let mut index = {
        let mut cache = LAST.lock().unwrap_or_else(|err| err.into_inner());
        cache
            .iter()
            .position(|idx| idx.root == root)
            .map(|pos| cache.remove(pos))
    }
    .unwrap_or_else(|| Index {
        root: root.to_owned(),
        ..Index::default()
    });
    index.update(files, &order);
    let result = run(&index, &order);
    if files.len() <= MAX_FILES && index.edges <= MAX_EDGES && index.bytes <= MAX_BYTES {
        let mut cache = LAST.lock().unwrap_or_else(|err| err.into_inner());
        cache.retain(|idx| idx.root != index.root);
        if cache.len() >= MAX_WORKSPACES {
            cache.remove(0);
        }
        cache.push(index);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuses_only_equal_resolutions_and_invalidates_reverse_edges() {
        let mut idx = Index::default();
        let mut input = vec![
            json!({"path":"a","imports":[{"spec":"alias","line":1,"resolved":"b"}]}),
            json!({"path":"b","imports":[]}),
            json!({"path":"c","imports":[{"spec":"b","line":2,"resolved":"b"}]}),
        ];
        let update = |idx: &mut Index, files: &[Value]| idx.update(files, &positions(files));
        assert_eq!(update(&mut idx, &input), 3);
        input.swap(0, 2);
        assert_eq!(update(&mut idx, &input), 0);
        assert_eq!(
            idx.render(&input, &positions(&input))[1]["rdeps"][0]["path"],
            "c"
        );
        input[2]["imports"][0]["resolved"] = json!("c");
        assert_eq!(update(&mut idx, &input), 1);
        assert_eq!(idx.reverse["b"].len(), 1);
        assert_eq!(idx.reverse["c"]["a"][0]["line"], 1);
        input.remove(0);
        assert_eq!(update(&mut idx, &input), 0);
        assert!(!idx.reverse.contains_key("b"));
        input[1]["imports"][0]["resolved"] = Value::Null;
        assert_eq!(update(&mut idx, &input), 1);
        assert!(idx.reverse.is_empty());
        let mut fresh = Index::default();
        update(&mut fresh, &input);
        assert_eq!(
            idx.render(&input, &positions(&input)),
            fresh.render(&input, &positions(&input))
        );
        assert_eq!(idx.bytes, fresh.bytes);
    }
}
