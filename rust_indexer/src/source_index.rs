//! Bounded process-local cache for parsed source files used by static queries.
//!
//! The sidecar is long-lived, so repeated outline/unit/symbol queries can reuse
//! one Tree-sitter tree and symbol extraction. Every lookup checks file size
//! and the native modification and change times first. Search output continues to be verified from
//! current file contents by the search path.

use crate::budget::{V2Error, READ_SOURCE_BYTES};
use crate::collect::FileSyntax;
use crate::read_v2::read_source_limited;
use crate::symbol::Symbol;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, Weak};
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
    weight: AtomicUsize,
    pub(crate) sites: crate::static_query::index::FileFacts,
    trace_facts: OnceLock<Option<(serde_json::Value, bool)>>,
}

impl std::ops::Deref for ParsedSource {
    type Target = Summary;
    fn deref(&self) -> &Summary {
        &self.summary
    }
}

impl ParsedSource {
    pub fn cached_trace_facts(&self, language: &'static str) -> Option<(serde_json::Value, bool)> {
        self.trace_facts
            .get_or_init(|| {
                let result =
                    crate::facts::trace_facts_from_tree(&self.tree, &self.source, language);
                if let Some((facts, _)) = &result {
                    self.charge(crate::budget::json_bytes(facts));
                }
                result
            })
            .clone()
    }

    /// Charge each immutable, pointer-free table exactly once, outside the
    /// traversal. No cache lock is held while building or waiting for facts.
    pub(crate) fn table<'a, T>(
        &'a self,
        slot: &'a OnceLock<Box<[T]>>,
        build: impl FnOnce() -> Vec<T>,
    ) -> &'a [T] {
        slot.get_or_init(|| {
            let rows = build().into_boxed_slice();
            self.charge(std::mem::size_of_val(&*rows));
            rows
        })
    }

    fn charge(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let mut cache = index().lock().unwrap_or_else(|e| e.into_inner());
        // A second loader can still hold this parse in its in-flight cell.
        // Account for it even when the first publication was evicted.
        let next_weight = self.weight.fetch_add(bytes, Relaxed) + bytes;
        let Some(old_weight) = cache.files.get(&self.path).and_then(|entry| {
            std::ptr::eq(Arc::as_ptr(&entry.value), self).then_some(entry.weight)
        }) else {
            return;
        };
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
            return;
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
    inflight: HashMap<PathBuf, Weak<Generation>>,
}

// A load joins before reading. Reset/invalidate detach the entire generation,
// including readers that have not learned their content digest yet.
type Parse = OnceLock<Result<Arc<ParsedSource>, V2Error>>;
struct Generation {
    path: PathBuf,
    parses: Mutex<HashMap<(&'static str, String), Arc<Parse>>>,
}

impl Generation {
    fn join(cache: &mut Index, key: PathBuf) -> Arc<Self> {
        let slot = cache.inflight.entry(key.clone()).or_default();
        slot.upgrade().unwrap_or_else(|| {
            let generation = Arc::new(Generation {
                path: key,
                parses: Mutex::default(),
            });
            *slot = Arc::downgrade(&generation);
            generation
        })
    }

    fn current(&self, cache: &Index) -> bool {
        cache
            .inflight
            .get(&self.path)
            .is_some_and(|g| std::ptr::eq(g.as_ptr(), self))
    }

    fn cell(&self, language: &'static str, revision: &str) -> Arc<Parse> {
        let mut parses = self.parses.lock().unwrap_or_else(|e| e.into_inner());
        // Don't retain a history of versions under continuous overlapping reads.
        parses.retain(|(_, rev), cell| rev == revision || Arc::strong_count(cell) > 1);
        parses
            .entry((language, revision.to_owned()))
            .or_default()
            .clone()
    }
}

impl Drop for Generation {
    fn drop(&mut self) {
        let mut cache = index().lock().unwrap_or_else(|e| e.into_inner());
        // Only the last reader runs Drop. A replacement may already exist.
        if self.current(&cache) {
            cache.inflight.remove(&self.path);
        }
    }
}

static INDEX: OnceLock<Mutex<Index>> = OnceLock::new();

fn index() -> &'static Mutex<Index> {
    INDEX.get_or_init(|| Mutex::new(Index::default()))
}

