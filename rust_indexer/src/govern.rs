//! Governance backend (protocol v2): history, rollback, trace, project and
//! discover — the forge_govern discovery package's server side (spec §2).
//!
//! Minimal v1 scope: history filters over the legacy ledger format, rollback
//! via content-addressed blobs (dry run default), trace's dependencies view
//! over the existing facts module, and a project store compatible with
//! src/projects.ts (`projects.json` beside the ledger).

use crate::budget::V2Error;
use crate::edit_v2::diff_hunks;
use crate::guard::sha256_hex;
use crate::lang::detect_lang;
use crate::ledger::{self, append_batch, atomic_write, get_blob, put_blob, read_ledger};
use crate::ledger::{LedgerNode, StorePaths};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn rel_forward(workspace: &str, abs: &str) -> String {
    let normalized = abs.replace('\\', "/");
    if workspace.is_empty() { return normalized; }
    if let Ok(relative) = Path::new(abs).strip_prefix(Path::new(workspace)) {
        return relative.to_string_lossy().replace('\\', "/");
    }
    #[cfg(windows)]
    {
        let root = workspace.replace('\\', "/");
        let prefix = format!("{}/", root.trim_end_matches('/'));
        if normalized.get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(&prefix)) {
            return normalized[prefix.len()..].to_string();
        }
    }
    normalized
}

// ---------------------------------------------------------------------------
// history
// ---------------------------------------------------------------------------

pub fn history(req: &Value, workspace_root: &str) -> Result<(Value, String), V2Error> {
    let store = ledger::store_for(workspace_root);
    if !store.ledger_file.exists() {
        return Ok((
            json!({ "items": [], "notes": [format!("no ledger yet for this workspace ({})", store.dir.display())] }),
            format!("no ledger yet for this workspace ({})", store.dir.display()),
        ));
    }
    // batch=N returns that batch's snapshot diffs instead of a listing.
    if let Some(batch_id) = req.get("batch").and_then(Value::as_u64) {
        for key in ["pathContains", "keyword", "actor", "kind", "limit"] {
            if req.get(key).is_some() {
                return Err(V2Error::eparam("batch is exclusive with listing filters", "drop the filters or the batch selector"));
            }
        }
        return batch_diff(&store, batch_id);
    }
    let filter = ledger::HistoryFilter {
        path: req.get("pathContains").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()),
        keyword: req.get("keyword").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()),
        actor: req.get("actor").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()),
        kind: req.get("kind").and_then(Value::as_str),
        limit: req.get("limit").and_then(Value::as_u64).unwrap_or(20).clamp(1, 100) as usize,
    };
    let batches = ledger::search_history(&store, &filter)?;
    let items: Vec<Value> = batches
        .iter()
        .map(|b| {
            json!({
                "batch": b.id,
                "ts": b.ts,
                "kind": b.kind,
                "actor": b.actor,
                "reason": b.reason,
                "reverted": b.reverted,
                "files": b.nodes.iter().map(|n| format!("{} ({}, {}B)", n.file, n.op, n.bytes)).collect::<Vec<_>>(),
            })
        })
        .collect();
    let lines: Vec<String> = batches
        .iter()
        .map(|b| {
            format!(
                "#{} {} {} by {} — {}\n    {}",
                b.id,
                iso_ms(b.ts),
                b.kind,
                b.actor,
                b.reason,
                b.nodes.iter().map(|n| format!("{} ({}, {}B)", n.file, n.op, n.bytes)).collect::<Vec<_>>().join(", "),
            )
        })
        .collect();
    Ok((json!({ "items": items, "notes": [] }), if lines.is_empty() { "no ledger entries matched".to_string() } else { lines.join("\n") }))
}

/// One batch's node diffs (history batch= view), rendered as hunks.
fn batch_diff(store: &StorePaths, batch_id: u64) -> Result<(Value, String), V2Error> {
    let batches = read_ledger(store)?;
    let Some(batch) = batches.iter().find(|b| b.id == batch_id) else {
        return Err(V2Error::eparam(format!("batch {batch_id} not found"), "use history to list ledger batches"));
    };
    let mut hunks_value: Vec<Value> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    for node in &batch.nodes {
        let before = node.before.as_deref().and_then(|id| get_blob(store, id));
        let after = node.after.as_deref().and_then(|id| get_blob(store, id));
        let decode = |bytes: &Option<Vec<u8>>| -> Option<String> {
            let bytes = bytes.as_ref()?;
            if bytes.contains(&0) { return None; }
            String::from_utf8(bytes.clone()).ok()
        };
        let header = format!("b{}:n{} {} {} -> {}", batch.id, "", node.file,
            node.before.as_deref().unwrap_or("absent"), node.after.as_deref().unwrap_or("absent"));
        let (hunks, coarse) = match (decode(&before), decode(&after)) {
            (Some(a), Some(b)) => diff_hunks(&a, &b),
            (None, Some(b)) => diff_hunks("", &b),
            (Some(a), None) => diff_hunks(&a, ""),
            _ => (Vec::new(), false),
        };
        let _ = coarse;
        for hunk in &hunks {
            hunks_value.push(json!({ "path": node.file, "header": hunk.header, "lines": hunk.lines.clone() }));
            lines.push(format!("{header} {}", hunk.header));
            for line in &hunk.lines {
                lines.push(format!("{}{}", line["kind"].as_str().unwrap_or(" "), line["text"].as_str().unwrap_or("")));
            }
        }
        if hunks.is_empty() {
            lines.push(format!("{header} (no textual change or binary)"));
        }
    }
    Ok((json!({ "hunks": hunks_value, "total": hunks_value.len(), "complete": true }), lines.join("\n")))
}

