//! Single-source-of-truth recursive-descent DSL parser, validator, and strongly
//! typed IR for `forge_query({ q })` (pure read-only pipelines) and
//! `forge_ops({ cmd })` (short write/admin/rewrite commands).

use crate::budget::V2Error;
use crate::edit_v2::{infer_op, EditStep};
use crate::read_dispatch::{FormatOptions, ReadFormat};
use crate::read_v2::{self, Selection};
use crate::search_v2::SearchSpec;
use crate::static_query::{snippet_context, CALLER_RESULT_CAP, UNIT_FACT_CAP};
use crate::symbols_v2::{self, OutlineDetail, SymbolSpec};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

const MAX_DEPTH: usize = 32;
pub const MAX_STEPS: usize = 16;
pub(crate) const MAX_BATCH_TARGETS: usize = 200;
const MAX_GRAPH_FILES: usize = 5_000;
const MAX_CALLER_FILES: usize = 5_000;
const MAX_SLICE_FILES: usize = 1_000;
const MAX_QUERY_GLOBS: usize = 64;
const MAX_READ_FILES: usize = 20;
const MAX_DIFF_PATHS: usize = 20;
const MAX_ROWS: u64 = 20_000;
const MAX_JS_SAFE_INTEGER: u64 = (1 << 53) - 1;
const DEFAULT_OUTPUT_SLICE_BYTES: u64 = 8 * 1024;
const MAX_OUTPUT_SLICE_BYTES: u64 = 32 * 1024;

/// Authoritative per-operation usage examples, shared between parser errors
/// and semantic validation so an error in `outline(...)` never misleads with
/// a `read([...])` example.
pub fn op_example(op: &str) -> &'static str {
    match op {
        "files" => r#"files("src/**/*.ts", limit=50) or files(["src/*.ts","lib/*.ts"])"#,
        "search" => r#"search("TODO", path="src") or search(["TODO","FIXME"], glob="*.ts")"#,
        "read" => r#"read("src/a.ts:1-30") or read(["a.ts:1-30","b.ts#render"])"#,
        "outline" => r#"outline("a.ts") or outline(["a.ts","b.ts"], detail="full")"#,
        "symbols" => r#"symbols("render", path="src")"#,
        "refs" => r#"refs("a.ts#render") or refs("render", path="src")"#,
        "graph" => r#"graph(glob="*.ts", dir="src") or graph(files=["[id].tsx","b.ts"])"#,
        "bridges" => r#"bridges("ipc", view="issues")"#,
        "diagnostics" => r#"diagnostics("a.ts") or diagnostics(["a.ts","b.ts"])"#,
        "unit" => r#"unit("a.ts#render") or unit(["a.ts#foo","b.ts#bar"])"#,
        "unitCallers" => r#"unitCallers("a.ts#render", maxFiles=20)"#,
        "slice" => r#"slice("a.ts:10")"#,
        "history" => r#"history(limit=10), history(keyword="fix", pathContains="src") or history(1, node="b1:n0")"#,
        "diff" => r#"diff("head"), diff("staged"), diff("worktree", paths=["a.ts","b.ts"], includePatch=true) or diff("b1", view="both")"#,
        "stat" => r#"stat("a.ts") or stat(["a.ts","b.ts"])"#,
        "bashOutput" => r#"bashOutput("b1", stream="stderr", offset=0, limit=8192)"#,
        "dependencies" => r#"dependencies("src/a.ts") or graph() | dependencies("src/a.ts")"#,
        "dependents" => r#"dependents("src/a.ts") or graph() | dependents("src/a.ts")"#,
        "impact" => r#"impact("src/a.ts", maxDepth=5)"#,
        "pathBetween" => r#"pathBetween("src/a.ts", "src/b.ts")"#,
        "filter" => r#"files() | filter(path ^= "src/")"#,
        "project" => r#"search("TODO") | project(path, line, text)"#,
        "limit" => r#"files() | limit(20)"#,
        "count" => r#"search("TODO") | count()"#,
        "distinct" => r#"search("TODO") | distinct(path)"#,
        "groupBy" => r#"search("TODO") | groupBy(path) | top(10, by=count)"#,
        "sortBy" => r#"outline("a.ts") | sortBy(startLine)"#,
        "top" => r#"search("TODO") | groupBy(path) | top(10, by=count)"#,
        "aggregate" => r#"search("TODO") | groupBy(path) | aggregate(sum=count, max=count)"#,
        "join" => r#"files("src/*.ts") | join(symbols("run"), on=path)"#,
        "resolve" => r#"resolve(ticket="t1", choice="0")"#,
        "commit" => r#"commit(capsuleId="c1", reason="apply preview")"#,
        "move" => r#"move("a.ts", "b.ts", revision="r1", reason="rename")"#,
        "copy" => r#"copy("a.ts", "b.ts", revision="r1", reason="duplicate")"#,
        "remove" => r#"remove("a.ts", revision="r1", reason="cleanup")"#,
        "replace" => r#"replace("src", "old", "new", glob=["*.ts"], reason="rename")"#,
        "rollback" => r#"rollback(target="latest", reason="undo", mode="preview")"#,
        "recover" => r#"recover()"#,
        "rewrite" => r#"rewrite(from='unitCallers("a.ts#fn")', appendArg="3", reason="add arg") or rewrite("a.ts", target="old", replace="new", reason="fix")"#,
        _ => r#"read(["a.ts:1-30","b.ts#render"]) or search("TODO", path="src")"#,
    }
}

fn dsl_err(op: Option<&str>, message: impl Into<String>, pos: Option<usize>) -> V2Error {
    let mut msg = message.into();
    if let Some(col) = pos {
        msg.push_str(&format!(" at column {}", col + 1));
    }
    let example = op.map(op_example).unwrap_or_else(|| op_example(""));
    V2Error::eparam(msg, format!("Example: {example}"))
}

pub(crate) fn with_example(op: &str, mut error: V2Error) -> V2Error {
    if error.code == "EPARAM" && !error.recover.contains("Example: ") {
        let example = op_example(op);
        if error.recover == example {
            error.recover = format!("Example: {example}");
        } else {
            error.recover.push_str(&format!(". Example: {example}"));
        }
    }
    error
}

// ---------------------------------------------------------------------------
// Strongly typed IR
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum BatchTarget {
    Inherited,
    Single(String),
    Many(Vec<String>),
}

impl BatchTarget {
    pub fn paths(&self) -> Option<&[String]> {
        match self {
            Self::Single(path) => Some(std::slice::from_ref(path)),
            Self::Many(paths) => Some(paths),
            Self::Inherited => None,
        }
    }

    pub fn is_inherited(&self) -> bool {
        matches!(self, BatchTarget::Inherited)
    }

    fn exact(mut paths: Vec<String>) -> Self {
        // Check the input cap before deduplication and preserve the caller's order.
        if paths.len() > 1 {
            let mut seen = HashSet::new();
            paths.retain(|path| seen.insert(path.clone()));
        }
        if paths.len() == 1 {
            return Self::Single(paths.remove(0));
        }
        Self::Many(paths)
    }
}

