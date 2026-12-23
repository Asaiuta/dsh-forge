//! Session history, transactional rollback and source dependencies.
pub(crate) mod dependencies;
pub(crate) mod verification;
mod rollback;
pub use rollback::{rollback, rollback_targets};

use crate::budget::V2Error;
use crate::edit_v2::diff_hunks;
use crate::ledger::{self, read_ledger, StorePaths};
use serde_json::{json, Value};
use std::path::Path;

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

pub(crate) fn node_address(raw: &str) -> Option<(u64,usize)> {
    let (batch,node) = raw.strip_prefix('b')?.split_once(":n")?;
    if !batch.bytes().chain(node.bytes()).all(|b|b.is_ascii_digit()) { return None; }
    Some((batch.parse().ok().filter(|id|*id>0)?,node.parse().ok()?))
}

pub fn history(req: &Value, workspace_root: &str) -> Result<(Value, String), V2Error> {
    let store = ledger::store_for(workspace_root);
    let root_session_id = req
        .get("rootSessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            V2Error::eparam(
                "session scope is required",
                "retry from the active DSH Agent session",
            )
        })?;
    let view = req.get("view").map_or(Some("lines"),Value::as_str)
        .filter(|value|matches!(*value, "lines" | "symbols" | "both"))
        .ok_or_else(||V2Error::eparam("unknown history view", "choose lines, symbols or both"))?;
    if req.get("view").is_some() && req.get("batch").is_none() {
        return Err(V2Error::eparam("history view requires batch", "supply a positive batch number"));
    }
    if req.get("batch").is_some_and(|id| id.as_u64().is_none_or(|id|id==0)) {
        return Err(V2Error::eparam("invalid history batch", "pass a positive batch number"));
    }
    let node = req.get("node").map(|v|v.as_str().and_then(node_address)
        .ok_or_else(|| V2Error::eparam("invalid node", "use b1:n0 for the first file of batch 1"))).transpose()?;
    // batch=N returns that batch's snapshot diffs instead of a listing.
    if let Some(batch_id) = req.get("batch").and_then(Value::as_u64) {
        for key in [
            "content", "since", "until", "todoId", "projectId",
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
        if node.is_some_and(|(id,_)|id!=batch_id) {
            return Err(V2Error::eparam("node belongs to another batch", "use the exact bN:nI address"));
        }
        return batch_diff(&store, batch_id, root_session_id, view, node.map(|(_,i)|i));
    }
    let since = req["since"].as_u64().unwrap_or(0);
    let until = req["until"].as_u64().unwrap_or(u64::MAX);
    if since > until { return Err(V2Error::eparam("since exceeds until", "use inclusive Unix milliseconds")); }
    if req.get("projectId").is_some() && req.get("todoId").is_none() {
        return Err(V2Error::eparam("history projectId requires todoId", "select a linked todo"));
    }
    let links = req["todoId"].as_u64().map(|id| crate::project::todo_batches(
        &store,root_session_id,req["projectId"].as_str(),id)).transpose()?;
    let content = req["content"].as_str();
    if content.is_some_and(|s|s.is_empty() || s.len()>2048) {
        return Err(V2Error::eparam("invalid history content", "use a literal substring of 1-2048 bytes"));
    }
    if !store.ledger_file.try_exists()? {
        return Ok((json!({"items":[],"complete":true,"notes":["no ledger yet for this workspace"]}),
            "no ledger yet for this workspace".to_owned()));
    }
    let limit = req["limit"].as_u64().unwrap_or(20).clamp(1,100) as usize;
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
        limit: if content.is_some() { 513 } else { limit+1 },
    };
    let mut batches = ledger::matching_history(&store, &filter, |batch| {
        (since..=until).contains(&batch.ts) && links.as_ref().is_none_or(|ids|ids.contains(&batch.id))
            && node.is_none_or(|(id,i)| batch.id==id && batch.nodes.get(i).is_some_and(|n|filter.path.is_none_or(|p|n.file.contains(p))))
    })?;
    // Only inspect after-images of visible, metadata-matched batches. Never
    // substitute live files or silently claim completeness over unreadable data.
    let mut incomplete = false;
    if let Some(needle) = content {
        incomplete = batches.len()>512;
        batches.truncate(512);
        let mut remaining = 16 * 1024 * 1024;
        let mut visited = 0;
        batches.retain(|batch| batch.nodes.iter().enumerate().any(|(i,n)| {
            if node.is_some_and(|(_,index)|index!=i) || filter.path.is_some_and(|p|!n.file.contains(p)) { return false; }
            let Some(id) = n.after.as_deref() else { return false };
            visited += 1;
            if visited>512 || remaining==0 { incomplete=true; return false; }
            let cap = remaining.min(2*1024*1024);
            match ledger::get_blob_limited(&store,id,cap) {
                Ok(bytes) => {
                    remaining -= bytes.len() as u64;
                    if bytes.contains(&0) { incomplete=true; return false; }
                    match std::str::from_utf8(&bytes) {
                        Ok(text) => text.contains(needle),
                        Err(_) => { incomplete=true; false }
                    }
                }
                Err(_) => { incomplete=true; remaining-=cap; false }
            }
        }));
    }
    let mut items = Vec::new();
    let mut lines = Vec::new();
    let mut bytes = 0;
    for batch in batches.iter().take(limit) {
        let files = batch.nodes.iter().map(|n| format!("{} ({}, {}B)", n.file, n.op, n.bytes)).collect::<Vec<_>>();
        let item = json!({
            "batch":batch.id, "ts":batch.ts, "kind":batch.kind, "actor":batch.actor,
            "dsh":batch.dsh, "reason":batch.reason, "reverted":batch.reverted, "files":files,
        });
        let origin = batch.dsh.as_ref().map(|dsh| format!(" [{}{}{}]",dsh.agent_name,
            dsh.team_id.as_ref().map(|id|format!(" · team {id}")).unwrap_or_default(),
            dsh.task.as_ref().map(|t|format!(" · task {}",t.id)).unwrap_or_default())).unwrap_or_default();
        let line = format!("#{} {} {} by {}{} — {}\n    {}",batch.id,iso_ms(batch.ts),
            batch.kind,batch.actor,origin,batch.reason,files.join(", "));
        bytes += crate::budget::response_bytes(&item,&line) + 2;
        if bytes > crate::budget::PAGE_BYTES - 512 { break; }
        items.push(item);
        lines.push(line);
    }
    let truncated = items.len() < batches.len();
    let mut notes = Vec::new();
    if truncated {
        let note = "history listing reached its row or output limit, narrow filters or request a specific batch";
        notes.push(note);
        lines.push(note.to_owned());
    }
    if lines.is_empty() { lines.push("no ledger entries matched".to_owned()); }
    if incomplete {
        let note="history content scan incomplete (snapshot unavailable, non-text, or budget reached)";
        notes.push(note);
        lines.push(note.to_owned());
    }
    Ok((json!({"items":items,"notes":notes,"truncated":truncated,"scanComplete":!incomplete,"complete":!truncated && !incomplete}),lines.join("\n")))
}

