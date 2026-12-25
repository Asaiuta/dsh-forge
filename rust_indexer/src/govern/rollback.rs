//! Session-scoped target selection, preview and transactional restore.
use crate::budget::V2Error;
use crate::guard::sha256_hex;
use crate::ledger::{self, get_blob, read_ledger, LedgerNode, StorePaths};
use serde_json::{json, Value};
use std::path::Path;

/// A batch restores its before image. The sidebar may select one node's
/// after image, including the recorded bytes of an external change.
struct RollbackTarget {
    label: String,
    nodes: Vec<(String, Restore)>,
    reverted: Option<u64>,
}

enum Restore {
    Snapshot(Option<String>),
    SkipExternal,
}

fn rollback_session(req: &Value) -> Result<&str, V2Error> {
    req.get("rootSessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            V2Error::eparam(
                "session scope is required",
                "retry from the active DSH Agent session",
            )
        })
}

fn rollback_target(
    store: &StorePaths,
    req: &Value,
    session: &str,
) -> Result<RollbackTarget, V2Error> {
    let path = req
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty());
    let matches = |node: &LedgerNode| path.is_none_or(|p| node.file.contains(p));
    let id = |name: &str| {
        req.get(name)
            .filter(|v| !v.is_null())
            .map(|value| {
                value
                    .as_u64()
                    .filter(|id| name != "batch" || *id > 0)
                    .ok_or_else(|| {
                        V2Error::eparam(
                            format!("invalid {name}"),
                            "choose a positive batch id, or throughBatch=0",
                        )
                    })
            })
            .transpose()
    };
    let batch = id("batch")?;
    let through = id("throughBatch")?;
    let latest = match req.get("latest") {
        None | Some(Value::Null) => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| V2Error::eparam("invalid latest", "use true or omit latest"))?,
    };
    if [batch.is_some(), through.is_some(), latest]
        .into_iter()
        .filter(|b| *b)
        .count()
        != 1
    {
        return Err(V2Error::eparam(
            "provide exactly one of batch, latest=true or throughBatch",
            "pick one selector and omit the others",
        ));
    }
    let index = req
        .get("node")
        .map(|value| {
            let invalid = || {
                V2Error::eparam(
                    "node must belong to the selected batch",
                    "use its b<batch>:n<index> address",
                )
            };
            let (owner, position) = value
                .as_str()
                .and_then(|v| v.split_once(":n"))
                .ok_or_else(invalid)?;
            if owner != format!("b{}", batch.ok_or_else(invalid)?)
                || !position.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(invalid());
            }
            position.parse::<usize>().map_err(|_| invalid())
        })
        .transpose()?;
    let version = req
        .get("version")
        .map(|value| {
            value
                .as_str()
                .filter(|v| matches!(*v, "before" | "after") && index.is_some() && path.is_none())
                .ok_or_else(|| {
                    V2Error::eparam(
                        "version requires a single node and no path filter",
                        "choose before or after",
                    )
                })
        })
        .transpose()?;
    let batches = read_ledger(store)?;
    let visible = |b: &&ledger::LedgerBatch| b.kind != "project" && ledger::visible(b, session);
    if let Some(boundary) = through {
        let last = batches.last().map_or(0, |b| b.id);
        if boundary > last {
            return Err(V2Error::eparam(
                "throughBatch must be an existing ledger boundary or 0",
                format!("the ledger ends at batch #{last}"),
            ));
        }
        // The first later change for each file carries the image at the boundary.
        // Stable ordering keeps the host's target list and the plan identical.
        let mut selected = std::collections::BTreeMap::new();
        for batch in batches.iter().filter(visible).filter(|b| b.id > boundary) {
            for node in batch.nodes.iter().filter(|n| matches(n)) {
                selected.entry(node.file.clone()).or_insert_with(|| {
                    Restore::Snapshot(if node.op == "external" {
                        node.after.clone()
                    } else {
                        node.before.clone()
                    })
                });
            }
        }
        if selected.is_empty() {
            return Err(V2Error::eparam(
                "no nodes changed after that boundary",
                "check the boundary and path filter",
            ));
        }
        return Ok(RollbackTarget {
            label: format!("through batch #{boundary}"),
            nodes: selected.into_iter().collect(),
            reverted: None,
        });
    }
    let target = batches
        .iter()
        .rev()
        .filter(visible)
        .find(|b| latest || Some(b.id) == batch)
        .ok_or_else(|| {
            V2Error::eparam(
                "batch not found",
                "use history to list ledger batches in this session",
            )
        })?;
    let mut nodes = Vec::new();
    for (i, node) in target.nodes.iter().enumerate() {
        if index.is_some_and(|selected| selected != i) || !matches(node) {
            continue;
        }
        let restore = match (node.op.as_str(), version) {
            ("external", Some("before")) => {
                return Err(V2Error::eparam(
                    "external marker has no known before snapshot",
                    "choose the after image",
                ))
            }
            ("external", None) if req["skipExternal"] == true => Restore::SkipExternal,
            ("external", _) | (_, Some("after")) => Restore::Snapshot(node.after.clone()),
            _ => Restore::Snapshot(node.before.clone()),
        };
        nodes.push((node.file.clone(), restore));
    }
    if nodes.is_empty() {
        return Err(V2Error::eparam(
            format!("batch #{} has no matching nodes", target.id),
            "check the node address and path filter",
        ));
    }
    let mut label = format!("batch #{}", target.id);
    if let Some(index) = index {
        label.push_str(&format!(" node {index} ({})", version.unwrap_or("before")));
    }
    Ok(RollbackTarget {
        label,
        nodes,
        reverted: Some(target.id),
    })
}

