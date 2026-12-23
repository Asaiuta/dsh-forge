//! Rust-side static query primitives for source structure and call candidates.
//!
//! These facts describe syntax present in the scanned source. They do not
//! claim execution counts, final values, resolved dispatch, or runtime behavior.

use crate::budget::V2Error;
use crate::bindings::{self, Bindings, Match, Resolver};
use crate::lang;
use crate::symbol::Symbol;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tree_sitter::Node;

const CALLER_FILE_CAP: usize = 5_000;
const CALLER_RESULT_CAP: usize = 20_000;
const UNIT_RESULT_CAP: usize = 256;
const UNIT_FACT_CAP: usize = 256;

fn arg_string<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn canonical_file(root: &Path, raw: &str) -> Result<PathBuf, V2Error> {
    let base = root.canonicalize().map_err(|error| {
        V2Error::eio(
            format!("cannot resolve query root: {error}"),
            "pass an existing workspace root",
        )
    })?;
    let given = Path::new(raw);
    let candidate = if given.is_absolute() {
        given.to_path_buf()
    } else {
        base.join(given)
    };
    let file = candidate.canonicalize().map_err(|error| {
        V2Error::eio(
            format!("cannot resolve source file {raw}: {error}"),
            "check the path and retry",
        )
    })?;
    if !file.starts_with(&base) || !file.is_file() {
        return Err(V2Error::eparam(
            "static query path must name a file inside the workspace",
            "pass a project-relative source file",
        ));
    }
    Ok(file)
}

pub fn canonical_file_for_query(root: &Path, raw: &str) -> Result<PathBuf, V2Error> {
    canonical_file(root, raw)
}

fn display_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn source_text<'a>(node: Node<'_>, source: &'a str, cap: usize) -> String {
    let raw = source
        .get(node.start_byte()..node.end_byte())
        .unwrap_or("")
        .trim();
    let mut out = String::new();
    let mut chars = raw.chars();
    for _ in 0..cap {
        if let Some(ch) = chars.next() {
            out.push(ch);
        } else {
            return out;
        }
    }
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// One compact byte-offset table per file, only when snippets were requested.
/// Limit the interior of long nodes and center long lines on the actual site.
struct Snippets<'a> {
    source: &'a str,
    starts: Vec<u32>,
    context: usize,
}
impl<'a> Snippets<'a> {
    fn new(source: &'a str, context: usize) -> Self {
        let starts = std::iter::once(0)
            .chain(source.match_indices('\n').map(|(n, _)| (n + 1) as u32))
            .collect();
        Self {
            source,
            starts,
            context,
        }
    }
    fn render(&self, node: Node<'_>) -> String {
        use std::fmt::Write;
        let start = node.start_position();
        let end = node.end_position();
        let first = start.row.saturating_sub(self.context);
        let last = (end.row + self.context).min(self.starts.len() - 1);
        let mut text = String::new();
        let mut row = first;
        while row <= last {
            if row == start.row + 3 && end.row > row + 2 {
                let _ = writeln!(text, "… {} lines omitted …", end.row - 1 - row);
                row = end.row - 1;
            }
            let from = self.starts[row] as usize;
            let to = self
                .starts
                .get(row + 1)
                .map_or(self.source.len(), |n| *n as usize - 1);
            let line = &self.source[from..to];
            let col = if row == start.row {
                start.column
            } else if row == end.row {
                end.column
            } else {
                0
            };
            let mut left = col.saturating_sub(120).min(line.len().saturating_sub(240));
            while !line.is_char_boundary(left) {
                left -= 1;
            }
            let mut right = (left + 240).min(line.len());
            while !line.is_char_boundary(right) {
                right -= 1;
            }
            let _ = writeln!(
                text,
                "{}: {}{}{}",
                row + 1,
                if left > 0 { "…" } else { "" },
                &line[left..right],
                if right < line.len() { "…" } else { "" }
            );
            row += 1;
        }
        text.pop();
        text
    }
}

fn snippet_context(args: &Value) -> Result<Option<usize>, V2Error> {
    match args.get("snippet") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(None),
        Some(Value::Bool(true)) => Ok(Some(1)),
        Some(Value::Number(value)) => value
            .as_u64()
            .filter(|n| *n <= 5)
            .map(|n| Some(n as usize))
            .ok_or_else(|| {
                V2Error::eparam(
                    "snippet must be true or an integer from 0 to 5",
                    "use snippet:true or snippet:0..5",
                )
            }),
        _ => Err(V2Error::eparam(
            "snippet must be a boolean or integer",
            "use snippet:true or snippet:0..5",
        )),
    }
}

fn function_kind(kind: &str) -> bool {
    matches!(
        kind,
        "function_declaration"
            | "generator_function_declaration"
            | "function"
            | "generator_function"
            | "function_expression"
            | "arrow_function"
            | "method_definition"
            | "method_declaration"
            | "constructor_declaration"
            | "local_function_statement"
            | "function_definition"
            | "function_item"
            | "function_signature_item"
    )
}

fn declaration_name(node: Node<'_>, source: &str) -> Option<String> {
    if let Some(name) = node.child_by_field_name("name") {
        let value = source.get(name.start_byte()..name.end_byte())?.trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    let parent = node.parent()?;
    if matches!(
        parent.kind(),
        "variable_declarator" | "assignment" | "assignment_expression"
    ) {
        let name = parent
            .child_by_field_name("name")
            .or_else(|| parent.child_by_field_name("left"))?;
        let value = source.get(name.start_byte()..name.end_byte())?.trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

fn flatten_symbols<'a>(symbols: &'a [Symbol], out: &mut Vec<&'a Symbol>) {
    for symbol in symbols {
        out.push(symbol);
        flatten_symbols(&symbol.children, out);
    }
}

struct StaticFunction<'tree> {
    node: Node<'tree>,
    name: String,
    nested: bool,
}

fn collect_static_functions<'tree>(
    root: Node<'tree>,
    source: &str,
    deep: bool,
    wanted: Option<&str>,
) -> (Vec<StaticFunction<'tree>>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    let walk_complete = walk_tree(root, 200_000, |node| {
        if function_kind(node.kind()) {
            let mut nested = false;
            let mut parent = node.parent();
            while let Some(ancestor) = parent {
                if ancestor.id() == root.id() {
                    break;
                }
                if function_kind(ancestor.kind()) {
                    nested = true;
                    break;
                }
                parent = ancestor.parent();
            }
            if nested && !deep {
                return Visit::Prune;
            }
            if deep || !nested {
                if let Some(name) = declaration_name(node, source) {
                    if wanted.is_none_or(|wanted| name == wanted) {
                        if out.len() >= UNIT_RESULT_CAP + 1 {
                            truncated = true;
                            return Visit::Stop;
                        }
                        out.push(StaticFunction { node, name, nested });
                    }
                }
            }
        }
        Visit::Continue
    });
    (out, truncated || !walk_complete)
}

fn call_kind(kind: &str) -> bool {
    matches!(
        kind,
        "call_expression"
            | "call"
            | "method_call_expression"
            | "method_invocation"
            | "invocation_expression"
            | "new_expression"
            | "object_creation_expression"
    )
}

