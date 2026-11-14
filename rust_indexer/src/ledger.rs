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
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(|e| V2Error::eio(format!("create parent of {}: {e}", file.display()), "check the directory is writable"))?;
    }
    let temp = file.with_extension(format!("forge-{}-{}.tmp", std::process::id(), ticket_counter()));
    {
        let mut f = std::fs::File::create(&temp)
            .map_err(|e| V2Error::eio(format!("create {}: {e}", temp.display()), "check the directory is writable"))?;
        f.write_all(bytes).map_err(|e| V2Error::eio(format!("write {}: {e}", temp.display()), "check disk space and permissions"))?;
        f.sync_all().ok();
    }
    // Windows may briefly deny replacement while another handle is closing;
    // retry only these transient codes, with a short bounded total delay.
    for attempt in 0..4u32 {
        match std::fs::rename(&temp, file) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let transient = cfg!(windows) && matches!(e.raw_os_error(), Some(5) | Some(32) | Some(1314));
                if !transient || attempt == 3 {
                    let _ = std::fs::remove_file(&temp);
                    return Err(V2Error::eio(format!("replace {}: {e}", file.display()), "close any program holding the file, then retry"));
                }
                std::thread::sleep(std::time::Duration::from_millis(10 * (attempt as u64 + 1)));
            }
        }
    }
    unreachable!("retry loop returns on its last attempt");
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
    file.write_all(line.as_bytes()).and_then(|_| file.write_all(b"\n")).and_then(|_| file.sync_all())
        .map_err(|e| V2Error::eio(format!("append ledger: {e}"), "retry; the file changes were committed but are not yet recorded"))?;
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
    if !id.starts_with("forge_t") || id.len() > 64 || !id[7..].chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(V2Error::eparam(format!("malformed ticket id \"{id}\""), "copy the id from the ticket reply exactly"));
    }
    let file = dir.join(format!("{id}.json"));
    let raw = std::fs::read_to_string(&file)
        .map_err(|_| V2Error::eambig(format!("ticket {id} not found (expired after 24h or already resolved) — re-send the edit"), "re-send the original edit call"))?;
    let ticket: Value = serde_json::from_str(&raw)
        .map_err(|e| V2Error::eambig(format!("ticket {id} is corrupted ({e}) — re-send the edit"), "re-send the original edit call"))?;
    if ticket["expiresAt"].as_u64().map(|exp| now_ms() > exp).unwrap_or(true) {
        let _ = std::fs::remove_file(&file);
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
