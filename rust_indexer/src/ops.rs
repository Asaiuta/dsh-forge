//! Host-fenced two-phase execution for `forge_ops({ cmd })`.
//!
//! Phase 1 (`opsPlan`) parses `cmd` via `crate::dsl::parse_ops`, resolves short
//! revision handles, computes exact `readTargets` / `writeTargets` / `observeChecks`,
//! and either completes read-only previews immediately or stores a single-use
//! compiled plan in `CursorStore`.
//!
//! Phase 2 (`opsCommit`) runs inside DSH's `withNativeWrite` / `observedRead`
//! locks, executes the exact planned RPC, and returns compact rendered output.

use crate::budget::V2Error;
use crate::compact_render;
use crate::dsl::{with_example, NodeSource, OpsCmd, RewriteStep, RollbackMode, RollbackTarget};
use crate::edit_v2::EditStep;
use crate::paths::{provider_path, rel_forward};
use crate::revisions;
use crate::v2::CursorStore;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

const MAX_STAGED_EDITS: usize = 256;
const MAX_STAGED_FILES: usize = 64;
const MAX_STEPS_PER_FILE: usize = crate::edit_tool::MAX_STEPS;

pub(crate) fn plan_key(root: &str) -> String {
    format!("query-edit:ops:{root}")
}

fn resolve_rev(rev_scope: &str, root: &str, file: &str, rev: &str) -> Result<String, V2Error> {
    revisions::resolve(rev_scope, root, file, rev)
}

fn stage_row(
    staged: &mut BTreeMap<String, (Option<String>, Vec<EditStep>)>,
    path: String,
    revision: Option<String>,
    step: EditStep,
) -> Result<(), V2Error> {
    let count: usize = staged.values().map(|(_, steps)| steps.len()).sum();
    if count >= MAX_STAGED_EDITS {
        return Err(V2Error::epage(
            format!("rewrite exceeds the {MAX_STAGED_EDITS}-step limit"),
            "split the rewrite into smaller batches",
        ));
    }
    if !staged.contains_key(&path) && staged.len() >= MAX_STAGED_FILES {
        return Err(V2Error::epage(
            format!("rewrite exceeds the {MAX_STAGED_FILES}-file edit-plan limit"),
            "narrow the selected nodes or split the rewrite into smaller batches",
        ));
    }
    let entry = staged
        .entry(path)
        .or_insert_with(|| (revision.clone(), Vec::new()));
    if entry.1.len() >= MAX_STEPS_PER_FILE {
        return Err(V2Error::epage(
            format!("rewrite exceeds {MAX_STEPS_PER_FILE} steps for one file"),
            "split the rewrite into smaller batches",
        ));
    }
    if let (Some(current), Some(next)) = (&entry.0, &revision) {
        if current != next {
            return Err(V2Error::erev(
                "the same file was selected from different source revisions",
                "rerun the rewrite against one consistent source revision",
            ));
        }
    } else if entry.0.is_none() {
        entry.0 = revision;
    }
    entry.1.push(step);
    Ok(())
}

fn plan_root(req: &Value) -> Result<&str, V2Error> {
    req.get("root")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| V2Error::eparam("root is required", "pass the active workspace root"))
}

/// Parse once, before admission, so known local plans only fence their workspace.
pub(crate) fn parse_plan(req: &Value) -> Result<OpsCmd, V2Error> {
    let dsl = req
        .get("dsl")
        .or_else(|| req.get("cmd"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            V2Error::eparam(
                "opsPlan.dsl is required",
                format!("Example: {}", crate::dsl::op_example("commit")),
            )
        })?;
    plan_root(req)?;
    crate::dsl::parse_ops(dsl)
}

/// Phase 1: parse `dsl`, validate, resolve short revisions, and return a host lock plan.
pub fn ops_plan(req: &Value, cursors: &mut CursorStore) -> Result<(Value, String), V2Error> {
    plan_parsed(req, parse_plan(req)?, cursors)
}