fn callee_node(node: Node<'_>) -> Option<Node<'_>> {
    node.child_by_field_name("function")
        .or_else(|| node.child_by_field_name("name"))
        .or_else(|| node.child(0))
}

fn call_name(node: Node<'_>, source: &str) -> String {
    callee_node(node)
        .map(|callee| source_text(callee, source, 240))
        .unwrap_or_default()
}

fn line_range(node: Node<'_>) -> (usize, usize) {
    (node.start_position().row + 1, node.end_position().row + 1)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Visit {
    Continue,
    Prune,
    Stop,
}

/// Iterative depth-first traversal with a depth-sized stack and a hard node
/// cap. Returns false when the visitor stops or the cap is reached.
pub(crate) fn walk_tree<'tree>(
    root: Node<'tree>,
    max_nodes: usize,
    mut visit: impl FnMut(Node<'tree>) -> Visit,
) -> bool {
    let mut stack = vec![(root, 0usize, false)];
    let mut visited = 0usize;
    loop {
        let Some((node, _, entered)) = stack.last().copied() else {
            return true;
        };
        if !entered {
            if visited >= max_nodes {
                return false;
            }
            visited += 1;
            if let Some(frame) = stack.last_mut() {
                frame.2 = true;
            }
            match visit(node) {
                Visit::Stop => return false,
                Visit::Prune => {
                    stack.pop();
                    continue;
                }
                Visit::Continue => {}
            }
        }
        let Some((node, next_child, _)) = stack.last().copied() else {
            return true;
        };
        if next_child >= node.child_count() {
            stack.pop();
            continue;
        }
        if let Some(frame) = stack.last_mut() {
            frame.1 += 1;
        }
        if let Some(child) = node.child(next_child) {
            stack.push((child, 0, false));
        }
    }
}

fn is_write(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "assignment_expression"
            | "assignment"
            | "augmented_assignment"
            | "update_expression"
            | "short_var_declaration"
    )
}
fn is_return(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "return_statement" | "yield_expression" | "yield"
    )
}
fn return_value(node: Node<'_>) -> Option<Node<'_>> {
    (0..node.named_child_count())
        .rev()
        .filter_map(|i| node.named_child(i))
        .find(|n| n.kind() != "comment")
}

fn syntax_facts(
    node: Node<'_>,
    source: &str,
    deep: bool,
    snippets: Option<&Snippets<'_>>,
) -> (Value, bool) {
    let mut calls = Vec::new();
    let mut bindings = Vec::new();
    let mut writes = Vec::new();
    let mut returns = Vec::new();
    let mut truncated = false;
    let traversal_complete = walk_tree(node, 100_000, |current| {
        if current.id() != node.id() && function_kind(current.kind()) && !deep {
            return Visit::Prune;
        }
        let (start, _) = line_range(current);
        if call_kind(current.kind()) {
            let callee = call_name(current, source);
            if !callee.is_empty() {
                let mut row = json!({"callee":callee,"line":start,"column":current.start_position().column + 1,"text":source_text(current, source, 320),"evidence":"static_candidate"});
                if let Some(context) = snippets {
                    row["snippet"] = json!(context.render(current));
                }
                if calls.len() < UNIT_FACT_CAP {
                    calls.push(row);
                } else {
                    truncated = true;
                }
            }
        }
        if matches!(
            current.kind(),
            "variable_declarator"
                | "let_declaration"
                | "const_declaration"
                | "short_var_declaration"
                | "parameter"
                | "formal_parameter"
                | "parameter_declaration"
                | "receiver"
        ) {
            let binding = current
                .child_by_field_name("name")
                .or_else(|| current.child_by_field_name("pattern"));
            if let Some(binding) = binding {
                if bindings.len() < UNIT_FACT_CAP {
                    bindings.push(json!({"name":source_text(binding, source, 160),"line":start,"kind":current.kind(),"evidence":"static_binding"}));
                } else {
                    truncated = true;
                }
            }
        }
        if is_write(current) {
            let target = current
                .child_by_field_name("argument")
                .or_else(|| current.child_by_field_name("operand"))
                .or_else(|| current.child_by_field_name("left"))
                .or_else(|| current.child_by_field_name("name"))
                .or_else(|| current.child(0));
            if let Some(target) = target {
                let mut row = json!({"value":current.child_by_field_name("right").or_else(||current.child_by_field_name("value")).map(|n|source_text(n,source,160)),"target":source_text(target, source, 160),"line":start,"kind":current.kind(),"evidence":"static_write"});
                if let Some(context) = snippets {
                    row["snippet"] = json!(context.render(current));
                }
                if writes.len() < UNIT_FACT_CAP {
                    writes.push(row);
                } else {
                    truncated = true;
                }
            }
        }
        if is_return(current) {
            let value = return_value(current);
            let mut row = json!({"line":start,"kind":current.kind(),"value":value.map(|child| source_text(child, source, 240)),"evidence":"static_return"});
            if let Some(context) = snippets {
                row["snippet"] = json!(context.render(current));
            }
            if returns.len() < UNIT_FACT_CAP {
                returns.push(row);
            } else {
                truncated = true;
            }
        }
        Visit::Continue
    });
    truncated |= !traversal_complete;
    (
        json!({"bindings":bindings,"calls":calls,"writes":writes,"returns":returns}),
        truncated,
    )
}

fn module_edges(root: Node<'_>, source: &str) -> (Vec<Value>, Vec<Value>, bool) {
    let mut imports = Vec::new();
    let mut exports = Vec::new();
    let mut truncated = false;
    let complete = walk_tree(root, 100_000, |node| {
        let kind = node.kind();
        if matches!(
            kind,
            "import_statement"
                | "import_from_statement"
                | "import_declaration"
                | "using_directive"
                | "use_declaration"
                | "extern_crate_declaration"
        ) {
            if imports.len() >= 512 {
                truncated = true;
                return Visit::Stop;
            }
            imports.push(json!({"line":node.start_position().row + 1,"kind":kind,"text":source_text(node, source, 320),"evidence":"static_syntax"}));
        }
        if matches!(
            kind,
            "export_statement" | "export_declaration" | "pub_use_declaration"
        ) {
            if exports.len() >= 512 {
                truncated = true;
                return Visit::Stop;
            }
            exports.push(json!({"line":node.start_position().row + 1,"kind":kind,"text":source_text(node, source, 320),"evidence":"static_syntax"}));
        }
        Visit::Continue
    });
    (imports, exports, truncated || !complete)
}

fn parse_target(args: &Value) -> Result<(String, Option<String>), V2Error> {
    let raw = arg_string(args, "target")
        .or_else(|| arg_string(args, "path"))
        .ok_or_else(|| {
            V2Error::eparam(
                "q.unit requires a source file target",
                "pass file or file#symbol",
            )
        })?;
    let (path, inline_symbol) = raw
        .split_once('#')
        .map_or((raw, None), |(path, symbol)| (path, Some(symbol.trim())));
    let symbol = arg_string(args, "symbol")
        .or(inline_symbol)
        .map(str::to_string);
    if path.trim().is_empty() || symbol.as_deref() == Some("") {
        return Err(V2Error::eparam(
            "invalid q.unit target",
            "pass file or file#symbol",
        ));
    }
    Ok((path.trim().to_string(), symbol))
}

fn unit(args: &Value, root: &Path) -> Result<(Value, String), V2Error> {
    let (raw_path, wanted) = parse_target(args)?;
    let file = canonical_file(root, &raw_path)?;
    let shown = display_path(root, &file);
    let language = lang::detect_lang(&file.to_string_lossy()).ok_or_else(|| {
        V2Error::eparam(
            "q.unit supports JavaScript, TypeScript, TSX, Python, Rust, Go, Java, and C#",
            "choose a supported source file",
        )
    })?;
    if !matches!(
        language,
        "javascript" | "typescript" | "tsx" | "python" | "rust" | "go" | "java" | "c_sharp"
    ) {
        return Err(V2Error::eparam(
            "q.unit supports JavaScript, TypeScript, TSX, Python, Rust, Go, Java, and C#",
            "choose a supported source file",
        ));
    }
    let parsed = crate::source_index::load(&file, language)?;
    let source = parsed.source.as_str();
    let revision = parsed.revision.as_str();
    let tree = &parsed.tree;
    let partial = parsed.partial;
    let symbols = &parsed.symbols;
    let deep = args.get("deep").and_then(Value::as_bool).unwrap_or(false);
    if args.get("deep").is_some_and(|value| !value.is_boolean()) {
        return Err(V2Error::eparam(
            "q.unit deep must be a boolean",
            "use true or false",
        ));
    }
    let snippet_table = snippet_context(args)?.map(|n| Snippets::new(&source, n));
    let snippets = snippet_table.as_ref();
    let short_wanted = wanted.as_deref().map(|name| {
        name.rsplit(['.', ':'])
            .find(|part| !part.is_empty())
            .unwrap_or(name)
    });
    let (functions, function_walk_truncated) =
        collect_static_functions(tree.root_node(), &source, deep, short_wanted);
    let mut flat_symbols = Vec::new();
    flatten_symbols(&symbols, &mut flat_symbols);
    let (module_imports, module_exports, module_truncated) = if wanted.is_none() {
        module_edges(tree.root_node(), &source)
    } else {
        Default::default()
    };
    let mut rows = Vec::new();
    let candidate_truncated = function_walk_truncated || functions.len() > UNIT_RESULT_CAP;
    let (module_facts, module_facts_truncated) = if wanted.is_none() {
        syntax_facts(tree.root_node(), &source, false, None)
    } else {
        (Value::Null, false)
    };
    if wanted.is_none() {
        rows.push(json!({
            "path":shown,"name":"<module>","qualifiedName":"<module>","kind":"module",
            "startLine":1,"endLine":source.lines().count().max(1),
            "bindings":module_facts["bindings"],"imports":module_imports,"exports":module_exports,
            "revision":revision,"evidence":"static_syntax","factsTruncated":module_facts_truncated
        }));
    }
    for function in functions.into_iter().take(UNIT_RESULT_CAP) {
        let node = function.node;
        let (start, end) = line_range(node);
        let qualified = flat_symbols
            .iter()
            .filter(|symbol| {
                matches!(symbol.kind.as_str(), "function" | "method")
                    && symbol.name == function.name
                    && symbol.start_line as usize == start
            })
            .min_by_key(|symbol| symbol.end_line.saturating_sub(symbol.start_line));
        let symbol = if let Some(symbol) = qualified {
            (*symbol).clone()
        } else {
            Symbol {
                name: function.name.clone(),
                qualified_name: function.name.clone(),
                kind: if matches!(
                    node.kind(),
                    "method_definition" | "method_declaration" | "constructor_declaration"
                ) {
                    "method".into()
                } else {
                    "function".into()
                },
                start_line: start as u32,
                end_line: end as u32,
                start_offset: node.start_byte() as u32,
                end_offset: node.end_byte() as u32,
                children: Vec::new(),
                comment_start_line: None,
                comment_start_offset: None,
                shared_declaration: None,
                list_member: None,
            }
        };
        if let Some(wanted) = wanted.as_deref() {
            let normalized = wanted.replace("::", ".");
            if symbol.name != wanted
                && symbol.qualified_name != wanted
                && symbol.qualified_name.replace("::", ".") != normalized
            {
                continue;
            }
        }
        let params = node.child_by_field_name("parameters").map(|parameters| {
            (0..parameters.named_child_count()).filter_map(|index| parameters.named_child(index))
                .filter(|child| child.kind() != "comment")
                .map(|child| json!({"text":source_text(child, &source, 220),"line":child.start_position().row + 1}))
                .collect::<Vec<_>>()
        }).unwrap_or_default();
        let (body, facts_truncated) = syntax_facts(node, &source, deep, snippets);
        let mut row = json!({
            "path":shown,"name":symbol.name,"qualifiedName":symbol.qualified_name,"kind":symbol.kind,
            "startLine":start,"endLine":end,"column":node.start_position().column+1,"params":params,"bindings":body["bindings"],
            "calls":body["calls"],"writes":body["writes"],"returns":body["returns"],
            "revision":revision,"nested":function.nested,
            "evidence":"static_syntax","semantics":"writes are static source locations, not execution counts or final values",
            "factsTruncated":facts_truncated
        });
        if let Some(context) = snippets {
            row["snippet"] = json!(context.render(node));
        }
        rows.push(row);
    }
    if wanted.is_some() && rows.is_empty() {
        return Err(V2Error::eparam(
            format!(
                "q.unit could not find static definition {:?} in {shown}",
                wanted.as_deref().unwrap_or("")
            ),
            "use an exact function or method name from forge_query symbols",
        ));
    }
    let incomplete = partial
        || candidate_truncated
        || module_truncated
        || (wanted.is_none() && module_facts_truncated)
        || rows.iter().any(|row| row["factsTruncated"] == true);
    let mut notes = vec![json!("q.unit reports syntax structure only. Calls, bindings, writes, and returns do not establish runtime execution or final values.")];
    if partial {
        notes.push(json!(
            "source has parse errors; the static structure may be incomplete"
        ));
    }
    if candidate_truncated || rows.iter().any(|row| row["factsTruncated"] == true) {
        notes.push(json!(
            "static unit/fact limits were reached; narrow the target or query a specific symbol"
        ));
    }
    if module_truncated {
        notes.push(json!("module import/export scan reached its syntax budget"));
    }
    Ok((
        json!({"items":rows,"count":rows.len(),"complete":!incomplete,"semanticComplete":false,"notes":notes}),
        format!("{} static unit(s) from {shown}", rows.len()),
    ))
}

fn max_arg(args: &Value, key: &str, default: usize, cap: usize) -> Result<usize, V2Error> {
    match args.get(key) {
        None => Ok(default),
        Some(value) => value
            .as_u64()
            .filter(|n| *n > 0 && *n as usize <= cap)
            .map(|n| n as usize)
            .ok_or_else(|| {
                V2Error::eparam(
                    format!("{key} must be from 1 to {cap}"),
                    "reduce the requested scan limit",
                )
            }),
    }
}

fn caller_target(args: &Value, root: &Path) -> Result<(String, String), V2Error> {
    if let Some(target) = arg_string(args, "target") {
        if let Some((path, symbol)) = target.split_once('#') {
            if path.trim().is_empty() || symbol.trim().is_empty() {
                return Err(V2Error::eparam(
                    "q.unitCallers target must be file#symbol",
                    "pass an exact target definition",
                ));
            }
            let file = canonical_file(root, path.trim())?;
            return Ok((display_path(root, &file), symbol.trim().to_string()));
        }
    }
    let path = arg_string(args, "path").ok_or_else(|| {
        V2Error::eparam(
            "q.unitCallers requires path and symbol",
            r#"pass a file and symbol, e.g. unitCallers("a.ts#render")"#,
        )
    })?;
    let symbol = arg_string(args, "symbol").ok_or_else(|| {
        V2Error::eparam(
            "q.unitCallers requires a symbol",
            "pass an exact function or method name",
        )
    })?;
    let file = canonical_file(root, path)?;
    Ok((display_path(root, &file), symbol.to_string()))
}

fn test_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let normalized = format!("/{lower}");
    normalized.contains("/test/")
        || normalized.contains("/tests/")
        || normalized.contains("/__tests__/")
        || lower.starts_with("test_")
        || lower.contains("/test_")
        || lower.ends_with("_test.rs")
        || lower.ends_with("_test.py")
        || [
            ".test.ts",
            ".test.tsx",
            ".test.js",
            ".spec.ts",
            ".spec.tsx",
            ".spec.js",
        ]
        .iter()
        .any(|suffix| lower.ends_with(suffix))
}

