//! Construction ledger (protocol v2), field-compatible with src/ledger.ts so
//! the old client UI keeps reading histories written here.
//!
//! Layout per workspace, unchanged from the legacy store:
//!   <dataDir>/snapshots/<workspaceKey>/workspace.json — { root }
//!   <dataDir>/snapshots/<workspaceKey>/ledger.jsonl   — one batch per line
//!   <dataDir>/snapshots/<workspaceKey>/blobs/<sha>.gz — gzip(raw bytes)
//!   <dataDir>/snapshots/<workspaceKey>/state.json     — last-known disk hashes
//!
//! Note: the spec sketch writes `${dataDir}/ledger/<workspaceHash>.jsonl`; the
//! legacy layout above is what the old client reads, so it wins (see the
//! delivery report). The write path here is deliberately simpler than the
//! legacy WAL: the sidecar is single-threaded per request, so the batch is
//! written to disk first and the ledger line appended after — a failed append
//! is reported with the file changes already restored.

use crate::budget::V2Error;
use crate::guard::sha256_hex;
use crate::metadata::{self, PreservedAttributes};
use sha2::{Digest, Sha256};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Store locations
// ---------------------------------------------------------------------------

/// Persistent data root (src/data-dir.ts): DSH_FORGE_DATA_DIR or ~/.dsh/forge.
pub fn data_dir() -> PathBuf {
    #[cfg(test)]
    if let Some(dir) = test_data_dir() {
        return dir;
    }
    if let Ok(override_dir) = std::env::var("DSH_FORGE_DATA_DIR") {
        if !override_dir.trim().is_empty() {
            return PathBuf::from(override_dir.trim());
        }
    }
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".to_string());
    Path::new(&home).join(".dsh").join("forge")
}

// Test hooks: the data root is process-global state, so parallel tests pin it
// behind a lock instead of racing the environment variable.
#[cfg(test)]
static TEST_DATA_DIR: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
fn test_data_dir() -> Option<PathBuf> {
    TEST_DATA_DIR.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
}

#[cfg(test)]
pub fn use_test_data_dir(path: &Path) {
    *TEST_DATA_DIR.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(path.to_path_buf());
}

/// sha256(resolved lowercase root).hex[..16] — the legacy workspace key.
pub fn workspace_key(root: &str) -> String {
    sha256_hex(root.replace('/', "\\").to_lowercase().as_bytes())[..16].to_string()
}

#[derive(Clone, Debug)]
pub struct StorePaths {
    /// The workspace root as recorded in workspace.json.
    pub root: String,
    pub dir: PathBuf,
    pub ledger_file: PathBuf,
    /// Legacy layout keeps a state.json cache beside the ledger; the ledger is
    /// the only truth this sidecar reads, so the path stays for compatibility.
    #[allow(dead_code)]
    pub state_file: PathBuf,
    pub blobs_dir: PathBuf,
}

pub fn store_for(workspace_root: &str) -> StorePaths {
    store_for_in(&data_dir().join("snapshots"), workspace_root)
}

/// Explicit-base variant: tests (and any future caller) pin the store root
/// without touching process-global env.
pub fn store_for_in(base: &Path, workspace_root: &str) -> StorePaths {
    let dir = base.join(workspace_key(workspace_root));
    StorePaths {
        root: workspace_root.to_string(),
        dir: dir.clone(),
        ledger_file: dir.join("ledger.jsonl"),
        state_file: dir.join("state.json"),
        blobs_dir: dir.join("blobs"),
    }
}