pub(crate) fn plan_parsed(
    req: &Value,
    cmd: OpsCmd,
    cursors: &mut CursorStore,
) -> Result<(Value, String), V2Error> {
    let root = plan_root(req)?;
    let rev_scope = req.get("revScope").and_then(Value::as_str).unwrap_or("");
    let actor = req.get("actor").and_then(Value::as_str).unwrap_or("unknown");
    let dsh = req.get("dsh").cloned();

    // Team hosts must resolve ownership before a preview can create a capsule.
    if req.get("taskOnly") == Some(&Value::Bool(true)) {
        let task = match &cmd {
            OpsCmd::Recover => None,
            OpsCmd::Resolve { team_task_id, .. }
            | OpsCmd::Commit { team_task_id, .. }
            | OpsCmd::Move { team_task_id, .. }
            | OpsCmd::Copy { team_task_id, .. }
            | OpsCmd::Remove { team_task_id, .. }
            | OpsCmd::Replace { team_task_id, .. }
            | OpsCmd::Rollback { team_task_id, .. }
            | OpsCmd::Rewrite { team_task_id, .. } => team_task_id.as_deref(),
        };
        return Ok((json!({ "teamTaskId": task }), String::new()));
    }
    match cmd {
        OpsCmd::Recover => {
            let store = crate::ledger::store_for(root);
            let files: Vec<String> = crate::ledger::recovery_targets(&store)?
                .into_iter()
                .map(|p| provider_path(root, &p.to_string_lossy()))
                .collect();
            let mut inner = json!({
                "method": "fileops",
                "root": root,
                "action": "recover",
                "expectedTargets": files,
            });
            if let Some(d) = dsh.filter(|v| !v.is_null()) {
                inner["dsh"] = d;
            }
            let plan_id = cursors.put(plan_key(root), json!({ "kind": "fileops", "req": inner }))?;
            Ok((
                json!({
                    "kind": "recover",
                    "readTargets": [],
                    "writeTargets": files,
                    "skipWriteIntent": true,
                    "planId": plan_id,
                }),
                String::new(),
            ))
        }
        OpsCmd::Resolve {
            ticket,
            choice,
            team_task_id,
            receipt,
        } => {
            let files: Vec<String> = crate::edit_tool::ticket_paths(&ticket, root)?
                .into_iter()
                .map(|p| provider_path(root, &p))
                .collect();
            let mut inner = json!({
                "method": "edit",
                "root": root,
                "ticket": ticket,
                "choice": choice,
                "actor": actor,
            });
            if let Some(r) = &receipt {
                inner["receipt"] = json!(r);
            }
            if let Some(d) = dsh.filter(|v| !v.is_null()) {
                inner["dsh"] = d;
            }
            let plan_id = cursors.put(
                plan_key(root),
                json!({ "kind": "edit", "req": inner, "receiptDiff": receipt.as_deref() == Some("diff") }),
            )?;
            Ok((
                json!({
                    "kind": "resolve",
                    "readTargets": [],
                    "writeTargets": files,
                    "skipWriteIntent": false,
                    "planId": plan_id,
                    "teamTaskId": team_task_id,
                }),
                String::new(),
            ))
        }
        OpsCmd::Commit {
            capsule_id,
            reason,
            team_task_id,
            receipt,
        } => {
            let mut target_req = json!({
                "root": root,
                "capsuleId": capsule_id,
                "actor": actor,
            });
            if let Some(d) = dsh.as_ref().filter(|v| !v.is_null()) {
                target_req["dsh"] = d.clone();
            }
            let (targets_val, _) = crate::edit_tool::edit_capsule_targets(&target_req, root)?;
            let files: Vec<String> = targets_val["files"]
                .as_array()
                .ok_or_else(|| {
                    V2Error::eio(
                        "forge-core returned invalid edit capsule targets",
                        "re-stage the edit",
                    )
                })?
                .iter()
                .filter_map(Value::as_str)
                .map(|p| provider_path(root, p))
                .collect();
            let mut inner = json!({
                "method": "edit",
                "root": root,
                "capsuleId": capsule_id,
                "reason": reason,
                "actor": actor,
            });
            if let Some(r) = &receipt {
                inner["receipt"] = json!(r);
            }
            if let Some(d) = dsh.filter(|v| !v.is_null()) {
                inner["dsh"] = d;
            }
            let plan_id = cursors.put(
                plan_key(root),
                json!({ "kind": "edit", "req": inner, "receiptDiff": receipt.as_deref() == Some("diff") }),
            )?;
            Ok((
                json!({
                    "kind": "commit",
                    "readTargets": [],
                    "writeTargets": files,
                    "skipWriteIntent": false,
                    "planId": plan_id,
                    "teamTaskId": team_task_id,
                }),
                String::new(),
            ))
        }
        OpsCmd::Move {
            path,
            destination,
            revision,
            reason,
            team_task_id,
        } => {
            let abs_src = provider_path(root, &path);
            let abs_dst = provider_path(root, &destination);
            let resolved_rev = resolve_rev(rev_scope, root, &path, &revision)?;
            let mut inner = json!({
                "method": "fileops",
                "root": root,
                "action": "move",
                "path": abs_src,
                "destination": abs_dst,
                "revision": resolved_rev,
                "reason": reason,
                "actor": actor,
            });
            if let Some(d) = dsh.filter(|v| !v.is_null()) {
                inner["dsh"] = d;
            }
            let plan_id = cursors.put(plan_key(root), json!({ "kind": "fileops", "req": inner }))?;
            Ok((
                json!({
                    "kind": "move",
                    "readTargets": [],
                    "writeTargets": [abs_src, abs_dst],
                    "skipWriteIntent": false,
                    "planId": plan_id,
                    "teamTaskId": team_task_id,
                }),
                String::new(),
            ))
        }
        OpsCmd::Copy {
            path,
            destination,
            revision,
            reason,
            team_task_id,
        } => {
            let abs_src = provider_path(root, &path);
            let abs_dst = provider_path(root, &destination);
            let resolved_rev = resolve_rev(rev_scope, root, &path, &revision)?;
            let mut inner = json!({
                "method": "fileops",
                "root": root,
                "action": "copy",
                "path": abs_src,
                "destination": abs_dst,
                "revision": resolved_rev,
                "reason": reason,
                "actor": actor,
            });
            if let Some(d) = dsh.filter(|v| !v.is_null()) {
                inner["dsh"] = d;
            }
            let plan_id = cursors.put(plan_key(root), json!({ "kind": "fileops", "req": inner }))?;
            Ok((
                json!({
                    "kind": "copy",
                    "readTargets": [abs_src],
                    "writeTargets": [abs_dst],
                    "skipWriteIntent": false,
                    "planId": plan_id,
                    "teamTaskId": team_task_id,
                }),
                String::new(),
            ))
        }
        OpsCmd::Remove {
            path,
            revision,
            reason,
            team_task_id,
        } => {
            let abs_src = provider_path(root, &path);
            let resolved_rev = resolve_rev(rev_scope, root, &path, &revision)?;
            let mut inner = json!({
                "method": "fileops",
                "root": root,
                "action": "remove",
                "path": abs_src,
                "revision": resolved_rev,
                "reason": reason,
                "actor": actor,
            });
            if let Some(d) = dsh.filter(|v| !v.is_null()) {
                inner["dsh"] = d;
            }
            let plan_id = cursors.put(plan_key(root), json!({ "kind": "fileops", "req": inner }))?;
            Ok((
                json!({
                    "kind": "remove",
                    "readTargets": [],
                    "writeTargets": [abs_src],
                    "skipWriteIntent": false,
                    "planId": plan_id,
                    "teamTaskId": team_task_id,
                }),
                String::new(),
            ))
        }
        OpsCmd::Replace {
            path,
            pattern,
            replacement,
            glob,
            max_replacements,
            max_files,
            reason,
            dry_run,
            team_task_id,
            receipt,
            allow_syntax_errors,
        } => {
            let abs_path = provider_path(root, &path);
            let mut inner = json!({
                "method": "edit",
                "root": root,
                "path": abs_path,
                "pattern": pattern,
                "replacement": replacement,
                "actor": actor,
            });
            if let Some(g) = &glob {
                inner["glob"] = json!(g);
            }
            if let Some(mr) = max_replacements {
                inner["maxReplacements"] = json!(mr);
            }
            if let Some(mf) = max_files {
                inner["maxFiles"] = json!(mf);
            }
            if let Some(r) = &reason {
                inner["reason"] = json!(r);
            }
            if dry_run {
                inner["dryRun"] = json!(true);
            }
            if let Some(rc) = &receipt {
                inner["receipt"] = json!(rc);
            }
            if allow_syntax_errors {
                inner["revertOnSyntaxError"] = json!(false);
            }
            if let Some(d) = dsh.filter(|v| !v.is_null()) {
                inner["dsh"] = d;
            }
            let mut target_req = inner.clone();
            target_req["method"] = json!("replaceTargets");
            let (targets_val, _) = crate::edit_tool::replacement_targets(&target_req, root).map_err(|e| with_example("replace", e))?;
            let files: Vec<String> = targets_val["files"]
                .as_array()
                .ok_or_else(|| {
                    V2Error::eio(
                        "forge-core returned invalid replacement targets",
                        "retry replace",
                    )
                })?
                .iter()
                .filter_map(Value::as_str)
                .map(|p| provider_path(root, p))
                .collect();
            let stage_only = dry_run || reason.is_none();
            let expected_plan = targets_val
                .get("planRevision")
                .and_then(Value::as_str)
                .map(str::to_string);
            if !stage_only {
                if let Some(ep) = &expected_plan {
                    inner["expectedPlan"] = json!(ep);
                    target_req["expectedPlan"] = json!(ep);
                }
            }
            let plan_id = cursors.put(
                plan_key(root),
                json!({
                    "kind": "edit",
                    "req": inner,
                    "receiptDiff": receipt.as_deref() == Some("diff"),
                }),
            )?;
            let mut out = json!({
                "kind": "replace",
                "readTargets": files,
                "writeTargets": if stage_only { json!([]) } else { json!(files) },
                "skipWriteIntent": false,
                "dryRun": dry_run,
                "stageCapsule": !dry_run && reason.is_none(),
                "planId": plan_id,
                "teamTaskId": team_task_id,
            });
            if !stage_only {
                out["replaceGuardReq"] = target_req;
            }
            Ok((out, String::new()))
        }
        OpsCmd::Rollback {
            target,
            reason,
            mode,
            plan_revision,
            path,
            team_task_id,
        } => {
            let session = req
                .get("rootSessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    V2Error::eparam(
                        "an active DSH Agent session is required for rollback",
                        "run inside an active DSH session",
                    )
                })?;
            let (key, value) = match target {
                RollbackTarget::Latest => ("latest", json!(true)),
                RollbackTarget::Batch(id) => ("batch", json!(id)),
                RollbackTarget::Through(id) => ("throughBatch", json!(id)),
            };
            let mut inner = Map::new();
            inner.insert(key.into(), value);
            inner.insert("method".into(), json!("rollback"));
            inner.insert("root".into(), json!(root));
            inner.insert("rootSessionId".into(), json!(session));
            inner.insert("reason".into(), json!(reason));
            inner.insert("actor".into(), json!(actor));
            if let Some(p) = &path {
                inner.insert("path".into(), json!(p));
            }
            if let Some(d) = dsh.filter(|v| !v.is_null()) {
                inner.insert("dsh".into(), d);
            }

            if mode == RollbackMode::Preview {
                inner.insert("dryRun".into(), json!(true));
                let (value, rendered) = crate::ledger::with_consistent_read(
                    &crate::ledger::store_for(root),
                    || crate::govern::rollback(&Value::Object(inner.clone()), root),
                )?;
                return Ok((
                    json!({
                        "kind": "rollback",
                        "done": true,
                        "value": value,
                        "rendered": rendered,
                    }),
                    String::new(),
                ));
            }

            // Apply mode: preview first to verify expectedPlan and collect exact writeTargets.
            let mut preview_req = inner.clone();
            preview_req.insert("dryRun".into(), json!(true));
            let (preview, _) = crate::ledger::with_consistent_read(
                &crate::ledger::store_for(root),
                || crate::govern::rollback(&Value::Object(preview_req), root),
            )?;
            let expected = plan_revision.as_deref().unwrap_or("");
            if preview.get("planRevision").and_then(Value::as_str) != Some(expected) {
                return Err(V2Error::erev(
                    "rollback plan changed since preview; preview it again before applying",
                    r#"run rollback(..., mode="preview") again and use the fresh planRevision"#,
                ));
            }
            let write_targets: Vec<String> = preview
                .get("items")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|item| item.get("action").and_then(Value::as_str) != Some("skip"))
                .filter_map(|item| item.get("file").and_then(Value::as_str))
                .map(|file| provider_path(root, file))
                .collect();

            inner.insert("dryRun".into(), json!(false));
            inner.insert("expectedPlan".into(), json!(expected));
            let plan_id = cursors.put(
                plan_key(root),
                json!({ "kind": "rollback", "req": Value::Object(inner) }),
            )?;
            Ok((
                json!({
                    "kind": "rollback",
                    "readTargets": [],
                    "writeTargets": write_targets,
                    "skipWriteIntent": false,
                    "planId": plan_id,
                    "teamTaskId": team_task_id,
                }),
                String::new(),
            ))
        }
        OpsCmd::Rewrite {
            step,
            reason,
            team_task_id,
            receipt,
        } => plan_rewrite(
            root,
            rev_scope,
            req.get("rootSessionId"),
            actor,
            dsh,
            step,
            reason,
            team_task_id,
            receipt,
            cursors,
        ).map_err(|e| with_example("rewrite", e)),
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_rewrite(
    root: &str,
    rev_scope: &str,
    root_session: Option<&Value>,
    actor: &str,
    dsh: Option<Value>,
    step: RewriteStep,
    reason: Option<String>,
    team_task_id: Option<String>,
    receipt: Option<String>,
    cursors: &mut CursorStore,
) -> Result<(Value, String), V2Error> {
    let mut staged_files = BTreeMap::new();
    let root_path = Path::new(root);

    match step {
        RewriteStep::Nodes { from, edits } => {
            let out = crate::ledger::with_consistent_read(&crate::ledger::store_for(root), || {
                crate::query::run_pipeline(&from, root, rev_scope, root_session, None, Some(cursors))
            })?;
            let source = out.node_source.ok_or_else(|| {
                V2Error::eparam(
                    "rewrite(from=...) requires unit or unitCallers rows",
                    "keep original syntax rows",
                )
            })?;
            if !out.complete {
                return Err(V2Error::eambig(
                    "cannot rewrite from an incomplete source scan",
                    "narrow or complete the from query, then inspect its candidates",
                ));
            }
            if out.rows.is_empty() {
                let val = json!({ "status": "skipped", "written": false, "count": 0, "files": [] });
                return Ok((
                    json!({
                        "kind": "rewrite",
                        "done": true,
                        "value": val,
                        "rendered": "[status=skipped written=false] 0 steps, 0 files",
                    }),
                    String::new(),
                ));
            }
            if out.rows.len().saturating_mul(edits.len()) > MAX_STAGED_EDITS {
                return Err(V2Error::epage(
                    "too many selected node edits",
                    "filter the from query first",
                ));
            }
            let mut grouped: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
            for row in &out.rows {
                let p = row["path"]
                    .as_str()
                    .ok_or_else(|| V2Error::eparam("missing syntax row path", "keep path in from query"))?;
                grouped.entry(p).or_default().push(row);
            }
            for group in grouped.values() {
                let (file_path, rev, edits) = crate::static_query::node_edits(
                    group,
                    &edits,
                    root_path,
                    matches!(source, NodeSource::Unit { deep: true }),
                )?;
                for edit in edits {
                    stage_row(&mut staged_files, file_path.clone(), Some(rev.clone()), edit)?;
                }
            }
        }
        RewriteStep::File {
            path: raw_path,
            revision,
            edit,
        } => {
            let file = crate::static_query::canonical_file_for_query(root_path, &raw_path)?;
            let resolved_rev = match revision {
                Some(r) => Some(resolve_rev(rev_scope, root, &raw_path, &r)?),
                None => None,
            };
            if let Some(ref r) = resolved_rev {
                if !revisions::is_sha256(r) {
                    return Err(V2Error::eparam(
                        "invalid rewrite revision",
                        "pass the source SHA-256 or short revision handle",
                    ));
                }
            }
            stage_row(
                &mut staged_files,
                file.to_string_lossy().into_owned(),
                resolved_rev,
                *edit,
            )?;
        }
    }

    let canonical_root = root_path.canonicalize().map_err(|e| {
        V2Error::eio(
            format!("cannot resolve workspace: {e}"),
            "check the workspace path",
        )
    })?;
    let mut file_plans = Vec::with_capacity(staged_files.len());
    let mut checks = Vec::with_capacity(staged_files.len());
    let mut write_targets = Vec::with_capacity(staged_files.len());
    for (p, (rev, steps)) in staged_files {
        let rel = Path::new(&p)
            .strip_prefix(&canonical_root)
            .map_err(|_| V2Error::eparam("edit outside workspace", "use a project file"))?;
        let full = provider_path(root, &rel.to_string_lossy());
        let sha = match rev {
            Some(r) => r,
            None => crate::read_v2::read_source(&full)?.1,
        };
        checks.push(json!({ "path": full, "sha256": sha }));
        write_targets.push(full.clone());
        // Only pinned, resolved coordinates cross the edit RPC boundary.
        let steps: Vec<_> = steps.into_iter().map(|edit| match edit.node_range {
            Some((start, end)) => json!({ "nodeStart": start, "nodeEnd": end, "text": edit.text }),
            None => crate::edit_tool::step_value(&edit),
        }).collect();
        file_plans.push(json!({ "path": full, "steps": steps, "revision": sha }));
    }

    let mut edit_request = json!({
        "method": "edit",
        "root": root,
        "actor": actor,
        "files": file_plans,
    });
    if let Some(rc) = &receipt {
        edit_request["receipt"] = json!(rc);
    }
    if let Some(d) = dsh.filter(|v| !v.is_null()) {
        edit_request["dsh"] = d;
    }

    if let Some(r) = reason {
        edit_request["reason"] = json!(r);
        let plan_id = cursors.put(
            plan_key(root),
            json!({
                "kind": "edit",
                "req": edit_request,
                "receiptDiff": receipt.as_deref() == Some("diff"),
            }),
        )?;
        Ok((
            json!({
                "kind": "rewrite",
                "readTargets": [],
                "observeChecks": checks,
                "writeTargets": write_targets,
                "skipWriteIntent": false,
                "planId": plan_id,
                "teamTaskId": team_task_id,
            }),
            String::new(),
        ))
    } else {
        // Staging preview capsule (no workspace write).
        let (staged, raw_rendered) = crate::edit_tool::edit(&edit_request, root)?;
        let rendered = compact_render::render_edit(
            &staged,
            raw_rendered,
            rev_scope,
            root,
            receipt.as_deref() == Some("diff"),
        );
        Ok((
            json!({
                "kind": "rewrite",
                "done": true,
                "observeChecks": checks,
                "value": staged,
                "rendered": rendered,
            }),
            String::new(),
        ))
    }
}