/// Collect literal module paths from import and re-export syntax. These paths
/// are only used to rank call candidates after matching, never to claim that a
/// local name is bound to the requested symbol.
fn static_import_spec(node: Node<'_>, source: &str) -> Option<(String, bool)> {
    let reexport = matches!(node.kind(), "export_statement" | "export_declaration");
    let raw = match node.kind() {
        "import_statement" | "export_statement" | "export_declaration" => node
            .child_by_field_name("source")
            .or_else(|| node.child_by_field_name("path")),
        "import_from_statement" => node.child_by_field_name("module_name"),
        _ => return None,
    }?;
    let raw = source.get(raw.start_byte()..raw.end_byte())?.trim();
    let spec = raw
        .strip_prefix(['\'', '"'])
        .and_then(|value| value.strip_suffix(['\'', '"']))
        .unwrap_or(raw);
    (!spec.is_empty() && spec.len() <= 512 && !spec.contains(['\n', '\r']))
        .then(|| (spec.to_string(), reexport))
}

fn import_relation(direct: bool, reexport: bool, complete: bool) -> (&'static str, bool) {
    if direct {
        ("direct", complete)
    } else if reexport {
        ("reexport", complete)
    } else if complete {
        ("lexical_only", true)
    } else {
        ("unknown", false)
    }
}

fn import_relation_rank(relation: &str) -> u8 {
    match relation {
        "direct" => 0,
        "reexport" => 1,
        "same_file" => 2,
        "lexical_only" => 3,
        _ => 4,
    }
}

fn retain_ranked_call(
    groups: &mut [Vec<Value>; 5],
    count: &mut usize,
    candidate: Value,
    limit: usize,
) -> bool {
    let rank = candidate
        .get("importRelation")
        .and_then(Value::as_str)
        .map(import_relation_rank)
        .unwrap_or(3) as usize;
    if *count < limit {
        groups[rank].push(candidate);
        *count += 1;
        return false;
    }
    if let Some(worst) = ((rank + 1)..groups.len())
        .rev()
        .find(|index| !groups[*index].is_empty())
    {
        groups[worst].pop();
        groups[rank].push(candidate);
    }
    true
}

