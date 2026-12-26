//! Persistent workspace trigram inverted index with background reconciliation.
//!
//! Maintains an in-memory LRU registry (up to 4 canonical workspace roots) of
//! per-workspace trigram inverted indexes, backed by gzipped snapshots
//! (`index.v1.gz`) stored beside the workspace ledger (`ledger::store_for`) and
//! incrementally invalidated via [`crate::watcher::DirWatcher`] plus proactive
//! [`mark_dirty`] calls from Forge write paths.
//!
//! # Zero-false-negative invariants
//! - Files larger than 256 KiB, files with > 131,072 unique trigrams, files
//!   containing NUL bytes, unreadable files, and files containing Unicode
//!   characters that case-fold to ASCII (`K`, `ſ`, `ß`, `ẞ`, `İ`, `ﬀ..ﬆ`) are
//!   placed in `always_match` so no valid match can ever be pruned.
//! - Queries with no terms, any term shorter than 3 bytes, or any non-ASCII
//!   term under `insensitive = true` return `None` so callers fall back to a
//!   full walk.
//! - Returned candidate lists always include `always_match` files, deduplicated
//!   and sorted.

use crate::ledger;
use crate::paths::{
    fold_path_case as path_key, native_path, relative_forward, to_forward_slash, watch_relative,
};
use crate::watcher::DirWatcher;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

const MAX_WORKSPACES: usize = 4;
const SAVE_DELAY: Duration = Duration::from_millis(100);
// Bound both the decoded snapshot and live postings. An over-budget workspace
// must fall back as a whole; truncating a postings list loses valid matches.
const MAX_FILES: usize = 32_768;
const MAX_POSTINGS: usize = 4 * 1024 * 1024;
const MAX_DISTINCT_GRAMS: usize = 256 * 1024;
const MAX_PATH_BYTES: usize = 8 * 1024 * 1024;
const MAX_SNAPSHOT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_INDEXED_FILE_BYTES: u64 = 256 * 1024;
const MAX_UNIQUE_TRIGRAMS: usize = 131_072;
const MAX_DIRTY_QUEUE: usize = 2_048;

const SCHEMA_VERSION: u32 = 2;
const EXTRACTOR_VERSION: u32 = 1;
const INDEX_FILE_NAME: &str = "index.v1.gz";
const PERSIST_MAGIC: &[u8; 4] = b"DFWI";
const MAX_PERSIST_HEADER_BYTES: usize = 16 * 1024 * 1024;

static REGISTRY: OnceLock<Mutex<IndexRegistry>> = OnceLock::new();

#[derive(Default)]
struct IndexRegistry {
    entries: HashMap<String, Arc<Workspace>>,
    lru: VecDeque<String>,
}

impl IndexRegistry {
    fn get_or_create(&mut self, key: String, root: PathBuf, store_root: String) -> Arc<Workspace> {
        self.lru.retain(|k| k != &key);
        self.lru.push_back(key.clone());
        if let Some(ws) = self.entries.get(&key) {
            return Arc::clone(ws);
        }
        if self.entries.len() >= MAX_WORKSPACES {
            if let Some(old) = self.lru.pop_front() {
                self.invalidate(&old);
            }
        }
        let ws = Arc::new(Workspace {
            root,
            store: ledger::store_for(&store_root),
            state: Mutex::default(),
            wake: Condvar::new(),
            retired: AtomicBool::new(false),
            writer: Mutex::new(()),
            #[cfg(test)]
            after_walk: Mutex::default(),
        });
        self.entries.insert(key, Arc::clone(&ws));
        ws
    }

    fn invalidate(&mut self, key: &str) {
        self.lru.retain(|k| k != key);
        if let Some(ws) = self.entries.remove(key) {
            ws.retire();
        }
    }
}

fn registry() -> &'static Mutex<IndexRegistry> {
    REGISTRY.get_or_init(|| Mutex::new(IndexRegistry::default()))
}

// A slot is one generation. Only its worker can mutate the index, and only
// while the index is private. A query never waits for a walk or compression.
struct Workspace {
    root: PathBuf,
    store: ledger::StorePaths,
    state: Mutex<State>,
    wake: Condvar,
    retired: AtomicBool,
    writer: Mutex<()>,
    #[cfg(test)]
    after_walk: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[derive(Default)]
struct State {
    watcher: Option<DirWatcher>,
    index: Option<Arc<WorkspaceIndex>>,
    pending: Changes,
    running: bool,
    disabled: bool,
}

#[derive(Default)]
struct Changes {
    paths: HashSet<String>,
    full: bool,
}

impl Changes {
    fn any(&self) -> bool {
        self.full || !self.paths.is_empty()
    }

    fn enqueue(&mut self, rel: String) {
        if self.full {
            return;
        }
        if rel.is_empty()
            || crate::walk::changes_visibility(&rel)
            || self.paths.len() >= MAX_DIRTY_QUEUE
        {
            self.paths.clear();
            self.full = true;
        } else {
            self.paths.insert(rel);
        }
    }
}

impl State {
    fn drain(&mut self, root: &Path) -> bool {
        let Some(watcher) = &self.watcher else {
            return false;
        };
        self.merge(root, watcher.drain())
    }

    fn merge(&mut self, root: &Path, delta: crate::watcher::WatchDelta) -> bool {
        if delta.failed {
            self.disabled = true;
            return false;
        }
        if delta.needs_full_rescan {
            self.pending.enqueue(String::new());
        } else {
            for path in delta.dirty_paths {
                self.pending
                    .enqueue(watch_relative(root, &path).unwrap_or_default());
            }
        }
        !delta.busy
    }
}

// Evictions can overlap a retiring worker. Count those workers too; there is
// no unbounded work queue and a later query can retry a missed admission.
static WORKERS: AtomicUsize = AtomicUsize::new(0);
struct WorkerPermit;
impl Drop for WorkerPermit {
    fn drop(&mut self) {
        WORKERS.fetch_sub(1, Ordering::Release);
    }
}

impl Workspace {
    fn retire(&self) {
        self.retired.store(true, Ordering::Release);
        self.wake.notify_one();
        // Fence an atomic replacement already in progress, never a build or gzip.
        drop(self.writer.lock().unwrap_or_else(|e| e.into_inner()));
    }

    fn schedule(self: &Arc<Self>, state: &mut State) {
        if state.disabled || self.retired.load(Ordering::Acquire) {
            return;
        }
        if state.running {
            self.wake.notify_one();
            return;
        }
        let previous = WORKERS.fetch_add(1, Ordering::Acquire);
        let permit = WorkerPermit;
        if previous >= MAX_WORKSPACES {
            return;
        }
        let ws = Arc::clone(self);
        state.running = std::thread::Builder::new()
            .name("forge-search-index".into())
            .spawn(move || {
                let _permit = permit;
                ws.run();
            })
            .is_ok();
    }

    fn candidates(self: &Arc<Self>, terms: &[&str], insensitive: bool) -> Option<Vec<PathBuf>> {
        let mut state = self.state.try_lock().ok()?;
        if state.disabled || self.retired.load(Ordering::Acquire) {
            return None;
        }
        let settled = state.drain(&self.root);
        if state.index.is_none() || state.pending.any() {
            self.schedule(&mut state);
            return None;
        }
        if !settled {
            return None;
        }
        state.index.as_ref()?.query_candidates(terms, insensitive)
    }

