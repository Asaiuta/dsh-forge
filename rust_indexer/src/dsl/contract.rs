//! Wire names are decoded at the DSL boundary. Execution only sees typed operations.

macro_rules! aggregate_ops {
    ($($variant:ident => $key:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum AggregateOp { $($variant),+ }

        impl AggregateOp {
            pub const KEYS: &'static [&'static str] = &[$($key),+];

            pub fn parse(key: &str) -> Option<Self> {
                match key {
                    $($key => Some(Self::$variant),)+
                    _ => None,
                }
            }

            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $key),+ }
            }
        }
    };
}

aggregate_ops!(Sum => "sum", Avg => "avg", Min => "min", Max => "max");

pub const SEARCH_OPTIONS: &[&str] = &[
    "mode",
    "limit",
    "before",
    "after",
    "multiline",
    "outputMode",
    "cursor",
    "glob",
];
pub const GIT_DIFF_OPTIONS: &[&str] = &["paths", "glob", "maxFiles", "includePatch"];
pub const HISTORY_FILTERS: &[&str] = &[
    "content",
    "since",
    "until",
    "todoId",
    "projectId",
    "pathContains",
    "keyword",
    "actor",
    "kind",
    "limit",
    "teamId",
    "teamTaskId",
    "agentName",
    "parentAgentName",
];
pub const FILTER_FIELDS: &[&str] = &["field", "op", "value", "valueJson"];
pub const REWRITE_FIELDS: &[&str] = &[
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Flag {
    Lookup,
    Batch,
    Standalone,
}

pub struct OpMeta {
    pub name: &'static str,
    pub positional: &'static [&'static str],
    pub keys: &'static [&'static [&'static str]],
    pub flags: &'static [Flag],
    pub example: &'static str,
    pub alternatives: &'static [(&'static str, &'static str)],
}

impl OpMeta {
    pub fn examples(&self) -> impl Iterator<Item = (&'static str, &'static str)> + '_ {
        std::iter::once((self.name, self.example)).chain(self.alternatives.iter().copied())
    }

    pub fn accepts(&self, key: &str) -> bool {
        self.keys.iter().any(|group| group.contains(&key))
    }
}

// Each row declares the wire name, positional keys (also accepted by name), additional
// named keys, capabilities, and argument samples (named alternatives are stable TS exports). The pipeline
// prefix makes transform examples executable without a separate example parser.
macro_rules! operations {
    ($($group:ident($kind:ident) {
        $($variant:ident => $name:ident($($pos:ident),*) [$($key:ident),*]
            $(+ ($extra:path))? $(@ $flag:ident)*
            => $prefix:literal [$first:literal $(, $alias:ident: $other:literal)*];)+
    })+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Op { $($group($kind)),+ }

        impl Op {
            pub const ALL: &'static [Self] = &[$($(Self::$group($kind::$variant),)+)+];

            pub fn parse(name: &str) -> Option<Self> {
                match name {
                    $($(stringify!($name) => Some(Self::$group($kind::$variant)),)+)+
                    _ => None,
                }
            }

            pub fn meta(self) -> &'static OpMeta {
                match self { $(Self::$group(kind) => kind.meta()),+ }
            }
        }

        $(
            #[derive(Clone, Copy, Debug, PartialEq, Eq)]
            pub enum $kind { $($variant),+ }

            impl $kind {
                pub fn meta(self) -> &'static OpMeta {
                    match self {
                        $(Self::$variant => &OpMeta {
                            name: stringify!($name),
                            positional: &[$(stringify!($pos)),*],
                            keys: &[&[$(stringify!($pos),)* $(stringify!($key)),*], $($extra,)?],
                            flags: &[$(Flag::$flag),*],
                            example: concat!($prefix, stringify!($name), "(", $first, ")"),
                            alternatives: &[
                                $((stringify!($alias), concat!($prefix, stringify!($name), "(", $other, ")")),)*
                            ],
                        },)+
                    }
                }
            }
        )+
    };
}

