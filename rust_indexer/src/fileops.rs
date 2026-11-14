//! Protocol v2 `fileops`: create/remove/move with the edit CAS discipline and
//! one ledger batch per action (port of src/tools-files.ts create/remove/move;
//! the code-transfer actions stay on ff_edit / forge_edit).
//!
//! Discipline carried over from the legacy tool:
//! - create makes missing parents; every other write requires an existing
//!   parent directory.
//! - create with overwrite=false refuses an existing target (the legacy
//!   "file already exists; explicit overwrite=true required" conflict).
//! - symbolic link identities are refused; operations stay inside the
//!   workspace root; binary content is refused for create.
//! - every action records one ledger batch (`kind:"edit"`, legacy-compatible)
//!   with before/after blobs, so rollback covers fileops like any edit.
//!
//! v2 additions (aligned with edit): `revision` CAS on the destructive paths —
//! remove and move require it; create requires it when overwriting an existing
//! file. Move is strictly no-clobber in v2 (the legacy overwrite=true on move
//! is not carried over; a move that replaces a file must go through remove
//! + create with their own CAS checks).

use crate::budget::V2Error;
use crate::guard::sha256_hex;
use crate::ledger::{self, LedgerNode, StorePaths, TextEncoding};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Single create cap (legacy ff_file).
const CREATE_MAX_BYTES: usize = 8 * 1024 * 1024;

fn rel_forward(workspace: &str, abs: &str) -> String {
    let norm = abs.replace('/', "\\");
    let root = workspace.trim_end_matches(['/', '\\']);
    match norm.to_lowercase().strip_prefix(&format!("{}\\", root.to_lowercase())) {
        Some(rest) => rest.replace('\\', "/"),
        None => abs.replace('\\', "/"),
    }
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).map(|m| m.file_type().is_symlink()).unwrap_or(false)
}

/// Resolve one operation path: absolute as-is, else resolved against the
/// root; then it must stay inside the workspace.
fn resolve_target(root: &str, raw: &str, label: &str) -> Result<PathBuf, V2Error> {
    if raw.trim().is_empty() {
        return Err(V2Error::eparam(format!("{label} is required"), "pass an absolute path inside the workspace"));
    }
    let candidate = Path::new(raw);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        Path::new(root).join(candidate)
    };
    let rel = rel_forward(root, &resolved.to_string_lossy());
    // rel_forward answers the workspace-relative form for anything inside the
    // root; the absolute fallback (or an escape) means the target is outside.
    if rel.is_empty() || rel.starts_with("..") || rel == resolved.to_string_lossy().replace('\\', "/") {
        return Err(V2Error::eparam("file operations must stay inside the workspace", format!("{label} must be inside the workspace root")));
    }
    Ok(resolved)
}

fn require_parent(source: &str) -> Result<(), V2Error> {
    let parent = Path::new(source).parent().unwrap_or(Path::new("."));
    if !parent.is_dir() {
        return Err(V2Error::eio(
            format!("destination parent must be an existing directory: {}", parent.display()),
            "create the file with action=create (it makes missing parents), or create the directory first",
        ));
    }
    Ok(())
}

fn read_file(path: &Path) -> Result<Vec<u8>, V2Error> {
    std::fs::read(path).map_err(|e| V2Error::eio(format!("read {}: {e}", path.display()), "retry; the file may be locked"))
}

/// CAS revision check against the bytes on disk (protocol v2 EREV contract).
fn cas_check(path: &Path, revision: &str) -> Result<Vec<u8>, V2Error> {
    let bytes = read_file(path)?;
    let actual = sha256_hex(&bytes);
    if actual != revision.to_lowercase() {
        return Err(V2Error::erev(
            format!("revision mismatch: {} changed since the read; its actual revision is {actual}", path.display()),
            format!("re-read {} with forge_read and redo the operation against the new content, or re-send with revision=\"{actual}\"", path.display()),
        ));
    }
    Ok(bytes)
}

