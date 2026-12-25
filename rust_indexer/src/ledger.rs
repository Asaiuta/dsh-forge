//! Workspace snapshots live under <dataDir>/snapshots/<workspaceKey>.
//! Rust owns ledger.jsonl, the gzip blob store, and the synced transaction
//! journal. The HTTP client can read the ledger but never publishes writes.

use crate::budget::V2Error;
use crate::guard::sha256_hex;
use crate::metadata::{self, PreservedAttributes};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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
pub(crate) fn has_test_data_dir() -> bool { test_data_dir().is_some() }

#[cfg(test)]
fn test_data_dir() -> Option<PathBuf> {
    TEST_DATA_DIR
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

#[cfg(test)]
pub fn use_test_data_dir(path: &Path) {
    *TEST_DATA_DIR
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(path.to_path_buf());
}

/// Same path spelling and case folding as workspaceKey in src/ledger.ts.
pub fn workspace_key(root: &str) -> String {
    sha256_hex(root.replace('/', "\\").to_lowercase().as_bytes())[..16].to_string()
}

#[derive(Clone, Debug)]
pub struct StorePaths {
    /// The workspace root as recorded in workspace.json.
    pub root: String,
    pub dir: PathBuf,
    pub ledger_file: PathBuf,
    pub blobs_dir: PathBuf,
    pub transaction_file: PathBuf,
    transaction_lock: PathBuf,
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
        blobs_dir: dir.join("blobs"),
        transaction_file: dir.join("transaction.json"),
        transaction_lock: dir.join("transaction.lock"),
    }
}

/// `workspace.json` records the human-readable root; write once.
pub fn ensure_workspace_meta(store: &StorePaths) -> Result<(), V2Error> {
    create_store_dir(&store.dir)?;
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

fn sync_parent(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let parent = path.parent().unwrap_or(Path::new("."));
        File::open(parent)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

fn atomic_write_preserved(
    file: &Path,
    bytes: &[u8],
    preserved: Option<&PreservedAttributes>,
) -> Result<(), V2Error> {
    metadata::ensure_writable(file)?;
    let absent = match std::fs::symlink_metadata(file) {
        Ok(_) => false,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => return Err(error.into()),
    };
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            V2Error::eio(
                format!("create parent of {}: {e}", file.display()),
                "check the directory is writable",
            )
        })?;
    }
    let temp = file.with_extension(format!(
        "forge-{}-{}.tmp",
        std::process::id(),
        ticket_counter()
    ));
    let staged = (|| -> Result<(), V2Error> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| {
                V2Error::eio(
                    format!("create {}: {e}", temp.display()),
                    "check the directory is writable",
                )
            })?;
        f.write_all(bytes).map_err(|e| {
            V2Error::eio(
                format!("write {}: {e}", temp.display()),
                "check disk space and permissions",
            )
        })?;
        if let Some(attributes) = preserved {
            attributes.apply_to(&temp)?;
        }
        f.sync_all().map_err(Into::into)
    })();
    if let Err(error) = staged {
        let _ = metadata::remove_owned(&temp);
        return Err(error);
    }
    if absent {
        let result = metadata::publish_no_replace(&temp, file).and_then(|()| {
            crate::source_index::invalidate(file);
            sync_parent(file).map_err(|error| {
                V2Error::eio(
                    format!("flush parent directory for {}: {error}", file.display()),
                    "inspect the published file before retrying",
                )
            })
        });
        if result.is_err() {
            let _ = metadata::remove_owned(&temp);
        }
        return result;
    }
    // Windows may briefly deny replacement while another handle is closing;
    // retry only that transient code, with a short bounded total delay.
    for attempt in 0..4u32 {
        match std::fs::rename(&temp, file) {
            Ok(()) => {
                crate::source_index::invalidate(file);
                return sync_parent(file).map_err(|error| {
                    V2Error::eio(
                        format!("flush parent directory for {}: {error}", file.display()),
                        "inspect the replaced file before retrying",
                    )
                });
            }
            Err(e) => {
                if !retryable_replace(&e) || attempt == 3 {
                    let _ = metadata::remove_owned(&temp);
                    return Err(V2Error::eio(
                        format!("replace {}: {e}", file.display()),
                        "close any program holding the file, then retry",
                    ));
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
pub fn reject_duplicate_paths<'a>(
    paths: impl IntoIterator<Item = &'a Path>,
) -> Result<(), V2Error> {
    let mut seen = std::collections::HashSet::new();
    for path in paths {
        let absolute = std::path::absolute(path)?;
        let mut normalized = PathBuf::new();
        for component in absolute.components() {
            match component {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    normalized.pop();
                }
                other => normalized.push(other.as_os_str()),
            }
        }
        let canonical = std::fs::canonicalize(&normalized).unwrap_or_else(|_| {
            normalized
                .parent()
                .and_then(|parent| std::fs::canonicalize(parent).ok())
                .and_then(|parent| normalized.file_name().map(|name| parent.join(name)))
                .unwrap_or(normalized)
        });
        let key = if cfg!(windows) {
            canonical.to_string_lossy().to_lowercase()
        } else {
            canonical.to_string_lossy().into_owned()
        };
        if !seen.insert(key) {
            return Err(V2Error::eparam(
                format!("duplicate transaction target: {}", path.display()),
                "combine changes for the same file into one steps entry",
            ));
        }
    }
    Ok(())
}

pub fn read_optional_file(path: &Path) -> Result<Option<Vec<u8>>, V2Error> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(V2Error::eio(
            format!("read {}: {error}", path.display()),
            "inspect the target before retrying",
        )),
    }
}

fn check_file_state(path: &Path, expected: &Option<Vec<u8>>) -> Result<(), V2Error> {
    if read_optional_file(path)? != *expected {
        return Err(V2Error::erev(
            format!("file changed while planning: {}", path.display()),
            "re-read the file and redo the operation",
        ));
    }
    Ok(())
}

fn set_file_state(path: &Path, bytes: &Option<Vec<u8>>) -> Result<(), V2Error> {
    match bytes {
        Some(bytes) => atomic_write(path, bytes),
        None => match std::fs::remove_file(path) {
            Ok(()) => {
                crate::source_index::invalidate(path);
                sync_parent(path).map_err(|error| {
                    V2Error::eio(
                        format!(
                            "flush parent directory after removing {}: {error}",
                            path.display()
                        ),
                        "inspect the target before retrying",
                    )
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                crate::source_index::invalidate(path);
                Ok(())
            }
            Err(error) => Err(V2Error::eio(
                format!("remove {}: {error}", path.display()),
                "inspect the file before retrying",
            )),
        },
    }
}

pub struct FileTransaction<'a> {
    changes: &'a [FileChange],
    owned_created: Vec<(PathBuf, metadata::FileIdentity)>,
}

impl FileTransaction<'_> {
    /// Recheck at each mutation fence; the WAL restores earlier targets on failure.
    pub fn apply(&mut self, index: usize) -> Result<(), V2Error> {
        let change = &self.changes[index];
        check_file_state(&change.path, &change.before)?;
        metadata::ensure_writable(&change.path)?;
        set_file_state(&change.path, &change.after)?;
        if change.before.is_none() && change.after.is_some() {
            self.owned_created
                .push((change.path.clone(), metadata::file_identity(&change.path)?));
        }
        Ok(())
    }

    /// Preserve the existing rename semantics for fileops move.
    pub fn rename(&mut self, source: usize, destination: usize) -> Result<(), V2Error> {
        let src = &self.changes[source];
        let dst = &self.changes[destination];
        check_file_state(&src.path, &src.before)?;
        check_file_state(&dst.path, &dst.before)?;
        metadata::ensure_writable(&src.path)?;
        std::fs::rename(&src.path, &dst.path).map_err(|error| {
            V2Error::eio(
                format!(
                    "move {} -> {}: {error}",
                    src.path.display(),
                    dst.path.display()
                ),
                "check both paths and volumes before retrying",
            )
        })?;
        crate::source_index::invalidate(&src.path);
        crate::source_index::invalidate(&dst.path);
        if dst.before.is_none() && dst.after.is_some() {
            self.owned_created
                .push((dst.path.clone(), metadata::file_identity(&dst.path)?));
        }
        sync_parent(&src.path).map_err(|error| {
            V2Error::eio(
                format!(
                    "flush parent directory after moving {}: {error}",
                    src.path.display()
                ),
                "inspect both paths before retrying",
            )
        })?;
        if src.path.parent() != dst.path.parent() {
            sync_parent(&dst.path).map_err(|error| {
                V2Error::eio(
                    format!(
                        "flush destination directory after moving {}: {error}",
                        dst.path.display()
                    ),
                    "inspect both paths before retrying",
                )
            })?;
        }
        Ok(())
    }
}

