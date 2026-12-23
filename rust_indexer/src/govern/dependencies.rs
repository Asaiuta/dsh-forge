//! Reuse unresolved imports and bridge sites for unchanged content.
//! Config, package and missing-file probes still see the current workspace.
use super::rel_forward;
use crate::{
    budget::{json_bytes, V2Error},
    module_resolver::Modules,
    semantic_index::Batch,
};
use rayon::prelude::*;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const MAX_FILES: usize = 8192;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const PARALLEL_FILES: usize = 8;
const PARALLEL_BYTES: u64 = 512 * 1024;
pub(super) const BRIDGE_FACTS_PER_FILE: usize = 128;
static LAST: Mutex<Option<Snapshot>> = Mutex::new(None);

pub(super) struct Inputs {
    revision: String,
    partial: bool,
    modules: Vec<Value>,
    links: Vec<Value>,
    bridges: Vec<Value>,
    bytes: usize,
}

impl Inputs {
    fn extract(
        from: &Path,
        parsed: &crate::source_index::Summary,
        mut facts: Value,
        partial: bool,
    ) -> Self {
        let fields: &[&str] = if facts["modules"].is_array() {
            &["modules"]
        } else {
            &["imports", "requires"]
        };
        let modules: Vec<Value> = fields
            .iter()
            .flat_map(|key| facts[*key].as_array().into_iter().flatten())
            .filter(|row| row["spec"].is_string())
            .map(|row| {
                // A binding list can dwarf the actual module specifier.
                let mut input = serde_json::Map::new();
                for key in [
                    "spec",
                    "line",
                    "kind",
                    "unresolved",
                    "dynamic",
                    "commonJs",
                    "importEquals",
                    "mode",
                    "scope",
                    "path",
                ] {
                    if let Some(v) = row.get(key) {
                        input.insert(key.into(), v.clone());
                    }
                }
                Value::Object(input)
            })
            .collect();
        let mut links = Vec::new();
        for (field, kind) in [("preloads", "preload"), ("pages", "page")] {
            for link in facts[field].as_array().into_iter().flatten() {
                if link["literal"] == true
                    && link["externalRef"] != true
                    && link["spec"].is_string()
                {
                    let mut edge = json!({"kind":kind,"line":link["line"],"spec":link["spec"]});
                    if let Some(spec) = link["preloadSpec"].as_str() {
                        edge["preload"] = json!(spec);
                    }
                    links.push(edge);
                }
            }
        }
        let mut partial = partial || parsed.partial;
        if crate::sfc::is_sfc_path(from) {
            let (scripts, clipped) = crate::sfc::external_scripts(&parsed.source);
            partial |= clipped;
            for (line, spec, blocking) in scripts {
                links.push(json!({"kind":"script","line":line,"spec":spec,"blocking":blocking}));
            }
        }
        let bridges = bridge_inputs(&mut facts);
        let bytes = modules
            .iter()
            .chain(&links)
            .chain(&bridges)
            .map(json_bytes)
            .sum::<usize>()
            + parsed.revision.len();
        Self {
            revision: parsed.revision.clone(),
            partial,
            modules,
            links,
            bridges,
            bytes,
        }
    }

    pub(super) fn resolve(
        &self,
        root: &str,
        from: &Path,
        lang: &str,
        modules: &mut Modules,
    ) -> (Vec<Value>, bool) {
        let rel = |p: PathBuf| rel_forward(root, &p.to_string_lossy());
        let mut imports = Vec::with_capacity(self.modules.len() + self.links.len());
        for row in &self.modules {
            let resolved = modules.dependency(from, lang, row).map(rel);
            imports.push(json!({"line":row["line"],"spec":row["spec"],"resolved":resolved}));
        }
        for link in &self.links {
            let mut link = link.clone();
            link["resolved"] = json!(modules
                .script(from, link["spec"].as_str().unwrap())
                .map(rel));
            if let Some(spec) = link["preload"].as_str() {
                link["preload"] = json!(modules.script(from, spec).map(rel));
            }
            imports.push(link);
        }
        if crate::sfc::is_sfc_path(from) {
            imports.sort_by_key(|item| item["line"].as_u64());
        }
        (imports, self.partial || modules.limited)
    }

    /// Bind imported wrappers against this walk. A different alias target or
    /// a newly created file can change the peer without changing this source.
    pub(super) fn bridge_facts(
        &self,
        path: &str,
        imports: &[Value],
        remaining: usize,
    ) -> (Vec<Value>, bool) {
        let limit = remaining.min(BRIDGE_FACTS_PER_FILE);
        let mut selected = Vec::new();
        let mut truncated = false;
        for item in &self.bridges {
            if selected.len() >= limit {
                truncated = true;
                break;
            }
            let mut fact = item.clone();
            if item["factKind"] == "deferredCalls" {
                let Some(module) = imports
                    .iter()
                    .find(|edge| edge["spec"] == item["spec"] && edge["resolved"].is_string())
                else {
                    continue;
                };
                fact["module"] = module["resolved"].clone();
            }
            if item["factKind"] == "exposes"
                && (item["partial"] == true
                    || item["keys"].as_array().is_some_and(|keys| keys.len() > 128))
            {
                truncated = true;
            }
            fact["path"] = json!(path);
            selected.push(fact);
        }
        (selected, truncated)
    }
}