    fn run(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.watcher.is_none() {
            drop(state);
            // Arm before both hydration and enumeration. Forge writes queue in
            // the slot even while the watcher is starting or the index is private.
            let watcher = DirWatcher::start(self.root.clone());
            state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.disabled = watcher.is_none();
            state.watcher = watcher;
        }
        let mut unsaved = false;
        while !state.disabled && !self.retired.load(Ordering::Acquire) {
            if state.index.is_none() || state.pending.any() {
                let previous = state.index.take();
                let changes = std::mem::take(&mut state.pending);
                drop(state);
                let result = self.build(previous, changes);
                state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some((index, changed)) = result else {
                    // A partial walk or overlapping transaction must not publish.
                    // Retry from disk on demand, not in a tight failure loop.
                    break;
                };
                unsaved |= changed;
                state.drain(&self.root);
                if self.retired.load(Ordering::Acquire) || state.disabled {
                    break;
                }
                // If new changes arrived, the next pass takes this image back
                // under the same lock. No reader can observe the intermediate state.
                state.index = Some(Arc::new(index));
                continue;
            }
            if !unsaved {
                break;
            }
            // Publish to readers before saving. Coalesce bursts, including
            // notifications that arrive without a foreground query.
            let (guard, timeout) = self
                .wake
                .wait_timeout_while(state, SAVE_DELAY, |s| {
                    !s.pending.any() && !self.retired.load(Ordering::Acquire)
                })
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            if !timeout.timed_out() || !state.drain(&self.root) || state.pending.any() {
                continue;
            }
            let image = Arc::clone(state.index.as_ref().unwrap());
            drop(state);
            // If a custom data directory is itself searchable, rewriting the
            // cache would feed its own change back into the worker forever.
            let target = self.store.dir.join(INDEX_FILE_NAME);
            let searchable = relative_forward(&self.root, &target).is_some_and(|rel| {
                image.path_to_id.contains_key(&path_key(&rel))
            });
            let encoded = if searchable {
                None
            } else {
                image.encode(&self.retired)
            };
            drop(image);
            state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.drain(&self.root) || state.pending.any() {
                continue;
            }
            drop(state);
            if let Some(bytes) = encoded {
                let _write = self.writer.lock().unwrap_or_else(|e| e.into_inner());
                if !self.retired.load(Ordering::Acquire) {
                    let _ = ledger::atomic_write(&target, &bytes);
                }
            }
            unsaved = false;
            state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.drain(&self.root);
        }
        state.running = false;
        self.wake.notify_all();
    }