fn store_error(action: &str, path: &Path, error: std::io::Error) -> V2Error {
    use std::io::ErrorKind;
    let message = format!("{action} {}: {error}", path.display());
    if cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33)) {
        return V2Error::new("ELOCKBUSY", message, "retry after the other handle closes; do not delete the lock");
    }
    if matches!(error.kind(), ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
        | ErrorKind::IsADirectory | ErrorKind::NotADirectory | ErrorKind::AlreadyExists)
    {
        return V2Error::new(
            "ESTOREACCESS",
            message,
            "check the sidecar's access to the Forge store, not just workspace access; use one writable DSH_FORGE_DATA_DIR for all instances, preserve history and pending journals, then restart",
        );
    }
    V2Error::eio(message, "check the Forge store path, disk space and filesystem support")
}

fn create_store_dir(path: &Path) -> Result<(), V2Error> {
    std::fs::create_dir_all(path).map_err(|e| store_error("create store directory", path, e))
}

fn open_writer(store: &StorePaths, create: bool) -> std::io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .open(&store.transaction_lock)
}

/// Test the sidecar's own access before planning a commit. A new store must
/// remain absent on failed plans. Publication still opens and locks afresh.
pub(crate) fn preflight_edit(store: &StorePaths) -> Result<(), V2Error> {
    match open_writer(store, false) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(store_error("open transaction lock for writing", &store.transaction_lock, e)),
    }
}

/// Only writers and recovery take this lock. Close releases it even on crash.
/// Never wait indefinitely in the single-threaded RPC loop.
pub(crate) fn lock_writer(store: &StorePaths) -> Result<File, V2Error> {
    create_store_dir(&store.dir)?;
    let file = open_writer(store, true)
        .map_err(|e| store_error("open transaction lock for writing", &store.transaction_lock, e))?;
    acquire_writer(file, &store.transaction_lock, Duration::from_secs(10))
}

