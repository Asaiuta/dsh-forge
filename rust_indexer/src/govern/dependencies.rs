//! Reuse unresolved imports and bridge sites for unchanged content.
//! Config, package and missing-file probes still see the current workspace.
use super::rel_forward;
use crate::{
    budget::{json_bytes, V2Error},
    module_resolver::Modules,
    semantic_index::QueryBatch,
};
use rayon::prelude::*;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const MAX_FILES: usize = 8192;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const PARALLEL_FILES: usize = 8;
const PARALLEL_BYTES: u64 = 512 * 1024;
pub(super) const BRIDGE_FACTS_PER_FILE: usize = 128;
// Preserve a bounded pool before a query selects its kind and key. This is
// separate from the public per-file delivery limit shared with raw Trace.
const MAX_BRIDGE_INPUTS: usize = 2048;
const MAX_WORKSPACES: usize = 4;
static LAST: Mutex<Vec<Snapshot>> = Mutex::new(Vec::new());

pub(super) struct Inputs {
    revision: String,
    partial: bool,
    modules: Vec<Value>,
    links: Vec<Value>,
    bridges: Vec<Value>,
    bridges_clipped: bool,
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
        let (bridges, bridges_clipped) = bridge_inputs(&mut facts);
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
            bridges_clipped,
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
        filter: Option<&BridgeFilter>,
    ) -> (Vec<Value>, bool) {
        let limit = remaining.min(BRIDGE_FACTS_PER_FILE);
        let mut selected = Vec::new();
        let mut truncated = self.bridges_clipped;
        for item in &self.bridges {
            if filter.is_some_and(|f| !f.accepts(item)) {
                continue;
            }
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
            if item["factKind"] == "exposes" {
                if let Some(filter) = filter {
                    let namespace = item["name"].as_str().unwrap_or_default();
                    if let Some(keys) = fact.get_mut("keys").and_then(Value::as_array_mut) {
                        keys.retain(|key| {
                            key.as_str()
                                .is_some_and(|key| filter.wants_api(namespace, key))
                        });
                    }
                }
                truncated |= item["partial"] == true
                    || fact["keys"].as_array().is_some_and(|keys| keys.len() > 128);
            }
            fact["path"] = json!(path);
            selected.push(fact);
        }
        (selected, truncated)
    }
}

fn bridge_inputs(facts: &mut Value) -> (Vec<Value>, bool) {
    let mut sites = Vec::new();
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
            if sites.len() >= MAX_BRIDGE_INPUTS {
                return (sites, true);
            }
            item["factKind"] = json!(key);
            sites.push(item);
        }
    }
    (sites, false)
}

/// Only a namespace exposed somewhere in this scan can give a member
/// access a peer. Keep explicit issue lookups even without a known namespace.
#[derive(Default)]
struct BridgeNames {
    namespaces: HashSet<String>,
    globals: HashSet<String>,
    apis: HashMap<String, HashSet<String>>,
}

pub(crate) struct BridgeFilter<'a> {
    kind: Option<&'a str>,
    pub(super) key: Option<&'a str>,
    issues: bool,
    names: Option<BridgeNames>,
}

impl<'a> BridgeFilter<'a> {
    pub fn new(kind: Option<&'a str>, key: Option<&'a str>, issues: bool) -> Self {
        Self {
            kind,
            key,
            issues,
            names: None,
        }
    }

    fn has(&self, kind: &str) -> bool {
        self.kind.is_none_or(|k| k == kind)
    }

    pub(super) fn binary(&self) -> bool {
        self.has("ffi") && !self.issues
    }

    fn ipc_api(&self, namespace: &str, key: &str) -> bool {
        self.has("ipc")
            && !self.issues
            && self.names.as_ref().is_none_or(|names| {
                names
                    .apis
                    .get(namespace)
                    .is_some_and(|keys| keys.contains(key))
            })
    }

    fn wants_api(&self, namespace: &str, key: &str) -> bool {
        (self.has("preload")
            && self
                .key
                .is_none_or(|value| value.split_once('.') == Some((namespace, key))))
            || self.ipc_api(namespace, key)
    }