    fn build(
        &self,
        previous: Option<Arc<WorkspaceIndex>>,
        changes: Changes,
    ) -> Option<(WorkspaceIndex, bool)> {
        let cold = previous.is_none();
        let mut index = match previous {
            Some(image) => Arc::try_unwrap(image).ok()?,
            None => WorkspaceIndex::new(self.root.clone()),
        };
        let dirty = (!cold && !changes.full).then_some(changes.paths);
        let hydrated =
            cold && index.hydrate_from_disk(&self.store.dir.join(INDEX_FILE_NAME), &self.retired);
        let changed = ledger::with_consistent_read(&self.store, || {
            let changed = index.reconcile(dirty, &self.retired);
            #[cfg(test)]
            if let Some(hook) = self.after_walk.lock().unwrap().take() {
                hook();
            }
            Ok(changed)
        })
        .ok()?;
        if index.over_budget() {
            // A query on a huge tree must not continuously rebuild the same
            // oversized prefix. Eviction/reset allows a fresh attempt.
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .disabled = true;
        }
        Some((index, changed? || (cold && !hydrated)))
    }
}

struct IndexedFile {
    rel_path: String,
    digest: Option<String>,
    always_match: bool,
    trigrams: Vec<[u8; 3]>,
}

struct WorkspaceIndex {
    root: PathBuf,
    postings: usize,
    path_bytes: usize,
    files: Vec<Option<IndexedFile>>,
    free_ids: Vec<u32>,
    path_to_id: HashMap<String, u32>,
    trigrams: HashMap<[u8; 3], Vec<u32>>,
    always_match: Vec<u32>,
}

#[derive(Serialize, Deserialize)]
struct PersistedHeader {
    schema_version: u32,
    extractor_version: u32,
    files: Vec<PersistedFileMeta>,
}

#[derive(Serialize, Deserialize)]
struct PersistedFileMeta {
    rel_path: String,
    digest: Option<String>,
    always_match: bool,
    trigram_count: u32,
}

impl WorkspaceIndex {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            postings: 0,
            path_bytes: 0,
            files: Vec::new(),
            free_ids: Vec::new(),
            path_to_id: HashMap::new(),
            trigrams: HashMap::new(),
            always_match: Vec::new(),
        }
    }

    fn reconcile(&mut self, dirty: Option<HashSet<String>>, retired: &AtomicBool) -> Option<bool> {
        // Walk only the branches leading to changed paths. Starting at the
        // workspace root preserves ignore precedence, anchored rules, excluded
        // parents and symlink pruning, even for files not seen on the last walk.
        let mut pending = HashSet::new();
        let mut visit = HashSet::new();
        let mut visit_bytes = 0;
        if let Some(paths) = &dirty {
            for rel in paths {
                let path = self.root.join(rel);
                if path.is_dir() {
                    return self.reconcile(None, retired);
                }
                pending.insert(path_key(rel));
                for ancestor in path.ancestors() {
                    let key = path_key(&to_forward_slash(ancestor));
                    visit_bytes += key.len();
                    if visit_bytes > MAX_PATH_BYTES {
                        return self.reconcile(None, retired);
                    }
                    visit.insert(key);
                    if ancestor == self.root {
                        break;
                    }
                }
            }
        } else {
            pending.extend(self.path_to_id.keys().cloned());
        }
        let full = dirty.is_none();
        let walker = crate::walk::builder(&self.root, move |path| {
            full || visit.contains(&path_key(&to_forward_slash(path)))
        });
        let mut changed = false;
        for entry in walker.build() {
            if retired.load(Ordering::Acquire) {
                return None;
            }
            let entry = entry.ok()?;
            if entry.error().is_some() {
                return None;
            }
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let path = entry.path();
            let rel = crate::paths::relative_utf8(&self.root, path)?;
            let key = path_key(&rel);
            pending.remove(&key);
            let bytes = read_indexable(path, entry.metadata().ok()?.len());
            let digest = bytes.as_deref().map(crate::guard::sha256_hex);
            if self
                .path_to_id
                .get(&key)
                .and_then(|&id| self.files[id as usize].as_ref())
                .is_some_and(|file| {
                    file.rel_path == rel
                        && file.digest == digest
                        && (file.always_match
                            || !file.trigrams.is_empty()
                            || bytes.as_ref().is_some_and(|b| b.len() < 3))
                })
            {
                continue;
            }
            let (always_match, trigrams) = bytes
                .as_deref()
                .map(extract_file_trigrams)
                .unwrap_or_else(|| (true, Vec::new()));
            self.insert_indexed(IndexedFile {
                rel_path: rel,
                digest,
                always_match,
                trigrams,
            })?;
            changed = true;
        }
        if !full && !pending.is_empty() {
            // A deleted directory can produce just one notification.
            let descendants: Vec<_> = self
                .path_to_id
                .keys()
                .filter(|key| {
                    key.match_indices('/')
                        .any(|(i, _)| pending.contains(&key[..i]))
                })
                .cloned()
                .collect();
            pending.extend(descendants);
        }
        for key in pending {
            changed |= self.remove_by_key(&key);
        }
        Some(changed)
    }

    fn over_budget(&self) -> bool {
        self.files.len() > MAX_FILES
            || self.postings > MAX_POSTINGS
            || self.path_bytes > MAX_PATH_BYTES
            || self.trigrams.len() > MAX_DISTINCT_GRAMS
    }

    fn insert_indexed(&mut self, file: IndexedFile) -> Option<()> {
        let key = path_key(&file.rel_path);
        let id = if let Some(&existing_id) = self.path_to_id.get(&key) {
            self.detach_file_postings(existing_id);
            existing_id
        } else if let Some(reused) = self.free_ids.pop() {
            self.path_to_id.insert(key, reused);
            reused
        } else {
            let next = self.files.len() as u32;
            self.files.push(None);
            self.path_to_id.insert(key, next);
            next
        };

        self.postings += file.trigrams.len();
        self.path_bytes += file.rel_path.len();
        if self.over_budget() {
            return None;
        }
        if file.always_match {
            insert_sorted(&mut self.always_match, id);
        } else {
            for &gram in &file.trigrams {
                let list = self.trigrams.entry(gram).or_default();
                insert_sorted(list, id);
                if self.trigrams.len() > MAX_DISTINCT_GRAMS {
                    return None;
                }
            }
        }
        self.files[id as usize] = Some(file);
        Some(())
    }

    fn detach_file_postings(&mut self, id: u32) {
        let Some(old) = self.files.get_mut(id as usize).and_then(|slot| slot.take()) else {
            return;
        };
        self.postings -= old.trigrams.len();
        self.path_bytes -= old.rel_path.len();
        if old.always_match {
            remove_sorted(&mut self.always_match, id);
        } else {
            for gram in old.trigrams {
                let remove_entry = if let Some(list) = self.trigrams.get_mut(&gram) {
                    remove_sorted(list, id);
                    list.is_empty()
                } else {
                    false
                };
                if remove_entry {
                    self.trigrams.remove(&gram);
                }
            }
        }
    }

    fn remove_by_key(&mut self, key: &str) -> bool {
        let Some(id) = self.path_to_id.remove(key) else {
            return false;
        };
        self.detach_file_postings(id);
        self.free_ids.push(id);
        true
    }

    fn encode(&self, retired: &AtomicBool) -> Option<Vec<u8>> {
        let mut header_files = Vec::with_capacity(self.path_to_id.len());

        for slot in &self.files {
            let Some(file) = slot.as_ref() else { continue };
            let count = if file.always_match {
                0
            } else {
                file.trigrams.len()
            };
            header_files.push(PersistedFileMeta {
                rel_path: file.rel_path.clone(),
                digest: file.digest.clone(),
                always_match: file.always_match,
                trigram_count: count as u32,
            });
        }

        let header = PersistedHeader {
            schema_version: SCHEMA_VERSION,
            extractor_version: EXTRACTOR_VERSION,
            files: header_files,
        };
        let header_json = serde_json::to_vec(&header).ok()?;
        if header_json.len() > MAX_PERSIST_HEADER_BYTES {
            return None;
        }
        let header_len = header_json.len() as u32;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        if encoder.write_all(PERSIST_MAGIC).is_err()
            || encoder.write_all(&header_len.to_le_bytes()).is_err()
            || encoder.write_all(&header_json).is_err()
        {
            return None;
        }

        let mut raw_buf = Vec::with_capacity((self.postings * 3).min(1024 * 1024));
        for slot in &self.files {
            let Some(file) = slot.as_ref() else { continue };
            if retired.load(Ordering::Acquire) {
                return None;
            }
            if file.always_match || file.trigrams.is_empty() {
                continue;
            }
            raw_buf.clear();
            raw_buf.reserve(file.trigrams.len() * 3);
            for gram in &file.trigrams {
                raw_buf.extend_from_slice(gram);
            }
            if encoder.write_all(&raw_buf).is_err() {
                return None;
            }
        }

        encoder.finish().ok()
    }

    fn hydrate_from_disk(&mut self, path: &Path, retired: &AtomicBool) -> bool {
        let Ok(mut file) = std::fs::File::open(path) else {
            return false;
        };
        let mut compressed = Vec::new();
        if (&mut file)
            .take(MAX_SNAPSHOT_BYTES + 1)
            .read_to_end(&mut compressed)
            .is_err()
            || compressed.len() as u64 > MAX_SNAPSHOT_BYTES
        {
            return false;
        }
        if self.load_from_compressed(&compressed, retired) {
            true
        } else {
            *self = Self::new(self.root.clone());
            false
        }
    }

    fn load_from_compressed(&mut self, compressed: &[u8], retired: &AtomicBool) -> bool {
        let mut decoder = GzDecoder::new(compressed);

        let mut magic = [0u8; 4];
        if decoder.read_exact(&mut magic).is_err() || &magic != PERSIST_MAGIC {
            return false;
        }

        let mut len_bytes = [0u8; 4];
        if decoder.read_exact(&mut len_bytes).is_err() {
            return false;
        }
        let header_len = u32::from_le_bytes(len_bytes) as usize;
        if header_len == 0 || header_len > MAX_PERSIST_HEADER_BYTES {
            return false;
        }

        let mut header_json = vec![0u8; header_len];
        if decoder.read_exact(&mut header_json).is_err() {
            return false;
        }
        let Ok(header) = serde_json::from_slice::<PersistedHeader>(&header_json) else {
            return false;
        };
        if header.schema_version != SCHEMA_VERSION || header.extractor_version != EXTRACTOR_VERSION
        {
            return false;
        }

        if header.files.len() > MAX_FILES {
            return false;
        }
        self.files.reserve(header.files.len());
        self.path_to_id.reserve(header.files.len());

        let mut raw_buf: Vec<u8> = Vec::new();
        for meta in header.files {
            if retired.load(Ordering::Acquire)
                || meta.rel_path.is_empty()
                || !meta.always_match && meta.digest.is_none()
            {
                return false;
            }
            let key = path_key(&meta.rel_path);
            if self.path_to_id.contains_key(&key) {
                return false;
            }

            let count = meta.trigram_count as usize;
            if meta.always_match && count != 0 {
                return false;
            }
            if count > MAX_UNIQUE_TRIGRAMS {
                return false;
            }

            let mut trigrams = Vec::with_capacity(count);
            if count > 0 {
                let byte_len = count.checked_mul(3).unwrap_or(usize::MAX);
                raw_buf.resize(byte_len, 0);
                if decoder.read_exact(&mut raw_buf).is_err() {
                    return false;
                }
                for chunk in raw_buf.chunks_exact(3) {
                    let gram = [chunk[0], chunk[1], chunk[2]];
                    if trigrams.last().is_some_and(|last| *last >= gram) {
                        return false;
                    }
                    trigrams.push(gram);
                }
            }

            if self
                .insert_indexed(IndexedFile {
                    rel_path: meta.rel_path,
                    digest: meta.digest,
                    always_match: meta.always_match,
                    trigrams,
                })
                .is_none()
            {
                return false;
            }
        }

        // Ensure there are no unexpected trailing bytes.
        let mut extra = [0u8; 1];
        matches!(decoder.read(&mut extra), Ok(0))
    }

    fn query_candidates(&self, literal_terms: &[&str], insensitive: bool) -> Option<Vec<PathBuf>> {
        if literal_terms.is_empty() {
            return None;
        }

        // OR semantics across literal_terms: if ANY term cannot be filtered by
        // ASCII-lowercased trigrams, we must fall back to full walk.
        let mut term_grams: Vec<Vec<[u8; 3]>> = Vec::with_capacity(literal_terms.len());
        for &term in literal_terms {
            if term.len() < 3 || (insensitive && !term.is_ascii()) {
                return None;
            }
            let grams = extract_query_trigrams(term.as_bytes());
            if grams.is_empty() {
                return None;
            }
            term_grams.push(grams);
        }

        let mut matched_ids: Vec<u32> = Vec::new();
        for grams in term_grams {
            let mut lists: Vec<&[u32]> = Vec::with_capacity(grams.len());
            let mut empty = false;
            for gram in grams {
                match self.trigrams.get(&gram) {
                    Some(list) if !list.is_empty() => lists.push(list.as_slice()),
                    _ => {
                        empty = true;
                        break;
                    }
                }
            }
            if empty || lists.is_empty() {
                continue;
            }

            lists.sort_unstable_by_key(|l| l.len());
            let mut acc = lists[0].to_vec();
            for list in &lists[1..] {
                acc = intersect_sorted(&acc, list);
                if acc.is_empty() {
                    break;
                }
            }
            matched_ids.extend_from_slice(&acc);
        }

        matched_ids.extend_from_slice(&self.always_match);
        matched_ids.sort_unstable();
        matched_ids.dedup();

        let mut paths: Vec<PathBuf> = Vec::with_capacity(matched_ids.len());
        for id in matched_ids {
            if let Some(file) = self.files.get(id as usize).and_then(|slot| slot.as_ref()) {
                paths.push(self.root.join(&file.rel_path));
            }
        }
        paths.sort();
        paths.dedup();
        Some(paths)
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Proactively marks paths dirty in the workspace index so Forge write paths
/// (`edit`, `fileops`, `rollback`) never experience OS watcher lag.
pub fn mark_dirty(workspace_root: &str, paths: &[PathBuf]) {
    if paths.is_empty() {
        return;
    }
    let Some((key, root, _store_root)) = resolve_workspace_root(workspace_root) else {
        return;
    };

    // A root without a slot will always receive a full content check on first use.
    let ws = registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entries
        .get(&key)
        .cloned();
    if let Some(ws) = ws {
        let mut state = ws.state.lock().unwrap_or_else(|e| e.into_inner());
        for path in paths {
            state
                .pending
                .enqueue(watch_relative(&root, path).unwrap_or_default());
        }
        ws.schedule(&mut state);
    }
}

/// Returns candidate absolute file paths for a search query (OR across
/// `literal_terms`, AND across trigrams within each term, unioned with
/// `always_match`), deduplicated and sorted.
///
/// Returns `None` when trigram pre-filtering does not apply (empty terms, any
/// term < 3 bytes, case-insensitive non-ASCII term, invalid workspace root)
/// or when the index is cold, dirty or unverified. The caller must walk.
pub fn candidate_files(
    workspace_root: &str,
    literal_terms: &[&str],
    insensitive: bool,
) -> Option<Vec<PathBuf>> {
    if !cfg!(windows) || literal_terms.is_empty() {
        return None;
    }
    for &term in literal_terms {
        if term.len() < 3 || (insensitive && !term.is_ascii()) {
            return None;
        }
    }

    let (key, root, store_root) = resolve_workspace_root(workspace_root)?;
    if !root.is_dir() {
        return None;
    }

    let ws = registry()
        .try_lock()
        .ok()?
        .get_or_create(key, root, store_root);
    ws.candidates(literal_terms, insensitive)
}

/// Removes the cached workspace entry (stopping its watcher and freeing memory).
pub fn invalidate_workspace(workspace_root: &str) {
    let Some((key, _, _)) = resolve_workspace_root(workspace_root) else {
        return;
    };
    let mut reg = registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    reg.invalidate(&key);
}

/// Clears all cached workspace indexes and stops their background watchers.
pub fn invalidate_all() {
    let mut reg = registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for (_, ws) in reg.entries.drain() {
        ws.retire();
    }
    reg.lru.clear();
}

// ---------------------------------------------------------------------------
// Trigram extraction & set helpers
// ---------------------------------------------------------------------------

fn read_indexable(path: &Path, size: u64) -> Option<Vec<u8>> {
    if size > MAX_INDEXED_FILE_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(size as usize);
    std::fs::File::open(path)
        .ok()?
        .take(MAX_INDEXED_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_INDEXED_FILE_BYTES).then_some(bytes)
}

fn extract_file_trigrams(bytes: &[u8]) -> (bool, Vec<[u8; 3]>) {
    if bytes.contains(&0)
        || std::str::from_utf8(bytes).is_err()
        || contains_unicode_ascii_case_fold(bytes)
    {
        return (true, Vec::new());
    }
    if bytes.len() < 3 {
        return (false, Vec::new());
    }

    let mut packed: Vec<u32> = Vec::with_capacity(bytes.len() - 2);
    for w in bytes.windows(3) {
        let b0 = w[0].to_ascii_lowercase() as u32;
        let b1 = w[1].to_ascii_lowercase() as u32;
        let b2 = w[2].to_ascii_lowercase() as u32;
        packed.push((b0 << 16) | (b1 << 8) | b2);
    }
    packed.sort_unstable();
    packed.dedup();

    if packed.len() > MAX_UNIQUE_TRIGRAMS {
        return (true, Vec::new());
    }

    let grams = packed
        .into_iter()
        .map(|v| {
            [
                ((v >> 16) & 0xFF) as u8,
                ((v >> 8) & 0xFF) as u8,
                (v & 0xFF) as u8,
            ]
        })
        .collect();
    (false, grams)
}

fn extract_query_trigrams(bytes: &[u8]) -> Vec<[u8; 3]> {
    if bytes.len() < 3 {
        return Vec::new();
    }
    let mut packed: Vec<u32> = Vec::with_capacity(bytes.len() - 2);
    for w in bytes.windows(3) {
        let b0 = w[0].to_ascii_lowercase() as u32;
        let b1 = w[1].to_ascii_lowercase() as u32;
        let b2 = w[2].to_ascii_lowercase() as u32;
        packed.push((b0 << 16) | (b1 << 8) | b2);
    }
    packed.sort_unstable();
    packed.dedup();
    packed
        .into_iter()
        .map(|v| {
            [
                ((v >> 16) & 0xFF) as u8,
                ((v >> 8) & 0xFF) as u8,
                (v & 0xFF) as u8,
            ]
        })
        .collect()
}

/// Detects UTF-8 byte sequences of Unicode code points whose simple or full
/// case-folding overlaps ASCII letters:
/// - `K` (U+212A, `E2 84 AA` -> `k`)
/// - `ſ` (U+017F, `C5 BF` -> `s`)
/// - `ß` (U+00DF, `C3 9F` -> `ss`)
/// - `ẞ` (U+1E9E, `E1 BA 9E` -> `ss`)
/// - `İ` (U+0130, `C4 B0` -> `i\u{307}`)
/// - `ﬀ..ﬆ` (U+FB00..=U+FB06, `EF AC 80..=86` -> `ff`/`fi`/`fl`/`ffi`/`ffl`/`st`)
fn contains_unicode_ascii_case_fold(bytes: &[u8]) -> bool {
    if bytes.is_ascii() {
        return false;
    }
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        if b < 0x80 {
            i += 1;
            continue;
        }
        if b == 0xC3 && i + 1 < len && bytes[i + 1] == 0x9F {
            return true;
        }
        if b == 0xC4 && i + 1 < len && bytes[i + 1] == 0xB0 {
            return true;
        }
        if b == 0xC5 && i + 1 < len && bytes[i + 1] == 0xBF {
            return true;
        }
        if b == 0xE1 && i + 2 < len && bytes[i + 1] == 0xBA && bytes[i + 2] == 0x9E {
            return true;
        }
        if b == 0xE2 && i + 2 < len && bytes[i + 1] == 0x84 && bytes[i + 2] == 0xAA {
            return true;
        }
        if b == 0xEF && i + 2 < len && bytes[i + 1] == 0xAC && (0x80..=0x86).contains(&bytes[i + 2])
        {
            return true;
        }
        i += 1;
    }
    false
}