fn acquire_writer(file: File, path: &Path, timeout: Duration) -> Result<File, V2Error> {
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::Error(error)) => return Err(store_error("acquire transaction lock", path, error)),
            Err(std::fs::TryLockError::WouldBlock) => {
                if started.elapsed() >= timeout {
                    return Err(V2Error::new(
                        "ELOCKBUSY",
                        format!("workspace transaction still busy after {timeout:?}: {}", path.display()),
                        "retry after the current writer or recovery finishes; do not delete the lock",
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn write_transaction_journal(
    store: &StorePaths,
    writer: &File,
    transaction: &str,
    nodes: Vec<TransactionJournalNode>,
) -> Result<(), V2Error> {
    if nodes.is_empty() {
        return Err(V2Error::eparam(
            "file transaction has no targets",
            "select at least one file",
        ));
    }
    reject_duplicate_paths(nodes.iter().map(|node| node.file.as_path()))?;
    // A readable ledger may still deny append. Probe under the writer lock,
    // before any journal, generation advance or workspace publication.
    if let Err(e) = File::options().append(true).open(&store.ledger_file) {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(store_error("open ledger for append", &store.ledger_file, e));
        }
    }
    let journal = TransactionJournal {
        version: 1,
        transaction: transaction.to_string(),
        nodes,
    };
    let encoded = serde_json::to_vec(&journal).map_err(|error| {
        V2Error::eio(
            format!("encode transaction journal: {error}"),
            "inspect the workspace store",
        )
    })?;
    atomic_write(&store.transaction_file, &encoded)?;
    // One byte per publication attempt gives lock-free readers a monotonic
    // generation even if all writes are rolled back and the ledger is unchanged.
    // Advance it with the journal visible, before touching the first target.
    let generation = writer.metadata()?.len();
    writer.set_len(generation + 1).and_then(|()| writer.sync_data())
        .map_err(|e| store_error("advance transaction generation", &store.transaction_lock, e))?;
    Ok(())
}

fn transaction_nodes(
    store: &StorePaths,
    changes: &[FileChange],
) -> Result<Vec<TransactionJournalNode>, V2Error> {
    changes
        .iter()
        .map(|change| {
            Ok(TransactionJournalNode {
                file: change.path.clone(),
                before: change
                    .before
                    .as_ref()
                    .map(|bytes| put_blob(store, bytes))
                    .transpose()?,
                after: change
                    .after
                    .as_ref()
                    .map(|bytes| put_blob(store, bytes))
                    .transpose()?,
            })
        })
        .collect()
}

fn clear_transaction_journal(store: &StorePaths) -> Result<(), V2Error> {
    match std::fs::remove_file(&store.transaction_file) {
        Ok(()) => sync_parent(&store.transaction_file).map_err(|error| {
            V2Error::eio(
                format!("flush transaction journal removal: {error}"),
                "the commit is durable; retry a later write to finish cleanup",
            )
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(V2Error::eio(
            format!("remove completed transaction journal: {error}"),
            "the commit is durable; retry a later write to finish cleanup",
        )),
    }
}

/// Write-ahead transaction for file bytes and one ledger batch. A transaction
/// is committed when its ID appears in the synced ledger, otherwise the next
/// Forge operation restores `before`.
pub fn with_file_transaction<T>(
    store: &StorePaths,
    changes: &[FileChange],
    kind: &str,
    reason: &str,
    actor: &str,
    reverted: Option<u64>,
    dsh: Option<&DshLedgerOrigin>,
    operation: impl FnOnce(&mut FileTransaction<'_>) -> Result<(T, Vec<LedgerNode>), V2Error>,
) -> Result<(LedgerBatch, T), V2Error> {
    let writer = lock_writer(store)?;
    recover_store_pending(store)?;
    commit_locked(store, &writer, changes, kind, reason, actor, reverted, dsh, operation)
}

/// Rollback must reselect the batch and verify the preview while holding the
/// same writer lock as publication. It cannot recover unrelated paths here.
pub(crate) fn rollback_writer(store: &StorePaths) -> Result<File, V2Error> {
    let writer = lock_writer(store)?;
    if store.transaction_file.try_exists()? {
        return Err(V2Error::eio("a Forge transaction is pending", "run guarded recovery before rollback"));
    }
    Ok(writer)
}

pub(crate) fn commit_locked<T>(
    store: &StorePaths,
    writer: &File,
    changes: &[FileChange],
    kind: &str,
    reason: &str,
    actor: &str,
    reverted: Option<u64>,
    dsh: Option<&DshLedgerOrigin>,
    operation: impl FnOnce(&mut FileTransaction<'_>) -> Result<(T, Vec<LedgerNode>), V2Error>,
) -> Result<(LedgerBatch, T), V2Error> {
    let ledger_tail = scan_ledger_tail(store).map_err(|error| {
        V2Error::eio(
            format!("ledger unavailable before publication: {}", error.message),
            error.recover,
        )
    })?;
    reject_duplicate_paths(changes.iter().map(|change| change.path.as_path()))?;
    for change in changes {
        check_file_state(&change.path, &change.before)?;
    }
    let transaction_id = format!("{}-{}", std::process::id(), ticket_counter());
    write_transaction_journal(
        store,
        writer,
        &transaction_id,
        transaction_nodes(store, changes)?,
    )?;
    let mut transaction = FileTransaction {
        changes,
        owned_created: Vec::new(),
    };
    match operation(&mut transaction) {
        Ok((value, nodes)) => {
            let batch = match append_batch_record(
                store,
                kind,
                reason,
                actor,
                reverted,
                dsh,
                Some(&transaction_id),
                Some(ledger_tail),
                nodes,
            ) {
                Ok(batch) => batch,
                Err(error) => {
                    match recover_store_with_owned(store, &transaction.owned_created) {
                        Ok(restored) => {
                            let effect = if restored.is_empty() {
                                "no target changes committed".to_string()
                            } else {
                                format!("restored {} target(s)", restored.len())
                            };
                            return Err(V2Error::new(error.code, format!("{}; {effect}", error.message), error.recover));
                        }
                        Err(recovery) => return Err(V2Error::eio(
                            format!("commit failed: {}; recovery pending: {}", error.message, recovery.message),
                            "preserve the transaction journal; retry guarded recovery after inspecting all target files",
                        )),
                    }
                }
            };
            // Once the ledger contains the transaction ID, a retained journal
            // means committed recovery. Cleanup can safely happen on next access.
            let _ = clear_transaction_journal(store);
            let written: Vec<PathBuf> = changes.iter().map(|c| c.path.clone()).collect();
            crate::workspace_index::mark_dirty(&store.root, &written);
            Ok((batch, value))
        }
        Err(error) => {
            match recover_store_with_owned(store, &transaction.owned_created) {
                Ok(restored) => {
                    let effect = if restored.is_empty() { "no target changes committed".to_string() }
                        else { format!("restored {} target(s)", restored.len()) };
                    Err(V2Error::new(error.code, format!("{}; {effect}", error.message), error.recover))
                }
                Err(recovery) => Err(V2Error::eio(format!("{}; recovery pending: {}", error.message, recovery.message),
                    "preserve the transaction journal; inspect all listed targets before retrying guarded recovery")),
            }
        },
    }
}

// ---------------------------------------------------------------------------
// Streaming copy publication
// ---------------------------------------------------------------------------

struct OwnedStage(PathBuf);
impl Drop for OwnedStage {
    fn drop(&mut self) {
        let _ = metadata::remove_owned(&self.0);
    }
}

fn same_stamp(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    let same = a.len() == b.len()
        && a.modified().ok() == b.modified().ok()
        && a.created().ok() == b.created().ok();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        same && a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        same
    }
}

/// Hash original bytes with a fixed buffer and reject an ordinary concurrent write.
pub fn file_digest(path: &Path) -> Result<(String, u64, std::fs::Metadata), V2Error> {
    let mut input = std::fs::File::open(path)?;
    let before = input.metadata()?;
    if !before.is_file() {
        return Err(V2Error::eparam(
            "expected a regular file",
            "choose one file, not a directory",
        ));
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut bytes = 0u64;
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        bytes += count as u64;
    }
    if bytes != before.len()
        || !same_stamp(&before, &input.metadata()?)
        || !same_stamp(&before, &std::fs::metadata(path)?)
    {
        return Err(V2Error::erev(
            format!("file changed while hashing {}", path.display()),
            "retry against a stable file",
        ));
    }
    Ok((format!("{:x}", hasher.finalize()), bytes, before))
}

/// Stream a source into a private sibling, publish no-clobber, then append the
/// caller's ledger record. Failed bookkeeping removes only our unchanged copy.
pub fn copy_file_recorded<T>(
    store: &StorePaths,
    source: &Path,
    destination: &Path,
    expected: &str,
    commit: impl FnOnce(&str, u64, &str) -> Result<T, V2Error>,
) -> Result<T, V2Error> {
    let writer = lock_writer(store)?;
    recover_store_pending(store)?;
    let preserved = PreservedAttributes::capture(source)?;
    let mut input = std::fs::File::open(source)?;
    let before = input.metadata()?;
    if !before.is_file() {
        return Err(V2Error::eparam(
            "copy needs a regular file",
            "directories are not copied recursively",
        ));
    }
    let stage =
        OwnedStage(destination.with_extension(format!("forge-copy-{}.tmp", ticket_counter())));
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stage.0)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut bytes = 0u64;
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        output.write_all(&buffer[..count])?;
        hasher.update(&buffer[..count]);
        bytes += count as u64;
    }
    let revision = format!("{:x}", hasher.finalize());
    if revision != expected.to_lowercase()
        || bytes != before.len()
        || !same_stamp(&before, &input.metadata()?)
    {
        return Err(V2Error::erev(
            "copy source changed or its revision does not match",
            "stat the source and retry with its current revision",
        ));
    }
    preserved.apply_to(&stage.0)?;
    output.sync_all()?;
    drop(output);
    let (current, _, _) = file_digest(source)?;
    if current != revision {
        return Err(V2Error::erev(
            "copy source changed before publication",
            "stat the source and retry with its current revision",
        ));
    }
    put_file_blob(store, &stage.0, &revision)?;
    let transaction_id = format!("{}-{}", std::process::id(), ticket_counter());
    write_transaction_journal(
        store,
        &writer,
        &transaction_id,
        vec![TransactionJournalNode {
            file: destination.to_path_buf(),
            before: None,
            after: Some(revision.clone()),
        }],
    )?;
    if let Err(error) = metadata::publish_no_replace(&stage.0, destination) {
        let _ = clear_transaction_journal(store);
        return Err(error);
    }
    crate::source_index::invalidate(destination);
    crate::workspace_index::mark_dirty(&store.root, &[destination.to_path_buf()]);
    let published = metadata::file_identity(destination)?;
    match commit(&revision, bytes, &transaction_id) {
        Ok(value) => {
            let _ = clear_transaction_journal(store);
            Ok(value)
        }
        Err(error) => {
            let still_ours = metadata::file_identity(destination)
                .is_ok_and(|current| published == current)
                && file_digest(destination).is_ok_and(|(current, _, _)| current == revision);
            let removed = still_ours && metadata::remove_owned(destination).is_ok();
            if removed {
                crate::source_index::invalidate(destination);
    crate::workspace_index::mark_dirty(&store.root, &[destination.to_path_buf()]);
            }
            if removed && sync_parent(destination).is_ok() {
                let _ = clear_transaction_journal(store);
                return Err(V2Error::new(
                    error.code,
                    format!(
                        "{}; restored newly copied destination to absent",
                        error.message
                    ),
                    error.recover,
                ));
            }
            match recover_store_pending(store) {
                Ok(restored) => {
                    let effect = if restored.is_empty() {
                        "no destination change committed"
                    } else {
                        "restored newly copied destination to absent"
                    };
                    Err(V2Error::new(error.code, format!("{}; {effect}", error.message), error.recover))
                }
                Err(recovery) => Err(V2Error::eio(
                    format!("{}; recovery pending: {}", error.message, recovery.message),
                    "preserve the transaction journal and inspect the destination before retrying guarded recovery",
                )),
            }
        }
    }
}

/// Copy snapshots use streaming gzip so large binary artifacts never become a
/// Vec proportional to the file size just to enter the ledger.
pub fn put_file_blob(store: &StorePaths, source: &Path, expected: &str) -> Result<(), V2Error> {
    create_store_dir(&store.blobs_dir)?;
    let target = store.blobs_dir.join(format!("{expected}.gz"));
    if target.is_file() {
        return Ok(());
    }
    let stage = OwnedStage(target.with_extension(format!("forge-{}.tmp", ticket_counter())));
    let output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stage.0)?;
    let mut encoder = GzEncoder::new(output, Compression::new(6));
    let mut input = std::fs::File::open(source)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        encoder.write_all(&buffer[..count])?;
        hasher.update(&buffer[..count]);
    }
    if format!("{:x}", hasher.finalize()) != expected {
        return Err(V2Error::erev(
            "copied file changed before snapshot",
            "inspect destination before retrying",
        ));
    }
    encoder.finish()?.sync_all()?;
    std::fs::rename(&stage.0, &target)?;
    sync_parent(&target)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Content-addressed gzip snapshots
// ---------------------------------------------------------------------------

pub fn put_blob(store: &StorePaths, raw: &[u8]) -> Result<String, V2Error> {
    let id = sha256_hex(raw);
    create_store_dir(&store.blobs_dir)?;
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
    get_blob_limited(store,id,u64::MAX).ok()
}

pub fn get_blob_limited(store: &StorePaths, id: &str, limit: u64) -> Result<Vec<u8>, &'static str> {
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) { return Err("invalidBlobId"); }
    let target = store.blobs_dir.join(format!("{id}.gz"));
    let mut bytes = Vec::new();
    GzDecoder::new(std::fs::File::open(&target).map_err(|_|"missingBlob")?)
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_|"corruptBlob")?;
    if bytes.len() as u64 > limit { return Err("oversizedBlob"); }
    if sha256_hex(&bytes) != id { return Err("corruptBlob"); }
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Ledger records (camelCase on the wire)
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

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TransactionJournal {
    version: u32,
    transaction: String,
    nodes: Vec<TransactionJournalNode>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TransactionJournalNode {
    file: PathBuf,
    before: Option<String>,
    after: Option<String>,
}

fn valid_blob_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn read_transaction_journal(store: &StorePaths) -> Result<Option<TransactionJournal>, V2Error> {
    if !store.transaction_file.exists() {
        return Ok(None);
    }
    if std::fs::symlink_metadata(&store.transaction_file)
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return Err(V2Error::eio(
            "transaction journal is a symbolic link",
            "preserve the journal and inspect the workspace store",
        ));
    }
    let raw = std::fs::read(&store.transaction_file).map_err(|error| {
        V2Error::eio(
            format!("read transaction journal: {error}"),
            "preserve the journal and inspect the workspace store",
        )
    })?;
    let journal: TransactionJournal = serde_json::from_slice(&raw).map_err(|error| {
        V2Error::eio(
            format!("invalid transaction journal: {error}"),
            "preserve the journal and inspect every listed target before retrying",
        )
    })?;
    if journal.version != 1
        || journal.transaction.is_empty()
        || journal.transaction.len() > 128
        || journal.nodes.is_empty()
        || journal.nodes.iter().any(|node| {
            !node.file.is_absolute()
                || node
                    .before
                    .as_deref()
                    .is_some_and(|hash| !valid_blob_id(hash))
                || node
                    .after
                    .as_deref()
                    .is_some_and(|hash| !valid_blob_id(hash))
        })
    {
        return Err(V2Error::eio(
            "invalid transaction journal identity",
            "preserve the journal and inspect every listed target before retrying",
        ));
    }
    reject_duplicate_paths(journal.nodes.iter().map(|node| node.file.as_path()))?;
    Ok(Some(journal))
}

/// Return pending target paths without performing recovery or file writes.
pub fn recovery_targets(store: &StorePaths) -> Result<Vec<PathBuf>, V2Error> {
    if !store.transaction_file.try_exists()
        .map_err(|e| store_error("inspect transaction journal", &store.transaction_file, e))? {
        return Ok(Vec::new());
    }
    // A live writer removes its journal before releasing the handle. Recheck
    // under the lock so the host only authorizes genuinely pending targets.
    let _writer = lock_writer(store)?;
    Ok(read_transaction_journal(store)?
        .map(|journal| journal.nodes.into_iter().map(|node| node.file).collect())
        .unwrap_or_default())
}

fn recover_store_pending(store: &StorePaths) -> Result<Vec<PathBuf>, V2Error> {
    recover_store_with_owned(store, &[])
}

fn recover_store_with_owned(
    store: &StorePaths,
    owned_created: &[(PathBuf, metadata::FileIdentity)],
) -> Result<Vec<PathBuf>, V2Error> {
    let Some(journal) = read_transaction_journal(store)? else {
        return Ok(Vec::new());
    };
    let committed = read_ledger(store)?
        .iter()
        .any(|batch| batch.transaction.as_deref() == Some(&journal.transaction));
    let mut restored = Vec::new();
    for node in &journal.nodes {
        let metadata = std::fs::symlink_metadata(&node.file);
        if metadata
            .as_ref()
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            return Err(V2Error::erev(format!("transaction recovery refuses symbolic link target: {}", node.file.display()),
                "remove no files; inspect the journal target and restore its original file identity"));
        }
        let current = match std::fs::read(&node.file) {
            Ok(bytes) => Some(sha256_hex(&bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(V2Error::eio(
                    format!("read recovery target {}: {error}", node.file.display()),
                    "keep the journal and retry after the target is accessible",
                ))
            }
        };
        let desired = if committed { &node.after } else { &node.before };
        if &current == desired {
            continue;
        }
        if !committed && node.before.is_none() && current == node.after {
            let current_identity = metadata::file_identity(&node.file).ok();
            let owned = current_identity.is_some_and(|current_identity| {
                owned_created.iter().any(|(path, expected)| {
                    recovery_path_key(path) == recovery_path_key(&node.file)
                        && expected == &current_identity
                })
            });
            if !owned {
                return Err(V2Error::erev(format!("transaction recovery cannot distinguish its new file from a competing file: {}; journal retained", node.file.display()),
                    "inspect the destination; remove it only if it is the interrupted Forge write, then retry guarded recovery"));
            }
        }
        if current != node.before && current != node.after {
            return Err(V2Error::erev(format!("transaction recovery blocked by external modification: {}; journal retained", node.file.display()),
                "inspect the current file and both snapshot hashes; do not overwrite the external change"));
        }
        let bytes = match desired {
            Some(hash) => {
                let bytes = get_blob(store, hash).ok_or_else(|| {
                    V2Error::eio(
                        format!("transaction snapshot missing or corrupt: {hash}"),
                        "keep the journal and restore the missing content-addressed snapshot",
                    )
                })?;
                if sha256_hex(&bytes) != *hash {
                    return Err(V2Error::eio(
                        format!("transaction snapshot identity mismatch: {hash}"),
                        "preserve the journal and inspect the blob store",
                    ));
                }
                Some(bytes)
            }
            None => None,
        };
        if std::fs::symlink_metadata(&node.file)
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            return Err(V2Error::erev(
                format!(
                    "transaction recovery target changed identity: {}",
                    node.file.display()
                ),
                "inspect the path before retrying recovery",
            ));
        }
        match &bytes {
            Some(bytes) => atomic_write(&node.file, bytes)?,
            None => match if !committed && node.before.is_none() {
                metadata::remove_owned(&node.file)
            } else {
                std::fs::remove_file(&node.file)
            } {
                Ok(()) => {
                    crate::source_index::invalidate(&node.file);
                    sync_parent(&node.file).map_err(|error| {
                        V2Error::eio(
                            format!("flush recovered deletion: {error}"),
                            "inspect the target and retry recovery",
                        )
                    })?
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    crate::source_index::invalidate(&node.file);
                }
                Err(error) => {
                    return Err(V2Error::eio(
                        format!("remove recovery target {}: {error}", node.file.display()),
                        "keep the journal and retry after the target is writable",
                    ))
                }
            },
        }
        restored.push(node.file.clone());
    }
    if !restored.is_empty() {
        crate::workspace_index::mark_dirty(&store.root, &restored);
    }
    std::fs::remove_file(&store.transaction_file).map_err(|error| {
        V2Error::eio(
            format!("remove completed transaction journal: {error}"),
            "the file state is recovered; retry a later write to finish journal cleanup",
        )
    })?;
    sync_parent(&store.transaction_file).map_err(|error| {
        V2Error::eio(
            format!("flush transaction journal removal: {error}"),
            "retry recovery cleanup",
        )
    })?;
    Ok(restored)
}

