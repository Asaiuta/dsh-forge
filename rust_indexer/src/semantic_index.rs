//! Persistent, content-checked results of syntax extraction. Only the symbol
//! tree and Trace facts cross process boundaries. Node handles, source text,
//! resolved imports and edit positions always come from the live workspace.
mod save;
pub(crate) use save::drain;

use crate::{
    budget::{V2Error, READ_SOURCE_BYTES},
    guard::sha256_hex,
    ledger,
    source_index::{self, ParsedSource, Summary},
    symbol::Symbol,
};
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{
        AtomicBool, AtomicU64,
        Ordering::{Relaxed, Release},
    },
    Arc, Mutex, OnceLock,
};

// Bump when grammar settings or the shape/meaning of extracted facts changes.
const HEADER: &[u8] = b"forge-semantic-v4\n";
const MAX_BYTES: usize = 24 * 1024 * 1024;
const MAX_RECORD: usize = 1024 * 1024;
const MAX_ENTRIES: usize = 8192;
const KEY_LEN: usize = 64;
const MAX_WORKSPACES: usize = 4;
type Facts = Option<(Value, bool)>;
type Loaded = (Arc<Summary>, Facts);

struct Lookup {
    loaded: Loaded,
    publish: Option<Observation>,
}

static HITS: AtomicU64 = AtomicU64::new(0);
static HYDRATED: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
static SAVES: AtomicU64 = AtomicU64::new(0);
static FAILURES: AtomicU64 = AtomicU64::new(0);

pub fn load_counts() -> (u64, u64, u64) {
    (
        HITS.load(Relaxed),
        MISSES.load(Relaxed),
        HYDRATED.load(Relaxed),
    )
}

pub fn stats() -> Value {
    let (hits, misses, disk_hits) = load_counts();
    json!({"hits":hits, "diskHits":disk_hits, "misses":misses,
        "snapshots":SAVES.load(Relaxed), "errors":FAILURES.load(Relaxed)})
}

#[derive(Serialize)]
struct RecordRef<'a> {
    revision: &'a str,
    language: &'a str,
    partial: bool,
    symbols: &'a [Symbol],
    facts: &'a Facts,
}
#[derive(Deserialize)]
struct Record {
    revision: String,
    language: String,
    partial: bool,
    symbols: Vec<Symbol>,
    facts: Facts,
}

// Keep the in-memory cost of a cold workspace proportional to the on-disk
// JSON bytes. Decode only a requested record, never all facts at startup.
struct Stored {
    bytes: Vec<u8>,
    from_disk: bool,
    has_facts: bool,
}

impl Stored {
    fn matches(&self, revision: &str, language: &str) -> bool {
        #[derive(Deserialize)]
        struct Identity<'a> {
            revision: &'a str,
            language: &'a str,
        }
        serde_json::from_slice::<Identity>(&self.bytes)
            .is_ok_and(|row| row.revision == revision && row.language == language)
    }
}

struct Observation {
    key: String,
    row: Option<Arc<Stored>>,
}

#[derive(Clone)]
struct Snapshot {
    file: PathBuf,
    rows: HashMap<String, Arc<Stored>>,
    order: VecDeque<String>,
    bytes: usize,
}

/// One live slot per snapshot file. Only the directory is copied if a row
/// changes while an immutable image is being compressed. Row bytes stay shared.
struct Workspace {
    file: PathBuf,
    state: OnceLock<Mutex<Arc<Snapshot>>>,
    dirty: AtomicBool,
    #[cfg(test)]
    before_encode: Mutex<Option<Box<dyn Fn() + Send>>>,
    // Only disk replacement and reset take this lock, never a query.
    retired: Mutex<bool>,
}

impl Workspace {
    fn new(file: PathBuf) -> Self {
        Self {
            file,
            state: OnceLock::new(),
            dirty: AtomicBool::new(false),
            #[cfg(test)]
            before_encode: Mutex::default(),
            retired: Mutex::new(false),
        }
    }

    fn snapshot(&self) -> std::sync::MutexGuard<'_, Arc<Snapshot>> {
        self.state
            .get_or_init(|| Mutex::new(Arc::new(Snapshot::new(self.file.clone()))))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn observe(&self, key: String) -> Observation {
        let row = self.snapshot().rows.get(&key).cloned();
        Observation { key, row }
    }

