# Forge Query v1

`forge_query` accepts a bounded ProjectForge pipeline in the `query` string. TypeScript compiles it to JSON steps and prepares Git snapshots. Rust executes the steps and keeps intermediate rows inside the sidecar.

## Primitive mapping

| Primitive | Current implementation |
| --- | --- |
| `files` | Rust path search with optional comma-separated globs |
| `search` | Rust filename/path/content search with fuzzy/plain/regex modes, literal OR sets, glob filters, context, output modes, and cursors |
| `read` | Rust read by path, `file#symbol`, `file:M`, `file:M-N`, `file:head:N`, and `file:tail:N` |
| `outline` | Rust tree-sitter outline for one path, including script blocks in Vue/Svelte/HTML files with original source offsets, or per-file when fed path rows and path is omitted |
| `symbols` | Rust definition lookup by exact name by default, with optional ranked fuzzy matching |
| `refs` | Rust lexical reference candidates. Binding, aliases, dispatch, and dynamic calls remain unknown |
| `graph` | Rust dependency graph from imports/requires, with forward/reverse edges and bounded IPC/FFI candidate groups |
| `bridges` | Static cross-file pairs or suspected IPC, preload and page-loading issues |
| `diagnostics` | Built-in syntax checks and optional project tools for a standalone query in a trusted workspace |
| `history` | Rust ledger history, scoped to the active DSH root session |
| `diff` | Ledger diff by batch `bN` or file node `bN:nI`, plus bounded Git `worktree`, `staged`, and `head` views prepared through the DSH host subprocess |
| `unit` | Static JS/TS/TSX, Python, Rust, Go, Java, and C# function/method structure with parameters, bindings, calls, writes, returns, imports, and exports |
| `unitCallers` | Flat cross-file static call candidates with target identity and scan coverage |
| `slice` | JS/TS/Python property presence, source, consumer, and JS/TS object-destructuring candidates from a selected entry point |

Semantic reference binding and definitive cross-process bridge resolution are not implemented in this Query surface. Git diff is available for ledger batch targets and bounded read-only `worktree`, `staged`, and `head` targets. Git views use the DSH host subprocess, disable repository-configured filters and external diff helpers, stay within the active workspace, and report file/patch limits explicitly. `graph` includes bounded IPC channel and FFI symbol candidate groups by default. IPC groups require matching literal/constant/wrapper channel evidence across files and more than one static side. FFI groups require the same static name in multiple files. These groups remain candidates and do not prove runtime connectivity. `symbols` keeps exact matching by default. `mode: "fuzzy"` ranks normalized substring and ordered-subsequence candidates by a deterministic score, which is a discovery aid and does not establish symbol identity. An unsupported form returns an explicit parameter error.

`unit` accepts `target: "file"` or `target: "file#symbol"`. A file query returns one module row with imports, exports, and top-level bindings, followed by function/method rows. A symbol query returns the selected callable row. It returns syntax facts only. `deep: true` includes nested functions. `snippet: true` adds a one-line context window, while integers from 0 to 5 set the context size. Writes are static source locations, not execution counts or final values.

`unitCallers` accepts `target: "file#symbol"` or `{path,symbol}`. It can bound work with `maxFiles` (default 200), `maxCalls`, accept an explicit `files` list, and exclude conventional test paths with `includeTests: false`. Results are flat in `calls`, ranked by `importRelation` (`direct`, `reexport`, `same_file`, `lexical_only`, then `unknown`). Direct and re-export relations currently use literal relative paths in JavaScript, TypeScript, TSX, and Python syntax that resolve to the target file. `lexical_only` means no supported path relation was observed. `unknown` means the language or import syntax scan did not provide complete path evidence. This path evidence does not prove local symbol binding. `scanComplete` describes the bounded caller scan, while `importScanComplete` describes path-evidence coverage for that caller file. Short-name matches can be false positives. Aliases, dynamic dispatch, and unresolved calls can be missed, so a complete scan does not prove that every caller was found. `semanticComplete` remains false.

`slice` accepts `entry: "file:line"` or `{entry: "file", line, prop?, col?, files?, maxFiles?, budget?}`. `offset` is a zero-based UTF-8 byte offset and is exclusive with `line`/`col`. `col` is a 1-based Unicode scalar column. `budget` caps returned evidence rows, while `maxFiles` defaults to 128. `scanComplete` describes the scanned scope, which is the selected files when `files` is supplied. Its `presence` and `source` statuses say `candidate_observed` when matching syntax was found and `unknown` otherwise. `stop` reports `static_boundary`, `incomplete_source`, or `budget`. JS/TS object destructuring keys are reported as local source candidates when an initializer is present, or consumer candidates for parameter patterns. Python attribute access and literal string dictionary keys are included, along with Python membership and `hasattr` presence candidates. Dynamic subscripts and escaped string keys remain unknown. Unknown does not mean the field is absent. Property aliases, object identity, and interprocedural flow are outside the current analysis. Every reported site is a static candidate and `semanticComplete` remains false.

