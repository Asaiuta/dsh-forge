//! Join only observed, bounded static facts. An API key is tied to its own
//! preload method, never every channel mentioned in the preload file.
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

// Opposite signs form a compatible pair. Keep the two directions and the
// two IPC protocols separate even when the literal channel is the same.
fn role(kind: &str, site: &Value) -> i8 {
    let side = site["side"].as_str().unwrap_or_default();
    match kind {
        "ipc_channel_candidate" => match (side, site["method"].as_str()) {
            ("call", Some("invoke")) => 1,
            ("register", Some("handle" | "handleOnce" | "addHandler")) => -1,
            ("call", Some("send" | "sendSync" | "postMessage")) => 2,
            ("register", Some("on" | "once" | "addListener")) => -2,
            ("push", Some("send")) => 3,
            ("call", Some("on" | "once" | "addListener")) => -3,
            _ => 0,
        },
        "ffi_symbol_candidate" => match site["kind"].as_str() {
            Some("import" | "foreign-declaration" | "c-linkage-declaration") => 1,
            Some("export" | "source-export" | "c-linkage-definition" | "binary-export") => -1,
            _ => 0,
        },
        _ => match side {
            "expose" | "define" => 1,
            "use" => -1,
            _ => 0,
        },
    }
}

pub fn bridge_groups(files: &[Value], clipped: &mut bool) -> Vec<Value> {
    collect(files, clipped, false, None)
}

pub fn bridge_issues(files: &[Value], clipped: &mut bool, key: Option<&str>) -> Vec<Value> {
    collect(files, clipped, true, key)
}

/// An unknown or ambiguous window keeps the unscoped static candidates. Only
/// a unique, observed page-to-preload binding can rule a candidate out.
type Preloads<'a> = BTreeMap<&'a str, Option<&'a str>>;

fn page_preloads(files: &[Value]) -> Preloads<'_> {
    let scanned: BTreeSet<_> = files
        .iter()
        .filter(|file| file["error"].is_null() && file["partial"] != true)
        .filter_map(|file| file["path"].as_str())
        .collect();
    let mut bindings = BTreeMap::new();
    for file in files {
        for edge in file["imports"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|e| e["kind"] == "page")
        {
            let Some(page) = edge["resolved"].as_str() else {
                continue;
            };
            let preload = edge["preload"]
                .as_str()
                .filter(|p| scanned.contains(p) && file["partial"] != true);
            let current = bindings.entry(page).or_insert(preload);
            if *current != preload {
                *current = None;
            }
        }
    }
    bindings
}