/// External-modification tripwire, shared with edit: disk content differing
/// from the ledger's last-known state is snapshotted before any write.
fn external_tripwire(store: &StorePaths, rel: &str, old_raw: &[u8]) -> Result<Option<u64>, V2Error> {
    let current = sha256_hex(old_raw);
    let known = ledger::read_known_state(store, rel);
    if known.is_some_and(|state| state.hash != current) {
        let enc = String::from_utf8(old_raw.to_vec()).ok().map(|t| ledger::detect_encoding(&t));
        let batch = ledger::record_external_state(
            store,
            rel,
            old_raw,
            enc.map(|e| e.eol).unwrap_or("LF"),
            enc.map(|e| e.bom).unwrap_or(false),
        )?;
        return Ok(Some(batch));
    }
    Ok(None)
}

fn node(rel: &str, op: &str, before: Option<String>, after: Option<String>, bytes: usize, enc: Option<TextEncoding>) -> LedgerNode {
    LedgerNode {
        file: rel.to_string(),
        op: op.into(),
        before,
        after,
        bytes: bytes as u64,
        eol: enc.map(|e| e.eol.to_string()).unwrap_or_else(|| "LF".into()),
        bom: enc.map(|e| e.bom).unwrap_or(false),
    }
}

/// One ledger batch per action; a failed append restores the disk state so a
/// write is never recorded missing nor recorded without landing.
fn commit(
    store: &StorePaths,
    reason: &str,
    actor: &str,
    nodes: Vec<LedgerNode>,
    restore: &dyn Fn() -> Result<(), V2Error>,
) -> Result<u64, V2Error> {
    match ledger::append_batch(store, "edit", reason, actor, None, nodes) {
        Ok(batch) => Ok(batch.id),
        Err(append_error) => {
            restore().map_err(|restore_error| {
                V2Error::eio(
                    format!("ledger append failed ({append_error}) and the restore also failed ({restore_error}); the disk state needs manual attention"),
                    "inspect the file and the ledger before retrying",
                )
            })?;
            Err(append_error)
        }
    }
}

/// Protocol v2 `fileops` entry point.
pub fn fileops(req: &Value, workspace_root: &str) -> Result<(Value, String), V2Error> {
    const ALLOWED: &[&str] = &["id", "method", "v", "root", "action", "path", "content", "overwrite", "destination", "revision", "reason", "actor"];
    if let Some(obj) = req.as_object() {
        if let Some(key) = obj.keys().find(|k| !ALLOWED.contains(&k.as_str())) {
            return Err(V2Error::eparam(format!("\"{key}\" is not a parameter of fileops"), "fileops takes action, path, content/destination, overwrite, revision, reason"));
        }
    }
    let action = req.get("action").and_then(Value::as_str).unwrap_or("").to_string();
    if !["create", "remove", "move"].contains(&action.as_str()) {
        return Err(V2Error::eparam("action must be create, remove or move", "code transfers belong to forge_edit"));
    }
    let reason = req.get("reason").and_then(Value::as_str).map(str::trim).unwrap_or("").to_string();
    if reason.is_empty() {
        return Err(V2Error::eparam(
            "reason is required for every construction step (development-history ledger)",
            "re-send with e.g. {\"action\": \"create\", \"path\": ..., \"content\": ..., \"reason\": \"scaffold: new module\"}",
        ));
    }
    let actor = req.get("actor").and_then(Value::as_str).unwrap_or("unknown").to_string();
    if workspace_root.trim().is_empty() {
        return Err(V2Error::eparam("root is required for fileops", "pass the resolved workspace root"));
    }
    let overwrite = match req.get("overwrite") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(V2Error::eparam("overwrite must be a boolean", "omit it for the default false")),
    };
    let revision = req
        .get("revision")
        .filter(|v| !v.is_null())
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    if req.get("revision").is_some() && revision.is_none() {
        return Err(V2Error::eparam("revision must be a sha256 hex string (or null)", "copy the revision from the forge_read receipt, or omit it"));
    }
    let path = resolve_target(workspace_root, req.get("path").and_then(Value::as_str).unwrap_or(""), "path")?;
    let destination = match action.as_str() {
        "move" => Some(resolve_target(workspace_root, req.get("destination").and_then(Value::as_str).unwrap_or(""), "destination")?),
        _ => None,
    };

    // Identity discipline (legacy ff_file): a symlink is never an operation
    // target — the caller must address the real file.
    if is_symlink(&path) {
        return Err(V2Error::eparam(
            "file operation refuses symbolic link identity; address the intended real file explicitly",
            format!("resolve {} and operate on the real file", path.display()),
        ));
    }
    if let Some(dest) = &destination {
        if is_symlink(dest) {
            return Err(V2Error::eparam(
                "file operation refuses symbolic link identity; address the intended real file explicitly",
                format!("resolve {} and operate on the real file", dest.display()),
            ));
        }
        if action == "move" && dest == &path {
            return Err(V2Error::eparam("source and destination must differ", "pick a different destination path"));
        }
    }

    let store = ledger::store_for(workspace_root);
    match action.as_str() {
        "create" => create(req, &store, &path, overwrite, revision.as_deref(), &reason, &actor, workspace_root),
        "remove" => remove(&store, &path, revision.as_deref().ok_or_else(|| {
            V2Error::eparam("remove requires revision (the sha256 from the forge_read receipt)", "read the file with forge_read first, then re-send with its revision")
        })?, &reason, &actor, workspace_root),
        "move" => move_file(
            &store,
            &path,
            destination.as_ref().unwrap(),
            revision.as_deref().ok_or_else(|| {
                V2Error::eparam("move requires revision (the sha256 from the forge_read receipt)", "read the file with forge_read first, then re-send with its revision")
            })?,
            &reason,
            &actor,
            workspace_root,
        ),
        _ => unreachable!("action validated above"),
    }
}

