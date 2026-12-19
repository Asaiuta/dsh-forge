//! Governance backend (protocol v2): history, rollback and trace.
//!
//! Minimal v1 scope: history filters over the legacy ledger format, rollback
//! via content-addressed blobs (dry run default), and trace's dependencies
//! view over the existing facts module.

use crate::budget::V2Error;
use crate::edit_v2::diff_hunks;
use crate::guard::sha256_hex;
use crate::lang::detect_lang;
use crate::ledger::{self, get_blob, put_blob, read_ledger};
use crate::ledger::{LedgerNode, StorePaths};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn rel_forward(workspace: &str, abs: &str) -> String {
    let normalized = abs.replace('\\', "/");
    if workspace.is_empty() {
        return normalized;
    }
    if let Ok(relative) = Path::new(abs).strip_prefix(Path::new(workspace)) {
        return relative.to_string_lossy().replace('\\', "/");
    }
    #[cfg(windows)]
    {
        let root = workspace.replace('\\', "/");
        let prefix = format!("{}/", root.trim_end_matches('/'));
        if normalized
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(&prefix))
        {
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
    let root_session_id = req.get("rootSessionId").and_then(Value::as_str).map(str::trim).filter(|id| !id.is_empty())
        .ok_or_else(|| V2Error::eparam("session scope is required", "retry from the active DSH Agent session"))?;
    if !store.ledger_file.exists() {
        return Ok((
            json!({ "items": [], "notes": [format!("no ledger yet for this workspace ({})", store.dir.display())] }),
            format!("no ledger yet for this workspace ({})", store.dir.display()),
        ));
    }
    // batch=N returns that batch's snapshot diffs instead of a listing.
    if let Some(batch_id) = req.get("batch").and_then(Value::as_u64) {
        for key in [
            "pathContains",
            "keyword",
            "actor",
            "kind",
            "limit",
            "teamId",
            "teamTaskId",
            "agentName",
            "parentAgentName",
        ] {
            if req.get(key).is_some() {
                return Err(V2Error::eparam(
                    format!("batch is exclusive with listing parameter {key}"),
                    "use batch alone for snapshot diffs (omit limit and all filters); omit batch to list/filter batches",
                ));
            }
        }
        return batch_diff(&store, batch_id, root_session_id);
    }
    let filter = ledger::HistoryFilter {
        path: req
            .get("pathContains")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        keyword: req
            .get("keyword")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        actor: req
            .get("actor")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        team_id: req
            .get("teamId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        team_task_id: req
            .get("teamTaskId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        agent_name: req
            .get("agentName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        parent_agent_name: req
            .get("parentAgentName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        root_session_id: Some(root_session_id),
        kind: req.get("kind").and_then(Value::as_str),
        limit: req
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(20)
            .clamp(1, 100) as usize,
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
                "dsh": b.dsh,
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
                "#{} {} {} by {}{} — {}\n    {}",
                b.id,
                iso_ms(b.ts),
                b.kind,
                b.actor,
                b.dsh
                    .as_ref()
                    .map(|dsh| format!(
                        " [{}{}{}]",
                        dsh.agent_name,
                        dsh.team_id
                            .as_ref()
                            .map(|id| format!(" · team {id}"))
                            .unwrap_or_default(),
                        dsh.task
                            .as_ref()
                            .map(|task| format!(" · task {}", task.id))
                            .unwrap_or_default()
                    ))
                    .unwrap_or_default(),
                b.reason,
                b.nodes
                    .iter()
                    .map(|n| format!("{} ({}, {}B)", n.file, n.op, n.bytes))
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        })
        .collect();
    Ok((
        json!({ "items": items, "notes": [] }),
        if lines.is_empty() {
            "no ledger entries matched".to_string()
        } else {
            lines.join("\n")
        },
    ))
}

/// One batch's node diffs (history batch= view), rendered as hunks.
fn batch_diff(store: &StorePaths, batch_id: u64, root_session_id: &str) -> Result<(Value, String), V2Error> {
    let batches = read_ledger(store)?;
    let Some(batch) = batches.iter().find(|b| b.id == batch_id) else {
        return Err(V2Error::eparam(
            format!("batch {batch_id} not found"),
            "use history to list ledger batches",
        ));
    };
    let visible = batch.dsh.as_ref().is_some_and(|origin| {
        origin.root_session_id.as_deref().unwrap_or(&origin.session_id) == root_session_id
    });
    if !visible {
        return Err(V2Error::eparam(format!("batch {batch_id} not found"), "use history to list this session's ledger batches"));
    }
    let mut hunks_value: Vec<Value> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    for node in &batch.nodes {
        let before = node.before.as_deref().and_then(|id| get_blob(store, id));
        let after = node.after.as_deref().and_then(|id| get_blob(store, id));
        let decode = |bytes: &Option<Vec<u8>>| -> Option<String> {
            let bytes = bytes.as_ref()?;
            if bytes.contains(&0) {
                return None;
            }
            String::from_utf8(bytes.clone()).ok()
        };
        let header = format!(
            "b{}:n{} {} {} -> {}",
            batch.id,
            "",
            node.file,
            node.before.as_deref().unwrap_or("absent"),
            node.after.as_deref().unwrap_or("absent")
        );
        let (hunks, coarse) = match (decode(&before), decode(&after)) {
            (Some(a), Some(b)) => diff_hunks(&a, &b),
            (None, Some(b)) => diff_hunks("", &b),
            (Some(a), None) => diff_hunks(&a, ""),
            _ => (Vec::new(), false),
        };
        let _ = coarse;
        for hunk in &hunks {
            hunks_value.push(
                json!({ "path": node.file, "header": hunk.header, "lines": hunk.lines.clone() }),
            );
            lines.push(format!("{header} {}", hunk.header));
            for line in &hunk.lines {
                lines.push(format!(
                    "{}{}",
                    line["kind"].as_str().unwrap_or(" "),
                    line["text"].as_str().unwrap_or("")
                ));
            }
        }
        if hunks.is_empty() {
            lines.push(format!("{header} (no textual change or binary)"));
        }
    }
    Ok((
        json!({ "hunks": hunks_value, "total": hunks_value.len(), "complete": true }),
        lines.join("\n"),
    ))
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

fn rollback_target(store: &StorePaths, req: &Value, root_session_id: &str) -> Result<RollbackTarget, V2Error> {
    let batches = read_ledger(store)?;
    let belongs_to_session = |batch: &&ledger::LedgerBatch| batch.dsh.as_ref().is_some_and(|origin| {
        origin.root_session_id.as_deref().unwrap_or(&origin.session_id) == root_session_id
    });
    let path_filter = req
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let batch = match req.get("batch") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let id = value.as_u64().filter(|id| *id > 0).ok_or_else(|| {
                V2Error::eparam(
                    "batch must be a positive integer",
                    "choose an existing batch id",
                )
            })?;
            Some(id)
        }
    };
    let latest = match req.get("latest") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(_) => {
            return Err(V2Error::eparam(
                "latest must be true or omitted",
                "use batch or throughBatch for another selector",
            ));
        }
    };
    let through_batch = match req.get("throughBatch") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_u64().ok_or_else(|| {
            V2Error::eparam(
                "throughBatch must be a nonnegative integer",
                "0 means the initial state",
            )
        })?),
    };
    let selector_count = [batch.is_some(), latest, through_batch.is_some()]
        .into_iter()
        .filter(|selected| *selected)
        .count();
    if selector_count != 1 {
        return Err(V2Error::eparam(
            "provide exactly one of batch, latest=true or throughBatch",
            "pick one selector and omit the others",
        ));
    }
    if let Some(boundary) = through_batch {
        let last = batches.last().map(|b| b.id).unwrap_or(0);
        if boundary > last {
            return Err(V2Error::eparam(
                "throughBatch must be an existing ledger boundary or 0",
                format!("the ledger ends at batch #{last}"),
            ));
        }
        // State at the boundary, then every later change applied on top.
        let mut selected: std::collections::HashMap<String, Option<String>> =
            std::collections::HashMap::new();
        for batch in batches.iter().filter(|b| b.id > boundary && b.kind != "project" && belongs_to_session(b)) {
            for node in &batch.nodes {
                if let Some(filter) = path_filter {
                    if !node.file.contains(filter) {
                        continue;
                    }
                }
                selected.entry(node.file.clone()).or_insert_with(|| if node.op == "external" { node.after.clone() } else { node.before.clone() });
            }
        }
        let nodes: Vec<(String, Option<String>)> = selected.into_iter().collect();
        if nodes.is_empty() {
            return Err(V2Error::eparam(
                "no nodes changed after that boundary",
                "check the boundary and path filter",
            ));
        }
        return Ok(RollbackTarget {
            label: format!("through batch #{boundary}"),
            nodes,
            reverted: None,
        });
    }
    let target = if latest {
        batches.iter().filter(|b| b.kind != "project").filter(belongs_to_session).next_back()
    } else {
        let id = batch.expect("selector_count ensures a batch selector");
        batches.iter().find(|b| b.id == id).filter(belongs_to_session)
    };
    let Some(target) = target else {
        return Err(V2Error::eparam(
            format!(
                "batch not found: {}",
                req.get("batch").map(|v| v.to_string()).unwrap_or_default()
            ),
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
            let before = if n.op == "external" {
                n.after.clone()
            } else {
                n.before.clone()
            };
            (n.file.clone(), before)
        })
        .collect();
    if nodes.is_empty() {
        return Err(V2Error::eparam(
            format!(
                "batch #{} has no nodes matching path={}",
                target.id,
                path_filter.unwrap_or("")
            ),
            "widen or drop the path filter",
        ));
    }
    Ok(RollbackTarget {
        label: format!("batch #{}", target.id),
        nodes,
        reverted: Some(target.id),
    })
}

/// Plan the rollback: per file, restore/delete/skip with detail.
/// Returns (rel, action, detail, bytes) — bytes empty for delete.
fn rollback_plan(
    store: &StorePaths,
    target: &RollbackTarget,
) -> Result<Vec<(String, String, String, Vec<u8>)>, V2Error> {
    let mut plan = Vec::new();
    for (rel, before_blob) in &target.nodes {
        let abs = Path::new(&store.root).join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        let exists = abs.is_file();
        let Some(blob) = before_blob else {
            plan.push((
                rel.clone(),
                "delete".into(),
                format!("file absent in {} snapshot", target.label),
                Vec::new(),
            ));
            continue;
        };
        let Some(bytes) = get_blob(store, blob) else {
            return Err(V2Error::eio(
                format!("snapshot blob for {rel} is missing — was the store pruned?"),
                "the history entry cannot be restored; the ledger row stays as evidence",
            ));
        };
        let same = exists
            && std::fs::read(&abs)
                .map(|current| sha256_hex(&current) == blob.as_str())
                .unwrap_or(false);
        let action = if same { "skip" } else { "restore" };
        plan.push((
            rel.clone(),
            action.to_string(),
            format!("restore {}B {} snapshot", bytes.len(), target.label),
            bytes,
        ));
    }
    Ok(plan)
}

pub fn rollback(req: &Value, workspace_root: &str) -> Result<(Value, String), V2Error> {
    let root_session_id = req.get("rootSessionId").and_then(Value::as_str).map(str::trim).filter(|id| !id.is_empty())
        .ok_or_else(|| V2Error::eparam("session scope is required", "retry from the active DSH Agent session"))?;
    let reason = req
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let dry_run = req.get("dryRun").and_then(Value::as_bool).unwrap_or(true);
    let actor = req
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    // revisionGuard: refuse when any listed path moved since the caller read it.
    if let Some(guard) = req.get("revisionGuard").and_then(Value::as_array) {
        let mut mismatches = Vec::new();
        for entry in guard {
            let path = entry["path"].as_str().unwrap_or("");
            let expected = entry["sha256"].as_str().unwrap_or("");
            if path.is_empty() {
                continue;
            }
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
        return Err(V2Error::eparam(
            format!(
                "no ledger for this workspace ({}) — nothing to roll back",
                store.dir.display()
            ),
            "edits must be recorded before rollback",
        ));
    }
    let target = rollback_target(&store, req, root_session_id)?;
    let plan = rollback_plan(&store, &target)?;
    let mut changes = Vec::new();
    let mut identities = Vec::new();
    for (rel, action, _, bytes) in &plan {
        let path = Path::new(&store.root).join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        let before = ledger::read_optional_file(&path)?;
        let after = if action == "delete" {
            None
        } else {
            Some(bytes.clone())
        };
        identities.push((
            rel.clone(),
            action.clone(),
            before.as_ref().map(|value| sha256_hex(value)),
            after.as_ref().map(|value| sha256_hex(value)),
        ));
        if action != "skip" {
            changes.push(ledger::FileChange {
                path,
                before,
                after,
            });
        }
    }
    identities.sort_by(|a, b| a.0.cmp(&b.0));
    let plan_revision = sha256_hex(
        serde_json::to_vec(&json!([store.root, target.label, identities]))
            .unwrap()
            .as_slice(),
    );
    if let Some(expected) = req.get("expectedPlan") {
        if expected.as_str() != Some(plan_revision.as_str()) {
            return Err(V2Error::erev(
                "rollback plan changed since preview",
                "preview the rollback again before executing",
            ));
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
        lines.push(format!(
            "rollback plan (dry run) for {}",
            target.label
        ));
        for (rel, action, detail, _) in &plan {
            lines.push(format!("  {} {} — {detail}", action.to_uppercase(), rel));
        }
        lines.push("[current content will be snapshotted before any write]".to_string());
        lines.push(format!("[planRevision={plan_revision}]"));
        lines.push("To apply, call forge_rollback with rollbackMode=apply and this planRevision; keep target and path unchanged and include reason.".to_string());
        let value = json!({ "status": "plan", "dryRun": true, "target": target.label, "items": items, "planRevision": plan_revision });
        return Ok((value, lines.join("\n")));
    }
    let dsh = ledger::parse_dsh_origin(req.get("dsh"))?;
    // Prepare snapshots, then publish files and the ledger as one recoverable transaction.
    let written = changes.len();
    let (batch, ()) = ledger::with_file_transaction(
        &store,
        &changes,
        "rollback",
        reason,
        &actor,
        target.reverted,
        dsh.as_ref(),
        |transaction| {
            let mut nodes = Vec::new();
            for ((rel, action, _, bytes), change) in plan
                .iter()
                .filter(|(_, action, _, _)| action != "skip")
                .zip(&changes)
            {
                let before = change
                    .before
                    .as_ref()
                    .map(|value| put_blob(&store, value))
                    .transpose()?;
                let after = change
                    .after
                    .as_ref()
                    .map(|value| put_blob(&store, value))
                    .transpose()?;
                let enc = change
                    .before
                    .as_ref()
                    .and_then(|value| String::from_utf8(value.clone()).ok())
                    .map(|text| ledger::detect_encoding(&text));
                nodes.push(LedgerNode {
                    file: rel.clone(),
                    op: if action == "delete" {
                        "delete".into()
                    } else {
                        "update".into()
                    },
                    before,
                    after,
                    bytes: bytes.len() as u64,
                    eol: enc
                        .map(|value| value.eol.to_string())
                        .unwrap_or_else(|| "LF".into()),
                    bom: enc.map(|value| value.bom).unwrap_or(false),
                });
            }
            for index in 0..changes.len() {
                transaction.apply(index)?;
            }
            Ok(((), nodes))
        },
    )?;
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
        for ext in [
            "ts", "tsx", "js", "mjs", "cjs", "jsx", "py", "rs", "lua", "java", "c", "cpp", "h",
            "hpp", "go", "cs",
        ] {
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
    let view = req
        .get("view")
        .and_then(Value::as_str)
        .unwrap_or("dependencies");
    if view != "dependencies" {
        return Err(V2Error::eparam(
            format!("trace view \"{view}\" is not in the minimal v1 set"),
            "dependencies is available; impact/ipc/exposes/ffi need the full trace surface",
        ));
    }
    let files: Vec<String> = req
        .get("files")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    if files.is_empty() {
        return Err(V2Error::eparam(
            "files is required for trace",
            "list the files to trace (absolute paths)",
        ));
    }
    let root = PathBuf::from(workspace_root);
    let mut rows: Vec<Value> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    for file in &files {
        let Ok(bytes) = std::fs::read(file) else {
            return Err(V2Error::eio(
                format!("cannot read {file}"),
                "check the path exists",
            ));
        };
        let Some(language) = detect_lang(file)
            .filter(|l| crate::lang::supported(l) && crate::facts::supports_trace_facts(l))
        else {
            rows.push(json!({ "path": rel_forward(workspace_root, file), "lang": null, "imports": [], "error": "unsupported trace language" }));
            lines.push(format!(
                "{}: unsupported trace language",
                rel_forward(workspace_root, file)
            ));
            continue;
        };
        let text = crate::read_v2::normalize(&String::from_utf8_lossy(&bytes));
        let Some((facts, partial)) = crate::facts::trace_facts(&text, language) else {
            rows.push(json!({ "path": rel_forward(workspace_root, file), "lang": language, "imports": [], "error": "extraction declined" }));
            continue;
        };
        let from_dir = Path::new(file)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| root.clone());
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
                if rows.is_empty() {
                    None
                } else {
                    Some(rows)
                }
            })
            .unwrap_or_default();
        for row in fact_rows {
            let Some(spec) = row["spec"].as_str() else {
                continue;
            };
            let resolved = resolve_spec(&from_dir, spec, language)
                .map(|p| rel_forward(workspace_root, &p.to_string_lossy()));
            imports.push(json!({ "line": row["line"], "spec": spec, "resolved": resolved }));
        }
        let rel = rel_forward(workspace_root, file);
        lines.push(format!(
            "{rel} ({}{})",
            language,
            if partial { ", partial parse" } else { "" }
        ));
        for import in &imports {
            match import["resolved"].as_str() {
                Some(resolved) => lines.push(format!(
                    "  {} -> {}",
                    import["spec"].as_str().unwrap_or(""),
                    resolved
                )),
                None => lines.push(format!(
                    "  {} (unresolved)",
                    import["spec"].as_str().unwrap_or("")
                )),
            }
        }
        if imports.is_empty() {
            lines.push("  (no imports found)".to_string());
        }
        rows.push(json!({ "path": rel, "lang": language, "imports": imports, "partial": partial }));
    }
    Ok((json!({ "files": rows, "view": view }), lines.join("\n")))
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
        obj.insert("rootSessionId".into(), json!("root-session"));
        Value::Object(obj)
    }

    fn rollback_req(root: &PathBuf, body: Value) -> Value {
        let mut request = req(root, body);
        request["actor"] = json!("root-session");
        request["dsh"] = origin();
        request
    }

    fn origin() -> Value {
        json!({ "sessionId": "root-session", "agentId": "root-agent", "rootSessionId": "root-session", "agentName": "lead", "teamId": "root-agent" })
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
            "actor": "root-session",
            "dsh": origin(),
        }));
        assert!(b1.is_ok(), "{b1:?}");
        let b2 = crate::edit_tool::edit_for_test(&json!({
            "root": root.to_string_lossy(),
            "path": file.to_string_lossy(),
            "steps": [{ "start": 1, "text": "v3" }],
            "reason": "seed: second",
            "actor": "root-session",
            "dsh": origin(),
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
        let (edited, _) = crate::edit_tool::edit_for_test(&json!({ "root": root, "path": preexisting, "steps": [{ "find": "original", "replaceWith": "changed" }], "reason": "second batch", "actor": "root-session", "dsh": origin() })).unwrap();
        assert_eq!(edited["batch"], 2);
        let (preview, _) = rollback(&rollback_req(&root, json!({ "throughBatch": 1 })), root.to_str().unwrap()).unwrap();
        assert_eq!(preview["items"][0]["action"], "restore");
        let mut apply = rollback_req(&root, json!({ "throughBatch": 1, "dryRun": false, "expectedPlan": preview["planRevision"] }));
        apply["dsh"] = json!({ "sessionId": "root-session", "agentId": "root-session", "rootSessionId": "root-session", "agentName": "lead",
                "teamId": "root-agent", "task": { "id": "task-1", "revision": 2, "subject": "Restore boundary", "ownerId": "root-session" } });
        rollback(&apply, root.to_str().unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&preexisting).unwrap(), "original");
        assert_eq!(
            std::fs::read_to_string(root.join("other.txt")).unwrap(),
            "unrelated"
        );
        let store = ledger::store_for(root.to_str().unwrap());
        let history = ledger::read_ledger(&store).unwrap();
        assert_eq!(
            history
                .last()
                .unwrap()
                .dsh
                .as_ref()
                .unwrap()
                .task
                .as_ref()
                .unwrap()
                .id,
            "task-1"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rollback_expected_plan_refuses_disk_and_latest_target_drift() {
        let root = temp_ws("plan-revision");
        let _pin = pin_data(&root);
        seed_history(&root);
        let file = root.join("a.txt");
        let (preview, _) = rollback(&rollback_req(&root, json!({ "latest": true })), root.to_str().unwrap()).unwrap();
        std::fs::write(&file, "external").unwrap();
        let request =
            rollback_req(&root, json!({ "latest": true, "dryRun": false, "expectedPlan": preview["planRevision"] }));
        assert_eq!(
            rollback(&request, root.to_str().unwrap()).unwrap_err().code,
            "EREV"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "external");
        std::fs::write(&file, "v3").unwrap();
        crate::fileops::fileops(&json!({ "action": "create", "path": root.join("new.txt"), "content": "new", "reason": "changed latest", "actor": "root-session", "dsh": origin() }), root.to_str().unwrap()).unwrap();
        assert_eq!(
            rollback(&request, root.to_str().unwrap()).unwrap_err().code,
            "EREV"
        );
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
        let result = rollback(&rollback_req(&root, json!({ "batch": batch, "dryRun": false })), root.to_str().unwrap());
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
        let (value, _) = history(
            &req(&root, json!({ "pathContains": "nomatch" })),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["items"].as_array().unwrap().len(), 0);
        // batch view returns hunks.
        let (value, rendered) =
            history(&req(&root, json!({ "batch": b1 })), root.to_str().unwrap()).unwrap();
        assert!(value["hunks"].as_array().unwrap().len() >= 1, "{rendered}");
        assert!(rendered.contains("-v1"), "{rendered}");
        assert!(rendered.contains("+v2"), "{rendered}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn history_filters_and_returns_dsh_team_attribution() {
        let root = temp_ws("history-dsh");
        let _pin = pin_data(&root);
        let store = ledger::store_for(root.to_str().unwrap());
        let origin = ledger::DshLedgerOrigin {
            session_id: "child-session".into(),
            agent_id: "child-session".into(),
            agent_name: "lead/parser".into(),
            root_session_id: Some("root-session".into()),
            parent_agent_name: Some("lead".into()),
            team_id: Some("root-session".into()),
            task: Some(ledger::DshTeamTask {
                id: "task-7".into(),
                revision: 4,
                subject: "Implement parser".into(),
                owner_id: "child-session".into(),
            }),
        };
        ledger::append_batch(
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

        let (value, rendered) = history(&req(&root, json!({
            "teamId": "root-session", "teamTaskId": "task-7", "agentName": "lead/parser", "parentAgentName": "lead",
        })), root.to_str().unwrap()).unwrap();
        assert_eq!(value["items"].as_array().unwrap().len(), 1, "{rendered}");
        assert_eq!(
            value["items"][0]["dsh"]["task"]["subject"],
            "Implement parser"
        );
        let (empty, _) = history(
            &req(&root, json!({ "teamTaskId": "task-other" })),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(empty["items"].as_array().unwrap().len(), 0);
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
        let (value, rendered) = rollback(
            &rollback_req(&root, json!({ "batch": b1, "reason": "undo" })),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["dryRun"], json!(true), "{rendered}");
        assert!(rendered.contains("dry run"), "{rendered}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v3");
        // Execute.
        let (value, rendered) = rollback(
            &rollback_req(
                &root,
                json!({ "batch": b1, "reason": "undo", "dryRun": false }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(value["status"], json!("applied"), "{rendered}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v1");
        assert!(rendered.contains("RESTORE"), "{rendered}");
        // latest=true rolls back the rollback (redo).
        let (_value, _rendered) = rollback(
            &rollback_req(
                &root,
                json!({ "latest": true, "reason": "redo", "dryRun": false }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v3");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_rejects_conflicting_selectors_without_mutating_workspace() {
        let root = temp_ws("rollback-conflicting-selectors");
        let _pin = pin_data(&root);
        let (batch, _) = seed_history(&root);
        let file = root.join("a.txt");
        let store = ledger::store_for(root.to_str().unwrap());
        let history_before = std::fs::read(&store.ledger_file).unwrap();

        let error = rollback(
            &rollback_req(
                &root,
                json!({
                    "batch": batch,
                    "throughBatch": 0,
                    "dryRun": false,
                    "reason": "ambiguous rollback selectors",
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap_err();
        assert_eq!(error.code, "EPARAM");
        assert!(error.message.contains("exactly one"), "{error:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v3");
        assert_eq!(std::fs::read(&store.ledger_file).unwrap(), history_before);

        let (initial_state, _) = rollback(
            &rollback_req(
                &root,
                json!({ "throughBatch": 0, "reason": "preview initial state" }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(initial_state["status"], json!("plan"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v3");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_revision_guard_refuses_drifted_paths() {
        let root = temp_ws("guard");
        let _pin = pin_data(&root);
        let (b1, _) = seed_history(&root);
        let file = root.join("a.txt");
        let err = rollback(
            &rollback_req(
                &root,
                json!({
                    "batch": b1,
                    "reason": "undo",
                    "dryRun": false,
                    "revisionGuard": [{ "path": file.to_string_lossy(), "sha256": "deadbeef" }],
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap_err();
        assert_eq!(err.code, "EREV");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn trace_resolves_relative_imports() {
        let root = temp_ws("trace");
        let _pin = pin_data(&root);
        std::fs::write(
            root.join("main.ts"),
            "import { helper } from './helper';\nexport const x = helper();\n",
        )
        .unwrap();
        std::fs::write(root.join("helper.ts"), "export const helper = () => 1;\n").unwrap();
        let (value, rendered) = trace(
            &req(
                &root,
                json!({
                    "files": [root.join("main.ts").to_string_lossy()],
                    "view": "dependencies",
                }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap();
        let row = &value["files"][0];
        assert_eq!(row["lang"], json!("typescript"));
        assert_eq!(
            row["imports"][0]["resolved"],
            json!("helper.ts"),
            "{rendered}"
        );
        assert!(rendered.contains("./helper -> helper.ts"), "{rendered}");
        // Other views are refused in v1.
        let err = trace(
            &req(
                &root,
                json!({ "files": [root.join("main.ts").to_string_lossy()], "view": "impact" }),
            ),
            root.to_str().unwrap(),
        )
        .unwrap_err();
        assert_eq!(err.code, "EPARAM");
        let _ = std::fs::remove_dir_all(&root);
    }


}