/// One batch's node diffs (history batch= view), rendered as hunks.
fn batch_diff(
    store: &StorePaths,
    batch_id: u64,
    root_session_id: &str,
    view: &str,
    index: Option<usize>,
) -> Result<(Value, String), V2Error> {
    let batches = read_ledger(store)?;
    let Some(batch) = batches.iter().find(|b| b.id == batch_id) else {
        return Err(V2Error::eparam(
            format!("batch {batch_id} not found"),
            "use history to list ledger batches",
        ));
    };
    let visible = ledger::visible(batch, root_session_id);
    if !visible {
        return Err(V2Error::eparam(
            format!("batch {batch_id} not found"),
            "use history to list this session's ledger batches",
        ));
    }
    if index.is_some_and(|i| i>=batch.nodes.len()) {
        return Err(V2Error::eparam("node not found", "check the zero-based file number in this batch"));
    }
    render_selected_diff(store,batch,view,index)
}

/// Only an absent side (create / remove) represents the empty file. A
/// missing, over-budget or corrupt snapshot must never look like a deletion.
pub(crate) fn snapshot(store: &StorePaths, id: Option<&str>) -> Result<String, &'static str> {
    let Some(id) = id else { return Ok(String::new()); };
    let bytes = ledger::get_blob_limited(store,id,16*1024*1024)?;
    if bytes.contains(&0) { return Err("binary"); }
    String::from_utf8(bytes).map_err(|_|"invalidUtf8")
}