// ---------------------------------------------------------------------------
// rollback
// ---------------------------------------------------------------------------

/// Exactly one of batch / latest=true / throughBatch (src/tools-edit.ts).
struct RollbackTarget {
    label: String,
    /// Files to restore: rel -> before-blob of the target state (None = delete).
    nodes: Vec<(String, Option<String>)>,
    reverted: Option<u64>,
}

fn rollback_target(store: &StorePaths, req: &Value) -> Result<RollbackTarget, V2Error> {
    let batches = read_ledger(store)?;
    let path_filter = req.get("path").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    if let Some(boundary) = req.get("throughBatch") {
        let boundary = boundary.as_u64().ok_or_else(|| V2Error::eparam("throughBatch must be a nonnegative integer", "0 means the initial state"))?;
        let last = batches.last().map(|b| b.id).unwrap_or(0);
        if boundary > last {
            return Err(V2Error::eparam("throughBatch must be an existing ledger boundary or 0", format!("the ledger ends at batch #{last}")));
        }
        // State at the boundary, then every later change applied on top.
        let mut at_boundary: std::collections::HashMap<String, Option<String>> = std::collections::HashMap::new();
        for batch in batches.iter().filter(|b| b.id <= boundary) {
            for node in &batch.nodes {
                at_boundary.insert(node.file.clone(), node.after.clone());
            }
        }
        let mut selected: std::collections::HashMap<String, Option<String>> = std::collections::HashMap::new();
        for batch in batches.iter().filter(|b| b.id > boundary && b.kind != "project") {
            for node in &batch.nodes {
                if let Some(filter) = path_filter {
                    if !node.file.contains(filter) { continue; }
                }
                selected.entry(node.file.clone()).or_insert_with(|| {
                    at_boundary.get(&node.file).cloned().unwrap_or_else(|| {
                        if node.op == "external" { node.after.clone() } else { node.before.clone() }
                    })
                });
            }
        }
        let nodes: Vec<(String, Option<String>)> = selected.into_iter().collect();
        if nodes.is_empty() {
            return Err(V2Error::eparam("no nodes changed after that boundary", "check the boundary and path filter"));
        }
        return Ok(RollbackTarget {
            label: format!("through batch #{boundary}"),
            nodes,
            reverted: None,
        });
    }
    let target = if req.get("latest").and_then(Value::as_bool).unwrap_or(false) {
        batches.iter().filter(|b| b.kind != "project").next_back()
    } else {
        let id = req
            .get("batch")
            .and_then(Value::as_u64)
            .ok_or_else(|| V2Error::eparam("provide exactly one of batch, latest=true or throughBatch", "pick one selector"))?;
        batches.iter().find(|b| b.id == id)
    };
    let Some(target) = target else {
        return Err(V2Error::eparam(
            format!("batch not found: {}", req.get("batch").map(|v| v.to_string()).unwrap_or_default()),
            "use history to list ledger batches",
        ));
    };
    let nodes: Vec<(String, Option<String>)> = target
        .nodes
        .iter()
        .filter(|n| path_filter.is_none_or(|f| n.file.contains(f)))
        .map(|n| {
            // A rollback restores the node's BEFORE snapshot; an external
            // marker has no before snapshot, so its after blob is the best
            // available restore point.
            let before = if n.op == "external" { n.after.clone() } else { n.before.clone() };
            (n.file.clone(), before)
        })
        .collect();
    if nodes.is_empty() {
        return Err(V2Error::eparam(
            format!("batch #{} has no nodes matching path={}", target.id, path_filter.unwrap_or("")),
            "widen or drop the path filter",
        ));
    }
    Ok(RollbackTarget { label: format!("batch #{}", target.id), nodes, reverted: Some(target.id) })
}