/// The host authorizes this selection before any workspace bytes are read.
/// A changed ledger invalidates that authorization, including latest/through.
pub fn rollback_targets(req: &Value, root: &str) -> Result<(Value, String), V2Error> {
    let store = ledger::store_for(root);
    let target = rollback_target(&store, req, rollback_session(req)?)?;
    let files: Vec<_> = target.nodes.into_iter().map(|(file, _)| file).collect();
    let (revision, _, _) = ledger::file_digest(&store.ledger_file)?;
    Ok((
        json!({ "files": files, "ledgerRevision": revision }),
        String::new(),
    ))
}

pub fn rollback(req: &Value, workspace_root: &str) -> Result<(Value, String), V2Error> {
    let session = rollback_session(req)?;
    let dry_run = req.get("dryRun").and_then(Value::as_bool).unwrap_or(true);
    let store = ledger::store_for(workspace_root);
    let writer = if dry_run {
        None
    } else {
        Some(ledger::rollback_writer(&store)?)
    };
    let reason = req
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let actor = req
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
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
    let (revision, _, _) = ledger::file_digest(&store.ledger_file)?;
    if req
        .get("expectedLedger")
        .is_some_and(|v| v.as_str() != Some(&revision))
    {
        return Err(V2Error::erev(
            "ledger changed since preview",
            "request a new rollback preview",
        ));
    }
    let target = rollback_target(&store, req, session)?;
    let mut changes = Vec::new();
    let mut nodes = Vec::new();
    let mut identities = Vec::new();
    let mut items = Vec::new();
    let mut lines = Vec::new();
    for (rel, restore) in target.nodes {
        let path = Path::new(&store.root).join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        if path.is_symlink() || (path.try_exists()? && !path.is_file()) {
            return Err(V2Error::eparam(
                format!("rollback needs a regular file: {rel}"),
                "check the recorded file identity",
            ));
        }
        let before = ledger::read_optional_file(&path)?;
        let before_hash = before.as_deref().map(sha256_hex);
        let (after_hash, external) = match restore {
            Restore::Snapshot(hash) => (hash, false),
            Restore::SkipExternal => (before_hash.clone(), true),
        };
        let (action, detail) = if external {
            ("skip", "external marker without a before image".to_owned())
        } else if before_hash == after_hash {
            ("skip", "already at the selected version".to_owned())
        } else {
            let after = after_hash
                .as_ref()
                .map(|hash| {
                    get_blob(&store, hash).ok_or_else(|| {
                        V2Error::eio(
                            format!("snapshot blob for {rel} is missing or corrupt"),
                            "restore the snapshot before retrying",
                        )
                    })
                })
                .transpose()?;
            let bytes = after.as_ref().map_or(0, Vec::len);
            let (action, detail) = if after.is_some() {
                (
                    "restore",
                    format!("restore {bytes}B {} snapshot", target.label),
                )
            } else {
                (
                    "delete",
                    format!("file absent in {} snapshot", target.label),
                )
            };
            let encoding = after
                .as_deref()
                .or(before.as_deref())
                .and_then(|b| std::str::from_utf8(b).ok())
                .map(ledger::detect_encoding);
            nodes.push(LedgerNode {
                file: rel.clone(),
                op: if after.is_none() { "delete" } else { "update" }.into(),
                before: before_hash.clone(),
                after: after_hash.clone(),
                bytes: bytes as u64,
                eol: encoding.map_or("LF", |enc| enc.eol).to_owned(),
                bom: encoding.is_some_and(|enc| enc.bom),
            });
            // The transaction journal persists both snapshots before publication.
            if !dry_run {
                changes.push(ledger::FileChange {
                    path,
                    before,
                    after,
                });
            }
            (action, detail)
        };
        lines.push(format!("  {} {rel} — {detail}", action.to_uppercase()));
        items.push(json!({"file":rel,"action":action,"detail":detail}));
        identities.push((rel, action, before_hash, after_hash));
    }
    let plan_revision = sha256_hex(
        &serde_json::to_vec(&(
            workspace_root,
            session,
            &revision,
            &target.label,
            identities,
        ))
        .unwrap(),
    );
    if req
        .get("expectedPlan")
        .is_some_and(|v| v.as_str() != Some(&plan_revision))
    {
        return Err(V2Error::erev(
            "rollback plan changed since preview",
            "preview the rollback again before executing",
        ));
    }
    let mut value = json!({"dryRun": dry_run, "target": target.label, "items": items,
        "planRevision": plan_revision, "revertedBatch": target.reverted});
    if let Some(writer) = writer {
        let dsh = ledger::parse_dsh_origin(req.get("dsh"))?;
        if changes.is_empty() {
            return Err(V2Error::eparam(
                "nothing to roll back",
                "the selected files are already at the target version",
            ));
        }
        let (batch, ()) = ledger::commit_locked(
            &store,
            &writer,
            &changes,
            "rollback",
            reason,
            actor,
            target.reverted,
            dsh.as_ref(),
            |transaction| {
                for index in 0..changes.len() {
                    transaction.apply(index)?;
                }
                Ok(((), nodes))
            },
        )?;
        value["status"] = json!("applied");
        value["newBatch"] = json!(batch.id);
        lines.insert(
            0,
            format!(
                "rolled back {} — {} file(s) written; recorded as batch #{}",
                target.label,
                changes.len(),
                batch.id
            ),
        );
    } else {
        value["status"] = json!("plan");
        lines.insert(0, format!("rollback plan (dry run) for {}", target.label));
        lines.push(format!("[planRevision={plan_revision}]"));
        if nodes.is_empty() {
            lines.push("Nothing to roll back.".into());
        } else {
            lines.push("To apply, call forge_ops rollback with mode=\"apply\" and this planRevision; keep target and path unchanged and include reason.".into());
        }
    }
    Ok((value, lines.join("\n")))
}
