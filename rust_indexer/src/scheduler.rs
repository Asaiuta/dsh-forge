//! A bounded admission window shared by the cursor-free lane and the RPC pool.
//! A write conflicts with both running and *earlier queued* jobs in its workspace.
//! Workers never wait for a fence while holding a worker slot or the queue lock.
use crate::{
    budget::V2Error,
    dsl::{OpsCmd, QueryStep},
    metrics, query,
    v2::CursorStore,
};
use serde_json::Value;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Condvar, Mutex};
use std::time::{Duration, Instant};

const DEPTH: usize = 32;
const OUTPUT_DEPTH: usize = 4;
const MAX_QUEUED_FRAME: usize = 64 * 1024;
const MAX_EXTERNAL_TARGETS: usize = 64;

#[derive(Debug, PartialEq, Eq)]
enum Route {
    Light,
    Read,
    Write,
    Global,
}

struct Workspace {
    ledger: Option<String>,
    directory: PathBuf,
}

impl Workspace {
    fn from_real(real: std::path::PathBuf, ledger_root: Option<&str>) -> Option<Self> {
        real.to_str()?;
        let directory = crate::paths::native_key(&real);
        Some(Self {
            ledger: ledger_root.map(crate::ledger::workspace_key),
            directory: directory.into(),
        })
    }

    fn target(root: &str, raw: &str, root_relative: bool) -> Option<Self> {
        if raw.is_empty() || raw != raw.trim() || raw.contains('\0') {
            return None;
        }
        let given = std::path::Path::new(raw);
        let candidate = if given.is_absolute() {
            given.to_path_buf()
        } else if root_relative {
            Path::new(root).join(given)
        } else {
            // Legacy direct reads, edits and guards open paths as supplied.
            return None;
        };
        let (real, _) = crate::paths::existing_ancestor(&candidate).ok()??;
        Self::from_real(real, None)
    }

    fn resolve(root: &str) -> Option<Self> {
        let real = std::fs::canonicalize(root).ok()?;
        Self::from_real(real, Some(root))
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.ledger
            .as_ref()
            .zip(other.ledger.as_ref())
            .is_some_and(|(left, right)| left == right)
            || self.directory.starts_with(&other.directory)
            || other.directory.starts_with(&self.directory)
    }
}

struct Gate {
    route: Route,
    workspace: Option<Workspace>,
    targets: Vec<Workspace>,
}

impl Gate {
    fn resolve(
        route: Route,
        req: &Value,
        compiled: Option<&Result<Compiled, V2Error>>,
        directory: &CursorStore,
    ) -> Option<Self> {
        if route == Route::Global {
            return None;
        }
        // Some legacy methods trim the root and others don't. Ambiguous
        // spellings and opaque targets must use a transport-wide barrier.
        let root = req["root"]
            .as_str()
            .filter(|s| !s.is_empty() && s.trim() == *s)?;
        let workspace = Workspace::resolve(root)?;
        let targets = target_workspaces(req, root, &workspace, compiled, directory)?;
        Some(Self {
            route,
            workspace: Some(workspace),
            targets,
        })
    }

    fn locations(&self) -> impl Iterator<Item = &Workspace> {
        self.workspace.iter().chain(self.targets.iter())
    }

    fn conflicts(&self, other: &Self) -> bool {
        if self.workspace.is_none() || other.workspace.is_none() {
            return true;
        }
        (self.route == Route::Write || other.route == Route::Write)
            && self
                .locations()
                .any(|a| other.locations().any(|b| a.overlaps(b)))
    }
}

enum Compiled {
    Query(Vec<QueryStep>),
    Plan(Box<OpsCmd>),
}

