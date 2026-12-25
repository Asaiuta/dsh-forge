//! Persistent workspace trigram inverted index with lazy sync-on-query.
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
use crate::watcher::DirWatcher;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};


const MAX_WORKSPACES: usize = 4;
const MAX_PENDING_DIRTY_WORKSPACES: usize = 8;
const MAX_INDEXED_FILE_BYTES: u64 = 256 * 1024;
const MAX_UNIQUE_TRIGRAMS: usize = 131_072;
const MAX_DIRTY_QUEUE: usize = 2_048;

const SCHEMA_VERSION: u32 = 2;
const EXTRACTOR_VERSION: u32 = 1;
const INDEX_FILE_NAME: &str = "index.v1.gz";
const PERSIST_MAGIC: &[u8; 4] = b"DFWI";
const MAX_PERSIST_HEADER_BYTES: usize = 64 * 1024 * 1024;



static REGISTRY: OnceLock<Mutex<IndexRegistry>> = OnceLock::new();

#[derive(Default)]
struct IndexRegistry {
    entries: HashMap<String, Arc<Mutex<WorkspaceIndex>>>,
    lru: VecDeque<String>,
    pending_dirty: HashMap<String, HashSet<String>>,
}

impl IndexRegistry {
    fn touch_lru(&mut self, key: &str) {
        if let Some(pos) = self.lru.iter().position(|k| k == key) {
            self.lru.remove(pos);
        }
        self.lru.push_back(key.to_string());
    }

    fn get_existing(&mut self, key: &str) -> Option<Arc<Mutex<WorkspaceIndex>>> {
        if let Some(ws) = self.entries.get(key).cloned() {
            self.touch_lru(key);
            return Some(ws);
        }
        None
    }

    fn get_or_create(
        &mut self,
        key: String,
        root: PathBuf,
        store_root: String,
    ) -> Arc<Mutex<WorkspaceIndex>> {
        if let Some(ws) = self.entries.get(&key).cloned() {
            self.touch_lru(&key);
            return ws;
        }

        while self.entries.len() >= MAX_WORKSPACES {
            if let Some(evicted_key) = self.lru.pop_front() {
                self.entries.remove(&evicted_key);
            } else {
                break;
            }
        }

        let pending = self.pending_dirty.remove(&key).unwrap_or_default();
        let mut ws = WorkspaceIndex::new_uninitialized(root, store_root);
        for rel in pending {
            ws.enqueue_dirty(rel);
        }
        let arc = Arc::new(Mutex::new(ws));
        self.entries.insert(key.clone(), Arc::clone(&arc));
        self.lru.push_back(key);
        arc
    }

    fn record_pending_dirty(&mut self, key: &str, rels: Vec<String>) {
        if rels.is_empty() {
            return;
        }
        if !self.pending_dirty.contains_key(key)
            && self.pending_dirty.len() >= MAX_PENDING_DIRTY_WORKSPACES
        {
            if let Some(drop_key) = self.pending_dirty.keys().next().cloned() {
                self.pending_dirty.remove(&drop_key);
            }
        }
        let set = self.pending_dirty.entry(key.to_string()).or_default();
        for rel in rels {
            if rel.is_empty() || set.len() >= MAX_DIRTY_QUEUE {
                set.clear();
                set.insert(String::new());
                break;
            }
            set.insert(rel);
        }
    }

    fn invalidate(&mut self, key: &str) {
        self.entries.remove(key);
        self.pending_dirty.remove(key);
        if let Some(pos) = self.lru.iter().position(|k| k == key) {
            self.lru.remove(pos);
        }
    }
}

fn registry() -> &'static Mutex<IndexRegistry> {
    REGISTRY.get_or_init(|| Mutex::new(IndexRegistry::default()))
}

struct IndexedFile {
    rel_path: String,
    digest: Option<String>,
    always_match: bool,
    trigrams: Vec<[u8; 3]>,
}