fn unit_callers(args: &Value, root: &Path) -> Result<(Value, String), V2Error> {
    let (target_file, target_symbol) = caller_target(args, root)?;
    let target_absolute = canonical_file(root, &target_file)?;
    let short = target_symbol
        .rsplit(['.', ':'])
        .find(|part| !part.is_empty())
        .unwrap_or(&target_symbol);
    let include_tests = args
        .get("includeTests")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if args
        .get("includeTests")
        .is_some_and(|value| !value.is_boolean())
    {
        return Err(V2Error::eparam(
            "includeTests must be a boolean",
            "use true or false",
        ));
    }
    let max_files = max_arg(args, "maxFiles", 200, CALLER_FILE_CAP)?;
    let max_calls = max_arg(args, "maxCalls", 500, CALLER_RESULT_CAP)?;
    let snippets = snippet_context(args)?;
    if args.get("files").is_some_and(|value| !value.is_array()) {
        return Err(V2Error::eparam(
            "q.unitCallers files must be an array",
            "pass source file paths",
        ));
    }
    if args
        .get("files")
        .and_then(Value::as_array)
        .is_some_and(|files| files.len() > CALLER_FILE_CAP)
    {
        return Err(V2Error::eparam(
            "q.unitCallers files exceeds the 5000-path cap",
            "pass a narrower file list",
        ));
    }
    let (mut paths, walk_truncated, walk_errors) =
        if let Some(files) = args.get("files").and_then(Value::as_array) {
            (
                files
                    .iter()
                    .map(|value| {
                        value.as_str().ok_or_else(|| {
                            V2Error::eparam(
                                "q.unitCallers files must contain paths",
                                "pass source file paths",
                            )
                        })
                    })
                    .map(|value| {
                        canonical_file(root, value?).map(|path| path.to_string_lossy().into_owned())
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                false,
                0,
            )
        } else {
            let walked = crate::candidates::collect(&root.to_string_lossy());
            (
                walked
                    .files
                    .into_iter()
                    .map(|path| root.join(path).to_string_lossy().into_owned())
                    .collect(),
                walked.truncated,
                walked.walk_errors,
            )
        };
    paths.sort();
    paths.dedup();
    paths.retain(|path| {
        let shown = display_path(root, Path::new(path));
        let supported = lang::detect_lang(path).is_some_and(|language| {
            matches!(
                language,
                "javascript" | "typescript" | "tsx" | "python" | "rust" | "go" | "java" | "c_sharp"
            )
        });
        supported && (include_tests || !test_path(&shown))
    });
    let source_truncated = paths.len() > max_files;
    paths.truncate(max_files);
    let (mut ranked_calls, mut retained_candidates) =
        (std::array::from_fn::<_, 5, _>(|_| Vec::new()), 0usize);
    let (mut parse_errors, mut skipped, mut node_limited) = (0usize, 0usize, 0usize);
    let mut processed = 0usize;
    let mut matched_candidates = 0usize;
    let mut call_limit_hit = false;
    let mut candidate_cap_hit = false;
    let normalized_target = target_symbol.replace("::", ".");
    let owner=normalized_target.split('.').next().unwrap_or(&normalized_target);
    let mut resolver=Resolver::new(root,Some(target_absolute.clone()),&paths);
    let mut limited_bindings=0usize;
    for path in &paths {
        let shown = display_path(root, Path::new(path));
        let language = lang::detect_lang(path).expect("paths were filtered to supported languages");
        let parsed = match crate::source_index::load(Path::new(path), language) {
            Ok(source) => source,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let source = parsed.source.as_str();
        let revision = parsed.revision.as_str();
        let tree = &parsed.tree;
        processed += 1;
        if parsed.partial {
            parse_errors += 1;
        }
        let same_file =
            Path::new(path).canonicalize().ok().as_deref() == Some(target_absolute.as_path());
        let supports_import_paths =
            matches!(language, "javascript" | "typescript" | "tsx" | "python");
        let js=bindings::is_js(language);
        let imports=if js && !same_file && owner==short && !parsed.partial {
            Bindings::build(tree.root_node(),source,Path::new(path),owner,&mut resolver)
        } else {Bindings::default()};
        limited_bindings+=usize::from(imports.incomplete);
        let (mut direct_import, mut reexport_import) = (false, false);
        let mut file_calls = Vec::new();
        let walked_nodes = walk_tree(tree.root_node(), 200_000, |node| {
            if supports_import_paths && !js {
                if let Some((spec, is_reexport)) = static_import_spec(node, &source) {
                    if resolver.modules.python(Path::new(path), &spec).as_ref() == Some(&target_absolute) {
                        if is_reexport {
                            reexport_import = true;
                        } else {
                            direct_import = true;
                        }
                    }
                }
            }
            if call_kind(node.kind()) {
                let callee = call_name(node, &source);
                let normalized = callee.replace("::", ".");
                let last = normalized.rsplit('.').next().unwrap_or(&normalized);
                let identifier=callee_node(node).and_then(|function|match function.kind() {
                    "member_expression"=>function.child_by_field_name("property"),
                    "identifier"=>Some(function),
                    _=>None,
                });
                let binding=match identifier.map(|n|imports.classify(n,source,short)) {
                    Some(Match::Bound(evidence))=>Some(evidence),
                    Some(Match::Shadowed)=>return Visit::Continue,
                    _=>None,
                };
                if binding.is_some() || normalized == normalized_target || last == short {
                    if matched_candidates >= CALLER_RESULT_CAP {
                        candidate_cap_hit = true;
                        return Visit::Stop;
                    }
                    matched_candidates += 1;
                    let qualified_match = normalized == normalized_target;
                    if file_calls.len() < max_calls {
                        file_calls.push((node, callee, qualified_match,binding));
                    }
                }
            }
            Visit::Continue
        });
        if !walked_nodes && !candidate_cap_hit {
            node_limited += 1;
        }
        let import_scan_complete = supports_import_paths && walked_nodes && !parsed.partial && !imports.incomplete && !resolver.limited;
        let (relation, relation_complete) = if same_file {
            ("same_file", true)
        } else {
            import_relation(direct_import, reexport_import, import_scan_complete)
        };
        let mut snippet_table = None;
        for (node, callee, qualified_match,binding) in file_calls {
            let relation=binding.as_ref().map(|item|item.relation).unwrap_or(relation);
            if matched_candidates > max_calls {
                call_limit_hit = true;
            }
            let rank = import_relation_rank(relation) as usize;
            if retained_candidates == max_calls
                && ranked_calls[rank + 1..].iter().all(Vec::is_empty)
            {
                continue;
            }
            let (line, _) = line_range(node);
            let mut row = json!({
                "path":shown,"line":line,"column":node.start_position().column + 1,
                "callee":callee,"text":source_text(node, &source, 320),"revision":revision,
                "target":{"file":target_file,"symbol":target_symbol},
                "match":if let Some(e)=&binding {if e.namespace {"namespace"} else if callee!=short {"import_alias"} else {"named_import"}} else if qualified_match {"qualified_name"} else {"short_name"},
                "importRelation":relation,
                "importScanComplete":relation_complete,
                "evidence":if binding.is_some() {"import_binding"} else {"static_candidate"},
                "confidence":if binding.is_some() {"likely"} else {"candidate"}
            });
            if let Some(e)=binding {row["importLine"]=json!(e.line);}
            if let Some(context) = snippets {
                row["snippet"] = json!(snippet_table
                    .get_or_insert_with(|| Snippets::new(&source, context))
                    .render(node));
            }
            call_limit_hit |=
                retain_ranked_call(&mut ranked_calls, &mut retained_candidates, row, max_calls);
        }
        if candidate_cap_hit {
            break;
        }
    }
    let mut calls = Vec::with_capacity(retained_candidates);
    for group in ranked_calls {
        calls.extend(group);
    }
    call_limit_hit |= candidate_cap_hit;
    let truncated = source_truncated || walk_truncated || call_limit_hit || node_limited > 0 || limited_bindings>0 || resolver.limited;
    let scan_complete = !truncated && walk_errors == 0 && parse_errors == 0 && skipped == 0;
    let notes = vec![
        json!("JS/TS import_binding links a local declaration to a workspace module. Dynamic dispatch and unscanned re-exports remain unknown."),
        json!(format!("scanned {processed} supported source file(s); {parse_errors} had parse errors; {skipped} were unreadable; {node_limited} hit the syntax-node cap; the candidate walk reported {walk_errors} errors")),
    ];
    let value = json!({"calls":calls,"count":calls.len(),"truncated":truncated,"scanComplete":scan_complete,"coverage":{"scannedFiles":processed,"parseErrors":parse_errors,"unreadableFiles":skipped,"nodeLimitFiles":node_limited,"walkErrors":walk_errors,"walkTruncated":walk_truncated,"fileTruncated":source_truncated,"callLimitHit":call_limit_hit,"bindingLimitFiles":limited_bindings,"moduleLimitHit":resolver.limited},"complete":scan_complete,"semanticComplete":false,"notes":notes});
    Ok((
        value,
        format!(
            "{} static call candidate(s) across {processed} source file(s)",
            calls.len()
        ),
    ))
}

fn property_node(node: Node<'_>, source: &str) -> Option<(String, Option<String>)> {
    let (field, object_field, static_index) = match node.kind() {
        "member_expression" => ("property", Some("object"), false),
        "attribute" => ("attribute", Some("object"), false),
        "field_expression" => ("field", Some("value"), false),
        "subscript_expression" => ("index", Some("value"), true),
        "subscript" => ("subscript", Some("value"), true),
        _ => return None,
    };
    let property = node.child_by_field_name(field).or_else(|| {
        (0..node.named_child_count())
            .filter_map(|i| node.named_child(i))
            .last()
    })?;
    let raw = source
        .get(property.start_byte()..property.end_byte())?
        .trim();
    let name = if static_index {
        static_string_property(raw)?
    } else {
        raw.to_string()
    };
    let object = object_field
        .and_then(|key| node.child_by_field_name(key))
        .and_then(|child| source.get(child.start_byte()..child.end_byte()))
        .map(str::trim)
        .map(str::to_string);
    Some((name, object))
}

fn static_string_property(raw: &str) -> Option<String> {
    let quote = raw.chars().next()?;
    if !matches!(quote, '\'' | '"' | '`') || !raw.ends_with(quote) || raw.len() < 2 {
        return None;
    }
    let value = &raw[1..raw.len() - 1];
    if value.contains('\\') || (quote == '`' && value.contains("${")) {
        return None;
    }
    Some(value.to_string())
}

fn is_inside(outer: Node<'_>, inner: Node<'_>) -> bool {
    outer.start_byte() <= inner.start_byte() && outer.end_byte() >= inner.end_byte()
}

/// Property key in a JS/TS object pattern, together with the initializer when
/// this is a local destructuring source. A parameter pattern has no local
/// source expression and remains a consumer candidate with unknown identity.
fn destructured_property(node: Node<'_>, source: &str) -> Option<(String, Option<String>, bool)> {
    let key = match node.kind() {
        "shorthand_property_identifier_pattern" => node,
        "property_identifier"
            if node
                .parent()
                .is_some_and(|parent| parent.kind() == "pair_pattern")
                && node
                    .parent()
                    .and_then(|parent| parent.child_by_field_name("key"))
                    .is_some_and(|key| key.id() == node.id()) =>
        {
            node
        }
        "string" | "string_fragment"
            if node
                .parent()
                .is_some_and(|parent| parent.kind() == "pair_pattern")
                && node
                    .parent()
                    .and_then(|parent| parent.child_by_field_name("key"))
                    .is_some_and(|key| key.id() == node.id()) =>
        {
            node
        }
        _ => return None,
    };
    let mut parent = key.parent();
    let mut pattern = None;
    while let Some(current) = parent {
        if current.kind() == "object_pattern" {
            pattern = Some(current);
            break;
        }
        if matches!(
            current.kind(),
            "function_declaration" | "function_expression" | "arrow_function"
        ) {
            break;
        }
        parent = current.parent();
    }
    let pattern = pattern?;
    let raw = source.get(key.start_byte()..key.end_byte())?.trim();
    let property = if raw.starts_with(['\'', '"']) && raw.len() >= 2 {
        if raw[1..raw.len() - 1].contains('\\') {
            return None;
        }
        raw[1..raw.len() - 1].to_string()
    } else {
        raw.to_string()
    };
    if property.is_empty() {
        return None;
    }
    let mut ancestor = pattern.parent();
    while let Some(current) = ancestor {
        if matches!(
            current.kind(),
            "variable_declarator" | "assignment_expression"
        ) {
            let pattern_is_left = current
                .child_by_field_name("name")
                .or_else(|| current.child_by_field_name("left"))
                .is_some_and(|left| is_inside(left, pattern));
            if pattern_is_left {
                let value = current
                    .child_by_field_name("value")
                    .or_else(|| current.child_by_field_name("right"))
                    .and_then(|value| source.get(value.start_byte()..value.end_byte()))
                    .map(|value| value.trim().to_string());
                return Some((property, value, true));
            }
        }
        if matches!(
            current.kind(),
            "formal_parameters" | "parameters" | "required_parameter" | "optional_parameter"
        ) {
            return Some((property, None, false));
        }
        if matches!(
            current.kind(),
            "statement_block" | "program" | "module" | "class_body"
        ) {
            break;
        }
        ancestor = current.parent();
    }
    Some((property, None, false))
}

fn has_property(node: Node<'_>, source: &str, property: &str) -> bool {
    if let Some((name, _)) = property_node(node, source) {
        return name == property;
    }
    if matches!(
        node.kind(),
        "pair" | "property_assignment" | "field_initializer"
    ) {
        return node
            .child_by_field_name("key")
            .or_else(|| node.child_by_field_name("name"))
            .and_then(|key| source.get(key.start_byte()..key.end_byte()))
            .is_some_and(|key| key.trim().trim_matches(['\'', '"', '`']) == property);
    }
    false
}

fn presence_check(node: Node<'_>, source: &str, property: &str) -> bool {
    let text = source.get(node.start_byte()..node.end_byte()).unwrap_or("");
    let quoted =
        text.contains(&format!("'{property}'")) || text.contains(&format!("\"{property}\""));
    let identifier = text
        .split(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == '$'))
        .any(|part| part == property);
    let compares_presence = (text.contains("!==") || text.contains("==") || text.contains("!="))
        && (text.contains("undefined") || text.contains("null"));
    (matches!(node.kind(), "binary_expression" | "comparison_operator")
        && text.contains(" in ")
        && identifier)
        || (node.kind() == "binary_expression" && compares_presence && identifier)
        || (call_kind(node.kind())
            && (text.contains("hasOwn")
                || text.contains("hasOwnProperty")
                || text.contains("hasattr"))
            && quoted)
}

fn slice_position(args: &Value) -> Result<(String, usize), V2Error> {
    let entry = arg_string(args, "entry")
        .or_else(|| arg_string(args, "target"))
        .ok_or_else(|| {
            V2Error::eparam(
                "q.slice requires entry",
                "pass file:line or {entry,line|offset}",
            )
        })?;
    let mut path = entry;
    let mut line = args.get("line").and_then(Value::as_u64).map(|n| n as usize);
    if line.is_none() && args.get("offset").and_then(Value::as_u64).is_none() {
        if let Some((before, after)) = entry.rsplit_once(':') {
            if let Ok(parsed) = after.parse::<usize>() {
                path = before;
                line = Some(parsed);
            }
        }
    }
    if path.is_empty() {
        return Err(V2Error::eparam(
            "q.slice entry path is empty",
            "pass a source file path",
        ));
    }
    if line == Some(0) {
        return Err(V2Error::eparam(
            "q.slice line numbers start at 1",
            "pass a positive line number",
        ));
    }
    let offset = args
        .get("offset")
        .and_then(Value::as_u64)
        .map(|value| value as usize);
    if offset.is_some() && (line.is_some() || args.get("col").is_some_and(|value| !value.is_null()))
    {
        return Err(V2Error::eparam(
            "q.slice offset cannot be combined with line or col",
            "pass offset alone or use line with optional col",
        ));
    }
    if line.is_none() && offset.is_none() {
        return Err(V2Error::eparam(
            "q.slice requires line or offset",
            "pass a 1-based line or 0-based UTF-8 byte offset",
        ));
    }
    let _column = match args.get("col") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_u64().filter(|n| *n > 0).ok_or_else(|| {
            V2Error::eparam(
                "q.slice col must be a positive integer",
                "pass a 1-based column",
            )
        })? as usize),
    };
    Ok((path.to_string(), line.unwrap_or(0)))
}