/// Plan the rollback: per file, restore/delete/skip with detail.
/// Returns (rel, action, detail, bytes) — bytes empty for delete.
fn rollback_plan(store: &StorePaths, target: &RollbackTarget) -> Result<Vec<(String, String, String, Vec<u8>)>, V2Error> {
    let mut plan = Vec::new();
    for (rel, before_blob) in &target.nodes {
        let abs = Path::new(&store.root).join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        let exists = abs.is_file();
        let Some(blob) = before_blob else {
            plan.push((rel.clone(), "delete".into(), format!("file absent in {} snapshot", target.label), Vec::new()));
            continue;
        };
        let Some(bytes) = get_blob(store, blob) else {
            return Err(V2Error::eio(
                format!("snapshot blob for {rel} is missing — was the store pruned?"),
                "the history entry cannot be restored; the ledger row stays as evidence",
            ));
        };
        let same = exists && std::fs::read(&abs).map(|current| sha256_hex(&current) == blob.as_str()).unwrap_or(false);
        let action = if same { "skip" } else { "restore" };
        plan.push((rel.clone(), action.to_string(), format!("restore {}B {} snapshot", bytes.len(), target.label), bytes));
    }
    Ok(plan)
}

pub fn rollback(req: &Value, workspace_root: &str) -> Result<(Value, String), V2Error> {
    let reason = req.get("reason").and_then(Value::as_str).map(str::trim).unwrap_or("");
    let dry_run = req.get("dryRun").and_then(Value::as_bool).unwrap_or(true);
    let actor = req.get("actor").and_then(Value::as_str).unwrap_or("unknown").to_string();
    // revisionGuard: refuse when any listed path moved since the caller read it.
    if let Some(guard) = req.get("revisionGuard").and_then(Value::as_array) {
        let mut mismatches = Vec::new();
        for entry in guard {
            let path = entry["path"].as_str().unwrap_or("");
            let expected = entry["sha256"].as_str().unwrap_or("");
            if path.is_empty() { continue; }
            let actual = std::fs::read(path).ok().map(|b| sha256_hex(&b));
            if actual.as_deref() != Some(expected) {
                mismatches.push(json!({ "path": path, "expected": expected, "actual": actual }));
            }
        }
        if !mismatches.is_empty() {
            return Err(V2Error::erev(
                format!("revisionGuard failed for {} file(s)", mismatches.len()),
                "re-read the files and update the guard, or drop revisionGuard",
            ));
        }
    }
    let store = ledger::store_for(workspace_root);
    if !store.ledger_file.exists() {
        return Err(V2Error::eparam(format!("no ledger for this workspace ({}) — nothing to roll back", store.dir.display()), "edits must be recorded before rollback"));
    }
    let target = rollback_target(&store, req)?;
    let plan = rollback_plan(&store, &target)?;
    let mut changes = Vec::new();
    let mut identities = Vec::new();
    for (rel, action, _, bytes) in &plan {
        let path = Path::new(&store.root).join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        let before = ledger::read_optional_file(&path)?;
        let after = if action == "delete" { None } else { Some(bytes.clone()) };
        identities.push((rel.clone(), action.clone(), before.as_ref().map(|value| sha256_hex(value)), after.as_ref().map(|value| sha256_hex(value))));
        if action != "skip" { changes.push(ledger::FileChange { path, before, after }); }
    }
    identities.sort_by(|a, b| a.0.cmp(&b.0));
    let plan_revision = sha256_hex(serde_json::to_vec(&json!([store.root, target.label, identities])).unwrap().as_slice());
    if let Some(expected) = req.get("expectedPlan") {
        if expected.as_str() != Some(plan_revision.as_str()) {
            return Err(V2Error::erev("rollback plan changed since preview", "preview the rollback again before executing"));
        }
    }
    let items: Vec<Value> = plan
        .iter()
        .map(|(rel, action, detail, bytes)| {
            json!({ "file": rel, "action": action, "detail": if bytes.is_empty() { detail.clone() } else { format!("{detail}") } })
        })
        .collect();
    let mut lines = Vec::new();
    if dry_run {
        lines.push(format!("rollback plan (dry run — re-send with dryRun: false to execute) for {}", target.label));
        for (rel, action, detail, _) in &plan {
            lines.push(format!("  {} {} — {detail}", action.to_uppercase(), rel));
        }
        lines.push("[current content will be snapshotted before any write]".to_string());
        let value = json!({ "status": "plan", "dryRun": true, "target": target.label, "items": items, "planRevision": plan_revision });
        return Ok((value, lines.join("\n")));
    }
    // Prepare snapshots, then publish files and the ledger as one recoverable transaction.
    let written = changes.len();
    let batch = ledger::with_file_transaction(&changes, |transaction| {
        let mut nodes = Vec::new();
        for ((rel, action, _, bytes), change) in plan.iter().filter(|(_, action, _, _)| action != "skip").zip(&changes) {
            let before = change.before.as_ref().map(|value| put_blob(&store, value)).transpose()?;
            let after = change.after.as_ref().map(|value| put_blob(&store, value)).transpose()?;
            let enc = change.before.as_ref().and_then(|value| String::from_utf8(value.clone()).ok()).map(|text| ledger::detect_encoding(&text));
            nodes.push(LedgerNode {
                file: rel.clone(), op: if action == "delete" { "delete".into() } else { "update".into() },
                before, after, bytes: bytes.len() as u64,
                eol: enc.map(|value| value.eol.to_string()).unwrap_or_else(|| "LF".into()),
                bom: enc.map(|value| value.bom).unwrap_or(false),
            });
        }
        for index in 0..changes.len() { transaction.apply(index)?; }
        append_batch(&store, "rollback", reason, &actor, target.reverted, nodes)
    })?;
    lines.push(format!(
        "rolled back {} — {} file(s) written; recorded as batch #{}",
        target.label, written, batch.id,
    ));
    for (rel, action, detail, _) in &plan {
        lines.push(format!("  {} {} — {detail}", action.to_uppercase(), rel));
    }
    Ok((
        json!({ "status": "applied", "dryRun": false, "revertedBatch": target.reverted, "newBatch": batch.id, "items": items, "planRevision": plan_revision }),
        lines.join("\n"),
    ))
}

