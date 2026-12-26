//! Bounded layer dependencies and local links whose targets no longer resolve.
//! Historical evidence is limited to this session's verified ledger blobs.
use crate::{
    budget::V2Error,
    ledger::{self, StorePaths},
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const MAX_FILES: usize = 1500;
const MAX_LAYERS: usize = 24;
const MAX_HISTORY: usize = 2000;

fn layer(path: &str, rules: &BTreeMap<String, String>) -> String {
    rules
        .iter()
        .filter(|(k, _)| {
            path == k.as_str()
                || path
                    .strip_prefix(k.as_str())
                    .is_some_and(|s| s.starts_with('/'))
        })
        .max_by_key(|(k, _)| k.len())
        .map(|(_, name)| name.clone())
        .unwrap_or_else(|| {
            path.split_once('/')
                .map_or(".", |(head, _)| head)
                .chars()
                .take(64)
                .collect()
        })
}

fn local_path(from: &str, spec: &str, kind: &str) -> Option<String> {
    let spec = spec.split(['?', '#']).next()?;
    if spec.is_empty() || spec.contains([':', '\\']) || spec.starts_with("//") {
        return None;
    }
    if kind == "import" && !spec.starts_with("./") && !spec.starts_with("../") {
        return None;
    }
    let mut path: Vec<_> = from.split('/').collect();
    path.pop();
    if spec.starts_with('/') {
        path.clear();
    }
    for segment in spec.split('/') {
        match segment {
            "" | "." => (),
            ".." => {
                path.pop()?;
            }
            part => path.push(part),
        }
    }
    (!path.is_empty()).then(|| path.join("/"))
}

fn prior<'a>(
    target: &str,
    recorded: &'a BTreeMap<String, (u64, String)>,
) -> Option<(&'a String, &'a (u64, String))> {
    if let Some(found) = recorded.get_key_value(target) {
        return Some(found);
    }
    let mut matches = Vec::new();
    for ext in ["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"] {
        for candidate in [format!("{target}.{ext}"), format!("{target}/index.{ext}")] {
            if let Some(found) = recorded.get_key_value(&candidate) {
                matches.push(found);
            }
        }
    }
    if matches.len() == 1 {
        matches.pop()
    } else {
        None
    }
}

pub(super) fn inspect(
    store: &StorePaths,
    session: &str,
    rules: &BTreeMap<String, String>,
) -> Result<Value, V2Error> {
    let root = Path::new(&store.root);
    let mut recorded = BTreeMap::new();
    let mut partial = false;
    ledger::visit_batches(store, |batch| {
        if !ledger::visible(&batch, session) {
            return;
        }
        for node in batch.nodes {
            if recorded.len() >= MAX_HISTORY && !recorded.contains_key(&node.file) {
                partial = true;
                continue;
            }
            if let Some(digest) = node.after.or(node.before) {
                recorded.insert(crate::paths::forward(&node.file), (batch.id, digest));
            }
        }
    })?;
    let walked = crate::candidates::collect(&store.root);
    partial |= walked.truncated || walked.walk_errors > 0;
    let mut files: Vec<_> = walked
        .files
        .iter()
        .filter(|rel| crate::lang::detect_lang(rel).is_some_and(crate::facts::supports_trace_facts))
        .collect();
    files.sort();
    let mut remaining = 64 * 1024 * 1024u64;
    let mut selected = Vec::new();
    for rel in files {
        if selected.len() >= MAX_FILES {
            partial = true;
            break;
        }
        let file = root.join(rel);
        let Ok(meta) = file.metadata() else {
            partial = true;
            continue;
        };
        if meta.len() > remaining || meta.len() > crate::budget::READ_SOURCE_BYTES {
            partial = true;
            continue;
        }
        remaining -= meta.len();
        selected.push(file);
    }
    let trace = if selected.is_empty() {
        json!({"files":[]})
    } else {
        crate::govern::trace(
            &json!({"files":selected,"view":"dependencies","includeBridgeFacts":false}),
            &store.root,
        )?
        .0
    };
    let files = trace["files"].as_array().unwrap();
    let mut layers = BTreeMap::<String, usize>::new();
    let mut links = BTreeMap::<(String, String), usize>::new();
    let mut issues = Vec::new();
    let mut unresolved = 0;
    let mut historical = 0;
    let mut external_unknown = 0;
    let mut evidence_budget = 8 * 1024 * 1024u64;
    let mut verified = BTreeSet::new();
    for file in files {
        let path = file["path"].as_str().unwrap_or_default();
        let source = layer(path, rules);
        *layers.entry(source.clone()).or_default() += 1;
        if file.get("error").is_some() || file["partial"] == true {
            partial = true;
        }
        for edge in file["imports"].as_array().into_iter().flatten() {
            if let Some(to) = edge["resolved"].as_str() {
                let dst = layer(to, rules);
                if dst != source {
                    if links.len() >= 4096 && !links.contains_key(&(source.clone(), dst.clone())) {
                        partial = true;
                        continue;
                    }
                    *links.entry((source.clone(), dst)).or_default() += 1;
                }
                continue;
            }
            let spec = edge["spec"].as_str().unwrap_or_default();
            let Some(target) = local_path(path, spec, edge["kind"].as_str().unwrap_or("import"))
            else {
                external_unknown += 1;
                continue;
            };
            unresolved += 1;
            let mut issue =
                json!({"path":path,"line":edge["line"],"spec":spec,"evidence":"unresolved_local"});
            if let Some((former, (batch, digest))) = prior(&target, &recorded) {
                let missing = std::fs::symlink_metadata(root.join(former))
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
                if missing && !verified.contains(digest) {
                    let limit = evidence_budget.min(1024 * 1024);
                    match ledger::get_blob_limited(store, digest, limit) {
                        Ok(bytes) => {
                            evidence_budget -= bytes.len() as u64;
                            verified.insert(digest.clone());
                        }
                        Err(_) => {
                            partial = true;
                            evidence_budget -= limit;
                        }
                    }
                }
                if missing && verified.contains(digest) {
                    historical += 1;
                    issue["evidence"] = json!("recorded_target_missing");
                    issue["batch"] = json!(batch);
                    issue["target"] = json!(former);
                }
            }
            if issues.len() < 16 && issue.to_string().len() < 512 {
                issues.push(issue);
            }
        }
    }
    let mut layers: Vec<_> = layers.into_iter().collect();
    layers.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    let mut links: Vec<_> = links.into_iter().collect();
    links.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    let mut result = json!({"scanned":files.len(),"scanComplete":!partial,"semanticComplete":false,
        "unknownImports":external_unknown,"unresolved":unresolved,"historical":historical,
        "layers":layers.iter().take(MAX_LAYERS).map(|(name,n)|json!({"name":name,"files":n})).collect::<Vec<_>>(),
        "links":links.iter().take(32).map(|((a,b),n)|json!({"from":a,"to":b,"count":n})).collect::<Vec<_>>(),
        "issues":issues,"truncated":layers.len()>MAX_LAYERS||links.len()>32||issues.len()<unresolved});
    for field in ["links", "layers", "issues"] {
        while result.to_string().len() > 14000 && !result[field].as_array().unwrap().is_empty() {
            result[field].as_array_mut().unwrap().pop();
            result["truncated"] = json!(true);
        }
    }
    Ok(result)
}