operations! {
    Source(SourceOp) {
        Read => read(target) [path, symbol, offset, limit, tail, files, cursor, format, sheet,
            encoding, headerMode, revision, charOffset] @Batch
            => "" [r#"["a.ts:1-30","b.ts#render"]"#, readRange: r#""src/a.ts:1-30""#];
        Search => search(pattern) [patterns, what, dir, query, path, beforeContext, afterContext, options]
            + (SEARCH_OPTIONS) @Batch @Lookup
            => "" [r#""TODO", path="src""#, searchBatch: r#"["TODO","FIXME"], glob="*.ts""#];
        Files => files(glob) [limit, cursor, rel, path, dir] @Batch @Lookup
            => "" [r#""src/**/*.ts", limit=50"#, filesBatch: r#"["src/*.ts","lib/*.ts"]"#];
        Outline => outline(path) [files, cursor, detail] @Batch @Lookup
            => "" [r#"["a.ts","b.ts"], detail="full""#, outlineSingle: r#""a.ts""#];
        Unit => unit(target) [path, files, symbol, deep, snippet] @Batch @Lookup
            => "" [r#""a.ts#render""#, unitBatch: r#"["a.ts#foo","b.ts#bar"]"#];
        Diagnostics => diagnostics(path) [files] @Batch
            => "" [r#""a.ts""#, diagnosticsBatch: r#"["a.ts","b.ts"]"#];
        Stat => stat(path) [files] @Batch
            => "" [r#""a.ts""#, statBatch: r#"["a.ts","b.ts"]"#];
        Graph => graph(files) [glob, dir, includeBridges] @Batch @Lookup
            => "" [r#"glob="*.ts", dir="src""#, graphFiles: r#"files=["[id].tsx","b.ts"]"#];
        Symbols => symbols(name) [path, cursor, view, mode, detail, dir, query] @Lookup
            => "" [r#""render", path="src""#];
        Refs => refs(name) [target, path, cursor] @Lookup
            => "" [r#""a.ts#render""#, refsName: r#""render", path="src""#];
        Bridges => bridges(kind) [key, files, view, dir]
            => "" [r#""ipc", view="issues""#];
        UnitCallers => unitCallers(target) [path, symbol, files, includeTests, maxFiles, maxCalls, snippet] @Lookup
            => "" [r#""a.ts#render", maxFiles=20"#];
        Slice => slice(entry) [target, line, offset, col, files, prop, maxFiles, budget] @Lookup
            => "" [r#""a.ts:10""#];
        Diff => diff(target) [view] + (GIT_DIFF_OPTIONS)
            => "" [r#""head""#, diffStaged: r#""staged""#,
                diffBatch: r#""worktree", paths=["a.ts","b.ts"], includePatch=true"#,
                diffLedger: r#""b1", view="both""#,
                diffFile: r#""worktree", paths=["a.ts"], includePatch=true"#];
        History => history(batch) [node] + (HISTORY_FILTERS)
            => "" ["limit=10", historyFiltered: r#"keyword="fix", pathContains="src""#,
                historyNode: r#"1, node="b1:n0""#];
        BashOutput => bashOutput(outputRef) [stream, offset, limit] @Standalone
            => "" [r#""b1", stream="stderr", offset=0, limit=8192"#, bashOutputShort: r#""b1""#];
    }
    Traversal(TraversalKind) {
        Dependencies => dependencies(target) [files] => "" [r#""src/a.ts""#];
        Dependents => dependents(target) [files] => "" [r#""src/a.ts""#];
        Impact => impact(target) [maxDepth, files] => "" [r#""src/a.ts", maxDepth=5"#];
        PathBetween => pathBetween(from, to) [maxDepth, files] => "" [r#""src/a.ts", "src/b.ts""#];
    }
    Transform(TransformOp) {
        Filter => filter() [where] + (FILTER_FIELDS) => "files() | " [r#"path ^= "src/""#];
        Project => project(fields) [] => r#"search("TODO") | "# ["path, line, text"];
        Distinct => distinct(fields) [] => r#"search("TODO") | "# ["path"];
        GroupBy => groupBy(fields) [] => r#"search("TODO") | "# ["path"];
        Count => count() [] => r#"search("TODO") | "# [""];
        Limit => limit(count) [] => r#"files("src/*.ts") | outline() | filter(kind == "function") | "# ["20"];
    }
    Analysis(AnalysisOp) {
        SortBy => sortBy(field) [desc] => r#"outline("a.ts") | "# ["startLine"];
        Top => top(count) [by] => r#"search("TODO") | groupBy(path) | "# ["10, by=count"];
        Aggregate => aggregate() [] + (AggregateOp::KEYS)
            => r#"search("TODO") | groupBy(path) | "# ["sum=count, max=count"];
        Join => join() [on, right, kind] => r#"files("src/*.ts") | "# [r#"symbols("run"), on=path"#];
    }
    Command(CommandOp) {
        Resolve => resolve(ticket, choice) [teamTaskId, receipt] => "" [r#""t1","0""#];
        Commit => commit(capsuleId, reason) [teamTaskId, receipt] => "" [r#"capsuleId="c1", reason="apply preview""#];
        Move => move(path, destination) [revision, reason, teamTaskId]
            => "" [r#""a.ts","b.ts",revision="r1",reason="rename""#];
        Copy => copy(path, destination) [revision, reason, teamTaskId]
            => "" [r#""a.ts","b.ts",revision="r1",reason="duplicate""#];
        Remove => remove(path) [revision, reason, teamTaskId]
            => "" [r#""a.ts",revision="r1",reason="cleanup""#];
        Replace => replace(path, pattern, replacement) [glob, maxReplacements, maxFiles, reason, dryRun,
            teamTaskId, receipt, allowSyntaxErrors]
            => "" [r#""src","old","new",glob=["*.ts"],reason="rename""#];
        Rollback => rollback(target) [reason, mode, rollbackMode, planRevision, path, teamTaskId]
            => "" [r#""latest",reason="undo",mode="preview""#];
        Recover => recover() [] => "" [""];
        Rewrite => rewrite(path) [from, revision, node, step, reason, teamTaskId, receipt] + (REWRITE_FIELDS)
            => "" [r#"from='unitCallers("a.ts#fn")',appendArg="3",reason="add arg""#,
                rewriteFile: r#""a.ts", target="old", replace="new", reason="fix""#];
    }
}

pub fn default_query() -> String {
    format!(
        "{} or {}",
        SourceOp::Read.meta().example,
        SourceOp::Search.meta().example
    )
}