// ---------------------------------------------------------------------------
// trace (minimal v1: dependencies view over the facts module)
// ---------------------------------------------------------------------------

/// Resolve one import spec against the importing file's directory.
fn resolve_spec(from_dir: &Path, spec: &str, language: &str) -> Option<PathBuf> {
    let relative = spec.starts_with('.');
    let spec = spec.strip_prefix("./").unwrap_or(spec);
    let candidates: Vec<PathBuf> = if relative {
        let base = from_dir.join(spec.replace('/', std::path::MAIN_SEPARATOR_STR));
        let mut list = Vec::new();
        for ext in ["ts", "tsx", "js", "mjs", "cjs", "jsx", "py", "rs", "lua", "java", "c", "cpp", "h", "hpp", "go", "cs"] {
            list.push(base.with_extension(ext));
        }
        list.push(base.join("mod.rs"));
        list.push(base.join("index.ts"));
        list.push(base.join("index.js"));
        list.push(base.join("__init__.py"));
        list
    } else if language == "rust" && !spec.contains("::") {
        let base = from_dir.join(spec.replace('/', std::path::MAIN_SEPARATOR_STR));
        vec![base.with_extension("rs"), base.join("mod.rs")]
    } else {
        Vec::new()
    };
    candidates.into_iter().find(|p| p.is_file())
}

pub fn trace(req: &Value, workspace_root: &str) -> Result<(Value, String), V2Error> {
    let view = req.get("view").and_then(Value::as_str).unwrap_or("dependencies");
    if view != "dependencies" {
        return Err(V2Error::eparam(
            format!("trace view \"{view}\" is not in the minimal v1 set"),
            "dependencies is available; impact/ipc/exposes/ffi need the full trace surface",
        ));
    }
    let files: Vec<String> = req
        .get("files")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
        .unwrap_or_default();
    if files.is_empty() {
        return Err(V2Error::eparam("files is required for trace", "list the files to trace (absolute paths)"));
    }
    let root = PathBuf::from(workspace_root);
    let mut rows: Vec<Value> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    for file in &files {
        let Ok(bytes) = std::fs::read(file) else {
            return Err(V2Error::eio(format!("cannot read {file}"), "check the path exists"));
        };
        let Some(language) = detect_lang(file).filter(|l| crate::lang::supported(l) && crate::facts::supports_trace_facts(l)) else {
            rows.push(json!({ "path": rel_forward(workspace_root, file), "lang": null, "imports": [], "error": "unsupported trace language" }));
            lines.push(format!("{}: unsupported trace language", rel_forward(workspace_root, file)));
            continue;
        };
        let text = crate::read_v2::normalize(&String::from_utf8_lossy(&bytes));
        let Some((facts, partial)) = crate::facts::trace_facts(&text, language) else {
            rows.push(json!({ "path": rel_forward(workspace_root, file), "lang": language, "imports": [], "error": "extraction declined" }));
            continue;
        };
        let from_dir = Path::new(file).parent().map(Path::to_path_buf).unwrap_or_else(|| root.clone());
        let mut imports: Vec<Value> = Vec::new();
        // Source languages report a `modules` array; the JS family reports
        // imports/requires rows with the same spec/line fields.
        let fact_rows: Vec<&Value> = facts["modules"]
            .as_array()
            .map(|rows| rows.iter().collect())
            .or_else(|| {
                let mut rows: Vec<&Value> = Vec::new();
                for key in ["imports", "requires"] {
                    if let Some(list) = facts[key].as_array() {
                        rows.extend(list.iter());
                    }
                }
                if rows.is_empty() { None } else { Some(rows) }
            })
            .unwrap_or_default();
        for row in fact_rows {
            let Some(spec) = row["spec"].as_str() else { continue };
            let resolved = resolve_spec(&from_dir, spec, language)
                .map(|p| rel_forward(workspace_root, &p.to_string_lossy()));
            imports.push(json!({ "line": row["line"], "spec": spec, "resolved": resolved }));
        }
        let rel = rel_forward(workspace_root, file);
        lines.push(format!("{rel} ({}{})", language, if partial { ", partial parse" } else { "" }));
        for import in &imports {
            match import["resolved"].as_str() {
                Some(resolved) => lines.push(format!("  {} -> {}", import["spec"].as_str().unwrap_or(""), resolved)),
                None => lines.push(format!("  {} (unresolved)", import["spec"].as_str().unwrap_or(""))),
            }
        }
        if imports.is_empty() {
            lines.push("  (no imports found)".to_string());
        }
        rows.push(json!({ "path": rel, "lang": language, "imports": imports, "partial": partial }));
    }
    Ok((json!({ "files": rows, "view": view }), lines.join("\n")))
}