/// Scope determines which files contribute edges. Globs only filter emitted rows.
#[derive(Clone, Debug, PartialEq)]
pub enum GraphScope {
    Workspace,
    Directory(String),
    Files(BatchTarget),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BridgeKind {
    Ipc,
    Ffi,
    Preload,
    Global,
}

impl BridgeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ipc => "ipc",
            Self::Ffi => "ffi",
            Self::Preload => "preload",
            Self::Global => "global",
        }
    }

    pub fn candidate(self) -> &'static str {
        match self {
            Self::Ipc => "ipc_channel_candidate",
            Self::Ffi => "ffi_symbol_candidate",
            Self::Preload => "preload_api_candidate",
            Self::Global => "global_candidate",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum FilterOp {
    Eq,
    Ne,
    Contains,
    Prefix,
    Exists,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FilterSpec {
    pub field: String,
    pub op: FilterOp,
    pub value: Option<Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TraversalKind {
    Dependencies,
    Dependents,
    Impact,
    PathBetween,
}

impl TraversalKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            TraversalKind::Dependencies => "dependencies",
            TraversalKind::Dependents => "dependents",
            TraversalKind::Impact => "impact",
            TraversalKind::PathBetween => "pathBetween",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum JoinKind {
    Inner,
    Left,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum BashStream {
    Stdout,
    Stderr,
}

/// A complete slice request for the host. Captured bytes never enter the engine.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BashOutput {
    output_ref: String,
    stream: BashStream,
    offset: u64,
    limit: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ReadSource {
    Inherited,
    Path(String),
    // A literal file wins over a range or #symbol; resolve against the workspace at execution.
    Target(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum ReadWindow {
    Lines {
        offset: Option<u64>,
        limit: Option<u64>,
    },
    Tail(u64),
    Symbol(String),
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(untagged)]
pub enum ReadSheet {
    Name(String),
    Index(u64),
}

#[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
pub enum ReadEncoding {
    #[serde(rename = "utf-8")]
    Utf8,
    #[serde(rename = "utf-16le")]
    Utf16Le,
    #[serde(rename = "utf-16be")]
    Utf16Be,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReadOptions {
    pub window: ReadWindow,
    pub format: ReadFormat,
    pub sheet: Option<ReadSheet>,
    pub encoding: Option<ReadEncoding>,
    pub no_header: bool,
    pub revision: Option<String>,
    pub char_offset: Option<u64>,
}

impl ReadOptions {
    pub fn validate_format(&self, format: ReadFormat, window: &ReadWindow) -> Result<(), V2Error> {
        if format != ReadFormat::Text && !matches!(window, ReadWindow::Lines { .. }) {
            return Err(dsl_err(
                Some("read"),
                "symbol and tail require text format",
                None,
            ));
        }
        format.validate_options(FormatOptions {
            sheet: self.sheet.is_some(),
            table_options: self.encoding.is_some() || self.no_header,
            revision: self.revision.is_some(),
            char_offset: self.char_offset.unwrap_or_default() != 0,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ReadSpec {
    Single {
        source: ReadSource,
        options: ReadOptions,
    },
    // Keep order, duplicates and a forced singleton batch for byte pagination.
    Batch(Vec<Selection>),
    Cursor(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct UnitCallersSpec {
    pub path: String,
    pub symbol: String,
    pub files: Option<Vec<String>>,
    pub include_tests: bool,
    pub max_files: usize,
    pub max_calls: usize,
    pub snippet: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SlicePosition {
    Line { line: usize, col: Option<usize> },
    Offset(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub struct SliceSpec {
    pub entry: String,
    pub position: SlicePosition,
    pub prop: Option<String>,
    pub files: Option<Vec<String>>,
    pub max_files: usize,
    pub budget: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LedgerView {
    Lines,
    Symbols,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LedgerDiff {
    pub batch: u64,
    pub node: Option<usize>,
    pub view: LedgerView,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HistoryList {
    pub node: Option<(u64, usize)>,
    pub since: u64,
    pub until: u64,
    pub todo: Option<(u64, Option<String>)>,
    pub content: Option<String>,
    pub path_contains: Option<String>,
    pub keyword: Option<String>,
    pub actor: Option<String>,
    pub kind: Option<String>,
    pub team_id: Option<String>,
    pub team_task_id: Option<String>,
    pub agent_name: Option<String>,
    pub parent_agent_name: Option<String>,
    pub limit: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum HistorySpec {
    List(Box<HistoryList>),
    Batch(LedgerDiff),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GitTarget {
    Head,
    Staged,
    Worktree,
}

impl GitTarget {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Head => "head",
            Self::Staged => "staged",
            Self::Worktree => "worktree",
        }
    }
}

#[derive(Clone, Debug)]
pub struct GitGlobs {
    pub csv: String,
    matchers: Vec<(globset::GlobMatcher, bool, bool)>,
}

impl PartialEq for GitGlobs {
    fn eq(&self, other: &Self) -> bool {
        // Matchers are derived entirely from the normalized patterns.
        self.csv == other.csv
    }
}

impl GitGlobs {
    pub fn keeps(&self, path: &str) -> bool {
        // Unlike search, Git's slash-containing exclusions are root-relative too.
        let basename = path.rsplit('/').next().unwrap_or(path);
        let mut has_include = false;
        let mut included = false;
        for (matcher, exclude, name_only) in &self.matchers {
            has_include |= !exclude;
            if matcher.is_match(if *name_only { basename } else { path }) {
                if *exclude {
                    return false;
                }
                included = true;
            }
        }
        included || !has_include
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum GitScope {
    All,
    Paths(Vec<String>),
    Glob(GitGlobs),
}

#[derive(Clone, Debug, PartialEq)]
pub struct GitDiffSpec {
    pub target: GitTarget,
    pub scope: GitScope,
    // Preserve omitted vs explicit options in the host handshake.
    pub max_files: Option<usize>,
    pub include_patch: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DiffSpec {
    Ledger(LedgerDiff),
    Git(GitDiffSpec),
}

#[derive(Clone, Debug, PartialEq)]
pub enum QueryStep {
    BashOutput(BashOutput),
    Files {
        globs: Vec<String>,
        dir: Option<String>,
        limit: Option<u64>,
        cursor: Option<String>,
    },
    Search(SearchSpec),
    Read(ReadSpec),
    Outline {
        targets: BatchTarget,
        cursor: Option<String>,
        detail: OutlineDetail,
    },
    Symbols(SymbolSpec),
    Refs(SymbolSpec),
    Graph {
        scope: GraphScope,
        globs: Vec<String>,
        include_bridges: bool,
    },
    Bridges {
        scope: GraphScope,
        kind: Option<BridgeKind>,
        key: Option<String>,
        issues: bool,
    },
    Diagnostics {
        targets: BatchTarget,
    },
    Unit {
        targets: BatchTarget,
        symbol: Option<String>,
        deep: bool,
        snippet: Option<usize>,
    },
    UnitCallers(UnitCallersSpec),
    Slice(SliceSpec),
    History(HistorySpec),
    Diff(DiffSpec),
    Stat {
        targets: BatchTarget,
    },
    Traversal {
        kind: TraversalKind,
        from: String,
        to: Option<String>,
        max_depth: Option<u64>,
        scope: GraphScope,
    },
    Filter(FilterSpec),
    Project(Vec<String>),
    Limit(usize),
    Count,
    Distinct(Vec<String>),
    GroupBy(Vec<String>),
    SortBy {
        field: String,
        desc: bool,
    },
    Top {
        count: usize,
        by: Option<String>,
    },
    Aggregate {
        specs: Vec<(String, String)>,
    },
    Join {
        source: Box<QueryStep>,
        on: String,
        right: Option<String>,
        kind: JoinKind,
    },
}

impl QueryStep {
    pub fn op_name(&self) -> &'static str {
        match self {
            QueryStep::BashOutput(_) => "bashOutput",
            QueryStep::Files { .. } => "files",
            QueryStep::Search(_) => "search",
            QueryStep::Read(_) => "read",
            QueryStep::Outline { .. } => "outline",
            QueryStep::Symbols(_) => "symbols",
            QueryStep::Refs(_) => "refs",
            QueryStep::Graph { .. } => "graph",
            QueryStep::Bridges { .. } => "bridges",
            QueryStep::Diagnostics { .. } => "diagnostics",
            QueryStep::Unit { .. } => "unit",
            QueryStep::UnitCallers(_) => "unitCallers",
            QueryStep::Slice(_) => "slice",
            QueryStep::History(_) => "history",
            QueryStep::Diff(_) => "diff",
            QueryStep::Stat { .. } => "stat",
            QueryStep::Traversal { kind, .. } => kind.as_str(),
            QueryStep::Filter(_) => "filter",
            QueryStep::Project(_) => "project",
            QueryStep::Limit(_) => "limit",
            QueryStep::Count => "count",
            QueryStep::Distinct(_) => "distinct",
            QueryStep::GroupBy(_) => "groupBy",
            QueryStep::SortBy { .. } => "sortBy",
            QueryStep::Top { .. } => "top",
            QueryStep::Aggregate { .. } => "aggregate",
            QueryStep::Join { .. } => "join",
        }
    }

    pub fn is_transform(&self) -> bool {
        matches!(
            self,
            QueryStep::Filter(_)
                | QueryStep::Project(_)
                | QueryStep::Limit(_)
                | QueryStep::Count
                | QueryStep::Distinct(_)
                | QueryStep::GroupBy(_)
                | QueryStep::SortBy { .. }
                | QueryStep::Top { .. }
                | QueryStep::Aggregate { .. }
                | QueryStep::Join { .. }
        )
    }

    pub fn is_traversal(&self) -> bool {
        matches!(self, QueryStep::Traversal { .. })
    }

    pub fn fanout_targets(&self) -> Option<&BatchTarget> {
        match self {
            QueryStep::Read(ReadSpec::Single { source: ReadSource::Inherited, .. }) => Some(&BatchTarget::Inherited),
            QueryStep::Outline { targets, .. }
            | QueryStep::Unit { targets, .. }
            | QueryStep::Stat { targets } => Some(targets),
            _ => None,
        }
    }

    pub fn is_inherited_fanout(&self) -> bool {
        self.fanout_targets().is_some_and(BatchTarget::is_inherited)
    }

    pub fn has_cursor_or_limit(&self) -> bool {
        match self {
            QueryStep::Files { limit, cursor, .. } => limit.is_some() || cursor.is_some(),
            QueryStep::Search(spec) => spec.has_cursor_or_limit(),
            QueryStep::Read(ReadSpec::Cursor(_)) => true,
            QueryStep::Read(ReadSpec::Single { options, .. }) => matches!(
                options.window,
                ReadWindow::Lines { offset: Some(_), .. } | ReadWindow::Lines { limit: Some(_), .. }
            ),
            QueryStep::Outline { cursor, .. } => cursor.is_some(),
            QueryStep::Symbols(spec) | QueryStep::Refs(spec) => spec.cursor.is_some(),
            QueryStep::Limit(_) | QueryStep::Top { .. } => true,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum RollbackTarget {
    Latest,
    Batch(u64),
    Through(u64),
}

impl RollbackTarget {
    fn parse(raw: &str) -> Result<Self, V2Error> {
        let invalid = || {
            dsl_err(
                Some("rollback"),
                "target must be latest, batch:<positive id>, or through:<id>",
                None,
            )
        };
        let raw = raw.trim();
        if raw == "latest" {
            return Ok(Self::Latest);
        }
        if raw == "through:0" {
            return Ok(Self::Through(0));
        }
        let (kind, digits) = raw.split_once(':').ok_or_else(invalid)?;
        let id = batch_number(digits)
            .filter(|_| !digits.starts_with('0'))
            .ok_or_else(invalid)?;
        match kind {
            "batch" => Ok(Self::Batch(id)),
            "through" => Ok(Self::Through(id)),
            _ => Err(invalid()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum RollbackMode {
    Preview,
    Apply,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NodeSource {
    Unit { deep: bool },
    Callers,
}

/// Only row-preserving selection can carry syntax coordinates into a write.
pub(crate) fn node_source(steps: &[QueryStep]) -> Option<NodeSource> {
    match steps
        .iter()
        .rev()
        .find(|step| !matches!(step, QueryStep::Filter(_) | QueryStep::Limit(_)))?
    {
        QueryStep::Unit { deep, .. } => Some(NodeSource::Unit { deep: *deep }),
        QueryStep::UnitCallers(_) => Some(NodeSource::Callers),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NodeSelector {
    Row,
    Param(usize),
    CallerArg(usize),
    Call { index: usize, arg: Option<usize> },
    Write(usize),
    Return(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub enum NodeChange {
    Replace(String),
    Wrap(String, String),
    InsertBefore(String),
    InsertAfter(String),
    AppendArg(String),
    AppendParam(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct NodeEdit {
    pub selector: NodeSelector,
    pub change: NodeChange,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RewriteStep {
    File {
        path: String,
        revision: Option<String>,
        edit: Box<EditStep>,
    },
    Nodes {
        from: Vec<QueryStep>,
        edits: Vec<NodeEdit>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum OpsCmd {
    Resolve {
        ticket: String,
        choice: String,
        team_task_id: Option<String>,
        receipt: Option<String>,
    },
    Commit {
        capsule_id: String,
        reason: String,
        team_task_id: Option<String>,
        receipt: Option<String>,
    },
    Move {
        path: String,
        destination: String,
        revision: String,
        reason: String,
        team_task_id: Option<String>,
    },
    Copy {
        path: String,
        destination: String,
        revision: String,
        reason: String,
        team_task_id: Option<String>,
    },
    Remove {
        path: String,
        revision: String,
        reason: String,
        team_task_id: Option<String>,
    },
    Replace {
        path: String,
        pattern: String,
        replacement: String,
        glob: Option<Vec<String>>,
        max_replacements: Option<u64>,
        max_files: Option<u64>,
        reason: Option<String>,
        dry_run: bool,
        team_task_id: Option<String>,
        receipt: Option<String>,
        allow_syntax_errors: bool,
    },
    Rollback {
        target: RollbackTarget,
        reason: String,
        mode: RollbackMode,
        plan_revision: Option<String>,
        path: Option<String>,
        team_task_id: Option<String>,
    },
    Recover,
    Rewrite {
        step: RewriteStep,
        reason: Option<String>,
        team_task_id: Option<String>,
        receipt: Option<String>,
    },
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum TokenKind {
    Ident,
    String,
    Number,
    Op,
    Punct,
    Eof,
}

#[derive(Clone, Debug)]
struct Token {
    kind: TokenKind,
    value: String,
    pos: usize,
}

fn tokenize(source: &str, ops_ident_paths: bool) -> Result<Vec<Token>, V2Error> {
    let chars: Vec<(usize, char)> = source.char_indices().collect();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let len = chars.len();
    let mut object_depth = 0usize;
    // Lexer errors occur before the parser can attach the innermost operation.
    let mut calls: Vec<&str> = Vec::new();

    while i < len {
        let (start_byte, ch) = chars[i];
        if ch.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if ch == '"' || ch == '\'' {
            let quote = ch;
            i += 1;
            let mut out = String::new();
            let mut closed = false;
            while i < len {
                let (_, c) = chars[i];
                if c == quote {
                    i += 1;
                    closed = true;
                    break;
                }
                if c == '\\' {
                    i += 1;
                    if i >= len {
                        return Err(dsl_err(
                            calls.last().copied(),
                            "unterminated escape in string literal",
                            Some(start_byte),
                        ));
                    }
                    let (esc_pos, esc) = chars[i];
                    match esc {
                        'n' => {
                            out.push('\n');
                            i += 1;
                        }
                        'r' => {
                            out.push('\r');
                            i += 1;
                        }
                        't' => {
                            out.push('\t');
                            i += 1;
                        }
                        '0' => {
                            out.push('\0');
                            i += 1;
                        }
                        '\\' | '"' | '\'' => {
                            out.push(esc);
                            i += 1;
                        }
                        'u' => {
                            if i + 4 >= len {
                                return Err(dsl_err(calls.last().copied(), "invalid \\uXXXX escape", Some(esc_pos)));
                            }
                            let hex: String =
                                (1..=4).map(|k| chars[i + k].1).collect();
                            let code = u32::from_str_radix(&hex, 16).map_err(|_| {
                                dsl_err(calls.last().copied(), "invalid \\uXXXX escape", Some(esc_pos))
                            })?;
                            let ch_val = char::from_u32(code).ok_or_else(|| {
                                dsl_err(calls.last().copied(), "invalid Unicode scalar in \\uXXXX escape", Some(esc_pos))
                            })?;
                            out.push(ch_val);
                            i += 5;
                        }
                        other => {
                            // Preserve regex/Windows escapes like \d, \s, \w, \. literally.
                            out.push('\\');
                            out.push(other);
                            i += 1;
                        }
                    }
                    continue;
                }
                out.push(c);
                i += 1;
            }
            if !closed {
                return Err(dsl_err(calls.last().copied(), "unterminated string literal", Some(start_byte)));
            }
            tokens.push(Token {
                kind: TokenKind::String,
                value: out,
                pos: start_byte,
            });
            continue;
        }
        if i + 1 < len {
            let next = chars[i + 1].1;
            if matches!((ch, next), ('=', '=') | ('!', '=') | ('~', '=') | ('^', '=')) {
                let mut s = String::with_capacity(2);
                s.push(ch);
                s.push(next);
                tokens.push(Token {
                    kind: TokenKind::Op,
                    value: s,
                    pos: start_byte,
                });
                i += 2;
                continue;
            }
        }
        if matches!(ch, '(' | ')' | '[' | ']' | '{' | '}' | ',' | ':' | '=' | '|') {
            match ch {
                '(' => {
                    let name = tokens.last().filter(|t| t.kind == TokenKind::Ident)
                        .map(|t| &source[t.pos..start_byte]).unwrap_or("").trim();
                    let op = name.strip_prefix("q.").unwrap_or(name);
                    calls.push(if op == "exists" { "filter" } else { op });
                }
                ')' => { calls.pop(); }
                '{' => object_depth += 1,
                '}' => object_depth = object_depth.saturating_sub(1),
                _ => {}
            }
            tokens.push(Token {
                kind: TokenKind::Punct,
                value: ch.to_string(),
                pos: start_byte,
            });
            i += 1;
            continue;
        }
        if ch.is_ascii_digit()
            || (ch == '-' && i + 1 < len && chars[i + 1].1.is_ascii_digit())
        {
            let mut s = String::new();
            s.push(ch);
            i += 1;
            while i < len && chars[i].1.is_ascii_digit() {
                s.push(chars[i].1);
                i += 1;
            }
            if i + 1 < len && chars[i].1 == '.' && chars[i + 1].1.is_ascii_digit() {
                s.push('.');
                i += 1;
                while i < len && chars[i].1.is_ascii_digit() {
                    s.push(chars[i].1);
                    i += 1;
                }
            }
            tokens.push(Token {
                kind: TokenKind::Number,
                value: s,
                pos: start_byte,
            });
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            let mut s = String::new();
            s.push(ch);
            i += 1;
            while i < len {
                let c = chars[i].1;
                let ok = c.is_ascii_alphanumeric()
                    || matches!(c, '_' | '.' | '-')
                    || (ops_ident_paths && object_depth == 0 && matches!(c, '/' | '\\' | ':'));
                if !ok {
                    break;
                }
                s.push(c);
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Ident,
                value: s,
                pos: start_byte,
            });
            continue;
        }
        return Err(dsl_err(
            calls.last().copied(),
            format!("unexpected character {ch:?}"),
            Some(start_byte),
        ));
    }

    tokens.push(Token {
        kind: TokenKind::Eof,
        value: String::new(),
        pos: source.len(),
    });
    Ok(tokens)
}

// ---------------------------------------------------------------------------
// Recursive-descent parser
// ---------------------------------------------------------------------------

struct Parser {
    tokens: Vec<Token>,
    index: usize,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self { tokens, index: 0 }
    }

    fn peek(&self, offset: usize) -> &Token {
        let idx = self.index + offset;
        if idx < self.tokens.len() {
            &self.tokens[idx]
        } else {
            self.tokens.last().unwrap()
        }
    }

    fn consume(&mut self) -> Token {
        let tok = self.peek(0).clone();
        if tok.kind != TokenKind::Eof {
            self.index += 1;
        }
        tok
    }

    fn is_punct(&self, value: &str, offset: usize) -> bool {
        let tok = self.peek(offset);
        tok.kind == TokenKind::Punct && tok.value == value
    }

    fn expect_punct(&mut self, value: &str, op: Option<&str>) -> Result<Token, V2Error> {
        let tok = self.peek(0).clone();
        if tok.kind == TokenKind::Punct && tok.value == value {
            return Ok(self.consume());
        }
        let got = if tok.kind == TokenKind::Eof {
            "end of input".to_string()
        } else {
            format!("{:?}", tok.value)
        };
        Err(dsl_err(
            op,
            format!("expected {value:?}, got {got}"),
            Some(tok.pos),
        ))
    }

    fn parse_value(&mut self, depth: usize, op: Option<&str>) -> Result<Value, V2Error> {
        let tok = self.peek(0).clone();
        if depth > MAX_DEPTH {
            return Err(dsl_err(
                op,
                format!("maximum nesting depth ({MAX_DEPTH}) exceeded"),
                Some(tok.pos),
            ));
        }
        match tok.kind {
            TokenKind::String => {
                self.consume();
                Ok(Value::String(tok.value))
            }
            TokenKind::Number => {
                self.consume();
                if tok.value.contains('.') {
                    let f: f64 = tok.value.parse().map_err(|_| {
                        dsl_err(op, format!("invalid number {}", tok.value), Some(tok.pos))
                    })?;
                    serde_json::Number::from_f64(f)
                        .map(Value::Number)
                        .ok_or_else(|| {
                            dsl_err(op, format!("invalid number {}", tok.value), Some(tok.pos))
                        })
                } else if let Ok(n) = tok.value.parse::<i64>() {
                    Ok(json!(n))
                } else if let Ok(u) = tok.value.parse::<u64>() {
                    Ok(json!(u))
                } else {
                    Err(dsl_err(
                        op,
                        format!("invalid integer {}", tok.value),
                        Some(tok.pos),
                    ))
                }
            }
            TokenKind::Ident => match tok.value.as_str() {
                "true" => {
                    self.consume();
                    Ok(Value::Bool(true))
                }
                "false" => {
                    self.consume();
                    Ok(Value::Bool(false))
                }
                "null" => {
                    self.consume();
                    Ok(Value::Null)
                }
                _ => Err(dsl_err(
                    op,
                    format!(
                        "unexpected bare identifier {:?}; quote strings with \"...\"",
                        tok.value
                    ),
                    Some(tok.pos),
                )),
            },
            TokenKind::Punct if tok.value == "[" => self.parse_array(depth + 1, op),
            TokenKind::Punct if tok.value == "{" => self.parse_object(depth + 1, op),
            _ => {
                let got = if tok.kind == TokenKind::Eof {
                    "end of input".to_string()
                } else {
                    format!("{:?}", tok.value)
                };
                Err(dsl_err(
                    op,
                    format!("expected value, got {got}"),
                    Some(tok.pos),
                ))
            }
        }
    }

    fn parse_array(&mut self, depth: usize, op: Option<&str>) -> Result<Value, V2Error> {
        if depth > MAX_DEPTH {
            return Err(dsl_err(
                op,
                format!("maximum nesting depth ({MAX_DEPTH}) exceeded"),
                Some(self.peek(0).pos),
            ));
        }
        self.expect_punct("[", op)?;
        let mut items = Vec::new();
        while !self.is_punct("]", 0) {
            items.push(self.parse_value(depth, op)?);
            if self.is_punct(",", 0) {
                self.consume();
                if self.is_punct("]", 0) {
                    break;
                }
            } else {
                break;
            }
        }
        self.expect_punct("]", op)?;
        Ok(Value::Array(items))
    }

    fn parse_object(&mut self, depth: usize, op: Option<&str>) -> Result<Value, V2Error> {
        if depth > MAX_DEPTH {
            return Err(dsl_err(
                op,
                format!("maximum nesting depth ({MAX_DEPTH}) exceeded"),
                Some(self.peek(0).pos),
            ));
        }
        self.expect_punct("{", op)?;
        let mut map = Map::new();
        while !self.is_punct("}", 0) {
            let key_tok = self.peek(0).clone();
            if key_tok.kind != TokenKind::Ident && key_tok.kind != TokenKind::String {
                return Err(dsl_err(
                    op,
                    "expected object property name",
                    Some(key_tok.pos),
                ));
            }
            self.consume();
            self.expect_punct(":", op)?;
            if map.contains_key(&key_tok.value) {
                return Err(dsl_err(
                    op,
                    format!("duplicate object key {:?}", key_tok.value),
                    Some(key_tok.pos),
                ));
            }
            let val = self.parse_value(depth, op)?;
            map.insert(key_tok.value, val);
            if self.is_punct(",", 0) {
                self.consume();
                if self.is_punct("}", 0) {
                    break;
                }
            } else {
                break;
            }
        }
        self.expect_punct("}", op)?;
        Ok(Value::Object(map))
    }

    fn parse_named_args_only(&mut self, step_index: usize, op: &str) -> Result<Map<String, Value>, V2Error> {
        let mut map = Map::new();
        while !self.is_punct(")", 0) {
            let key_tok = self.peek(0).clone();
            if key_tok.kind != TokenKind::Ident || !self.is_punct("=", 1) {
                return Err(dsl_err(
                    Some(op),
                    format!("steps[{step_index}] ({op}) expects key=value arguments"),
                    Some(key_tok.pos),
                ));
            }
            self.consume();
            self.consume();
            if map.contains_key(&key_tok.value) {
                return Err(dsl_err(
                    Some(op),
                    format!("steps[{step_index}] ({op}) duplicate argument {:?}", key_tok.value),
                    Some(key_tok.pos),
                ));
            }
            let val = self.parse_value(0, Some(op))?;
            map.insert(key_tok.value, val);
            if self.is_punct(",", 0) {
                self.consume();
                if self.is_punct(")", 0) {
                    break;
                }
            } else {
                break;
            }
        }
        Ok(map)
    }

    // -----------------------------------------------------------------------
    // Query Pipeline Parsing
    // -----------------------------------------------------------------------

    fn parse_query_pipeline(&mut self) -> Result<Vec<QueryStep>, V2Error> {
        if self.peek(0).kind == TokenKind::Eof {
            return Err(dsl_err(None, "query must be a nonempty pipeline", None));
        }
        let mut steps = Vec::new();
        steps.push(self.parse_query_step(0)?);
        while self.is_punct("|", 0) {
            self.consume();
            if steps.len() >= MAX_STEPS {
                return Err(dsl_err(
                    None,
                    format!("query pipeline exceeds the {MAX_STEPS}-step limit"),
                    Some(self.peek(0).pos),
                ));
            }
            steps.push(self.parse_query_step(steps.len())?);
        }
        if self.peek(0).kind != TokenKind::Eof {
            let tok = self.peek(0);
            return Err(dsl_err(
                steps.last().map(QueryStep::op_name),
                format!(
                    "unexpected token {:?}; separate pipeline steps with \"|\"",
                    tok.value
                ),
                Some(tok.pos),
            ));
        }
        validate_query_pipeline(&steps)?;
        Ok(steps)
    }

    fn parse_query_step(&mut self, step_index: usize) -> Result<QueryStep, V2Error> {
        let name_tok = self.peek(0).clone();
        if name_tok.kind != TokenKind::Ident {
            return Err(dsl_err(
                None,
                format!("steps[{step_index}] must start with an operation name"),
                Some(name_tok.pos),
            ));
        }
        self.consume();
        let op = name_tok
            .value
            .strip_prefix("q.")
            .unwrap_or(&name_tok.value);
        if matches!(op, "stageEdit" | "stagedEdits") {
            return Err(dsl_err(
                Some("rewrite"),
                format!("forge_query is strictly read-only; {op} moved to forge_ops rewrite(...)"),
                Some(name_tok.pos),
            ));
        }
        let has_parens = self.is_punct("(", 0);
        match op {
            "count" => {
                if has_parens {
                    self.expect_punct("(", Some("count"))?;
                    if !self.is_punct(")", 0) {
                        return Err(dsl_err(
                            Some("count"),
                            format!("steps[{step_index}] (count) takes no arguments"),
                            Some(self.peek(0).pos),
                        ));
                    }
                    self.expect_punct(")", Some("count"))?;
                }
                Ok(QueryStep::Count)
            }
            "limit" => self.parse_limit(step_index, has_parens),
            "project" => {
                let fields = self.parse_field_list("project", step_index, has_parens, false)?;
                Ok(QueryStep::Project(fields))
            }
            "distinct" => {
                let fields = self.parse_field_list("distinct", step_index, has_parens, true)?;
                Ok(QueryStep::Distinct(fields))
            }
            "groupBy" => {
                let fields = self.parse_field_list("groupBy", step_index, has_parens, false)?;
                if fields.iter().any(|f| f == "count") {
                    return Err(dsl_err(
                        Some("groupBy"),
                        "groupBy reserves count for the group size",
                        Some(name_tok.pos),
                    ));
                }
                Ok(QueryStep::GroupBy(fields))
            }
            "filter" => self.parse_filter(step_index, has_parens),
            "sortBy" | "top" | "aggregate" | "join" | "dependencies" | "dependents" | "impact"
            | "pathBetween" => self.parse_analysis(op, step_index, name_tok.pos),
            "files" | "search" | "read" | "outline" | "symbols" | "refs" | "graph" | "bridges"
            | "diagnostics" | "unit" | "unitCallers" | "slice" | "history" | "diff" | "stat" | "bashOutput" => {
                self.parse_source(op, step_index, has_parens)
            }
            _ => Err(dsl_err(
                None,
                format!(
                    "unknown query operation {:?} at steps[{step_index}]. Use files, search, read, outline, symbols, refs, graph, bridges, diagnostics, unit, unitCallers, slice, history, diff, stat, dependencies, dependents, impact, pathBetween, filter, project, limit, count, distinct, groupBy, sortBy, top, aggregate, join, or standalone bashOutput",
                    op
                ),
                Some(name_tok.pos),
            )),
        }
    }

    fn parse_limit(&mut self, step_index: usize, has_parens: bool) -> Result<QueryStep, V2Error> {
        if !has_parens {
            return Err(dsl_err(
                Some("limit"),
                format!("steps[{step_index}] (limit) requires a count"),
                Some(self.peek(0).pos),
            ));
        }
        self.expect_punct("(", Some("limit"))?;
        let val = if self.peek(0).kind == TokenKind::Ident && self.is_punct("=", 1) {
            let key = self.consume();
            if key.value != "count" {
                return Err(dsl_err(
                    Some("limit"),
                    format!("steps[{step_index}] (limit) only accepts count"),
                    Some(key.pos),
                ));
            }
            self.consume();
            self.parse_value(0, Some("limit"))?
        } else {
            self.parse_value(0, Some("limit"))?
        };
        if self.is_punct(",", 0) {
            self.consume();
        }
        self.expect_punct(")", Some("limit"))?;
        let count = val
            .as_u64()
            .filter(|n| *n <= MAX_ROWS)
            .ok_or_else(|| {
                dsl_err(
                    Some("limit"),
                    format!("steps[{step_index}] (limit) count must be an integer from 0 to {MAX_ROWS}"),
                    None,
                )
            })?;
        Ok(QueryStep::Limit(count as usize))
    }

    fn parse_field_list(
        &mut self,
        op: &str,
        step_index: usize,
        has_parens: bool,
        allow_empty: bool,
    ) -> Result<Vec<String>, V2Error> {
        if !has_parens {
            if allow_empty {
                return Ok(Vec::new());
            }
            return Err(dsl_err(
                Some(op),
                format!("steps[{step_index}] ({op}) requires field names"),
                Some(self.peek(0).pos),
            ));
        }
        self.expect_punct("(", Some(op))?;
        let mut fields = Vec::new();
        if self.is_punct(")", 0) {
            self.consume();
        } else if self.peek(0).kind == TokenKind::Ident && self.is_punct("=", 1) {
            let key = self.consume();
            if key.value != "fields" {
                return Err(dsl_err(
                    Some(op),
                    format!("steps[{step_index}] ({op}) only accepts fields"),
                    Some(key.pos),
                ));
            }
            self.consume();
            let val = self.parse_value(0, Some(op))?;
            let arr = val.as_array().ok_or_else(|| {
                dsl_err(
                    Some(op),
                    format!("steps[{step_index}] ({op}) fields must be an array"),
                    None,
                )
            })?;
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    dsl_err(
                        Some(op),
                        format!("steps[{step_index}] ({op}) fields must be strings"),
                        None,
                    )
                })?;
                fields.push(s.to_string());
            }
            if self.is_punct(",", 0) {
                self.consume();
            }
            self.expect_punct(")", Some(op))?;
        } else if self.is_punct("[", 0) {
            let val = self.parse_array(0, Some(op))?;
            for item in val.as_array().unwrap() {
                let s = item.as_str().ok_or_else(|| {
                    dsl_err(
                        Some(op),
                        format!("steps[{step_index}] ({op}) fields must be strings"),
                        None,
                    )
                })?;
                fields.push(s.to_string());
            }
            if self.is_punct(",", 0) {
                self.consume();
            }
            self.expect_punct(")", Some(op))?;
        } else {
            while !self.is_punct(")", 0) {
                let tok = self.peek(0).clone();
                if tok.kind == TokenKind::Ident || tok.kind == TokenKind::String {
                    self.consume();
                    fields.push(tok.value);
                } else {
                    return Err(dsl_err(
                        Some(op),
                        format!("steps[{step_index}] ({op}) expects field names"),
                        Some(tok.pos),
                    ));
                }
                if self.is_punct(",", 0) {
                    self.consume();
                    if self.is_punct(")", 0) {
                        break;
                    }
                } else {
                    break;
                }
            }
            self.expect_punct(")", Some(op))?;
        }
        if !allow_empty && (fields.is_empty() || fields.len() > 64) {
            return Err(dsl_err(
                Some(op),
                format!("steps[{step_index}] ({op}) requires 1-64 field names"),
                None,
            ));
        }
        if fields.len() > 64 {
            return Err(dsl_err(
                Some(op),
                format!("steps[{step_index}] ({op}) exceeds 64 field names"),
                None,
            ));
        }
        for f in &fields {
            if !validate_field_path(f) {
                return Err(dsl_err(
                    Some(op),
                    format!("steps[{step_index}] ({op}) invalid field path {f:?}"),
                    None,
                ));
            }
        }
        Ok(fields)
    }

    fn parse_filter(&mut self, step_index: usize, has_parens: bool) -> Result<QueryStep, V2Error> {
        if !has_parens {
            return Err(dsl_err(
                Some("filter"),
                format!("steps[{step_index}] (filter) requires a predicate"),
                Some(self.peek(0).pos),
            ));
        }
        self.expect_punct("(", Some("filter"))?;
        if self.is_punct(")", 0) {
            return Err(dsl_err(
                Some("filter"),
                format!("steps[{step_index}] (filter) requires a predicate"),
                Some(self.peek(0).pos),
            ));
        }
        let spec = if self.peek(0).kind == TokenKind::Ident
            && self.peek(0).value == "exists"
            && self.is_punct("(", 1)
        {
            self.consume();
            self.expect_punct("(", Some("filter"))?;
            let tok = self.peek(0).clone();
            if tok.kind != TokenKind::Ident && tok.kind != TokenKind::String {
                return Err(dsl_err(
                    Some("filter"),
                    format!("steps[{step_index}] (filter) exists() requires a field name"),
                    Some(tok.pos),
                ));
            }
            self.consume();
            self.expect_punct(")", Some("filter"))?;
            if !validate_field_path(&tok.value) {
                return Err(dsl_err(
                    Some("filter"),
                    format!("invalid filter field {:?}", tok.value),
                    Some(tok.pos),
                ));
            }
            FilterSpec {
                field: tok.value,
                op: FilterOp::Exists,
                value: None,
            }
        } else if (self.peek(0).kind == TokenKind::Ident || self.peek(0).kind == TokenKind::String)
            && self.peek(1).kind == TokenKind::Op
        {
            let field_tok = self.consume();
            let op_tok = self.consume();
            let rhs = self.parse_value(0, Some("filter"))?;
            if !validate_field_path(&field_tok.value) {
                return Err(dsl_err(
                    Some("filter"),
                    format!("invalid filter field {:?}", field_tok.value),
                    Some(field_tok.pos),
                ));
            }
            let op = match op_tok.value.as_str() {
                "==" => FilterOp::Eq,
                "!=" => FilterOp::Ne,
                "~=" => FilterOp::Contains,
                "^=" => FilterOp::Prefix,
                _ => {
                    return Err(dsl_err(
                        Some("filter"),
                        format!("unsupported filter operator {:?}", op_tok.value),
                        Some(op_tok.pos),
                    ))
                }
            };
            if matches!(op, FilterOp::Contains | FilterOp::Prefix) && !rhs.is_string() {
                return Err(dsl_err(
                    Some("filter"),
                    "contains (~=) and prefix (^=) require a string value",
                    Some(op_tok.pos),
                ));
            }
            FilterSpec {
                field: field_tok.value,
                op,
                value: Some(rhs),
            }
        } else if self.is_punct("{", 0) {
            let obj = self.parse_object(0, Some("filter"))?;
            filter_spec_from_map(obj.as_object().unwrap(), step_index)?
        } else if self.peek(0).kind == TokenKind::Ident && self.is_punct("=", 1) {
            let named = self.parse_named_args_only(step_index, "filter")?;
            if let Some(where_val) = named.get("where") {
                if named.len() != 1 || !where_val.is_object() {
                    return Err(dsl_err(
                        Some("filter"),
                        format!("steps[{step_index}] (filter) where must be an object"),
                        None,
                    ));
                }
                filter_spec_from_map(where_val.as_object().unwrap(), step_index)?
            } else {
                filter_spec_from_map(&named, step_index)?
            }
        } else {
            return Err(dsl_err(
                Some("filter"),
                format!("steps[{step_index}] (filter) expects field == value, exists(field), or field=..., op=..., value=..."),
                Some(self.peek(0).pos),
            ));
        };
        if self.is_punct(",", 0) {
            self.consume();
        }
        self.expect_punct(")", Some("filter"))?;
        Ok(QueryStep::Filter(spec))
    }

    fn parse_analysis(
        &mut self,
        op: &str,
        step_index: usize,
        op_pos: usize,
    ) -> Result<QueryStep, V2Error> {
        self.expect_punct("(", Some(op))?;
        let mut args = Map::new();
        let mut join_source: Option<QueryStep> = None;

        if op == "join" {
            let tok = self.consume();
            let src_op = tok.value.strip_prefix("q.").unwrap_or(&tok.value);
            if tok.kind != TokenKind::Ident
                || !matches!(
                    src_op,
                    "files"
                        | "search"
                        | "outline"
                        | "symbols"
                        | "refs"
                        | "graph"
                        | "unit"
                        | "unitCallers"
                        | "slice"
                )
                || !self.is_punct("(", 0)
            {
                return Err(dsl_err(
                    Some("join"),
                    "join expects one read-only lookup, e.g. join(symbols(\"run\"), on=path)",
                    Some(tok.pos),
                ));
            }
            // A join lookup is independent: it cannot inherit the left paths.
            join_source = Some(self.parse_source(src_op, 0, true)?);
            if !self.is_punct(")", 0) {
                self.expect_punct(",", Some("join"))?;
            }
        }

        let mut positional: Vec<&'static str> = match op {
            "sortBy" => vec!["field"],
            "top" => vec!["count"],
            "pathBetween" => vec!["from", "to"],
            "dependencies" | "dependents" | "impact" => vec!["target"],
            _ => Vec::new(),
        };
        let mut saw_named = false;

        while !self.is_punct(")", 0) {
            let key = if self.peek(0).kind == TokenKind::Ident && self.is_punct("=", 1) {
                saw_named = true;
                let k = self.consume().value;
                self.consume();
                k
            } else if !saw_named && !positional.is_empty() {
                positional.remove(0).to_string()
            } else {
                return Err(dsl_err(
                    Some(op),
                    format!("{op} expects key=value arguments"),
                    Some(self.peek(0).pos),
                ));
            };

            let tok = self.peek(0).clone();
            let is_field_arg = op == "aggregate"
                || matches!(key.as_str(), "field" | "by" | "on" | "right");
            let is_literal_ident = tok.kind == TokenKind::Ident
                && matches!(tok.value.as_str(), "true" | "false" | "null");
            let val = if is_field_arg && tok.kind == TokenKind::Ident && !is_literal_ident {
                Value::String(self.consume().value)
            } else {
                self.parse_value(0, Some(op))?
            };

            if args.contains_key(&key) {
                return Err(dsl_err(
                    Some(op),
                    format!("steps[{step_index}] ({op}) duplicate argument {key:?}"),
                    Some(tok.pos),
                ));
            }
            args.insert(key, val);
            if !self.is_punct(",", 0) {
                break;
            }
            self.consume();
        }
        self.expect_punct(")", Some(op))?;

        match op {
            "sortBy" => {
                check_allowed_keys(op, &args, &["field", "desc"])?;
                let field = req_field_path(op, &args, "field")?;
                let desc = opt_bool(op, &args, "desc")?.unwrap_or(false);
                Ok(QueryStep::SortBy { field, desc })
            }
            "top" => {
                check_allowed_keys(op, &args, &["count", "by"])?;
                let count = args
                    .get("count")
                    .and_then(Value::as_u64)
                    .filter(|n| *n <= MAX_ROWS)
                    .ok_or_else(|| {
                        dsl_err(
                            Some("top"),
                            format!("top needs an integer count from 0 to {MAX_ROWS}"),
                            Some(op_pos),
                        )
                    })? as usize;
                let by = match args.get("by") {
                    None => None,
                    Some(v) => Some(
                        v.as_str()
                            .filter(|s| validate_field_path(s))
                            .ok_or_else(|| dsl_err(Some("top"), "top by must be a valid field path", None))?
                            .to_string(),
                    ),
                };
                Ok(QueryStep::Top { count, by })
            }
            "aggregate" => {
                check_allowed_keys(op, &args, &["sum", "avg", "min", "max"])?;
                if args.is_empty() {
                    return Err(dsl_err(
                        Some("aggregate"),
                        "aggregate requires at least one of sum, avg, min, max",
                        Some(op_pos),
                    ));
                }
                let mut specs = Vec::with_capacity(args.len());
                for (k, v) in args {
                    let field = v
                        .as_str()
                        .filter(|s| validate_field_path(s))
                        .ok_or_else(|| {
                            dsl_err(Some("aggregate"), format!("invalid aggregate field for {k}"), None)
                        })?
                        .to_string();
                    specs.push((k, field));
                }
                Ok(QueryStep::Aggregate { specs })
            }
            "join" => {
                check_allowed_keys(op, &args, &["on", "right", "kind"])?;
                let source = join_source.ok_or_else(|| {
                    dsl_err(Some("join"), "join needs a read-only lookup", Some(op_pos))
                })?;
                let on = req_field_path("join", &args, "on")?;
                let right = match args.get("right") {
                    None => None,
                    Some(v) => Some(
                        v.as_str()
                            .filter(|s| validate_field_path(s))
                            .ok_or_else(|| dsl_err(Some("join"), "invalid join right field", None))?
                            .to_string(),
                    ),
                };
                let kind = match args.get("kind") {
                    None => JoinKind::Inner,
                    Some(Value::String(s)) if s == "inner" => JoinKind::Inner,
                    Some(Value::String(s)) if s == "left" => JoinKind::Left,
                    _ => return Err(dsl_err(Some("join"), "join kind must be \"inner\" or \"left\"", None)),
                };
                Ok(QueryStep::Join {
                    source: Box::new(source),
                    on,
                    right,
                    kind,
                })
            }
            "dependencies" | "dependents" | "impact" | "pathBetween" => {
                let kind = match op {
                    "dependencies" => TraversalKind::Dependencies,
                    "dependents" => TraversalKind::Dependents,
                    "impact" => TraversalKind::Impact,
                    _ => TraversalKind::PathBetween,
                };
                let allowed: &[&str] = match kind {
                    TraversalKind::Dependencies | TraversalKind::Dependents => &["target", "files"],
                    TraversalKind::Impact => &["target", "maxDepth", "files"],
                    TraversalKind::PathBetween => &["from", "to", "maxDepth", "files"],
                };
                check_allowed_keys(op, &args, allowed)?;
                let (from, to) = if kind == TraversalKind::PathBetween {
                    (req_nonempty_str(op, &args, "from")?, Some(req_nonempty_str(op, &args, "to")?))
                } else {
                    (req_nonempty_str(op, &args, "target")?, None)
                };
                let max_depth = match args.get("maxDepth") {
                    None => None,
                    Some(v) => {
                        let d = v.as_u64().filter(|n| (1..=64).contains(n)).ok_or_else(|| {
                            dsl_err(Some(op), format!("{op} maxDepth must be an integer from 1 to 64"), None)
                        })?;
                        Some(d)
                    }
                };
                Ok(QueryStep::Traversal {
                    kind,
                    from,
                    to,
                    max_depth,
                    scope: graph_scope(op, &mut args)?,
                })
            }
            _ => unreachable!(),
        }
    }

    fn parse_source(
        &mut self,
        op: &str,
        step_index: usize,
        has_parens: bool,
    ) -> Result<QueryStep, V2Error> {
        let mut args = Map::new();
        let mut positional: Option<(Value, usize)> = None;
        if has_parens {
            self.expect_punct("(", Some(op))?;
            let mut arg_index = 0usize;
            while !self.is_punct(")", 0) {
                let is_named = self.peek(0).kind == TokenKind::Ident && self.is_punct("=", 1);
                if is_named {
                    let key_tok = self.consume();
                    self.consume();
                    if args.contains_key(&key_tok.value) {
                        return Err(dsl_err(
                            Some(op),
                            format!(
                                "steps[{step_index}] ({op}) duplicate argument {:?}",
                                key_tok.value
                            ),
                            Some(key_tok.pos),
                        ));
                    }
                    let val = self.parse_value(0, Some(op))?;
                    args.insert(key_tok.value, val);
                } else {
                    if arg_index > 0 {
                        return Err(dsl_err(
                            Some(op),
                            format!(
                                "steps[{step_index}] ({op}) only accepts one positional argument; pass subsequent arguments as key=value"
                            ),
                            Some(self.peek(0).pos),
                        ));
                    }
                    let pos = self.peek(0).pos;
                    let val = self.parse_value(0, Some(op))?;
                    positional = Some((val, pos));
                }
                arg_index += 1;
                if self.is_punct(",", 0) {
                    self.consume();
                    if self.is_punct(")", 0) {
                        break;
                    }
                } else {
                    break;
                }
            }
            self.expect_punct(")", Some(op))?;
        }
        let step = compile_source_step(op, step_index, args, positional)?;
        if (step_index == 0 && step.is_inherited_fanout())
            || matches!(&step, QueryStep::Diagnostics { targets: BatchTarget::Inherited }) {
            return Err(dsl_err(Some(op), format!("{op} requires an explicit target here"), None));
        }
        Ok(step)
    }

    // -----------------------------------------------------------------------
    // Ops Command Parsing
    // -----------------------------------------------------------------------

    fn parse_ops_command(&mut self) -> Result<OpsCmd, V2Error> {
        if self.peek(0).kind == TokenKind::Eof {
            return Err(dsl_err(Some("commit"), "cmd must be a nonempty command", None));
        }
        let name_tok = self.consume();
        if name_tok.kind != TokenKind::Ident {
            return Err(dsl_err(
                Some("commit"),
                "cmd must start with a command name",
                Some(name_tok.pos),
            ));
        }
        let op = name_tok.value.as_str();
        let (pos_names, allowed): (&[&str], &[&str]) = match op {
            "resolve" => (&["ticket", "choice"], &["ticket", "choice", "teamTaskId", "receipt"]),
            "commit" => (&["capsuleId", "reason"], &["capsuleId", "reason", "teamTaskId", "receipt"]),
            "move" => (
                &["path", "destination"],
                &["path", "destination", "revision", "reason", "teamTaskId"],
            ),
            "copy" => (
                &["path", "destination"],
                &["path", "destination", "revision", "reason", "teamTaskId"],
            ),
            "remove" => (&["path"], &["path", "revision", "reason", "teamTaskId"]),
            "replace" => (
                &["path", "pattern", "replacement"],
                &[
                    "path",
                    "pattern",
                    "replacement",
                    "glob",
                    "maxReplacements",
                    "maxFiles",
                    "reason",
                    "dryRun",
                    "teamTaskId",
                    "receipt",
                    "allowSyntaxErrors",
                ],
            ),
            "rollback" => (
                &["target"],
                &[
                    "target",
                    "reason",
                    "mode",
                    "rollbackMode",
                    "planRevision",
                    "path",
                    "teamTaskId",
                ],
            ),
            "recover" => (&[], &[]),
            "rewrite" => (
                &["path"],
                &[
                    "from",
                    "path",
                    "revision",
                    "node",
                    "step",
                    "target",
                    "replace",
                    "symbol",
                    "nearLine",
                    "wrap",
                    "insertBefore",
                    "insertAfter",
                    "appendArg",
                    "appendParam",
                    "reason",
                    "teamTaskId",
                    "receipt",
                ],
            ),
            _ => {
                return Err(dsl_err(
                    Some("commit"),
                    format!(
                        "unknown command {op:?}; use resolve, commit, move, copy, remove, replace, rollback, recover, rewrite"
                    ),
                    Some(name_tok.pos),
                ))
            }
        };

        self.expect_punct("(", Some(op))?;
        let mut positional = Vec::new();
        let mut named = Map::new();
        let mut saw_named = false;

        while !self.is_punct(")", 0) {
            let is_named = (self.peek(0).kind == TokenKind::Ident
                || self.peek(0).kind == TokenKind::String)
                && self.is_punct("=", 1);
            if is_named {
                saw_named = true;
                let key_tok = self.consume();
                self.consume();
                if named.contains_key(&key_tok.value) {
                    return Err(dsl_err(
                        Some(op),
                        format!("duplicate argument {:?}", key_tok.value),
                        Some(key_tok.pos),
                    ));
                }
                if !allowed.contains(&key_tok.value.as_str()) {
                    return Err(dsl_err(
                        Some(op),
                        format!("unknown argument {:?} for {op}", key_tok.value),
                        Some(key_tok.pos),
                    ));
                }
                let val = self.parse_ops_value(op, 0)?;
                named.insert(key_tok.value, val);
            } else {
                if saw_named {
                    return Err(dsl_err(
                        Some(op),
                        "positional arguments must precede named arguments",
                        Some(self.peek(0).pos),
                    ));
                }
                if positional.len() >= pos_names.len() {
                    return Err(dsl_err(
                        Some(op),
                        format!(
                            "{op} accepts {} positional argument(s); pass the rest as key=value",
                            pos_names.len()
                        ),
                        Some(self.peek(0).pos),
                    ));
                }
                positional.push((self.parse_ops_value(op, 0)?, self.peek(0).pos));
            }
            if self.is_punct(",", 0) {
                self.consume();
                if self.is_punct(")", 0) {
                    break;
                }
            } else {
                break;
            }
        }
        self.expect_punct(")", Some(op))?;
        if self.peek(0).kind != TokenKind::Eof {
            return Err(dsl_err(
                Some(op),
                "cmd accepts exactly one command",
                Some(self.peek(0).pos),
            ));
        }

        let mut args = Map::new();
        for (i, (val, pos)) in positional.into_iter().enumerate() {
            let key = pos_names[i];
            if named.contains_key(key) {
                return Err(dsl_err(
                    Some(op),
                    format!("positional argument conflicts with named argument {key:?}"),
                    Some(pos),
                ));
            }
            args.insert(key.to_string(), val);
        }
        for (k, v) in named {
            args.insert(k, v);
        }

        compile_ops_cmd(op, args)
    }

    fn parse_ops_value(&mut self, op: &str, depth: usize) -> Result<Value, V2Error> {
        let tok = self.peek(0).clone();
        if depth > MAX_DEPTH {
            return Err(dsl_err(Some(op), format!("maximum nesting depth ({MAX_DEPTH}) exceeded"), Some(tok.pos)));
        }
        match tok.kind {
            TokenKind::String => {
                self.consume();
                Ok(Value::String(tok.value))
            }
            TokenKind::Ident => {
                self.consume();
                match tok.value.as_str() {
                    "true" => Ok(Value::Bool(true)),
                    "false" => Ok(Value::Bool(false)),
                    "null" => Ok(Value::Null),
                    _ => Ok(Value::String(tok.value)),
                }
            }
            TokenKind::Number => self.parse_value(0, Some(op)),
            TokenKind::Punct if tok.value == "[" => {
                self.expect_punct("[", Some(op))?;
                let mut items = Vec::new();
                while !self.is_punct("]", 0) {
                    items.push(self.parse_ops_value(op, depth + 1)?);
                    if self.is_punct(",", 0) {
                        self.consume();
                        if self.is_punct("]", 0) {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                self.expect_punct("]", Some(op))?;
                Ok(Value::Array(items))
            }
            TokenKind::Punct if tok.value == "{" => self.parse_object(depth + 1, Some(op)),
            _ => {
                let got = if tok.kind == TokenKind::Eof {
                    "end of command".to_string()
                } else {
                    format!("{:?}", tok.value)
                };
                Err(dsl_err(
                    Some(op),
                    format!("expected a string, number, boolean, array or object, got {got}"),
                    Some(tok.pos),
                ))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Compilation & Validation Helpers
// ---------------------------------------------------------------------------

pub fn validate_field_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 256
        && path.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
}

fn check_allowed_keys(op: &str, args: &Map<String, Value>, allowed: &[&str]) -> Result<(), V2Error> {
    for key in args.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(dsl_err(
                Some(op),
                format!("unknown argument {key:?} for {op}"),
                None,
            ));
        }
    }
    Ok(())
}

fn assign_unique(
    args: &mut Map<String, Value>,
    key: &str,
    value: Value,
    step_index: usize,
    op: &str,
    pos: usize,
) -> Result<(), V2Error> {
    if args.contains_key(key) {
        return Err(dsl_err(
            Some(op),
            format!(
                "steps[{step_index}] ({op}) positional argument conflicts with named argument {key:?}"
            ),
            Some(pos),
        ));
    }
    args.insert(key.to_string(), value);
    Ok(())
}

fn req_nonempty_str(op: &str, args: &Map<String, Value>, key: &str) -> Result<String, V2Error> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .ok_or_else(|| dsl_err(Some(op), format!("{op} requires nonempty string {key}"), None))
}

fn opt_nonempty_str(
    op: &str,
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, V2Error> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.clone())),
        _ => Err(dsl_err(
            Some(op),
            format!("{op} {key} must be a nonempty string"),
            None,
        )),
    }
}

fn req_field_path(op: &str, args: &Map<String, Value>, key: &str) -> Result<String, V2Error> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| validate_field_path(s))
        .map(|s| s.to_string())
        .ok_or_else(|| dsl_err(Some(op), format!("{op} requires valid field path {key}"), None))
}

fn opt_bool(op: &str, args: &Map<String, Value>, key: &str) -> Result<Option<bool>, V2Error> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        _ => Err(dsl_err(Some(op), format!("{op} {key} must be a boolean"), None)),
    }
}

fn opt_pos_int(op: &str, args: &Map<String, Value>, key: &str) -> Result<Option<u64>, V2Error> {
    match args.get(key) {
        None => Ok(None),
        Some(v) => match v.as_u64() {
            Some(n) if n >= 1 => Ok(Some(n)),
            _ => Err(dsl_err(
                Some(op),
                format!("{op} {key} must be a positive integer"),
                None,
            )),
        },
    }
}

fn string_or_array(
    op: &str,
    key: &str,
    val: &Value,
    min: usize,
    max: usize,
) -> Result<Vec<String>, V2Error> {
    match val {
        Value::String(s) if !s.trim().is_empty() => Ok(vec![s.trim().to_string()]),
        Value::Array(arr) => {
            if arr.len() < min || arr.len() > max {
                return Err(dsl_err(
                    Some(op),
                    format!("{op} {key} must contain {min}-{max} nonempty strings"),
                    None,
                ));
            }
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        dsl_err(
                            Some(op),
                            format!("{op} {key} entries must be nonempty strings"),
                            None,
                        )
                    })?;
                out.push(s.to_string());
            }
            Ok(out)
        }
        _ => Err(dsl_err(
            Some(op),
            format!("{op} {key} must be a nonempty string or string array"),
            None,
        )),
    }
}

fn parse_batch_target(
    op: &str,
    positional: Option<(Value, usize)>,
    args: &mut Map<String, Value>,
    primary_key: &str,
    max: usize,
) -> Result<BatchTarget, V2Error> {
    let mut raw: Option<Value> = None;
    if let Some((val, pos)) = positional {
        if args.contains_key(primary_key) || args.contains_key("files") || args.contains_key("path") {
            return Err(dsl_err(
                Some(op),
                format!("{op} positional target conflicts with named path/target/files argument"),
                Some(pos),
            ));
        }
        raw = Some(val);
    } else if let Some(val) = args.remove("files") {
        if args.contains_key(primary_key) || args.contains_key("path") {
            return Err(dsl_err(
                Some(op),
                format!("{op} cannot combine files with {primary_key}/path"),
                None,
            ));
        }
        raw = Some(val);
    } else if let Some(val) = args.remove(primary_key) {
        if primary_key != "path" && args.contains_key("path") {
            return Err(dsl_err(
                Some(op),
                format!("{op} cannot combine {primary_key} with path"),
                None,
            ));
        }
        raw = Some(val);
    } else if primary_key != "path" {
        if let Some(val) = args.remove("path") {
            raw = Some(val);
        }
    }

    let Some(val) = raw else {
        return Ok(BatchTarget::Inherited);
    };
    let list = string_or_array(op, primary_key, &val, 1, max)?;
    Ok(BatchTarget::exact(list))
}

fn graph_scope(op: &str, args: &mut Map<String, Value>) -> Result<GraphScope, V2Error> {
    if let Some(dir) = opt_nonempty_str(op, args, "dir")? {
        if args.contains_key("files") {
            return Err(dsl_err(Some(op), "dir and exact files are mutually exclusive", None));
        }
        return Ok(GraphScope::Directory(dir.trim().to_owned()));
    }
    let Some(mut files) = args.remove("files") else {
        return Ok(GraphScope::Workspace);
    };
    if let Value::Array(entries) = &mut files {
        unwrap_path_objects(entries);
    }
    let paths = string_or_array(op, "files", &files, 1, MAX_GRAPH_FILES)?;
    Ok(GraphScope::Files(BatchTarget::exact(paths)))
}

// Keep M1's [{path:"..."}] spelling, but never silently discard extra selectors.
fn unwrap_path_objects(entries: &mut [Value]) {
    for entry in entries {
        if let Some(path) = entry.as_object_mut()
            .filter(|obj| obj.len() == 1)
            .and_then(|obj| obj.remove("path"))
        {
            *entry = path;
        }
    }
}

fn graph_positional_key(value: &Value) -> Result<&'static str, V2Error> {
    // Brackets alone are literal routing filenames, not glob character classes.
    // Decide from the contents, never from the container or workspace state.
    let entries = match value {
        Value::Array(items) => items.as_slice(),
        item => std::slice::from_ref(item),
    };
    let mut glob = false;
    let mut exact = false;
    for item in entries {
        if item.as_str().is_some_and(|s| s.trim().starts_with('!') || s.contains(['*', '?', ','])) {
            glob = true;
        } else {
            exact = true;
        }
    }
    if exact && glob {
        return Err(dsl_err(Some("graph"), "mixed positional paths and patterns: specify glob= or files=", None));
    }
    Ok(if glob { "glob" } else { "files" })
}

fn query_globs(op: &str, value: Option<&Value>) -> Result<Vec<String>, V2Error> {
    let Some(value) = value else { return Ok(Vec::new()) };
    let inputs = string_or_array(op, "glob", value, 1, MAX_QUERY_GLOBS)?;
    let mut globs = Vec::new();
    for input in inputs {
        // Legacy comma lists also work inside singleton arrays. Do not split
        // alternations or character classes such as *.{ts,tsx} and [a,b].
        let mut depth = 0usize;
        for pattern in input.split(|ch| {
            match ch {
                '{' | '[' => depth += 1,
                '}' | ']' => depth = depth.saturating_sub(1),
                _ => {}
            }
            ch == ',' && depth == 0
        }) {
            let pattern = pattern.trim();
            if pattern.is_empty() || pattern == "!" || globs.len() >= MAX_QUERY_GLOBS {
                return Err(dsl_err(Some(op), format!("{op} glob requires 1-64 nonempty patterns"), None));
            }
            globs.push(pattern.to_owned());
        }
    }
    Ok(globs)
}

fn filter_spec_from_map(map: &Map<String, Value>, step_index: usize) -> Result<FilterSpec, V2Error> {
    for k in map.keys() {
        if !matches!(k.as_str(), "field" | "op" | "value" | "valueJson") {
            return Err(dsl_err(
                Some("filter"),
                format!("steps[{step_index}] (filter) unknown field {k:?}"),
                None,
            ));
        }
    }
    let field = req_field_path("filter", map, "field")?;
    let operation = opt_nonempty_str("filter", map, "op")?;
    let op_str = operation.as_deref().unwrap_or("eq");
    let op = match op_str {
        "eq" => FilterOp::Eq,
        "ne" => FilterOp::Ne,
        "contains" => FilterOp::Contains,
        "prefix" => FilterOp::Prefix,
        "exists" => FilterOp::Exists,
        _ => {
            return Err(dsl_err(
                Some("filter"),
                format!("unsupported filter op {op_str:?}"),
                None,
            ))
        }
    };
    let value = if let Some(raw) = map.get("valueJson") {
        if map.contains_key("value") {
            return Err(dsl_err(Some("filter"), "conflicting filter values", None));
        }
        let s = raw.as_str().ok_or_else(|| {
            dsl_err(Some("filter"), "filter valueJson must be a JSON string", None)
        })?;
        let parsed: Value = serde_json::from_str(s)
            .map_err(|_| dsl_err(Some("filter"), "invalid filter valueJson", None))?;
        Some(parsed)
    } else {
        map.get("value").cloned()
    };
    if matches!(op, FilterOp::Contains | FilterOp::Prefix)
        && !value.as_ref().is_some_and(Value::is_string)
    {
        return Err(dsl_err(
            Some("filter"),
            "filter contains/prefix requires a string value",
            None,
        ));
    }
    if op == FilterOp::Exists && value.is_some() {
        return Err(dsl_err(Some("filter"), "exists does not accept a value", None));
    }
    if op != FilterOp::Exists && value.is_none() {
        return Err(dsl_err(
            Some("filter"),
            format!("filter op {op_str} requires value"),
            None,
        ));
    }
    Ok(FilterSpec { field, op, value })
}

fn bounded_int(
    op: &str,
    args: &Map<String, Value>,
    key: &str,
    min: u64,
    max: u64,
) -> Result<Option<u64>, V2Error> {
    args.get(key)
        .map(|v| {
            v.as_u64().filter(|n| (min..=max).contains(n)).ok_or_else(|| {
                dsl_err(
                    Some(op),
                    format!("{op} {key} must be an integer from {min} to {max}"),
                    None,
                )
            })
        })
        .transpose()
}

fn compile_search(mut args: Map<String, Value>) -> Result<SearchSpec, V2Error> {
    const OPTIONS: &[&str] = &[
        "mode",
        "limit",
        "before",
        "after",
        "multiline",
        "outputMode",
        "cursor",
        "glob",
    ];
    let invalid = |message: &str| dsl_err(Some("search"), message, None);
    for (alias, key) in [
        ("query", "pattern"),
        ("path", "dir"),
        ("beforeContext", "before"),
        ("afterContext", "after"),
    ] {
        if let Some(value) = args.remove(alias) {
            if args.insert(key.into(), value).is_some() {
                return Err(invalid(&format!("search cannot combine {alias} and {key}")));
            }
        }
    }
    if let Some(value) = args.remove("options") {
        let Value::Object(options) = value else {
            return Err(invalid("search options must be an object"));
        };
        check_allowed_keys("search", &options, OPTIONS)?;
        for (key, value) in options {
            args.entry(key).or_insert(value);
        }
    }
    for key in args.keys() {
        if !OPTIONS.contains(&key.as_str())
            && !matches!(key.as_str(), "pattern" | "patterns" | "what" | "dir")
        {
            return Err(invalid(&format!("unknown argument {key:?} for search")));
        }
    }
    // A singleton DSL array is a scalar (even for regex or multiline). The
    // lower-level RPC still requires at least two entries in `patterns`.
    if let Some(Value::Array(list)) = args.get("patterns") {
        if let [value] = list.as_slice() {
            let single = value.clone();
            args.remove("patterns");
            if args.insert("pattern".into(), single).is_some() {
                return Err(invalid("provide either pattern or patterns, not both"));
            }
        }
    }
    if let Some((key, _)) = args.iter().find(|(_, value)| value.is_null()) {
        return Err(invalid(&format!("search {key} cannot be null")));
    }
    if args
        .get("pattern")
        .is_some_and(|v| v.as_str().is_some_and(|s| s.trim().is_empty()))
        && args
            .get("what")
            .and_then(Value::as_str)
            .is_some_and(|s| s.trim() == "path")
    {
        return Err(invalid("search path pattern must not be blank"));
    }
    bounded_int("search", &args, "limit", 1, crate::search_v2::LIMIT_MAX)?;
    for key in ["before", "after"] {
        bounded_int("search", &args, key, 0, crate::search_v2::CONTEXT_MAX)?;
    }
    let what = opt_nonempty_str("search", &args, "what")?;
    let dir = opt_nonempty_str("search", &args, "dir")?.map(|s| s.trim().to_owned());
    let globs = query_globs("search", args.get("glob"))?;
    SearchSpec::compile(
        &args,
        what.as_deref().map(str::trim).unwrap_or("content"),
        dir,
        globs,
    )
    .map_err(|e| invalid(&e.message))
}

fn expand_read_file_shorthand(
    entry: Value,
    step_index: usize,
    position: usize,
) -> Result<Value, V2Error> {
    let Value::String(raw) = entry else {
        if let Some(obj) = entry.as_object() {
            if obj
                .get("path")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
            {
                return Err(dsl_err(
                    Some("read"),
                    format!("steps[{step_index}] (read) files[{position}].path must not be blank"),
                    None,
                ));
            }
            return Ok(entry);
        }
        return Err(dsl_err(
            Some("read"),
            format!("steps[{step_index}] (read) files[{position}] must be a string or selector object"),
            None,
        ));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(dsl_err(
            Some("read"),
            format!("steps[{step_index}] (read) files[{position}].path must not be blank"),
            None,
        ));
    }
    // Parse trailing :head:N, :tail:N, :M-N, :M before `#` splitting so files like `notes#1.md:1-10` stay intact.
    if let Some((head_path, count_str)) = trimmed.rsplit_once(":head:") {
        if !head_path.is_empty() && !count_str.is_empty() && count_str.bytes().all(|b| b.is_ascii_digit()) {
            let count: u64 = count_str.parse().unwrap_or(0);
            if count < 1 {
                return Err(dsl_err(
                    Some("read"),
                    format!("steps[{step_index}] (read) files[{position}] head count must be a positive integer"),
                    None,
                ));
            }
            return Ok(json!({ "path": head_path, "startLine": 1, "endLine": count }));
        }
    }
    if let Some((tail_path, count_str)) = trimmed.rsplit_once(":tail:") {
        if !tail_path.is_empty() && !count_str.is_empty() && count_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(dsl_err(
                Some("read"),
                format!(
                    "steps[{step_index}] (read) files[{position}] ({trimmed:?}) uses :tail:N, which is only supported for single-file reads; use read({trimmed:?})"
                ),
                None,
            ));
        }
    }
    if let Some((file_part, line_part)) = trimmed.rsplit_once(':') {
        if !file_part.is_empty() && !line_part.is_empty() {
            if let Some((a, b)) = line_part.split_once('-') {
                if !a.is_empty()
                    && !b.is_empty()
                    && a.bytes().all(|c| c.is_ascii_digit())
                    && b.bytes().all(|c| c.is_ascii_digit())
                {
                    let start: u64 = a.parse().map_err(|_| {
                        dsl_err(Some("read"), "startLine must be a positive integer", None)
                    })?;
                    let end: u64 = b.parse().map_err(|_| {
                        dsl_err(Some("read"), "endLine must be a positive integer", None)
                    })?;
                    if start == 0 || end == 0 {
                        return Err(dsl_err(Some("read"), "line numbers must be positive integers", None));
                    }
                    if end < start {
                        return Err(dsl_err(
                            Some("read"),
                            format!(
                                "files[{position}] ({file_part:?}): endLine ({end}) precedes startLine ({start}); use 1-based absolute inclusive line numbers. For N lines, endLine = startLine + N - 1; offset/limit do not apply to batch reads"
                            ),
                            None,
                        ));
                    }
                    return Ok(json!({ "path": file_part, "startLine": start, "endLine": end }));
                }
            } else if line_part.bytes().all(|c| c.is_ascii_digit()) {
                let line: u64 = line_part.parse().map_err(|_| {
                    dsl_err(Some("read"), "line number must be a positive integer", None)
                })?;
                return Ok(json!({ "path": file_part, "startLine": line, "endLine": line }));
            }
        }
    }
    if let Some(hash) = trimmed.rfind('#') {
        if hash > 0 && hash < trimmed.len() - 1 {
            let suffix = &trimmed[hash + 1..];
            if !suffix.contains('/') && !suffix.contains('\\') {
                return Ok(json!({ "path": &trimmed[..hash], "symbol": suffix }));
            }
        }
    }
    Ok(json!({ "path": trimmed }))
}

fn compile_read(mut args: Map<String, Value>, step_index: usize) -> Result<ReadSpec, V2Error> {
    let invalid = |message: &str| dsl_err(Some("read"), message, None);
    check_allowed_keys(
        "read",
        &args,
        &[
            "path",
            "target",
            "symbol",
            "offset",
            "limit",
            "tail",
            "files",
            "cursor",
            "format",
            "sheet",
            "encoding",
            "headerMode",
            "revision",
            "charOffset",
        ],
    )?;
    let format = ReadFormat::parse(args.get("format")).map_err(|e| invalid(&e.message))?;
    if args.contains_key("files") || args.contains_key("cursor") {
        if args.contains_key("offset") || args.contains_key("limit") {
            return Err(invalid(
                r#"offset/limit apply to single reads. Use read(["a.ts:50","b.ts:1-20"]) or read(cursor="...") alone."#,
            ));
        }
        read_v2::validate_batch_args(&args).map_err(|e| invalid(&e.message))?;
        if !matches!(format, ReadFormat::Auto | ReadFormat::Text) {
            return Err(invalid("files/cursor reads select UTF-8 text or symbols"));
        }
        if let Some(cursor) = opt_nonempty_str("read", &args, "cursor")? {
            if args.len() != 1 {
                return Err(invalid("read continuation requires cursor alone"));
            }
            return Ok(ReadSpec::Cursor(cursor));
        }
        let Some(Value::Array(files)) = args.remove("files") else {
            return Err(invalid("read files must be an array of 1-20 selectors"));
        };
        if !(1..=MAX_READ_FILES).contains(&files.len()) {
            return Err(invalid("read files must contain 1-20 selectors"));
        }
        let expanded = files
            .into_iter()
            .enumerate()
            .map(|(i, item)| expand_read_file_shorthand(item, step_index, i))
            .collect::<Result<Vec<_>, _>>()?;
        let selections = read_v2::selections_of(&Value::Array(expanded))
            .map_err(|e| invalid(&format!("{}; {}", e.message, e.recover)))?;
        return Ok(ReadSpec::Batch(selections));
    }
    let path = |key| {
        opt_nonempty_str("read", &args, key).map_err(|_| {
            invalid(&format!(
                "steps[{step_index}] (read) {key} must not be blank"
            ))
        })
    };
    let source = match (path("path")?, path("target")?) {
        (Some(_), Some(_)) => return Err(invalid("read cannot combine path and target")),
        (Some(path), None) => ReadSource::Path(path),
        (None, Some(target)) => ReadSource::Target(target),
        (None, None) => ReadSource::Inherited,
    };
    let offset = opt_pos_int("read", &args, "offset")?;
    let limit = opt_pos_int("read", &args, "limit")?;
    let tail = opt_pos_int("read", &args, "tail")?;
    let symbol = opt_nonempty_str("read", &args, "symbol")?;
    let window = match (offset, limit, tail, symbol) {
        (None, None, None, None) => ReadWindow::Lines { offset, limit },
        _ if matches!(source, ReadSource::Target(_)) => return Err(invalid("read target already selects a range or symbol; use path with offset/limit, tail or symbol")),
        (None, None, Some(n), None) => ReadWindow::Tail(n),
        (None, None, None, Some(s)) => ReadWindow::Symbol(s.trim().to_owned()),
        (_, _, None, None) => ReadWindow::Lines { offset, limit },
        _ => return Err(invalid("read tail, symbol and offset/limit are mutually exclusive")),
    };
    let sheet = match args.get("sheet") {
        None => None,
        Some(Value::String(name)) if !name.trim().is_empty() => Some(ReadSheet::Name(name.clone())),
        Some(value) => Some(ReadSheet::Index(
            value
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(|| invalid("read sheet must be a name or 1-based index"))?,
        )),
    };
    let encoding = match args.get("encoding") {
        None => None,
        Some(Value::String(name)) if name == "auto" => None,
        Some(value) if value.is_string() => Some(
            serde::Deserialize::deserialize(value)
                .map_err(|_| invalid("read encoding must be auto, utf-8, utf-16le or utf-16be"))?,
        ),
        _ => return Err(invalid("read encoding must be a string")),
    };
    let no_header = match opt_nonempty_str("read", &args, "headerMode")?.as_deref() {
        None | Some("first-row-header") => false,
        Some("no-header") => true,
        _ => {
            return Err(invalid(
                "unknown headerMode; use first-row-header or no-header",
            ))
        }
    };
    let revision = opt_nonempty_str("read", &args, "revision")?;
    let char_offset = args
        .get("charOffset")
        .map(|v| {
            v.as_u64()
                .ok_or_else(|| invalid("read charOffset must be a non-negative integer"))
        })
        .transpose()?;
    let options = ReadOptions {
        window,
        format,
        sheet,
        encoding,
        no_header,
        revision,
        char_offset,
    };
    if format != ReadFormat::Auto {
        options
            .validate_format(format, &options.window)
            .map_err(|e| invalid(&e.message))?;
    }
    Ok(ReadSpec::Single { source, options })
}

fn compile_symbols(op: &str, args: &mut Map<String, Value>) -> Result<QueryStep, V2Error> {
    let invalid = |message: &str| dsl_err(Some(op), message, None);
    if op == "symbols" {
        for (alias, key) in [("dir", "path"), ("query", "name")] {
            if let Some(value) = args.remove(alias) {
                if args.insert(key.into(), value).is_some() {
                    return Err(invalid(&format!("symbols cannot combine {alias} and {key}")));
                }
            }
        }
    }
    // The legacy RPC treats null as omitted; an explicit DSL scope must never disappear.
    if let Some((key, _)) = args.iter().find(|(_, value)| value.is_null()) {
        return Err(invalid(&format!("{op} {key} cannot be null")));
    }
    let field = |key| symbols_v2::string_arg(args, key).map_err(|e| invalid(&e.message));
    let name = field("name")?;
    if op == "symbols" {
        check_allowed_keys(op, args, &["name", "path", "cursor", "view", "mode", "detail"])?;
        let view = field("view")?.unwrap_or("definitions");
        if view == "references" && name.is_some_and(|name| name.contains('#')) {
            return Err(invalid("use refs(\"file#symbol\") for a file-qualified reference"));
        }
        return SymbolSpec::compile(args, view, name, None)
            .map(QueryStep::Symbols)
            .map_err(|e| invalid(&e.message));
    }
    check_allowed_keys(op, args, &["name", "target", "path", "cursor"])?;
    let (name, target_file) = match (name, field("target")?) {
        (Some(name), None) if !name.contains('#') => (name, None),
        (None, Some(target)) => {
            let (file, symbol) = target
                .rsplit_once('#')
                .map(|(file, symbol)| (file.trim(), symbol.trim()))
                .filter(|(file, symbol)| !file.is_empty() && !symbol.is_empty())
                .ok_or_else(|| invalid("refs target must be file#symbol"))?;
            (symbol, Some(file))
        }
        _ => return Err(invalid("refs requires one name or target file#symbol")),
    };
    SymbolSpec::compile(args, "references", Some(name), target_file)
        .map(QueryStep::Refs)
        .map_err(|e| invalid(&e.message))
}

fn static_files(
    op: &str,
    args: &mut Map<String, Value>,
    cap: usize,
) -> Result<Option<Vec<String>>, V2Error> {
    // An explicit empty list must never turn into a workspace walk.
    let Some(value) = args.remove("files") else { return Ok(None) };
    let Value::Array(mut entries) = value else {
        return Err(dsl_err(Some(op), format!("{op} files must be an array"), None));
    };
    if entries.len() > cap {
        return Err(dsl_err(Some(op), format!("{op} files exceeds the {cap}-path cap"), None));
    }
    unwrap_path_objects(&mut entries);
    let mut paths = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            Value::String(path) if !path.trim().is_empty() => paths.push(path),
            _ => return Err(dsl_err(Some(op), format!("{op} files accepts only nonempty paths"), None)),
        }
    }
    Ok(Some(paths))
}

fn scan_limit(
    op: &str,
    args: &Map<String, Value>,
    key: &str,
    default: usize,
    cap: usize,
) -> Result<usize, V2Error> {
    match opt_pos_int(op, args, key)? {
        None => Ok(default),
        Some(n) if n <= cap as u64 => Ok(n as usize),
        _ => Err(dsl_err(Some(op), format!("{op} {key} must be from 1 to {cap}"), None)),
    }
}

fn compile_unit_callers(mut args: Map<String, Value>) -> Result<UnitCallersSpec, V2Error> {
    let op = "unitCallers";
    check_allowed_keys(op, &args, &[
        "target", "path", "symbol", "files", "includeTests", "maxFiles", "maxCalls", "snippet",
    ])?;
    let (path, symbol) = if let Some(target) = opt_nonempty_str(op, &args, "target")? {
        if args.contains_key("path") || args.contains_key("symbol") {
            return Err(dsl_err(Some(op), "unitCallers cannot combine target with path or symbol", None));
        }
        let (path, symbol) = target.split_once('#')
            .map(|(path, symbol)| (path.trim(), symbol.trim()))
            .filter(|(path, symbol)| !path.is_empty() && !symbol.is_empty())
            .ok_or_else(|| dsl_err(Some(op), "unitCallers target must be file#symbol", None))?;
        (path.to_owned(), symbol.to_owned())
    } else {
        (
            req_nonempty_str(op, &args, "path")?.trim().to_owned(),
            req_nonempty_str(op, &args, "symbol")?.trim().to_owned(),
        )
    };
    Ok(UnitCallersSpec {
        path,
        symbol,
        files: static_files(op, &mut args, MAX_CALLER_FILES)?,
        include_tests: opt_bool(op, &args, "includeTests")?.unwrap_or(true),
        max_files: scan_limit(op, &args, "maxFiles", 200, MAX_CALLER_FILES)?,
        max_calls: scan_limit(op, &args, "maxCalls", 500, CALLER_RESULT_CAP)?,
        snippet: snippet_context(args.get("snippet")).map_err(|e| dsl_err(Some(op), e.message, None))?,
    })
}

fn compile_slice(mut args: Map<String, Value>) -> Result<SliceSpec, V2Error> {
    let op = "slice";
    let invalid = |message: &str| dsl_err(Some(op), message, None);
    check_allowed_keys(op, &args, &[
        "target", "entry", "line", "offset", "col", "files", "prop", "maxFiles", "budget",
    ])?;
    let raw = match (opt_nonempty_str(op, &args, "entry")?, opt_nonempty_str(op, &args, "target")?) {
        (Some(entry), None) | (None, Some(entry)) => entry,
        _ => return Err(invalid("slice requires exactly one entry or target")),
    };
    let mut entry = raw.trim();
    let mut line = opt_pos_int(op, &args, "line")?;
    if let Some((path, suffix)) = entry.rsplit_once(':') {
        if !suffix.is_empty() && suffix.bytes().all(|c| c.is_ascii_digit()) {
            if line.is_some() || args.contains_key("offset") {
                return Err(invalid("slice file:line cannot be combined with line or offset"));
            }
            entry = path.trim();
            if entry.is_empty() {
                return Err(invalid("slice entry path is empty"));
            }
            line = Some(suffix.parse::<u64>().ok().filter(|&n| n > 0)
                .ok_or_else(|| invalid("slice line must be a positive integer"))?);
        }
    }
    let index = |n: u64| usize::try_from(n).map_err(|_| invalid("slice position is too large"));
    let col = opt_pos_int(op, &args, "col")?.map(index).transpose()?;
    let position = match (line, col, args.get("offset")) {
        (Some(line), col, None) => SlicePosition::Line { line: index(line)?, col },
        (None, None, Some(value)) => {
            let offset = value.as_u64()
                .ok_or_else(|| invalid("slice offset must be a non-negative integer"))?;
            SlicePosition::Offset(index(offset)?)
        }
        (_, _, Some(_)) => return Err(invalid("slice offset cannot be combined with line or col")),
        _ => return Err(invalid("slice requires line or offset")),
    };
    Ok(SliceSpec {
        entry: entry.to_owned(),
        position,
        prop: opt_nonempty_str(op, &args, "prop")?.map(|s| s.trim().to_owned()),
        files: static_files(op, &mut args, MAX_SLICE_FILES)?,
        max_files: scan_limit(op, &args, "maxFiles", 128, MAX_SLICE_FILES)?,
        budget: scan_limit(op, &args, "budget", 200, 2_000)?,
    })
}

fn batch_number(digits: &str) -> Option<u64> {
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|&id| id > 0)
}

fn node_address(raw: &str) -> Option<(u64, usize)> {
    let (batch, node) = raw.strip_prefix('b')?.split_once(":n")?;
    if !node.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((batch_number(batch)?, node.parse().ok()?))
}

fn ledger_view(op: &str, args: &Map<String, Value>) -> Result<LedgerView, V2Error> {
    match args.get("view").map_or(Some("lines"), Value::as_str) {
        Some("lines") => Ok(LedgerView::Lines),
        Some("symbols") => Ok(LedgerView::Symbols),
        Some("both") => Ok(LedgerView::Both),
        _ => Err(dsl_err(Some(op), "view must be lines, symbols or both", None)),
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum HistoryInput {
    Dsl,
    Rpc,
}

pub(crate) fn compile_history(
    args: &Map<String, Value>,
    input: HistoryInput,
) -> Result<HistorySpec, V2Error> {
    const LIST_KEYS: &[&str] = &[
        "content", "since", "until", "todoId", "projectId", "pathContains", "keyword",
        "actor", "kind", "limit", "teamId", "teamTaskId", "agentName", "parentAgentName",
    ];
    let op = "history";
    let strict = input == HistoryInput::Dsl;
    if strict {
        for key in args.keys() {
            if !matches!(key.as_str(), "batch" | "node") && !LIST_KEYS.contains(&key.as_str()) {
                return Err(dsl_err(Some(op), format!("unknown argument {key:?} for {op}"), None));
            }
        }
    }
    let node = args.get("node").map(|v| {
        v.as_str().and_then(node_address)
            .ok_or_else(|| dsl_err(Some(op), "invalid node; use b1:n0 for the first file of batch 1", None))
    }).transpose()?;
    if let Some(batch) = opt_pos_int(op, args, "batch")? {
        if let Some(key) = LIST_KEYS.iter().find(|&&key| args.contains_key(key)) {
            return Err(dsl_err(Some(op), format!("batch is exclusive with listing parameter {key}"), None));
        }
        if node.is_some_and(|(id, _)| id != batch) {
            return Err(dsl_err(Some(op), "node belongs to another batch", None));
        }
        return Ok(HistorySpec::Batch(LedgerDiff {
            batch,
            node: node.map(|(_, index)| index),
            view: ledger_view(op, args)?,
        }));
    }
    if args.contains_key("view") {
        return Err(dsl_err(Some(op), "history view requires batch", None));
    }
    // The direct history RPC historically ignores mistyped optional filters
    // and clamps the row count. The DSL never silently drops a selector.
    let number = |key: &str| {
        let value = args.get(key).and_then(Value::as_u64);
        if strict && value.is_none() && args.contains_key(key) {
            return Err(dsl_err(Some(op), format!("history {key} must be a non-negative integer"), None));
        }
        Ok(value)
    };
    let since = number("since")?.unwrap_or(0);
    let until = number("until")?.unwrap_or(u64::MAX);
    if since > until {
        return Err(dsl_err(Some(op), "since exceeds until", None));
    }
    if args.contains_key("projectId") && !args.contains_key("todoId") {
        return Err(dsl_err(Some(op), "history projectId requires todoId", None));
    }
    let todo_id = if strict { opt_pos_int(op, args, "todoId")? } else { number("todoId")? };
    let text = |key: &str| {
        let value = args.get(key).and_then(Value::as_str);
        if strict && args.contains_key(key) && value.is_none_or(|s| s.trim().is_empty()) {
            return Err(dsl_err(Some(op), format!("history {key} must be a nonempty string"), None));
        }
        Ok(value)
    };
    let filter = |key: &str| -> Result<_, V2Error> {
        Ok(text(key)?.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned))
    };
    let project = text("projectId")?.map(str::to_owned);
    // Content is literal, including leading, trailing and whitespace-only needles.
    let content = args.get("content").and_then(Value::as_str);
    if (strict && args.contains_key("content") && content.is_none())
        || content.is_some_and(|s| s.is_empty() || s.len() > 2048)
    {
        return Err(dsl_err(Some(op), "history content must be a literal substring of 1-2048 bytes", None));
    }
    let limit = if strict {
        scan_limit(op, args, "limit", 20, 100)?
    } else {
        number("limit")?.unwrap_or(20).clamp(1, 100) as usize
    };
    Ok(HistorySpec::List(Box::new(HistoryList {
        node, since, until, limit,
        todo: todo_id.map(|id| (id, project)),
        content: content.map(str::to_owned),
        path_contains: filter("pathContains")?,
        keyword: filter("keyword")?,
        actor: filter("actor")?,
        kind: text("kind")?.map(str::to_owned),
        team_id: filter("teamId")?,
        team_task_id: filter("teamTaskId")?,
        agent_name: filter("agentName")?,
        parent_agent_name: filter("parentAgentName")?,
    })))
}

fn dot_git_segment(segment: &str) -> bool {
    let name = segment
        .split(':')
        .next()
        .unwrap_or(segment)
        .trim_end_matches(['.', ' '])
        .to_ascii_lowercase();
    name == ".git"
        || name.strip_prefix("git~").is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}

/// Both the selector and host snapshot use workspace-relative, forward-slash file names.
pub(crate) fn valid_git_path(path: &str) -> bool {
    !path.contains('\0') && path.as_bytes().get(1) != Some(&b':')
        && path.split('/').all(|part| !matches!(part, "" | "." | "..") && !dot_git_segment(part))
}

fn git_paths(value: &Value) -> Result<Vec<String>, V2Error> {
    let mut paths = string_or_array("diff", "paths", value, 1, MAX_DIFF_PATHS)?;
    for path in &mut paths {
        let raw = path.replace('\\', "/");
        let normalized = raw.split('/').filter(|p| !matches!(*p, "" | "."))
            .collect::<Vec<_>>().join("/");
        if raw.starts_with('/') || raw.ends_with('/') || !valid_git_path(&normalized) {
            return Err(dsl_err(Some("diff"),
                "q.diff paths must name files inside the active workspace and outside .git", None));
        }
        *path = normalized;
    }
    // Bound the raw input first. Preserve the first occurrence for maxFiles and patch order.
    if paths.len() > 1 {
        let mut seen = HashSet::new();
        paths.retain(|path| seen.insert(path.clone()));
    }
    Ok(paths)
}

fn git_globs(value: &Value) -> Result<GitGlobs, V2Error> {
    let patterns = query_globs("diff", Some(value))?;
    // Bound the original host representation before normalizing spaces around commas.
    let units = match value {
        Value::String(raw) => raw.encode_utf16().count(),
        Value::Array(raw) => raw.iter().filter_map(Value::as_str)
            .map(|s| s.trim().encode_utf16().count()).sum::<usize>() + raw.len().saturating_sub(1),
        _ => unreachable!("query_globs validated the selector"),
    };
    if units > 2048 {
        return Err(dsl_err(Some("diff"), "q.diff glob exceeds 2048 characters", None));
    }
    let matchers = crate::search_v2::glob_filters(&patterns)
        .map_err(|error| dsl_err(Some("diff"), error.message, None))?;
    Ok(GitGlobs { csv: patterns.join(","), matchers })
}

fn compile_diff(args: &Map<String, Value>) -> Result<DiffSpec, V2Error> {
    let op = "diff";
    let target = req_nonempty_str(op, args, "target")?;
    let target = match target.trim() {
        "head" => GitTarget::Head,
        "staged" => GitTarget::Staged,
        "worktree" => GitTarget::Worktree,
        address => {
            let (batch, node) = if let Some((id, index)) = node_address(address) {
                (id, Some(index))
            } else {
                let digits = address.strip_prefix('b').unwrap_or(address);
                let id = batch_number(digits)
                    .ok_or_else(|| dsl_err(Some(op), "invalid q.diff target", None))?;
                (id, None)
            };
            check_allowed_keys(op, args, &["target", "view"])?;
            return Ok(DiffSpec::Ledger(LedgerDiff { batch, node, view: ledger_view(op, args)? }));
        }
    };
    check_allowed_keys(op, args, &["target", "paths", "glob", "maxFiles", "includePatch"])?;
    let scope = match (args.get("paths"), args.get("glob")) {
        (Some(_), Some(_)) => return Err(dsl_err(Some(op), "q.diff paths cannot be combined with glob", None)),
        (Some(paths), None) => GitScope::Paths(git_paths(paths)?),
        (None, Some(glob)) => GitScope::Glob(git_globs(glob)?),
        (None, None) => GitScope::All,
    };
    let include_patch = opt_bool(op, args, "includePatch")?;
    if include_patch == Some(true) && !matches!(scope, GitScope::Paths(_)) {
        return Err(dsl_err(Some(op), "q.diff includePatch requires paths", None));
    }
    let max_files = opt_pos_int(op, args, "maxFiles")?;
    if max_files.is_some_and(|n| n > 200) {
        return Err(dsl_err(Some(op), "q.diff maxFiles must be from 1 to 200", None));
    }
    Ok(DiffSpec::Git(GitDiffSpec {
        target, scope, include_patch, max_files: max_files.map(|n| n as usize),
    }))
}

fn compile_source_step(
    op: &str,
    step_index: usize,
    mut args: Map<String, Value>,
    positional: Option<(Value, usize)>,
) -> Result<QueryStep, V2Error> {
    match op {
        "bashOutput" => {
            if let Some((val, pos)) = positional {
                assign_unique(&mut args, "outputRef", val, step_index, op, pos)?;
            }
            check_allowed_keys(op, &args, &["outputRef", "stream", "offset", "limit"])?;
            let output_ref = req_nonempty_str(op, &args, "outputRef")?;
            let stream = match opt_nonempty_str(op, &args, "stream")?.as_deref() {
                None | Some("stdout") => BashStream::Stdout,
                Some("stderr") => BashStream::Stderr,
                _ => return Err(dsl_err(Some(op), "bashOutput stream must be stdout or stderr", None)),
            };
            let offset = match args.get("offset") {
                None => 0,
                Some(value) => value.as_u64().filter(|&n| n <= MAX_JS_SAFE_INTEGER).ok_or_else(|| {
                    dsl_err(Some(op), "bashOutput offset must be a non-negative safe integer", None)
                })?,
            };
            let limit = opt_pos_int(op, &args, "limit")?.unwrap_or(DEFAULT_OUTPUT_SLICE_BYTES);
            if limit > MAX_OUTPUT_SLICE_BYTES {
                return Err(dsl_err(
                    Some(op),
                    format!("bashOutput limit must be an integer from 1 to {MAX_OUTPUT_SLICE_BYTES}"),
                    None,
                ));
            }
            Ok(QueryStep::BashOutput(BashOutput { output_ref, stream, offset, limit }))
        }
        "files" => {
            if let Some((val, pos)) = positional {
                assign_unique(&mut args, "glob", val, step_index, op, pos)?;
            }
            check_allowed_keys(op, &args, &["glob", "limit", "cursor", "rel", "path", "dir"])?;
            let dir = match (args.get("dir"), args.get("path"), args.get("rel")) {
                (Some(_), Some(_), _) | (Some(_), _, Some(_)) | (_, Some(_), Some(_)) => {
                    return Err(dsl_err(
                        Some(op),
                        "files accepts only one of dir, path, or rel",
                        None,
                    ));
                }
                (Some(v), None, None) | (None, Some(v), None) | (None, None, Some(v)) => {
                    let s = v
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| dsl_err(Some(op), "files dir/path must be a nonempty string", None))?;
                    Some(s.to_string())
                }
                (None, None, None) => None,
            };
            let globs = query_globs(op, args.get("glob"))?;
            let limit = bounded_int(op, &args, "limit", 1, crate::search_v2::LIMIT_MAX)?;
            let cursor = opt_nonempty_str(op, &args, "cursor")?;
            Ok(QueryStep::Files {
                globs,
                dir,
                limit,
                cursor,
            })
        }
        "search" => {
            if let Some((value, pos)) = positional {
                let key = if value.is_array() { "patterns" } else { "pattern" };
                assign_unique(&mut args, key, value, step_index, op, pos)?;
            }
            compile_search(args).map(QueryStep::Search)
        }
        "read" => {
            if let Some((value, pos)) = positional {
                let value = match value {
                    Value::Array(mut list) if list.len() == 1 && list[0].is_string() => list.remove(0),
                    other => other,
                };
                let key = match value {
                    Value::Array(_) => "files",
                    Value::String(_) if ["offset", "limit", "tail", "symbol"].iter().any(|k| args.contains_key(*k)) => "path",
                    Value::String(_) => "target",
                    _ => return Err(dsl_err(Some(op), "read expects a path/target string or files array", Some(pos))),
                };
                assign_unique(&mut args, key, value, step_index, op, pos)?;
            }
            compile_read(args, step_index).map(QueryStep::Read)
        }
        "outline" => {
            check_allowed_keys(op, &args, &["path", "files", "cursor", "detail"])?;
            let targets = parse_batch_target(op, positional, &mut args, "path", MAX_BATCH_TARGETS)?;
            let cursor = opt_nonempty_str(op, &args, "cursor")?.map(|s| s.trim().to_owned());
            let detail = OutlineDetail::parse(opt_nonempty_str(op, &args, "detail")?.as_deref())
                .map_err(|e| dsl_err(Some(op), e.message, None))?;
            if cursor.is_some() && !matches!(targets, BatchTarget::Single(_)) {
                return Err(dsl_err(
                    Some(op),
                    "outline cursor requires a single explicit file path",
                    None,
                ));
            }
            Ok(QueryStep::Outline {
                targets,
                cursor,
                detail,
            })
        }
        "diagnostics" => {
            check_allowed_keys(op, &args, &["path", "files"])?;
            let targets = parse_batch_target(op, positional, &mut args, "path", crate::diagnostics::MAX_PATHS)?;
            Ok(QueryStep::Diagnostics { targets })
        }
        "stat" => {
            check_allowed_keys(op, &args, &["path", "files"])?;
            let targets = parse_batch_target(op, positional, &mut args, "path", MAX_BATCH_TARGETS)?;
            Ok(QueryStep::Stat { targets })
        }
        "unit" => {
            check_allowed_keys(op, &args, &["target", "path", "files", "symbol", "deep", "snippet"])?;
            let targets = parse_batch_target(op, positional, &mut args, "target", MAX_BATCH_TARGETS)?;
            let symbol = opt_nonempty_str(op, &args, "symbol")?.map(|s| s.trim().to_owned());
            if let Some(paths) = targets.paths() {
                for target in paths {
                    if let Some((file, name)) = target.split_once('#') {
                        if symbol.is_some() || file.trim().is_empty() || name.trim().is_empty() {
                            return Err(dsl_err(Some(op), "unit requires file#symbol or file with symbol, not both", None));
                        }
                    }
                }
            }
            let deep = opt_bool(op, &args, "deep")?.unwrap_or(false);
            let snippet = snippet_context(args.get("snippet")).map_err(|e| dsl_err(Some(op), e.message, None))?;
            Ok(QueryStep::Unit {
                targets,
                symbol,
                deep,
                snippet,
            })
        }
        "symbols" | "refs" => {
            if let Some((val, pos)) = positional {
                let key = if op == "refs" && val.as_str().is_some_and(|s| s.contains('#')) {
                    "target"
                } else {
                    "name"
                };
                assign_unique(&mut args, key, val, step_index, op, pos)?;
            }
            compile_symbols(op, &mut args)
        }
        "graph" => {
            if let Some((val, pos)) = positional {
                let key = graph_positional_key(&val)?;
                assign_unique(&mut args, key, val, step_index, op, pos)?;
            }
            check_allowed_keys(op, &args, &["glob", "files", "dir", "includeBridges"])?;
            Ok(QueryStep::Graph {
                scope: graph_scope(op, &mut args)?,
                globs: query_globs(op, args.get("glob"))?,
                include_bridges: opt_bool(op, &args, "includeBridges")?.unwrap_or(true),
            })
        }
        "bridges" => {
            if let Some((val, pos)) = positional {
                assign_unique(&mut args, "kind", val, step_index, op, pos)?;
            }
            check_allowed_keys(op, &args, &["kind", "key", "files", "view", "dir"])?;
            let kind = match opt_nonempty_str(op, &args, "kind")?.as_deref().map(str::trim) {
                None => None,
                Some("ipc") => Some(BridgeKind::Ipc),
                Some("ffi") => Some(BridgeKind::Ffi),
                Some("preload") => Some(BridgeKind::Preload),
                Some("global") => Some(BridgeKind::Global),
                _ => return Err(dsl_err(Some(op), "unknown bridge kind: choose ipc, preload, global or ffi", None)),
            };
            let issues = match opt_nonempty_str(op, &args, "view")?.as_deref().map(str::trim) {
                None | Some("pairs") => false,
                Some("issues") => true,
                _ => return Err(dsl_err(Some(op), "unknown bridges view: choose pairs or issues", None)),
            };
            Ok(QueryStep::Bridges {
                scope: graph_scope(op, &mut args)?,
                kind,
                key: opt_nonempty_str(op, &args, "key")?.map(|s| s.trim().to_owned()),
                issues,
            })
        }
        "unitCallers" => {
            if let Some((val, pos)) = positional {
                assign_unique(&mut args, "target", val, step_index, op, pos)?;
            }
            compile_unit_callers(args).map(QueryStep::UnitCallers)
        }
        "slice" => {
            if let Some((val, pos)) = positional {
                assign_unique(&mut args, "entry", val, step_index, op, pos)?;
            }
            compile_slice(args).map(QueryStep::Slice)
        }
        "history" => {
            if let Some((val, pos)) = positional {
                assign_unique(&mut args, "batch", val, step_index, op, pos)?;
            }
            compile_history(&args, HistoryInput::Dsl).map(QueryStep::History)
        }
        "diff" => {
            if let Some((val, pos)) = positional {
                assign_unique(&mut args, "target", val, step_index, op, pos)?;
            }
            compile_diff(&args).map(QueryStep::Diff)
        }
        _ => Err(dsl_err(
            None,
            format!("unsupported source operation {op:?}"),
            None,
        )),
    }
}

fn validate_query_pipeline(steps: &[QueryStep]) -> Result<(), V2Error> {
    if steps.is_empty() || steps.len() > MAX_STEPS {
        return Err(dsl_err(
            None,
            format!("query requires 1-{MAX_STEPS} pipeline steps"),
            None,
        ));
    }
    if steps.len() > 1 && steps.iter().any(|step| matches!(step, QueryStep::BashOutput(_))) {
        return Err(dsl_err(
            Some("bashOutput"),
            "bashOutput is a standalone read step and cannot be piped with other operations",
            None,
        ));
    }
    if steps[0].is_transform() {
        return Err(dsl_err(
            Some(steps[0].op_name()),
            format!("steps[0] ({}) must follow a source primitive", steps[0].op_name()),
            None,
        ));
    }
    for (index, step) in steps.iter().enumerate() {
        if index == 0 || step.is_transform() {
            continue;
        }
        if step.is_traversal() {
            if index == 1 && matches!(steps[0], QueryStep::Graph { .. }) {
                if let QueryStep::Traversal { scope: GraphScope::Files(_), .. } = step {
                    return Err(dsl_err(
                        Some(step.op_name()),
                        "piped graph traversal cannot pass files=; pass files to graph() instead",
                        None,
                    ));
                }
                continue;
            }
            return Err(dsl_err(
                Some(step.op_name()),
                format!("steps[{index}] ({}) can only follow graph() or start the query", step.op_name()),
                None,
            ));
        }
        if step.is_inherited_fanout() {
            continue;
        }
        let op = step.op_name();
        return Err(dsl_err(
            Some(op),
            format!("steps[{index}] {op} would discard the previous scope. Only read(), outline(), unit() and stat() inherit paths."),
            None,
        ));
    }
    Ok(())
}

fn rewrite_err(message: impl Into<String>) -> V2Error {
    dsl_err(Some("rewrite"), message, None)
}

fn node_selector(raw: &str, source: NodeSource) -> Result<NodeSelector, V2Error> {
    let invalid = || {
        rewrite_err(format!(
        "invalid rewrite node {raw:?}: use param:N, call:N, arg:N:M, write:N, return:N on unit or arg:M on unitCallers (indexes 0-{})",
        UNIT_FACT_CAP - 1
    ))
    };
    let index = |s: &str| {
        s.parse::<usize>()
            .ok()
            .filter(|n| *n < UNIT_FACT_CAP && s.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(invalid)
    };
    let parts: Vec<_> = raw.splitn(4, ':').collect();
    match (source, parts.as_slice()) {
        (NodeSource::Callers, ["arg", n]) => Ok(NodeSelector::CallerArg(index(n)?)),
        (NodeSource::Unit { .. }, ["param", n]) => Ok(NodeSelector::Param(index(n)?)),
        (NodeSource::Unit { .. }, ["call", n]) => Ok(NodeSelector::Call {
            index: index(n)?,
            arg: None,
        }),
        (NodeSource::Unit { .. }, ["arg", n, m]) => Ok(NodeSelector::Call {
            index: index(n)?,
            arg: Some(index(m)?),
        }),
        (NodeSource::Unit { .. }, ["write", n]) => Ok(NodeSelector::Write(index(n)?)),
        (NodeSource::Unit { .. }, ["return", n]) => Ok(NodeSelector::Return(index(n)?)),
        _ => Err(invalid()),
    }
}

fn compile_node_edit(
    value: Value,
    source: NodeSource,
    common: Option<NodeSelector>,
) -> Result<NodeEdit, V2Error> {
    let Value::Object(mut fields) = value else {
        return Err(rewrite_err("each rewrite node step must be an object"));
    };
    let selector = match (common, fields.remove("node")) {
        (Some(_), Some(_)) => {
            return Err(rewrite_err(
                "duplicate node selector: choose a common node or per-step nodes",
            ))
        }
        (None, Some(Value::String(s))) => node_selector(&s, source)?,
        (None, Some(_)) => return Err(rewrite_err("rewrite node must be a string")),
        (selector, None) => selector.unwrap_or(NodeSelector::Row),
    };
    if fields.len() != 1 {
        return Err(rewrite_err("rewrite step must choose one node operation"));
    }
    let (op, value) = fields.into_iter().next().unwrap();
    let change = match (op.as_str(), value) {
        ("replace", Value::String(s)) => NodeChange::Replace(s),
        ("wrap", Value::Array(pair)) => {
            let [Value::String(prefix), Value::String(suffix)] = pair.as_slice() else {
                return Err(rewrite_err("wrap must be [prefix,suffix] with two strings"));
            };
            NodeChange::Wrap(prefix.clone(), suffix.clone())
        }
        ("insertBefore", Value::String(s)) if !s.is_empty() => NodeChange::InsertBefore(s),
        ("insertAfter", Value::String(s)) if !s.is_empty() => NodeChange::InsertAfter(s),
        ("appendArg", Value::String(s)) if !s.trim().is_empty() => NodeChange::AppendArg(s),
        ("appendParam", Value::String(s)) if !s.trim().is_empty() => NodeChange::AppendParam(s),
        _ => return Err(rewrite_err(format!("unsupported or invalid rewrite node operation {op:?}: use replace, wrap, insertBefore, insertAfter, appendArg or appendParam"))),
    };
    // A selected expression can itself be a call or function. Check its real kind in the AST.
    if selector == NodeSelector::Row {
        match (source, &change) {
            (NodeSource::Unit { .. }, NodeChange::AppendArg(_)) => {
                return Err(rewrite_err("appendArg requires a call row or call:N"))
            }
            (NodeSource::Callers, NodeChange::AppendParam(_)) => {
                return Err(rewrite_err("appendParam requires a definition row"))
            }
            _ => {}
        }
    }
    Ok(NodeEdit { selector, change })
}

fn compile_file_edit(value: Value) -> Result<EditStep, V2Error> {
    let Value::Object(mut fields) = value else {
        return Err(rewrite_err("rewrite file step must be one edit object"));
    };
    if fields.contains_key("target") || fields.contains_key("replace") {
        check_allowed_keys("rewrite", &fields, &["target", "replace", "symbol", "nearLine"])?;
        for (alias, key) in [("target", "find"), ("replace", "replaceWith")] {
            let value = fields
                .remove(alias)
                .ok_or_else(|| rewrite_err("rewrite requires both target and replace"))?;
            fields.insert(key.into(), value);
        }
    }
    // The legacy edit RPC treats wrong types as absent. Reject them here before
    // inferring intent (in particular, a malformed text must never infer delete).
    for (key, value) in &fields {
        let valid = match key.as_str() {
            "op" | "symbol" | "beforeSymbol" | "afterSymbol" => {
                value.as_str().is_some_and(|s| !s.trim().is_empty())
            }
            "find" => value.as_str().is_some_and(|s| !s.trim().is_empty()),
            "expect" => value.as_str().is_some_and(|s| !s.is_empty()),
            "replaceWith" | "text" => value.is_string(),
            "inline" | "append" => value.is_boolean(),
            "start" | "end" | "nearLine" => {
                value.as_u64().is_some_and(|n| (1..=u32::MAX as u64).contains(&n))
            }
            "after" => value.as_u64().is_some_and(|n| n <= u32::MAX as u64),
            "drift" => value.as_u64().is_some_and(|n| n <= 200) && fields.contains_key("expect"),
            _ => false,
        };
        if !valid {
            return Err(rewrite_err(format!(
                "unsupported or invalid rewrite file step field {key:?}"
            )));
        }
    }
    let value = Value::Object(fields);
    let fields = value.as_object().unwrap();
    let step = EditStep::from_value(&value).unwrap();
    let operation = infer_op(&step);
    let allowed: &[&str] = match operation {
        None if step.anchor.is_some() => {
            if fields.contains_key("beforeSymbol") && fields.contains_key("afterSymbol")
                || step.text.as_deref().is_none_or(str::is_empty) {
                return Err(rewrite_err("choose one symbol anchor and nonempty text"));
            }
            &["beforeSymbol", "afterSymbol", "text", "nearLine"]
        }
        Some("target") if step.find.is_some() && step.replace_with.is_some() => {
            if step.inline && step.symbol.is_some() {
                return Err(rewrite_err("symbol-scoped edits require block matching"));
            }
            &["op", "find", "replaceWith", "symbol", "nearLine", "inline"]
        }
        Some("file") if step.text.is_some() => &["op", "text"],
        Some("insert") if step.text.is_some() && step.append => &["op", "append", "text"],
        Some("insert") if step.text.is_some() && step.after.is_some() => &["op", "after", "text", "expect", "drift"],
        Some("replace" | "delete") if step.start.is_some() => {
            if step.end.zip(step.start).is_some_and(|(end, start)| end < start) {
                return Err(rewrite_err("end must not precede start"));
            }
            match (operation, step.text.is_some()) {
                (Some("replace"), true) | (Some("delete"), false) => &["op", "start", "end", "text", "expect", "drift"],
                _ => return Err(rewrite_err("line replace requires text; delete must omit text")),
            }
        }
        _ => return Err(rewrite_err("invalid file step: use target/replace, find/replaceWith, line coordinates, a symbol anchor or op=file with text")),
    };
    check_allowed_keys("rewrite", fields, allowed)?;
    Ok(step)
}

fn compile_ops_cmd(op: &str, mut args: Map<String, Value>) -> Result<OpsCmd, V2Error> {
    let parse_receipt = |args: &Map<String, Value>| -> Result<Option<String>, V2Error> {
        match args.get("receipt") {
            None => Ok(None),
            Some(Value::String(s)) if s == "summary" => Ok(None),
            Some(Value::String(s)) if s == "diff" => Ok(Some("diff".to_string())),
            _ => Err(dsl_err(
                Some(op),
                format!("{op} receipt must be \"summary\" or \"diff\""),
                None,
            )),
        }
    };

    match op {
        "resolve" => Ok(OpsCmd::Resolve {
            ticket: req_nonempty_str(op, &args, "ticket")?,
            choice: req_nonempty_str(op, &args, "choice")?,
            team_task_id: opt_nonempty_str(op, &args, "teamTaskId")?,
            receipt: parse_receipt(&args)?,
        }),
        "commit" => Ok(OpsCmd::Commit {
            capsule_id: req_nonempty_str(op, &args, "capsuleId")?,
            reason: req_nonempty_str(op, &args, "reason")?,
            team_task_id: opt_nonempty_str(op, &args, "teamTaskId")?,
            receipt: parse_receipt(&args)?,
        }),
        "move" => Ok(OpsCmd::Move {
            path: req_nonempty_str(op, &args, "path")?,
            destination: req_nonempty_str(op, &args, "destination")?,
            revision: req_nonempty_str(op, &args, "revision")?,
            reason: req_nonempty_str(op, &args, "reason")?,
            team_task_id: opt_nonempty_str(op, &args, "teamTaskId")?,
        }),
        "copy" => Ok(OpsCmd::Copy {
            path: req_nonempty_str(op, &args, "path")?,
            destination: req_nonempty_str(op, &args, "destination")?,
            revision: req_nonempty_str(op, &args, "revision")?,
            reason: req_nonempty_str(op, &args, "reason")?,
            team_task_id: opt_nonempty_str(op, &args, "teamTaskId")?,
        }),
        "remove" => Ok(OpsCmd::Remove {
            path: req_nonempty_str(op, &args, "path")?,
            revision: req_nonempty_str(op, &args, "revision")?,
            reason: req_nonempty_str(op, &args, "reason")?,
            team_task_id: opt_nonempty_str(op, &args, "teamTaskId")?,
        }),
        "replace" => {
            let path = req_nonempty_str(op, &args, "path")?;
            let pattern = req_nonempty_str(op, &args, "pattern")?;
            let replacement = args
                .get("replacement")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    dsl_err(
                        Some(op),
                        "replace replacement must be a string (it may be empty)",
                        None,
                    )
                })?
                .to_string();
            let glob = match args.get("glob") {
                None => None,
                Some(v) => Some(string_or_array(op, "glob", v, 1, 64)?),
            };
            if pattern == replacement {
                return Err(dsl_err(Some(op), "pattern and replacement must differ", None));
            }
            let max_replacements = bounded_int(
                op,
                &args,
                "maxReplacements",
                1,
                crate::replace_v2::MAX_REPLACEMENTS,
            )?;
            let max_files = bounded_int(op, &args, "maxFiles", 1, crate::replace_v2::MAX_FILES_CAP as u64)?;
            let reason = opt_nonempty_str(op, &args, "reason")?;
            let dry_run = opt_bool(op, &args, "dryRun")?.unwrap_or(false);
            let team_task_id = opt_nonempty_str(op, &args, "teamTaskId")?;
            let receipt = parse_receipt(&args)?;
            let allow_syntax_errors = opt_bool(op, &args, "allowSyntaxErrors")?.unwrap_or(false);
            Ok(OpsCmd::Replace {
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
            })
        }
        "rollback" => {
            let target = RollbackTarget::parse(&req_nonempty_str(op, &args, "target")?)?;
            let reason = req_nonempty_str(op, &args, "reason")?;
            if args.contains_key("mode") && args.contains_key("rollbackMode") {
                return Err(dsl_err(
                    Some(op),
                    "rollback accepts mode or rollbackMode, not both",
                    None,
                ));
            }
            let mode_str =
                opt_nonempty_str(op, &args, "mode")?.or(opt_nonempty_str(op, &args, "rollbackMode")?);
            let mode = match mode_str.as_deref().unwrap_or("preview") {
                "preview" => RollbackMode::Preview,
                "apply" => RollbackMode::Apply,
                _ => {
                    return Err(dsl_err(
                        Some(op),
                        "rollback mode must be \"preview\" or \"apply\"",
                        None,
                    ))
                }
            };
            let plan_revision = opt_nonempty_str(op, &args, "planRevision")?;
            if mode == RollbackMode::Preview && plan_revision.is_some() {
                return Err(dsl_err(
                    Some(op),
                    "omit planRevision when previewing a rollback",
                    None,
                ));
            }
            if mode == RollbackMode::Apply && plan_revision.is_none() {
                return Err(dsl_err(
                    Some(op),
                    "rollback apply requires planRevision from a matching preview",
                    None,
                ));
            }
            let path = opt_nonempty_str(op, &args, "path")?;
            let team_task_id = opt_nonempty_str(op, &args, "teamTaskId")?;
            Ok(OpsCmd::Rollback {
                target,
                reason,
                mode,
                plan_revision,
                path,
                team_task_id,
            })
        }
        "recover" => Ok(OpsCmd::Recover),
        "rewrite" => {
            let from_raw = opt_nonempty_str(op, &args, "from")?;
            let path = opt_nonempty_str(op, &args, "path")?;
            if from_raw.is_some() && path.is_some() {
                return Err(dsl_err(
                    Some(op),
                    "rewrite accepts either from='...' (node query) or a file path, not both",
                    None,
                ));
            }
            let from = from_raw.as_deref().map(parse_query).transpose()?;
            if matches!(from.as_deref(), Some([QueryStep::BashOutput(_)])) {
                return Err(dsl_err(Some(op), "bashOutput cannot be a rewrite source", None));
            }
            let revision = opt_nonempty_str(op, &args, "revision")?;
            let node = opt_nonempty_str(op, &args, "node")?;
            if from.is_some() && revision.is_some() {
                return Err(dsl_err(
                    Some(op),
                    "rewrite with from='...' uses source revisions from the query; omit revision",
                    None,
                ));
            }
            if path.is_some() && node.is_some() {
                return Err(dsl_err(
                    Some(op),
                    "rewrite node selector requires from='unit(...)' or from='unitCallers(...)'",
                    None,
                ));
            }
            const FLAT_KEYS: &[&str] = &[
                "target",
                "replace",
                "symbol",
                "nearLine",
                "wrap",
                "insertBefore",
                "insertAfter",
                "appendArg",
                "appendParam",
            ];
            let explicit_step = args.remove("step");
            let mut flat = Map::new();
            for key in FLAT_KEYS {
                if let Some(val) = args.remove(*key) {
                    flat.insert((*key).to_string(), val);
                }
            }
            let step = match (explicit_step, flat.is_empty()) {
                (Some(_), false) => {
                    return Err(dsl_err(
                        Some(op),
                        "rewrite cannot mix step={...} with flat step arguments",
                        None,
                    ))
                }
                (Some(val), true) => val,
                (None, false) => Value::Object(flat),
                (None, true) => {
                    return Err(dsl_err(
                        Some(op),
                        "rewrite requires a step (e.g. target/replace, replace, appendArg, insertBefore, insertAfter, wrap, or step={...})",
                        None,
                    ))
                }
            };
            let step = if let Some(from) = from {
                let source = node_source(&from)
                    .ok_or_else(|| rewrite_err("rewrite(from=...) requires unit or unitCallers rows"))?;
                let common = node.as_deref().map(|s| node_selector(s, source)).transpose()?;
                let items = match step {
                    Value::Array(items) => items,
                    single => vec![single],
                };
                if !(1..=crate::edit_tool::MAX_STEPS).contains(&items.len()) {
                    return Err(rewrite_err("rewrite requires 1-100 node steps"));
                }
                let edits = items
                    .into_iter()
                    .map(|item| compile_node_edit(item, source, common))
                    .collect::<Result<_, _>>()?;
                RewriteStep::Nodes { from, edits }
            } else {
                let path = path.ok_or_else(|| rewrite_err("rewrite requires either from or a file path"))?;
                RewriteStep::File {
                    path,
                    revision,
                    edit: Box::new(compile_file_edit(step)?),
                }
            };
            let reason = opt_nonempty_str(op, &args, "reason")?;
            let team_task_id = opt_nonempty_str(op, &args, "teamTaskId")?;
            let receipt = parse_receipt(&args)?;
            Ok(OpsCmd::Rewrite {
                step,
                reason,
                team_task_id,
                receipt,
            })
        }
        _ => unreachable!(),
    }
}

// ---------------------------------------------------------------------------
// Public Entrypoints
// ---------------------------------------------------------------------------

pub fn parse_query(source: &str) -> Result<Vec<QueryStep>, V2Error> {
    if source.trim().is_empty() {
        return Err(dsl_err(None, "query must be a nonempty pipeline", None));
    }
    let tokens = tokenize(source, false)?;
    let mut parser = Parser::new(tokens);
    parser.parse_query_pipeline()
}

pub fn parse_ops(source: &str) -> Result<OpsCmd, V2Error> {
    if source.trim().is_empty() {
        return Err(dsl_err(Some("commit"), "cmd must be a nonempty command", None));
    }
    let tokens = tokenize(source, true)?;
    let mut parser = Parser::new(tokens);
    parser.parse_ops_command()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outline_supports_single_and_array_symmetrically() {
        let one = parse_query(r#"outline("a.ts", detail="full")"#).unwrap();
        assert!(matches!(
            &one[0],
            QueryStep::Outline {
                targets: BatchTarget::Single(p),
                detail: OutlineDetail::Full,
                ..
            } if p == "a.ts"
        ));

        let single_arr = parse_query(r#"outline(["a.ts"])"#).unwrap();
        assert!(matches!(
            &single_arr[0],
            QueryStep::Outline {
                targets: BatchTarget::Single(p),
                ..
            } if p == "a.ts"
        ));

        let many = parse_query(r#"outline(["a.ts", "b.ts"])"#).unwrap();
        assert!(matches!(
            &many[0],
            QueryStep::Outline {
                targets: BatchTarget::Many(ps),
                ..
            } if ps == &["a.ts", "b.ts"]
        ));
    }

    #[test]
    fn unit_stat_diagnostics_files_search_accept_t_or_array() {
        let u = parse_query(r#"unit(["a.ts#f", "b.ts#g"])"#).unwrap();
        assert!(matches!(
            &u[0],
            QueryStep::Unit {
                targets: BatchTarget::Many(v),
                ..
            } if v.len() == 2
        ));

        let s = parse_query(r#"stat(["a.ts", "b.ts"])"#).unwrap();
        assert!(matches!(
            &s[0],
            QueryStep::Stat {
                targets: BatchTarget::Many(v)
            } if v.len() == 2
        ));

        let f = parse_query(r#"files(["src/*.ts", "lib/*.ts"], dir="pkg")"#).unwrap();
        assert!(matches!(
            &f[0],
            QueryStep::Files { globs, dir: Some(d), .. } if globs == &["src/*.ts", "lib/*.ts"] && d == "pkg"
        ));

        assert_eq!(parse_query(r#"search(["TODO"])"#).unwrap(), parse_query(r#"search("TODO")"#).unwrap());
    }

    #[test]
    fn history_and_diff_distinguish_list_filters_and_snapshot_addresses() {
        let steps = parse_query("history(node='b12:n0', since=0, until=0, content='  ', todoId=3, projectId='p', actor=' a ')").unwrap();
        let QueryStep::History(HistorySpec::List(list)) = &steps[0] else { panic!() };
        assert_eq!(list.node, Some((12, 0)));
        assert_eq!((list.since, list.until, list.limit), (0, 0, 20));
        assert_eq!(list.content.as_deref(), Some("  "));
        assert_eq!(list.actor.as_deref(), Some("a"));
        assert_eq!(list.todo, Some((3, Some("p".into()))));

        let batch = parse_query("history(12, node='b12:n0')").unwrap();
        assert_eq!(batch, parse_query("q.history(batch=12,node='b12:n0')").unwrap());
        let expected = LedgerDiff { batch: 12, node: Some(0), view: LedgerView::Lines };
        assert_eq!(batch, [QueryStep::History(HistorySpec::Batch(expected))]);
        assert_eq!(parse_query("diff(target=' b12:n0 ')").unwrap(), [QueryStep::Diff(DiffSpec::Ledger(expected))]);
        assert_eq!(parse_query("diff('012')").unwrap(), parse_query("diff('b12', view='lines')").unwrap());
        assert!(matches!(parse_query("diff('b12', view='both')").unwrap()[0],
            QueryStep::Diff(DiffSpec::Ledger(LedgerDiff { batch: 12, node: None, view: LedgerView::Both }))));
        for source in ["history()", "diff('b1')", "diff('head')"] {
            assert!(parse_query(&format!("files() | {source}")).is_err());
            assert!(parse_query(&format!("files() | join({source},on=path)")).is_err());
        }
    }

    #[test]
    fn history_and_diff_fail_closed_before_session_or_snapshot_lookup() {
        for source in [
            "history(0)", "history('1')", "history(1,batch=1)", "history(batch=null)",
            "history(1,limit=1)", "history(1,content='a')", "history(1,node='b2:n0')",
            "history(1,view='both')", "history(node='n0')", "history(node='b0:n1')",
            "history(since='0')", "history(until=null)", "history(since=2,until=1)",
            "history(projectId='p')", "history(todoId=0)", "history(todoId=1,projectId=false)",
            "history(content=false)", "history(content='')", "history(actor=' ')",
            "history(kind=null)", "history(keyword=0)", "history(teamId=false)",
            "history(agentName=[])", "history(pathContains=null)", "history(limit=0)",
            "history(limit=101)", "history(rootSessionId='other')",
            "diff()", "diff(1)", "diff('b1',target='head')", "diff(target=null)",
            "diff('b0')", "diff('+1')", "diff('b1:n')", "diff('b1:n+1')", "diff('n0')",
            "diff('b1',maxFiles=1)", "diff('b1',paths='a')", "diff('b1',includePatch=false)",
            "diff('b1',view='all')", "diff('b1',view=null)", "diff('head',view='lines')",
            "diff('head',paths='a',glob='*')", "diff('head',paths='./C:/x')", "diff('head',paths='/x')",
            "diff('head',paths='src/../a')", "diff('head',paths='src/')", "diff('head',paths='.')",
            "diff('head',paths='src/.GIT. /x')", "diff('head',paths='Git~12:stream/x')",
            "diff('head',includePatch=true)", "diff('head',includePatch=1)", "diff('head',maxFiles=201)",
            "diff('head',glob='[bad')", "diff('head',glob='a,,b')", "diff('head',glob='!')",
        ] {
            let err = parse_query(source).expect_err(source);
            let op = source.split_once('(').unwrap().0;
            assert_eq!(err.code, "EPARAM", "{source}");
            assert!(err.recover.contains(op_example(op)), "{source}: {}", err.recover);
        }
    }

    #[test]
    fn history_and_diff_bound_inputs_before_normalizing_them() {
        let needle = "文".repeat(682) + "ab";
        parse_query(&format!("history(content='{needle}',limit=100)")).unwrap();
        assert!(parse_query(&format!("history(content='{needle}x')")).is_err());
        let paths = vec!["'./a.ts'"; 20].join(",");
        assert_eq!(parse_query(&format!("diff('head',paths=[{paths}])")).unwrap(),
            parse_query("diff(target='head',paths='a.ts')").unwrap());
        assert!(parse_query(&format!("diff('head',paths=[{paths},'a.ts'])")).is_err());
        let glob = "🌲".repeat(1024);
        parse_query(&format!("diff('head',glob='{glob}',maxFiles=200)")).unwrap();
        assert!(parse_query(&format!("diff('head',glob='{glob}x')")).is_err());
        assert!(parse_query(&format!("diff('head',glob=['a,{}b'])", " ".repeat(2046))).is_err());
        let globs = vec!["*.ts"; 64].join(",");
        parse_query(&format!("diff('head',glob='{globs}')")).unwrap();
        assert!(parse_query(&format!("diff('head',glob='{globs},*.js')")).is_err());
    }

    #[test]
    fn static_queries_normalize_selectors_without_inheriting_scan_paths() {
        let callers = parse_query("unitCallers('lib.ts#Panel.#run')").unwrap();
        assert_eq!(callers, parse_query("unitCallers(path=' lib.ts ',symbol=' Panel.#run ',snippet=false,includeTests=true,maxFiles=200,maxCalls=500)").unwrap());
        assert!(matches!(&callers[0], QueryStep::UnitCallers(UnitCallersSpec {
            files: None, snippet: None, ..
        })));
        let exact = parse_query("unitCallers(target='lib.ts#f',files=[{path:'x.ts'},'y.ts'],includeTests=false,snippet=true)").unwrap();
        assert_eq!(exact, parse_query("unitCallers('lib.ts#f',files=['x.ts','y.ts'],includeTests=false,snippet=1)").unwrap());
        assert!(matches!(&exact[0], QueryStep::UnitCallers(UnitCallersSpec {
            files: Some(files), snippet: Some(1), include_tests: false, ..
        }) if files == &["x.ts", "y.ts"]));

        let line = parse_query("slice('C:/src/a.ts:12',col=3,prop=' width ')").unwrap();
        assert_eq!(line, parse_query("slice(target='C:/src/a.ts',line=12,col=3,prop='width',budget=200,maxFiles=128)").unwrap());
        assert!(matches!(&line[0], QueryStep::Slice(SliceSpec {
            entry, position: SlicePosition::Line { line: 12, col: Some(3) }, files: None, ..
        }) if entry == "C:/src/a.ts"));
        let byte = parse_query("slice(entry='a.ts',offset=0,files=[])").unwrap();
        assert!(matches!(&byte[0], QueryStep::Slice(SliceSpec {
            position: SlicePosition::Offset(0), files: Some(paths), ..
        }) if paths.is_empty()));
        for source in ["unitCallers('a.ts#f')", "slice('a.ts:1')"] {
            assert!(parse_query(&format!("files() | {source}")).is_err());
            let joined = parse_query(&format!("files() | join({source},on=path)")).unwrap();
            let QueryStep::Join { source: right, .. } = &joined[1] else { panic!() };
            assert_eq!(right.as_ref(), &parse_query(source).unwrap()[0]);
        }
    }

    #[test]
    fn static_scan_limits_count_input_paths_before_deduplication() {
        for (source, cap) in [
            ("unitCallers('a.ts#f',maxFiles=5000,maxCalls=20000,snippet=5", 5_000),
            ("slice('a.ts:1',maxFiles=1000,budget=2000", 1_000),
        ] {
            let paths = vec!["'a.ts'"; cap].join(",");
            parse_query(&format!("{source},files=[{paths}])")).unwrap();
            let excess = format!("{source},files=[{paths},'a.ts'])");
            assert_eq!(parse_query(&excess).unwrap_err().code, "EPARAM");
        }
    }

    #[test]
    fn static_selectors_reject_ambiguous_or_invalid_input_before_io() {
        for source in [
            "unitCallers()", "unitCallers(1)", "unitCallers('a.ts')", "unitCallers('#f')",
            "unitCallers('a.ts# ')", "unitCallers('a.ts#f',target='a.ts#f')",
            "unitCallers('a.ts#f',symbol='f')", "unitCallers('a.ts#f',path=false)",
            "unitCallers(target=false,path='x',symbol='f')", "unitCallers(path='a.ts')",
            "unitCallers(path='a.ts',symbol=null)", "unitCallers('x#f',includeTests=1)",
            "unitCallers('x#f',maxFiles=5001)", "unitCallers('x#f',maxCalls=20001)",
            "unitCallers('x#f',maxCalls=0)", "unitCallers('x#f',snippet=6)",
            "unitCallers('x#f',snippet=null)", "unitCallers('x#f',files='a.ts')",
            "unitCallers('x#f',files=[{path:'x',line:1}])", "unitCallers('x#f',files=[' '])",
            "slice()", "slice(1,line=1)", "slice('a.ts')", "slice(':4')", "slice('x:0')",
            "slice('x:1',entry='x:1')", "slice('x:1',target='y')", "slice('x:1',line=1)",
            "slice('x:1',offset=0)", "slice('x',line=2,offset=0)", "slice('x',offset=0,col=1)",
            "slice('x',col=1)", "slice('x:1',col=0)", "slice('x:1',col=null)", "slice('x',line=0)",
            "slice('x',line='1')", "slice('x',offset=false)", "slice('x:1',prop=false)",
            "slice('x:1',prop=' ')", "slice('x:1',files=[{path:false}])", "slice('x:1',files=null)",
            "slice('x:1',maxFiles=1001)", "slice('x:1',budget=2001)", "slice('x:1',budget=0)",
            "files() | join(unitCallers('x#f',snippet='yes'),on=path)",
            "files() | join(slice('x:1',maxFiles=0),on=path)",
        ] {
            let err = parse_query(source).expect_err(source);
            let op = if source.contains("unitCallers(") { "unitCallers" } else { "slice" };
            assert_eq!(err.code, "EPARAM", "{source}");
            assert!(err.recover.contains(op_example(op)), "{source}: {}", err.recover);
        }
    }

    #[test]
    fn symbol_selectors_normalize_without_losing_source_or_scope() {
        use crate::symbols_v2::{SymbolMode, SymbolView};

        let definitions = parse_query("symbols('Widget::run',path='src')").unwrap();
        assert_eq!(definitions, parse_query("q.symbols(query=' Widget::run ',dir=' src ',mode='exact')").unwrap());
        assert!(matches!(
            &definitions[0],
            QueryStep::Symbols(SymbolSpec {
                view: SymbolView::Definitions { mode: SymbolMode::Exact, .. }, ..
            })
        ));
        assert!(!definitions[0].has_cursor_or_limit());
        let refs = parse_query("refs('lib#1.ts#Widget::run',path='app',cursor='c')").unwrap();
        assert_eq!(refs, parse_query("refs(target=' lib#1.ts # Widget::run ',path='app',cursor=' c ')").unwrap());
        assert!(matches!(
            &refs[0],
            QueryStep::Refs(SymbolSpec {
                view: SymbolView::References { path: Some(scope), name, target_file: Some(file) }, ..
            }) if scope == "app" && name == "Widget::run" && file == "lib#1.ts"
        ));
        assert!(refs[0].has_cursor_or_limit());
        let symbols = parse_query("symbols(query='f',view='references',cursor='c')").unwrap();
        let plain = parse_query("refs(name='f',cursor='c')").unwrap();
        let (QueryStep::Symbols(a), QueryStep::Refs(b)) = (&symbols[0], &plain[0]) else {
            panic!("source names must remain distinct");
        };
        assert_eq!(a, b);
        assert!(symbols[0].has_cursor_or_limit());
    }

    #[test]
    fn symbols_and_refs_validate_before_execution_including_join_sources() {
        for source in [
            "symbols()", "symbols('x',query='y')", "symbols(name='x',query='x')",
            "symbols('x',dir='d',path='d')", "symbols('x',dir=null)", "symbols('x',view=false)",
            "symbols('x',view='')", "symbols('x',view='other')", "symbols('x',mode='regex')",
            "symbols('x',detail='full')", "symbols(view='outline')", "symbols(view='outline',path='x',name='y')",
            "symbols(view='outline',path='x',detail='nested')", "symbols('f',view='references',mode='fuzzy')",
            "symbols('a.ts#C.run',view='references')", "symbols('f',cursor=1)", "symbols(target='a.ts#x')",
            "refs()", "refs(name='x',target=false)",
            "refs('x',target='a.ts#x')", "refs(target='x')", "refs('a.ts# ')", "refs('#f')",
            "refs(name='a.ts#C.run')", "refs('foo()')", "refs('x',cursor=' ')", "refs('x',path=null)",
            "refs('x',mode='fuzzy')", "files() | join(refs('bad#'),on=path)",
            "files() | join(symbols('x',mode=false),on=path)",
        ] {
            let err = parse_query(source).expect_err(source);
            let op = if source.contains("refs(") { "refs" } else { "symbols" };
            assert_eq!(err.code, "EPARAM", "{source}");
            assert!(err.recover.contains(op_example(op)), "{source}: {}", err.recover);
        }
        for (op, prefix) in [("symbols", ""), ("refs", "a.ts#")] {
            let name = "é".repeat(256);
            assert!(parse_query(&format!("{op}('{prefix}{name}')")).is_ok());
            assert_eq!(parse_query(&format!("{op}('{prefix}{name}a')")).unwrap_err().code, "EPARAM");
        }
    }

    #[test]
    fn search_normalizes_aliases_and_keeps_explicit_paging() {
        let canonical = parse_query(
            r#"search("needle", dir="src", glob="*.{ts,tsx},!*.test.ts", before=2, after=1)"#,
        )
        .unwrap();
        for source in [
            r#"search(patterns=["needle"], path="src", glob=["*.{ts,tsx}","!*.test.ts"], beforeContext=2, afterContext=1)"#,
            r#"search(query="needle", dir="src", before=2, options={before:9,after:1,glob:"*.{ts,tsx},!*.test.ts"})"#,
        ] {
            assert_eq!(parse_query(source).unwrap(), canonical);
        }
        for (extra, paged, reducible) in [
            ("", false, true),
            (",limit=100", true, false),
            (",options={limit:100}", true, false),
            (",options={cursor:'c'}", true, false),
            (",options={outputMode:'content'}", false, false),
            (",what='name'", false, false),
            (",what='path'", false, false),
        ] {
            let steps = parse_query(&format!("search('x'{extra})")).unwrap();
            assert_eq!(steps[0].has_cursor_or_limit(), paged, "{extra}");
            assert!(
                matches!(&steps[0], QueryStep::Search(spec) if spec.can_reduce() == reducible),
                "{extra}"
            );
        }
    }

    #[test]
    fn read_distinguishes_inheritance_singletons_batches_and_continuations() {
        for options in ["", ",limit=1", ",tail=2", ",symbol='f'"] {
            let scalar = parse_query(&format!("read('a.ts'{options})")).unwrap();
            assert_eq!(
                parse_query(&format!("read(['a.ts']{options})")).unwrap(),
                scalar
            );
        }
        let batch = parse_query(r#"read(files=["notes#1.md:2-3"])"#).unwrap();
        assert!(matches!(&batch[0], QueryStep::Read(ReadSpec::Batch(files))
            if files.len() == 1 && files[0].path == "notes#1.md" && files[0].symbol.is_none()
                && files[0].start_line == Some(2) && files[0].end_line == Some(3)));
        assert_eq!(
            batch,
            parse_query(r#"read([{path:"notes#1.md",startLine:2,endLine:3}])"#).unwrap()
        );
        let inherited = parse_query("files() | read(offset=1)").unwrap();
        assert!(inherited[1].is_inherited_fanout() && inherited[1].has_cursor_or_limit());
        let cursor = parse_query("read(cursor='c')").unwrap();
        assert!(!cursor[0].is_inherited_fanout() && cursor[0].has_cursor_or_limit());
    }

    #[test]
    fn read_and_search_reject_bad_arguments_before_opening_the_workspace() {
        for source in [
            "search('x',path=false)",
            "search('x',dir='src',path='src')",
            "search('x',pattern='y')",
            "search('x',before=1,beforeContext=2)",
            "search('x',options={typo:1})",
            "search('x',options=false)",
            "search('x',options={glob:[1]})",
            "search('x',cursor=' ')",
            "search('x',mode=false)",
            "search(['a','b'],mode='plain')",
            "search(['a','b'],what='name')",
            "search(patterns='x')",
            "search('x',outputMode='summary',before=1)",
            "search('x',multiline=true)",
            "read()",
            "read('a',path='b')",
            "read('a',symbol=false)",
            "read('a',limit=0)",
            "read('a',tail=1,offset=1)",
            "read('a',sheet=0)",
            "read('a',charOffset=-1)",
            "read('a',encoding=1)",
            "read('a',headerMode='none')",
            "read('a',revision=3)",
            "read(cursor='c',format='text')",
            "read(files=['a'],cursor='c')",
            "read(files=['a:0'])",
            "read(files=[{path:'a',symbol:'s',startLine:1}])",
            "read(files=[{path:'a',offset:1}])",
            "files() | read(limit='x')",
            "files() | read(format='hex',symbol='x')",
        ] {
            let err = parse_query(source).expect_err(source);
            let op = if source.starts_with("search") {
                "search"
            } else {
                "read"
            };
            assert_eq!(err.code, "EPARAM", "{source}");
            assert!(
                err.recover.contains(op_example(op)),
                "{source}: {}",
                err.recover
            );
        }
        for (op, key, cap) in [("search", "patterns", 16), ("read", "files", 20)] {
            let query = |n| format!("{op}({key}={})", json!(vec!["same"; n]));
            assert!(parse_query(&query(cap)).is_ok());
            assert!(parse_query(&query(cap + 1)).is_err());
        }
    }

    #[test]
    fn graph_preserves_the_selector_kind_across_singleton_arrays() {
        for (arg, key) in [("*.ts", "glob"), ("src/[id].tsx", "files"), ("src/a.ts", "files")] {
            let scalar = parse_query(&format!(r#"graph("{arg}")"#)).unwrap();
            for form in [format!(r#"["{arg}"]"#), format!(r#"{key}="{arg}""#), format!(r#"{key}=["{arg}"]"#)] {
                assert_eq!(parse_query(&format!("graph({form})")).unwrap(), scalar, "{form}");
            }
        }
        assert_ne!(parse_query(r#"graph(glob="[id].tsx")"#).unwrap(),
                   parse_query(r#"graph(files="[id].tsx")"#).unwrap());
        assert_eq!(parse_query(r#"graph(files=[{path:"a.ts"},"a.ts"])"#).unwrap(),
                   parse_query(r#"graph("a.ts")"#).unwrap());
        assert_eq!(parse_query(r#"graph(["*.ts","!*.test.ts"])"#).unwrap(),
                   parse_query(r#"graph(glob="*.ts,!*.test.ts")"#).unwrap());
    }

    #[test]
    fn graph_caps_apply_to_inputs_before_deduplication() {
        for (key, limit) in [("files", MAX_GRAPH_FILES), ("glob", MAX_QUERY_GLOBS)] {
            let query = |n| format!("graph({key}={})", json!(vec!["a.ts"; n]));
            assert!(parse_query(&query(limit)).is_ok());
            assert!(parse_query(&query(limit + 1)).is_err());
        }
        let comma_list = vec!["*.ts"; MAX_QUERY_GLOBS + 1].join(",");
        assert!(parse_query(&format!(r#"graph("{comma_list}")"#)).is_err());
    }

    #[test]
    fn graph_rejects_invalid_scope_before_execution_with_local_examples() {
        for source in [
            "graph([])", "graph(files=0)", "graph(glob=false)", "graph(glob=\" \")",
            "graph([\"*.ts\",\"[id].tsx\"])", "graph(dir=\"\")", "graph(glob=\"!\")",
            "graph(includeBridges=1)", "graph(files=[{path:\"a.ts\",line:3}])",
            "graph(dir=\"src\",files=\"a.ts\")", "graph(\"a.ts\",files=[\"b.ts\"])",
            "bridges(view=\"missing\")", "bridges(kind=false)", "bridges(files=[])",
            "dependencies(\"a.ts\",files=[1])", "graph() | impact(\"a.ts\",files=\"b.ts\")",
        ] {
            let op = source.rsplit('|').next().unwrap().trim().split('(').next().unwrap();
            let err = parse_query(source).unwrap_err();
            assert!(err.recover.contains(&format!("{op}(")), "{source}: {}", err.recover);
        }
    }

    #[test]
    fn per_op_error_examples_do_not_mislead_with_read() {
        let err = parse_query(r#"outline(123)"#).unwrap_err();
        assert!(err.recover.contains("outline("), "recover={}", err.recover);
        assert!(!err.recover.contains("read(["), "recover={}", err.recover);
    }

    #[test]
    fn forge_query_rejects_stage_edit_pointing_to_forge_ops_rewrite() {
        let err = parse_query(r#"stageEdit("a.ts", target="x", replace="y")"#).unwrap_err();
        assert!(err.message.contains("read-only"), "msg={}", err.message);
        assert!(err.recover.contains("rewrite("), "recover={}", err.recover);
    }

    #[test]
    fn ops_parses_rewrite_pipeline_and_single_file() {
        let cmd = parse_ops(r#"rewrite(from='unitCallers("a.ts#fn") | filter(path ^= "src/")', appendArg="3", reason="add arg")"#).unwrap();
        let OpsCmd::Rewrite {
            step: RewriteStep::Nodes { from, edits },
            reason,
            ..
        } = cmd
        else {
            panic!()
        };
        assert_eq!(from.len(), 2);
        assert_eq!(reason.as_deref(), Some("add arg"));
        assert_eq!(
            edits,
            [NodeEdit {
                selector: NodeSelector::Row,
                change: NodeChange::AppendArg("3".into())
            }]
        );

        let cmd = parse_ops(r#"rewrite("a.ts", target="old", replace="new")"#).unwrap();
        let OpsCmd::Rewrite {
            step: RewriteStep::File { path, edit, .. },
            reason: None,
            ..
        } = &cmd
        else {
            panic!()
        };
        assert_eq!(path, "a.ts");
        assert_eq!(edit.find.as_deref(), Some("old"));
        assert_eq!(edit.replace_with.as_deref(), Some("new"));
        assert_eq!(
            cmd,
            parse_ops(r#"rewrite(path="a.ts",step={find:"old",replaceWith:"new"})"#).unwrap()
        );
    }

    #[test]
    fn rewrite_file_steps_are_lossless_and_never_infer_delete_from_bad_text() {
        for step in [
            json!({"op":"file","text":""}),
            json!({"start":1,"end":2}),
            json!({"after":0,"text":"x"}),
            json!({"append":true,"text":"y"}),
            json!({"beforeSymbol":"calc","nearLine":5,"text":"// x"}),
            json!({"afterSymbol":"calc","text":"// y"}),
            json!({"find":"foo","replaceWith":"","inline":true}),
            json!({"start":2,"text":"","expect":"old","drift":0}),
        ] {
            let cmd = parse_ops(&format!("rewrite('a.ts',step={step})")).unwrap();
            let OpsCmd::Rewrite {
                step: RewriteStep::File { edit, .. },
                ..
            } = cmd
            else {
                panic!()
            };
            assert_eq!(crate::edit_tool::step_value(&edit), step);
        }
        for raw in [
            "{start:1,text:false}",
            "{start:2,end:1}",
            "{op:'delete',start:1,text:''}",
            "{find:'x',replaceWith:'',after:0}",
            "{append:true,after:0,text:'x'}",
            "{start:0}",
            "{start:2,drift:1}",
            "{start:1,expect:'x',drift:201}",
            "{nodeStart:0,nodeEnd:2,text:'x'}",
            "{target:'x',replace:'y',nearLine:null}",
            "{beforeSymbol:'x',afterSymbol:'y',text:'z'}",
            "{op:'file',start:1,text:'x'}",
            "{find:'x',replaceWith:'y',symbol:'x',inline:true}",
            "{after:1,text:null}",
            "{wrap:['','']}",
            "[]",
            "null",
            "{}",
        ] {
            let e = parse_ops(&format!("rewrite('a.ts',step={raw})")).unwrap_err();
            assert!(e.recover.contains(op_example("rewrite")), "{raw}: {e:?}");
        }
    }

    #[test]
    fn rewrite_validates_provenance_and_selectors_even_on_empty_input() {
        let from = r#"files() | unit(symbol="f",deep=true) | filter(name == "f") | limit(0)"#;
        let cmd = parse_ops(&format!("rewrite(from='{from}',step=[{{node:'arg:0:1',wrap:['(',')']}},{{node:'return:255',replace:''}}])")).unwrap();
        let OpsCmd::Rewrite {
            step: RewriteStep::Nodes { from: steps, edits },
            ..
        } = cmd
        else {
            panic!()
        };
        assert_eq!(node_source(&steps), Some(NodeSource::Unit { deep: true }));
        assert_eq!(
            edits[0].selector,
            NodeSelector::Call {
                index: 0,
                arg: Some(1)
            }
        );
        assert_eq!(edits[1].selector, NodeSelector::Return(255));
        for args in [
            "step=[]",
            "step=[{}]",
            "step=[null]",
            "node='call:+0',replace='x'",
            "node='param:256',replace='x'",
            "node='arg:0',replace='y'",
            "appendParam=' '",
            "wrap=['x',null]",
            "step={node:'call:0',appendArg:'1'},node='call:1'",
            "step={replace:'x'},replace='x'",
            "target='x',replace='y'",
            "replace='x',appendParam='y'",
            "insertBefore=''",
            "appendArg='1'",
        ] {
            let e = parse_ops(&format!("rewrite(from='{from}',{args})")).unwrap_err();
            assert!(e.recover.contains(op_example("rewrite")), "{args}: {e:?}");
        }
        for suffix in [
            "project(path)",
            "sortBy(name)",
            "join(files(),on=path)",
            "count()",
            "stat()",
        ] {
            let e = parse_ops(&format!("rewrite(from='{from} | {suffix}',replace='x')")).unwrap_err();
            assert!(e.message.contains("requires unit or unitCallers"));
        }
        let steps = json!(vec![json!({"replace":""}); 101]);
        assert!(parse_ops(&format!("rewrite(from='{from}',step={steps})")).is_err());
        let nested = format!("rewrite('a',step={}{}{})", "[".repeat(100), 0, "]".repeat(100));
        assert!(parse_ops(&nested).unwrap_err().message.contains("depth"));
    }

    #[test]
    fn exact_targets_bound_before_dedup_and_validate_all_entry_points() {
        for (op, cap) in [
            ("outline", 200),
            ("unit", 200),
            ("stat", 200),
            ("diagnostics", 64),
        ] {
            let list = |n| format!("{op}({})", json!(vec!["a.ts"; n]));
            assert_eq!(
                parse_query(&list(cap)).unwrap(),
                parse_query(&format!("{op}('a.ts')")).unwrap()
            );
            assert!(parse_query(&list(cap + 1)).is_err());
            assert!(parse_query(&format!("{op}()")).is_err());
            assert!(parse_query(&format!("{op}('a.ts',files=['b.ts'])")).is_err());
        }
        let steps = parse_query("files('*.{ts,js},[a,b].rs') | unit(symbol='f',snippet=0)").unwrap();
        assert!(matches!(&steps[0], QueryStep::Files { globs, .. } if globs == &["*.{ts,js}", "[a,b].rs"]));
        assert!(matches!(steps[1], QueryStep::Unit { snippet: Some(0), .. }));
        for (op, q) in [
            ("outline", "files() | join(outline(),on=path)"),
            ("unit", "files() | join(unit(),on=path)"),
            ("outline", "files() | outline(cursor='x')"),
            ("outline", "files() | join(outline('oops),on=path)"),
            ("unit", "unit(['a.ts','b.ts#x'],symbol='y')"),
            ("unit", "unit('a.ts#')"),
            ("unit", "unit('a.ts',snippet=6)"),
            ("unit", "unit('a.ts',deep=@)"),
            ("filter", "files() | filter(field='path',op=false,value='x')"),
            ("filter", "files() | filter(field='path',op='exists',value=false)"),
            ("files", "files('')"),
            ("files", "files('*.ts,,*.js')"),
            ("files", "files(limit=501)"),
            ("search", "search('x',before=21)"),
            ("search", "search('x',limit=1.5)"),
            ("diagnostics", "files() | diagnostics()"),
            ("stat", "files() | stat('x')"),
        ] {
            let e = parse_query(q).unwrap_err();
            assert_eq!(e.recover, format!("Example: {}", op_example(op)), "{q}: {e:?}");
        }
    }

    #[test]
    fn ops_reject_bad_options_with_command_specific_examples() {
        for cmd in [
            "rollback('batch:0',reason='x')",
            "rollback('through:01',reason='x')",
            "rollback('latest',reason='x',mode=false)",
            "rollback('latest',reason='x',rollbackMode=null)",
            "replace('.','x','y',maxFiles=65)",
            "replace('.','x','y',maxReplacements=100001)",
            "replace('.','x','x')",
            "rewrite('a.ts',target=@)",
            "rewrite('a.ts',step={start:1,text:'oops})",
        ] {
            let op = cmd.split_once('(').unwrap().0;
            let err = parse_ops(cmd).unwrap_err();
            assert_eq!(err.recover, format!("Example: {}", op_example(op)), "{cmd}");
        }
        let err = parse_ops(r#"rewrite(from='unit("a.ts",snippet=6)',replace="")"#).unwrap_err();
        assert_eq!(err.recover, format!("Example: {}", op_example("unit")));
    }


}
