//! Bounded process-local cache for parsed source files used by static queries.
//!
//! The sidecar is long-lived, so repeated outline/unit/symbol queries can reuse
//! one Tree-sitter tree and symbol extraction. Every lookup checks file size
//! and the native modification and change times first. Search output continues to be verified from
//! current file contents by the search path.

use crate::budget::{V2Error, READ_SOURCE_BYTES};
use crate::collect::FileSyntax;
use crate::read_v2::read_source;
use crate::symbol::Symbol;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, UNIX_EPOCH};
use tree_sitter::Tree;

const MAX_FILES: usize = 1_024;
const MAX_WEIGHT: usize = 64 * 1024 * 1024;

pub struct Summary {
    pub source: String,
    pub revision: String,
    pub symbols: Vec<Symbol>,
    pub partial: bool,
}

pub struct ParsedSource {
    pub summary: Arc<Summary>,
    pub tree: Tree,
    path: PathBuf,
    base_weight: usize,
    trace_facts: OnceLock<Option<(serde_json::Value, bool)>>,
    trace_weight: OnceLock<usize>,
}

impl std::ops::Deref for ParsedSource {
    type Target = Summary;
    fn deref(&self) -> &Summary {
        &self.summary
    }
}

impl ParsedSource {
    pub fn trace_facts(&self, language: &'static str) -> Option<(serde_json::Value, bool)> {
        self.trace_facts
            .get_or_init(|| crate::facts::trace_facts_from_tree(&self.tree, &self.source, language))
            .clone()
    }

    pub fn cached_trace_facts(&self, language: &'static str) -> Option<(serde_json::Value, bool)> {
        let result = self.trace_facts(language);
        let fact_weight = *self.trace_weight.get_or_init(|| {
            result
                .as_ref()
                .map_or(0, |(facts, _)| crate::budget::json_bytes(facts))
        });
        let mut cache = index()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(old_weight) = cache.files.get(&self.path).and_then(|entry| {
            std::ptr::eq(Arc::as_ptr(&entry.value), self).then_some(entry.weight)
        }) else {
            return result;
        };
        let next_weight = self.base_weight.saturating_add(fact_weight);
        cache.weight = cache
            .weight
            .saturating_sub(old_weight)
            .saturating_add(next_weight);
        if let Some(entry) = cache.files.get_mut(&self.path) {
            entry.weight = next_weight;
        }
        if next_weight > MAX_WEIGHT {
            if let Some(old) = cache.files.remove(&self.path) {
                cache.weight = cache.weight.saturating_sub(old.weight);
            }
            return result;
        }
        while cache.weight > MAX_WEIGHT {
            let Some(oldest) = cache
                .files
                .iter()
                .filter(|(path, _)| **path != self.path)
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(path, _)| path.clone())
            else {
                break;
            };
            if let Some(old) = cache.files.remove(&oldest) {
                cache.weight = cache.weight.saturating_sub(old.weight);
            }
        }
        result
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified_ns: u128,
    changed: Option<i128>,
    size: u64,
}

struct Entry {
    stamp: Stamp,
    language: &'static str,
    value: Arc<ParsedSource>,
    weight: usize,
    last_used: Instant,
}

#[derive(Default)]
struct Index {
    files: HashMap<PathBuf, Entry>,
    weight: usize,
    path_generation: HashMap<PathBuf, u64>,
    inflight: HashMap<PathBuf, usize>,
}

struct InflightLoad {
    path: PathBuf,
}

impl Drop for InflightLoad {
    fn drop(&mut self) {
        let mut cache = index()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let finished = match cache.inflight.get_mut(&self.path) {
            Some(count) => {
                *count = count.saturating_sub(1);
                *count == 0
            }
            None => false,
        };
        if finished {
            cache.inflight.remove(&self.path);
            cache.path_generation.remove(&self.path);
        }
    }
}

static INDEX: OnceLock<Mutex<Index>> = OnceLock::new();

fn index() -> &'static Mutex<Index> {
    INDEX.get_or_init(|| Mutex::new(Index::default()))
}