/// Resolve only routing metadata. A plan is immutable once published: inspecting
/// it here cannot consume it, and an eviction before execution still fails take.
fn target_workspaces(
    req: &Value,
    root: &str,
    declared: &Workspace,
    compiled: Option<&Result<Compiled, V2Error>>,
    directory: &CursorStore,
) -> Option<Vec<Workspace>> {
    let mut targets: Vec<Workspace> = Vec::new();
    let mut add = |raw: &str, root_relative: bool| {
        let target = Workspace::target(root, raw, root_relative)?;
        if target.directory.starts_with(&declared.directory)
            || targets
                .iter()
                .any(|t| target.directory.starts_with(&t.directory))
        {
            return Some(());
        }
        targets.retain(|t| !t.directory.starts_with(&target.directory));
        if targets.len() == MAX_EXTERNAL_TARGETS {
            return None;
        }
        targets.push(target);
        Some(())
    };
    match compiled {
        Some(Ok(Compiled::Query(steps))) => {
            for step in steps {
                if let QueryStep::Stat { targets } = step {
                    // Unlike rooted reads, stat can follow a directory link.
                    for path in targets.paths()? {
                        add(path, true)?;
                    }
                }
            }
            return Some(targets);
        }
        Some(Ok(Compiled::Plan(cmd))) if req["taskOnly"] != true => {
            let mut provider = |path: &str| add(&crate::paths::provider_path(root, path), false);
            match cmd.as_ref() {
                OpsCmd::Move {
                    path, destination, ..
                }
                | OpsCmd::Copy {
                    path, destination, ..
                } => {
                    provider(path)?;
                    provider(destination)?;
                }
                OpsCmd::Remove { path, .. } | OpsCmd::Replace { path, .. } => provider(path)?,
                OpsCmd::Rewrite { .. } => {} // Rewrite validates rooted syntax targets.
                // A capsule, ticket, journal or rollback needs execution to resolve paths.
                _ => return None,
            }
            return Some(targets);
        }
        Some(_) => return Some(targets), // Invalid DSL or task lookup; no workspace I/O.
        None => {}
    }
    let stored;
    let req = if req["method"] == "opsCommit" && req.get("planId").is_some() {
        stored = directory.inspect_plan(root, req["planId"].as_str()?)?;
        let inner = &stored["req"];
        if !matches!(inner["method"].as_str(), Some("fileops" | "edit")) {
            return None;
        }
        inner
    } else {
        req
    };
    match req["method"].as_str()? {
        "fileops" if req["action"] == "recover" => {
            for row in req["expectedTargets"].as_array()? {
                add(row.as_str()?, false)?;
            }
        }
        "fileops" => {
            for key in ["path", "destination"] {
                if let Some(path) = req.get(key) {
                    add(path.as_str()?, true)?;
                }
            }
        }
        "read" if req.get("cursor").is_some() => return None,
        "edit"
            if ["capsuleId", "ticket"]
                .iter()
                .any(|key| req[*key].as_str().is_some_and(|id| !id.trim().is_empty())) =>
        {
            return None
        }
        "replaceTargets" | "edit"
            if req["method"] == "replaceTargets" || req.get("pattern").is_some() =>
        {
            add(req["path"].as_str().unwrap_or("."), true)?;
        }
        "read" | "edit" => {
            if let Some(files) = req.get("files") {
                let files = files.as_array().filter(|rows| !rows.is_empty())?;
                for row in files {
                    add(row["path"].as_str()?, false)?;
                }
            } else if req["method"] == "read" || req.get("path").is_some() {
                let raw = req["path"].as_str()?;
                add(raw, false)?;
                // A direct read may select either a literal '#' path or a symbol.
                // The file deciding that split can appear before dispatch.
                if req["method"] == "read" {
                    if let Some((head, _)) = raw.rsplit_once('#') {
                        add(head, false)?;
                    }
                }
            }
        }
        "guard" => {
            for row in req["checks"].as_array()? {
                add(row["path"].as_str()?, false)?;
            }
        }
        "rollback" => {
            if let Some(guard) = req.get("revisionGuard") {
                for row in guard.as_array()? {
                    add(row["path"].as_str()?, false)?;
                }
            }
        }
        "writeTargets" | "editCapsuleTargets" => return None,
        _ => {}
    }
    Some(targets)
}