/// `workspace.json` records the human-readable root; write once.
pub fn ensure_workspace_meta(store: &StorePaths) -> Result<(), V2Error> {
    std::fs::create_dir_all(&store.dir)
        .map_err(|e| V2Error::eio(format!("create store dir: {e}"), "check DSH_FORGE_DATA_DIR points at a writable directory"))?;
    let meta = store.dir.join("workspace.json");
    if !meta.exists() {
        atomic_write(&meta, json!({ "root": store.root }).to_string().as_bytes())?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Atomic file replacement
// ---------------------------------------------------------------------------

/// Replace one file via a flushed sibling; the original survives failed writes.
pub fn atomic_write(file: &Path, bytes: &[u8]) -> Result<(), V2Error> {
    let preserved = match std::fs::metadata(file) {
        Ok(_) => Some(PreservedAttributes::capture(file)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    atomic_write_preserved(file, bytes, preserved.as_ref())
}

fn retryable_replace(error: &std::io::Error) -> bool {
    cfg!(windows) && error.raw_os_error() == Some(32)
}

fn atomic_write_preserved(file: &Path, bytes: &[u8], preserved: Option<&PreservedAttributes>) -> Result<(), V2Error> {
    metadata::ensure_writable(file)?;
    let absent = match std::fs::symlink_metadata(file) {
        Ok(_) => false,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => return Err(error.into()),
    };
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(|e| V2Error::eio(format!("create parent of {}: {e}", file.display()), "check the directory is writable"))?;
    }
    let temp = file.with_extension(format!("forge-{}-{}.tmp", std::process::id(), ticket_counter()));
    let staged = (|| -> Result<(), V2Error> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&temp)
            .map_err(|e| V2Error::eio(format!("create {}: {e}", temp.display()), "check the directory is writable"))?;
        f.write_all(bytes).map_err(|e| V2Error::eio(format!("write {}: {e}", temp.display()), "check disk space and permissions"))?;
        if let Some(attributes) = preserved { attributes.apply_to(&temp)?; }
        f.sync_all().map_err(Into::into)
    })();
    if let Err(error) = staged {
        let _ = metadata::remove_owned(&temp);
        return Err(error);
    }
    if absent {
        let result = metadata::publish_no_replace(&temp, file);
        if result.is_err() { let _ = metadata::remove_owned(&temp); }
        return result;
    }
    // Windows may briefly deny replacement while another handle is closing;
    // retry only that transient code, with a short bounded total delay.
    for attempt in 0..4u32 {
        match std::fs::rename(&temp, file) {
            Ok(()) => return Ok(()),
            Err(e) => {
                if !retryable_replace(&e) || attempt == 3 {
                    let _ = metadata::remove_owned(&temp);
                    return Err(V2Error::eio(format!("replace {}: {e}", file.display()), "close any program holding the file, then retry"));
                }
                std::thread::sleep(std::time::Duration::from_millis(10 * (attempt as u64 + 1)));
            }
        }
    }
    unreachable!("retry loop returns on its last attempt");
}

// ---------------------------------------------------------------------------
// Recoverable file transactions
// ---------------------------------------------------------------------------

/// One target's exact before/after bytes; None denotes an absent file.
pub struct FileChange {
    pub path: PathBuf,
    pub before: Option<Vec<u8>>,
    pub after: Option<Vec<u8>>,
}

/// Reject aliases before any target is changed. Existing targets are canonicalized;
/// missing targets use their normalized absolute path (and canonical parent).
pub fn reject_duplicate_paths<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Result<(), V2Error> {
    let mut seen = std::collections::HashSet::new();
    for path in paths {
        let absolute = std::path::absolute(path)?;
        let mut normalized = PathBuf::new();
        for component in absolute.components() {
            match component {
                std::path::Component::CurDir => {},
                std::path::Component::ParentDir => { normalized.pop(); },
                other => normalized.push(other.as_os_str()),
            }
        }
        let canonical = std::fs::canonicalize(&normalized).unwrap_or_else(|_| {
            normalized.parent().and_then(|parent| std::fs::canonicalize(parent).ok())
                .and_then(|parent| normalized.file_name().map(|name| parent.join(name)))
                .unwrap_or(normalized)
        });
        let key = if cfg!(windows) { canonical.to_string_lossy().to_lowercase() } else { canonical.to_string_lossy().into_owned() };
        if !seen.insert(key) {
            return Err(V2Error::eparam(format!("duplicate transaction target: {}", path.display()), "combine changes for the same file into one steps entry"));
        }
    }
    Ok(())
}

pub fn read_optional_file(path: &Path) -> Result<Option<Vec<u8>>, V2Error> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(V2Error::eio(format!("read {}: {error}", path.display()), "inspect the target before retrying")),
    }
}

fn check_file_state(path: &Path, expected: &Option<Vec<u8>>) -> Result<(), V2Error> {
    if read_optional_file(path)? != *expected {
        return Err(V2Error::erev(format!("file changed while planning: {}", path.display()), "re-read the file and redo the operation"));
    }
    Ok(())
}

fn set_file_state(path: &Path, bytes: &Option<Vec<u8>>) -> Result<(), V2Error> {
    match bytes {
        Some(bytes) => atomic_write(path, bytes),
        None => match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(V2Error::eio(format!("remove {}: {error}", path.display()), "inspect the file before retrying")),
        },
    }
}

enum AppliedChange {
    File(usize),
    Rename { source: usize, destination: usize },
}

pub struct FileTransaction<'a> {
    changes: &'a [FileChange],
    applied: Vec<AppliedChange>,
}