struct WorkspaceIndex {
    root: PathBuf,
    store_root: String,
    initialized: bool,
    files: Vec<Option<IndexedFile>>,
    free_ids: Vec<u32>,
    path_to_id: HashMap<String, u32>,
    trigrams: HashMap<[u8; 3], Vec<u32>>,
    always_match: Vec<u32>,
    watcher: Option<DirWatcher>,
    dirty_queue: HashSet<String>,
    needs_full_rescan: bool,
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
    fn new_uninitialized(root: PathBuf, store_root: String) -> Self {
        Self {
            root,
            store_root,
            initialized: false,
            files: Vec::new(),
            free_ids: Vec::new(),
            path_to_id: HashMap::new(),
            trigrams: HashMap::new(),
            always_match: Vec::new(),
            watcher: None,
            dirty_queue: HashSet::new(),
            needs_full_rescan: true,
        }
    }

    fn ensure_initialized(&mut self) {
        if self.initialized {
            return;
        }
        self.initialized = true;
        // Start the OS directory watcher BEFORE hydrating/walking so concurrent
        // modifications during startup are captured in WatchDelta.
        self.watcher = DirWatcher::start(self.root.clone());
        if self.watcher.is_none() {
            // Without an OS directory watcher, external edits cannot be detected
            // incrementally. Skip disk hydration so `sync` bypasses cleanly and
            // callers fall back to a single direct walk without double I/O + hashing.
            self.dirty_queue.clear();
            self.needs_full_rescan = true;
            return;
        }

        self.hydrate_from_disk();
        // Never trust a persisted negative based only on length and mtime.
        self.needs_full_rescan = true;
    }

    fn enqueue_dirty(&mut self, rel: String) {
        if rel.is_empty() || is_ignore_config_file(&rel) {
            self.dirty_queue.clear();
            self.needs_full_rescan = true;
            return;
        }
        if self.needs_full_rescan {
            return;
        }
        if !self.dirty_queue.contains(&rel) {
            if self.dirty_queue.len() >= MAX_DIRTY_QUEUE {
                self.dirty_queue.clear();
                self.needs_full_rescan = true;
            } else {
                self.dirty_queue.insert(rel);
            }
        }
    }

    fn sync(&mut self) -> bool {
        self.ensure_initialized();

        let Some(watcher) = &self.watcher else {
            self.dirty_queue.clear();
            self.needs_full_rescan = true;
            return false;
        };
        let delta = watcher.drain();
        if delta.needs_full_rescan {
            self.dirty_queue.clear();
            self.needs_full_rescan = true;
        } else {
            for abs in delta.dirty_paths {
                if let Some(rel) = normalize_rel_path(&self.root, &abs) {
                    self.enqueue_dirty(rel);
                }
            }
        }

        self.apply_pending_reconcile()
    }

    fn apply_pending_reconcile(&mut self) -> bool {
        if !self.needs_full_rescan && self.dirty_queue.is_empty() {
            return true;
        }
        let dirty = std::mem::take(&mut self.dirty_queue);
        let full = self.needs_full_rescan;
        self.needs_full_rescan = false;
        match self.reconcile(if full { None } else { Some(dirty) }) {
            Some(true) => {
                self.save_to_disk();
                true
            }
            Some(false) => true,
            // Let the normal walk report errors and partial results. Do not
            // serve or persist a partial index as a complete candidate list.
            None => {
                self.needs_full_rescan = true;
                false
            }
        }
    }