fn bridge_inputs(facts: &mut Value) -> Vec<Value> {
    let mut sites = Vec::new();
    let mut unconditional = 0;
    for key in [
        "ipc",
        "ffi",
        "exposes",
        "wrappers",
        "deferredCalls",
        "globalsDefined",
        "globalsUsed",
        "bridge",
    ] {
        let Some(items) = facts
            .get_mut(key)
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
        else {
            continue;
        };
        for mut item in items {
            if key == "bridge"
                && (item["receiver"]["local"] == true || item["receiver"]["uncertain"] == true)
            {
                continue;
            }
            if key == "wrappers"
                && !facts["moduleExports"]["names"]
                    .as_array()
                    .is_some_and(|names| names.contains(&item["name"]))
            {
                continue;
            }
            if key == "deferredCalls" && !item["imported"].is_string() {
                continue;
            }
            if !item.is_object() {
                continue;
            }
            item["factKind"] = json!(key);
            sites.push(item);
            // One extra guaranteed site proves clipping. Deferred calls may
            // be unresolved, so they cannot consume this allowance yet.
            unconditional += usize::from(key != "deferredCalls");
            if unconditional > BRIDGE_FACTS_PER_FILE {
                return sites;
            }
        }
    }
    sites
}

#[derive(Default)]
struct Snapshot {
    root: PathBuf,
    files: HashMap<String, Arc<Inputs>>,
    bytes: usize,
}

pub(crate) fn reset(root: Option<&Path>) {
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if root.is_none()
        || last
            .as_ref()
            .is_some_and(|s| root.and_then(|p| p.canonicalize().ok()).as_ref() == Some(&s.root))
    {
        *last = None;
    }
}

pub(super) struct Scan {
    pub files: Vec<String>,
    sizes: Vec<u64>,
    ready: Vec<Option<Result<Arc<Inputs>, V2Error>>>,
    cache: Option<Batch>,
    next: Snapshot,
}

impl Scan {
    pub(super) fn new(root: &Path, files: &[String]) -> Result<Self, V2Error> {
        let previous = LAST
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .filter(|s| s.root == root);
        let probe = |file: &String| {
            let path = Path::new(file).canonicalize()?;
            let meta = path
                .starts_with(root)
                .then(|| path.metadata().ok())
                .flatten()
                .filter(|m| m.is_file());
            let Some(meta) = meta else {
                return Err(V2Error::eparam(
                    "trace files must be inside the workspace",
                    "pass workspace source paths",
                ));
            };
            let path = path.to_string_lossy().into_owned();
            let hit = previous
                .as_ref()
                .and_then(|s| s.files.get(&path))
                .filter(|input| {
                    // A matching raw digest also proves UTF-8 and normalization
                    // would give the same text. Avoid a second stat and decode.
                    let matches = same_source(&path, meta.len(), &input.revision);
                    if !matches {
                        crate::source_index::invalidate(Path::new(&path));
                    }
                    matches
                })
                .cloned();
            Ok((path, meta.len(), hit.map(Ok)))
        };
        // Bound parallel whole-file reads even on machines with many cores.
        let mut paths = Vec::with_capacity(files.len());
        for chunk in files.chunks(PARALLEL_FILES) {
            paths.extend(chunk.par_iter().map(probe).collect::<Result<Vec<_>, _>>()?);
        }
        let (files, sizes, ready) = paths.into_iter().collect();
        Ok(Self {
            files,
            sizes,
            ready,
            cache: None,
            next: Snapshot {
                root: root.to_owned(),
                ..Snapshot::default()
            },
        })
    }

    /// Prepare a bounded batch of cache misses. Large sources run alone.
    /// Consume the results in file order, including per-file errors.
    fn prepare(&mut self, start: usize) {
        if self.ready[start].is_some() {
            return;
        }
        let mut indices = Vec::new();
        let mut group = Vec::new();
        let mut bytes = 0u64;
        for i in start..self.files.len() {
            if self.ready[i].is_some() {
                continue;
            }
            let file = &self.files[i];
            let Some(language) = trace_language(file) else {
                continue;
            };
            bytes = bytes.saturating_add(self.sizes[i]);
            if !group.is_empty() && bytes > PARALLEL_BYTES {
                break;
            }
            indices.push(i);
            group.push((Path::new(file), language));
            if group.len() == PARALLEL_FILES || bytes >= PARALLEL_BYTES {
                break;
            }
        }
        let cache = self
            .cache
            .get_or_insert_with(|| Batch::new(&self.next.root));
        for (i, loaded) in indices.into_iter().zip(cache.load_facts(&group)) {
            self.ready[i] = Some(loaded.and_then(|(parsed, facts)| {
                let (facts, partial) =
                    facts.ok_or_else(|| V2Error::eio("extraction declined", "narrow the query"))?;
                Ok(Arc::new(Inputs::extract(
                    Path::new(&self.files[i]),
                    &parsed,
                    facts,
                    partial,
                )))
            }));
        }
    }

    pub(super) fn take(&mut self, i: usize) -> Result<Arc<Inputs>, V2Error> {
        self.prepare(i);
        self.ready[i].take().expect("supported trace source")
    }

    pub(super) fn remember(&mut self, i: usize, input: Arc<Inputs>) {
        let next = &mut self.next;
        let file = &self.files[i];
        let size = file.len() + input.bytes;
        if next.files.len() < MAX_FILES && next.bytes + size <= MAX_BYTES {
            next.bytes += size;
            next.files.insert(file.clone(), input);
        }
    }
    pub(super) fn finish(self) {
        *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(self.next);
    }
}

pub(super) fn trace_language(file: &str) -> Option<&'static str> {
    crate::lang::detect_lang(file)
        .filter(|l| crate::lang::supported(l) && crate::facts::supports_trace_facts(l))
}

fn same_source(path: &str, size: u64, revision: &str) -> bool {
    if size > crate::budget::READ_SOURCE_BYTES {
        return false;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(size + 1)
        .read_to_end(&mut bytes)
        .is_ok_and(|n| n as u64 == size && crate::guard::sha256_hex(&bytes) == revision)
}