fn slice(args: &Value, root: &Path) -> Result<(Value, String), V2Error> {
    let (raw_entry, requested_line) = slice_position(args)?;
    let entry_file = canonical_file(root, &raw_entry)?;
    let entry_path = display_path(root, &entry_file);
    let language = lang::detect_lang(&entry_file.to_string_lossy()).ok_or_else(|| {
        V2Error::eparam(
            "q.slice supports JavaScript, TypeScript, TSX, and Python consumers",
            "choose a JS, TS, or Python entry file",
        )
    })?;
    if !matches!(language, "javascript" | "typescript" | "tsx" | "python") {
        return Err(V2Error::eparam(
            "q.slice supports JavaScript, TypeScript, TSX, and Python consumers",
            "choose a JS, TS, or Python entry file",
        ));
    }
    let entry_parsed = crate::source_index::load(&entry_file, language)?;
    let entry_source = entry_parsed.source.as_str();
    let entry_offset = if let Some(offset) = args.get("offset").and_then(Value::as_u64) {
        usize::try_from(offset).unwrap_or(usize::MAX)
    } else {
        let line = requested_line;
        let line_start = entry_source
            .split_inclusive('\n')
            .take(line.saturating_sub(1))
            .map(str::len)
            .sum::<usize>();
        let column = args
            .get("col")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .saturating_sub(1) as usize;
        let line_text = entry_source
            .split('\n')
            .nth(line.saturating_sub(1))
            .unwrap_or("");
        let column_byte = if column == 0 {
            0
        } else {
            line_text
                .char_indices()
                .nth(column)
                .map(|(byte, _)| byte)
                .unwrap_or(line_text.len())
        };
        line_start.saturating_add(column_byte)
    };
    if entry_offset > entry_source.len() {
        return Err(V2Error::eparam(
            "q.slice position is beyond the source file",
            "check line, col, or offset",
        ));
    }
    let requested_prop = arg_string(args, "prop").map(str::to_string);
    let mut accesses = Vec::new();
    let entry_walk_complete = walk_tree(entry_parsed.tree.root_node(), 200_000, |node| {
        let (start, end) = line_range(node);
        let on_position = if args.get("offset").and_then(Value::as_u64).is_some() {
            node.start_byte() <= entry_offset && node.end_byte() >= entry_offset
        } else if args.get("col").and_then(Value::as_u64).is_some() {
            requested_line == start
                && node.start_byte() <= entry_offset
                && node.end_byte() >= entry_offset
        } else {
            requested_line >= start && requested_line <= end
        };
        if on_position {
            if let Some((prop, object)) = property_node(node, &entry_source) {
                if requested_prop.as_ref().is_none_or(|wanted| wanted == &prop) {
                    accesses.push((node, prop, object));
                }
            }
            if let Some((prop, object, _)) = destructured_property(node, &entry_source) {
                if requested_prop.as_ref().is_none_or(|wanted| wanted == &prop) {
                    accesses.push((node, prop, object));
                }
            }
        }
        Visit::Continue
    });
    accesses.sort_by_key(|(node, _, _)| node.end_byte().saturating_sub(node.start_byte()));
    let inferred_prop = requested_prop
        .or_else(|| accesses.first().map(|(_, prop, _)| prop.clone()))
        .ok_or_else(|| {
            V2Error::eparam(
                "q.slice could not identify a property access at entry",
                "pass prop or choose a consumer line that accesses the field",
            )
        })?;
    let entry_node = accesses
        .iter()
        .find(|(_, prop, _)| *prop == inferred_prop)
        .map(|(node, _, _)| *node);
    let entry_line = entry_node
        .map(|node| node.start_position().row + 1)
        .or_else(|| args.get("line").and_then(Value::as_u64).map(|n| n as usize))
        .unwrap_or(requested_line);
    let entry_object = accesses
        .iter()
        .find(|(_, prop, _)| *prop == inferred_prop)
        .and_then(|(_, _, object)| object.clone());
    let max_evidence = max_arg(args, "budget", 200, 2_000)?;
    if args.get("files").is_some_and(|value| !value.is_array()) {
        return Err(V2Error::eparam(
            "q.slice files must be an array",
            "pass project-relative source file paths",
        ));
    }
    if args
        .get("files")
        .and_then(Value::as_array)
        .is_some_and(|files| files.len() > 1_000)
    {
        return Err(V2Error::eparam(
            "q.slice files exceeds the 1000-path cap",
            "pass a narrower file list",
        ));
    }
    let explicit_files = args.get("files").and_then(Value::as_array);
    let (mut files, walk_truncated) = if let Some(explicit) = explicit_files {
        let mut values = vec![entry_file.to_string_lossy().into_owned()];
        for value in explicit {
            let raw = value.as_str().ok_or_else(|| {
                V2Error::eparam(
                    "q.slice files must contain paths",
                    "pass project-relative source paths",
                )
            })?;
            values.push(canonical_file(root, raw)?.to_string_lossy().into_owned());
        }
        (values, false)
    } else {
        let walked = crate::candidates::collect(&root.to_string_lossy());
        (
            walked
                .files
                .into_iter()
                .map(|path| root.join(path).to_string_lossy().into_owned())
                .collect(),
            walked.truncated || walked.walk_errors > 0,
        )
    };
    files.sort();
    files.dedup();
    let file_cap = max_arg(args, "maxFiles", 128, 1_000)?;
    let file_truncated = files.len() > file_cap;
    files.truncate(file_cap);
    let (mut evidence, mut parse_errors, mut unreadable, mut scanned) =
        (Vec::new(), 0usize, 0usize, 0usize);
    let mut entry_partial = entry_parsed.partial || !entry_walk_complete;
    let entry_absolute = entry_file.to_string_lossy().into_owned();
    let mut node_limited = 0usize;
    for file in &files {
        let shown = display_path(root, Path::new(file));
        let Some(file_lang) = lang::detect_lang(file)
            .filter(|language| matches!(*language, "javascript" | "typescript" | "tsx" | "python"))
        else {
            continue;
        };
        let parsed = if file == &entry_absolute {
            std::sync::Arc::clone(&entry_parsed)
        } else {
            match crate::source_index::load(Path::new(file), file_lang) {
                Ok(parsed) => parsed,
                Err(_) => {
                    unreadable += 1;
                    continue;
                }
            }
        };
        let source = parsed.source.as_str();
        let revision = parsed.revision.as_str();
        if !source.contains(&inferred_prop) {
            continue;
        }
        let tree = &parsed.tree;
        scanned += 1;
        if shown == entry_path {
            entry_partial |= parsed.partial;
        }
        if parsed.partial {
            parse_errors += 1;
        }
        let walked_nodes = walk_tree(tree.root_node(), 200_000, |node| {
            let mut role = None;
            let mut object = None;
            let destructured = destructured_property(node, &source)
                .filter(|(property, _, _)| property == &inferred_prop);
            let presence = presence_check(node, &source, &inferred_prop)
                || node
                    .parent()
                    .is_some_and(|parent| presence_check(parent, &source, &inferred_prop));
            if has_property(node, &source, &inferred_prop) || presence || destructured.is_some() {
                if let Some((_, found_object)) = property_node(node, &source) {
                    object = found_object;
                }
                if let Some((_, found_object, _)) = &destructured {
                    object = found_object.clone();
                }
                let parent = node.parent();
                let parent_text = parent
                    .map(|parent| source_text(parent, &source, 600))
                    .unwrap_or_default();
                if let Some((_, _, is_source)) = destructured {
                    role = Some(if is_source { "source" } else { "consumer" });
                } else if presence
                    || parent.is_some_and(|parent| {
                        parent.kind() == "binary_expression" && parent_text.contains(" in ")
                    })
                    || parent_text.contains("hasOwnProperty")
                    || parent_text.contains("hasOwn(")
                {
                    role = Some("presence");
                } else if parent.is_some_and(|parent| {
                    matches!(
                        node.kind(),
                        "pair" | "property_assignment" | "field_initializer"
                    ) || matches!(
                        parent.kind(),
                        "pair" | "property_assignment" | "field_initializer"
                    )
                }) || parent.is_some_and(|parent| {
                    matches!(
                        parent.kind(),
                        "assignment_expression" | "assignment" | "augmented_assignment"
                    ) && parent.child_by_field_name("left").is_some_and(|left| {
                        left.start_byte() <= node.start_byte() && left.end_byte() >= node.end_byte()
                    })
                }) {
                    role = Some("source");
                } else {
                    role = Some("consumer");
                }
            }
            if let Some(role) = role {
                let (start, _) = line_range(node);
                evidence.push(json!({"path":shown,"line":start,"column":node.start_position().column + 1,
                    "role":role,"property":inferred_prop,"object":object,
                    "receiverRelation":"unknown",
                    "text":source_text(node, &source, 320),"revision":revision,
                    "entry":shown == entry_path && start == entry_line,"evidence":"static_candidate"}));
                if evidence.len() > max_evidence {
                    return Visit::Stop;
                }
            }
            Visit::Continue
        });
        if !walked_nodes && evidence.len() <= max_evidence {
            node_limited += 1;
        }
        if evidence.len() > max_evidence {
            break;
        }
    }
    let found_presence = evidence.iter().any(|row| row["role"] == "presence");
    let found_source = evidence.iter().any(|row| row["role"] == "source");
    let evidence_truncated = evidence.len() > max_evidence;
    if evidence_truncated {
        evidence.truncate(max_evidence);
    }
    let complete = !walk_truncated
        && !file_truncated
        && !evidence_truncated
        && node_limited == 0
        && parse_errors == 0
        && unreadable == 0
        && !entry_partial;
    let statuses = json!({
        "presence":if found_presence {"candidate_observed"} else {"unknown"},
        "source":if found_source {"candidate_observed"} else {"unknown"},
        "stop":if walk_truncated || file_truncated || evidence_truncated || node_limited > 0 {"budget"} else if parse_errors > 0 || unreadable > 0 || !entry_walk_complete {"incomplete_source"} else {"static_boundary"},
        "meaning":"unknown means no static fact was established; it does not mean the field is absent"
    });
    let notes = vec![
        json!("q.slice follows static property syntax candidates. Aliases, computed keys, object identity, and interprocedural data flow may remain unresolved."),
        json!(format!("property {inferred_prop:?}; entry {entry_path}:{entry_line}; presence/source/stop statuses use unknown when evidence is not established")),
    ];
    let value = json!({"items":evidence,"count":evidence.len(),"property":inferred_prop,"entry":{"path":entry_path,"line":entry_line,"object":entry_object},
        "status":statuses,"coverage":{"scannedFiles":scanned,"parseErrors":parse_errors,"unreadableFiles":unreadable,"nodeLimitFiles":node_limited,"walkTruncated":walk_truncated,"fileTruncated":file_truncated,"evidenceTruncated":evidence_truncated},
        "scanComplete":complete,"complete":complete,"semanticComplete":false,"notes":notes});
    Ok((
        value,
        format!(
            "{} static field evidence row(s) for {inferred_prop}",
            evidence.len()
        ),
    ))
}

