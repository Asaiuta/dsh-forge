//! Private plans belong to a DSH root session. Only explicitly registered plans
//! are shared inside this workspace. Selecting one never changes filesystem scope.
mod canvas;
use crate::budget::{response_bytes, V2Error, PAGE_BYTES};
use crate::guard::{self, sha256_hex};
use crate::ledger::{self, StorePaths};
use crate::report::{self, plain};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const MAX_TODOS: usize = 100;
const MAX_METADATA: u64 = 128 * 1024;
const MAX_CHECK_FILES: usize = 200;
const MAX_CHECK_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Todo {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    batches: Vec<u64>,
    id: u64,
    text: String,
    done: bool,
    actor: String,
    updated_at: u64,
    #[serde(default)]
    status: String,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Board {
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    participants: Vec<String>,
    #[serde(default)]
    topics: Vec<Topic>,
    #[serde(default)]
    layers: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Topic {
    actor: String,
    text: String,
    updated_at: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Project {
    version: u32,
    project_id: String,
    root_session_id: String,
    name: String,
    revision: u64,
    todos: Vec<Todo>,
    #[serde(default)]
    board: Board,
}

pub fn project_id(root: &str) -> Result<String, V2Error> {
    let path = Path::new(root).canonicalize()?;
    let key = path.to_str().ok_or_else(|| {
        V2Error::eparam("workspace path is not UTF-8", "choose a UTF-8 workspace")
    })?;
    #[cfg(windows)]
    let key = key.to_lowercase();
    Ok(format!("p-{}", &sha256_hex(key.as_bytes())[..24]))
}

fn metadata_file(store: &StorePaths, session: &str) -> PathBuf {
    store
        .dir
        .join("projects")
        .join(format!("{}.json", sha256_hex(session.as_bytes())))
}

fn read(store: &StorePaths, session: &str) -> Result<Project, V2Error> {
    let id = project_id(&store.root)?;
    let file = metadata_file(store, session);
    let invalid = || {
        V2Error::eio(
            "project metadata invalid or outside current session",
            "preserve the project file and inspect the saved metadata",
        )
    };
    let mut reader = match std::fs::File::open(file) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let name = Path::new(&store.root)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("workspace");
            return Ok(Project {
                version: 1,
                project_id: id,
                root_session_id: session.to_owned(),
                name: name.to_owned(),
                revision: 0,
                todos: vec![],
                board: Board::default(),
            });
        }
        Err(e) => return Err(e.into()),
    };
    use std::io::Read;
    let mut bytes = Vec::new();
    reader
        .by_ref()
        .take(MAX_METADATA + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_METADATA {
        return Err(invalid());
    }
    let mut state: Project = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    for todo in &mut state.todos {
        if todo.status.is_empty() {
            todo.status = if todo.done { "done" } else { "open" }.into();
        }
    }
    if state.version != 1
        || state.project_id != id
        || state.root_session_id != session
        || state.revision == 0
        || state.todos.len() > MAX_TODOS
        || state
            .todos
            .iter()
            .enumerate()
            .any(|(i, t)| t.id != 1 + i as u64)
    {
        return Err(invalid());
    }
    Ok(state)
}

pub(crate) fn todo_batches(store: &StorePaths, session: &str, project: Option<&str>, id: u64) -> Result<Vec<u64>, V2Error> {
    let workspace = project_id(&store.root)?;
    let plan = match project {
        Some(key) if key != workspace => catalog(store, &workspace)?.projects.into_iter()
            .find(|p| p.project_id == key).ok_or_else(|| param("unknown projectId"))?,
        _ => read(store, session)?,
    };
    plan.todos.into_iter().find(|t| t.id == id).map(|t| t.batches).ok_or_else(|| param("unknown todoId"))
}

fn heading(state: &Project) -> String {
    if state.revision == 0 {
        return String::new();
    }
    let mut text = format!(
        "## 工程 {} · 当前待办（版本 {}）\n\n",
        plain(&state.name),
        state.revision
    );
    for todo in &state.todos {
        text.push_str(&format!(
            "- [{}] #{} {} · {}\n",
            if todo.done { "x" } else { " " },
            todo.id,
            plain(&todo.text),
            plain(&todo.actor)
        ));
    }
    text
}

pub fn report_heading(store: &StorePaths, session: &str) -> Result<String, V2Error> {
    read(store, session).map(|state| heading(&state))
}

fn param(message: &str) -> V2Error {
    V2Error::eparam(
        message,
        "use info for the current projectId, revision and todo IDs",
    )
}

fn label(req: &Value, key: &str, max: usize) -> Result<String, V2Error> {
    req[key]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty() && t.len() <= max && !t.chars().any(char::is_control))
        .map(str::to_owned)
        .ok_or_else(|| {
            param(&format!(
                "{key} must be a nonblank single line up to {max} bytes"
            ))
        })
}

const MAX_PROJECTS: usize = 64;
const MAX_CATALOG_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Catalog {
    workspace_id: String,
    projects: Vec<Project>,
}

fn catalog_file(store: &StorePaths) -> PathBuf {
    store.dir.join("projects").join("shared.v1.json")
}
fn catalog(store: &StorePaths, workspace_id: &str) -> Result<Catalog, V2Error> {
    use std::io::Read;
    let mut bytes = Vec::new();
    match std::fs::File::open(catalog_file(store)) {
        Ok(file) => {
            file.take(MAX_CATALOG_BYTES + 1).read_to_end(&mut bytes)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Catalog {
                workspace_id: workspace_id.into(),
                projects: vec![],
            })
        }
        Err(e) => return Err(e.into()),
    }
    let invalid = || {
        V2Error::eio(
            "invalid shared project catalog",
            "inspect the workspace project metadata",
        )
    };
    if bytes.len() as u64 > MAX_CATALOG_BYTES {
        return Err(invalid());
    }
    let catalog: Catalog = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if catalog.workspace_id != workspace_id
        || catalog.projects.len() > MAX_PROJECTS
        || catalog.projects.iter().enumerate().any(|(i, p)| {
            p.project_id != format!("{workspace_id}-{}", i + 1)
                || p.version != 1
                || p.revision == 0
                || !p.root_session_id.is_empty()
                || p.todos.len() > MAX_TODOS
                || p.todos
                    .iter()
                    .enumerate()
                    .any(|(n, t)| t.id != n as u64 + 1 || t.done != (t.status == "done"))
        })
    {
        return Err(invalid());
    }
    Ok(catalog)
}