// Charge the JSON and model-visible rendering together. Reserve space for
// the envelope, common notes and counters. Do not cut partial hunks or rows.
#[derive(Default)]
struct DiffPage {
    bytes: usize,
    truncated: bool,
    lines: Vec<String>,
    skipped: Vec<Value>,
    notes: Vec<String>,
}

impl DiffPage {
    fn add(&mut self, row:&Value, text:String) -> bool {
        let cost = crate::budget::response_bytes(row,&text)+2;
        if self.bytes + cost > crate::budget::PAGE_BYTES-1024 {
            self.truncated = true;
            return false;
        }
        self.bytes += cost;
        self.lines.push(text);
        true
    }
    fn skip(&mut self, address:&str, path:&str, why:&str) {
        let row = json!({"node":address,"path":path,"reason":why});
        let note = format!("{address} skipped: {why}");
        let cost = crate::budget::response_bytes(&row,&note)+note.len()+6;
        if self.bytes+cost > crate::budget::PAGE_BYTES-1024 {
            self.truncated=true;
        } else {
            self.bytes+=cost;
            self.skipped.push(row);
            self.notes.push(note);
        }
    }
}

fn render_selected_diff(store: &StorePaths, batch: &ledger::LedgerBatch, view: &str, selected: Option<usize>) -> Result<(Value,String), V2Error> {
    use crate::diff_symbols;
    let mut hunks = Vec::new();
    let mut symbols = Vec::new();
    let mut page=DiffPage { truncated:selected.is_none() && batch.nodes.len()>diff_symbols::MAX_FILES, ..Default::default() };
    let mut changes=0;
    let mut coarse = false;
    for (index,node) in batch.nodes.iter().enumerate().filter(|(i,_)|selected.is_none_or(|n|n==*i)).take(diff_symbols::MAX_FILES) {
        let address = format!("b{}:n{index}", batch.id);
        let before = match snapshot(store,node.before.as_deref()) {
            Ok(value) => value, Err(why) => { page.skip(&address,&node.file,why); continue; }
        };
        let after = match snapshot(store,node.after.as_deref()) {
            Ok(value) => value, Err(why) => { page.skip(&address,&node.file,why); continue; }
        };
        if view != "lines" {
            match diff_symbols::compare(&node.file, &before, &after) {
                Ok(delta) => {
                    changes += delta.total;
                    for mut row in delta.rows {
                        row["node"] = json!(address);
                        let text = format!("{address} {} {} {}",node.file,row["change"].as_str().unwrap_or(""),row["qualifiedName"].as_str().unwrap_or(""));
                        if symbols.len()>=diff_symbols::MAX_CHANGES || !page.add(&row,text) {
                            page.truncated=true;
                            break;
                        }
                        symbols.push(row);
                    }
                }
                Err(why) => page.skip(&address,&node.file,why),
            }
        }
        if view == "symbols" { continue; }
        if before.len() + after.len() > 4*1024*1024
            || before.lines().take(100_001).count() + after.lines().take(100_001).count() > 100_000 {
            page.skip(&address,&node.file,"lineDiffLimit");
            continue;
        }
        let (node_hunks, is_coarse) = diff_hunks(&before, &after);
        coarse |= is_coarse;
        let header = format!("{address} {} {} -> {}",node.file,
            node.before.as_deref().unwrap_or("absent"),node.after.as_deref().unwrap_or("absent"));
        if node_hunks.is_empty() { page.add(&Value::Null, format!("{header} (no textual change)")); }
        for hunk in node_hunks {
            if hunk.lines.len()>crate::budget::PAGE_BYTES/16 {
                page.truncated=true;
                break;
            }
            let mut text=format!("{header} {}",hunk.header);
            for line in &hunk.lines {
                text.push('\n');
                text.push_str(line["kind"].as_str().unwrap_or(" "));
                text.push_str(line["text"].as_str().unwrap_or(""));
                if text.len()>crate::budget::PAGE_BYTES { break; }
            }
            if text.len()>crate::budget::PAGE_BYTES { page.truncated=true; break; }
            let mut row = json!({"node":address,"path":node.file,"header":hunk.header});
            row["lines"]=Value::Array(hunk.lines);
            if !page.add(&row,text) { break; }
            hunks.push(row);
        }
    }
    let DiffPage { mut lines, mut notes, skipped, truncated, .. } = page;
    let truncated=truncated || symbols.len()<changes;
    if truncated { notes.push("batch diff limited by file, symbol or output budget".to_string()); }
    if coarse { notes.push("coarse line comparison for large snapshots".to_string()); }
    let total = hunks.len() + symbols.len();
    let mut value = json!({"view":view, "total":total, "complete":!truncated && skipped.is_empty(), "truncated":truncated, "notes":notes, "skipped":skipped});
    if view != "lines" {
        value["symbols"] = Value::Array(symbols);
        value["symbolChanges"] = json!(changes);
        if lines.is_empty() && notes.is_empty() { lines.push("No symbol changes in recorded snapshots.".into()); }
    }
    if view != "symbols" { value["hunks"] = Value::Array(hunks); }
    lines.extend(notes);
    let rendered = lines.join("\n");
    debug_assert!(crate::budget::response_bytes(&value,&rendered)<=crate::budget::PAGE_BYTES);
    Ok((value,rendered))
}