    fn publish(&self, observed: Observation, record: &RecordRef<'_>) {
        // The v4 JSON reader rejects nesting level 128. Record + symbols
        // consume two levels, then each Symbol and children array consume two.
        // Keep deeper results live without recursing through an unreadable record.
        if Symbol::preorder(record.symbols).any(|(depth, _)| depth >= 62) {
            return;
        }
        let Ok(bytes) = serde_json::to_vec(record) else {
            return;
        };
        if bytes.len() + KEY_LEN + 2 > MAX_RECORD {
            return;
        }
        let mut snapshot = self.snapshot();
        let current = snapshot.rows.get(&observed.key);
        if current.map(Arc::as_ptr) != observed.row.as_ref().map(Arc::as_ptr) {
            // A peer won the race. Only upgrade a summary for the same content;
            // never replace newer bytes or discard a peer's Trace facts.
            let upgrade = record.facts.is_some()
                && current.is_some_and(|row| {
                    !row.has_facts && row.matches(record.revision, record.language)
                });
            if !upgrade {
                return;
            }
        }
        Arc::make_mut(&mut snapshot).insert(observed.key, bytes, record.facts.is_some());
        self.dirty.store(true, Release);
    }

    fn save(&self) {
        let image = self.snapshot().clone();
        #[cfg(test)]
        if let Some(hook) = self.before_encode.lock().unwrap().as_ref() {
            hook();
        }
        let encoded = image.encode();
        drop(image);
        let retired = self.retired.lock().unwrap_or_else(|e| e.into_inner());
        if *retired {
            return;
        }
        if encoded.is_some_and(|bytes| ledger::atomic_write(&self.file, &bytes).is_ok()) {
            SAVES.fetch_add(1, Relaxed);
        } else {
            // Retry on a later batch, never in a tight loop on a read-only store.
            self.dirty.store(true, Release);
            FAILURES.fetch_add(1, Relaxed);
        }
    }
}

fn snapshot_file(root: &Path) -> Option<PathBuf> {
    #[cfg(not(test))]
    let data = ledger::data_dir();
    // A parallel test without its own pinned data root must not enqueue a
    // write into another fixture's store, which can disappear at any time.
    #[cfg(test)]
    let data = {
        let dir = ledger::test_data_dir()?;
        if !root
            .canonicalize()
            .ok()?
            .starts_with(dir.parent()?.canonicalize().ok()?)
        {
            return None;
        }
        dir
    };
    let workspace = crate::project::project_id(root.to_str()?).ok()?;
    Some(data.join("semantic").join(format!("{workspace}.v4.gz")))
}

impl Snapshot {
    fn new(file: PathBuf) -> Self {
        let mut snapshot = Self {
            file,
            rows: HashMap::new(),
            order: VecDeque::new(),
            bytes: HEADER.len(),
        };
        if snapshot.file.exists() && snapshot.restore().is_none() {
            FAILURES.fetch_add(1, Relaxed);
            snapshot.rows.clear();
            snapshot.order.clear();
            snapshot.bytes = HEADER.len();
        }
        snapshot
    }
    fn restore(&mut self) -> Option<()> {
        let file = std::fs::File::open(&self.file).ok()?;
        if file.metadata().ok()?.len() > (MAX_BYTES + MAX_RECORD) as u64 {
            return None;
        }
        let mut raw = Vec::new();
        GzDecoder::new(file)
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut raw)
            .ok()?;
        if raw.len() > MAX_BYTES || !raw.ends_with(b"\n") {
            return None;
        }
        for line in raw
            .strip_prefix(HEADER)?
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
        {
            if line.len() <= KEY_LEN || line.len() > MAX_RECORD || self.rows.len() >= MAX_ENTRIES {
                return None;
            }
            let (key, tagged) = line.split_at(KEY_LEN);
            let (&flags, record) = tagged.split_first()?;
            if !matches!(flags, b'0' | b'1') {
                return None;
            }
            if !key.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            let key = std::str::from_utf8(key).ok()?.to_owned();
            if self
                .rows
                .insert(
                    key.clone(),
                    Arc::new(Stored {
                        bytes: record.to_owned(),
                        from_disk: true,
                        has_facts: flags == b'1',
                    }),
                )
                .is_some()
            {
                return None;
            }
            self.order.push_back(key);
        }
        self.bytes = raw.len();
        Some(())
    }
    fn remove(&mut self, key: &str) {
        if let Some(row) = self.rows.remove(key) {
            self.bytes = self.bytes.saturating_sub(row.bytes.len() + KEY_LEN + 2);
        }
    }
    fn insert(&mut self, key: String, encoded: Vec<u8>, has_facts: bool) {
        let size = KEY_LEN + encoded.len() + 2;
        if self.rows.contains_key(&key) {
            self.remove(&key);
            self.order.retain(|k| k != &key);
        }
        while self.bytes + size > MAX_BYTES || self.rows.len() >= MAX_ENTRIES {
            let Some(old) = self.order.pop_front() else {
                return;
            };
            self.remove(&old);
        }
        self.bytes += size;
        self.order.push_back(key.clone());
        self.rows.insert(
            key,
            Arc::new(Stored {
                bytes: encoded,
                from_disk: false,
                has_facts,
            }),
        );
    }
    fn encode(&self) -> Option<Vec<u8>> {
        let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
        gzip.write_all(HEADER).ok()?;
        for key in &self.order {
            let Some(row) = self.rows.get(key) else {
                continue;
            };
            gzip.write_all(key.as_bytes()).ok()?;
            gzip.write_all(if row.has_facts { b"1" } else { b"0" })
                .ok()?;
            gzip.write_all(&row.bytes).ok()?;
            gzip.write_all(b"\n").ok()?;
        }
        gzip.finish().ok()
    }
}