fn mutate(req: &Value, state: &mut Project, session: &str, action: &str) -> Result<(), V2Error> {
    let author = ledger::parse_dsh_origin(req.get("dsh"))?
        .ok_or_else(|| param("an active DSH Agent is required"))?;
    if author
        .root_session_id
        .as_deref()
        .unwrap_or(&author.session_id)
        != session
    {
        return Err(param("root session mismatch"));
    }
    let actor = author.agent_name;
    if actor.len() > 256 {
        return Err(param("agent name exceeds 256 bytes"));
    }
    let now = ledger::now_ms();
    if matches!(action, "create" | "register") {
        if state.revision != 0 {
            return Err(param("project already exists"));
        }
        if req.get("name").is_some() {
            state.name = label(req, "name", 128)?;
        }
    } else {
        if state.revision == 0 {
            return Err(param("create the current project before editing todos"));
        }
        if req["revision"].as_u64() != Some(state.revision) {
            return Err(V2Error::erev(
                "project revision changed or omitted",
                "refresh info before updating the plan",
            ));
        }
        if state.board.archived && action != "restore" {
            return Err(param("restore the archived project before making changes"));
        }
        match action {
            "archive" => state.board.archived = true,
            "restore" if state.board.archived => state.board.archived = false,
            "restore" => return Err(param("project is already active")),
            "topic" => {
                if state.board.topics.len() >= 100 {
                    return Err(param("topic capacity reached (100)"));
                }
                state.board.topics.push(Topic {
                    actor: actor.clone(),
                    text: label(req, "text", 384)?,
                    updated_at: now,
                });
            }
            "layer" | "unlayer" => {
                let prefix = label(req, "prefix", 160)?.trim_end_matches('/').to_owned();
                if prefix.contains([':', '\\'])
                    || prefix.split('/').any(|p| matches!(p, "" | "." | ".."))
                {
                    return Err(param("use a workspace-relative layer prefix"));
                }
                if action == "unlayer" {
                    if state.board.layers.remove(&prefix).is_none() {
                        return Err(param("unknown layer prefix"));
                    }
                } else {
                    state.board.layers.insert(prefix, label(req, "name", 64)?);
                    if state.board.layers.len() > 16 {
                        return Err(param("layer capacity reached (16)"));
                    }
                }
            }
            "todo" => {
                let status = match (req.get("done"), req.get("status")) {
                    (Some(Value::Bool(done)), None) => Some(if *done { "done" } else { "open" }),
                    (None, Some(Value::String(s)))
                        if matches!(s.as_str(), "open" | "in_progress" | "blocked" | "done") =>
                    {
                        Some(s.as_str())
                    }
                    (None, None) => None,
                    _ => return Err(param("choose one valid todo status")),
                };
                if let Some(id) = req.get("todoId") {
                    let todo = state
                        .todos
                        .iter_mut()
                        .find(|t| Some(t.id) == id.as_u64())
                        .ok_or_else(|| param("unknown todoId"))?;
                    if req.get("text").is_none() && status.is_none() && req.get("linkBatch").is_none() {
                        return Err(param("set text, status or linkBatch to update a todo"));
                    }
                    if req.get("text").is_some() {
                        todo.text = label(req, "text", 384)?;
                    }
                    if let Some(s) = status {
                        todo.status = s.to_owned();
                        todo.done = s == "done";
                    }
                    todo.actor = actor.clone();
                    todo.updated_at = now;
                } else {
                    if state.todos.len() >= MAX_TODOS {
                        return Err(param("project todo capacity reached (100)"));
                    }
                    let status = status.unwrap_or("open");
                    state.todos.push(Todo {
                        batches: Vec::new(),
                        id: state.todos.len() as u64 + 1,
                        text: label(req, "text", 384)?,
                        done: status == "done",
                        status: status.to_owned(),
                        actor: actor.clone(),
                        updated_at: now,
                    });
                }
            }
            _ => return Err(param("invalid project action")),
        }
    }
    if !state.board.participants.contains(&actor) {
        if state.board.participants.len() >= 64 {
            return Err(param("participant capacity reached (64)"));
        }
        state.board.participants.push(actor);
    }
    state.revision = state
        .revision
        .checked_add(1)
        .ok_or_else(|| param("project revision limit reached"))?;
    Ok(())
}