// ---------------------------------------------------------------------------
// Source dependencies
// ---------------------------------------------------------------------------

pub fn trace(req: &Value, workspace_root: &str) -> Result<(Value, String), V2Error> {
    let view = req
        .get("view")
        .and_then(Value::as_str)
        .unwrap_or("dependencies");
    if view != "dependencies" {
        return Err(V2Error::eparam(
            format!("trace view \"{view}\" is unavailable"),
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
    let include_bridge_facts = req
        .get("includeBridgeFacts")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if req
        .get("includeBridgeFacts")
        .is_some_and(|value| !value.is_boolean())
    {
        return Err(V2Error::eparam(
            "includeBridgeFacts must be a boolean",
            "use true to include bounded static IPC/FFI bridge facts",
        ));
    }
    let (rows, bridge_fact_count, bridge_facts_truncated) = trace_files(&files, workspace_root, include_bridge_facts)?;
    let mut lines = Vec::new();
    for row in &rows {
        let rel = row["path"].as_str().unwrap_or_default();
        if row["error"] == "unsupported trace language" {
            lines.push(format!("{rel}: unsupported trace language"));
            continue;
        }
        if row["lang"]=="binary" || row.get("error").is_some() {continue;}
        let language = row["lang"].as_str().unwrap_or_default();
        let partial = row["partial"]==true;
        let imports = row["imports"].as_array().map(Vec::as_slice).unwrap_or_default();
        lines.push(format!(
            "{rel} ({}{})",
            language,
            if partial { ", partial parse" } else { "" }
        ));
        for import in imports {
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
    }
    let mut value = json!({ "view": view });
    value["files"] = Value::Array(rows);
    if include_bridge_facts {
        value["bridgeFactCount"] = json!(bridge_fact_count);
        value["bridgeFactsTruncated"] = json!(bridge_facts_truncated);
    }
    Ok((value, lines.join("\n")))
}

pub(crate) fn trace_files(files: &[String], workspace_root: &str, include_bridge_facts: bool) -> Result<(Vec<Value>, usize, bool), V2Error> {
    let root = Path::new(workspace_root).canonicalize()?;
    let workspace_root = root.to_str().ok_or_else(||V2Error::eparam("invalid workspace path", "use UTF-8 paths"))?;
    let mut scan = dependencies::Scan::new(&root, files)?;
    let mut modules = crate::module_resolver::Modules::for_trace(&root, &scan.files);
    let mut rows = Vec::with_capacity(files.len());
    let mut bridge_fact_count = 0usize;
    let mut bridge_facts_truncated = false;
    const BRIDGE_FACT_CAP: usize = 2_048;
    let mut binary_budget=128*1024*1024u64;
    for i in 0..scan.files.len() {
        let file = &scan.files[i];
        let from=Path::new(file);
        if from.extension().and_then(|e|e.to_str()).is_some_and(|ext|matches!(ext.to_ascii_lowercase().as_str(),"exe"|"dll"|"node"|"so"|"elf"|"wasm")) {
            let rel=rel_forward(workspace_root,file);
            let mut row=json!({"path":rel,"lang":"binary","imports":[],"partial":false});
            if include_bridge_facts {
                let remaining=BRIDGE_FACT_CAP.saturating_sub(bridge_fact_count).min(dependencies::BRIDGE_FACTS_PER_FILE);
                let bytes=std::fs::metadata(from)?.len();
                if remaining==0 || bytes>binary_budget {
                    bridge_facts_truncated=true;
                } else {
                    binary_budget-=bytes;
                    match crate::binary::inspect(from,workspace_root,1,Some(remaining),None) {
                        Ok((binary,_))=>{
                            let exports:Vec<_>=binary["exports"].as_array().into_iter().flatten()
                                .filter_map(|item|item["name"].as_str())
                                .filter(|s|!s.is_empty() && !s.ends_with('…') && !s.starts_with('#'))
                                .map(|name|json!({"factKind":"ffi","kind":"binary-export","path":rel,"lang":binary["binaryFormat"],"name":name,"revision":binary["revision"]})).collect();
                            bridge_facts_truncated |= binary["exportCount"].as_u64().unwrap_or(0)>exports.len() as u64;
                            bridge_fact_count+=exports.len();
                            row["bridgeFacts"]=Value::Array(exports);
                        }
                        Err(e)=>row["error"]=json!(e.message),
                    }
                }
            }
            rows.push(row);
            continue;
        }
        let rel = rel_forward(workspace_root, file);
        let Some(language) = dependencies::trace_language(file) else {
            rows.push(json!({ "path": rel, "lang": null, "imports": [], "error": "unsupported trace language" }));
            continue;
        };
        let input = match scan.take(i) {
            Ok(input) => input,
            Err(error) => {
                rows.push(json!({"path":rel,"lang":language,"imports":[],"error":error.message}));
                continue;
            }
        };
        let from = Path::new(&scan.files[i]);
        let (imports, partial) = input.resolve(workspace_root, from, language, &mut modules);
        let mut row = json!({ "path": rel, "lang": language, "partial": partial });
        if include_bridge_facts {
            let (sites, clipped) = input.bridge_facts(&rel, &imports, BRIDGE_FACT_CAP.saturating_sub(bridge_fact_count));
            bridge_fact_count += sites.len();
            bridge_facts_truncated |= clipped;
            row["bridgeFacts"] = Value::Array(sites);
        }
        row["imports"] = Value::Array(imports);
        scan.remember(i, input);
        rows.push(row);
    }
    scan.finish();
    Ok((rows, bridge_fact_count, bridge_facts_truncated))
}

pub(crate) fn iso_ms(ms: u64) -> String {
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
    use crate::ledger::{LedgerNode, put_blob};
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
        let (preview, _) = rollback(
            &rollback_req(&root, json!({ "throughBatch": 1 })),
            root.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(preview["items"][0]["action"], "restore");
        let mut apply = rollback_req(
            &root,
            json!({ "throughBatch": 1, "dryRun": false, "expectedPlan": preview["planRevision"] }),
        );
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
        let (preview, _) = rollback(
            &rollback_req(&root, json!({ "latest": true })),
            root.to_str().unwrap(),
        )
        .unwrap();
        std::fs::write(&file, "external").unwrap();
        let request = rollback_req(
            &root,
            json!({ "latest": true, "dryRun": false, "expectedPlan": preview["planRevision"] }),
        );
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
        let result = rollback(
            &rollback_req(&root, json!({ "batch": batch, "dryRun": false })),
            root.to_str().unwrap(),
        );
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
    fn history_charges_both_channels_and_does_not_invent_a_missing_side() {
        let root=temp_ws("history-budget");
        let _pin=pin_data(&root);
        seed_history(&root);
        let store=ledger::store_for(root.to_str().unwrap());
        let mut batch=read_ledger(&store).unwrap().remove(0);
        let mut node=batch.nodes[0].clone();
        node.before=None;
        node.after=Some(put_blob(&store,b"function live() { return 42 }").unwrap());
        batch.nodes=(0..50).map(|i|ledger::LedgerNode{file:format!("{}-{i}.ts","文".repeat(90)), ..node.clone()}).collect();
        for view in ["both","lines","symbols"] {
            let (result,rendered)=render_selected_diff(&store,&batch,view,None).unwrap();
            assert_eq!(result["truncated"],true);
            assert_eq!(result["complete"],false);
            assert!(crate::budget::response_bytes(&result,&rendered)<=crate::budget::PAGE_BYTES);
        }
        for node in &mut batch.nodes {
            node.file="x".repeat(2000);
            node.before=Some("0".repeat(64));
        }
        let (result,rendered)=render_selected_diff(&store,&batch,"both",None).unwrap();
        assert_eq!(result["truncated"],true);
        assert_eq!(result["symbols"],json!([]));
        assert_eq!(result["hunks"],json!([]));
        assert_eq!(result["skipped"][0]["reason"],"missingBlob");
        assert!(crate::budget::response_bytes(&result,&rendered)<=crate::budget::PAGE_BYTES);
        for (limit,complete) in [(1,false),(2,true)] {
            let (result,_)=history(&req(&root,json!({"limit":limit})),root.to_str().unwrap()).unwrap();
            assert_eq!(result["complete"],complete);
        }
        let _=std::fs::remove_dir_all(&root);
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
    fn graph_and_callers_share_unambiguous_workspace_modules() {
        let root = temp_ws("module-resolution");
        let _pin = pin_data(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("tsconfig.json"), r#"{
            // JSONC and Unicode must survive config loading.
            "compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"],"别名/*":["src/*"],},},
        }"#).unwrap();
        let files = [
            ("src/same.js", "export function js() {}"),
            ("src/same.ts", "export function ts() {}"),
            ("src/计算.ts", "export function sum() {}"),
            ("src/api.ts", "export { sum as calc } from '@/计算';"),
            ("src/entry.ts", "import './same.js';\nimport '../src/计算';\nimport {sum as f} from '别名/计算';\nimport {calc} from '@/api';\nimport './same';\nf(); calc();"),
            ("index.html", "<!-- <script src='src/same.ts'></script> -->\n<script type='module' src='src/same.js?v=3#run'></script>"),
        ];
        for (name, body) in files { std::fs::write(root.join(name), body).unwrap(); }
        let query = |op: &str, args: Value| {
            crate::query::query(&json!({"root":root,"steps":[{"op":op,"args":args}]}), &mut Default::default()).unwrap().0
        };
        let graph = query("graph", json!({"files":files.map(|f|f.0)}));
        let rows = graph["items"].as_array().unwrap();
        let row = |name: &str| rows.iter().find(|r|r["path"]==name).unwrap();
        let deps = &row("src/entry.ts")["deps"];
        for (i, path) in ["src/same.js", "src/计算.ts", "src/计算.ts", "src/api.ts"].iter().enumerate() {
            assert_eq!(deps[i]["path"], *path, "{graph}");
        }
        assert_eq!(deps[4]["path"], Value::Null, "ambiguous extension must stay unresolved");
        assert_eq!(row("src/计算.ts")["rdeps"].as_array().unwrap().len(), 3);
        assert_eq!(row("src/same.ts")["rdeps"], json!([]));
        assert_eq!(row("index.html")["deps"][0]["path"], "src/same.js");
        assert_eq!(row("index.html")["deps"][0]["line"], 2);
        let calls = query("unitCallers", json!({"target":"src/计算.ts#sum"}));
        assert_eq!(calls["items"][0]["importRelation"], "direct", "{calls}");
        assert_eq!(calls["items"][1]["importRelation"], "reexport", "{calls}");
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