// ---------------------------------------------------------------------------
// project (create / task / list, legacy projects.json layout)
// ---------------------------------------------------------------------------

fn project_file(store: &StorePaths) -> PathBuf {
    store.dir.join("projects.json")
}

fn load_projects(store: &StorePaths) -> Value {
    let Ok(raw) = std::fs::read_to_string(project_file(store)) else {
        return json!({ "version": 1, "workspace": store.root, "projects": [] });
    };
    serde_json::from_str(&raw).unwrap_or_else(|_| json!({ "version": 1, "workspace": store.root, "projects": [] }))
}

fn save_projects(store: &StorePaths, state: &Value) -> Result<(), V2Error> {
    atomic_write(&project_file(store), state.to_string().as_bytes())
}

pub fn project(req: &Value, workspace_root: &str) -> Result<(Value, String), V2Error> {
    let action = req.get("action").and_then(Value::as_str).unwrap_or("");
    let store = ledger::store_for(workspace_root);
    match action {
        "create" => {
            let name = req.get("name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
                .ok_or_else(|| V2Error::eparam("project create requires name", "pass a nonempty name"))?;
            let mut state = load_projects(&store);
            let now = ledger::now_ms();
            let id = format!("p{}", &ledger::ticket_counter()[..16]);
            let project = json!({
                "id": id, "name": name, "workspace": store.root, "status": "active",
                "createdAt": now, "updatedAt": now, "revision": 1, "tasks": [], "links": [], "reports": [],
            });
            state["projects"].as_array_mut().unwrap().push(project.clone());
            ledger::ensure_workspace_meta(&store)?;
            save_projects(&store, &state)?;
            Ok((json!({ "project": project }), format!("project {id} created: {name}")))
        }
        "task" => {
            let project_id = req.get("projectId").and_then(Value::as_str).unwrap_or("");
            let mut state = load_projects(&store);
            let projects = state["projects"].as_array_mut().ok_or_else(|| V2Error::eio("project store corrupted", "repair projects.json"))?;
            let Some(project) = projects.iter_mut().find(|p| p["id"].as_str() == Some(project_id)) else {
                return Err(V2Error::eparam("project not found", "use project action=list to see ids"));
            };
            let now = ledger::now_ms();
            let lines: Vec<String>;
            if let Some(task_id) = req.get("taskId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                let updated_line;
                {
                    let tasks = project["tasks"].as_array_mut().unwrap();
                    let Some(task) = tasks.iter_mut().find(|t| t["id"].as_str() == Some(task_id)) else {
                        return Err(V2Error::eparam("task not found in project", "use project action=task without taskId to add one"));
                    };
                    if let Some(title) = req.get("title").and_then(Value::as_str) {
                        task["title"] = json!(title.trim());
                    }
                    if let Some(status) = req.get("status").and_then(Value::as_str) {
                        if !["pending", "doing", "done", "blocked"].contains(&status) {
                            return Err(V2Error::eparam("status must be pending, doing, done or blocked", "pick one of the four"));
                        }
                        task["status"] = json!(status);
                    }
                    if let Some(note) = req.get("note").and_then(Value::as_str) {
                        task["note"] = json!(note);
                    }
                    task["updatedAt"] = json!(now);
                    updated_line = format!("task {} updated ({}): {}", task_id, task["status"].as_str().unwrap_or(""), task["title"].as_str().unwrap_or(""));
                }
                project["revision"] = json!(project["revision"].as_u64().unwrap_or(1) + 1);
                project["updatedAt"] = json!(now);
                lines = vec![updated_line];
            } else {
                let title = req.get("title").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
                    .ok_or_else(|| V2Error::eparam("project task requires title (or taskId to update)", "pass title for a new task, or taskId to update one"))?;
                let status = req.get("status").and_then(Value::as_str).unwrap_or("pending");
                if !["pending", "doing", "done", "blocked"].contains(&status) {
                    return Err(V2Error::eparam("status must be pending, doing, done or blocked", "pick one of the four"));
                }
                let task_id = format!("t{}", &ledger::ticket_counter()[..16]);
                let task = json!({ "id": task_id, "title": title, "note": req.get("note").and_then(Value::as_str).unwrap_or(""), "status": status, "archived": false, "createdAt": now, "updatedAt": now });
                project["tasks"].as_array_mut().unwrap().push(task.clone());
                project["revision"] = json!(project["revision"].as_u64().unwrap_or(1) + 1);
                project["updatedAt"] = json!(now);
                lines = vec![format!("task {} added to project {}: {}", task_id, project_id, title)];
            }
            let project_value = project.clone();
            save_projects(&store, &state)?;
            Ok((json!({ "project": project_value }), lines.join("\n")))
        }
        "list" => {
            let query = req.get("query").and_then(Value::as_str).map(str::to_lowercase).unwrap_or_default();
            let state = load_projects(&store);
            let mut projects: Vec<Value> = state["projects"].as_array().cloned().unwrap_or_default();
            projects.sort_by_key(|p| std::cmp::Reverse(p["updatedAt"].as_u64().unwrap_or(0)));
            let kept: Vec<Value> = projects
                .into_iter()
                .filter(|p| {
                    query.is_empty()
                        || format!("{} {} {}", p["id"].as_str().unwrap_or(""), p["name"].as_str().unwrap_or(""), p["workspace"].as_str().unwrap_or(""))
                            .to_lowercase()
                            .contains(&query)
                })
                .collect();
            let lines: Vec<String> = kept
                .iter()
                .map(|p| {
                    format!(
                        "{} {} [{}] tasks={} updated={}",
                        p["id"].as_str().unwrap_or(""),
                        p["name"].as_str().unwrap_or(""),
                        p["status"].as_str().unwrap_or(""),
                        p["tasks"].as_array().map(|t| t.len()).unwrap_or(0),
                        iso_ms(p["updatedAt"].as_u64().unwrap_or(0)),
                    )
                })
                .collect();
            Ok((json!({ "projects": kept, "total": kept.len() }), if lines.is_empty() { "no projects".to_string() } else { lines.join("\n") }))
        }
        "get" => {
            let project_id = req.get("projectId").and_then(Value::as_str).unwrap_or("");
            let state = load_projects(&store);
            let Some(project) = state["projects"].as_array().and_then(|a| a.iter().find(|p| p["id"].as_str() == Some(project_id))) else {
                return Err(V2Error::eparam("project not found", "use project action=list to see ids"));
            };
            Ok((json!({ "project": project }), format!("{} [{}]", project["id"].as_str().unwrap_or(""), project["name"].as_str().unwrap_or(""))))
        }
        other => Err(V2Error::eparam(
            format!("unknown project action: {other}"),
            "the minimal set is create, task, list, get",
        )),
    }
}

// ---------------------------------------------------------------------------
// discover (the forge_govern discovery package directory, ≤1 KiB rendered)
// ---------------------------------------------------------------------------

pub fn discover(req: &Value, _workspace_root: &str) -> Result<(Value, String), V2Error> {
    let _ = req.get("query");
    let rendered = "\
forge_govern actions:
  history {pathContains?, batch?, limit?} — newest-first change history; batch=N returns that batch's snapshot diffs
  rollback {batch|latest:true|throughBatch:N, dryRun? (default true), reason, revisionGuard?:[{path,sha256}]} — restore snapshots, files created after the state are deleted
  trace {files:[...], view:'dependencies'} — module imports per file, resolved to workspace paths
  project {action:'create'|'task'|'list'|'get', name?/projectId?/taskId?/title?/status?/query?} — task store beside the ledger
  discover {query?} — this directory";
    let value = json!({
        "actions": [
            { "action": "history", "params": ["pathContains", "batch", "limit", "keyword", "actor", "kind"] },
            { "action": "rollback", "params": ["batch", "latest", "throughBatch", "dryRun", "reason", "revisionGuard", "path"] },
            { "action": "trace", "params": ["files", "view"], "views": ["dependencies"] },
            { "action": "project", "params": ["action", "name", "projectId", "taskId", "title", "status", "query"] },
            { "action": "discover", "params": ["query"] },
        ],
        "mount": "call forge_govern {action:'discover'} or make any governance call; the host mounts the full schema for the next turn",
    });
    Ok((value, rendered.to_string()))
}

fn iso_ms(ms: u64) -> String {
    // Compact ISO-like stamp without a full date library: seconds since epoch
    // converted via a minimal civil-from-days algorithm.
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mth = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mth <= 2 { y + 1 } else { y };
    format!("{y:04}-{mth:02}-{d:02} {h:02}:{m:02}:{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn temp_ws(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("dsh-govern-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn req(root: &PathBuf, body: Value) -> Value {
        let mut obj = body.as_object().unwrap().clone();
        obj.insert("root".into(), json!(root.to_string_lossy()));
        Value::Object(obj)
    }

    /// Pin the process-global data root under this test's directory; the
    /// returned guard holds the shared ledger lock for the whole test.
    fn pin_data(root: &PathBuf) -> std::sync::MutexGuard<'static, ()> {
        let guard = ledger::test_lock();
        ledger::use_test_data_dir(&root.join("data"));
        guard
    }

    fn seed_history(root: &PathBuf) -> (u64, u64) {
        let store = ledger::store_for(root.to_str().unwrap());
        let file = root.join("a.txt");
        std::fs::write(&file, "v1").unwrap();
        let b1 = crate::edit_tool::edit_for_test(&json!({
            "root": root.to_string_lossy(),
            "path": file.to_string_lossy(),
            "steps": [{ "start": 1, "text": "v2" }],
            "reason": "seed: first",
        }));
        assert!(b1.is_ok(), "{b1:?}");
        let b2 = crate::edit_tool::edit_for_test(&json!({
            "root": root.to_string_lossy(),
            "path": file.to_string_lossy(),
            "steps": [{ "start": 1, "text": "v3" }],
            "reason": "seed: second",
        }));
        assert!(b2.is_ok(), "{b2:?}");
        let batches = ledger::read_ledger(&store).unwrap();
        (batches[0].id, batches[1].id)
    }

    #[test]
    fn through_boundary_restores_untracked_preexisting_file_from_first_later_before() {
        let root = temp_ws("boundary-preexisting");
        let _pin = pin_data(&root);
        let preexisting = root.join("preexisting.txt");
        std::fs::write(&preexisting, "original").unwrap();
        crate::fileops::fileops(&json!({ "action": "create", "path": root.join("other.txt"), "content": "unrelated", "reason": "first batch" }), root.to_str().unwrap()).unwrap();
        let (edited, _) = crate::edit_tool::edit_for_test(&json!({ "root": root, "path": preexisting, "steps": [{ "find": "original", "replaceWith": "changed" }], "reason": "second batch" })).unwrap();
        assert_eq!(edited["batch"], 2);
        let (preview, _) = rollback(&json!({ "throughBatch": 1 }), root.to_str().unwrap()).unwrap();
        assert_eq!(preview["items"][0]["action"], "restore");
        rollback(&json!({ "throughBatch": 1, "dryRun": false, "expectedPlan": preview["planRevision"] }), root.to_str().unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&preexisting).unwrap(), "original");
        assert_eq!(std::fs::read_to_string(root.join("other.txt")).unwrap(), "unrelated");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rollback_expected_plan_refuses_disk_and_latest_target_drift() {
        let root = temp_ws("plan-revision");
        let _pin = pin_data(&root);
        seed_history(&root);
        let file = root.join("a.txt");
        let (preview, _) = rollback(&json!({ "latest": true }), root.to_str().unwrap()).unwrap();
        std::fs::write(&file, "external").unwrap();
        let request = json!({ "latest": true, "dryRun": false, "expectedPlan": preview["planRevision"] });
        assert_eq!(rollback(&request, root.to_str().unwrap()).unwrap_err().code, "EREV");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "external");
        std::fs::write(&file, "v3").unwrap();
        crate::fileops::fileops(&json!({ "action": "create", "path": root.join("new.txt"), "content": "new", "reason": "changed latest" }), root.to_str().unwrap()).unwrap();
        assert_eq!(rollback(&request, root.to_str().unwrap()).unwrap_err().code, "EREV");
        assert!(root.join("new.txt").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn rollback_ledger_failure_restores_current_bytes_and_preserves_history() {
        let root = temp_ws("rollback-ledger-failure");
        let _pin = pin_data(&root);
        let (batch, _) = seed_history(&root);
        let store = ledger::store_for(root.to_str().unwrap());
        let history_before = std::fs::read(&store.ledger_file).unwrap();
        let permissions = std::fs::metadata(&store.ledger_file).unwrap().permissions();
        let mut readonly = permissions.clone();
        readonly.set_readonly(true);
        std::fs::set_permissions(&store.ledger_file, readonly).unwrap();
        let result = rollback(&json!({ "batch": batch, "dryRun": false }), root.to_str().unwrap());
        std::fs::set_permissions(&store.ledger_file, permissions).unwrap();
        let error = result.unwrap_err();
        assert!(error.message.contains("restored 1"), "{error}");
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "v3");
        assert_eq!(std::fs::read(&store.ledger_file).unwrap(), history_before);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn history_lists_newest_first_and_batch_returns_diffs() {
        let root = temp_ws("history");
        let _pin = pin_data(&root);
        let (b1, b2) = seed_history(&root);
        let (value, rendered) = history(&req(&root, json!({})), root.to_str().unwrap()).unwrap();
        let items = value["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["reason"], json!("seed: second"), "newest first");
        assert!(rendered.contains(&format!("#{b2}")), "{rendered}");
        // pathContains filter.
        let (value, _) = history(&req(&root, json!({ "pathContains": "nomatch" })), root.to_str().unwrap()).unwrap();
        assert_eq!(value["items"].as_array().unwrap().len(), 0);
        // batch view returns hunks.
        let (value, rendered) = history(&req(&root, json!({ "batch": b1 })), root.to_str().unwrap()).unwrap();
        assert!(value["hunks"].as_array().unwrap().len() >= 1, "{rendered}");
        assert!(rendered.contains("-v1"), "{rendered}");
        assert!(rendered.contains("+v2"), "{rendered}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_dry_run_then_execute_restores_content() {
        let root = temp_ws("rollback");
        let _pin = pin_data(&root);
        let (b1, _b2) = seed_history(&root);
        let file = root.join("a.txt");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v3");
        // Dry run writes nothing.
        let (value, rendered) = rollback(&req(&root, json!({ "batch": b1, "reason": "undo" })), root.to_str().unwrap()).unwrap();
        assert_eq!(value["dryRun"], json!(true), "{rendered}");
        assert!(rendered.contains("dry run"), "{rendered}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v3");
        // Execute.
        let (value, rendered) = rollback(&req(&root, json!({ "batch": b1, "reason": "undo", "dryRun": false })), root.to_str().unwrap()).unwrap();
        assert_eq!(value["status"], json!("applied"), "{rendered}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v1");
        assert!(rendered.contains("RESTORE"), "{rendered}");
        // latest=true rolls back the rollback (redo).
        let (_value, _rendered) = rollback(&req(&root, json!({ "latest": true, "reason": "redo", "dryRun": false })), root.to_str().unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v3");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_revision_guard_refuses_drifted_paths() {
        let root = temp_ws("guard");
        let _pin = pin_data(&root);
        let (b1, _) = seed_history(&root);
        let file = root.join("a.txt");
        let err = rollback(&req(&root, json!({
            "batch": b1,
            "reason": "undo",
            "dryRun": false,
            "revisionGuard": [{ "path": file.to_string_lossy(), "sha256": "deadbeef" }],
        })), root.to_str().unwrap()).unwrap_err();
        assert_eq!(err.code, "EREV");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn trace_resolves_relative_imports() {
        let root = temp_ws("trace");
        let _pin = pin_data(&root);
        std::fs::write(root.join("main.ts"), "import { helper } from './helper';\nexport const x = helper();\n").unwrap();
        std::fs::write(root.join("helper.ts"), "export const helper = () => 1;\n").unwrap();
        let (value, rendered) = trace(&req(&root, json!({
            "files": [root.join("main.ts").to_string_lossy()],
            "view": "dependencies",
        })), root.to_str().unwrap()).unwrap();
        let row = &value["files"][0];
        assert_eq!(row["lang"], json!("typescript"));
        assert_eq!(row["imports"][0]["resolved"], json!("helper.ts"), "{rendered}");
        assert!(rendered.contains("./helper -> helper.ts"), "{rendered}");
        // Other views are refused in v1.
        let err = trace(&req(&root, json!({ "files": [root.join("main.ts").to_string_lossy()], "view": "impact" })), root.to_str().unwrap()).unwrap_err();
        assert_eq!(err.code, "EPARAM");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn project_create_task_list_roundtrip() {
        let root = temp_ws("project");
        let _lock = ledger::test_lock();
        ledger::use_test_data_dir(&root.join("data"));
        let (value, rendered) = project(&req(&root, json!({ "action": "create", "name": "ng rewrite" })), root.to_str().unwrap()).unwrap();
        let id = value["project"]["id"].as_str().unwrap().to_string();
        assert!(rendered.contains("created"), "{rendered}");
        let (value, _) = project(&req(&root, json!({ "action": "task", "projectId": id, "title": "ship v2", "status": "doing" })), root.to_str().unwrap()).unwrap();
        let task_id = value["project"]["tasks"][0]["id"].as_str().unwrap().to_string();
        let (value, rendered) = project(&req(&root, json!({ "action": "task", "projectId": id, "taskId": task_id, "status": "done" })), root.to_str().unwrap()).unwrap();
        assert_eq!(value["project"]["tasks"][0]["status"], json!("done"), "{rendered}");
        let (value, rendered) = project(&req(&root, json!({ "action": "list", "query": "rewrite" })), root.to_str().unwrap()).unwrap();
        assert_eq!(value["total"], json!(1));
        assert!(rendered.contains("ng rewrite"), "{rendered}");
        // Legacy layout: projects.json beside the ledger.
        let store = ledger::store_for(root.to_str().unwrap());
        assert!(store.dir.join("projects.json").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn discover_stays_under_a_kilobyte() {
        let root = temp_ws("discover");
        let (value, rendered) = discover(&req(&root, json!({})), root.to_str().unwrap()).unwrap();
        assert!(rendered.len() <= 1024, "{} bytes", rendered.len());
        assert_eq!(value["actions"].as_array().unwrap().len(), 5);
        let _ = std::fs::remove_dir_all(&root);
    }
}