fn insert_sorted(list: &mut Vec<u32>, id: u32) {
    if let Some(&last) = list.last() {
        if id > last {
            list.push(id);
            return;
        }
        if id == last {
            return;
        }
    } else {
        list.push(id);
        return;
    }
    if let Err(pos) = list.binary_search(&id) {
        list.insert(pos, id);
    }
}

fn remove_sorted(list: &mut Vec<u32>, id: u32) {
    if let Ok(pos) = list.binary_search(&id) {
        list.remove(pos);
        if list.capacity() > 16.max(list.len() * 4) {
            list.shrink_to_fit();
        }
    }
}

fn intersect_sorted(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Path & metadata helpers
// ---------------------------------------------------------------------------

fn resolve_workspace_root(workspace_root: &str) -> Option<(String, PathBuf, String)> {
    let trimmed = workspace_root.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw = Path::new(trimmed);
    let canonical = raw.canonicalize().unwrap_or_else(|_| raw.to_path_buf());
    let root = native_path(&canonical).into_owned();
    let store_root = root.to_string_lossy().into_owned();
    Some((crate::paths::native_key(&root), root, store_root))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TestWorkspace {
        root: PathBuf,
        data_dir: PathBuf,
    }

    impl TestWorkspace {
        fn new(tag: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let base = std::env::temp_dir().join(format!(
                "dsh-forge-wsidx-{}-{tag}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&base);
            let root = base.join("repo");
            let data_dir = base.join("data");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::create_dir_all(&data_dir).unwrap();
            let root = native_path(&root.canonicalize().unwrap()).into_owned();
            Self { root, data_dir }
        }

        fn root_str(&self) -> String {
            self.root.to_string_lossy().into_owned()
        }

        fn write(&self, rel: &str, bytes: impl AsRef<[u8]>) -> PathBuf {
            let path = self.root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, bytes).unwrap();
            path
        }

        fn remove(&self, rel: &str) -> PathBuf {
            let path = self.root.join(rel);
            let _ = std::fs::remove_file(&path);
            path
        }
    }

    impl Drop for TestWorkspace {
        fn drop(&mut self) {
            invalidate_workspace(&self.root_str());
            if let Some(base) = self.root.parent() {
                let _ = std::fs::remove_dir_all(base);
            }
        }
    }

    fn naive_scan(root: &Path, terms: &[&str], insensitive: bool) -> BTreeSet<PathBuf> {
        let mut out = BTreeSet::new();
        let builder = crate::walk::builder(root, |_| true);
        for entry in builder.build().flatten() {
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let Ok(bytes) = std::fs::read(entry.path()) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            let matched = if insensitive {
                let lowered = text.to_lowercase();
                terms.iter().any(|t| lowered.contains(&t.to_lowercase()))
            } else {
                terms.iter().any(|t| text.contains(t))
            };
            if matched {
                out.insert(entry.path().to_path_buf());
            }
        }
        out
    }

    fn slot(root: &str) -> Arc<Workspace> {
        let (key, root, store_root) = resolve_workspace_root(root).unwrap();
        registry()
            .lock()
            .unwrap()
            .get_or_create(key, root, store_root)
    }

    fn wait_idle(ws: &Workspace) {
        let state = ws.state.lock().unwrap();
        let (state, _) = ws
            .wake
            .wait_timeout_while(state, Duration::from_secs(5), |s| s.running)
            .unwrap();
        assert!(!state.running, "index worker did not finish");
    }

    // These assertions exercise the actual published candidates and disk image,
    // never a direct walk standing in for an index hit. Only tests wait for save.
    fn test_candidate_files(root: &str, terms: &[&str], insensitive: bool) -> Option<Vec<PathBuf>> {
        let ws = slot(root);
        #[cfg(not(windows))]
        {
            // Other platforms test the same builder with explicit mark_dirty.
            ws.state.lock().unwrap().watcher = Some(DirWatcher::test_only());
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            #[cfg(windows)]
            let result = candidate_files(root, terms, insensitive);
            #[cfg(not(windows))]
            let result = ws.candidates(terms, insensitive);
            if result.is_some()
                || terms.is_empty()
                || terms
                    .iter()
                    .any(|s| s.len() < 3 || insensitive && !s.is_ascii())
            {
                wait_idle(&ws);
                return result;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no published candidates for {terms:?}"
            );
            wait_idle(&ws);
            std::thread::yield_now();
        }
    }

    #[cfg(windows)]
    fn pause_after_walk(
        ws: &Workspace,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (walked, ready) = std::sync::mpsc::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        *ws.after_walk.lock().unwrap() = Some(Box::new(move || {
            walked.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(10)).unwrap();
        }));
        (ready, resume)
    }

    #[cfg(windows)]
    #[test]
    fn paused_build_serves_the_real_walk_then_merges_changes_before_publication() {
        let _lock = ledger::test_lock();
        let fixture = TestWorkspace::new("during-build");
        ledger::use_test_data_dir(&fixture.data_dir);
        let root = fixture.root_str();
        fixture.write("a.txt", "obsoleteName");
        fixture.write("deleted.txt", "obsoleteName");
        fixture.write("skip.bin", b"\0");
        let ws = slot(&root);
        let (walked, resume) = pause_after_walk(&ws);
        assert!(candidate_files(&root, &["obsoleteName"], false).is_none());
        walked.recv_timeout(Duration::from_secs(5)).unwrap();
        let a = fixture.write("a.txt", "newName");
        let b = fixture.write("b.txt", "newName");
        let deleted = fixture.remove("deleted.txt");
        mark_dirty(&root, &[a.clone(), deleted]);
        mark_dirty(&root, std::slice::from_ref(&b));
        // A waiting foreground request or a second publisher would fail here.
        assert!(candidate_files(&root, &["newName"], false).is_none());
        let query = || {
            crate::query::query(
                &serde_json::json!({"root": root, "dsl": "search(\"newName\")"}),
                &crate::v2::CursorStore::default(),
            )
            .unwrap()
        };
        let cold = query();
        assert_eq!(cold.0["items"][0]["path"], "a.txt");
        assert_eq!(cold.0["items"][1]["path"], "b.txt");
        assert_eq!(cold.0["sources"][0]["skipReasons"]["binaryNul"], 1);
        assert!(!ws.store.dir.join(INDEX_FILE_NAME).exists());
        resume.send(()).unwrap();
        wait_idle(&ws);
        let skip = fixture.root.join("skip.bin");
        assert_eq!(
            candidate_files(&root, &["newName"], false).unwrap(),
            vec![a, b, skip.clone()]
        );
        assert_eq!(
            candidate_files(&root, &["obsoleteName"], false).unwrap(),
            vec![skip]
        );
        assert_eq!(cold, query());
        let mut disk = WorkspaceIndex::new(fixture.root.clone());
        assert!(disk.hydrate_from_disk(&ws.store.dir.join(INDEX_FILE_NAME), &ws.retired));
        assert_eq!(
            disk.query_candidates(&["newName"], false),
            candidate_files(&root, &["newName"], false)
        );
    }

    #[cfg(windows)]
    #[test]
    fn retired_worker_cannot_overwrite_replacement_or_serve_its_old_snapshot() {
        let _lock = ledger::test_lock();
        let fixture = TestWorkspace::new("reset-building");
        ledger::use_test_data_dir(&fixture.data_dir);
        let root = fixture.root_str();
        fixture.write("a.txt", "oldGeneration");
        let old = slot(&root);
        let (walked, resume) = pause_after_walk(&old);
        assert!(candidate_files(&root, &["oldGeneration"], false).is_none());
        walked.recv_timeout(Duration::from_secs(5)).unwrap();
        invalidate_workspace(&root);
        let fresh = fixture.write("a.txt", "newGeneration");
        assert_eq!(
            test_candidate_files(&root, &["newGeneration"], false).unwrap(),
            vec![fresh]
        );
        let path = old.store.dir.join(INDEX_FILE_NAME);
        let replacement = std::fs::read(&path).unwrap();
        resume.send(()).unwrap();
        wait_idle(&old);
        assert!(old.candidates(&["oldGeneration"], false).is_none());
        assert_eq!(std::fs::read(path).unwrap(), replacement);
    }

    #[cfg(windows)]
    #[test]
    fn crossed_ledger_generation_rejects_publish_then_retries_on_demand() {
        let _lock = ledger::test_lock();
        let fixture = TestWorkspace::new("generation");
        ledger::use_test_data_dir(&fixture.data_dir);
        let root = fixture.root_str();
        let file = fixture.write("a.txt", "versionA");
        let ws = slot(&root);
        let (walked, resume) = pause_after_walk(&ws);
        assert!(candidate_files(&root, &["versionA"], false).is_none());
        walked.recv_timeout(Duration::from_secs(5)).unwrap();
        std::fs::create_dir_all(&ws.store.dir).unwrap();
        std::fs::write(ws.store.dir.join("transaction.lock"), [0u8]).unwrap();
        resume.send(()).unwrap();
        wait_idle(&ws);
        assert!(ws.state.lock().unwrap().index.is_none());
        assert!(!ws.store.dir.join(INDEX_FILE_NAME).exists());
        assert_eq!(
            test_candidate_files(&root, &["versionA"], false).unwrap(),
            vec![file]
        );
    }

    #[test]
    fn overflow_rechecks_unlisted_content_and_dead_listener_stays_off() {
        let _lock = ledger::test_lock();
        let fixture = TestWorkspace::new("overflow");
        ledger::use_test_data_dir(&fixture.data_dir);
        let root = fixture.root_str();
        let a = fixture.write("a.txt", "original");
        assert!(test_candidate_files(&root, &["changed"], false)
            .unwrap()
            .is_empty());
        let ws = slot(&root);
        {
            let mut state = ws.state.lock().unwrap();
            for i in 0..=MAX_DIRTY_QUEUE {
                state.pending.enqueue(format!("unrelated-{i}"));
            }
            assert!(state.pending.full && state.pending.paths.is_empty());
            fixture.write("a.txt", "changed");
        }
        assert!(ws.candidates(&["changed"], false).is_none());
        assert_eq!(
            test_candidate_files(&root, &["changed"], false).unwrap(),
            vec![a]
        );
        ws.state.lock().unwrap().merge(
            &fixture.root,
            crate::watcher::WatchDelta {
                failed: true,
                ..Default::default()
            },
        );
        for _ in 0..2 {
            assert!(ws.candidates(&["changed"], false).is_none());
        }
    }

    #[test]
    fn differential_zero_false_negatives_and_fallback_rules() {
        let _lock = ledger::test_lock();
        let ws = TestWorkspace::new("diff");
        ledger::use_test_data_dir(&ws.data_dir);

        ws.write("src/alpha.rs", "pub fn AlphaEngine() { let x = 42; }\n");
        ws.write("src/beta.ts", "export const betaService = 'HelloWorld';\n");
        ws.write(
            "src/gamma.py",
            "def gamma_worker():\n    return '中文标识符'\n",
        );
        ws.write("src/kelvin.txt", "temperature Key value\n");
        ws.write("src/unrelated.md", "nothing matching here at all\n");
        ws.write("src/tiny.txt", "hi");

        let root_str = ws.root_str();

        // 1. Case-sensitive literal
        let cands: BTreeSet<PathBuf> = test_candidate_files(&root_str, &["AlphaEngine"], false)
            .expect("valid literal should prefilter")
            .into_iter()
            .collect();
        let naive = naive_scan(&ws.root, &["AlphaEngine"], false);
        assert!(!naive.is_empty());
        assert!(naive.is_subset(&cands), "zero false negatives for literal");
        assert!(
            !cands.contains(&ws.root.join("src/unrelated.md")),
            "unrelated file must be pruned"
        );

        // 2. Multi-term OR
        let terms = &["AlphaEngine", "betaService"];
        let cands: BTreeSet<PathBuf> = test_candidate_files(&root_str, terms, false)
            .expect("multi-term OR should prefilter")
            .into_iter()
            .collect();
        let naive = naive_scan(&ws.root, terms, false);
        assert_eq!(naive.len(), 2);
        assert!(
            naive.is_subset(&cands),
            "zero false negatives for multi-term OR"
        );
        assert!(!cands.contains(&ws.root.join("src/unrelated.md")));

        // 3. Case-insensitive ASCII + Unicode Kelvin sign fold
        let cands: BTreeSet<PathBuf> = test_candidate_files(&root_str, &["alphaengine"], true)
            .expect("case-insensitive ASCII should prefilter")
            .into_iter()
            .collect();
        let naive = naive_scan(&ws.root, &["alphaengine"], true);
        assert_eq!(naive.len(), 1);
        assert!(naive.is_subset(&cands));

        let kelvin_cands: BTreeSet<PathBuf> = test_candidate_files(&root_str, &["key"], true)
            .expect("ASCII insensitive query should prefilter")
            .into_iter()
            .collect();
        assert!(
            kelvin_cands.contains(&ws.root.join("src/kelvin.txt")),
            "file with U+212A Kelvin sign must never be pruned on insensitive search"
        );

        // 4. Case-sensitive non-ASCII UTF-8 literal (>= 3 bytes)
        let cjk_cands: BTreeSet<PathBuf> = test_candidate_files(&root_str, &["中文标识"], false)
            .expect("case-sensitive non-ASCII >= 3 bytes should prefilter")
            .into_iter()
            .collect();
        let naive_cjk = naive_scan(&ws.root, &["中文标识"], false);
        assert_eq!(naive_cjk.len(), 1);
        assert!(naive_cjk.is_subset(&cjk_cands));
        assert!(!cjk_cands.contains(&ws.root.join("src/unrelated.md")));

        // 5. Fallback cases return None
        assert!(test_candidate_files(&root_str, &[], false).is_none());
        assert!(test_candidate_files(&root_str, &["ab"], false).is_none());
        assert!(test_candidate_files(&root_str, &["AlphaEngine", "ab"], false).is_none());
        assert!(test_candidate_files(&root_str, &["über"], true).is_none());
    }

    #[test]
    fn mark_dirty_gives_immediate_visibility_on_modify_create_delete() {
        let _lock = ledger::test_lock();
        let ws = TestWorkspace::new("dirty");
        ledger::use_test_data_dir(&ws.data_dir);

        let a_path = ws.write("src/a.rs", "const TOKEN_ONE: &str = \"aaa_111\";\n");
        let root_str = ws.root_str();

        // Warm index
        let initial = test_candidate_files(&root_str, &["TOKEN_ONE"], false).unwrap();
        assert!(initial.contains(&a_path));

        // Same-length modification + mark_dirty (tests immediate visibility even
        // if filesystem mtime tick has not advanced)
        ws.write("src/a.rs", "const TOKEN_TWO: &str = \"bbb_222\";\n");
        mark_dirty(&root_str, std::slice::from_ref(&a_path));

        let after_mod_new = test_candidate_files(&root_str, &["TOKEN_TWO"], false).unwrap();
        assert!(after_mod_new.contains(&a_path));
        let after_mod_old = test_candidate_files(&root_str, &["TOKEN_ONE"], false).unwrap();
        assert!(!after_mod_old.contains(&a_path));

        // Create new file + mark_dirty
        let b_path = ws.write("src/b.rs", "fn brand_new_symbol() {}\n");
        mark_dirty(&root_str, std::slice::from_ref(&b_path));

        let after_create = test_candidate_files(&root_str, &["brand_new_symbol"], false).unwrap();
        assert!(after_create.contains(&b_path));

        // Delete file + mark_dirty
        ws.remove("src/b.rs");
        mark_dirty(&root_str, std::slice::from_ref(&b_path));

        let after_delete = test_candidate_files(&root_str, &["brand_new_symbol"], false).unwrap();
        assert!(!after_delete.contains(&b_path));
    }

    #[test]
    fn cold_and_incremental_search_respect_nested_ignores_and_source_directories() {
        let _lock = ledger::test_lock();
        let ws = TestWorkspace::new("scopes");
        ledger::use_test_data_dir(&ws.data_dir);
        ws.write("src/.gitignore", "/generated.ts\n");
        let root = ws.root_str();
        for marker in ["beforeMarker", "afterMarker"] {
            let expected = vec![
                ws.write("generated.ts", marker),
                ws.write("src/target/header.ts", marker),
            ];
            let ignored = ws.write("src/generated.ts", marker);
            mark_dirty(&root, &[expected[0].clone(), expected[1].clone(), ignored]);
            assert_eq!(
                test_candidate_files(&root, &[marker], false).unwrap(),
                expected
            );
        }
        ws.write("src/.gitignore", "");
        mark_dirty(&root, &[ws.root.join("src/.gitignore")]);
        assert_eq!(
            test_candidate_files(&root, &["afterMarker"], false)
                .unwrap()
                .len(),
            3
        );
    }

    #[test]
    fn artifact_marker_changes_invalidate_sibling_postings() {
        let _lock = ledger::test_lock();
        let ws = TestWorkspace::new("marker");
        ledger::use_test_data_dir(&ws.data_dir);
        let root = ws.root_str();
        let source = ws.write(".dump/sub/live.ts", "markerProbe");
        let paths = || test_candidate_files(&root, &["markerProbe"], false).unwrap();
        assert_eq!(paths(), [source.clone()]);
        let marker = ws.write(".dump/_dsh", "");
        mark_dirty(&root, std::slice::from_ref(&marker));
        assert!(paths().is_empty());
        std::fs::remove_file(&marker).unwrap();
        mark_dirty(&root, &[marker]);
        assert_eq!(paths(), [source]);
    }

    #[test]
    fn rehydration_checks_bytes_even_when_size_and_timestamp_are_preserved() {
        let _lock = ledger::test_lock();
        let ws = TestWorkspace::new("offline");
        ledger::use_test_data_dir(&ws.data_dir);
        let root = ws.root_str();
        let path = ws.write("same.ts", "staleOne");
        let time = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(
            test_candidate_files(&root, &["staleOne"], false)
                .unwrap()
                .len(),
            1
        );
        invalidate_workspace(&root);
        ws.write("same.ts", "freshTwo");
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(time)
            .unwrap();
        assert_eq!(
            test_candidate_files(&root, &["freshTwo"], false).unwrap(),
            vec![path]
        );
        assert!(test_candidate_files(&root, &["staleOne"], false)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn persistence_save_hydrate_and_corrupt_auto_rebuild() {
        let _lock = ledger::test_lock();
        let ws = TestWorkspace::new("persist");
        ledger::use_test_data_dir(&ws.data_dir);

        let f1 = ws.write("src/one.rs", "pub fn persisted_symbol_alpha() {}\n");
        let _f2 = ws.write("src/two.rs", "pub fn other_symbol_beta() {}\n");
        let root_str = ws.root_str();

        // Wait for the first background build and coalesced save.
        let first = test_candidate_files(&root_str, &["persisted_symbol_alpha"], false).unwrap();
        assert_eq!(first, vec![f1.clone()]);

        let index_file = ledger::store_for(&root_str).dir.join(INDEX_FILE_NAME);
        assert!(
            index_file.is_file(),
            "index.v1.gz must be persisted on disk"
        );

        // Verify direct hydration succeeds from persisted file
        let mut hydrated_ws = WorkspaceIndex::new(ws.root.clone());
        assert!(
            hydrated_ws.hydrate_from_disk(&index_file, &AtomicBool::new(false)),
            "hydrate_from_disk should load valid index.v1.gz"
        );
        assert_eq!(hydrated_ws.path_to_id.len(), 2);
        let hydrated_cands = hydrated_ws
            .query_candidates(&["persisted_symbol_alpha"], false)
            .unwrap();
        assert_eq!(hydrated_cands, vec![f1.clone()]);

        // Invalidate in-memory registry and reload via public API
        invalidate_workspace(&root_str);
        let reloaded = test_candidate_files(&root_str, &["persisted_symbol_alpha"], false).unwrap();
        assert_eq!(reloaded, vec![f1.clone()]);

        // Corrupt index.v1.gz with garbage bytes -> must auto-rebuild without error
        std::fs::write(&index_file, b"corrupt-not-gzip-bytes!!!").unwrap();
        invalidate_workspace(&root_str);
        let rebuilt = test_candidate_files(&root_str, &["persisted_symbol_alpha"], false).unwrap();
        assert_eq!(rebuilt, vec![f1.clone()]);

        // Verify corrupt file was healed on disk
        let mut healed_ws = WorkspaceIndex::new(ws.root.clone());
        assert!(
            healed_ws.hydrate_from_disk(&index_file, &AtomicBool::new(false)),
            "rebuilt index.v1.gz must be valid again"
        );

        // Write a valid gzip with mismatched schema_version -> must auto-rebuild
        let bad_header = serde_json::to_vec(&PersistedHeader {
            schema_version: SCHEMA_VERSION + 99,
            extractor_version: EXTRACTOR_VERSION,
            files: Vec::new(),
        })
        .unwrap();
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(PERSIST_MAGIC).unwrap();
        enc.write_all(&(bad_header.len() as u32).to_le_bytes())
            .unwrap();
        enc.write_all(&bad_header).unwrap();
        let bad_bytes = enc.finish().unwrap();
        std::fs::write(&index_file, bad_bytes).unwrap();

        invalidate_workspace(&root_str);
        let version_rebuilt =
            test_candidate_files(&root_str, &["persisted_symbol_alpha"], false).unwrap();
        assert_eq!(version_rebuilt, vec![f1]);
    }

    #[test]
    fn oversized_high_trigram_and_nul_files_fall_into_always_match() {
        let _lock = ledger::test_lock();
        let ws = TestWorkspace::new("always-match");
        ledger::use_test_data_dir(&ws.data_dir);

        // 1. Oversized file (> 256 KiB)
        let mut big = "padding_line_\n".repeat(20_000); // ~280 KiB
        big.push_str("NEEDLE_IN_BIG_FILE\n");
        assert!(big.len() as u64 > MAX_INDEXED_FILE_BYTES);
        let big_path = ws.write("big.txt", &big);

        // 2. High-trigram file (<= 256 KiB but > 131,072 unique 3-byte trigrams)
        // Use 68 ASCII-lowercase-invariant bytes (68^3 = 314,432 possible trigrams)
        // so 240 KiB of high-entropy output exceeds MAX_UNIQUE_TRIGRAMS while
        // staying below MAX_INDEXED_FILE_BYTES.
        let alphabet: Vec<u8> = (0x21u8..=0x7Eu8)
            .filter(|b| !b.is_ascii_uppercase())
            .collect();
        assert!(alphabet.len() >= 68);
        let mut state: u64 = 0x1234_5678_9abc_def0;
        let mut high_gram = Vec::with_capacity(246_000);
        for _ in 0..245_000 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let idx = ((state >> 33) as usize) % alphabet.len();
            high_gram.push(alphabet[idx]);
        }
        high_gram.extend_from_slice(b"HIGH_TRIGRAM_NEEDLE");
        assert!(high_gram.len() as u64 <= MAX_INDEXED_FILE_BYTES);
        let high_path = ws.write("high_trigram.txt", &high_gram);

        // 3. File containing a NUL byte
        let nul_path = ws.write("with_nul.bin", b"prefix\0NUL_FILE_NEEDLE");

        // 4. Normal file without any of these needles
        let plain_path = ws.write("plain.rs", "fn ordinary_file() {}\n");

        let root_str = ws.root_str();

        // Confirm high_gram actually triggers MAX_UNIQUE_TRIGRAMS -> always_match
        let (is_always, grams) = extract_file_trigrams(&high_gram);
        assert!(
            is_always && grams.is_empty(),
            "high-trigram file should be always_match"
        );

        // All three always_match files must be returned even for a needle absent
        // from plain.rs, while plain.rs is pruned.
        let cands = test_candidate_files(&root_str, &["NEEDLE_IN_BIG_FILE"], false).unwrap();
        assert!(cands.contains(&big_path));
        assert!(cands.contains(&high_path));
        assert!(cands.contains(&nul_path));
        assert!(!cands.contains(&plain_path));

        let cands2 = test_candidate_files(&root_str, &["HIGH_TRIGRAM_NEEDLE"], false).unwrap();
        assert!(cands2.contains(&high_path));

        let cands3 = test_candidate_files(&root_str, &["NUL_FILE_NEEDLE"], false).unwrap();
        assert!(cands3.contains(&nul_path));
    }

    #[test]
    fn lru_registry_evicts_oldest_beyond_max_workspaces() {
        let _lock = ledger::test_lock();
        let data = TestWorkspace::new("lru-data");
        ledger::use_test_data_dir(&data.data_dir);

        let mut spaces = Vec::new();
        for i in 0..(MAX_WORKSPACES + 1) {
            let ws = TestWorkspace::new(&format!("lru-{i}"));
            ws.write("a.rs", format!("fn lru_marker_{i}() {{}}\n"));
            let cands =
                test_candidate_files(&ws.root_str(), &[&format!("lru_marker_{i}")], false).unwrap();
            assert_eq!(cands.len(), 1);
            spaces.push(ws);
        }

        let reg = registry()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            reg.entries.len() <= MAX_WORKSPACES,
            "registry must cap cached workspaces at {MAX_WORKSPACES}"
        );
    }

    #[test]
    fn watcherless_index_bypasses_sync_without_scanning_or_persisting() {
        let _lock = ledger::test_lock();
        let ws = TestWorkspace::new("no-watcher");
        ledger::use_test_data_dir(&ws.data_dir);
        ws.write("src/lib.rs", "pub fn AlphaEngine() {}\n");
        let root_str = ws.root_str();

        let idx = slot(&root_str);
        // Simulate the root going away between admission and watcher startup.
        std::fs::remove_dir_all(&ws.root).unwrap();
        assert!(idx.candidates(&["AlphaEngine"], false).is_none());
        wait_idle(&idx);
        assert!(idx.candidates(&["AlphaEngine"], false).is_none());
        let state = idx.state.lock().unwrap();
        assert!(state.disabled && !state.running && state.index.is_none());
        let index_file = ledger::store_for(&root_str).dir.join(INDEX_FILE_NAME);
        assert!(
            !index_file.exists(),
            "watcherless bypass must not persist index.v1.gz"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_candidate_files_bypasses_without_rescan() {
        let _lock = ledger::test_lock();
        let ws = TestWorkspace::new("non-win-bypass");
        ledger::use_test_data_dir(&ws.data_dir);
        ws.write("src/lib.rs", "pub fn AlphaEngine() {}\n");
        let root_str = ws.root_str();

        assert!(candidate_files(&root_str, &["AlphaEngine"], false).is_none());
        assert!(candidate_files(&root_str, &["AlphaEngine"], false).is_none());
        let index_file = ledger::store_for(&root_str).dir.join(INDEX_FILE_NAME);
        assert!(
            !index_file.exists(),
            "non-Windows fallback must not walk/hash/persist index.v1.gz"
        );
    }

    #[cfg(windows)]
    #[test]
    fn external_modification_detected_via_live_dir_watcher() {
        let _lock = ledger::test_lock();
        let ws = TestWorkspace::new("live-watch");
        ledger::use_test_data_dir(&ws.data_dir);

        let f = ws.write(
            "src/target/watched.rs",
            "pub fn before_external_edit() {}\n",
        );
        let root_str = ws.root_str();

        // Warm index and arm DirWatcher
        let initial = test_candidate_files(&root_str, &["before_external_edit"], false).unwrap();
        assert_eq!(initial, vec![f.clone()]);

        // Modify file externally WITHOUT calling mark_dirty
        ws.write(
            "src/target/watched.rs",
            "pub fn after_external_edit_xyz() {}\n",
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut saw_new = false;
        while std::time::Instant::now() < deadline {
            if candidate_files(&root_str, &["after_external_edit_xyz"], false)
                .is_some_and(|cands| cands.contains(&f))
            {
                saw_new = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            saw_new,
            "DirWatcher should surface external file edit to workspace_index"
        );

        let old_cands = test_candidate_files(&root_str, &["before_external_edit"], false).unwrap();
        assert!(!old_cands.contains(&f));
    }
}