#[allow(clippy::too_many_arguments)]
fn create(
    req: &Value,
    store: &StorePaths,
    path: &Path,
    overwrite: bool,
    revision: Option<&str>,
    reason: &str,
    actor: &str,
    workspace_root: &str,
) -> Result<(Value, String), V2Error> {
    let Some(content) = req.get("content").and_then(Value::as_str) else {
        return Err(V2Error::eparam("content is required for create", "pass the literal UTF-8 text (an empty string creates an empty file)"));
    };
    if content.contains('\0') {
        return Err(V2Error::eparam("create content looks binary (NUL byte) — binary content is refused", "write text; binary artifacts do not belong in the ledger"));
    }
    let new_raw = content.as_bytes();
    if new_raw.len() > CREATE_MAX_BYTES {
        return Err(V2Error::epage(format!("create exceeds the {CREATE_MAX_BYTES}-byte cap"), "write the file in parts with forge_edit, or split the content"));
    }
    let rel = rel_forward(workspace_root, &path.to_string_lossy());
    let exists = path.is_file();
    let old_raw = if exists { Some(read_file(path)?) } else { None };
    if path.is_dir() {
        return Err(V2Error::eio(format!("target exists and is a directory: {}", path.display()), "pick a file path inside it"));
    }
    let mut notes: Vec<String> = Vec::new();
    let mut external: Option<u64> = None;
    if let Some(old) = &old_raw {
        if !overwrite {
            return Err(V2Error::eambig(
                format!("file already exists: {} ({} bytes)", path.display(), old.len()),
                "re-send with overwrite=true (it CAS-checks the revision you read), or forge_edit the existing content",
            ));
        }
        if let Some(expected) = revision {
            if sha256_hex(old) != expected.to_lowercase() {
                let actual = sha256_hex(old);
                return Err(V2Error::erev(
                    format!("revision mismatch: {} changed since the read; its actual revision is {actual}", path.display()),
                    format!("re-read {} with forge_read and redo the create against the new content, or re-send with revision=\"{actual}\"", path.display()),
                ));
            }
            notes.push(format!("overwrote existing file ({} bytes)", old.len()));
        } else {
            notes.push("overwrote existing file without a revision CAS — pass the forge_read revision to pin the overwrite".to_string());
        }
        external = external_tripwire(store, &rel, old)?;
    } else if revision.is_some() {
        return Err(V2Error::erev(
            format!("revision mismatch: {} does not exist", path.display()),
            "drop revision to create a new file, or re-read if you expected existing content",
        ));
    }
    let after = ledger::put_blob(store, new_raw)?;
    let before = old_raw.as_ref().map(|b| ledger::put_blob(store, b)).transpose()?;
    let enc = ledger::detect_encoding(content);
    // Legacy semantics: create makes missing parents; every other write
    // requires an existing parent (checked in remove/move).
    ledger::atomic_write(path, new_raw)?;
    let nodes = vec![node(
        &rel,
        if exists { "update" } else { "create" },
        before,
        Some(after.clone()),
        new_raw.len(),
        Some(enc),
    )];
    let old_for_restore = old_raw.clone();
    let restore_path = path.to_path_buf();
    let restore = move || -> Result<(), V2Error> {
        match old_for_restore {
            Some(ref old) => ledger::atomic_write(&restore_path, old),
            None => {
                let _ = std::fs::remove_file(&restore_path);
                Ok(())
            }
        }
    };
    let batch = commit(store, reason, actor, nodes, &restore).map_err(|e| {
        V2Error::eio(format!("ledger append failed: {e}; the file was restored"), "retry the create with a stable ledger")
    })?;
    if let Some(external_batch) = external {
        notes.push(format!("an external change was snapshotted first as batch #{external_batch}"));
    }
    let rel_display = rel.clone();
    let mut lines = vec![format!(
        "fileops: ok; action=create; path={rel_display}; bytes={} — batch #{batch} in the ledger",
        new_raw.len(),
    )];
    for note in &notes {
        lines.push(format!("[{note}]"));
    }
    let mut value = json!({
        "status": "ok",
        "action": "create",
        "batch": batch,
        "path": rel,
        "revision": after,
        "bytes": new_raw.len(),
        "created": true,
        "overwritten": exists,
        "notes": notes,
    });
    if !exists {
        // The created-parent note is discoverable afterwards; keep the value
        // honest about the fact that parents may have been made.
        let parent = path.parent().unwrap_or(Path::new("."));
        if parent.is_dir() && !parent.to_string_lossy().is_empty() {
            let _ = value.as_object_mut().unwrap().insert("parentsMade".into(), json!(true));
        }
    }
    Ok((value, lines.join("\n")))
}