    fn reconcile(&mut self, dirty: Option<HashSet<String>>) -> Option<bool> {
        // Walk only the branches leading to changed paths. Starting at the
        // workspace root preserves ignore precedence, anchored rules, excluded
        // parents and symlink pruning, even for files not seen on the last walk.
        let mut pending = HashSet::new();
        let mut visit = HashSet::new();
        if let Some(paths) = &dirty {
            for rel in paths {
                let path = self.root.join(rel);
                if path.is_dir() {
                    return self.reconcile(None);
                }
                pending.insert(path_key(rel));
                for ancestor in path.ancestors() {
                    visit.insert(path_key(&to_forward_slash(ancestor)));
                    if ancestor == self.root {
                        break;
                    }
                }
            }
        } else {
            pending.extend(self.path_to_id.keys().cloned());
        }
        let full = dirty.is_none();
        let walker = crate::search_v2::workspace_walk(&self.root, move |path| {
            full || visit.contains(&path_key(&to_forward_slash(path)))
        });
        let mut changed = false;
        for entry in walker.build() {
            let entry = entry.ok()?;
            if entry.error().is_some() {
                return None;
            }
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let path = entry.path();
            let rel = to_forward_slash(path.strip_prefix(&self.root).ok()?);
            let key = path_key(&rel);
            pending.remove(&key);
            let bytes = read_indexable(path, entry.metadata().ok()?.len());
            let digest = bytes.as_deref().map(crate::guard::sha256_hex);
            if self.path_to_id.get(&key)
                .and_then(|&id| self.files[id as usize].as_ref())
                .is_some_and(|file| file.rel_path == rel && file.digest == digest)
            {
                continue;
            }
            let (always_match, trigrams) = bytes.as_deref()
                .map(extract_file_trigrams)
                .unwrap_or_else(|| (true, Vec::new()));
            self.insert_indexed(IndexedFile { rel_path: rel, digest, always_match, trigrams });
            changed = true;
        }
        if !full && !pending.is_empty() {
            // A deleted directory can produce just one notification.
            let descendants: Vec<_> = self.path_to_id.keys().filter(|key| {
                key.match_indices('/').any(|(i, _)| pending.contains(&key[..i]))
            }).cloned().collect();
            pending.extend(descendants);
        }
        for key in pending {
            changed |= self.remove_by_key(&key);
        }
        Some(changed)
    }

    fn insert_indexed(&mut self, file: IndexedFile) {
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

        if file.always_match {
            insert_sorted(&mut self.always_match, id);
        } else {
            for &gram in &file.trigrams {
                let list = self.trigrams.entry(gram).or_default();
                insert_sorted(list, id);
            }
        }
        self.files[id as usize] = Some(file);
    }