/// Lazy, request-scoped snapshot. Plain reads and stat never open the cache.
#[derive(Default)]
pub(crate) struct QueryBatch(Option<Batch>);

impl QueryBatch {
    pub fn get(&mut self, canonical_root: &Path) -> &mut Batch {
        if self
            .0
            .as_ref()
            .is_some_and(|batch| batch.root != canonical_root)
        {
            self.0 = None;
        }
        self.0.get_or_insert_with(|| Batch::new(canonical_root))
    }
}

/// At most one save notification per batch. Only the worker writes snapshots.
pub struct Batch {
    root: PathBuf,
    snapshot: Option<Arc<Workspace>>,
}
impl Batch {
    pub fn new(canonical_root: &Path) -> Self {
        let snapshot = snapshot_file(canonical_root).and_then(Workspace::acquire);
        Self {
            root: canonical_root.to_owned(),
            snapshot,
        }
    }
    pub fn load(
        &mut self,
        path: &Path,
        language: &'static str,
        need_facts: bool,
    ) -> Result<Loaded, V2Error> {
        let result = self.lookup(path, language, need_facts)?;
        Ok(self.commit(language, result))
    }

    /// Batch read receipts always require the current raw digest. Observe
    /// before the read, and reuse those bytes even on a stale snapshot miss.
    pub(super) fn read_summary(
        batch: Option<&Self>,
        path: &Path,
        language: &'static str,
        read: impl FnOnce() -> Result<(String, String), V2Error>,
    ) -> Result<Arc<Summary>, V2Error> {
        let observed =
            batch.and_then(|batch| Some(batch.snapshot.as_ref()?.observe(batch.key(path)?)));
        let stored = observed.as_ref().and_then(|o| o.row.as_ref());
        let mut hydrated = false;
        let parsed = source_index::read_summary(path, language, read, |revision| {
            let row = serde_json::from_slice::<Record>(&stored?.bytes).ok()?;
            if row.language != language || row.revision != revision {
                return None;
            }
            hydrated = true;
            Some((row.symbols, row.partial))
        })?;
        if let (Some(batch), Some(observed)) = (batch, observed) {
            if let Some(row) = observed
                .row
                .as_ref()
                .filter(|row| hydrated || row.matches(&parsed.revision, language))
            {
                let disk = hydrated && row.from_disk;
                HITS.fetch_add(1, Relaxed);
                crate::metrics::semantic(true, disk);
                if disk {
                    HYDRATED.fetch_add(1, Relaxed);
                }
            } else {
                MISSES.fetch_add(1, Relaxed);
                crate::metrics::semantic(false, false);
                batch.commit(
                    language,
                    Lookup {
                        loaded: (parsed.clone(), None),
                        publish: Some(observed),
                    },
                );
            }
        }
        Ok(parsed)
    }