/// Phase 2: consume `planId` and execute the planned mutation inside host locks.
pub fn ops_commit(req: &Value, cursors: &mut CursorStore) -> Result<(Value, String), V2Error> {
    let root = plan_root(req)?;
    let plan_id = req
        .get("planId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| V2Error::eparam("planId is required", "rerun the forge_ops command"))?;
    let rev_scope = req.get("revScope").and_then(Value::as_str).unwrap_or("");

    let stored = cursors.take(plan_id, &plan_key(root))?;
    let kind = stored.get("kind").and_then(Value::as_str).unwrap_or("");
    let mut inner = stored["req"].clone();
    if let Some(actor) = req.get("actor").and_then(Value::as_str) {
        inner["actor"] = json!(actor);
    }
    if let Some(dsh) = req.get("dsh") {
        if !dsh.is_null() {
            inner["dsh"] = dsh.clone();
        }
    }

    match kind {
        "edit" => {
            let receipt_diff = stored["receiptDiff"] == true;
            let (value, raw_rendered) = crate::edit_tool::edit(&inner, root)?;
            let rendered =
                compact_render::render_edit(&value, raw_rendered, rev_scope, root, receipt_diff);
            Ok((value, rendered))
        }
        "fileops" => {
            let (value, mut rendered) = crate::fileops::fileops(&inner, root)?;
            if !rev_scope.is_empty() {
                if let (Some(p), Some(r)) = (
                    value.get("path").and_then(Value::as_str),
                    value.get("revision").and_then(Value::as_str),
                ) {
                    if revisions::is_sha256(r) {
                        let short = revisions::issue(rev_scope, root, p, r);
                        if short != r {
                            rendered = rendered.replace(r, &short);
                        }
                    }
                }
            }
            Ok((value, rendered))
        }
        "rollback" => crate::govern::rollback(&inner, root),
        _ => Err(V2Error::eparam(
            format!("invalid stored ops plan kind {kind:?}"),
            "rerun the forge_ops command",
        )),
    }
}

/// Helper used by `main.rs` to resolve any short revision handles inside a
/// direct `edit` RPC (`forge_edit`) and apply compact rendering.
pub fn dispatch_edit_with_revs(req: &Value, root: &str) -> Result<(Value, String), V2Error> {
    let rev_scope = req.get("revScope").and_then(Value::as_str).unwrap_or("");
    let mut resolved_req = req.clone();
    if let Some(obj) = resolved_req.as_object_mut() {
        if let Some(rev) = obj
            .get("revision")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            let file = obj.get("path").and_then(Value::as_str).unwrap_or("");
            let full = resolve_rev(rev_scope, root, file, &rev)?;
            obj.insert("revision".into(), Value::String(full));
        }
        if let Some(Value::Array(files)) = obj.get_mut("files") {
            for file in files.iter_mut() {
                if let Some(fo) = file.as_object_mut() {
                    if let (Some(p), Some(rev)) = (
                        fo.get("path").and_then(Value::as_str).map(str::to_string),
                        fo.get("revision").and_then(Value::as_str).map(str::to_string),
                    ) {
                        let full = resolve_rev(rev_scope, root, &p, &rev)?;
                        fo.insert("revision".into(), Value::String(full));
                    }
                }
            }
        }
    }
    let receipt_diff = resolved_req.get("receipt").and_then(Value::as_str) == Some("diff");
    let (value, raw_rendered) = crate::edit_tool::edit(&resolved_req, root)?;
    let rendered =
        compact_render::render_edit(&value, raw_rendered, rev_scope, root, receipt_diff);
    Ok((value, rendered))
}