fn client_pages(site: &Value) -> impl Iterator<Item = &str> {
    site["pages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn visible_clients(uses: &[Value], providers: &BTreeSet<&str>, bindings: &Preloads) -> Vec<Value> {
    uses.iter()
        .filter_map(|site| {
            let mut site = site.clone();
            if let Some(pages) = site.get_mut("pages").and_then(Value::as_array_mut) {
                pages.retain(|page| {
                    page.as_str()
                        .and_then(|p| bindings.get(p))
                        .copied()
                        .flatten()
                        .is_none_or(|preload| providers.contains(preload))
                });
                if pages.is_empty() {
                    return None;
                }
            }
            Some(site)
        })
        .collect()
}

/// Keep only pages on which the opposite site can run. An unattached
/// script is an unknown, so it cannot exclude another script's pages.
fn scope_globals(sites: &mut Vec<Value>) {
    let mut pages = [BTreeSet::new(), BTreeSet::new()];
    let mut unknown = [false; 2];
    let side = |s: &Value| usize::from(s["side"] == "define");
    for site in sites.iter() {
        let index = side(site);
        unknown[index] |= !site["pages"].is_array();
        pages[index].extend(client_pages(site).map(str::to_owned));
    }
    sites.retain_mut(|site| {
        let other = 1 - side(site);
        if unknown[other] {
            return true;
        }
        let Some(visible) = site.get_mut("pages").and_then(Value::as_array_mut) else {
            return true;
        };
        visible.retain(|page| page.as_str().is_some_and(|p| pages[other].contains(p)));
        !visible.is_empty()
    });
}

fn same_page(a: &Value, b: &Value) -> bool {
    !a["pages"].is_array()
        || !b["pages"].is_array()
        || client_pages(a).any(|p| client_pages(b).any(|q| p == q))
}

fn collect(
    files: &[Value],
    clipped: &mut bool,
    issues: bool,
    requested: Option<&str>,
) -> Vec<Value> {
    let mut groups = BTreeMap::<(&str, String), Vec<Value>>::new();
    let bindings = page_preloads(files);
    let mut pages = BTreeMap::<&str, BTreeSet<&str>>::new();
    for file in files {
        for edge in file["imports"].as_array().into_iter().flatten() {
            if edge["kind"] == "script" {
                if let (Some(script), Some(page)) =
                    (edge["resolved"].as_str(), file["path"].as_str())
                {
                    pages.entry(script).or_default().insert(page);
                }
            }
        }
    }
    let wrappers: BTreeMap<_, _> = files
        .iter()
        .flat_map(|file| file["bridgeFacts"].as_array().into_iter().flatten())
        .filter(|f| f["factKind"] == "wrappers")
        .filter_map(|f| Some(((f["path"].as_str()?, f["name"].as_str()?), f)))
        .collect();
    let mut exposed = BTreeSet::<String>::new();
    let mut namespaces = BTreeSet::new();
    let mut clients = BTreeMap::<String, Vec<Value>>::new();
    for fact in files
        .iter()
        .flat_map(|file| file["bridgeFacts"].as_array().into_iter().flatten())
    {
        let name = fact["name"].as_str().unwrap_or_default();
        let mut site = Map::new();
        for key in [
            "path", "line", "symbol", "side", "method", "kind", "lang", "abi", "via", "api",
            "revision",
        ] {
            if let Some(value) = fact.get(key) {
                site.insert(key.into(), value.clone());
            }
        }
        if let Some(found) = fact["path"].as_str().and_then(|p| pages.get(p)) {
            site.insert(
                "pages".into(),
                json!(found.iter().take(8).collect::<Vec<_>>()),
            );
            if found.len() > 8 {
                site.insert("pagesTruncated".into(), json!(true));
                if issues
                    || matches!(
                        fact["factKind"].as_str(),
                        Some("bridge" | "globalsDefined" | "globalsUsed")
                    )
                {
                    *clipped = true;
                }
            }
        } else if let Some(page) = fact["path"].as_str().filter(|p| {
            bindings.contains_key(p)
                || p.to_ascii_lowercase().ends_with(".html")
                || p.to_ascii_lowercase().ends_with(".htm")
        }) {
            site.insert("pages".into(), json!([page]));
        }
        let (kind, key) = match fact["factKind"].as_str() {
            Some("ipc")
                if matches!(fact["via"].as_str(), Some("literal" | "const" | "wrapper")) =>
            {
                (
                    "ipc_channel_candidate",
                    fact["channel"].as_str().unwrap_or_default(),
                )
            }
            Some("ipc")
                if issues
                    && fact["via"] == "dynamic"
                    && role("ipc_channel_candidate", fact) != 0 =>
            {
                // Expressions cannot join literal channels, even if the text
                // of an identifier happens to equal a registered channel.
                let Some(expr) = fact["expr"].as_str() else {
                    continue;
                };
                site.insert("expr".into(), json!(expr));
                ("dynamic_channel", expr)
            }
            Some("deferredCalls") => {
                let (Some(module), Some(imported)) =
                    (fact["module"].as_str(), fact["imported"].as_str())
                else {
                    continue;
                };
                let Some(wrapper) = wrappers.get(&(module, imported)) else {
                    continue;
                };
                site.insert("side".into(), wrapper["side"].clone());
                site.insert("method".into(), wrapper["method"].clone());
                site.insert("via".into(), json!("imported_wrapper"));
                site.insert("wrapper".into(), json!({"path":module,"name":imported}));
                (
                    "ipc_channel_candidate",
                    fact["channel"].as_str().unwrap_or_default(),
                )
            }
            Some("ffi") => ("ffi_symbol_candidate", name),
            Some("globalsDefined" | "globalsUsed") => {
                if issues && fact["nested"] == true {
                    continue;
                }
                site.insert(
                    "side".into(),
                    json!(if fact["factKind"] == "globalsDefined" {
                        "define"
                    } else {
                        "use"
                    }),
                );
                ("global_candidate", name)
            }
            Some("exposes") if fact["dynamic"] != true && !name.is_empty() => {
                namespaces.insert(name);
                for key in fact["keys"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .take(128)
                {
                    if key.is_empty() || key.contains('.') || name.contains('.') {
                        continue;
                    }
                    let api = format!("{name}.{key}");
                    if exposed.len() >= 2048 {
                        *clipped = true;
                        break;
                    }
                    exposed.insert(api.clone());
                    let mut source = site.clone();
                    source.insert("side".into(), json!("expose"));
                    groups
                        .entry(("preload_api_candidate", api))
                        .or_default()
                        .push(Value::Object(source));
                }
                continue;
            }
            Some("bridge")
                if fact["receiver"]["local"] == false && fact["receiver"]["uncertain"] == false =>
            {
                let Some(object) = fact["receiver"]["object"].as_str() else {
                    continue;
                };
                if object.is_empty() || name.is_empty() {
                    continue;
                }
                let api = format!("{object}.{name}");
                site.insert("side".into(), json!("use"));
                site.insert("api".into(), json!(api));
                clients.entry(api).or_default().push(Value::Object(site));
                continue;
            }
            _ => continue,
        };
        if key.trim().is_empty() {
            continue;
        }
        groups
            .entry((kind, key.to_owned()))
            .or_default()
            .push(Value::Object(site));
    }
    if issues {
        return diagnose(
            files, groups, clients, namespaces, &bindings, requested, clipped,
        );
    }
    for api in &exposed {
        if let Some(uses) = clients.get(api) {
            let sites = groups
                .entry(("preload_api_candidate", api.clone()))
                .or_default();
            sites.retain(|site| {
                uses.iter().any(|usage| {
                    !usage["pages"].is_array()
                        || client_pages(usage).any(|page| {
                            bindings
                                .get(page)
                                .copied()
                                .flatten()
                                .is_none_or(|preload| site["path"] == preload)
                        })
                })
            });
            let providers = sites.iter().filter_map(|s| s["path"].as_str()).collect();
            let matching = visible_clients(uses, &providers, &bindings);
            sites.extend(matching);
        }
    }
    groups.into_iter().filter_map(|((kind, key), mut sites)| {
        if kind == "global_candidate" { scope_globals(&mut sites); }
        // Exclude unrelated sites even when a different pair did match. Only
        // two distinct paths per role are needed for this cross-file check.
        let mut paths = BTreeMap::<i8, BTreeSet<String>>::new();
        for site in &sites {
            let Some(path) = site["path"].as_str() else {continue;};
            let set = paths.entry(role(kind, site)).or_default();
            if set.len() < 2 {set.insert(path.to_owned());}
        }
        sites.retain(|s| {
            let r = role(kind, s);
            r != 0 && paths.get(&-r).is_some_and(|p| p.iter().any(|path| s["path"] != *path))
        });
        if sites.len() < 2 {return None;}
        // Preserve both sides on the first page of a heavily used channel.
        let first = role(kind, &sites[0]);
        let peer = sites.iter().position(|s| role(kind, s) == -first && s["path"] != sites[0]["path"]
            && (kind != "global_candidate" || same_page(&sites[0], s)))?;
        sites.swap(1, peer);
        if kind == "ipc_channel_candidate" {
            let names: BTreeSet<_> = sites.iter().filter_map(|s| s["api"].as_str().map(str::to_owned)).collect();
            for api in names {
                if exposed.contains(&api) {
                    if let Some(uses) = clients.get(&api) {
                        let providers = sites.iter().filter(|s| s["api"] == api).filter_map(|s| s["path"].as_str()).collect();
                        let matching = visible_clients(uses, &providers, &bindings);
                        sites.extend(matching);
                    }
                }
            }
        }
        let total = sites.len();
        *clipped |= total > 8 || sites.iter().any(|s| s["pagesTruncated"] == true);
        Some(json!({"kind":kind,"key":key,"totalSites":total,"sitesTruncated":total>8,
            "sites":sites.into_iter().take(8).collect::<Vec<_>>(), "evidence":"static_candidate","semanticComplete":false}))
    }).collect()
}

/// Keep negative observations separate from compatible pairs. Roles come
/// from resolved page and preload links, never from filenames alone.
fn diagnose(
    files: &[Value],
    groups: BTreeMap<(&str, String), Vec<Value>>,
    clients: BTreeMap<String, Vec<Value>>,
    namespaces: BTreeSet<&str>,
    bindings: &Preloads,
    requested: Option<&str>,
    clipped: &mut bool,
) -> Vec<Value> {
    let mut roles = BTreeMap::<&str, BTreeSet<&str>>::new();
    let mut order = BTreeMap::<&str, BTreeMap<&str, usize>>::new();
    let mut nonblocking = BTreeSet::new();
    for file in files {
        let Some(path) = file["path"].as_str() else {
            continue;
        };
        for (index, edge) in file["imports"].as_array().into_iter().flatten().enumerate() {
            let Some(target) = edge["resolved"].as_str() else {
                continue;
            };
            match edge["kind"].as_str() {
                Some("preload" | "page") => {
                    roles.entry(path).or_default().insert("main");
                    let role = if edge["kind"] == "preload" {
                        "preload"
                    } else {
                        "renderer"
                    };
                    roles.entry(target).or_default().insert(role);
                }
                Some("script")
                    if path.to_ascii_lowercase().ends_with(".html")
                        || path.to_ascii_lowercase().ends_with(".htm") =>
                {
                    roles.entry(target).or_default().insert("renderer");
                    if edge["blocking"] == true {
                        order
                            .entry(path)
                            .or_default()
                            .entry(target)
                            .or_insert(index);
                    } else {
                        nonblocking.insert((path, target));
                    }
                }
                _ => {}
            }
        }
    }
    let mut results = Vec::new();
    let mut warn = |kind: &str, key: &str, code: &str, sites: Vec<&Value>, page: Option<&str>| {
        if requested.is_some_and(|filter| filter != key) {
            return;
        }
        if results.len() >= 2048 {
            *clipped = true;
            return;
        }
        let total = sites.len();
        *clipped |= total > 8 || sites.iter().any(|s| s["pagesTruncated"] == true);
        let mut row = json!({"kind":kind,"key":key,"issue":code,"evidence":"static_candidate",
            "semanticComplete":false,"totalSites":total,"sitesTruncated":total>8,
            "sites":sites.into_iter().take(8).collect::<Vec<_>>()});
        if let Some(page) = page {
            row["page"] = json!(page);
            if code == "missing_exposure" {
                row["preload"] = json!(bindings.get(page));
            }
            for site in row["sites"].as_array_mut().into_iter().flatten() {
                site["pages"] = json!([page]);
            }
        }
        results.push(row);
    };
    for (api, uses) in &clients {
        let Some((object, _)) = api.split_once('.') else {
            continue;
        };
        if !namespaces.contains(object) && requested != Some(api.as_str()) {
            continue;
        }
        let providers = groups
            .get(&("preload_api_candidate", api.clone()))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut missing = BTreeMap::<Option<&str>, Vec<&Value>>::new();
        for usage in uses {
            let mut unbound = !usage["pages"].is_array();
            for page in client_pages(usage) {
                if let Some(Some(preload)) = bindings.get(page) {
                    if !providers.iter().any(|s| s["path"] == *preload) {
                        missing.entry(Some(page)).or_default().push(usage);
                    }
                } else {
                    unbound = true;
                }
            }
            if unbound && providers.is_empty() {
                missing.entry(None).or_default().push(usage);
            }
        }
        for (page, sites) in missing {
            warn(
                "preload_api_candidate",
                api,
                "missing_exposure",
                sites,
                page,
            );
        }
    }
    for ((kind, key), mut sites) in groups {
        if requested.is_some_and(|filter| filter != key) {
            continue;
        }
        if matches!(
            kind,
            "ipc_channel_candidate" | "dynamic_channel" | "preload_api_candidate"
        ) {
            let output_kind = if kind == "dynamic_channel" {
                "ipc_channel_candidate"
            } else {
                kind
            };
            for site in &mut sites {
                if let Some(found) = site["path"]
                    .as_str()
                    .and_then(|p| roles.get(p))
                    .filter(|set| set.len() == 1)
                {
                    site["role"] = json!(found.first());
                }
            }
            for site in &sites {
                if matches!(
                    (site["role"].as_str(), site["side"].as_str()),
                    (Some("main"), Some("call"))
                        | (Some("main" | "renderer"), Some("expose"))
                        | (Some("preload" | "renderer"), Some("register" | "push"))
                ) {
                    warn(output_kind, &key, "role_conflict", vec![site], None);
                }
                if kind == "dynamic_channel" {
                    warn(output_kind, &key, "dynamic_channel", vec![site], None);
                    continue;
                }
                if kind == "preload_api_candidate" {
                    continue;
                }
                let r = role(kind, site);
                if r <= 0 || sites.iter().any(|s| role(kind, s) == -r) {
                    continue;
                }
                let wrong = sites
                    .iter()
                    .find(|s| matches!((r, role(kind, s)), (1, -2) | (2, -1)));
                if let Some(peer) = wrong {
                    warn(kind, &key, "protocol_mismatch", vec![site, peer], None);
                } else {
                    warn(kind, &key, "missing_receiver", vec![site], None);
                }
            }
        } else if kind == "global_candidate" {
            // Only compare top-level sites in parser-blocking scripts on the
            // same page. A callback may execute long after its script loaded.
            for usage in sites
                .iter()
                .filter(|s| s["side"] == "use" && s["symbol"].is_null())
            {
                for page in usage["pages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    let Some(scripts) = order.get(page) else {
                        continue;
                    };
                    let Some(used) = usage["path"].as_str().and_then(|p| scripts.get(p)) else {
                        continue;
                    };
                    if sites.iter().any(|s| {
                        s["side"] == "define"
                            && s["symbol"].is_null()
                            && s["path"]
                                .as_str()
                                .is_some_and(|p| nonblocking.contains(&(page, p)))
                    }) {
                        continue;
                    }
                    let earliest = sites
                        .iter()
                        .filter(|s| s["side"] == "define" && s["symbol"].is_null())
                        .filter_map(|s| Some((scripts.get(s["path"].as_str()?)?, s)))
                        .min_by_key(|(position, _)| *position);
                    if let Some((defined, definition)) = earliest {
                        if defined > used {
                            warn(
                                kind,
                                &key,
                                "load_order",
                                vec![usage, definition],
                                Some(page),
                            );
                        }
                    }
                }
            }
        }
    }
    results
}