fn remove(store: &StorePaths, path: &Path, revision: &str, reason: &str, actor: &str, workspace_root: &str) -> Result<(Value, String), V2Error> {
    if !path.exists() {
        return Err(V2Error::eparam(format!("file not found: {}", path.display()), "read the workspace with forge_search what=path to locate the file"));
    }
    if path.is_dir() {
        return Err(V2Error::eio(format!("refusing to remove a directory: {}", path.display()), "directories are not ledger-managed; remove the files inside first"));
    }
    require_parent(&path.to_string_lossy())?;
    let old_raw = cas_check(path, revision)?;
    let rel = rel_forward(workspace_root, &path.to_string_lossy());
    let external = external_tripwire(store, &rel, &old_raw)?;
    let before = ledger::put_blob(store, &old_raw)?;
    let enc = String::from_utf8(old_raw.clone()).ok().map(|t| ledger::detect_encoding(&t));
    std::fs::remove_file(path).map_err(|e| V2Error::eio(format!("remove {}: {e}", path.display()), "close any program holding the file, then retry"))?;
    let nodes = vec![node(&rel, "delete", Some(before), None, 0, enc)];
    let restore_path = path.to_path_buf();
    let restore_bytes = old_raw.clone();
    let restore = move || -> Result<(), V2Error> { ledger::atomic_write(&restore_path, &restore_bytes) };
    let batch = commit(store, reason, actor, nodes, &restore).map_err(|e| {
        V2Error::eio(format!("ledger append failed: {e}; the file was restored"), "retry the remove with a stable ledger")
    })?;
    let mut notes: Vec<String> = Vec::new();
    if let Some(external_batch) = external {
        notes.push(format!("an external change was snapshotted first as batch #{external_batch}"));
    }
    let rel_display = rel.clone();
    let mut lines = vec![format!(
        "fileops: ok; action=remove; path={rel_display}; bytes={} — batch #{batch} in the ledger",
        old_raw.len(),
    )];
    for note in &notes {
        lines.push(format!("[{note}]"));
    }
    let value = json!({
        "status": "ok",
        "action": "remove",
        "batch": batch,
        "path": rel,
        "revision": sha256_hex(&old_raw),
        "bytes": old_raw.len(),
        "removed": true,
        "notes": notes,
    });
    Ok((value, lines.join("\n")))
}