fn cache_key(path: &Path) -> PathBuf {
    crate::paths::native_path(&crate::paths::canonical_or_parent(path)).into_owned()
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
/// Detaching the generation prevents a parse already in progress from publishing
/// a snapshot that raced with the mutation.
pub fn invalidate(path: &Path) {
    let key = cache_key(path);
    let mut cache = index()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(old) = cache.files.remove(&key) {
        cache.weight = cache.weight.saturating_sub(old.weight);
    }
    cache.inflight.remove(&key);
}

/// A content digest from the current read can also validate a warm tree.
pub fn by_revision(path: &Path, language: &str, revision: &str) -> Option<Arc<ParsedSource>> {
    // Walks start at a canonical root. A different spelling may miss here;
    // never reopen every file to resolve aliases on a digest-verified hit.
    // Publication, stamp hits, reset and invalidation still use cache_key.
    let key = crate::paths::native_path(path);
    let mut cache = index().lock().unwrap_or_else(|e| e.into_inner());
    let entry = cache.files.get_mut(key.as_ref())?;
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
    cache.inflight.retain(|key, _| !selected(key));
}

/// Return a cached parse when the file identity still matches, or parse and
/// replace the entry. `path` should already be canonical and inside the caller
/// workspace.
pub fn load(path: &Path, language: &'static str) -> Result<Arc<ParsedSource>, V2Error> {
    load_checked(path, language, None, READ_SOURCE_BYTES)
}

pub(super) fn load_checked(
    path: &Path,
    language: &'static str,
    expected_revision: Option<&str>,
    limit: u64,
) -> Result<Arc<ParsedSource>, V2Error> {
    let limit = limit.min(READ_SOURCE_BYTES);
    let before = stamp(path)?;
    if before.size > limit {
        return Err(V2Error::epage(
            format!(
                "{} exceeds the {}-byte AST source cap",
                path.display(),
                limit
            ),
            "use a streaming text read or narrow the query",
        ));
    }
    let key = cache_key(path);
    let inflight = {
        let mut cache = index()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = cache.files.get_mut(&key) {
            if entry.stamp == before
                && entry.language == language
                && expected_revision.is_none_or(|revision| revision == entry.value.revision)
            {
                entry.last_used = Instant::now();
                crate::metrics::source(true);
                return Ok(Arc::clone(&entry.value));
            }
        }
        if let Some(old) = cache.files.remove(&key) {
            cache.weight = cache.weight.saturating_sub(old.weight);
        }
        Generation::join(&mut cache, key)
    };

    crate::metrics::source(false);
    let (source, revision) = read_source_limited(&path.to_string_lossy(), limit)?;
    parse_read(path, language, before, inflight, source, revision)
}

/// A batch may use one verified stream for text and symbols. Join before
/// reading, even on a potential snapshot hit: a concurrent invalidation
/// must also retire a cold parse of these bytes.
pub(super) fn read_summary(
    path: &Path,
    language: &'static str,
    read: impl FnOnce() -> Result<(String, String), V2Error>,
    hydrate: impl FnOnce(&str) -> Option<(Vec<Symbol>, bool)>,
) -> Result<Arc<Summary>, V2Error> {
    let before = stamp(path)?;
    let key = cache_key(path);
    let inflight = Generation::join(&mut index().lock().unwrap_or_else(|e| e.into_inner()), key);
    let (source, revision) = read()?;
    if let Some(parsed) = by_revision(path, language, &revision) {
        crate::metrics::source(true);
        return Ok(parsed.summary.clone());
    }
    if let Some((symbols, partial)) = hydrate(&revision) {
        return Ok(Arc::new(Summary {
            source,
            revision,
            symbols,
            partial,
        }));
    }
    crate::metrics::source(false);
    let parsed = parse_read(path, language, before, inflight, source, revision)?;
    Ok(parsed.summary.clone())
}

fn parse_read(
    path: &Path,
    language: &'static str,
    before: Stamp,
    inflight: Arc<Generation>,
    source: String,
    revision: String,
) -> Result<Arc<ParsedSource>, V2Error> {
    let key = inflight.path.clone();
    #[cfg(test)]
    if let Some(hook) = tests::AFTER_READ.take() {
        hook();
    }
    // No index or generation lock is held while parsing or waiting. Each
    // caller still verifies its own file stamp and accounts its own miss.
    let cell = inflight.cell(language, &revision);
    let value = cell
        .get_or_init(|| {
            #[cfg(test)]
            tests::PARSES.set(tests::PARSES.get() + 1);
            let syntax = FileSyntax::parse(path, &source, language)
                .ok_or_else(|| V2Error::eio("source parser returned no tree", "retry the query"))?;
            let (symbols, partial) = syntax.symbols(&source, language);
            // This estimate covers source, syntax tree, and symbol rows. Lazy facts
            // extend it when first requested and can evict this or older entries.
            let weight = source.len().saturating_mul(8).saturating_add(8_192);
            Ok(Arc::new(ParsedSource {
                summary: Arc::new(Summary {
                    source,
                    revision,
                    symbols,
                    partial,
                }),
                tree: syntax.tree,
                path: key.clone(),
                weight: AtomicUsize::new(weight),
                sites: Default::default(),
                trace_facts: OnceLock::new(),
            }))
        })
        .clone()?;

    // Oversized files remain usable but do not consume the shared cache.
    if value.weight.load(Relaxed) > MAX_WEIGHT || before.changed.is_none() {
        return Ok(value);
    }
    let after = stamp(path)?;
    if after != before {
        return Ok(value);
    }

    let mut cache = index()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let weight = value.weight.load(Relaxed);
    if weight > MAX_WEIGHT || !inflight.current(&cache) {
        return Ok(value);
    }
    // Another caller may have populated this path while parsing happened
    // outside the lock. Reuse that value when it still describes this stamp.
    if let Some(entry) = cache.files.get_mut(&key) {
        if entry.stamp == before
            && entry.language == language
            && entry.value.revision == value.revision
        {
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

    thread_local! {
        pub(super) static AFTER_READ: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
        pub(super) static PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn concurrent_lazy_tables_charge_once_and_cannot_charge_a_replacement() {
        let path = std::env::temp_dir().join(format!(
            "forge-site-weight-{}.ts",
            crate::ledger::ticket_counter()
        ));
        std::fs::write(&path, "export function f() { return record.foo; }").unwrap();
        let parsed = load(&path, "typescript").unwrap();
        let base = parsed.weight.load(Relaxed);
        let builds = AtomicUsize::new(0);
        let slot = OnceLock::new();
        let gate = std::sync::Barrier::new(6);
        std::thread::scope(|workers| {
            for i in 0..6 {
                let (gate, parsed, builds, slot) = (&gate, &parsed, &builds, &slot);
                workers.spawn(move || {
                    gate.wait();
                    if i % 2 == 0 {
                        parsed.cached_trace_facts("typescript");
                    } else {
                        parsed.table(slot, || {
                            builds.fetch_add(1, Relaxed);
                            vec![0u32; 128]
                        });
                    }
                });
            }
        });
        assert_eq!(builds.load(Relaxed), 1);
        let trace = parsed.trace_facts.get().unwrap().as_ref().unwrap();
        let expected = base + 512 + crate::budget::json_bytes(&trace.0);
        let cached_weight = || index().lock().unwrap().files[&parsed.path].weight;
        assert_eq!(cached_weight(), expected);
        assert_eq!(parsed.weight.load(Relaxed), expected);
        invalidate(&path);
        let fresh = load(&path, "typescript").unwrap();
        assert!(!Arc::ptr_eq(&parsed, &fresh));
        parsed.table(&OnceLock::new(), || vec![0u64; 64]);
        assert_eq!(cached_weight(), base);
        invalidate(&path);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn concurrent_cold_reads_parse_each_language_once_and_keep_request_misses() {
        let path = std::env::temp_dir().join(format!(
            "forge-flight-{}.ts",
            crate::ledger::ticket_counter()
        ));
        std::fs::write(&path, "export function alpha() {}\n").unwrap();
        let gate = Arc::new(std::sync::Barrier::new(6));
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..6)
                .map(|i| {
                    let gate = gate.clone();
                    let path = &path;
                    scope.spawn(move || {
                        AFTER_READ.set(Some(Box::new(move || {
                            gate.wait();
                        })));
                        let result = crate::metrics::measure(
                            &serde_json::json!({"metrics":true}),
                            std::time::Duration::ZERO,
                            || {
                                let lang = if i % 2 == 0 {
                                    "typescript"
                                } else {
                                    "javascript"
                                };
                                let parsed = load(path, lang).unwrap();
                                assert_eq!(parsed.symbols[0].name, "alpha");
                                serde_json::json!({})
                            },
                        );
                        assert_eq!(
                            result["metrics"]["sourceCache"],
                            serde_json::json!({"hits":0,"misses":1})
                        );
                        PARSES.get()
                    })
                })
                .collect();
            let counts: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
            for offset in 0..2 {
                assert_eq!(
                    counts.iter().skip(offset).step_by(2).sum::<usize>(),
                    1,
                    "{counts:?}"
                );
            }
        });
        let key = cache_key(&path);
        assert!(!index().lock().unwrap().inflight.contains_key(&key));
        invalidate(&path);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn invalidation_and_scoped_reset_detach_inflight_parses() {
        let dir = std::env::temp_dir().join(format!(
            "forge-reset-flight-{}",
            crate::ledger::ticket_counter()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("a.ts");
        // Same revision after reset, explicit write invalidation, then an
        // external rewrite that leaves both reads in the same generation.
        for (change, detach) in [(false, true), (true, true), (true, false)] {
            std::fs::write(&path, "export function alpha() {}\n").unwrap();
            invalidate(&path);
            let (ready, wait) = std::sync::mpsc::channel();
            let (resume, paused) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                let file = &path;
                let old = scope.spawn(move || {
                    AFTER_READ.set(Some(Box::new(move || {
                        ready.send(()).unwrap();
                        paused
                            .recv_timeout(std::time::Duration::from_secs(10))
                            .unwrap();
                    })));
                    load(file, "typescript").unwrap()
                });
                wait.recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
                if change {
                    std::fs::write(&path, "export function bravo() {}\n").unwrap();
                    if detach {
                        invalidate(&path);
                    }
                } else {
                    reset(Some(&dir));
                }
                let fresh = load(&path, "typescript").unwrap();
                resume.send(()).unwrap();
                let stale = old.join().unwrap();
                assert!(!Arc::ptr_eq(&stale, &fresh));
                assert_eq!(stale.symbols[0].name, "alpha");
                assert_eq!(
                    fresh.symbols[0].name,
                    if change { "bravo" } else { "alpha" }
                );
                assert!(Arc::ptr_eq(&fresh, &load(&path, "typescript").unwrap()));
            });
        }
        reset(Some(&dir));
        std::fs::remove_dir_all(dir).unwrap();
    }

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