## Outlines, diagnostics and graph coverage

`outline("a.ts")` defaults to `detail="summary"`. For JS/TS it hides ordinary fields and nested object literals before pagination. `outline("a.ts", detail="full")` includes them. Keep the same detail level when resuming with `cursor`. Both views use the same symbol index for lookup and editing.

`diagnostics(["a.js","theme.css","main.py"])` accepts 1–64 paths. Set `diagnosticsRoot` to the exact absolute path of one trusted workspace to run its ESLint and Stylelint configuration and Python compile checks through DSH. This can execute project code. A standalone query checks the current revision. A committed edit compares snapshots after releasing write locks and reports new findings only. Previews and composed queries use the built-in checks. The project checks cover at most 16 files, 512 KiB per snapshot and 2 MiB in total, with a 15 second timeout per tool. Incomplete checks do not undo a commit. Check `written` before retrying.

`bridges()` defaults to `view="pairs"`. `bridges(view="issues")` returns `missing_receiver`, `protocol_mismatch`, `missing_exposure`, `role_conflict` and `load_order` candidates. Use `bridges("ipc", key="save", view="issues")` to narrow the results. Order checks compare synchronous top-level scripts on the same HTML page. Missing evidence can reflect dynamic registration or an incomplete scan. Inspect `scanComplete` and `bridgeFactsTruncated`.

Direct `dependencies`, `dependents`, `impact` and `pathBetween` traverse the forward or reverse index on demand. Piped traversals operate on the actual rows from preceding steps. A bounded in-memory cache reuses compact import facts for unchanged content in direct traversals and `graph(includeBridges=false)`. Each scan rechecks workspace paths, source hashes, aliases, package configuration and missing targets. Queries without `files` still enumerate the workspace. Bridge queries require additional facts and bypass this import cache. A complete scan does not establish runtime connectivity.

## Session history

- `history(content="return total", pathContains="lib/", since=1700000000000, until=1800000000000)` searches a literal substring in archived UTF-8 after-images of matching files. Time bounds are inclusive Unix milliseconds. The content scan caps the needle at 2,048 bytes, examines up to 512 batches and 512 snapshots, and reads up to 2 MiB per snapshot and 16 MiB overall. An unavailable or non-text snapshot or a scan limit can make the result incomplete.
- `history(node="b1:n0")` selects a batch by its zero-based file index. `diff("b1:n0", view="both")` returns line and symbol changes for that file. A bare `n0` has no batch identity.
- Use `forge_project` with `action="todo"`, the current project revision and `linkBatch` to attach a visible batch. `history(todoId=1)` lists explicitly linked batches. Add `projectId` for a shared project. All queries keep the active DSH root-session boundary.

## Batching independent lookups

Prefer one call for several small selections of the same kind. Each line below is a separate value of `query`.

```text
read(["a.ts:1-30","a.ts:80-98","b.ts#render"])
search(["TODO","FIXME"], path="src", after=1, limit=20)
diff("worktree", paths=["a.ts","b.ts"], includePatch=true)
```

- `read([...])` accepts 1–20 UTF-8 selections. Put 1-based inclusive ranges or symbols in each entry. Batch and cursor reads reject top-level `offset` and `limit`. Resume only when `nextCursor` is present, with `read(cursor="...")` alone. Single-step batches cap rendered text and serialized data separately at 64 KiB each. Composed results keep the 32 KiB limit.
- `search([...])` combines 2–16 literal strings with OR under the same filters. Omit `mode`. Use separate calls for different scopes or regex searches.
- For exact files, pass an array of 1–20 workspace-relative names in `paths`, even for one file (`paths=["a.ts"]`). Git `diff` returns matching changes once per path in request order. Patch text is capped at 12 KiB per file. Check `patchTruncated` for clipped text and retry `patchOmitted` paths in smaller groups if the combined page fills up. Either condition sets `complete=false`.

Use `|` only when the next step consumes the preceding rows. A second independent source fails with `EPARAM` even if the first source would be empty. Use `read(["a.ts","b.ts"])` to read both files. Scope a search directly with `search("needle", path="src")` or `search("needle", glob="src/*.ts")`.

## Matching and text selection

Content search defaults to `mode="plain"`. Explicit `mode="fuzzy"` selects a bounded subsequence search. `mode="regex"` is case-sensitive unless the expression overrides it. Plain and fuzzy patterns containing uppercase letters are case-sensitive. Lowercase terms ignore case independently, including in an OR list. The source receipt declares `mode` and `caseMode`. Use `what="name"` for fuzzy filenames or `files("src/*.ts")` for path globs.

`before` and `after` add context without changing the match predicate. Extra text can reduce the number of hits that fit on a page. Keep `text` and `context` when projecting. `outputMode` accepts `"content"`, `"files_with_matches"`, `"count"` or `"summary"`. Only content output accepts context.