fn delimited_append(
    source: &str,
    node: Node<'_>,
    field_names: &[&str],
    value: &str,
    label: &str,
) -> Result<String, V2Error> {
    let parameters = field_names
        .iter()
        .find_map(|name| node.child_by_field_name(name))
        .ok_or_else(|| {
            V2Error::eparam(
                format!("selected syntax node has no parenthesized {label} list"),
                "select a call or definition with an explicit parameter list",
            )
        })?;
    let raw = source
        .get(parameters.start_byte()..parameters.end_byte())
        .ok_or_else(|| {
            V2Error::eparam("cannot read selected syntax range", "redo the static query")
        })?;
    if !raw.starts_with('(') || !raw.ends_with(')') || raw.len() < 2 {
        return Err(V2Error::eparam(
            format!("selected {label} list is not parenthesized"),
            "use an explicit parenthesized list",
        ));
    }
    let inside = &raw[1..raw.len() - 1];
    let trimmed = inside.trim();
    let appended = if trimmed.is_empty() {
        value.to_string()
    } else if trimmed.ends_with(',') {
        format!("{inside} {value}")
    } else {
        format!("{inside}, {value}")
    };
    Ok(format!("({appended})"))
}

/// Resolve rows against a single revision and syntax tree per file. The output
/// carries exact byte ranges in normalized UTF-8, so equal lines and multiple
/// calls on the same line never need textual rediscovery.
pub fn node_edits(
    rows: &[&Value],
    step: &Value,
    root: &Path,
    selector: Option<&str>,
    deep: bool,
) -> Result<(String, String, Vec<Value>), V2Error> {
    let raw_path = rows[0]["path"]
        .as_str()
        .ok_or_else(|| V2Error::eparam("missing node path", "select original syntax rows"))?;
    let file = canonical_file(root, raw_path)?;
    let language = lang::detect_lang(&file.to_string_lossy())
        .ok_or_else(|| V2Error::eparam("unsupported syntax", "select a supported file"))?;
    let parsed = crate::source_index::load(&file, language)?;
    let source = parsed.source.as_str();
    let revision = parsed.revision.as_str();
    let tree = &parsed.tree;
    let mut wanted = std::collections::HashMap::new();
    for row in rows {
        if row["revision"].as_str() != Some(revision) {
            return Err(V2Error::erev(
                format!("{raw_path} changed after the source query"),
                "rerun the static query",
            ));
        }
        let line = row
            .get("line")
            .or_else(|| row.get("startLine"))
            .and_then(Value::as_u64);
        let column = row["column"].as_u64();
        let (Some(line), Some(column)) = (line, column) else {
            return Err(V2Error::eparam(
                "expected a definition or caller with coordinates",
                "filter out module rows",
            ));
        };
        let key = (line as usize, column as usize, row["callee"].is_string());
        if wanted.insert(key, (*row, None)).is_some() {
            return Err(V2Error::eambig(
                "duplicate syntax coordinates",
                "select unique nodes",
            ));
        }
    }
    let mut ambiguous = false;
    let complete = walk_tree(tree.root_node(), 200_000, |node| {
        let call = call_kind(node.kind());
        if !call && !function_kind(node.kind()) {
            return Visit::Continue;
        }
        let pos = node.start_position();
        if let Some((row, selected)) = wanted.get_mut(&(pos.row + 1, pos.column + 1, call)) {
            let matches = if call {
                row["callee"] == call_name(node, &source)
            } else {
                row["name"].as_str() == declaration_name(node, &source).as_deref()
            };
            if matches && selected.replace(node).is_some() {
                ambiguous = true;
            }
        }
        Visit::Continue
    });
    if !complete || ambiguous || parsed.partial {
        return Err(V2Error::eambig(
            "ambiguous or incomplete syntax tree",
            "inspect the selected definition or call",
        ));
    }
    let mut edits = Vec::new();
    for (_, (_, selected)) in wanted {
        let node = selected
            .ok_or_else(|| V2Error::eambig("syntax node was not found", "rerun the query"))?;
        let node = select_child(node, selector, deep, &source)?;
        let replacement = change_node(&source, node, step)?;
        edits.push(
            json!({"nodeStart":node.start_byte(),"nodeEnd":node.end_byte(),"text":replacement}),
        );
    }
    edits.sort_by_key(|edit| edit["nodeStart"].as_u64());
    Ok((
        file.to_string_lossy().into_owned(),
        revision.to_string(),
        edits,
    ))
}