fn summary(state: &Project) -> Value {
    json!({"projectId":state.project_id,"name":state.name,"revision":state.revision,"initialized":state.revision>0,
        "shared":state.root_session_id.is_empty(),"archived":state.board.archived,"topicCount":state.board.topics.len(),
        "todoCount":state.todos.len(),"open":state.todos.iter().filter(|t|!t.done).count()})
}

fn finish(result: Value) -> Result<(Value, String), V2Error> {
    let text = result.to_string();
    if response_bytes(&result, &text) > PAGE_BYTES {
        return Err(V2Error::epage(
            "project page too large",
            "shorten project fields",
        ));
    }
    Ok((result, text))
}

fn offset(req: &Value, max: usize) -> Result<usize, V2Error> {
    match req.get("offset") {
        None => Ok(0),
        Some(n) => n
            .as_u64()
            .filter(|n| *n <= max as u64)
            .map(|n| n as usize)
            .ok_or_else(|| param("invalid offset")),
    }
}

/// Verify only last recorded session outputs. Live files may have drifted.
/// This is an integrity check and conveys no language-test or build verdict.
fn check(store: &StorePaths, session: &str) -> Result<Value, V2Error> {
    let mut latest = BTreeMap::new();
    let mut overflow = false;
    ledger::visit_batches(store, |batch| {
        if !ledger::visible(&batch, session) {
            return;
        }
        for node in batch.nodes {
            if latest.len() >= MAX_CHECK_FILES && !latest.contains_key(&node.file) {
                overflow = true;
                continue;
            }
            latest.insert(node.file, node.after);
        }
    })?;
    let mut remaining = MAX_CHECK_BYTES;
    let mut checked = 0;
    let mut changed = 0;
    let mut unknown = 0;
    let mut issues = vec![];
    for (path, expected) in &latest {
        let matches = (|| -> Option<bool> {
            let target =
                crate::paths::workspace_scope(Path::new(&store.root), path).ok()?;
            match target.metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(expected.is_none()),
                Ok(meta) if meta.is_file() && meta.len() <= remaining => {
                    remaining -= meta.len();
                    let Some(hash) = expected else {
                        return Some(false);
                    };
                    Some(
                        guard::check_all(&[guard::GuardCheck {
                            path: target.to_str()?.to_string(),
                            expected: hash.clone(),
                        }])
                        .ok()?
                        .ok,
                    )
                }
                _ => None,
            }
        })();
        if matches.is_some() {
            checked += 1;
        } else {
            unknown += 1;
        }
        if matches == Some(false) {
            changed += 1;
        }
        if matches != Some(true) && issues.len() < 12 {
            issues.push(json!({"path":path.chars().take(128).collect::<String>(),"status":if matches.is_none() {"unknown"} else {"changed"}}));
        }
    }
    let complete = !overflow && unknown == 0;
    Ok(
        json!({"checked":checked,"changed":changed,"unknown":unknown,"complete":complete,"fileLimitReached":overflow,
        "issues":issues,"issuesTruncated":issues.len()<unknown+changed,
        "status":if changed>0 {"drift"} else if !complete || checked==0 {"unknown"} else {"matches"},
        "scope":"last recorded session file revisions only"}),
    )
}