/// Resolve a prior interrupted commit before the next local operation.
#[cfg(test)]
pub fn recover_store(store: &StorePaths) -> Result<Vec<PathBuf>, V2Error> {
    let _writer = lock_writer(store)?;
    recover_store_pending(store)
}

pub fn recover_store_report(store: &StorePaths) -> Result<(Vec<PathBuf>, Vec<PathBuf>), V2Error> {
    recover_store_report_inner(store, None)
}

/// Recover only the journal whose targets were returned to the host for DSH
/// authorization. A changed journal must be re-authorized before its paths are
/// touched.
pub fn recover_store_report_checked(
    store: &StorePaths,
    expected: &[PathBuf],
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), V2Error> {
    recover_store_report_inner(store, Some(expected))
}

fn recover_store_report_inner(
    store: &StorePaths,
    expected: Option<&[PathBuf]>,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), V2Error> {
    let _writer = lock_writer(store)?;
    let targets = read_transaction_journal(store)?
        .map(|journal| {
            journal
                .nodes
                .into_iter()
                .map(|node| node.file)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if let Some(expected) = expected {
        let mut actual_keys: Vec<String> =
            targets.iter().map(|path| recovery_path_key(path)).collect();
        let mut expected_keys: Vec<String> = expected
            .iter()
            .map(|path| recovery_path_key(path))
            .collect();
        actual_keys.sort();
        expected_keys.sort();
        if actual_keys != expected_keys {
            return Err(V2Error::erev(
                "pending transaction targets changed after DSH authorization",
                "refresh recoveryTargets and authorize every reported target before retrying recovery",
            ));
        }
    }
    let restored = recover_store_pending(store)?;
    Ok((targets, restored))
}

fn recovery_path_key(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let key = normalized.to_string_lossy().into_owned();
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key
    }
}

fn publication_generation(store: &StorePaths) -> Result<u64, V2Error> {
    match std::fs::metadata(&store.transaction_lock) {
        Ok(meta) => Ok(meta.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(store_error("inspect transaction generation", &store.transaction_lock, error)),
    }
}

/// Check the generation outside both journal checks to detect a complete
/// publish/cleanup cycle during the read. Normal reads never acquire a lock.
pub fn with_consistent_read<T>(
    store: &StorePaths,
    operation: impl FnOnce() -> Result<T, V2Error>,
) -> Result<T, V2Error> {
    let generation = publication_generation(store)?;
    if store.transaction_file.try_exists()? {
        return Err(V2Error::eio(
            "a Forge transaction is pending",
            "retry after the write finishes or run forge_ops recover() for an interrupted write",
        ));
    }
    let result = operation()?;
    if store.transaction_file.try_exists()? || publication_generation(store)? != generation {
        return Err(V2Error::erev(
            "workspace changed during the read",
            "retry the read against the new file versions",
        ));
    }
    Ok(result)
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dsh: Option<DshLedgerOrigin>,
    pub nodes: Vec<LedgerNode>,
}

/// DSH runtime identity captured when a Forge write is committed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DshLedgerOrigin {
    pub session_id: String,
    pub agent_id: String,
    pub agent_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_agent_name: Option<String>,
    /// Team identity is the root Agent's Session ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<DshTeamTask>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DshTeamTask {
    pub id: String,
    pub revision: u64,
    pub subject: String,
    pub owner_id: String,
}

/// Parse the DSH attribution supplied by the TypeScript host boundary.
pub fn parse_dsh_origin(value: Option<&Value>) -> Result<Option<DshLedgerOrigin>, V2Error> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let origin: DshLedgerOrigin = serde_json::from_value(value.clone()).map_err(|error| {
        V2Error::eparam(
            format!("invalid DSH ledger attribution: {error}"),
            "retry the write from the active DSH Agent",
        )
    })?;
    if origin.session_id.trim().is_empty()
        || origin.agent_id.trim().is_empty()
        || origin.agent_name.trim().is_empty()
        || origin
            .root_session_id
            .as_ref()
            .is_some_and(|id| id.trim().is_empty())
    {
        return Err(V2Error::eparam(
            "DSH ledger attribution has an empty identity",
            "retry the write from the active DSH Agent",
        ));
    }
    if origin
        .team_id
        .as_ref()
        .is_some_and(|id| id.trim().is_empty())
    {
        return Err(V2Error::eparam(
            "DSH Team ID is empty",
            "retry the write from the active DSH Agent",
        ));
    }
    if let Some(task) = &origin.task {
        if task.id.trim().is_empty()
            || task.revision == 0
            || task.subject.trim().is_empty()
            || task.owner_id.trim().is_empty()
            || task.owner_id != origin.agent_id
            || origin.team_id.is_none()
        {
            return Err(V2Error::eparam(
                "DSH Team task attribution does not match the active Agent",
                "select an in-progress Team task owned by this Agent",
            ));
        }
    }
    Ok(Some(origin))
}