fn cache_key(path: &Path) -> PathBuf {
    let canonical: std::io::Result<PathBuf> = path.canonicalize().or_else(|_| {
        let parent = path
            .parent()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?
            .canonicalize()?;
        let name = path
            .file_name()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
        Ok(parent.join(name))
    });
    let candidate = canonical.unwrap_or_else(|_| path.to_path_buf());
    let raw = candidate.to_string_lossy();
    #[cfg(windows)]
    let normalized = {
        let unc = raw
            .strip_prefix(r"\\?\UNC\")
            .map(|tail| format!(r"\\{tail}"));
        unc.unwrap_or_else(|| raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string())
            .replace('/', r"\")
    };
    #[cfg(not(windows))]
    let normalized = raw.replace('\\', "/");
    PathBuf::from(normalized)
}

fn stamp(path: &Path) -> Result<Stamp, V2Error> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        V2Error::eio(
            format!("stat {}: {error}", path.display()),
            "check the source path and retry",
        )
    })?;
    if !metadata.is_file() {
        return Err(V2Error::eio(
            format!("not a file: {}", path.display()),
            "pass a source file path",
        ));
    }
    let modified_ns = metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    Ok(Stamp {
        modified_ns,
        changed: crate::stamp::change(path),
        size: metadata.len(),
    })
}

/// Drop one cached parse after a successful in-process write, removal, or move.
/// A generation bump also prevents a parse already in progress from publishing
/// a snapshot that raced with the mutation.
pub fn invalidate(path: &Path) {
    let key = cache_key(path);
    let mut cache = index()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(old) = cache.files.remove(&key) {
        cache.weight = cache.weight.saturating_sub(old.weight);
    }
    if cache.inflight.contains_key(&key) {
        let generation = cache.path_generation.entry(key).or_default();
        *generation = generation.wrapping_add(1);
    }
}

/// A content digest from the current read can also validate a warm tree.
pub fn by_revision(path: &Path, language: &str, revision: &str) -> Option<Arc<ParsedSource>> {
    let key = cache_key(path);
    let mut cache = index().lock().unwrap_or_else(|e| e.into_inner());
    let entry = cache.files.get_mut(&key)?;
    if entry.language != language || entry.value.revision != revision {
        return None;
    }
    entry.last_used = Instant::now();
    Some(entry.value.clone())
}

/// Clear parsed trees on a cache reset. In-flight entries already use
/// generations to prevent publication across an invalidation.
pub fn reset(root: Option<&Path>) {
    let root = root.map(cache_key);
    let mut cache = index().lock().unwrap_or_else(|e| e.into_inner());
    let selected = |file: &Path| root.as_ref().is_none_or(|r| file.starts_with(r));
    cache.files.retain(|key, _| !selected(key));
    cache.weight = cache.files.values().map(|e| e.weight).sum();
    for (key, generation) in &mut cache.path_generation {
        if selected(key) {
            *generation = generation.wrapping_add(1);
        }
    }
}