    /// The caller bounds each group by file count and input bytes. Workers
    /// only read the snapshot. Publish in request order so eviction and the
    /// resulting snapshot do not depend on scheduling.
    pub fn load_facts(&mut self, group: &[(&Path, &'static str)]) -> Vec<Result<Loaded, V2Error>> {
        let inputs = group
            .iter()
            .map(|&(p, lang)| (p, lang, READ_SOURCE_BYTES))
            .collect();
        self.load_group(inputs, true).collect()
    }

    pub(super) fn load_group<'a>(
        &'a self,
        group: Vec<(&'a Path, &'static str, u64)>,
        need_facts: bool,
    ) -> impl Iterator<Item = Result<Loaded, V2Error>> + 'a {
        let counters = crate::metrics::current();
        let lookup = |&(path, language, limit): &(&Path, &'static str, u64)| {
            crate::metrics::scoped(&counters, || {
                self.lookup_limited(path, language, need_facts, limit)
            })
        };
        // Keep fact extraction on the shared Rayon pool, including singleton batches.
        let lookups: Vec<_> = if !need_facts && group.len() == 1 {
            vec![lookup(&group[0])]
        } else {
            group.par_iter().map(lookup).collect()
        };
        // Publish lazily in input order. A file that outgrew its allocation
        // runs alone after the workers join, never alongside other large reads.
        group
            .into_iter()
            .zip(lookups)
            .map(move |((path, lang, limit), result)| {
                let result = match result {
                    Err(e) if e.code == "EPAGE" && limit < READ_SOURCE_BYTES => {
                        self.lookup(path, lang, need_facts)
                    }
                    other => other,
                };
                result.map(|lookup| self.commit(lang, lookup))
            })
    }

    fn commit(&self, language: &'static str, result: Lookup) -> Loaded {
        if let Some((cache, observed)) = self.snapshot.as_ref().zip(result.publish) {
            let (parsed, facts) = &result.loaded;
            cache.publish(
                observed,
                &RecordRef {
                    revision: &parsed.revision,
                    language,
                    partial: parsed.partial,
                    symbols: &parsed.symbols,
                    facts,
                },
            );
        }
        result.loaded
    }

    fn key(&self, path: &Path) -> Option<String> {
        let rel = path.strip_prefix(&self.root).ok()?.to_str()?;
        Some(sha256_hex(rel.as_bytes()))
    }

    /// Units need live trees. Publish symbols without replacing same-revision
    /// Trace facts with a summary, or loading the source twice on a cold hit.
    pub fn load_tree(
        &mut self,
        path: &Path,
        language: &'static str,
    ) -> Result<Arc<ParsedSource>, V2Error> {
        let target = self
            .snapshot
            .as_ref()
            .zip(self.key(path))
            .map(|(cache, key)| (cache, cache.observe(key)));
        let parsed = source_index::load(path, language)?;
        if let Some((cache, observed)) = target {
            if !observed
                .row
                .as_ref()
                .is_some_and(|row| row.matches(&parsed.revision, language))
            {
                cache.publish(
                    observed,
                    &RecordRef {
                        revision: &parsed.revision,
                        language,
                        partial: parsed.partial,
                        symbols: &parsed.symbols,
                        facts: &None,
                    },
                );
            }
        }
        Ok(parsed)
    }

    fn lookup(
        &self,
        path: &Path,
        language: &'static str,
        need_facts: bool,
    ) -> Result<Lookup, V2Error> {
        self.lookup_limited(path, language, need_facts, READ_SOURCE_BYTES)
    }