pub(crate) struct Job {
    req: Value,
    parsed: Option<Result<Compiled, V2Error>>,
    prepare: Duration,
}

impl Job {
    #[cfg(test)]
    fn parse(line: &str) -> (Gate, Self) {
        Self::admit(line, &CursorStore::default())
    }

    fn admit(line: &str, directory: &CursorStore) -> (Gate, Self) {
        let mut parsed = None;
        let req: Value = serde_json::from_str(line).unwrap_or_else(|err| {
            parsed = Some(Err(V2Error::eparam(
                format!("invalid JSON request: {err}"),
                "send one valid JSON object per line",
            )));
            Value::Null
        });
        let started = (req["metrics"] == true).then(Instant::now);
        // Untagged clients cannot demultiplex replies. Run oversized frames
        // alone without imposing a new input limit or queuing several of them.
        let route = if !req["id"].is_u64() || line.len() > MAX_QUEUED_FRAME {
            Route::Global
        } else {
            match req["method"].as_str() {
                Some("opsPlan") => {
                    parsed = Some(
                        crate::ops::parse_plan(&req)
                            .map(Box::new)
                            .map(Compiled::Plan),
                    );
                    Route::Write
                }
                Some("query") => {
                    let result = query::parse(&req);
                    let light = result.as_ref().is_ok_and(|steps| query::is_light(steps));
                    parsed = Some(result.map(Compiled::Query));
                    if light {
                        Route::Light
                    } else {
                        Route::Read
                    }
                }
                Some("guard") if req["checks"].as_array().is_some_and(|rows| rows.len() == 1) => {
                    Route::Light
                }
                Some(
                    "search"
                    | "symbols"
                    | "read"
                    | "guard"
                    | "history"
                    | "trace"
                    | "report"
                    | "verificationImports"
                    | "writeTargets"
                    | "editCapsuleTargets"
                    | "replaceTargets"
                    | "rollbackTargets",
                ) => Route::Read,
                Some("fileops") if req["action"] == "stat" => Route::Read,
                Some("project")
                    if req["action"]
                        .as_str()
                        .is_some_and(crate::project::is_read_action) =>
                {
                    Route::Read
                }
                Some(
                    "edit" | "fileops" | "opsCommit" | "recoveryTargets" | "rollback" | "project"
                    | "resetCache",
                ) => Route::Write,
                // Scope release spans roots; ping/statistics and unknown methods
                // retain their transport-wide ordering.
                _ => Route::Global,
            }
        };
        let gate = Gate::resolve(route, &req, parsed.as_ref(), directory).unwrap_or(Gate {
            route: Route::Global,
            workspace: None,
            targets: Vec::new(),
        });
        let job = Self {
            req,
            parsed,
            prepare: started.map_or(Duration::ZERO, |s| s.elapsed()),
        };
        (gate, job)
    }

    pub(crate) fn execute(self, cursors: Option<&mut CursorStore>) -> Value {
        metrics::measure_rpc(self.req, self.prepare, |req| {
            let result = match self.parsed {
                Some(Ok(Compiled::Query(steps))) => {
                    query::run_parsed(req, &steps, cursors.as_deref())
                }
                Some(Ok(Compiled::Plan(cmd))) => CursorStore::require(cursors)
                    .and_then(|store| crate::ops::plan_parsed(req, *cmd, store)),
                Some(Err(error)) => Err(error),
                None if req["method"] == "guard" => crate::ledger::with_consistent_read(
                    &crate::ledger::store_for(&crate::root_of(req)),
                    || crate::guard::guard_method(req),
                ),
                None => match CursorStore::require(cursors) {
                    Ok(store) => return crate::dispatch(req, store),
                    Err(error) => Err(error),
                },
            };
            crate::reply(&req["id"], result)
        })
    }
}

#[derive(Default)]
struct State {
    pending: VecDeque<(Gate, Job)>,
    running: Vec<Option<Gate>>,
    closed: bool,
}