fn select_child<'a>(
    node: Node<'a>,
    selector: Option<&str>,
    deep: bool,
    source: &str,
) -> Result<Node<'a>, V2Error> {
    let Some(selector) = selector else {
        return Ok(node);
    };
    let invalid = || {
        V2Error::eparam(format!("invalid or missing stageEdit node {selector}"),"use param:N, call:N, arg:N:M, write:N, return:N or arg:M on a caller; indexes start at zero")
    };
    let parts = selector.split(':').collect::<Vec<_>>();
    let index = |s: &str| {
        s.parse::<usize>()
            .ok()
            .filter(|i| *i < UNIT_FACT_CAP)
            .ok_or_else(invalid)
    };
    let element = |parent: Node<'a>, field: &str, i: usize| {
        let list = parent.child_by_field_name(field).ok_or_else(invalid)?;
        (0..list.named_child_count())
            .filter_map(|j| list.named_child(j))
            .filter(|n| n.kind() != "comment")
            .nth(i)
            .ok_or_else(invalid)
    };
    if call_kind(node.kind()) {
        return match parts.as_slice() {
            ["arg", i] => element(node, "arguments", index(i)?),
            _ => Err(invalid()),
        };
    }
    let (kind, mut skip, arg) = match parts.as_slice() {
        ["param", i] => return element(node, "parameters", index(i)?),
        ["arg", i, j] => ("call", index(i)?, Some(index(j)?)),
        [kind @ ("call" | "write" | "return"), i] => (*kind, index(i)?, None),
        _ => return Err(invalid()),
    };
    let mut selected = None;
    walk_tree(node, 100_000, |current| {
        if current.id() != node.id() && function_kind(current.kind()) && !deep {
            return Visit::Prune;
        }
        let hit = match kind {
            "call" => call_kind(current.kind()) && !call_name(current, source).is_empty(),
            "write" => is_write(current),
            "return" => is_return(current),
            _ => false,
        };
        if hit {
            if skip > 0 {
                skip -= 1;
                return Visit::Continue;
            }
            selected = match kind {
                "write" => current
                    .child_by_field_name("right")
                    .or_else(|| current.child_by_field_name("value")),
                "return" => return_value(current),
                _ => Some(current),
            };
            return Visit::Stop;
        }
        Visit::Continue
    });
    let selected = selected.ok_or_else(invalid)?;
    if let Some(i) = arg {
        return element(selected, "arguments", i);
    }
    Ok(selected)
}