    fn lookup_limited(
        &self,
        path: &Path,
        language: &'static str,
        need_facts: bool,
        limit: u64,
    ) -> Result<Lookup, V2Error> {
        let key = self.key(path);
        let Some((cache, key)) = self.snapshot.as_ref().zip(key) else {
            let parsed = source_index::load_checked(path, language, None, limit)?;
            return Ok(Lookup {
                loaded: (
                    parsed.summary.clone(),
                    need_facts
                        .then(|| parsed.cached_trace_facts(language))
                        .flatten(),
                ),
                publish: None,
            });
        };
        let observed = cache.observe(key);
        let mut checked = None;
        if let Some(stored) = &observed.row {
            // A timestamp and a file size cannot establish revision identity.
            let (source, revision) =
                crate::read_v2::read_source_limited(&path.to_string_lossy(), limit)?;
            if let Some(parsed) = source_index::by_revision(path, language, &revision) {
                HITS.fetch_add(1, Relaxed);
                crate::metrics::semantic(true, false);
                let facts = need_facts
                    .then(|| parsed.cached_trace_facts(language))
                    .flatten();
                return Ok(Lookup {
                    publish: (facts.is_some() && !stored.has_facts).then_some(observed),
                    loaded: (parsed.summary.clone(), facts),
                });
            }
            if let Ok(row) = serde_json::from_slice::<Record>(&stored.bytes) {
                if row.revision == revision
                    && row.language == language
                    && (!need_facts || row.facts.is_some())
                {
                    HITS.fetch_add(1, Relaxed);
                    crate::metrics::semantic(true, stored.from_disk);
                    if stored.from_disk {
                        HYDRATED.fetch_add(1, Relaxed);
                    }
                    return Ok(Lookup {
                        loaded: (
                            Arc::new(Summary {
                                source,
                                revision,
                                symbols: row.symbols,
                                partial: row.partial,
                            }),
                            row.facts,
                        ),
                        publish: None,
                    });
                }
            }
            // A stale snapshot is not a write. Require the observed digest on
            // a stamp hit without detaching peers parsing the new version.
            checked = Some(revision);
        }
        MISSES.fetch_add(1, Relaxed);
        crate::metrics::semantic(false, false);
        let parsed = source_index::load_checked(path, language, checked.as_deref(), limit)?;
        let facts = need_facts
            .then(|| parsed.cached_trace_facts(language))
            .flatten();
        Ok(Lookup {
            loaded: (parsed.summary.clone(), facts),
            publish: Some(observed),
        })
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        if let Some(snapshot) = &self.snapshot {
            snapshot.schedule();
        }
    }
}