Text rows use workspace-relative paths with forward slashes. `items[].text` contains normalized text without generated line numbers or truncation markers. `fileLines` counts file lines, including a final empty segment after a newline. `complete` reports whether the requested selection was delivered in full. `eof` reports whether the selected window reached the final line. A 2,000-character line clip sets `displayTruncated=true` and `complete=false`. Read that line losslessly with a batch selection such as `read(["a.ts:50"])`. `nextOffset` indicates additional lines within the selection.

Batch headers give successful fragments on the current page, cumulative `failed` and whether more pages are available. `pageComplete` means paging has ended. `complete` and `successComplete` require all pages delivered and zero failures. Keep successful items and retry only the failed selections.

## Pipeline

`forge_query` accepts a ProjectForge pipeline string in `query` (compiled deterministically by `src-ng/query-dsl.ts` into the Rust `steps[]` IR, with optional top-level `reason` and `teamTaskId` for `stageEdit`):

```text
files("src/**/*.ts") | outline() | filter(kind == "function") | project(path, name, qualifiedName, startLine) | limit(20)
```

Primitives accept an optional first positional argument plus flat `key=value` arguments (and optional `q.` prefix). `files("src/**/*.ts")` maps to `glob`. `search("TODO")` maps to `query`; `search(["TODO", "FIXME"])` maps to `patterns`. `read("a.ts:1-30")` maps to `target` (or `path` when paired with `offset`/`limit`/`tail`/`symbol`), and `read(["a.ts:1-20", "b.ts#render"])` expands shorthand strings to batch `files` selections. `stageEdit` accepts either `step={...}` or flat edit keys (`target`, `replace`, `wrap`, `insertBefore`, `insertAfter`, `appendArg`, `appendParam`, `nearLine`). Relative read paths resolve against the active workspace and paths outside it are rejected. Batch cursor, next-offset, and page-completeness evidence is returned in `sources`. `outline("a.ts")` accepts `path`. `symbols("render", mode="fuzzy")` accepts `name`, optional `view`, and `mode: "exact" | "fuzzy"`. `refs("a.ts#render")` or `refs("render")` maps `#`-targets to `target` and plain names to `name`. `graph("src/**/*.ts")` accepts `glob` or `files` and `includeBridges` (default true). `history` accepts the Rust ledger filters. `diff` accepts ledger targets `bN` or read-only Git targets `worktree`, `staged`, and `head`. Git views can select files with either `paths` or a comma-separated `glob`. `includePatch=true` requires `paths`. `maxFiles` ranges from 1 to 200 and defaults to 40. Git metadata and patches come through the DSH subprocess capability, and the sidecar refuses Git targets without the host snapshot. Git results retain an explicit `complete` flag when the file or patch cap is reached.

`read()`, `outline()` and `unit()` inherit up to 200 distinct paths. A search followed by `read(limit=1)` reads the first line of each matched file. To see the matched lines and their neighbors, use `search("needle", before=1, after=1)`. Empty input stays empty for these per-file operations.

`project` preserves dotted keys and omits sparse values. A projected or compared field absent from every row of a nonempty input triggers `EPARAM` with available fields. Empty input is valid. `filter(exists(field))` tests presence, including a present null. A missing value never satisfies `!=`.

`filter.where` accepts `eq`, `ne`, `contains`, `prefix`, or `exists`. `project.fields` accepts 1-64 dotted paths. The pipeline allows at most 16 steps and 20,000 intermediate rows. The final serialized result of a composed pipeline must fit 32 KiB.

`stageEdit` can target one explicit text match with `path` and `step`, or transform source nodes from the original `unit`/`unitCallers` rows. Node selectors include `param:N`, `call:N`, `arg:N:N`, `write:N`, and `return:N`; indexes are zero-based within the selected function/call row. Node edits are grouped by file and applied against the captured source revision. Overlapping edits and incomplete source scans are rejected. With a nonblank top-level `reason`, the fixed preview is committed through the host write guard and lock. Without `reason`, the result is a review capsule that can be committed with `forge_edit`.

The response includes `complete`, `notes`, and `sources`. `sources` preserves metadata that row projection cannot carry, including `slice.status`, bounded scan coverage, and semantic-completeness flags. Content-search `file` is also exposed as the common `path` key so a following `read`, `outline`, or `unit` step can fan out over matches.

A cursor-backed source page or a bounded scan sets `complete` to false. Query does not automatically drain source cursors. Source arguments stay fixed during pagination. A failed read-only engine request preserves the input cursor, including when a downstream transform or the 32 KiB response check fails. Shrink the downstream read and retry the same page. A successful continuation consumes its cursor. Cursors are process-local, expire in 30 minutes and can be evicted. Write plans remain single-use.

The SDK value keeps every selected field. The model can see a text outline grouped by path and short revision, a table with shared column names, or a count including the scan scope. Read `items`, `sources`, `notes` and `complete` from the SDK for programmatic use. For edit results, check `status` and `written`. A successful tool invocation can deliver a diagnostic, preview, ticket or staged capsule without writing files.