    fn accepts(&self, site: &Value) -> bool {
        let key_matches = |value: &Value| self.key.is_none_or(|key| value == key);
        let name = site["name"].as_str().unwrap_or_default();
        match site["factKind"].as_str() {
            Some("ipc" | "deferredCalls") => {
                self.has("ipc")
                    && match site["via"].as_str() {
                        Some("dynamic") => self.issues && key_matches(&site["expr"]),
                        Some("param") => false,
                        _ => key_matches(&site["channel"]),
                    }
            }
            Some("wrappers") => self.has("ipc"),
            Some("ffi") => self.binary() && key_matches(&site["name"]),
            Some("globalsDefined" | "globalsUsed") => {
                self.has("global")
                    && key_matches(&site["name"])
                    && (!self.issues || site["nested"] != true)
                    && (site["factKind"] == "globalsUsed"
                        || self.names.as_ref().is_none_or(|n| n.globals.contains(name)))
            }
            Some("exposes") => {
                let preload = self.has("preload")
                    && self
                        .key
                        .is_none_or(|key| key.split_once('.').is_some_and(|(ns, _)| ns == name));
                preload
                    || site["keys"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .any(|key| self.ipc_api(name, key))
            }
            Some("bridge") => {
                let Some(object) = site["receiver"]["object"].as_str() else {
                    return false;
                };
                self.wants_api(object, name)
                    && (self.issues && self.key.is_some()
                        || self
                            .names
                            .as_ref()
                            .is_none_or(|n| n.namespaces.contains(object)))
            }
            _ => false,
        }
    }
}

#[derive(Default)]
struct Snapshot {
    root: PathBuf,
    files: HashMap<String, Arc<Inputs>>,
    bytes: usize,
}

pub(crate) fn reset(root: Option<&Path>) {
    let mut cache = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if root.is_none() {
        cache.clear();
    } else if let Some(canon) = root.and_then(|p| p.canonicalize().ok()) {
        cache.retain(|s| s.root != canon);
    }
}

pub(super) struct Scan<'a> {
    pub files: Vec<String>,
    sizes: Vec<u64>,
    ready: Vec<Option<Result<Arc<Inputs>, V2Error>>>,
    cache: &'a mut QueryBatch,
    next: Snapshot,
}

impl<'a> Scan<'a> {
    /// Look ahead using the same bounded inputs that the resolver consumes.
    /// If the whole scope does not fit, fall back to kind/key filtering. A
    /// partial name set would drop valid peers from a later file.
    pub(super) fn index_names(&mut self, filter: &mut BridgeFilter) {
        if filter.kind == Some("ffi") || filter.kind == Some("ipc") && filter.issues {
            return;
        }
        let mut names = BridgeNames::default();
        let mut bytes = 0;
        for i in 0..self.files.len() {
            if trace_language(&self.files[i]).is_none() {
                continue;
            }
            self.prepare(i);
            let Some(Ok(input)) = &self.ready[i] else {
                continue;
            };
            bytes += input.bytes + self.files[i].len();
            if bytes > MAX_BYTES || i >= MAX_FILES || input.bridges_clipped {
                return;
            }
            for site in &input.bridges {
                match site["factKind"].as_str() {
                    Some("exposes") if site["dynamic"] != true => {
                        if let Some(name) = site["name"].as_str() {
                            names.namespaces.insert(name.to_owned());
                        }
                    }
                    Some("globalsUsed") => {
                        if let Some(name) = site["name"].as_str() {
                            names.globals.insert(name.to_owned());
                        }
                    }
                    Some("ipc" | "deferredCalls") if filter.accepts(site) => {
                        if let Some((object, key)) =
                            site["api"].as_str().and_then(|s| s.split_once('.'))
                        {
                            names
                                .apis
                                .entry(object.to_owned())
                                .or_default()
                                .insert(key.to_owned());
                        }
                    }
                    _ => {}
                }
            }
        }
        filter.names = Some(names);
    }

    pub(super) fn new(root: &Path, files: &[String], cache: &'a mut QueryBatch) -> Result<Self, V2Error> {
        let previous = {
            let mut cache = LAST.lock().unwrap_or_else(|e| e.into_inner());
            cache
                .iter()
                .position(|s| s.root == root)
                .map(|idx| cache.remove(idx))
        };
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
            cache,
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
        let cache = self.cache.get(&self.next.root);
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
        let mut cache = LAST.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|s| s.root != self.next.root);
        if cache.len() >= MAX_WORKSPACES {
            cache.remove(0);
        }
        cache.push(self.next);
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