pub fn read_ledger(store: &StorePaths) -> Result<Vec<LedgerBatch>, V2Error> {
    let mut out = Vec::new();
    visit_batches(store,|batch|out.push(batch))?;
    Ok(out)
}

/// Read sequentially so bounded consumers can discard unrelated sessions
/// without retaining the ledger or its raw JSON in memory.
fn visit_batches_with_len(
    store: &StorePaths,
    mut visit: impl FnMut(LedgerBatch),
) -> Result<u64, V2Error> {
    use std::io::{BufRead,BufReader};
    let file = match File::open(&store.ledger_file) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(V2Error::eio(format!("cannot read ledger: {error}"), "restore readable ledger access before retrying")),
    };
    let len = file.metadata()?.len();
    for (index,line) in BufReader::new(file).lines().enumerate() {
        let line=line?;
        if line.trim().is_empty() {
            continue;
        }
        let batch: LedgerBatch = serde_json::from_str(&line).map_err(|e| {
            V2Error::eio(
                format!(
                    "corrupt ledger line {}: {e}; history preserved, writing refused",
                    index + 1
                ),
                "repair or move the ledger file away; the sidecar will start a fresh store",
            )
        })?;
        if batch.t != "b" {
            return Err(V2Error::eio(
                format!(
                    "corrupt ledger line {} (unknown record type); history preserved",
                    index + 1
                ),
                "repair or move the ledger file away",
            ));
        }
        visit(batch);
    }
    Ok(len)
}

pub fn visit_batches(store: &StorePaths, visit: impl FnMut(LedgerBatch)) -> Result<(), V2Error> {
    visit_batches_with_len(store, visit).map(|_| ())
}

fn scan_ledger_tail(store: &StorePaths) -> Result<(u64, u64), V2Error> {
    let mut last_id = 0u64;
    let len = visit_batches_with_len(store, |batch| {
        last_id = batch.id;
    })?;
    Ok((len, last_id))
}