pub fn reset(root: Option<&Path>) {
    // An unresolvable scoped reset must never become a global reset.
    match root {
        Some(root) => {
            if let Some(file) = snapshot_file(root) {
                save::retire(Some(&file));
            }
        }
        None => save::retire(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(run: impl FnOnce(&Path, &Path)) {
        let _guard = ledger::test_lock();
        let tmp = std::env::temp_dir().join(format!("forge-semantic-{}", ledger::ticket_counter()));
        std::fs::create_dir(&tmp).unwrap();
        let root = tmp.canonicalize().unwrap();
        ledger::use_test_data_dir(&root.join("data"));
        for file in ["a.ts", "b.ts"] {
            std::fs::write(root.join(file), "export function alpha() { return 1 }").unwrap();
        }
        run(&root, &snapshot_file(&root).unwrap());
        reset(Some(&root));
        source_index::reset(Some(&root));
        std::fs::remove_dir_all(root).unwrap();
    }

    // Pause after capture, before gzip. The channel records every real encode
    // attempt, so the test can distinguish coalescing from queuing images.
    fn paused_save(
        root: &Path,
    ) -> (
        std::sync::mpsc::Receiver<std::thread::ThreadId>,
        std::sync::mpsc::Sender<()>,
    ) {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let (started, saves) = channel();
        let (resume, wait) = channel();
        let mut batch = Batch::new(root);
        batch.load_tree(&root.join("a.ts"), "typescript").unwrap();
        let slot = batch.snapshot.as_ref().unwrap();
        *slot.before_encode.lock().unwrap() = Some(Box::new(move || {
            let _ = started.send(std::thread::current().id());
            let _ = wait.recv_timeout(Duration::from_secs(5));
        }));
        drop(batch);
        let writer = saves.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_ne!(writer, std::thread::current().id());
        (saves, resume)
    }

    #[test]
    fn deep_symbol_trees_remain_live_but_only_decodable_records_are_cached() {
        workspace(|root, _| {
            for levels in [62, 63, 500] {
                let file = root.join(format!("nested{levels}.ts"));
                let source = "function f(){".repeat(levels) + &"}".repeat(levels);
                std::fs::write(&file, source).unwrap();
                let mut batch = Batch::new(root);
                let (summary, _) = batch.load(&file, "typescript", false).unwrap();
                let depth = Symbol::preorder(&summary.symbols).last().unwrap().0;
                assert_eq!(depth + 1, levels);
                let slot = batch.snapshot.as_ref().unwrap();
                let stored = slot.observe(batch.key(&file).unwrap()).row;
                assert_eq!(stored.is_some(), levels == 62);
                if let Some(row) = stored {
                    let record: Record = serde_json::from_slice(&row.bytes).unwrap();
                    assert_eq!(Symbol::preorder(&record.symbols).count(), levels);
                }
            }
        });
    }

    #[test]
    fn frozen_save_does_not_block_queries_and_a_burst_writes_only_the_latest_image() {
        workspace(|root, file| {
            let (saves, resume) = paused_save(root);
            for name in ["b.ts", "a.ts"] {
                let mut batch = Batch::new(root);
                assert!(batch
                    .load(&root.join(name), "typescript", true)
                    .unwrap()
                    .1
                    .is_some());
            }
            assert!(!file.exists());
            drop(resume);
            assert!(drain());
            assert_eq!(saves.try_iter().count(), 1, "one follow-up encode");
            let saved = Snapshot::new(file.to_owned());
            assert_eq!(saved.rows.len(), 2);
            assert!(saved.rows.values().all(|row| row.has_facts));
        });
    }

    #[test]
    fn reset_cancels_both_the_frozen_and_the_queued_image() {
        workspace(|root, file| {
            let (saves, resume) = paused_save(root);
            Batch::new(root)
                .load_tree(&root.join("b.ts"), "typescript")
                .unwrap();
            reset(Some(root));
            drop(resume);
            assert!(drain());
            assert_eq!(saves.try_iter().count(), 0);
            assert!(!file.exists());
            Batch::new(root)
                .load_tree(&root.join("b.ts"), "typescript")
                .unwrap();
            assert!(drain());
            assert_eq!(Snapshot::new(file.to_owned()).order, [sha256_hex(b"b.ts")]);
        });
    }

    #[test]
    fn saturated_slots_preserve_pending_images_and_fall_back_to_live_sources() {
        workspace(|root, file| {
            let (_saves, resume) = paused_save(root);
            let mut roots = Vec::new();
            for i in 1..=MAX_WORKSPACES {
                let dir = root.join(format!("repo-{i}"));
                std::fs::create_dir(&dir).unwrap();
                let path = dir.join("source.ts");
                std::fs::write(&path, "export function live() {}").unwrap();
                let mut batch = Batch::new(&dir);
                assert_eq!(batch.snapshot.is_some(), i < MAX_WORKSPACES);
                let (parsed, _) = batch.load(&path, "typescript", false).unwrap();
                assert_eq!(parsed.symbols[0].name, "live");
                roots.push(dir);
            }
            drop(resume);
            assert!(drain());
            assert!(file.exists());
            let overflow = roots.pop().unwrap();
            assert!(Batch::new(&overflow).snapshot.is_some());
            reset(Some(&overflow));
            for dir in roots {
                let saved = Snapshot::new(snapshot_file(&dir).unwrap());
                assert_eq!(saved.order, [sha256_hex(b"source.ts")]);
                reset(Some(&dir));
            }
        });
    }

    #[test]
    fn failed_save_is_advisory_and_retries_on_a_later_hot_batch() {
        workspace(|root, file| {
            let mut batch = Batch::new(root);
            let a = root.join("a.ts");
            let revision = batch.load_tree(&a, "typescript").unwrap().revision.clone();
            let slot = batch.snapshot.as_ref().unwrap().clone();
            std::fs::create_dir_all(file).unwrap();
            let errors = FAILURES.load(Relaxed);
            drop(batch);
            assert!(drain());
            assert!(FAILURES.load(Relaxed) > errors);
            assert!(slot.dirty.load(Relaxed));
            std::fs::remove_dir(file).unwrap();
            assert_eq!(
                Batch::new(root)
                    .load(&a, "typescript", false)
                    .unwrap()
                    .0
                    .revision,
                revision
            );
            assert!(drain());
            assert!(!slot.dirty.load(Relaxed));
            assert!(Snapshot::new(file.to_owned()).rows[&sha256_hex(b"a.ts")]
                .matches(&revision, "typescript"));
        });
    }

    #[test]
    fn grouped_growth_rechecks_alone_and_publishes_only_consumed_inputs() {
        workspace(|root, file| {
            let a = root.join("a.ts");
            let b = root.join("b.ts");
            let batch = Batch::new(root);
            let mut results =
                batch.load_group(vec![(&b, "typescript", 1), (&a, "typescript", 100)], false);
            // b no longer fits its walk hint. No truncated parse or speculative publication.
            let cache = batch.snapshot.as_ref().unwrap();
            assert!(cache.snapshot().rows.is_empty());
            let summary = results.next().unwrap().unwrap().0;
            assert_eq!(summary.source, std::fs::read_to_string(&b).unwrap());
            assert_eq!(summary.symbols[0].name, "alpha");
            assert_eq!(cache.snapshot().order, [sha256_hex(b"b.ts")]);
            drop(results);
            drop(batch);
            assert!(drain());
            let saved = Snapshot::new(file.to_owned());
            assert_eq!(saved.order, [sha256_hex(b"b.ts")]);
        });
    }

    #[test]
    fn parallel_fact_walks_keep_request_metrics_and_flush_both_rows() {
        workspace(|root, file| {
            let gate = std::sync::Barrier::new(2);
            let run = |name: &str| {
                let mut batch = Batch::new(root);
                let path = root.join(name);
                gate.wait();
                crate::metrics::measure(
                    &json!({"metrics": true}),
                    std::time::Duration::ZERO,
                    || {
                        let rows = batch.load_facts(&[(&path, "typescript")]);
                        assert!(rows[0].as_ref().unwrap().1.is_some());
                        json!({})
                    },
                )
            };
            std::thread::scope(|scope| {
                let a = scope.spawn(|| run("a.ts"));
                let b = scope.spawn(|| run("b.ts"));
                for result in [a.join().unwrap(), b.join().unwrap()] {
                    assert_eq!(
                        result["metrics"]["semanticCache"],
                        json!({"hits":0,"diskHits":0,"misses":1})
                    );
                    assert_eq!(
                        result["metrics"]["sourceCache"],
                        json!({"hits":0,"misses":1})
                    );
                }
            });
            assert!(drain());
            let saved = Snapshot::new(file.to_owned());
            assert_eq!(saved.rows.len(), 2);
            assert!(saved.rows.values().all(|row| row.has_facts));
        });
    }

    #[test]
    fn late_lookup_can_only_upgrade_a_matching_summary() {
        workspace(|root, file| {
            let slow = Batch::new(root);
            let mut peer = Batch::new(root);
            let a = root.join("a.ts");
            let b = root.join("b.ts");
            let summary = slow.lookup(&a, "typescript", false).unwrap();
            let upgrade = slow.lookup(&a, "typescript", true).unwrap();
            peer.load_tree(&a, "typescript").unwrap();
            slow.commit("typescript", upgrade);
            slow.commit("typescript", summary);

            let stale = slow.lookup(&b, "typescript", true).unwrap();
            std::fs::write(&b, "export const changed = 2;").unwrap();
            source_index::invalidate(&b);
            let fresh = peer.load_tree(&b, "typescript").unwrap();
            slow.commit("typescript", stale);
            drop(peer);
            drop(slow);
            assert!(drain());
            let saved = Snapshot::new(file.to_owned());
            assert!(saved.rows[&sha256_hex(b"a.ts")].has_facts);
            let row = &saved.rows[&sha256_hex(b"b.ts")];
            assert!(row.matches(&fresh.revision, "typescript"));
            assert!(!row.has_facts);
        });
    }

    #[test]
    fn overlapping_batches_preserve_disjoint_rows_on_disk() {
        workspace(|root, file| {
            let mut a = Batch::new(root);
            let mut b = Batch::new(root);
            a.load(&root.join("a.ts"), "typescript", true).unwrap();
            b.load_tree(&root.join("b.ts"), "typescript").unwrap();
            drop(b);
            drop(a);
            assert!(drain());
            let saved = Snapshot::new(file.to_owned());
            assert_eq!(saved.rows.len(), 2);
            assert!(saved.rows[&sha256_hex(b"a.ts")].has_facts);
        });
    }

    #[test]
    fn reset_detaches_even_a_dirty_live_batch() {
        workspace(|root, file| {
            let mut old = Batch::new(root);
            old.load_tree(&root.join("a.ts"), "typescript").unwrap();
            reset(Some(root));
            drop(old);
            assert!(!file.exists());
            let mut fresh = Batch::new(root);
            fresh.load_tree(&root.join("b.ts"), "typescript").unwrap();
            drop(fresh);
            assert!(drain());
            let saved = Snapshot::new(file.to_owned());
            assert_eq!(saved.rows.len(), 1);
            assert!(saved.rows.contains_key(&sha256_hex(b"b.ts")));
        });
    }
}