impl FileTransaction<'_> {
    /// Recheck at each mutation fence; earlier targets are restored on failure.
    pub fn apply(&mut self, index: usize) -> Result<(), V2Error> {
        let change = &self.changes[index];
        check_file_state(&change.path, &change.before)?;
        metadata::ensure_writable(&change.path)?;
        set_file_state(&change.path, &change.after)?;
        self.applied.push(AppliedChange::File(index));
        Ok(())
    }

    /// Preserve the existing rename semantics for fileops move.
    pub fn rename(&mut self, source: usize, destination: usize) -> Result<(), V2Error> {
        let src = &self.changes[source];
        let dst = &self.changes[destination];
        check_file_state(&src.path, &src.before)?;
        check_file_state(&dst.path, &dst.before)?;
        metadata::ensure_writable(&src.path)?;
        std::fs::rename(&src.path, &dst.path).map_err(|error| V2Error::eio(
            format!("move {} -> {}: {error}", src.path.display(), dst.path.display()),
            "check both paths and volumes before retrying",
        ))?;
        self.applied.push(AppliedChange::Rename { source, destination });
        Ok(())
    }
}

/// Restore only targets this operation changed, never a later external write.
/// This handles returned I/O errors; it is not a crash-recovery journal.
pub fn with_file_transaction<T>(changes: &[FileChange], operation: impl FnOnce(&mut FileTransaction<'_>) -> Result<T, V2Error>) -> Result<T, V2Error> {
    reject_duplicate_paths(changes.iter().map(|change| change.path.as_path()))?;
    for change in changes { check_file_state(&change.path, &change.before)?; }
    let preserved: Vec<Option<PreservedAttributes>> = changes.iter().map(|change| {
        if change.before.is_some() { PreservedAttributes::capture(&change.path).map(Some) } else { Ok(None) }
    }).collect::<Result<_, _>>()?;
    let mut transaction = FileTransaction { changes, applied: Vec::new() };
    match operation(&mut transaction) {
        Ok(value) => Ok(value),
        Err(error) => {
            let changed = transaction.applied.len();
            let mut failures = Vec::new();
            for applied in transaction.applied.into_iter().rev() {
                let restored = match applied {
                    AppliedChange::File(index) => {
                        let change = &changes[index];
                        check_file_state(&change.path, &change.after).and_then(|_| match &change.before {
                            Some(bytes) => atomic_write_preserved(&change.path, bytes, preserved[index].as_ref()),
                            None => set_file_state(&change.path, &change.before),
                        })
                    },
                    AppliedChange::Rename { source, destination } => {
                        let src = &changes[source];
                        let dst = &changes[destination];
                        check_file_state(&src.path, &src.after)
                            .and_then(|_| check_file_state(&dst.path, &dst.after))
                            .and_then(|_| std::fs::rename(&dst.path, &src.path).map_err(|error| V2Error::eio(
                                format!("restore move {} -> {}: {error}", dst.path.display(), src.path.display()), "inspect both targets",
                            )))
                    },
                };
                if let Err(restore_error) = restored { failures.push(restore_error.to_string()); }
            }
            if !failures.is_empty() {
                return Err(V2Error::eio(format!("{error}; restoration incomplete: {}", failures.join("; ")), "inspect the listed targets and ledger before retrying; partial changes may remain"));
            }
            let effect = if changed == 0 { "no target changes committed".to_string() } else { format!("restored {changed} changed target(s)") };
            Err(V2Error::new(error.code, format!("{}; {effect}", error.message), error.recover))
        },
    }
}

// ---------------------------------------------------------------------------
// Streaming copy publication
// ---------------------------------------------------------------------------

struct OwnedStage(PathBuf);
impl Drop for OwnedStage {
    fn drop(&mut self) { let _ = metadata::remove_owned(&self.0); }
}

fn same_stamp(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    let same = a.len() == b.len() && a.modified().ok() == b.modified().ok() && a.created().ok() == b.created().ok();
    #[cfg(unix)]
    { use std::os::unix::fs::MetadataExt; same && a.dev() == b.dev() && a.ino() == b.ino() }
    #[cfg(not(unix))]
    { same }
}

/// Hash original bytes with a fixed buffer and reject an ordinary concurrent write.
pub fn file_digest(path: &Path) -> Result<(String, u64, std::fs::Metadata), V2Error> {
    let mut input = std::fs::File::open(path)?;
    let before = input.metadata()?;
    if !before.is_file() { return Err(V2Error::eparam("expected a regular file", "choose one file, not a directory")); }
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut bytes = 0u64;
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 { break; }
        hasher.update(&buffer[..count]); bytes += count as u64;
    }
    if bytes != before.len() || !same_stamp(&before, &input.metadata()?) || !same_stamp(&before, &std::fs::metadata(path)?) {
        return Err(V2Error::erev(format!("file changed while hashing {}", path.display()), "retry against a stable file"));
    }
    Ok((format!("{:x}", hasher.finalize()), bytes, before))
}

