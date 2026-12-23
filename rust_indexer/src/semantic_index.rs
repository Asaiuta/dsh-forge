//! Persistent, content-checked results of syntax extraction. Only the symbol
//! tree and Trace facts cross process boundaries. Node handles, source text,
//! resolved imports and edit positions always come from the live workspace.
use crate::{
    budget::V2Error,
    guard::sha256_hex,
    ledger,
    source_index::{self, Summary},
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
    atomic::{AtomicU64, Ordering::Relaxed},
    Arc, Mutex,
};

// Bump when grammar settings or the shape/meaning of extracted facts changes.
const HEADER: &[u8] = b"forge-semantic-v4\n";
const MAX_BYTES: usize = 24 * 1024 * 1024;
const MAX_RECORD: usize = 1024 * 1024;
const MAX_ENTRIES: usize = 8192;
const KEY_LEN: usize = 64;
type Facts = Option<(Value, bool)>;
type Loaded = (Arc<Summary>, Facts);

struct Lookup {
    loaded: Loaded,
    publish: Option<String>,
}

static HITS: AtomicU64 = AtomicU64::new(0);
static HYDRATED: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
static SAVES: AtomicU64 = AtomicU64::new(0);
static FAILURES: AtomicU64 = AtomicU64::new(0);

pub fn stats() -> Value {
    json!({"hits":HITS.load(Relaxed), "diskHits":HYDRATED.load(Relaxed), "misses":MISSES.load(Relaxed),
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

struct Snapshot {
    file: PathBuf,
    rows: HashMap<String, Stored>,
    order: VecDeque<String>,
    bytes: usize,
    dirty: bool,
}
static LAST: Mutex<Option<Snapshot>> = Mutex::new(None);

fn snapshot_file(root: &Path) -> Option<PathBuf> {
    #[cfg(test)]
    if !ledger::has_test_data_dir() {
        return None;
    }
    let workspace = crate::project::project_id(root.to_str()?).ok()?;
    Some(
        ledger::data_dir()
            .join("semantic")
            .join(format!("{workspace}.v4.gz")),
    )
}

impl Snapshot {
    fn new(file: PathBuf) -> Self {
        let mut snapshot = Self {
            file,
            rows: HashMap::new(),
            order: VecDeque::new(),
            bytes: HEADER.len(),
            dirty: false,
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
                    Stored {
                        bytes: record.to_owned(),
                        from_disk: true,
                        has_facts: flags == b'1',
                    },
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
            self.bytes -= row.bytes.len() + KEY_LEN + 2;
        }
    }
    fn insert(&mut self, key: String, record: &RecordRef<'_>) {
        let Ok(encoded) = serde_json::to_vec(record) else {
            return;
        };
        let size = KEY_LEN + encoded.len() + 2;
        if size > MAX_RECORD {
            return;
        }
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
            Stored {
                bytes: encoded,
                from_disk: false,
                has_facts: record.facts.is_some(),
            },
        );
        self.dirty = true;
    }
    fn save(&self) -> Option<()> {
        let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
        gzip.write_all(HEADER).ok()?;
        for key in &self.order {
            gzip.write_all(key.as_bytes()).ok()?;
            let row = &self.rows[key];
            gzip.write_all(if row.has_facts { b"1" } else { b"0" })
                .ok()?;
            gzip.write_all(&row.bytes).ok()?;
            gzip.write_all(b"\n").ok()?;
        }
        let compressed = gzip.finish().ok()?;
        std::fs::create_dir_all(self.file.parent()?).ok()?;
        ledger::atomic_write(&self.file, &compressed).ok()
    }
}

/// At most one rewrite per walk. Cache I/O is advisory and never gates a read.
pub struct Batch {
    root: PathBuf,
    snapshot: Option<Snapshot>,
}
impl Batch {
    pub fn new(canonical_root: &Path) -> Self {
        let snapshot = snapshot_file(canonical_root).map(|file| {
            let old = LAST.lock().unwrap_or_else(|e| e.into_inner()).take();
            old.filter(|s| s.file == file)
                .unwrap_or_else(|| Snapshot::new(file))
        });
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

    /// The caller bounds each group by file count and input bytes. Workers
    /// only read the snapshot. Publish in request order so eviction and the
    /// single end-of-walk write do not depend on scheduling.
    pub fn load_facts(&mut self, group: &[(&Path, &'static str)]) -> Vec<Result<Loaded, V2Error>> {
        let lookups: Vec<_> = group
            .par_iter()
            .map(|&(path, language)| self.lookup(path, language, true))
            .collect();
        group
            .iter()
            .zip(lookups)
            .map(|(&(_, lang), result)| result.map(|lookup| self.commit(lang, lookup)))
            .collect()
    }

    fn commit(&mut self, language: &'static str, result: Lookup) -> Loaded {
        if let Some((cache, key)) = self.snapshot.as_mut().zip(result.publish) {
            let (parsed, facts) = &result.loaded;
            cache.insert(
                key,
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

    fn lookup(
        &self,
        path: &Path,
        language: &'static str,
        need_facts: bool,
    ) -> Result<Lookup, V2Error> {
        let key = path
            .strip_prefix(&self.root)
            .ok()
            .and_then(Path::to_str)
            .map(|rel| sha256_hex(rel.as_bytes()));
        let Some((cache, key)) = self.snapshot.as_ref().zip(key) else {
            let parsed = source_index::load(path, language)?;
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
        if let Some(stored) = cache.rows.get(&key) {
            // A timestamp and a file size cannot establish revision identity.
            let (source, revision) = crate::read_v2::read_source(&path.to_string_lossy())?;
            if let Some(parsed) = source_index::by_revision(path, language, &revision) {
                HITS.fetch_add(1, Relaxed);
                let facts = need_facts
                    .then(|| parsed.cached_trace_facts(language))
                    .flatten();
                return Ok(Lookup {
                    publish: (facts.is_some() && !stored.has_facts).then_some(key),
                    loaded: (parsed.summary.clone(), facts),
                });
            }
            if let Ok(row) = serde_json::from_slice::<Record>(&stored.bytes) {
                if row.revision == revision
                    && row.language == language
                    && (!need_facts || row.facts.is_some())
                {
                    HITS.fetch_add(1, Relaxed);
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
            source_index::invalidate(path);
        }
        MISSES.fetch_add(1, Relaxed);
        let parsed = source_index::load(path, language)?;
        let facts = need_facts
            .then(|| parsed.cached_trace_facts(language))
            .flatten();
        Ok(Lookup {
            loaded: (parsed.summary.clone(), facts),
            publish: Some(key),
        })
    }
}
impl Drop for Batch {
    fn drop(&mut self) {
        if let Some(mut snapshot) = self.snapshot.take() {
            if snapshot.dirty {
                if snapshot.save().is_some() {
                    SAVES.fetch_add(1, Relaxed);
                } else {
                    FAILURES.fetch_add(1, Relaxed);
                }
                snapshot.dirty = false;
            }
            *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some(snapshot);
        }
    }
}

pub fn reset(root: Option<&Path>) {
    let file = root.and_then(snapshot_file);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if root.is_none()
        || last
            .as_ref()
            .is_some_and(|s| Some(&s.file) == file.as_ref())
    {
        *last = None;
    }
    // Scope disk eviction to the exact workspace. Global reset releases RAM.
    if let Some(file) = file {
        let _ = std::fs::remove_file(file);
    }
}