impl State {
    fn ready(&self, light: bool) -> Option<usize> {
        // Scan in arrival order. Bypassing a blocked workspace is safe only
        // if the candidate also clears every earlier, still-queued fence.
        self.pending
            .iter()
            .enumerate()
            .find_map(|(index, (candidate, _))| {
                if (candidate.route == Route::Light) != light {
                    return None;
                }
                let earlier = self.pending.iter().take(index).map(|(gate, _)| gate);
                let mut blockers = self.running.iter().flatten().chain(earlier);
                (!blockers.any(|gate| candidate.conflicts(gate))).then_some(index)
            })
    }
}

struct Queue {
    state: Mutex<State>,
    changed: Condvar,
}

impl Queue {
    fn push(&self, (gate, job): (Gate, Job)) {
        let global = gate.route == Route::Global;
        let state = self.state.lock().unwrap();
        let mut state = self
            .changed
            .wait_while(state, |s| s.pending.len() == DEPTH)
            .unwrap();
        state.pending.push_back((gate, job));
        self.changed.notify_all();
        if global {
            drop(
                self.changed
                    .wait_while(state, |s| {
                        !s.pending.is_empty() || s.running.iter().any(Option::is_some)
                    })
                    .unwrap(),
            );
        }
    }

    fn next(&self, slot: usize) -> Option<Job> {
        let mut state = self.state.lock().unwrap();
        // The previous response is already in the writer FIFO. No later
        // conflicting request can publish its reply ahead of that response.
        if state.running[slot].take().is_some() {
            self.changed.notify_all();
        }
        loop {
            if let Some(index) = state.ready(slot == 0) {
                let (gate, job) = state.pending.remove(index).unwrap();
                state.running[slot] = Some(gate);
                self.changed.notify_all();
                return Some(job);
            }
            if state.closed && state.pending.is_empty() {
                return None;
            }
            state = self.changed.wait(state).unwrap();
        }
    }
}

fn worker_count() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4))
}

/// Only one thread serializes and flushes responses. Backpressure propagates
/// from its bounded FIFO to workers, then the input window. EOF drains both.
pub(crate) fn run(
    lines: impl Iterator<Item = String>,
    serve: impl Fn(Job, Option<&mut CursorStore>) -> Value + Sync,
    write: impl FnMut(Value) + Send,
) -> std::io::Result<()> {
    let count = worker_count();
    let queue = Queue {
        state: Mutex::new(State {
            running: (0..=count).map(|_| None).collect(),
            ..State::default()
        }),
        changed: Condvar::new(),
    };
    std::thread::scope(|scope| {
        let (responses, output) = mpsc::sync_channel(OUTPUT_DEPTH);
        std::thread::Builder::new()
            .name("forge-output".into())
            .spawn_scoped(scope, move || output.into_iter().for_each(write))?;
        let queue = &queue;
        let serve = &serve;
        let mut stores = CursorStore::for_workers(count + 1);
        let directory = stores.next().unwrap();
        let mut workers = std::iter::once(None).chain(stores.map(Some)).enumerate();
        let started = workers.try_for_each(|(slot, mut store)| {
            let tx = responses.clone();
            std::thread::Builder::new()
                .name(if slot == 0 {
                    "forge-light".into()
                } else {
                    format!("forge-rpc-{slot}")
                })
                .stack_size(8 * 1024 * 1024)
                .spawn_scoped(scope, move || {
                    while let Some(job) = queue.next(slot) {
                        if tx.send(serve(job, store.as_mut())).is_err() {
                            std::process::exit(1);
                        }
                    }
                })?;
            Ok(())
        });
        if started.is_ok() {
            for line in lines {
                let line = line.trim();
                if !line.is_empty() {
                    queue.push(Job::admit(line, &directory));
                }
            }
        }
        // Partial thread startup must also release any workers already waiting.
        queue.state.lock().unwrap().closed = true;
        queue.changed.notify_all();
        started
    })
}

#[cfg(test)]
mod tests;