/// Stream a source into a private sibling, publish no-clobber, then append the
/// caller's ledger record. Failed bookkeeping removes only our unchanged copy.
pub fn copy_file_recorded<T>(source: &Path, destination: &Path, expected: &str,
    commit: impl FnOnce(&Path, &str, u64) -> Result<T, V2Error>) -> Result<T, V2Error> {
    let preserved = PreservedAttributes::capture(source)?;
    let mut input = std::fs::File::open(source)?;
    let before = input.metadata()?;
    if !before.is_file() { return Err(V2Error::eparam("copy needs a regular file", "directories are not copied recursively")); }
    let stage = OwnedStage(destination.with_extension(format!("forge-copy-{}.tmp", ticket_counter())));
    let mut output = std::fs::OpenOptions::new().write(true).create_new(true).open(&stage.0)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut bytes = 0u64;
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 { break; }
        output.write_all(&buffer[..count])?;
        hasher.update(&buffer[..count]); bytes += count as u64;
    }
    let revision = format!("{:x}", hasher.finalize());
    if revision != expected.to_lowercase() || bytes != before.len() || !same_stamp(&before, &input.metadata()?) {
        return Err(V2Error::erev("copy source changed or its revision does not match", "stat the source and retry with its current revision"));
    }
    preserved.apply_to(&stage.0)?;
    output.sync_all()?;
    drop(output);
    let (current, _, _) = file_digest(source)?;
    if current != revision {
        return Err(V2Error::erev("copy source changed before publication", "stat the source and retry with its current revision"));
    }
    metadata::publish_no_replace(&stage.0, destination)?;
    match commit(destination, &revision, bytes) {
        Ok(value) => Ok(value),
        Err(error) => {
            let rollback = file_digest(destination).and_then(|(current, _, _)| {
                if current != revision { return Err(V2Error::erev("new copy was changed by another writer", "inspect destination before retrying")); }
                metadata::remove_owned(destination).map_err(Into::into)
            });
            match rollback {
                Ok(()) => Err(V2Error::new(error.code, format!("{}; restored newly copied destination to absent", error.message), error.recover)),
                Err(restore) => Err(V2Error::eio(format!("{error}; restoration incomplete: {restore}"), "inspect destination and ledger; copied bytes may remain")),
            }
        }
    }
}

/// Copy snapshots use streaming gzip so large binary artifacts never become a
/// Vec proportional to the file size just to enter the ledger.
pub fn put_file_blob(store: &StorePaths, source: &Path, expected: &str) -> Result<(), V2Error> {
    std::fs::create_dir_all(&store.blobs_dir)?;
    let target = store.blobs_dir.join(format!("{expected}.gz"));
    if target.is_file() { return Ok(()); }
    let stage = OwnedStage(target.with_extension(format!("forge-{}.tmp", ticket_counter())));
    let output = std::fs::OpenOptions::new().write(true).create_new(true).open(&stage.0)?;
    let mut encoder = GzEncoder::new(output, Compression::new(6));
    let mut input = std::fs::File::open(source)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 { break; }
        encoder.write_all(&buffer[..count])?; hasher.update(&buffer[..count]);
    }
    if format!("{:x}", hasher.finalize()) != expected {
        return Err(V2Error::erev("copied file changed before snapshot", "inspect destination before retrying"));
    }
    encoder.finish()?.sync_all()?;
    std::fs::rename(&stage.0, &target)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Blobs (gzip content-addressed, legacy format)
// ---------------------------------------------------------------------------

pub fn put_blob(store: &StorePaths, raw: &[u8]) -> Result<String, V2Error> {
    let id = sha256_hex(raw);
    std::fs::create_dir_all(&store.blobs_dir)
        .map_err(|e| V2Error::eio(format!("create blobs dir: {e}"), "check DSH_FORGE_DATA_DIR points at a writable directory"))?;
    let target = store.blobs_dir.join(format!("{id}.gz"));
    if !target.exists() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::new(6));
        encoder
            .write_all(raw)
            .and_then(|_| encoder.finish())
            .map_err(|e| V2Error::eio(format!("gzip blob: {e}"), "retry"))
            .and_then(|compressed| atomic_write(&target, &compressed))?;
    }
    Ok(id)
}

pub fn get_blob(store: &StorePaths, id: &str) -> Option<Vec<u8>> {
    let target = store.blobs_dir.join(format!("{id}.gz"));
    let mut bytes = Vec::new();
    GzDecoder::new(std::fs::File::open(&target).ok()?).read_to_end(&mut bytes).ok()?;
    (sha256_hex(&bytes) == id).then_some(bytes)
}