fn change_node(source: &str, node: Node<'_>, step: &Value) -> Result<String, V2Error> {
    let selected = &source[node.byte_range()];
    let is_call_row = call_kind(node.kind());
    let operation = step
        .as_object()
        .filter(|object| object.len() == 1)
        .and_then(|object| object.iter().next())
        .ok_or_else(|| {
            V2Error::eparam(
                "stageEdit step must choose one edit operation",
                "use replace, wrap, insertBefore, insertAfter, appendArg, or appendParam",
            )
        })?;
    let changed_node = match operation.0.as_str() {
        "replace" => operation
            .1
            .as_str()
            .ok_or_else(|| V2Error::eparam("replace must be text", "pass replacement text"))?
            .to_string(),
        "wrap" => {
            let pair = operation
                .1
                .as_array()
                .filter(|pair| pair.len() == 2)
                .ok_or_else(|| {
                    V2Error::eparam("wrap must be [prefix,suffix]", "pass two strings")
                })?;
            let prefix = pair[0].as_str().ok_or_else(|| {
                V2Error::eparam("wrap prefix must be text", "pass [prefix,suffix]")
            })?;
            let suffix = pair[1].as_str().ok_or_else(|| {
                V2Error::eparam("wrap suffix must be text", "pass [prefix,suffix]")
            })?;
            format!("{prefix}{selected}{suffix}")
        }
        "insertBefore" => format!(
            "{}{selected}",
            operation
                .1
                .as_str()
                .filter(|text| !text.is_empty())
                .ok_or_else(|| {
                    V2Error::eparam(
                        "insertBefore must be nonempty text",
                        "pass content to insert",
                    )
                })?
        ),
        "insertAfter" => format!(
            "{selected}{}",
            operation
                .1
                .as_str()
                .filter(|text| !text.is_empty())
                .ok_or_else(|| {
                    V2Error::eparam(
                        "insertAfter must be nonempty text",
                        "pass content to insert",
                    )
                })?
        ),
        "appendArg" => {
            let value = operation
                .1
                .as_str()
                .filter(|text| !text.trim().is_empty())
                .ok_or_else(|| {
                    V2Error::eparam(
                        "appendArg must be nonempty text",
                        "pass one argument expression",
                    )
                })?;
            if !is_call_row {
                return Err(V2Error::eparam(
                    "appendArg requires a call row",
                    "query unitCallers first",
                ));
            }
            let replacement = delimited_append(source, node, &["arguments"], value, "argument")?;
            let args = node.child_by_field_name("arguments").ok_or_else(|| {
                V2Error::eparam("call arguments are unresolved", "inspect the call syntax")
            })?;
            let start = args.start_byte().saturating_sub(node.start_byte());
            let end = args.end_byte().saturating_sub(node.start_byte());
            let mut updated = selected.to_string();
            updated.replace_range(start..end, &replacement);
            updated
        }
        "appendParam" => {
            let value = operation
                .1
                .as_str()
                .filter(|text| !text.trim().is_empty())
                .ok_or_else(|| {
                    V2Error::eparam(
                        "appendParam must be nonempty text",
                        "pass one parameter declaration",
                    )
                })?;
            if !function_kind(node.kind()) {
                return Err(V2Error::eparam(
                    "appendParam requires a definition row",
                    "query unit first",
                ));
            }
            let replacement = delimited_append(source, node, &["parameters"], value, "parameter")?;
            let params = node.child_by_field_name("parameters").ok_or_else(|| {
                V2Error::eparam(
                    "definition parameters are unresolved",
                    "inspect the definition syntax",
                )
            })?;
            let start = params.start_byte().saturating_sub(node.start_byte());
            let end = params.end_byte().saturating_sub(node.start_byte());
            let mut updated = selected.to_string();
            updated.replace_range(start..end, &replacement);
            updated
        }
        _ => {
            return Err(V2Error::eparam(
                "unsupported stageEdit operation",
                "use replace, wrap, insertBefore, insertAfter, appendArg, or appendParam",
            ))
        }
    };
    Ok(changed_node)
}

pub fn run(op: &str, args: &Value, root: &str) -> Result<(Value, String), V2Error> {
    let root = Path::new(root);
    if !root.is_absolute() {
        return Err(V2Error::eparam(
            "static query root must be absolute",
            "use the active workspace root",
        ));
    }
    let canonical_root = root.canonicalize().map_err(|e| {
        V2Error::eio(
            format!("cannot resolve workspace: {e}"),
            "check the workspace path",
        )
    })?;
    let root = canonical_root.as_path();
    match op {
        "unit" => unit(args, root),
        "unitCallers" => unit_callers(args, root),
        "slice" => slice(args, root),
        _ => Err(V2Error::eparam(
            "unsupported static query operation",
            "use unit or unitCallers",
        )),
    }
}

#[cfg(test)]
mod language_matrix_tests {
    use super::*;

    #[test]
    fn unit_callers_ranks_relative_import_evidence_before_lexical_candidates() {
        let root = std::env::temp_dir().join(format!(
            "forge-callers-import-rank-{}",
            crate::ledger::ticket_counter()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("target.ts"),
            "export function render() { return 1; }\n",
        )
        .unwrap();
        std::fs::write(root.join("a_lexical.ts"), "render();\n").unwrap();
        std::fs::write(
            root.join("z_direct.ts"),
            "import { render } from './target';\nrender();\n",
        )
        .unwrap();

        let (value, _) = run(
            "unitCallers",
            &json!({"target":"target.ts#render","maxCalls":1}),
            &root.to_string_lossy(),
        )
        .unwrap();
        assert_eq!(value["calls"].as_array().unwrap().len(), 1, "{value}");
        assert_eq!(value["calls"][0]["path"], "z_direct.ts", "{value}");
        assert_eq!(value["calls"][0]["importRelation"], "direct", "{value}");
        assert_eq!(value["scanComplete"], false, "the result was limited");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn slice_reports_object_destructuring_as_a_static_source() {
        let root = std::env::temp_dir().join(format!(
            "forge-slice-destructure-{}",
            crate::ledger::ticket_counter()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("sample.ts"),
            "const payload = { foo: 1 };\nconst { foo: local } = payload;\nconsole.log(payload.foo, local);\n",
        )
        .unwrap();

        let (value, _) = run(
            "slice",
            &json!({"entry":"sample.ts:2","prop":"foo","files":["sample.ts"]}),
            &root.to_string_lossy(),
        )
        .unwrap();
        assert_eq!(value["status"]["source"], "candidate_observed", "{value}");
        assert!(
            value["items"].as_array().unwrap().iter().any(|row| {
                row["entry"] == true && row["role"] == "source" && row["object"] == "payload"
            }),
            "{value}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn slice_reports_python_attributes_dictionary_keys_and_presence_checks() {
        let root = std::env::temp_dir().join(format!(
            "forge-slice-python-property-{}",
            crate::ledger::ticket_counter()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("sample.py"),
            "payload = {\"foo\": 1}\nvalue = payload.foo\nother = payload['foo']\nif 'foo' in payload:\n    print(other)\n",
        )
        .unwrap();

        let (value, _) = run(
            "slice",
            &json!({"entry":"sample.py:2","prop":"foo","files":["sample.py"]}),
            &root.to_string_lossy(),
        )
        .unwrap();
        assert_eq!(value["status"]["source"], "candidate_observed", "{value}");
        assert!(
            value["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| { row["role"] == "presence" && row["line"] == 4 }),
            "{value}"
        );
        assert!(
            value["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| { row["role"] == "consumer" && row["line"] == 3 }),
            "{value}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unit_extracts_go_java_and_csharp_callables() {
        let root = std::env::temp_dir().join(format!(
            "forge-unit-language-matrix-{}",
            crate::ledger::ticket_counter()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let cases = [
            (
                "sample.go",
                "package sample\nfunc RenderPanel(left int) int { return left }\n",
            ),
            (
                "Sample.java",
                "class Sample { int RenderPanel(int left) { return left; } }\n",
            ),
            (
                "Sample.cs",
                "class Sample { int RenderPanel(int left) { return left; } }\n",
            ),
        ];
        for (name, source) in cases {
            std::fs::write(root.join(name), source).unwrap();
            let (value, _) = run("unit", &json!({"target":name}), &root.to_string_lossy()).unwrap();
            assert!(
                value["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["name"] == "RenderPanel"),
                "{name}: {value}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