/// Return a cached parse when the file identity still matches, or parse and
/// replace the entry. `path` should already be canonical and inside the caller
/// workspace.
pub fn load(path: &Path, language: &'static str) -> Result<Arc<ParsedSource>, V2Error> {
    let before = stamp(path)?;
    if before.size > READ_SOURCE_BYTES {
        return Err(V2Error::epage(
            format!(
                "{} exceeds the {}-byte AST source cap",
                path.display(),
                READ_SOURCE_BYTES
            ),
            "use a streaming text read or narrow the query",
        ));
    }
    let key = cache_key(path);
    let (generation, _inflight) = {
        let mut cache = index()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = cache.files.get_mut(&key) {
            if entry.stamp == before && entry.language == language {
                entry.last_used = Instant::now();
                crate::metrics::source(true);
                return Ok(Arc::clone(&entry.value));
            }
        }
        if let Some(old) = cache.files.remove(&key) {
            cache.weight = cache.weight.saturating_sub(old.weight);
        }
        let generation = *cache.path_generation.entry(key.clone()).or_default();
        *cache.inflight.entry(key.clone()).or_default() += 1;
        (generation, InflightLoad { path: key.clone() })
    };

    crate::metrics::source(false);
    let (source, revision) = read_source(&path.to_string_lossy())?;
    let syntax = FileSyntax::parse(path, &source, language)
        .ok_or_else(|| V2Error::eio("source parser returned no tree", "retry the query"))?;
    let (symbols, partial) = syntax.symbols(&source, language);
    // This estimate covers source, syntax tree, and symbol rows. Lazy facts
    // extend it when first requested and can evict this or older entries.
    let weight = source.len().saturating_mul(8).saturating_add(8_192);
    let value = Arc::new(ParsedSource {
        summary: Arc::new(Summary {
            source,
            revision,
            symbols,
            partial,
        }),
        tree: syntax.tree,
        path: key.clone(),
        base_weight: weight,
        trace_facts: OnceLock::new(),
        trace_weight: OnceLock::new(),
    });

    // Oversized files remain usable but do not consume the shared cache.
    if weight > MAX_WEIGHT || before.changed.is_none() {
        return Ok(value);
    }
    let after = stamp(path)?;
    if after != before {
        return Ok(value);
    }

    let mut cache = index()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache.path_generation.get(&key).copied().unwrap_or(0) != generation {
        return Ok(value);
    }
    // Another caller may have populated this path while parsing happened
    // outside the lock. Reuse that value when it still describes this stamp.
    if let Some(entry) = cache.files.get_mut(&key) {
        if entry.stamp == before && entry.language == language {
            entry.last_used = Instant::now();
            return Ok(Arc::clone(&entry.value));
        }
    }
    if let Some(old) = cache.files.remove(&key) {
        cache.weight = cache.weight.saturating_sub(old.weight);
    }
    while cache.weight.saturating_add(weight) > MAX_WEIGHT || cache.files.len() >= MAX_FILES {
        let Some(oldest) = cache
            .files
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(path, _)| path.clone())
        else {
            break;
        };
        if let Some(old) = cache.files.remove(&oldest) {
            cache.weight = cache.weight.saturating_sub(old.weight);
        }
    }
    cache.weight = cache.weight.saturating_add(weight);
    cache.files.insert(
        key,
        Entry {
            stamp: before,
            language,
            value: Arc::clone(&value),
            weight,
            last_used: Instant::now(),
        },
    );
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn reuses_parse_and_invalidates_after_file_change() {
        let path = std::env::temp_dir().join(format!(
            "forge-source-index-{}-{}.ts",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, "export function alpha() { return 1; }\n").unwrap();
        let first = load(&path, "typescript").unwrap();
        let warm = load(&path, "typescript").unwrap();
        assert!(Arc::ptr_eq(&first, &warm));
        assert_eq!(first.symbols[0].name, "alpha");

        std::fs::write(&path, "export function beta() { return 22; }\n").unwrap();
        let changed = load(&path, "typescript").unwrap();
        assert!(!Arc::ptr_eq(&first, &changed));
        assert_eq!(changed.symbols[0].name, "beta");
        assert_ne!(changed.revision, first.revision);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn external_rewrite_with_restored_mtime_refreshes_cached_symbols() {
        let path = std::env::temp_dir().join(format!(
            "forge-cache-external-{}-{}.ts",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, "export function alpha() {}\n").unwrap();
        let first = load(&path, "typescript").unwrap();
        let modified = path.metadata().unwrap().modified().unwrap();
        std::fs::write(&path, "export function bravo() {}\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let changed = load(&path, "typescript").unwrap();
        assert_ne!(first.revision, changed.revision);
        assert_eq!(changed.symbols[0].name, "bravo");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn atomic_write_invalidates_same_size_same_timestamp_sources() {
        let path = std::env::temp_dir().join(format!(
            "forge-source-index-same-stamp-{}-{}.ts",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, "export function alpha() { return 1; }\n").unwrap();
        let first = load(&path, "typescript").unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();

        let replacement = "export function bravo() { return 2; }\n";
        assert_eq!(replacement.len(), first.source.len());
        crate::ledger::atomic_write(&path, replacement.as_bytes()).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();

        let before_invalidation = load(&path, "typescript").unwrap();
        assert!(!Arc::ptr_eq(&first, &before_invalidation));
        assert_eq!(before_invalidation.symbols[0].name, "bravo");
        let _ = std::fs::remove_file(path);
    }
}
