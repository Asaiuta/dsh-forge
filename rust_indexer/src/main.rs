//! forge-core stdio JSON-lines transport. Every request gets one reply.

use std::io::{BufRead, BufWriter, Write};
use serde_json::Value;

mod absence;
mod binary;
mod bindings;
mod budget;
mod candidates;
mod collect;
mod compact_render;
mod diff_symbols;
mod diagnostics;
mod dsl;
mod jsonc;
mod documents_v2;
mod edit_tool;
mod edit_v2;
mod facts;
mod fileops;
mod geo;
mod govern;
mod guard;
mod lang;
mod ledger;
mod metadata;
mod metrics;
mod module_resolver;
mod ops;
mod paths;
mod project;
mod query;
mod query_read;
mod read_dispatch;
mod read_v2;
mod references;
mod render;
mod replace_v2;
mod report;
mod revisions;
mod scheduler;
mod search_v2;
mod semantic_index;
mod sfc;
mod source_index;
mod stamp;
mod static_query;
mod symbol;
mod symbols_v2;
mod trigram;
mod v2;
mod walk;
mod watcher;
mod workspace_index;
mod write_impact;

/// The workspace root every v2 method resolves paths against; the TS shell
/// passes it per request.
fn root_of(req: &serde_json::Value) -> String {
    req.get("root")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

/// Protocol v2 dispatch. Every answer is `{v:2, rendered, value}` or
/// `{v:2, error:{code, message, recover}}` — a failure is a value, never a
/// panic, so the sidecar keeps serving the next request.
fn v2_dispatch(
    req: &serde_json::Value,
    id: &serde_json::Value,
    method: &str,
    cursors: &mut v2::CursorStore,
) -> serde_json::Value {
    let dispatch = |cursors: &mut v2::CursorStore| {
        match method {
        "search" => search_v2::search(req, cursors),
        "read" => read_dispatch::read(req, cursors, budget::BatchBudget::Standalone),
        "symbols" => symbols_v2::symbols(req, cursors),
        "query" => query::query(req, cursors),
        "opsPlan" => ops::ops_plan(req, cursors),
        "opsCommit" => ops::ops_commit(req, cursors),
        "history" => govern::history(req, &root_of(req)),
        "trace" => govern::trace(req, &root_of(req)),
        "verificationImports" => govern::verification::imports(req),
        "writeTargets" => edit_tool::ticket_paths(req.get("ticket").and_then(serde_json::Value::as_str).unwrap_or(""), &root_of(req))
            .map(|files| (serde_json::json!({ "files": files }), String::new())),
        "editCapsuleTargets" => edit_tool::edit_capsule_targets(req, &root_of(req)),
        "replaceTargets" => edit_tool::replacement_targets(req, &root_of(req)),
        "edit" => ops::dispatch_edit_with_revs(req, &root_of(req)),
        "fileops" => ops::dispatch_fileops_with_revs(req, &root_of(req)),
        "recoveryTargets" => ledger::recovery_targets(&ledger::store_for(&root_of(req)))
            .map(|files| (serde_json::json!({ "files": files.iter().map(|file| file.to_string_lossy().into_owned()).collect::<Vec<_>>() }), String::new())),
        "project" => project::project(req, &root_of(req)),
        "report" => report::export(req, &root_of(req)),
        "rollbackTargets" => govern::rollback_targets(req, &root_of(req)),
        "rollback" => govern::rollback(req, &root_of(req)),
        "forgetRevisions" => {
            if let Some(scope) = req.get("revScope").and_then(serde_json::Value::as_str) {
                revisions::forget(scope);
            }
            Ok((serde_json::json!({ "ok": true }), String::new()))
        }
        _ => Err(budget::V2Error::eparam(
            format!("unknown method {method}"),
            "use a supported forge-core v2 method",
        )),
    }
    };
    // Query performs the same check after parsing and resolving Git inputs.
    let consistent = |store: &mut v2::CursorStore| {
        ledger::with_consistent_read(&ledger::store_for(&root_of(req)), || dispatch(store))
    };
    let result = match method {
        "search" | "read" | "symbols" => cursors.read_page(consistent),
        "history" | "trace" | "replaceTargets" | "rollbackTargets" => consistent(cursors),
        "rollback" if req["dryRun"] != false => consistent(cursors),
        _ => dispatch(cursors),
    };
    reply(id, result)
}

fn reply(id: &Value, result: Result<(Value, String), budget::V2Error>) -> Value {
    match result {
        Ok((value, rendered)) => v2::ok_response(id, rendered, value),
        Err(error) => v2::error_response(id, &error),
    }
}

fn dispatch(req: &Value, cursors: &mut v2::CursorStore) -> Value {
    let id = &req["id"];
    let method = req["method"].as_str().unwrap_or("");
    match method {
        "ping" if req["cacheStats"] == true => serde_json::json!({"id":id,"ok":true,"semanticCache":semantic_index::stats()}),
        "ping" => serde_json::json!({ "id": id, "ok": true }),
        "resetCache" => {
            let root = root_of(req);
            let path = (!root.is_empty()).then(|| std::path::Path::new(&root));
            source_index::reset(path);
            semantic_index::reset(path);
            govern::dependencies::reset(path);
            query::adjacency::reset();
            trigram::clear_cache();
            if root.is_empty() {
                workspace_index::invalidate_all();
            } else {
                workspace_index::invalidate_workspace(&root);
            }
            serde_json::json!({ "id": id, "ok": true })
        }
        _ => v2_dispatch(req, id, method, cursors),
    }
}

fn main() {
    rayon::ThreadPoolBuilder::new()
        .stack_size(4 * 1024 * 1024)
        .build_global()
        .expect("initialize the shared Rayon pool");
    let reader = std::io::stdin().lock();
    let mut writer = BufWriter::new(std::io::stdout());
    let served = scheduler::run(
        reader.lines().map_while(Result::ok),
        |job, cursors| {
            // A worker panic leaves in-flight effects unknown. Fail the transport
            // immediately, even when stdin is idle; never replay the request.
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.execute(cursors)))
                .unwrap_or_else(|_| std::process::exit(1))
        },
        move |response| {
            if serde_json::to_writer(&mut writer, &response).is_err()
                || writer.write_all(b"\n").is_err()
                || writer.flush().is_err()
            {
                std::process::exit(1);
            }
        },
    );
    if served.is_err() {
        std::process::exit(1);
    }
    semantic_index::drain();
}