// ---------------------------------------------------------------------------
// Ledger records (legacy field names, camelCase on the wire)
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LedgerNode {
    pub file: String,
    /// update | create | delete | external
    pub op: String,
    pub before: Option<String>,
    pub after: Option<String>,
    pub bytes: u64,
    pub eol: String,
    pub bom: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LedgerBatch {
    pub t: String,
    pub id: u64,
    pub ts: u64,
    pub kind: String,
    pub reason: String,
    pub actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverted: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction: Option<String>,
    pub nodes: Vec<LedgerNode>,
}

/// Last-known disk hash per file, replayed from the ledger (state.json is a
/// cache the legacy writer refreshed every 128 batches; the ledger is truth).
#[allow(dead_code)] // blob/batch document the state.json cache shape
pub struct FileStateEntry {
    pub hash: String,
    pub blob: String,
    pub batch: u64,
}

pub fn read_ledger(store: &StorePaths) -> Result<Vec<LedgerBatch>, V2Error> {
    let Ok(raw) = std::fs::read_to_string(&store.ledger_file) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (index, line) in raw.lines().enumerate() {
        if line.trim().is_empty() { continue; }
        let batch: LedgerBatch = serde_json::from_str(line).map_err(|e| {
            V2Error::eio(
                format!("corrupt ledger line {}: {e}; history preserved, writing refused", index + 1),
                "repair or move the ledger file away; the sidecar will start a fresh store",
            )
        })?;
        if batch.t != "b" {
            return Err(V2Error::eio(format!("corrupt ledger line {} (unknown record type); history preserved", index + 1), "repair or move the ledger file away"));
        }
        out.push(batch);
    }
    Ok(out)
}

pub fn read_known_state(store: &StorePaths, rel_file: &str) -> Option<FileStateEntry> {
    let batches = read_ledger(store).ok()?;
    let mut files: std::collections::HashMap<String, FileStateEntry> = std::collections::HashMap::new();
    for batch in &batches {
        for node in &batch.nodes {
            if let Some(after) = &node.after {
                files.insert(node.file.clone(), FileStateEntry { hash: after.clone(), blob: after.clone(), batch: batch.id });
            } else if node.op == "delete" {
                files.remove(&node.file);
            }
        }
    }
    files.remove(rel_file)
}

/// Append one batch; ids are sequential and the file line is flushed.
pub fn append_batch(
    store: &StorePaths,
    kind: &str,
    reason: &str,
    actor: &str,
    reverted: Option<u64>,
    nodes: Vec<LedgerNode>,
) -> Result<LedgerBatch, V2Error> {
    let existing = read_ledger(store)?;
    let batch = LedgerBatch {
        t: "b".into(),
        id: existing.last().map(|b| b.id).unwrap_or(0) + 1,
        ts: now_ms(),
        kind: kind.to_string(),
        reason: reason.to_string(),
        actor: actor.to_string(),
        reverted,
        transaction: None,
        nodes,
    };
    let line = serde_json::to_string(&batch).map_err(|e| V2Error::eio(format!("encode batch: {e}"), "retry"))?;
    ensure_workspace_meta(store)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&store.ledger_file)
        .map_err(|e| V2Error::eio(format!("open ledger: {e}"), "check DSH_FORGE_DATA_DIR points at a writable directory"))?;
    let original_len = file.metadata().map_err(|e| V2Error::eio(format!("stat ledger: {e}"), "check the ledger before retrying"))?.len();
    if let Err(error) = file.write_all(line.as_bytes()).and_then(|_| file.write_all(b"\n")).and_then(|_| file.sync_all()) {
        if let Err(restore_error) = file.set_len(original_len).and_then(|_| file.sync_all()) {
            return Err(V2Error::eio(format!("append ledger failed ({error}); ledger restoration failed ({restore_error})"), "inspect the ledger tail before retrying; its state is uncertain"));
        }
        return Err(V2Error::eio(format!("append ledger: {error}; original ledger length restored"), "check disk space and permissions before retrying"));
    }
    Ok(batch)
}

/// Snapshot the current disk content as an `external` batch before an edit
/// whose target differs from the ledger's last-known hash.
pub fn record_external_state(store: &StorePaths, rel_file: &str, raw: &[u8], eol: &str, bom: bool) -> Result<u64, V2Error> {
    let id = put_blob(store, raw)?;
    let batch = append_batch(
        store,
        "external",
        "external modification detected before edit (hash mismatch vs ledger)",
        "system:external",
        None,
        vec![LedgerNode {
            file: rel_file.to_string(),
            op: "external".into(),
            before: None,
            after: Some(id),
            bytes: raw.len() as u64,
            eol: eol.to_string(),
            bom,
        }],
    )?;
    Ok(batch.id)
}

// ---------------------------------------------------------------------------
// History search (src/ledger.ts searchHistory)
// ---------------------------------------------------------------------------

pub struct HistoryFilter<'a> {
    pub path: Option<&'a str>,
    pub keyword: Option<&'a str>,
    pub actor: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub limit: usize,
}