/// The scheduler and interprocess lock must agree on project read access.
pub(crate) fn is_read_action(action: &str) -> bool {
    matches!(
        action,
        "info" | "list" | "select" | "check" | "topics" | "members" | "canvas" | "report"
    )
}

pub fn project(req: &Value, root: &str) -> Result<(Value, String), V2Error> {
    let session = req["rootSessionId"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| param("session scope required"))?;
    if !Path::new(root).is_absolute() || !Path::new(root).is_dir() {
        return Err(param("active workspace required"));
    }
    let store = ledger::store_for(root);
    let action = req["action"].as_str().unwrap_or("");
    let fields: &[&str] = match action {
        "create" | "register" => &["name"],
        "list" => &["text", "offset"],
        "info" | "topics" | "members" => &["projectId", "offset"],
        "select" | "canvas" => &["projectId"],
        "todo" => &["projectId", "revision", "todoId", "text", "status", "done", "linkBatch"],
        "topic" => &["projectId", "revision", "text"],
        "layer" => &["projectId", "revision", "prefix", "name"],
        "unlayer" => &["projectId", "revision", "prefix"],
        "archive" | "restore" => &["projectId", "revision"],
        "check" => &["projectId"],
        "report" => &["projectId", "fromBatch", "toBatch", "includePatch"],
        _ => return Err(param("invalid project action")),
    };
    for key in req.as_object().unwrap().keys() {
        if ![
            "id",
            "v",
            "root",
            "rootSessionId",
            "method",
            "action",
            "dsh",
        ]
        .contains(&key.as_str())
            && !fields.contains(&key.as_str())
        {
            return Err(param(&format!("{key} is invalid for {action}")));
        }
    }
    let writing = !is_read_action(action);
    // Compare-and-save under the same interprocess writer lock as the ledger.
    let _writer = writing.then(|| ledger::lock_writer(&store)).transpose()?;
    let workspace = project_id(root)?;
    let selected = match req.get("projectId") {
        None if action == "select" => return Err(param("select requires projectId")),
        None => workspace.as_str(),
        Some(value) => value.as_str().ok_or_else(|| param("invalid projectId"))?,
    };
    let shared = selected != workspace || action == "register";
    let mut catalog = if shared || action == "list" {
        catalog(&store, &workspace)?
    } else {
        Catalog::default()
    };
    if action == "list" {
        let query = if req.get("text").is_some() {
            label(req, "text", 128)?.to_lowercase()
        } else {
            String::new()
        };
        let local = read(&store, session)?;
        let plans: Vec<_> = std::iter::once(&local)
            .chain(&catalog.projects)
            .filter(|p| p.name.to_lowercase().contains(&query) || p.project_id.contains(&query))
            .collect();
        let start = offset(req, plans.len())?;
        let end = (start + 12).min(plans.len());
        let mut result = json!({"projectId":workspace,"projects":plans[start..end].iter().map(|p|summary(p)).collect::<Vec<_>>(),"total":plans.len()});
        if end < plans.len() {
            result["nextOffset"] = json!(end);
        }
        return finish(result);
    }
    if action == "register" {
        if catalog.projects.len() >= MAX_PROJECTS {
            return Err(param("shared project capacity reached (64)"));
        }
        let name = label(req, "name", 128)?;
        if catalog
            .projects
            .iter()
            .any(|p| p.name.to_lowercase() == name.to_lowercase())
        {
            return Err(param("project name already exists"));
        }
        catalog.projects.push(Project {
            version: 1,
            project_id: format!("{workspace}-{}", catalog.projects.len() + 1),
            root_session_id: String::new(),
            name,
            revision: 0,
            todos: vec![],
            board: Board::default(),
        });
    }
    let mut local;
    let state = if action == "register" {
        catalog.projects.last_mut().unwrap()
    } else if shared {
        catalog
            .projects
            .iter_mut()
            .find(|p| p.project_id == selected)
            .ok_or_else(|| param("projectId does not match the active workspace"))?
    } else {
        local = read(&store, session)?;
        &mut local
    };
    if writing {
        mutate(req, state, session, action)?;
        if let Some(link) = req.get("linkBatch") {
            let id = link.as_u64().filter(|n| *n > 0).ok_or_else(||param("invalid linkBatch"))?;
            let mut found = false;
            ledger::visit_batches(&store, |b| found |= b.id == id && ledger::visible(&b, session))?;
            if !found { return Err(param("linkBatch unavailable in this session")); }
            let index = req["todoId"].as_u64().unwrap_or(state.todos.len() as u64) as usize - 1;
            let links = &mut state.todos[index].batches;
            if !links.contains(&id) {
                if links.len() >= 32 { return Err(param("todo link capacity reached (32)")); }
                links.push(id);
            }
        }
        let mut result = summary(state);
        if action == "todo" {
            result["todoId"] = req
                .get("todoId")
                .cloned()
                .unwrap_or_else(|| json!(state.todos.len()));
        }
        let reply = finish(result)?;
        let bytes =
            serde_json::to_vec(state).map_err(|_| param("cannot encode project metadata"))?;
        if bytes.len() as u64 > MAX_METADATA {
            return Err(param("project metadata limit reached"));
        }
        if shared {
            let bytes =
                serde_json::to_vec(&catalog).map_err(|_| param("cannot encode shared catalog"))?;
            if bytes.len() as u64 > MAX_CATALOG_BYTES {
                return Err(param("shared project metadata limit reached"));
            }
            ledger::atomic_write(&catalog_file(&store), &bytes)?;
        } else {
            ledger::atomic_write(&metadata_file(&store, session), &bytes)?;
        }
        return Ok(reply);
    }
    let mut result = summary(state);
    if action == "report" {
        let (summary, text) =
            report::render(req, &store, session, &heading(state), PAGE_BYTES - 2048)?;
        result["report"] = summary;
        return Ok((result, text));
    }
    if action == "check" {
        result["integrity"] = check(&store, session)?;
    }
    if action == "canvas" {
        result["canvas"] = ledger::with_consistent_read(&store, || {
            canvas::inspect(&store, session, &state.board.layers)
        })?;
    }
    if matches!(action, "info" | "select" | "topics" | "members") {
        let (field, len, page) = match action {
            "topics" => ("topics", state.board.topics.len(), 10),
            "members" => ("participants", state.board.participants.len(), 20),
            _ => ("todos", state.todos.len(), 10),
        };
        let start = offset(req, len)?;
        let end = (start + page).min(len);
        result[field] = match action {
            "topics" => json!(&state.board.topics[len - end..len - start]
                .iter()
                .rev()
                .collect::<Vec<_>>()),
            "members" => json!(&state.board.participants[start..end]),
            _ => json!(&state.todos[start..end]),
        };
        result["participantCount"] = json!(state.board.participants.len());
        if field == "todos" {
            result["layers"] = json!(state.board.layers);
        }
        if end < len {
            result["nextOffset"] = json!(end);
        }
    }
    finish(result)
}