fn current_ledger_len(store: &StorePaths) -> Result<u64, V2Error> {
    match std::fs::metadata(&store.ledger_file) {
        Ok(meta) => Ok(meta.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(V2Error::eio(
            format!("stat ledger: {error}"),
            "check the ledger before retrying",
        )),
    }
}

/// The last recorded hash of this file. An absent snapshot means deletion.
pub fn read_known_hash(store: &StorePaths, rel_file: &str) -> Result<Option<String>, V2Error> {
    let mut hash = None;
    visit_batches(store, |batch| {
        for node in batch.nodes {
            if node.file == rel_file {
                hash = node.after;
            }
        }
    })?;
    Ok(hash)
}

/// Append one batch; ids are sequential and the file line is flushed.
pub fn append_batch(
    store: &StorePaths,
    kind: &str,
    reason: &str,
    actor: &str,
    reverted: Option<u64>,
    dsh: Option<&DshLedgerOrigin>,
    nodes: Vec<LedgerNode>,
) -> Result<LedgerBatch, V2Error> {
    append_batch_record(store, kind, reason, actor, reverted, dsh, None, None, nodes)
}

pub fn append_transaction_batch(
    store: &StorePaths,
    kind: &str,
    reason: &str,
    actor: &str,
    reverted: Option<u64>,
    dsh: Option<&DshLedgerOrigin>,
    nodes: Vec<LedgerNode>,
    transaction: &str,
) -> Result<LedgerBatch, V2Error> {
    append_batch_record(
        store,
        kind,
        reason,
        actor,
        reverted,
        dsh,
        Some(transaction),
        None,
        nodes,
    )
}

#[allow(clippy::too_many_arguments)]
fn append_batch_record(
    store: &StorePaths,
    kind: &str,
    reason: &str,
    actor: &str,
    reverted: Option<u64>,
    dsh: Option<&DshLedgerOrigin>,
    transaction: Option<&str>,
    known_tail: Option<(u64, u64)>,
    nodes: Vec<LedgerNode>,
) -> Result<LedgerBatch, V2Error> {
    let last_id = match known_tail {
        Some((expected_len, hinted_last_id)) if current_ledger_len(store)? == expected_len => {
            hinted_last_id
        }
        _ => {
            let mut last_id = 0u64;
            let mut existing_tx = None;
            visit_batches(store, |batch| {
                last_id = batch.id;
                if let Some(tx) = transaction {
                    if existing_tx.is_none() && batch.transaction.as_deref() == Some(tx) {
                        existing_tx = Some(batch);
                    }
                }
            })?;
            if let Some(existing) = existing_tx {
                return Ok(existing);
            }
            last_id
        }
    };
    let batch = LedgerBatch {
        t: "b".into(),
        id: last_id + 1,
        ts: now_ms(),
        kind: kind.to_string(),
        reason: reason.to_string(),
        actor: actor.to_string(),
        reverted,
        transaction: transaction.map(str::to_string),
        dsh: dsh.cloned(),
        nodes,
    };
    let line = serde_json::to_string(&batch)
        .map_err(|e| V2Error::eio(format!("encode batch: {e}"), "retry"))?;
    ensure_workspace_meta(store)?;
    let existed = store.ledger_file.exists();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&store.ledger_file)
        .map_err(|e| store_error("open ledger for append", &store.ledger_file, e))?;
    let original_len = file
        .metadata()
        .map_err(|e| {
            V2Error::eio(
                format!("stat ledger: {e}"),
                "check the ledger before retrying",
            )
        })?
        .len();
    if let Err(error) = file
        .write_all(line.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .and_then(|_| file.sync_all())
    {
        if let Err(restore_error) = file.set_len(original_len).and_then(|_| file.sync_all()) {
            return Err(V2Error::eio(
                format!(
                    "append ledger failed ({error}); ledger restoration failed ({restore_error})"
                ),
                "inspect the ledger tail before retrying; its state is uncertain",
            ));
        }
        return Err(V2Error::eio(
            format!("append ledger: {error}; original ledger length restored"),
            "check disk space and permissions before retrying",
        ));
    }
    if !existed {
        sync_parent(&store.ledger_file).map_err(|error| {
            V2Error::eio(
                format!("flush ledger directory: {error}"),
                "inspect the appended ledger before retrying",
            )
        })?;
    }
    Ok(batch)
}

/// Snapshot the current disk content as an `external` batch before an edit
/// whose target differs from the ledger's last-known hash.
pub fn record_external_state(
    store: &StorePaths,
    rel_file: &str,
    raw: &[u8],
    eol: &str,
    bom: bool,
) -> Result<u64, V2Error> {
    let id = put_blob(store, raw)?;
    let batch = append_batch(
        store,
        "external",
        "external modification detected before edit (hash mismatch vs ledger)",
        "system:external",
        None,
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
    pub team_id: Option<&'a str>,
    pub team_task_id: Option<&'a str>,
    pub agent_name: Option<&'a str>,
    pub parent_agent_name: Option<&'a str>,
    pub root_session_id: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub limit: usize,
}

pub(crate) fn visible(batch:&LedgerBatch, session:&str) -> bool {
    batch.dsh.as_ref().is_some_and(|origin|origin.root_session_id.as_deref().unwrap_or(&origin.session_id)==session)
}

/// Newest-first filtered history over paths + reasons (blobs stay compressed).
pub fn matching_history(
    store: &StorePaths,
    filter: &HistoryFilter,
    eligible: impl Fn(&LedgerBatch) -> bool,
) -> Result<Vec<LedgerBatch>, V2Error> {
    let keyword_lower = filter.keyword.map(str::to_lowercase);
    let mut out = std::collections::VecDeque::new();
    visit_batches(store,|batch|{
        if let Some(root_session_id) = filter.root_session_id {
            if !visible(&batch, root_session_id) { return; }
        }
        if let Some(kind) = filter.kind {
            if batch.kind != kind {
                return;
            }
        }
        if let Some(actor) = filter.actor {
            if batch.actor != actor {
                return;
            }
        }
        if let Some(team_id) = filter.team_id {
            if batch.dsh.as_ref().and_then(|dsh| dsh.team_id.as_deref()) != Some(team_id) {
                return;
            }
        }
        if let Some(task_id) = filter.team_task_id {
            if batch
                .dsh
                .as_ref()
                .and_then(|dsh| dsh.task.as_ref())
                .map(|task| task.id.as_str())
                != Some(task_id)
            {
                return;
            }
        }
        if let Some(name) = filter.agent_name {
            if batch.dsh.as_ref().map(|dsh| dsh.agent_name.as_str()) != Some(name) {
                return;
            }
        }
        if let Some(name) = filter.parent_agent_name {
            if batch
                .dsh
                .as_ref()
                .and_then(|dsh| dsh.parent_agent_name.as_deref())
                != Some(name)
            {
                return;
            }
        }
        if let Some(path) = filter.path {
            if !batch.nodes.iter().any(|n| n.file.contains(path)) {
                return;
            }
        }
        if let Some(keyword) = keyword_lower.as_deref() {
            if !batch.reason.to_lowercase().contains(keyword) {
                return;
            }
        }
        if eligible(&batch) {
            out.push_back(batch);
            if out.len() > filter.limit {out.pop_front();}
        }
    })?;
    Ok(out.into_iter().rev().collect())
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
    if encoding.bom {
        format!("\u{feff}{body}")
    } else {
        body
    }
}

/// Binary / UTF-16 content is refused for text editing (legacy parity).
pub fn looks_binary(raw: &str) -> bool {
    raw.starts_with('\u{FFFE}') || raw.chars().take(8192).any(|c| c == '\0')
}

// ---------------------------------------------------------------------------
// Ambiguity tickets (src/tickets.ts), 24 h TTL under <dataDir>/tickets/
// ---------------------------------------------------------------------------

pub const TICKET_TTL_MS: u64 = 24 * 60 * 60 * 1000;
pub const EDIT_CAPSULE_TTL_MS: u64 = 15 * 60 * 1000;

fn tickets_dir() -> PathBuf {
    data_dir().join("tickets")
}

/// Monotonic-ish id material: no external RNG dependency, so nanos + pid +
/// counter feed sha256 instead.
pub fn ticket_counter() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let material = format!(
        "{}-{}-{}-{}",
        nanos,
        std::process::id(),
        n,
        &nanos as *const _ as usize
    );
    sha256_hex(material.as_bytes())
}

pub fn create_ticket(payload: &Value) -> Result<String, V2Error> {
    create_ticket_with_ttl_in(&tickets_dir(), payload, TICKET_TTL_MS)
}

#[cfg(test)]
fn create_ticket_in(dir: &Path, payload: &Value) -> Result<String, V2Error> {
    create_ticket_with_ttl_in(dir, payload, TICKET_TTL_MS)
}

/// Persist a thin, short-lived edit capsule through the same atomic store as
/// ambiguity tickets while keeping its lifetime separate from user choices.
pub fn create_edit_capsule(payload: &Value) -> Result<String, V2Error> {
    create_ticket_with_ttl_in(&tickets_dir(), payload, EDIT_CAPSULE_TTL_MS)
}

fn sweep_expired_tickets_in(dir: &Path, now: u64, skip_id: Option<&str>) {
    const MAX_SWEEP_SCAN: usize = 64;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut scanned = 0usize;
    for entry in entries.flatten() {
        if scanned >= MAX_SWEEP_SCAN {
            break;
        }
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        if !stem.starts_with("forge_t") || skip_id == Some(stem) {
            continue;
        }
        scanned += 1;
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let expired = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v["expiresAt"].as_u64())
            .is_some_and(|exp| now > exp);
        if expired {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn create_ticket_with_ttl_in(dir: &Path, payload: &Value, ttl_ms: u64) -> Result<String, V2Error> {
    create_store_dir(dir)?;
    let now = now_ms();
    sweep_expired_tickets_in(dir, now, None);
    let id = format!("forge_t{}", &ticket_counter()[..32]);
    let ticket = json!({
        "id": id,
        "createdAt": now,
        "expiresAt": now.saturating_add(ttl_ms),
        "payload": payload,
    });
    atomic_write(
        &dir.join(format!("{id}.json")),
        ticket.to_string().as_bytes(),
    )?;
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
    if !id.starts_with("forge_t")
        || id.len() > 64
        || !id[7..].chars().all(|c| c.is_ascii_hexdigit())
    {
        return Err(V2Error::eparam(
            format!("malformed ticket id \"{id}\""),
            "copy the id from the ticket reply exactly",
        ));
    }
    if prune_expired {
        sweep_expired_tickets_in(dir, now_ms(), Some(id));
    }
    let file = dir.join(format!("{id}.json"));
    let raw = std::fs::read_to_string(&file).map_err(|_| {
        V2Error::eambig(
            format!(
                "ticket or capsule {id} not found, expired, or already resolved — re-send the edit"
            ),
            "re-send the original edit call",
        )
    })?;
    let ticket: Value = serde_json::from_str(&raw).map_err(|e| {
        V2Error::eambig(
            format!("ticket {id} is corrupted ({e}) — re-send the edit"),
            "re-send the original edit call",
        )
    })?;
    if ticket["expiresAt"]
        .as_u64()
        .map(|exp| now_ms() > exp)
        .unwrap_or(true)
    {
        if prune_expired {
            let _ = std::fs::remove_file(&file);
        }
        return Err(V2Error::eambig(
            format!("ticket or capsule {id} expired — re-send the edit"),
            "re-send the original edit call",
        ));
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
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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
    fn denied_store_and_contended_writer_are_distinct_and_never_reset_generation() {
        let (store, root) = temp_store("writer-access");
        preflight_edit(&store).unwrap();
        assert!(!store.dir.exists());
        let denied = store_error(
            "open transaction lock for writing",
            &store.transaction_lock,
            std::io::ErrorKind::PermissionDenied.into(),
        );
        assert_eq!(denied.code, "ESTOREACCESS");
        assert!(denied.message.contains("transaction.lock"));
        assert!(denied.recover.contains("DSH_FORGE_DATA_DIR"));

        let writer = lock_writer(&store).unwrap();
        writer.set_len(7).unwrap();
        preflight_edit(&store).unwrap();
        let competing = open_writer(&store, true).unwrap();
        let busy = acquire_writer(competing, &store.transaction_lock, Duration::ZERO).unwrap_err();
        assert_eq!(busy.code, "ELOCKBUSY");
        assert!(busy.message.contains("transaction.lock"));
        assert!(!store.transaction_file.exists());
        drop(writer);
        let next = lock_writer(&store).unwrap();
        assert_eq!(next.metadata().unwrap().len(), 7);
        drop(next);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ordinary_reads_never_lock_and_reject_a_concurrent_publication() {
        let (store, root) = temp_store("optimistic-read");
        assert!(recovery_targets(&store).unwrap().is_empty());
        with_consistent_read(&store, || Ok(())).unwrap();
        assert!(!store.dir.exists());

        let writer = lock_writer(&store).unwrap();
        assert!(recovery_targets(&store).unwrap().is_empty());
        with_consistent_read(&store, || with_consistent_read(&store, || Ok(()))).unwrap();
        let error = with_consistent_read(&store, || {
            write_transaction_journal(
                &store,
                &writer,
                "during-read",
                vec![TransactionJournalNode {
                    file: root.join("target.txt"),
                    before: None,
                    after: Some(put_blob(&store, b"after")?),
                }],
            )?;
            clear_transaction_journal(&store)
        }).unwrap_err();
        assert_eq!(error.code, "EREV");
        drop(writer);
        with_consistent_read(&store, || Ok(())).unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn later_cas_failure_restores_prior_changes_without_clobbering_external_bytes() {
        let (store, root) = temp_store("transaction-cas");
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let changes = [
            FileChange {
                path: a.clone(),
                before: Some(b"a".to_vec()),
                after: Some(b"A".to_vec()),
            },
            FileChange {
                path: b.clone(),
                before: Some(b"b".to_vec()),
                after: Some(b"B".to_vec()),
            },
        ];
        let error = with_file_transaction(
            &store,
            &changes,
            "edit",
            "test",
            "test",
            None,
            None,
            |transaction| {
                transaction.apply(0)?;
                std::fs::write(&b, b"external").unwrap();
                transaction.apply(1)?;
                Ok(((), Vec::new()))
            },
        )
        .unwrap_err();
        assert_eq!(error.code, "EIO");
        assert!(error.message.contains("recovery pending"));
        assert_eq!(std::fs::read(&a).unwrap(), b"a");
        assert_eq!(std::fs::read(&b).unwrap(), b"external");
        assert!(
            store.transaction_file.exists(),
            "recovery evidence remains while one path conflicts"
        );
        std::fs::write(&b, b"b").unwrap();
        recover_store(&store).unwrap();
        assert!(!store.transaction_file.exists());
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
        let (store, root) = temp_store("transaction-restore");
        let file = root.join("a.txt");
        std::fs::write(&file, b"before").unwrap();
        let changes = [FileChange {
            path: file.clone(),
            before: Some(b"before".to_vec()),
            after: Some(b"after".to_vec()),
        }];
        let error = with_file_transaction(
            &store,
            &changes,
            "edit",
            "test",
            "test",
            None,
            None,
            |transaction| -> Result<((), Vec<LedgerNode>), V2Error> {
                transaction.apply(0)?;
                std::fs::write(&file, b"external").unwrap();
                Err(V2Error::eio("later failure", "inspect"))
            },
        )
        .unwrap_err();
        assert!(error.message.contains("recovery pending"));
        assert!(!error.message.contains("nothing written"));
        assert_eq!(std::fs::read(&file).unwrap(), b"external");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn copy_losing_ledger_access_after_publish_removes_its_readonly_target() {
        let (store, root) = temp_store("late-copy-failure");
        let source = root.join("source.bin");
        let destination = root.join("copy.bin");
        std::fs::write(&source, b"source").unwrap();
        let mut permissions = source.metadata().unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&source, permissions).unwrap();
        let error = copy_file_recorded(
            &store, &source, &destination, &sha256_hex(b"source"),
            |_, _, tx| {
                assert!(destination.metadata().unwrap().permissions().readonly());
                std::fs::create_dir(&store.ledger_file).unwrap();
                append_transaction_batch(&store, "copy", "late failure", "test", None, None, vec![], tx)
            },
        ).unwrap_err();
        assert!(error.message.contains("restored newly copied destination"), "{error}");
        assert!(!destination.exists());
        assert!(!store.transaction_file.exists());
        assert_eq!(std::fs::read(&source).unwrap(), b"source");
        metadata::remove_owned(&source).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn ledger_becoming_readonly_after_publish_restores_both_targets() {
        let (store, root) = temp_store("late-append-failure");
        ensure_workspace_meta(&store).unwrap();
        std::fs::write(&store.ledger_file, b"").unwrap();
        let changes = ["first", "second"].map(|name| {
            let path = root.join(name);
            std::fs::write(&path, name).unwrap();
            FileChange { path, before: Some(name.as_bytes().to_vec()), after: Some(b"changed".to_vec()) }
        });
        let error = with_file_transaction(
            &store, &changes, "edit", "late failure", "test", None, None,
            |transaction| {
                for (index, change) in changes.iter().enumerate() {
                    transaction.apply(index)?;
                    assert_eq!(std::fs::read(&change.path).unwrap(), b"changed");
                }
                let mut permissions = store.ledger_file.metadata().unwrap().permissions();
                permissions.set_readonly(true);
                std::fs::set_permissions(&store.ledger_file, permissions).unwrap();
                Ok(((), vec![]))
            },
        ).unwrap_err();
        assert_eq!(error.code, "ESTOREACCESS");
        assert!(error.message.contains("restored 2"), "{error}");
        for change in changes {
            assert_eq!(std::fs::read(change.path).unwrap(), change.before.unwrap());
        }
        assert!(!store.transaction_file.exists());
        assert_eq!(store.ledger_file.metadata().unwrap().len(), 0);
        metadata::remove_owned(&store.ledger_file).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovery_rolls_back_a_partially_published_multi_file_transaction() {
        let (store, root) = temp_store("crash-recovery");
        let first = root.join("first.txt");
        let second = root.join("second.txt");
        std::fs::write(&first, b"first-before").unwrap();
        std::fs::write(&second, b"second-before").unwrap();
        let first_after = b"first-after".to_vec();
        let second_after = b"second-after".to_vec();
        let transaction = "interrupted-multi-file";
        write_transaction_journal(
            &store,
            &lock_writer(&store).unwrap(),
            transaction,
            vec![
                TransactionJournalNode {
                    file: first.clone(),
                    before: Some(put_blob(&store, b"first-before").unwrap()),
                    after: Some(put_blob(&store, &first_after).unwrap()),
                },
                TransactionJournalNode {
                    file: second.clone(),
                    before: Some(put_blob(&store, b"second-before").unwrap()),
                    after: Some(put_blob(&store, &second_after).unwrap()),
                },
            ],
        )
        .unwrap();
        atomic_write(&first, &first_after).unwrap();

        let (targets, restored) =
            recover_store_report_checked(&store, &[first.clone(), second.clone()]).unwrap();
        assert_eq!(targets.len(), 2);
        assert_eq!(restored, vec![first.clone()]);
        assert_eq!(std::fs::read(first).unwrap(), b"first-before");
        assert_eq!(std::fs::read(second).unwrap(), b"second-before");
        assert!(!store.transaction_file.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn committed_journal_cleanup_keeps_the_committed_file_state() {
        let (store, root) = temp_store("committed-recovery");
        let file = root.join("file.txt");
        std::fs::write(&file, b"before").unwrap();
        let before = put_blob(&store, b"before").unwrap();
        let after = put_blob(&store, b"after").unwrap();
        let transaction = "committed-but-not-cleaned";
        write_transaction_journal(
            &store,
            &lock_writer(&store).unwrap(),
            transaction,
            vec![TransactionJournalNode {
                file: file.clone(),
                before: Some(before.clone()),
                after: Some(after.clone()),
            }],
        )
        .unwrap();
        atomic_write(&file, b"after").unwrap();
        append_transaction_batch(
            &store,
            "edit",
            "test",
            "test",
            None,
            None,
            vec![LedgerNode {
                file: "file.txt".into(),
                op: "update".into(),
                before: Some(before),
                after: Some(after),
                bytes: 5,
                eol: "LF".into(),
                bom: false,
            }],
            transaction,
        )
        .unwrap();

        let (_, restored) = recover_store_report_checked(&store, &[file.clone()]).unwrap();
        assert!(restored.is_empty());
        assert_eq!(std::fs::read(file).unwrap(), b"after");
        assert!(!store.transaction_file.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_requires_the_authorized_target_set_and_reads_explain_recovery() {
        let (store, root) = temp_store("recovery-target-guard");
        let file = root.join("file.txt");
        std::fs::write(&file, b"before").unwrap();
        write_transaction_journal(
            &store,
            &lock_writer(&store).unwrap(),
            "guarded-recovery",
            vec![TransactionJournalNode {
                file: file.clone(),
                before: Some(put_blob(&store, b"before").unwrap()),
                after: Some(put_blob(&store, b"after").unwrap()),
            }],
        )
        .unwrap();

        let mismatch = recover_store_report_checked(&store, &[]).unwrap_err();
        assert_eq!(mismatch.code, "EREV");
        assert_eq!(std::fs::read(&file).unwrap(), b"before");
        let read_error = with_consistent_read(&store, || Ok(())).unwrap_err();
        assert!(read_error.recover.contains("forge_ops recover()"));
        assert!(store.transaction_file.exists());
        assert_eq!(std::fs::read(&file).unwrap(), b"before");
        recover_store_report_checked(&store, &[file.clone()]).unwrap();
        assert!(!store.transaction_file.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn metadata_survives_update_and_delete_failure_without_replaying_mtime() {
        let (store, root) = temp_store("metadata-restore");
        let path = root.join("script.txt");
        std::fs::write(&path, b"before").unwrap();
        let old_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old_time))
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o751)).unwrap();
        }
        let before_permissions = std::fs::metadata(&path).unwrap().permissions();
        atomic_write(&path, b"after").unwrap();
        assert!(std::fs::metadata(&path).unwrap().modified().unwrap() > old_time);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode(),
                before_permissions.mode()
            );
        }
        #[cfg(not(unix))]
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().readonly(),
            before_permissions.readonly()
        );
        let changes = [FileChange {
            path: path.clone(),
            before: Some(b"after".to_vec()),
            after: None,
        }];
        let error = with_file_transaction(
            &store,
            &changes,
            "edit",
            "test",
            "test",
            None,
            None,
            |transaction| -> Result<((), Vec<LedgerNode>), V2Error> {
                transaction.apply(0)?;
                Err(V2Error::eio("ledger failure", "test"))
            },
        )
        .unwrap_err();
        assert!(error.message.contains("restored 1 target(s)"));
        assert_eq!(std::fs::read(&path).unwrap(), b"after");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode(),
                before_permissions.mode()
            );
        }
        let mut readonly = std::fs::metadata(&path).unwrap().permissions();
        readonly.set_readonly(true);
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
    fn inaccessible_ledger_stops_before_journal_and_operation() {
        let (store, root) = temp_store("ledger-unavailable");
        std::fs::create_dir_all(&store.ledger_file).unwrap();
        assert_eq!(read_ledger(&store).unwrap_err().code, "EIO");
        let result = with_file_transaction::<()>(&store, &[], "edit", "no mutation", "test", None, None,
            |_|panic!("must not enter file operation without a readable ledger"));
        assert!(result.unwrap_err().message.contains("ledger unavailable before publication"));
        assert!(!store.transaction_file.exists());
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
        let b1 = append_batch(
            &store,
            "edit",
            "first",
            "actor",
            None,
            None,
            vec![LedgerNode {
                file: "src/a.rs".into(),
                op: "update".into(),
                before: Some(before),
                after: Some(after.clone()),
                bytes: 2,
                eol: "LF".into(),
                bom: false,
            }],
        )
        .unwrap();
        assert_eq!(b1.id, 1);
        let b2 = append_batch(
            &store,
            "edit",
            "second",
            "actor",
            None,
            None,
            vec![LedgerNode {
                file: "src/a.rs".into(),
                op: "delete".into(),
                before: Some(after.clone()),
                after: None,
                bytes: 0,
                eol: "LF".into(),
                bom: false,
            }],
        )
        .unwrap();
        assert_eq!(b2.id, 2);
        // State replay: after batch 1 the file is known; batch 2 deletes it.
        let known = read_known_hash(&store, "src/a.rs").unwrap();
        assert!(known.is_none(), "batch 2 deleted the file");
        let store2 = store.clone();
        let ledger = read_ledger(&store2).unwrap();
        assert_eq!(ledger.len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn search_history_filters_and_orders_newest_first() {
        let (store, root) = temp_store("history");
        for (reason, file) in [
            ("fix: alpha", "a.rs"),
            ("fix: beta", "b.rs"),
            ("chore: alpha", "a.rs"),
        ] {
            append_batch(
                &store,
                "edit",
                reason,
                "actor-a",
                None,
                None,
                vec![LedgerNode {
                    file: file.into(),
                    op: "update".into(),
                    before: None,
                    after: None,
                    bytes: 0,
                    eol: "LF".into(),
                    bom: false,
                }],
            )
            .unwrap();
        }
        let out = matching_history(
            &store,
            &HistoryFilter {
                path: None,
                keyword: Some("alpha"),
                actor: None,
                team_id: None,
                team_task_id: None,
                agent_name: None,
                parent_agent_name: None,
                root_session_id: None,
                kind: None,
                limit: 10,
            },
            |_| true,
        )
        .unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].reason, "chore: alpha", "newest first");
        let out = matching_history(
            &store,
            &HistoryFilter {
                path: Some("b.rs"),
                keyword: None,
                actor: None,
                team_id: None,
                team_task_id: None,
                agent_name: None,
                parent_agent_name: None,
                root_session_id: None,
                kind: None,
                limit: 10,
            },
            |_| true,
        )
        .unwrap();
        assert_eq!(out.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dsh_origin_roundtrips_filters_and_keeps_legacy_batches_readable() {
        let (store, root) = temp_store("dsh-origin");
        let origin = DshLedgerOrigin {
            session_id: "child-session".into(),
            agent_id: "child-session".into(),
            agent_name: "lead/parser".into(),
            root_session_id: Some("root-session".into()),
            parent_agent_name: Some("lead".into()),
            team_id: Some("root-session".into()),
            task: Some(DshTeamTask {
                id: "task-7".into(),
                revision: 4,
                subject: "Implement parser".into(),
                owner_id: "child-session".into(),
            }),
        };
        let batch = append_batch(
            &store,
            "edit",
            "team work",
            "child-session",
            None,
            Some(&origin),
            vec![LedgerNode {
                file: "src/parser.rs".into(),
                op: "update".into(),
                before: None,
                after: None,
                bytes: 0,
                eol: "LF".into(),
                bom: false,
            }],
        )
        .unwrap();
        assert_eq!(batch.dsh, Some(origin.clone()));
        let found = matching_history(
            &store,
            &HistoryFilter {
                path: None,
                keyword: None,
                actor: None,
                team_id: Some("root-session"),
                team_task_id: Some("task-7"),
                agent_name: Some("lead/parser"),
                parent_agent_name: Some("lead"),
                root_session_id: Some("root-session"),
                kind: None,
                limit: 10,
            },
            |_| true,
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].dsh, Some(origin));
        assert!(matching_history(
            &store,
            &HistoryFilter {
                path: None,
                keyword: None,
                actor: None,
                team_id: Some("other-root"),
                team_task_id: None,
                agent_name: None,
                parent_agent_name: None,
                root_session_id: Some("other-root"),
                kind: None,
                limit: 10,
            },
            |_| true,
        )
        .unwrap()
        .is_empty());

        let legacy: LedgerBatch = serde_json::from_value(json!({
            "t": "b", "id": 1, "ts": 1, "kind": "edit", "reason": "old", "actor": "old-session", "nodes": []
        })).unwrap();
        assert!(legacy.dsh.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn encoding_detection_and_roundtrip() {
        assert_eq!(detect_encoding("a\r\nb\r\nc").eol, "CRLF");
        assert_eq!(detect_encoding("a\nb\nc").eol, "LF");
        assert_eq!(detect_encoding("a\rb\rc").eol, "CR");
        assert!(detect_encoding("\u{feff}body").bom);
        let enc = TextEncoding {
            eol: "CRLF",
            bom: true,
        };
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