/// Newest-first filtered history over paths + reasons (blobs stay compressed).
pub fn search_history(store: &StorePaths, filter: &HistoryFilter) -> Result<Vec<LedgerBatch>, V2Error> {
    let mut batches = read_ledger(store)?;
    batches.reverse();
    let mut out = Vec::new();
    for batch in batches {
        if let Some(kind) = filter.kind {
            if batch.kind != kind { continue; }
        }
        if let Some(actor) = filter.actor {
            if batch.actor != actor { continue; }
        }
        if let Some(path) = filter.path {
            if !batch.nodes.iter().any(|n| n.file.contains(path)) { continue; }
        }
        if let Some(keyword) = filter.keyword {
            if !batch.reason.to_lowercase().contains(&keyword.to_lowercase()) { continue; }
        }
        out.push(batch);
        if out.len() >= filter.limit { break; }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// EOL / BOM preservation (src/ledger.ts)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextEncoding {
    pub eol: &'static str,
    pub bom: bool,
}

pub fn detect_encoding(raw: &str) -> TextEncoding {
    let bom = raw.starts_with('\u{feff}');
    let body = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let crlf = body.matches("\r\n").count() as i64;
    let lf = body.matches('\n').count() as i64 - crlf;
    let cr = body.matches('\r').count() as i64 - crlf;
    let eol = if crlf > lf && crlf > cr {
        "CRLF"
    } else if cr > lf && cr > crlf {
        "CR"
    } else {
        "LF"
    };
    TextEncoding { eol, bom }
}

pub fn encode_text(normalized: &str, encoding: &TextEncoding) -> String {
    let body = match encoding.eol {
        "CRLF" => normalized.replace('\n', "\r\n"),
        "CR" => normalized.replace('\n', "\r"),
        _ => normalized.to_string(),
    };
    if encoding.bom { format!("\u{feff}{body}") } else { body }
}

/// Binary / UTF-16 content is refused for text editing (legacy parity).
pub fn looks_binary(raw: &str) -> bool {
    raw.starts_with('\u{FFFE}') || raw.chars().take(8192).any(|c| c == '\0')
}

// ---------------------------------------------------------------------------
// Ambiguity tickets (src/tickets.ts), 24 h TTL under <dataDir>/tickets/
// ---------------------------------------------------------------------------

pub const TICKET_TTL_MS: u64 = 24 * 60 * 60 * 1000;

fn tickets_dir() -> PathBuf {
    data_dir().join("tickets")
}

/// Monotonic-ish id material: no external RNG dependency, so nanos + pid +
/// counter feed sha256 instead.
pub fn ticket_counter() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let material = format!("{}-{}-{}-{}", nanos, std::process::id(), n, &nanos as *const _ as usize);
    sha256_hex(material.as_bytes())
}

pub fn create_ticket(payload: &Value) -> Result<String, V2Error> {
    create_ticket_in(&tickets_dir(), payload)
}

pub fn create_ticket_in(dir: &Path, payload: &Value) -> Result<String, V2Error> {
    std::fs::create_dir_all(dir).map_err(|e| V2Error::eio(format!("create tickets dir: {e}"), "check DSH_FORGE_DATA_DIR points at a writable directory"))?;
    let now = now_ms();
    let id = format!("forge_t{}", &ticket_counter()[..32]);
    let ticket = json!({
        "id": id,
        "createdAt": now,
        "expiresAt": now + TICKET_TTL_MS,
        "payload": payload,
    });
    atomic_write(&dir.join(format!("{id}.json")), ticket.to_string().as_bytes())?;
    Ok(id)
}

pub fn load_ticket(id: &str) -> Result<Value, V2Error> {
    load_ticket_in(&tickets_dir(), id)
}

pub fn load_ticket_in(dir: &Path, id: &str) -> Result<Value, V2Error> {
    read_ticket_in(dir, id, true)
}

/// Preview validates expiry without deleting persisted ticket evidence.
pub fn load_ticket_readonly(id: &str) -> Result<Value, V2Error> {
    read_ticket_in(&tickets_dir(), id, false)
}

fn read_ticket_in(dir: &Path, id: &str, prune_expired: bool) -> Result<Value, V2Error> {
    if !id.starts_with("forge_t") || id.len() > 64 || !id[7..].chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(V2Error::eparam(format!("malformed ticket id \"{id}\""), "copy the id from the ticket reply exactly"));
    }
    let file = dir.join(format!("{id}.json"));
    let raw = std::fs::read_to_string(&file)
        .map_err(|_| V2Error::eambig(format!("ticket {id} not found (expired after 24h or already resolved) — re-send the edit"), "re-send the original edit call"))?;
    let ticket: Value = serde_json::from_str(&raw)
        .map_err(|e| V2Error::eambig(format!("ticket {id} is corrupted ({e}) — re-send the edit"), "re-send the original edit call"))?;
    if ticket["expiresAt"].as_u64().map(|exp| now_ms() > exp).unwrap_or(true) {
        if prune_expired { let _ = std::fs::remove_file(&file); }
        return Err(V2Error::eambig(format!("ticket {id} expired — re-send the edit"), "re-send the original edit call"));
    }
    Ok(ticket)
}