/// Also resolve short revisions on direct `fileops` RPCs if invoked directly.
pub fn dispatch_fileops_with_revs(req: &Value, root: &str) -> Result<(Value, String), V2Error> {
    let rev_scope = req.get("revScope").and_then(Value::as_str).unwrap_or("");
    let mut resolved_req = req.clone();
    if let Some(obj) = resolved_req.as_object_mut() {
        if let Some(rev) = obj
            .get("revision")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            let file = obj.get("path").and_then(Value::as_str).unwrap_or("");
            let full = resolve_rev(rev_scope, root, file, &rev)?;
            obj.insert("revision".into(), Value::String(full));
        }
        if let Some(rev) = obj
            .get("destinationRevision")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            let file = obj.get("destination").and_then(Value::as_str).unwrap_or("");
            let full = resolve_rev(rev_scope, root, file, &rev)?;
            obj.insert("destinationRevision".into(), Value::String(full));
        }
    }
    let _ = rel_forward;
    crate::fileops::fileops(&resolved_req, root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_stages_and_commits_with_short_revision_handle() {
        let _lock = crate::ledger::test_lock();
        let dir = std::env::temp_dir().join(format!("dsh-ops-rewrite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::ledger::use_test_data_dir(&dir.join("data"));
        let file = dir.join("calc.ts");
        std::fs::write(&file, "export function calc(x: number) {\n  return x + 1\n}\n").unwrap();
        let root = dir.to_string_lossy().into_owned();
        let mut cursors = CursorStore::default();

        // 1. Direct AST node rewrite commit via opsPlan + opsCommit.
        let (plan, _) = ops_plan(
            &json!({
                "root": root,
                "dsl": r#"rewrite(from='unit("calc.ts#calc")', node="return:0", replace="x + 2", reason="bump")"#,
                "revScope": "s1:a1",
                "actor": "lead",
            }),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(plan["kind"], "rewrite");
        let plan_id = plan["planId"].as_str().unwrap();
        assert_eq!(plan["writeTargets"].as_array().unwrap().len(), 1);

        let (receipt, rendered) = ops_commit(
            &json!({
                "root": root,
                "planId": plan_id,
                "revScope": "s1:a1",
                "actor": "lead",
            }),
            &mut cursors,
        )
        .unwrap();
        assert_eq!(receipt["status"], "ok", "{receipt}");
        assert_eq!(receipt["written"], true);
        assert!(rendered.contains("revision=r"), "rendered={rendered}");
        assert!(std::fs::read_to_string(&file).unwrap().contains("x + 2"));

        crate::semantic_index::reset(Some(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rewrite_plan_pins_all_revisions_and_cannot_be_replayed() {
        let _lock = crate::ledger::test_lock();
        let dir = std::env::temp_dir().join(format!("forge-plan-{}", crate::ledger::ticket_counter()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::ledger::use_test_data_dir(&dir.join("data"));
        let source = "function f() { return 1; }
";
        for name in ["a.ts", "b.ts"] {
            std::fs::write(dir.join(name), source).unwrap();
        }
        let mut store = CursorStore::default();
        let req = json!({"root":dir,"dsl":r#"rewrite(from='unit(["a.ts#f","b.ts#f","a.ts#f"])',node="return:0",replace="2",reason="both")"#});
        let (plan, _) = ops_plan(&req, &mut store).unwrap();
        assert_eq!(plan["observeChecks"].as_array().unwrap().len(), 2);
        assert_eq!(plan["writeTargets"].as_array().unwrap().len(), 2);
        assert_eq!(std::fs::read_to_string(dir.join("a.ts")).unwrap(), source);
        let commit = json!({"root":dir,"planId":plan["planId"]});
        std::fs::write(dir.join("b.ts"), "// changed").unwrap();
        assert_eq!(ops_commit(&commit, &mut store).unwrap_err().code, "EREV");
        assert_eq!(ops_commit(&commit, &mut store).unwrap_err().code, "ECURSOR");
        assert_eq!(std::fs::read_to_string(dir.join("a.ts")).unwrap(), source);
        assert_eq!(std::fs::read_to_string(dir.join("b.ts")).unwrap(), "// changed");
        crate::semantic_index::reset(Some(&dir));
        std::fs::remove_dir_all(dir).unwrap();
    }


}