    fn detach_file_postings(&mut self, id: u32) {
        let Some(old) = self.files.get_mut(id as usize).and_then(|slot| slot.take()) else {
            return;
        };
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

    fn clear_index(&mut self) {
        self.files.clear();
        self.free_ids.clear();
        self.path_to_id.clear();
        self.trigrams.clear();
        self.always_match.clear();
    }

    fn index_file_path(&self) -> PathBuf {
        ledger::store_for(&self.store_root)
            .dir
            .join(INDEX_FILE_NAME)
    }

    fn save_to_disk(&self) {
        let store = ledger::store_for(&self.store_root);
        if std::fs::create_dir_all(&store.dir).is_err() {
            return;
        }

        let mut header_files = Vec::with_capacity(self.path_to_id.len());
        let mut trigram_total_bytes: usize = 0;

        for slot in &self.files {
            let Some(file) = slot.as_ref() else { continue };
            let count = if file.always_match {
                0
            } else {
                file.trigrams.len()
            };
            trigram_total_bytes = trigram_total_bytes.saturating_add(count * 3);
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
        let Ok(header_json) = serde_json::to_vec(&header) else {
            return;
        };
        let Ok(header_len) = u32::try_from(header_json.len()) else {
            return;
        };

        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        if encoder.write_all(PERSIST_MAGIC).is_err()
            || encoder.write_all(&header_len.to_le_bytes()).is_err()
            || encoder.write_all(&header_json).is_err()
        {
            return;
        }

        let mut raw_buf = Vec::with_capacity(trigram_total_bytes.min(1024 * 1024));
        for slot in &self.files {
            let Some(file) = slot.as_ref() else { continue };
            if file.always_match || file.trigrams.is_empty() {
                continue;
            }
            raw_buf.clear();
            raw_buf.reserve(file.trigrams.len() * 3);
            for gram in &file.trigrams {
                raw_buf.extend_from_slice(gram);
            }
            if encoder.write_all(&raw_buf).is_err() {
                return;
            }
        }

        let Ok(compressed) = encoder.finish() else {
            return;
        };
        let path = store.dir.join(INDEX_FILE_NAME);
        let _ = ledger::atomic_write(&path, &compressed);
    }

    fn hydrate_from_disk(&mut self) -> bool {
        let path = self.index_file_path();
        let Ok(compressed) = std::fs::read(&path) else {
            return false;
        };
        if self.load_from_compressed(&compressed) {
            true
        } else {
            self.clear_index();
            false
        }
    }

    fn load_from_compressed(&mut self, compressed: &[u8]) -> bool {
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
        if header.schema_version != SCHEMA_VERSION
            || header.extractor_version != EXTRACTOR_VERSION
        {
            return false;
        }

        self.clear_index();
        self.files.reserve(header.files.len());
        self.path_to_id.reserve(header.files.len());

        let mut raw_buf: Vec<u8> = Vec::new();
        for meta in header.files {
            if meta.rel_path.is_empty() {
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
                    trigrams.push([chunk[0], chunk[1], chunk[2]]);
                }
            }

            self.insert_indexed(IndexedFile {
                rel_path: meta.rel_path,
                digest: meta.digest,
                always_match: meta.always_match,
                trigrams,
            });
        }

        // Ensure there are no unexpected trailing bytes.
        let mut extra = [0u8; 1];
        match decoder.read(&mut extra) {
            Ok(0) => true,
            _ => false,
        }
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

    let rels: Vec<String> = paths
        .iter()
        .filter_map(|p| normalize_rel_path(&root, p))
        .collect();
    if rels.is_empty() {
        return;
    }

    let existing = {
        let mut reg = registry()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(ws) = reg.get_existing(&key) {
            Some(ws)
        } else {
            reg.record_pending_dirty(&key, rels.clone());
            None
        }
    };

    if let Some(ws) = existing {
        let mut guard = ws.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for rel in rels {
            guard.enqueue_dirty(rel);
        }
    }
}

/// Returns candidate absolute file paths for a search query (OR across
/// `literal_terms`, AND across trigrams within each term, unioned with
/// `always_match`), deduplicated and sorted.
///
/// Returns `None` when trigram pre-filtering does not apply (empty terms, any
/// term < 3 bytes, case-insensitive non-ASCII term, invalid workspace root, or
/// OS directory watcher unavailable), signaling the caller to fall back to a
/// full walk.
pub fn candidate_files(
    workspace_root: &str,
    literal_terms: &[&str],
    insensitive: bool,
) -> Option<Vec<PathBuf>> {
    if literal_terms.is_empty() {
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

    let ws = {
        let mut reg = registry()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reg.get_or_create(key, root, store_root)
    };

    let mut guard = ws.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if !guard.sync() {
        return None;
    }
    guard.query_candidates(literal_terms, insensitive)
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
    reg.entries.clear();
    reg.lru.clear();
    reg.pending_dirty.clear();
}

// ---------------------------------------------------------------------------
// Trigram extraction & set helpers
// ---------------------------------------------------------------------------

fn read_indexable(path: &Path, size: u64) -> Option<Vec<u8>> {
    if size > MAX_INDEXED_FILE_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(size as usize);
    std::fs::File::open(path).ok()?.take(MAX_INDEXED_FILE_BYTES + 1)
        .read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= MAX_INDEXED_FILE_BYTES).then_some(bytes)
}

fn extract_file_trigrams(bytes: &[u8]) -> (bool, Vec<[u8; 3]>) {
    if bytes.contains(&0) || std::str::from_utf8(bytes).is_err() || contains_unicode_ascii_case_fold(bytes) {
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
        .map(|v| [((v >> 16) & 0xFF) as u8, ((v >> 8) & 0xFF) as u8, (v & 0xFF) as u8])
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
        .map(|v| [((v >> 16) & 0xFF) as u8, ((v >> 8) & 0xFF) as u8, (v & 0xFF) as u8])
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

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

fn resolve_workspace_root(workspace_root: &str) -> Option<(String, PathBuf, String)> {
    let trimmed = workspace_root.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw = Path::new(trimmed);
    let root = match std::fs::canonicalize(raw) {
        Ok(canon) => strip_verbatim_prefix(canon),
        Err(_) => strip_verbatim_prefix(raw.to_path_buf()),
    };
    let store_root = root.to_string_lossy().into_owned();
    let key = canonical_workspace_key(&store_root);
    Some((key, root, store_root))
}

fn canonical_workspace_key(root: &str) -> String {
    #[cfg(windows)]
    {
        let mut s = root.replace('/', "\\").to_lowercase();
        while s.len() > 3 && s.ends_with('\\') {
            s.pop();
        }
        s
    }
    #[cfg(not(windows))]
    {
        let mut s = root.to_string();
        while s.len() > 1 && s.ends_with('/') {
            s.pop();
        }
        s
    }
}

fn path_key(rel: &str) -> String {
    #[cfg(windows)]
    {
        rel.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        rel.to_string()
    }
}

fn to_forward_slash(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[cfg(any(windows, test))]
fn component_eq_case_insensitive(a: Component<'_>, b: Component<'_>) -> bool {
    match (a, b) {
        (Component::Prefix(pa), Component::Prefix(pb)) => {
            pa.as_os_str().to_string_lossy().to_lowercase()
                == pb.as_os_str().to_string_lossy().to_lowercase()
        }
        (Component::RootDir, Component::RootDir) => true,
        (Component::CurDir, Component::CurDir) => true,
        (Component::ParentDir, Component::ParentDir) => true,
        (Component::Normal(na), Component::Normal(nb)) => {
            na.to_string_lossy().to_lowercase() == nb.to_string_lossy().to_lowercase()
        }
        _ => false,
    }
}

#[cfg(any(windows, test))]
fn strip_prefix_case_insensitive(root: &Path, path: &Path) -> Option<String> {
    let mut root_comps = root.components().filter(|c| !matches!(c, Component::CurDir));
    let mut path_comps = path.components().filter(|c| !matches!(c, Component::CurDir));
    for rc in &mut root_comps {
        let pc = path_comps.next()?;
        if !component_eq_case_insensitive(rc, pc) {
            return None;
        }
    }
    let mut tail = Vec::new();
    for pc in path_comps {
        match pc {
            Component::Normal(seg) => tail.push(seg.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(tail.join("/"))
}

fn normalize_rel_path(root: &Path, path: &Path) -> Option<String> {
    if path.is_relative() {
        let mut parts: Vec<String> = Vec::new();
        for comp in path.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
            }
        }
        return Some(parts.join("/"));
    }

    let clean_path = strip_verbatim_prefix(path.to_path_buf());
    if let Ok(stripped) = clean_path.strip_prefix(root) {
        return Some(to_forward_slash(stripped));
    }

    #[cfg(windows)]
    {
        let clean_root = strip_verbatim_prefix(root.to_path_buf());
        if let Some(rel) = strip_prefix_case_insensitive(&clean_root, &clean_path) {
            return Some(rel);
        }
    }

    if let Ok(canon) = std::fs::canonicalize(&clean_path) {
        let canon = strip_verbatim_prefix(canon);
        if let Ok(stripped) = canon.strip_prefix(root) {
            return Some(to_forward_slash(stripped));
        }
        #[cfg(windows)]
        {
            let clean_root = strip_verbatim_prefix(root.to_path_buf());
            if let Some(rel) = strip_prefix_case_insensitive(&clean_root, &canon) {
                return Some(rel);
            }
        }
    }

    None
}

fn is_ignore_config_file(rel: &str) -> bool {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    base.eq_ignore_ascii_case(".gitignore") || base.eq_ignore_ascii_case(".ignore")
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
            let root = strip_verbatim_prefix(std::fs::canonicalize(&root).unwrap());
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
        let builder = crate::search_v2::workspace_walk(root, |_| true);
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

    #[cfg(windows)]
    fn test_candidate_files(
        workspace_root: &str,
        literal_terms: &[&str],
        insensitive: bool,
    ) -> Option<Vec<PathBuf>> {
        candidate_files(workspace_root, literal_terms, insensitive)
    }

    #[cfg(not(windows))]
    fn test_candidate_files(
        workspace_root: &str,
        literal_terms: &[&str],
        insensitive: bool,
    ) -> Option<Vec<PathBuf>> {
        if literal_terms.is_empty() {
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
        let ws = {
            let mut reg = registry()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            reg.get_or_create(key, root, store_root)
        };
        let mut guard = ws.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.initialized {
            guard.initialized = true;
            guard.hydrate_from_disk();
            guard.needs_full_rescan = true;
        }
        if !guard.apply_pending_reconcile() {
            return None;
        }
        guard.query_candidates(literal_terms, insensitive)
    }

    #[test]
    fn differential_zero_false_negatives_and_fallback_rules() {
        let _lock = ledger::test_lock();
        let ws = TestWorkspace::new("diff");
        ledger::use_test_data_dir(&ws.data_dir);

        ws.write("src/alpha.rs", "pub fn AlphaEngine() { let x = 42; }\n");
        ws.write("src/beta.ts", "export const betaService = 'HelloWorld';\n");
        ws.write("src/gamma.py", "def gamma_worker():\n    return '中文标识符'\n");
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
        assert!(naive.is_subset(&cands), "zero false negatives for multi-term OR");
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
            let expected = vec![ws.write("generated.ts", marker), ws.write("src/target/header.ts", marker)];
            let ignored = ws.write("src/generated.ts", marker);
            mark_dirty(&root, &[expected[0].clone(), expected[1].clone(), ignored]);
            assert_eq!(test_candidate_files(&root, &[marker], false).unwrap(), expected);
        }
        ws.write("src/.gitignore", "");
        mark_dirty(&root, &[ws.root.join("src/.gitignore")]);
        assert_eq!(test_candidate_files(&root, &["afterMarker"], false).unwrap().len(), 3);
    }

    #[test]
    fn rehydration_checks_bytes_even_when_size_and_timestamp_are_preserved() {
        let _lock = ledger::test_lock();
        let ws = TestWorkspace::new("offline");
        ledger::use_test_data_dir(&ws.data_dir);
        let root = ws.root_str();
        let path = ws.write("same.ts", "staleOne");
        let time = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(test_candidate_files(&root, &["staleOne"], false).unwrap().len(), 1);
        invalidate_workspace(&root);
        ws.write("same.ts", "freshTwo");
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(time).unwrap();
        assert_eq!(test_candidate_files(&root, &["freshTwo"], false).unwrap(), vec![path]);
        assert!(test_candidate_files(&root, &["staleOne"], false).unwrap().is_empty());
    }

    #[test]
    fn persistence_save_hydrate_and_corrupt_auto_rebuild() {
        let _lock = ledger::test_lock();
        let ws = TestWorkspace::new("persist");
        ledger::use_test_data_dir(&ws.data_dir);

        let f1 = ws.write("src/one.rs", "pub fn persisted_symbol_alpha() {}\n");
        let _f2 = ws.write("src/two.rs", "pub fn other_symbol_beta() {}\n");
        let root_str = ws.root_str();

        // First query builds and persists index.v1.gz
        let first = test_candidate_files(&root_str, &["persisted_symbol_alpha"], false).unwrap();
        assert_eq!(first, vec![f1.clone()]);

        let index_file = ledger::store_for(&root_str).dir.join(INDEX_FILE_NAME);
        assert!(index_file.is_file(), "index.v1.gz must be persisted on disk");

        // Verify direct hydration succeeds from persisted file
        let mut hydrated_ws = WorkspaceIndex::new_uninitialized(ws.root.clone(), root_str.clone());
        assert!(
            hydrated_ws.hydrate_from_disk(),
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
        let mut healed_ws = WorkspaceIndex::new_uninitialized(ws.root.clone(), root_str.clone());
        assert!(
            healed_ws.hydrate_from_disk(),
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
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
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
        assert!(is_always && grams.is_empty(), "high-trigram file should be always_match");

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
            let cands = test_candidate_files(&ws.root_str(), &[&format!("lru_marker_{i}")], false)
                .unwrap();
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

        let mut idx = WorkspaceIndex::new_uninitialized(ws.root.clone(), root_str.clone());
        idx.initialized = true;
        idx.watcher = None;
        idx.enqueue_dirty("src/lib.rs".to_string());

        assert!(!idx.sync(), "watcherless index must bypass sync");
        assert!(!idx.sync(), "repeated watcherless sync must continue bypassing");
        assert!(idx.files.is_empty(), "must not scan or index files without a watcher");
        assert!(idx.path_to_id.is_empty());
        assert!(idx.dirty_queue.is_empty());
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

        let f = ws.write("src/watched.rs", "pub fn before_external_edit() {}\n");
        let root_str = ws.root_str();

        // Warm index and arm DirWatcher
        let initial = candidate_files(&root_str, &["before_external_edit"], false).unwrap();
        assert_eq!(initial, vec![f.clone()]);

        // Modify file externally WITHOUT calling mark_dirty
        ws.write("src/watched.rs", "pub fn after_external_edit_xyz() {}\n");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut saw_new = false;
        while std::time::Instant::now() < deadline {
            let cands = candidate_files(&root_str, &["after_external_edit_xyz"], false).unwrap();
            if cands.contains(&f) {
                saw_new = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(saw_new, "DirWatcher should surface external file edit to workspace_index");

        let old_cands = candidate_files(&root_str, &["before_external_edit"], false).unwrap();
        assert!(!old_cands.contains(&f));
    }

    #[test]
    fn normalize_rel_path_handles_unicode_case_folding_without_panicking() {
        // U+0130 ('İ', 2 UTF-8 bytes) folds to "i\u{0307}" (3 UTF-8 bytes) and
        // U+212A ('K', 3 UTF-8 bytes) folds to "k" (1 UTF-8 byte).
        let root = Path::new("/Users/\u{0130}stanbul/\u{212A}ey/Repo");
        let child = Path::new("/users/i\u{0307}stanbul/kEy/repo/src/lib.rs");
        assert_eq!(
            strip_prefix_case_insensitive(root, child).as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            strip_prefix_case_insensitive(root, Path::new("/users/i\u{0307}stanbul/key/repo"))
                .as_deref(),
            Some("")
        );
        assert!(strip_prefix_case_insensitive(
            root,
            Path::new("/users/i\u{0307}stanbul/key/repo2/src/lib.rs")
        )
        .is_none());

        #[cfg(windows)]
        {
            let win_root = Path::new(r"C:\Users\İstanbul\Key\Repo");
            let win_child = Path::new("c:\\users\\i\u{0307}stanbul\\key\\repo\\src\\mod.rs");
            assert_eq!(
                normalize_rel_path(win_root, win_child).as_deref(),
                Some("src/mod.rs")
            );
            let win_same_case_fold = Path::new(r"c:\users\İstanbul\Key\repo\src\a.rs");
            assert_eq!(
                normalize_rel_path(win_root, win_same_case_fold).as_deref(),
                Some("src/a.rs")
            );
        }
    }
}