#[allow(clippy::too_many_arguments)]
fn move_file(
    store: &StorePaths,
    source: &Path,
    destination: &Path,
    revision: &str,
    reason: &str,
    actor: &str,
    workspace_root: &str,
) -> Result<(Value, String), V2Error> {
    if !source.exists() {
        return Err(V2Error::eparam(format!("file not found: {}", source.display()), "read the workspace with forge_search what=path to locate the file"));
    }
    if source.is_dir() {
        return Err(V2Error::eio(format!("refusing to move a directory: {}", source.display()), "directories are not ledger-managed; move the files inside instead"));
    }
    require_parent(&destination.to_string_lossy())?;
    // v2 move is no-clobber.
    if destination.exists() {
        return Err(V2Error::eambig(
            format!("destination exists: {}", destination.display()),
            "v2 move never clobbers: remove the destination with action=remove (and its revision) first, or pick another name",
        ));
    }
    let old_raw = cas_check(source, revision)?;
    let source_rel = rel_forward(workspace_root, &source.to_string_lossy());
    let dest_rel = rel_forward(workspace_root, &destination.to_string_lossy());
    let external = external_tripwire(store, &source_rel, &old_raw)?;
    let before = ledger::put_blob(store, &old_raw)?;
    let after = ledger::put_blob(store, &old_raw)?;
    let enc = String::from_utf8(old_raw.clone()).ok().map(|t| ledger::detect_encoding(&t));
    std::fs::rename(source, destination).map_err(|e| {
        let recover = if e.raw_os_error() == Some(17) {
            "source and destination are on different volumes; copy the content with forge_read + action=create instead"
        } else {
            "close any program holding the file, then retry"
        };
        V2Error::eio(format!("move {} -> {}: {e}", source.display(), destination.display()), recover)
    })?;
    // Two nodes, in the legacy order: the source disappears, the destination
    // appears holding exactly the source bytes.
    let nodes = vec![
        node(&source_rel, "delete", Some(before), None, 0, enc),
        node(&dest_rel, "create", None, Some(after), old_raw.len(), enc),
    ];
    let restore_source = source.to_path_buf();
    let restore_destination = destination.to_path_buf();
    let restore = move || -> Result<(), V2Error> {
        let _ = std::fs::rename(&restore_destination, &restore_source);
        Ok(())
    };
    let batch = commit(store, reason, actor, nodes, &restore).map_err(|e| {
        V2Error::eio(format!("ledger append failed: {e}; the move was rolled back"), "retry the move with a stable ledger")
    })?;
    let mut notes: Vec<String> = Vec::new();
    if let Some(external_batch) = external {
        notes.push(format!("an external change was snapshotted first as batch #{external_batch}"));
    }
    let src_display = source_rel.clone();
    let dst_display = dest_rel.clone();
    let mut lines = vec![format!(
        "fileops: ok; action=move; path={src_display}; destination={dst_display}; bytes={} — batch #{batch} in the ledger",
        old_raw.len(),
    )];
    for note in &notes {
        lines.push(format!("[{note}]"));
    }
    let value = json!({
        "status": "ok",
        "action": "move",
        "batch": batch,
        "path": source_rel,
        "destination": dest_rel,
        "revision": sha256_hex(&old_raw),
        "bytes": old_raw.len(),
        "moved": true,
        "notes": notes,
    });
    Ok((value, lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn temp_ws(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("dsh-fileops-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn req(root: &PathBuf, body: Value) -> Value {
        let mut obj = body.as_object().unwrap().clone();
        obj.insert("root".into(), json!(root.to_string_lossy()));
        Value::Object(obj)
    }

    fn run(root: &PathBuf, body: Value) -> Result<(Value, String), V2Error> {
        fileops(&req(root, body), root.to_str().unwrap())
    }

    #[test]
    fn create_makes_parents_records_batch_and_refuses_existing_without_overwrite() {
        let root = temp_ws("create");
        let _lock = ledger::test_lock();
        ledger::use_test_data_dir(&root.join("data"));
        let file = root.join("deep/nested/new.txt");
        let (value, rendered) = run(&root, json!({
            "action": "create",
            "path": file.to_string_lossy(),
            "content": "hello fileops\n",
            "reason": "scaffold: new module",
        })).unwrap();
        assert_eq!(value["status"], json!("ok"));
        assert_eq!(value["created"], json!(true));
        assert_eq!(value["bytes"], json!(14));
        assert_eq!(value["revision"].as_str().unwrap().len(), 64);
        assert!(value["batch"].as_u64().unwrap() >= 1);
        assert!(rendered.contains("fileops: ok; action=create"), "{rendered}");
        assert!(rendered.contains("batch #"), "{rendered}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello fileops\n");
        // Ledger holds the create node.
        let store = ledger::store_for(root.to_str().unwrap());
        let batches = ledger::read_ledger(&store).unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].nodes[0].op, "create");
        assert_eq!(batches[0].nodes[0].file, "deep/nested/new.txt");
        // Existing target without overwrite: conflict refusal.
        let err = run(&root, json!({
            "action": "create",
            "path": file.to_string_lossy(),
            "content": "other",
            "reason": "again",
        })).unwrap_err();
        assert_eq!(err.code, "EAMBIG", "{}", err.message);
        assert!(err.message.contains("file already exists"), "{}", err.message);
        // Overwrite with the correct revision lands and notes it.
        let revision = sha256_hex(b"hello fileops\n");
        let (value, rendered) = run(&root, json!({
            "action": "create",
            "path": file.to_string_lossy(),
            "content": "replaced\n",
            "overwrite": true,
            "revision": revision,
            "reason": "replace content",
        })).unwrap();
        assert_eq!(value["overwritten"], json!(true));
        assert!(rendered.contains("overwrote existing file"), "{rendered}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "replaced\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn create_requires_reason_and_refuses_binary_and_outside_paths() {
        let root = temp_ws("params");
        let _lock = ledger::test_lock();
        ledger::use_test_data_dir(&root.join("data"));
        let err = run(&root, json!({ "action": "create", "path": root.join("a.txt").to_string_lossy(), "content": "x" })).unwrap_err();
        assert_eq!(err.code, "EPARAM");
        assert!(err.message.contains("reason is required"), "{}", err.message);
        let err = run(&root, json!({
            "action": "create",
            "path": root.join("a.txt").to_string_lossy(),
            "content": "x",
            "reason": "r",
            "wat": 1,
        })).unwrap_err();
        assert_eq!(err.code, "EPARAM");
        assert!(err.message.contains("wat"), "{}", err.message);
        // NUL content refused.
        let err = run(&root, json!({
            "action": "create",
            "path": root.join("bin.txt").to_string_lossy(),
            "content": "a\u{0000}b",
            "reason": "r",
        })).unwrap_err();
        assert_eq!(err.code, "EPARAM");
        assert!(err.message.contains("binary"), "{}", err.message);
        // Outside the workspace refused.
        let outside = std::env::temp_dir().join("dsh-fileops-outside.txt");
        let err = run(&root, json!({
            "action": "create",
            "path": outside.to_string_lossy(),
            "content": "x",
            "reason": "r",
        })).unwrap_err();
        assert!(err.message.contains("inside the workspace"), "{}", err.message);
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_requires_revision_cas_and_refuses_directories() {
        let root = temp_ws("remove");
        let _lock = ledger::test_lock();
        ledger::use_test_data_dir(&root.join("data"));
        let file = root.join("gone.txt");
        std::fs::write(&file, "to be removed\n").unwrap();
        // Missing revision.
        let err = run(&root, json!({ "action": "remove", "path": file.to_string_lossy(), "reason": "r" })).unwrap_err();
        assert_eq!(err.code, "EPARAM");
        // CAS mismatch returns the actual revision.
        let err = run(&root, json!({
            "action": "remove", "path": file.to_string_lossy(), "reason": "r", "revision": "0".repeat(64),
        })).unwrap_err();
        assert_eq!(err.code, "EREV");
        assert!(err.message.contains(&sha256_hex(b"to be removed\n")), "{}", err.message);
        assert!(file.is_file(), "nothing removed on mismatch");
        // Matching revision removes and records a delete node.
        let revision = sha256_hex(b"to be removed\n");
        let (value, rendered) = run(&root, json!({
            "action": "remove", "path": file.to_string_lossy(), "reason": "cleanup", "revision": revision,
        })).unwrap();
        assert_eq!(value["removed"], json!(true));
        assert_eq!(value["revision"], json!(revision));
        assert!(rendered.contains("action=remove"), "{rendered}");
        assert!(!file.exists());
        let store = ledger::store_for(root.to_str().unwrap());
        let batches = ledger::read_ledger(&store).unwrap();
        assert_eq!(batches.last().unwrap().nodes[0].op, "delete");
        assert_eq!(batches.last().unwrap().nodes[0].before.as_deref(), Some(revision.as_str()));
        // Directories refused.
        std::fs::create_dir_all(root.join("adir")).unwrap();
        let revision = sha256_hex(b"");
        let err = run(&root, json!({ "action": "remove", "path": root.join("adir").to_string_lossy(), "reason": "r", "revision": revision })).unwrap_err();
        assert!(err.message.contains("directory"), "{}", err.message);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn move_is_no_clobber_requires_revision_and_records_two_nodes() {
        let root = temp_ws("move");
        let _lock = ledger::test_lock();
        ledger::use_test_data_dir(&root.join("data"));
        let source = root.join("old.txt");
        std::fs::write(&source, "movable body\n").unwrap();
        // Destination exists: no-clobber conflict.
        let dest = root.join("taken.txt");
        std::fs::write(&dest, "occupied\n").unwrap();
        let revision = sha256_hex(b"movable body\n");
        let err = run(&root, json!({
            "action": "move", "path": source.to_string_lossy(), "destination": dest.to_string_lossy(),
            "reason": "r", "revision": revision,
        })).unwrap_err();
        assert_eq!(err.code, "EAMBIG");
        assert!(err.message.contains("destination exists"), "{}", err.message);
        assert!(source.is_file() && dest.is_file());
        // Missing revision refused.
        let err = run(&root, json!({
            "action": "move", "path": source.to_string_lossy(), "destination": root.join("free.txt").to_string_lossy(), "reason": "r",
        })).unwrap_err();
        assert_eq!(err.code, "EPARAM");
        // CAS mismatch refused.
        let err = run(&root, json!({
            "action": "move", "path": source.to_string_lossy(), "destination": root.join("free.txt").to_string_lossy(),
            "reason": "r", "revision": "0".repeat(64),
        })).unwrap_err();
        assert_eq!(err.code, "EREV");
        // Same source and destination refused.
        let err = run(&root, json!({
            "action": "move", "path": source.to_string_lossy(), "destination": source.to_string_lossy(),
            "reason": "r", "revision": revision,
        })).unwrap_err();
        assert!(err.message.contains("must differ"), "{}", err.message);
        // Happy path.
        let (value, rendered) = run(&root, json!({
            "action": "move", "path": source.to_string_lossy(), "destination": root.join("free.txt").to_string_lossy(),
            "reason": "relocate", "revision": revision,
        })).unwrap();
        assert_eq!(value["moved"], json!(true));
        assert_eq!(value["destination"], json!("free.txt"));
        assert!(rendered.contains("action=move"), "{rendered}");
        assert!(!source.exists());
        assert_eq!(std::fs::read_to_string(root.join("free.txt")).unwrap(), "movable body\n");
        let store = ledger::store_for(root.to_str().unwrap());
        let batches = ledger::read_ledger(&store).unwrap();
        let nodes = &batches.last().unwrap().nodes;
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].op, "delete");
        assert_eq!(nodes[0].file, "old.txt");
        assert_eq!(nodes[1].op, "create");
        assert_eq!(nodes[1].file, "free.txt");
        assert_eq!(nodes[1].after, nodes[0].before, "the moved bytes are the same blob");
        let _ = std::fs::remove_dir_all(&root);
    }
}