pub fn delete_ticket(id: &str) {
    delete_ticket_in(&tickets_dir(), id)
}

pub fn delete_ticket_in(dir: &Path, id: &str) {
    let _ = std::fs::remove_file(dir.join(format!("{id}.json")));
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_store(tag: &str) -> (StorePaths, PathBuf) {
        let root = std::env::temp_dir().join(format!("dsh-ledger-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let base = root.join("data").join("snapshots");
        std::fs::create_dir_all(&base).unwrap();
        let store = store_for_in(&base, &root.to_string_lossy());
        (store, root)
    }

    #[test]
    fn later_cas_failure_restores_prior_changes_without_clobbering_external_bytes() {
        let (_, root) = temp_store("transaction-cas");
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let changes = [
            FileChange { path: a.clone(), before: Some(b"a".to_vec()), after: Some(b"A".to_vec()) },
            FileChange { path: b.clone(), before: Some(b"b".to_vec()), after: Some(b"B".to_vec()) },
        ];
        let error = with_file_transaction(&changes, |transaction| {
            transaction.apply(0)?;
            std::fs::write(&b, b"external").unwrap();
            transaction.apply(1)
        }).unwrap_err();
        assert_eq!(error.code, "EREV");
        assert!(error.message.contains("restored 1"));
        assert_eq!(std::fs::read(&a).unwrap(), b"a");
        assert_eq!(std::fs::read(&b).unwrap(), b"external");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A sharing violation clears once the other handle closes. Access-denied
    /// and privilege-not-held do not: retrying them only blocks the caller.
    #[cfg(windows)]
    #[test]
    fn only_a_sharing_violation_is_retried() {
        let transient = |code: i32| retryable_replace(&std::io::Error::from_raw_os_error(code));
        assert!(transient(32));
        assert!(!transient(5));
        assert!(!transient(1314));
    }

    #[test]
    fn restoration_failure_reports_remaining_changes_without_overwriting_them() {
        let (_, root) = temp_store("transaction-restore");
        let file = root.join("a.txt");
        std::fs::write(&file, b"before").unwrap();
        let changes = [FileChange { path: file.clone(), before: Some(b"before".to_vec()), after: Some(b"after".to_vec()) }];
        let error = with_file_transaction(&changes, |transaction| -> Result<(), V2Error> {
            transaction.apply(0)?;
            std::fs::write(&file, b"external").unwrap();
            Err(V2Error::eio("later failure", "inspect"))
        }).unwrap_err();
        assert!(error.message.contains("restoration incomplete"));
        assert!(!error.message.contains("nothing written"));
        assert_eq!(std::fs::read(&file).unwrap(), b"external");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn metadata_survives_update_and_delete_failure_without_replaying_mtime() {
        let (_, root) = temp_store("metadata-restore");
        let path = root.join("script.txt");
        std::fs::write(&path, b"before").unwrap();
        let old_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::options().write(true).open(&path).unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old_time)).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o751)).unwrap();
        }
        let before_permissions = std::fs::metadata(&path).unwrap().permissions();
        atomic_write(&path, b"after").unwrap();
        assert!(std::fs::metadata(&path).unwrap().modified().unwrap() > old_time);
        #[cfg(unix)]
        { use std::os::unix::fs::PermissionsExt; assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode(), before_permissions.mode()); }
        #[cfg(not(unix))]
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().readonly(), before_permissions.readonly());
        let changes = [FileChange { path: path.clone(), before: Some(b"after".to_vec()), after: None }];
        let error = with_file_transaction(&changes, |transaction| -> Result<(), V2Error> {
            transaction.apply(0)?;
            Err(V2Error::eio("ledger failure", "test"))
        }).unwrap_err();
        assert!(error.message.contains("restored 1"));
        assert_eq!(std::fs::read(&path).unwrap(), b"after");
        #[cfg(unix)]
        { use std::os::unix::fs::PermissionsExt; assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode(), before_permissions.mode()); }
        let mut readonly = std::fs::metadata(&path).unwrap().permissions(); readonly.set_readonly(true);
        std::fs::set_permissions(&path, readonly).unwrap();
        assert!(atomic_write(&path, b"forbidden").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"after");
        metadata::remove_owned(&path).unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn readonly_ticket_loading_does_not_prune_expired_records() {
        let (_, root) = temp_store("ticket-readonly");
        let id = create_ticket_in(&root, &json!({ "test": true })).unwrap();
        let path = root.join(format!("{id}.json"));
        let mut value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        value["expiresAt"] = json!(0);
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        assert!(read_ticket_in(&root, &id, false).is_err());
        assert!(path.exists());
        assert!(load_ticket_in(&root, &id).is_err());
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn workspace_key_matches_the_legacy_shape() {
        let key = workspace_key(r"D:\AI\dsh-plugins\dsh-forge-ng");
        assert_eq!(key.len(), 16);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
        // Same path, different spelling, same key (resolve+lowercase).
        assert_eq!(key, workspace_key(r"d:/AI/dsh-plugins/dsh-forge-ng"));
    }

    #[test]
    fn blob_roundtrip_is_gzip_content_addressed() {
        let (store, root) = temp_store("blob");
        let raw = b"file body\nwith lines\n".repeat(50);
        let id = put_blob(&store, &raw).unwrap();
        assert_eq!(id, sha256_hex(&raw));
        let back = get_blob(&store, &id).unwrap();
        assert_eq!(back, raw.to_vec());
        // A corrupted blob is refused, not served.
        let target = store.blobs_dir.join(format!("{id}.gz"));
        std::fs::write(&target, b"not gzip").unwrap();
        assert!(get_blob(&store, &id).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn batches_append_sequentially_and_replay_state() {
        let (store, root) = temp_store("state");
        let before = put_blob(&store, b"v1").unwrap();
        let after = put_blob(&store, b"v2").unwrap();
        let b1 = append_batch(&store, "edit", "first", "actor", None, vec![LedgerNode {
            file: "src/a.rs".into(), op: "update".into(), before: Some(before), after: Some(after.clone()),
            bytes: 2, eol: "LF".into(), bom: false,
        }]).unwrap();
        assert_eq!(b1.id, 1);
        let b2 = append_batch(&store, "edit", "second", "actor", None, vec![LedgerNode {
            file: "src/a.rs".into(), op: "delete".into(), before: Some(after.clone()), after: None,
            bytes: 0, eol: "LF".into(), bom: false,
        }]).unwrap();
        assert_eq!(b2.id, 2);
        // State replay: after batch 1 the file is known; batch 2 deletes it.
        let known = read_known_state(&store, "src/a.rs");
        assert!(known.is_none(), "batch 2 deleted the file");
        let store2 = store.clone();
        let ledger = read_ledger(&store2).unwrap();
        assert_eq!(ledger.len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn search_history_filters_and_orders_newest_first() {
        let (store, root) = temp_store("history");
        for (reason, file) in [("fix: alpha", "a.rs"), ("fix: beta", "b.rs"), ("chore: alpha", "a.rs")] {
            append_batch(&store, "edit", reason, "actor-a", None, vec![LedgerNode {
                file: file.into(), op: "update".into(), before: None, after: None, bytes: 0, eol: "LF".into(), bom: false,
            }]).unwrap();
        }
        let out = search_history(&store, &HistoryFilter { path: None, keyword: Some("alpha"), actor: None, kind: None, limit: 10 }).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].reason, "chore: alpha", "newest first");
        let out = search_history(&store, &HistoryFilter { path: Some("b.rs"), keyword: None, actor: None, kind: None, limit: 10 }).unwrap();
        assert_eq!(out.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn encoding_detection_and_roundtrip() {
        assert_eq!(detect_encoding("a\r\nb\r\nc").eol, "CRLF");
        assert_eq!(detect_encoding("a\nb\nc").eol, "LF");
        assert_eq!(detect_encoding("a\rb\rc").eol, "CR");
        assert!(detect_encoding("\u{feff}body").bom);
        let enc = TextEncoding { eol: "CRLF", bom: true };
        assert_eq!(encode_text("a\nb", &enc), "\u{feff}a\r\nb");
    }

    #[test]
    fn tickets_roundtrip_and_expire() {
        let (store, root) = temp_store("tickets");
        let dir = root.join("data").join("tickets");
        let payload = json!({ "file": "a.rs", "steps": [], "stepIndex": 0 });
        let id = create_ticket_in(&dir, &payload).unwrap();
        assert!(id.starts_with("forge_t"));
        let loaded = load_ticket_in(&dir, &id).unwrap();
        assert_eq!(loaded["payload"]["file"], json!("a.rs"));
        delete_ticket_in(&dir, &id);
        assert!(load_ticket_in(&dir, &id).is_err());
        assert!(load_ticket_in(&dir, "forge_bogus").is_err());
        let _ = store;
        let _ = std::fs::remove_dir_all(&root);
    }
}
