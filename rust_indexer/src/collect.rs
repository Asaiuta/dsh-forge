//! Clean-room symbol collector for all eleven dsh-forge languages. This is a
//! faithful Rust port of the `Collector` traversal in src/ast.ts (MIT); no
//! ProjectForge (CC-BY-NC-SA) code is copied — tree-sitter only supplies the
//! parse tree, and every symbol is derived from that tree exactly as ast.ts
//! derives it.
//!
//! Node-API equivalence relied upon here:
//!   node.type              -> node.kind()
//!   node.children          -> child_count() / child(i)   (named AND anonymous)
//!   node.isNamed           -> is_named()
//!   node.childForFieldName -> child_by_field_name
//!   node.text              -> &src[start_byte()..end_byte()]
//!   node.startIndex/end    -> start_byte()/end_byte()
//!   node.startPosition.row -> start_position().row  (0-based -> +1 exported)
//!   node.id                -> node.id()             (sibling identity)

use crate::symbol::Symbol;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use tree_sitter::Node;

const MAX_SYNTAX_ERROR_SITES: usize = 2_048;
const MAX_SYNTAX_ERROR_HASH_BYTES: usize = 16 * 1024 * 1024;
// Bound the nested output (qualified names and recursive Symbol drop), not AST depth.
const MAX_SYMBOL_DEPTH: usize = 1_500;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SyntaxErrorSignature {
    kind_id: u16,
    pub missing: bool,
    content_sha256: [u8; 32],
}

#[derive(Clone, Debug)]
pub struct SyntaxErrorSite {
    pub signature: SyntaxErrorSignature,
    pub kind: String,
    pub row: u32,
    pub end_row: u32,
    pub column: u32,
}

#[derive(Clone, Debug)]
pub struct SyntaxErrorSet {
    pub sites: Vec<SyntaxErrorSite>,
    pub truncated: bool,
}

fn collect_syntax_error_sites(
    node: Node<'_>,
    source: &str,
    sites: &mut Vec<SyntaxErrorSite>,
    truncated: &mut bool,
    hashed_bytes: &mut usize,
) {
    if !node.has_error() || *truncated {
        return;
    }
    if node.is_error() || node.is_missing() {
        if sites.len() >= MAX_SYNTAX_ERROR_SITES {
            *truncated = true;
            return;
        }
        let range = node.byte_range();
        let bytes = source.as_bytes().get(range).unwrap_or_default();
        if bytes.len() > MAX_SYNTAX_ERROR_HASH_BYTES.saturating_sub(*hashed_bytes) {
            *truncated = true;
            return;
        }
        *hashed_bytes += bytes.len();
        let content_sha256 = Sha256::digest(bytes).into();
        let position = node.start_position();
        sites.push(SyntaxErrorSite {
            signature: SyntaxErrorSignature {
                kind_id: node.kind_id(),
                missing: node.is_missing(),
                content_sha256,
            },
            kind: node.kind().to_string(),
            row: position.row as u32,
            end_row: node.end_position().row as u32,
            column: position.column as u32,
        });
    }
    for index in 0..node.child_count() {
        if let Some(child) = node.child(index) {
            if child.has_error() {
                collect_syntax_error_sites(child, source, sites, truncated, hashed_bytes);
                if *truncated {
                    return;
                }
            }
        }
    }
}

fn syntax_error_set(root: Node<'_>, source: &str) -> SyntaxErrorSet {
    let mut sites = Vec::new();
    let mut truncated = false;
    let mut hashed_bytes = 0;
    collect_syntax_error_sites(root, source, &mut sites, &mut truncated, &mut hashed_bytes);
    SyntaxErrorSet { sites, truncated }
}

/// Return the error sites in `after` that cannot be paired with an identical
/// syntax-error signature from `before`. `None` means either scan exceeded its
/// bounded site budget, so the edit gate cannot safely prove there are no new
/// errors.
pub fn diff_syntax_errors(
    before: &SyntaxErrorSet,
    after: &SyntaxErrorSet,
) -> Option<Vec<SyntaxErrorSite>> {
    if before.truncated || after.truncated {
        return None;
    }
    let mut remaining = HashMap::<SyntaxErrorSignature, usize>::with_capacity(before.sites.len());
    for site in &before.sites {
        *remaining.entry(site.signature).or_default() += 1;
    }
    let mut added = Vec::new();
    for site in &after.sites {
        match remaining.get_mut(&site.signature) {
            Some(count) if *count > 0 => *count -= 1,
            _ => added.push(site.clone()),
        }
    }
    Some(added)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Module,
    Class,
    Function,
}

/// Per-language declaration table, mirroring `FamilySpec` in ast.ts.
struct Family {
    /// (node kind -> symbol kind)
    declarations: &'static [(&'static str, &'static str)],
    /// Node types whose children are searched transparently.
    wrappers: &'static [&'static str],
    /// Comment node types for adjacent-comment capture.
    comments: &'static [&'static str],
    /// Field holding the declaration name (default `name`).
    name_field: &'static str,
}

const C_LIKE: Family = Family {
    declarations: &[
        ("class_declaration", "class"),
        ("class", "class"),
        ("abstract_class_declaration", "class"),
        ("abstract_class", "class"),
        ("function_declaration", "function"),
        ("generator_function_declaration", "function"),
        ("method_definition", "method"),
        ("interface_declaration", "interface"),
        ("enum_declaration", "enum"),
        ("type_alias_declaration", "type"),
        ("method_signature", "method"),
        ("abstract_method_signature", "method"),
        ("property_signature", "field"),
        ("public_field_definition", "field"),
        ("field_definition", "field"),
    ],
    wrappers: &[
        "export_statement",
        "export_clause",
        "decorated_definition",
        "ambient_declaration",
        "declaration",
    ],
    comments: &["comment"],
    name_field: "name",
};

const PY: Family = Family {
    declarations: &[
        ("function_definition", "function"),
        ("class_definition", "class"),
    ],
    wrappers: &["decorated_definition", "block"],
    comments: &["comment"],
    name_field: "name",
};

const RS: Family = Family {
    declarations: &[
        ("function_item", "function"),
        // Bodyless trait method declarations (`fn name(&self) -> &str;`) are a
        // distinct node. Without this the entire required-interface surface of
        // every Rust trait is invisible.
        ("function_signature_item", "function"),
        ("struct_item", "struct"),
        ("enum_item", "enum"),
        ("trait_item", "trait"),
        ("type_item", "type"),
        ("mod_item", "module"),
        ("foreign_mod_item", "module"),
        ("const_item", "variable"),
        ("static_item", "variable"),
        ("field_declaration", "field"),
        ("enum_variant", "field"),
    ],
    wrappers: &["declaration_list", "declaration", "mod_contents"],
    comments: &["line_comment", "block_comment"],
    name_field: "name",
};

const GO: Family = Family {
    declarations: &[
        ("function_declaration", "function"),
        ("method_declaration", "method"),
        ("field_declaration", "field"),
        // `method_spec` is the name in the WASM grammar (tree-sitter-go 0.20);
        // 0.21+ renamed it to `method_elem`. Both map to the same symbol.
        ("method_spec", "method"),
        ("method_elem", "method"),
        ("var_spec", "variable"),
        ("const_spec", "variable"),
    ],
    wrappers: &[],
    comments: &["comment"],
    name_field: "name",
};

const NATIVE_C: Family = Family {
    declarations: &[
        ("function_definition", "function"),
        ("struct_specifier", "struct"),
        ("union_specifier", "struct"),
        ("enum_specifier", "enum"),
        ("class_specifier", "class"),
        ("namespace_definition", "module"),
        ("alias_declaration", "type"),
        ("enumerator", "field"),
    ],
    wrappers: &[
        "template_declaration",
        "linkage_specification",
        "declaration_list",
    ],
    comments: &["comment"],
    name_field: "name",
};

const JAVA: Family = Family {
    declarations: &[
        ("class_declaration", "class"),
        ("interface_declaration", "interface"),
        ("enum_declaration", "enum"),
        ("record_declaration", "struct"),
        ("method_declaration", "method"),
        ("constructor_declaration", "method"),
        ("enum_constant", "field"),
        ("annotation_type_declaration", "interface"),
    ],
    wrappers: &[],
    comments: &["line_comment", "block_comment"],
    name_field: "name",
};

const CSHARP: Family = Family {
    declarations: &[
        ("namespace_declaration", "module"),
        ("file_scoped_namespace_declaration", "module"),
        ("class_declaration", "class"),
        ("struct_declaration", "struct"),
        ("record_declaration", "struct"),
        ("interface_declaration", "interface"),
        ("enum_declaration", "enum"),
        ("method_declaration", "method"),
        ("constructor_declaration", "method"),
        ("property_declaration", "field"),
        ("enum_member_declaration", "field"),
        ("delegate_declaration", "type"),
    ],
    wrappers: &[],
    comments: &["comment"],
    name_field: "name",
};

const LUA: Family = Family {
    declarations: &[
        // WASM grammar (Azganoth/tree-sitter-lua 2.x) names.
        ("function_definition_statement", "function"),
        ("local_function_definition_statement", "function"),
        // crates.io tree-sitter-lua 0.5 grammar name for the same construct;
        // local-ness is a parent field there, not a distinct node type.
        ("function_declaration", "function"),
    ],
    wrappers: &[],
    comments: &["comment"],
    name_field: "name",
};

fn family_for(lang: &str) -> &'static Family {
    match lang {
        "python" => &PY,
        "rust" => &RS,
        "go" => &GO,
        "c" | "cpp" => &NATIVE_C,
        "java" => &JAVA,
        "c_sharp" => &CSHARP,
        "lua" => &LUA,
        _ => &C_LIKE,
    }
}

fn declaration_kind(spec: &Family, kind: &str) -> Option<&'static str> {
    spec.declarations
        .iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, v)| *v)
}

fn is_wrapper(spec: &Family, kind: &str) -> bool {
    spec.wrappers.contains(&kind)
}

fn is_comment(spec: &Family, kind: &str) -> bool {
    spec.comments.contains(&kind)
}

fn is_container_kind(kind: &str) -> bool {
    matches!(
        kind,
        "class" | "interface" | "trait" | "struct" | "enum" | "object"
    )
}
fn is_callable_kind(kind: &str) -> bool {
    matches!(kind, "function" | "method")
}

fn is_js(lang: &str) -> bool {
    matches!(lang, "javascript" | "typescript" | "tsx")
}
fn is_c_family(lang: &str) -> bool {
    matches!(lang, "c" | "cpp")
}
fn is_java_family(lang: &str) -> bool {
    matches!(lang, "java" | "c_sharp")
}

/// All children (named AND anonymous), matching `node.children` in ast.ts.
fn children(node: Node) -> Vec<Node> {
    (0..node.child_count())
        .filter_map(|i| node.child(i))
        .collect()
}

/// `table` (WASM grammar, Azganoth 2.x) and `table_constructor` (crates.io
/// tree-sitter-lua 0.5) are the same Lua construct across grammar generations.
fn is_lua_table(kind: &str) -> bool {
    matches!(kind, "table" | "table_constructor")
}

/// Find a descendant up to two levels down. The crates.io Lua grammar nests
/// `variable_list`/`expression_list` inside an `assignment_statement`, whereas
/// the WASM grammar keeps them as direct children of the declaration.
fn find_descendant2<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    if let Some(c) = children(node).into_iter().find(|c| c.kind() == kind) {
        return Some(c);
    }
    for child in children(node) {
        if !child.is_named() {
            continue;
        }
        if let Some(g) = children(child).into_iter().find(|g| g.kind() == kind) {
            return Some(g);
        }
    }
    None
}

/// `nameOf`: the name-field child's text.
fn name_of(node: Node, spec: &Family, src: &str) -> Option<String> {
    node.child_by_field_name(spec.name_field)
        .map(|n| text_of(n, src))
}

fn text_of(node: Node, src: &str) -> String {
    src[node.start_byte()..node.end_byte()].to_string()
}

/// Go receiver type: `func (s *Store) Put()` -> `Store`.
fn go_receiver_name(node: Node, src: &str) -> Option<String> {
    let receiver = node.child_by_field_name("receiver")?;
    let parameter = children(receiver)
        .into_iter()
        .find(|n| n.kind() == "parameter_declaration")?;
    let ty = parameter.child_by_field_name("type")?;
    let raw = text_of(ty, src);
    let trimmed = raw.strip_prefix('*').unwrap_or(&raw);
    // `.replace(/\[.*\]$/, '')` — greedy, so a trailing `[A][B]` is dropped whole.
    match trimmed.find('[') {
        Some(idx) if trimmed.ends_with(']') => Some(trimmed[..idx].to_string()),
        _ => Some(trimmed.to_string()),
    }
}

/// Declaration wrappers and Rust attributes travel with the declaration.
fn declaration_start(node: Node, parent: Option<Node>, lang: &str) -> usize {
    let mut start = node.start_byte();
    let mut cursor = node;
    let mut owner = parent;
    while let Some(o) = owner {
        if matches!(
            o.kind(),
            "decorated_definition" | "export_statement" | "template_declaration"
        ) {
            start = o.start_byte();
            cursor = o;
            owner = o.parent();
        } else {
            break;
        }
    }
    if lang == "rust" {
        // Walk preceding siblings directly. Materializing the sibling list here
        // is O(siblings) per declaration — quadratic on generated files with tens
        // of thousands of items, which dominated cold parses of the Rust corpus.
        let mut prev = cursor.prev_sibling();
        while let Some(previous) = prev {
            if previous.kind() == "attribute_item" {
                start = previous.start_byte();
            } else if !matches!(previous.kind(), "line_comment" | "block_comment") {
                break;
            }
            prev = previous.prev_sibling();
        }
    }
    start
}

/// `impl<T> Foo<T>` / `impl Trait for Foo<T>` qualify their members by the bare
/// type name, so the generic argument list must not leak into the prefix
/// (`AudioBlockRef::new`, not `AudioBlockRef<'a>::new`). Mirrors ProjectForge's
/// `raw.split('<').next().trim()` normalization.
fn rust_base_type(raw: &str) -> String {
    raw.split('<').next().unwrap_or("").trim().to_string()
}

fn is_list_member(node: Node, parent: Option<Node>, lang: &str) -> bool {
    matches!(
        node.kind(),
        "pair" | "enum_variant" | "enumerator" | "enum_constant" | "enum_member_declaration"
    ) || (lang == "lua" && node.kind() == "field")
        || (node.kind() == "method_definition"
            && parent.map(|p| p.kind() == "object").unwrap_or(false))
}

/// Comment run immediately above `node`, climbing through wrappers.
fn comment_start_row(parent: Option<Node>, node: Node, spec: &Family) -> Option<(u32, u32)> {
    let mut cursor = node;
    let mut cursor_parent = parent;
    for _ in 0..3 {
        let Some(cp) = cursor_parent else { break };
        // Step back through siblings directly. Building `children(cp)` for every
        // symbol is O(siblings) each time — quadratic on files with very many
        // items, and the dominant cost of cold Rust-corpus parses.
        let mut first: Option<Node> = None;
        let mut next_row = cursor.start_position().row as i64;
        let mut prev = cursor.prev_sibling();
        while let Some(p) = prev {
            if (p.end_position().row as i64) < next_row - 1 {
                break;
            }
            if is_comment(spec, p.kind()) {
                first = Some(p);
                next_row = p.start_position().row as i64;
            } else if matches!(
                p.kind(),
                "decorator" | "attribute_item" | "decorator_definition"
            ) {
                next_row = p.start_position().row as i64;
            } else {
                break;
            }
            prev = p.prev_sibling();
        }
        if let Some(f) = first {
            return Some((f.start_position().row as u32 + 1, f.start_byte() as u32));
        }
        if !is_wrapper(spec, cp.kind()) {
            break;
        }
        cursor = cp;
        cursor_parent = cp.parent();
    }
    None
}

/// Maps tree-sitter's UTF-8 **byte** offsets onto the **UTF-16 code-unit**
/// offsets web-tree-sitter reports as `startIndex`/`endIndex`. The two agree
/// for ASCII but diverge on any non-ASCII character, and `AstSymbol` offsets
/// are used with JS `.slice()`, so they must be code units to stay correct.
///
/// Checkpoints are recorded after every non-ASCII character (which is the only
/// place the two differ); between checkpoints the mapping is 1:1, so a lookup
/// is a binary search. ASCII-only files store no checkpoints and skip the work.
pub struct Utf16Map {
    checkpoints: Vec<(u32, u32)>,
}

impl Utf16Map {
    pub fn new(text: &str) -> Self {
        let mut checkpoints = Vec::new();
        let mut byte = 0u32;
        let mut utf16 = 0u32;
        for ch in text.chars() {
            byte += ch.len_utf8() as u32;
            utf16 += ch.len_utf16() as u32;
            if ch.len_utf8() != ch.len_utf16() {
                checkpoints.push((byte, utf16));
            }
        }
        Self { checkpoints }
    }

    /// Used for tree-derived symbol boundaries in the original source.
    pub fn to_byte(&self, utf16: u32) -> usize {
        match self.checkpoints.binary_search_by_key(&utf16, |&(_, u)| u) {
            Ok(i) => self.checkpoints[i].0 as usize,
            Err(0) => utf16 as usize,
            Err(i) => {
                let (b, u) = self.checkpoints[i - 1];
                (b + (utf16 - u)) as usize
            }
        }
    }

    pub fn to_utf16(&self, byte: usize) -> u32 {
        let target = byte as u32;
        if self.checkpoints.is_empty() {
            return target;
        }
        match self.checkpoints.binary_search_by(|&(b, _)| b.cmp(&target)) {
            Ok(i) => self.checkpoints[i].1,
            Err(0) => target,
            Err(i) => {
                let (b, u) = self.checkpoints[i - 1];
                u + (target - b)
            }
        }
    }
}

/// Parse a masked component view but always slice and map offsets against the
/// original normalized UTF-8 source. Mask bytes do not preserve UTF-16 length.
pub struct FileSyntax {
    pub tree: tree_sitter::Tree,
    pub incomplete: bool,
}

impl FileSyntax {
    pub fn parse(path: &std::path::Path, src: &str, lang: &'static str) -> Option<Self> {
        let (syntax, partial) = crate::sfc::syntax_source(path, src);
        let tree = parse_with_tls(syntax.as_ref(), lang)?;
        let incomplete = partial
            || (crate::sfc::is_sfc_path(path) && crate::sfc::crosses_blocks(src, tree.root_node()));
        Some(Self { tree, incomplete })
    }

    pub fn symbols(&self, src: &str, lang: &'static str) -> (Vec<Symbol>, bool) {
        let (symbols, partial) = Collector::extract_root(src, lang, self.tree.root_node());
        (symbols, partial || self.incomplete)
    }

    pub fn errors(&self, src: &str) -> SyntaxErrorSet {
        let mut set = syntax_error_set(self.tree.root_node(), src);
        set.truncated |= self.incomplete;
        set
    }
}

pub struct Collector<'a> {
    pub out: Vec<Symbol>,
    spec: &'static Family,
    lang: &'static str,
    sep: &'static str,
    src: &'a str,
    map: &'a Utf16Map,
}

// Non-JS declarations can emit multiple owners per node (Lua bindings), or
// interleave a nested type and declarators (C/C++). Keep each pending owner
// by index so completing a child never changes a sibling's position.
enum Task<'tree> {
    Visit(Node<'tree>, Option<Node<'tree>>),
    Children(Node<'tree>, usize),
    Enter {
        node: Node<'tree>,
        slot: usize,
        prefix: Option<String>,
        scope: Scope,
    },
    Finish,
    Declarator {
        node: Node<'tree>,
        parent: Option<Node<'tree>>,
        name: String,
        kind: &'static str,
        shared: bool,
    },
}

impl<'a> Collector<'a> {
    pub fn extract_file(
        path: &std::path::Path,
        src: &str,
        lang: &'static str,
    ) -> (Vec<Symbol>, bool) {
        FileSyntax::parse(path, src, lang)
            .map(|syntax| syntax.symbols(src, lang))
            .unwrap_or_else(|| (Vec::new(), true))
    }

    #[cfg(test)]
    pub fn extract_file_with_errors(
        path: &std::path::Path,
        src: &str,
        lang: &'static str,
    ) -> (Vec<Symbol>, bool, Option<SyntaxErrorSet>) {
        let Some(syntax) = FileSyntax::parse(path, src, lang) else {
            return (Vec::new(), true, None);
        };
        let (symbols, partial) = syntax.symbols(src, lang);
        (symbols, partial, Some(syntax.errors(src)))
    }

    /// Extract from a syntax tree the caller already parsed, avoiding a second
    /// parse when a query needs both symbol boundaries and detailed syntax.
    pub fn extract_root(src: &'a str, lang: &'static str, root: Node<'_>) -> (Vec<Symbol>, bool) {
        let has_error = root.has_error();
        let map = Utf16Map::new(src);
        let mut c = Collector {
            out: Vec::new(),
            spec: family_for(lang),
            lang,
            sep: if lang == "rust" { "::" } else { "." },
            src,
            map: &map,
        };
        let partial = if is_js(lang) {
            c.collect_js(root)
        } else {
            c.collect(root)
        };
        (c.out, has_error || partial)
    }

    /// Emit a symbol and return its slot in `out` (so callers can attach
    /// children after the immutable `children_of` borrow ends).
    fn emit(
        &mut self,
        node: Node,
        simple: String,
        kind: &str,
        prefix: Option<&str>,
        parent: Option<Node>,
    ) -> usize {
        let qualified = match prefix {
            Some(p) => format!("{}{}{}", p, self.sep, simple),
            None => simple.clone(),
        };
        let mut symbol = Symbol {
            name: simple,
            qualified_name: qualified,
            kind: kind.to_string(),
            start_offset: self.u16(declaration_start(node, parent, self.lang)),
            end_offset: self.u16(node.end_byte()),
            start_line: node.start_position().row as u32 + 1,
            end_line: node.end_position().row as u32 + 1,
            children: Vec::new(),
            comment_start_line: None,
            comment_start_offset: None,
            shared_declaration: None,
            list_member: None,
        };
        if is_list_member(node, parent, self.lang) {
            symbol.list_member = Some(true);
        }
        if let Some((line, offset)) = comment_start_row(parent, node, self.spec) {
            if line < symbol.start_line {
                symbol.comment_start_line = Some(line);
                symbol.comment_start_offset = Some(self.u16(offset as usize));
            }
        }
        self.out.push(symbol);
        self.out.len() - 1
    }

    /// Each frame resumes at the next sibling, keeping traversal space bounded by
    /// depth even for very wide arrays. Carry parents instead of looking them up
    /// from the tree root. A scope owns exactly one emitted symbol's children.
    fn collect_js(&mut self, root: Node<'_>) -> bool {
        #[derive(Clone, Copy)]
        struct Declaration<'tree> {
            parent: Option<Node<'tree>>,
            shared: bool,
        }
        enum Work<'tree> {
            Root,
            Children {
                parent: Node<'tree>,
                next: usize,
                declaration: Option<Declaration<'tree>>,
            },
            Finish,
        }

        let mut partial = false;
        let mut work = vec![Work::Root];
        let mut scopes: Vec<(Scope, Vec<Symbol>)> = Vec::new();
        while let Some(item) = work.pop() {
            let (node, parent, declaration) = match item {
                Work::Root => (root, None, None),
                Work::Children {
                    parent,
                    next,
                    declaration,
                } => {
                    let Some(node) = parent.child(next) else {
                        continue;
                    };
                    if next + 1 < parent.child_count() {
                        work.push(Work::Children {
                            parent,
                            next: next + 1,
                            declaration,
                        });
                    }
                    // Anonymous leaves (punctuation and keywords) have no symbols.
                    if !node.is_named() && node.child_count() == 0 {
                        continue;
                    }
                    (node, Some(parent), declaration)
                }
                Work::Finish => {
                    let (_, mut outer) = scopes.pop().unwrap();
                    outer.last_mut().unwrap().children = std::mem::take(&mut self.out);
                    self.out = outer;
                    continue;
                }
            };
            let (scope, prefix) = scopes
                .last()
                .map_or((Scope::Module, None), |(scope, outer)| {
                    (*scope, Some(outer.last().unwrap().qualified_name.as_str()))
                });
            let kind = node.kind();
            let mut bindings = None;
            let (children_of, child_scope) = if let Some(declaration) = declaration {
                if kind != "variable_declarator" {
                    continue;
                }
                let value = node.child_by_field_name("value");
                let callable = value.is_some_and(|v| {
                    matches!(
                        v.kind(),
                        "arrow_function"
                            | "function_expression"
                            | "function"
                            | "generator_function"
                    )
                });
                let name = node
                    .child_by_field_name("name")
                    .filter(|t| t.kind() == "identifier" && (callable || scope != Scope::Function));
                if let Some(name) = name {
                    let kind = if callable {
                        "function"
                    } else if value.is_some_and(|v| v.kind() == "object") {
                        "object"
                    } else {
                        "variable"
                    };
                    let slot = self.emit(
                        parent.unwrap(),
                        text_of(name, self.src),
                        kind,
                        prefix,
                        declaration.parent,
                    );
                    if declaration.shared {
                        self.out[slot].start_offset = self.u16(node.start_byte());
                        self.out[slot].end_offset = self.u16(node.end_byte());
                        self.out[slot].shared_declaration = Some(true);
                    }
                    (
                        value,
                        Some(if callable {
                            Scope::Function
                        } else {
                            Scope::Class
                        }),
                    )
                } else if scope == Scope::Function {
                    // Locals may contain methods or inline types. Only this declarator
                    // is transparent; callable siblings own their own descendants.
                    (Some(node), None)
                } else {
                    continue;
                }
            } else if matches!(kind, "lexical_declaration" | "variable_declaration") {
                let shared = (0..node.child_count())
                    .filter_map(|i| node.child(i))
                    .filter(|n| n.kind() == "variable_declarator")
                    .nth(1)
                    .is_some();
                bindings = Some(Declaration { parent, shared });
                (Some(node), None)
            } else if kind == "pair" {
                let Some(key) = node
                    .child_by_field_name("key")
                    .filter(|key| key.kind() == "property_identifier")
                else {
                    continue;
                };
                let value = node.child_by_field_name("value");
                let callable = value.is_some_and(|v| {
                    matches!(
                        v.kind(),
                        "arrow_function" | "function_expression" | "function"
                    )
                });
                let kind = if callable {
                    "method"
                } else if value.is_some_and(|v| v.kind() == "object") {
                    "object"
                } else {
                    "field"
                };
                self.emit(node, text_of(key, self.src), kind, prefix, parent);
                (
                    value,
                    Some(if callable {
                        Scope::Function
                    } else {
                        Scope::Class
                    }),
                )
            } else if let Some((base, name)) = declaration_kind(self.spec, kind)
                .and_then(|base| name_of(node, self.spec, self.src).map(|name| (base, name)))
            {
                let kind = if matches!(kind, "public_field_definition" | "field_definition")
                    && node.child_by_field_name("value").is_some_and(|v| {
                        matches!(
                            v.kind(),
                            "arrow_function" | "function_expression" | "generator_function"
                        )
                    }) {
                    "method"
                } else {
                    base
                };
                self.emit(node, name, kind, prefix, parent);
                let scope = if is_container_kind(kind) {
                    Scope::Class
                } else if is_callable_kind(kind) {
                    Scope::Function
                } else {
                    Scope::Module
                };
                (Some(node), Some(scope))
            } else {
                (Some(node), None)
            };
            if child_scope.is_some() && scopes.len() >= MAX_SYMBOL_DEPTH {
                self.out.pop();
                partial = true;
                continue;
            }
            let Some(parent) = children_of.filter(|n| n.child_count() != 0) else {
                continue;
            };
            if let Some(child_scope) = child_scope {
                scopes.push((child_scope, std::mem::take(&mut self.out)));
                work.push(Work::Finish);
            }
            work.push(Work::Children {
                parent,
                next: 0,
                declaration: bindings,
            });
        }
        partial
    }

    fn collect(&mut self, root: Node<'_>) -> bool {
        let mut tasks = vec![Task::Visit(root, None)];
        let mut owners: Vec<(Vec<Symbol>, usize, Option<String>, Scope)> = Vec::new();
        let mut partial = false;
        while let Some(task) = tasks.pop() {
            let (prefix, scope) = owners
                .last()
                .map_or((None, Scope::Module), |(_, _, prefix, scope)| {
                    (prefix.as_deref(), *scope)
                });
            let (node, parent) = match task {
                Task::Visit(node, parent) => (node, parent),
                Task::Children(parent, index) => {
                    let Some(node) = parent.child(index) else {
                        continue;
                    };
                    if index + 1 < parent.child_count() {
                        tasks.push(Task::Children(parent, index + 1));
                    }
                    (node, Some(parent))
                }
                Task::Enter {
                    node,
                    slot,
                    prefix,
                    scope,
                } => {
                    owners.push((std::mem::take(&mut self.out), slot, prefix, scope));
                    tasks.push(Task::Finish);
                    tasks.push(Task::Children(node, 0));
                    continue;
                }
                Task::Finish => {
                    let (mut outer, slot, ..) = owners.pop().unwrap();
                    outer[slot].children = std::mem::take(&mut self.out);
                    self.out = outer;
                    continue;
                }
                Task::Declarator {
                    node,
                    parent,
                    name,
                    kind,
                    shared,
                } => {
                    if owners.len() >= MAX_SYMBOL_DEPTH {
                        partial = true;
                        continue;
                    }
                    let slot = self.emit(node, name, kind, prefix, parent);
                    self.out[slot].shared_declaration = shared.then_some(true);
                    continue;
                }
            };
            if !node.is_named() && node.child_count() == 0 {
                continue;
            }
            let output_start = self.out.len();
            let pending_start = tasks.len();
            self.collect_node(node, prefix, parent, scope, &mut tasks);
            if owners.len() >= MAX_SYMBOL_DEPTH && self.out.len() > output_start {
                self.out.truncate(output_start);
                tasks.truncate(pending_start);
                partial = true;
            }
        }
        partial
    }

    /// Byte offset -> UTF-16 code-unit offset (what web-tree-sitter reports).
    fn u16(&self, byte: usize) -> u32 {
        self.map.to_utf16(byte)
    }

    fn collect_node<'tree>(
        &mut self,
        node: Node<'tree>,
        prefix: Option<&str>,
        parent: Option<Node<'tree>>,
        scope: Scope,
        tasks: &mut Vec<Task<'tree>>,
    ) {
        let k = node.kind();

        // --- C / C++ declarator handling ------------------------------------
        if is_c_family(self.lang)
            && matches!(k, "declaration" | "field_declaration" | "type_definition")
        {
            if scope == Scope::Function {
                return;
            }
            const DECLARATOR_KINDS: [&str; 7] = [
                "identifier",
                "field_identifier",
                "type_identifier",
                "init_declarator",
                "function_declarator",
                "pointer_declarator",
                "array_declarator",
            ];
            let kids = children(node);
            let declarators: Vec<Node> = kids
                .iter()
                .copied()
                .filter(|c| DECLARATOR_KINDS.contains(&c.kind()))
                .collect();
            let has_specifier_body = kids.iter().any(|c| {
                c.kind().ends_with("_specifier") && c.child_by_field_name("body").is_some()
            });
            for child in kids.iter().rev() {
                if child.kind().ends_with("_specifier")
                    && child.child_by_field_name("body").is_some()
                {
                    tasks.push(Task::Visit(*child, Some(node)));
                }
                if !DECLARATOR_KINDS.contains(&child.kind()) {
                    continue;
                }
                let mut target = *child;
                let mut callable = false;
                while let Some(d) = target.child_by_field_name("declarator") {
                    if target.kind() == "function_declarator" {
                        callable = true;
                    }
                    target = d;
                }
                let name = text_of(target, self.src);
                let kind = if node.kind() == "type_definition" {
                    "type"
                } else if callable {
                    if scope == Scope::Class {
                        "method"
                    } else {
                        "function"
                    }
                } else if scope == Scope::Class {
                    "field"
                } else {
                    "variable"
                };
                tasks.push(Task::Declarator {
                    node,
                    parent,
                    name,
                    kind,
                    shared: declarators.len() > 1 || has_specifier_body,
                });
            }
            return;
        }
        if is_c_family(self.lang)
            && k.ends_with("_specifier")
            && node.child_by_field_name("body").is_none()
        {
            return;
        }

        // --- Java / C# field declarations (one symbol per declarator) -------
        if is_java_family(self.lang) && k == "field_declaration" {
            let mut emitted: Vec<usize> = Vec::new();
            let mut stack: Vec<Node> = children(node);
            stack.reverse();
            while let Some(child) = stack.pop() {
                if child.kind() == "variable_declarator" {
                    let name = child.child_by_field_name("name").or_else(|| {
                        children(child)
                            .into_iter()
                            .find(|c| c.kind() == "identifier")
                    });
                    if let Some(name) = name {
                        let slot = self.out.len();
                        self.emit(node, text_of(name, self.src), "field", prefix, parent);
                        emitted.push(slot);
                    }
                } else {
                    let mut nested = children(child);
                    nested.reverse();
                    stack.extend(nested);
                }
            }
            if emitted.len() > 1 {
                for slot in emitted {
                    self.out[slot].shared_declaration = Some(true);
                }
            }
            return;
        }

        // --- Python module/class assignments --------------------------------
        if self.lang == "python" && k == "assignment" {
            let target = node.child_by_field_name("left");
            if scope != Scope::Function {
                if let Some(t) = target {
                    if t.kind() == "identifier" {
                        let kind = if scope == Scope::Class {
                            "field"
                        } else {
                            "variable"
                        };
                        self.emit(node, text_of(t, self.src), kind, prefix, parent);
                    }
                }
            }
            return;
        }

        // --- Lua variable declarations --------------------------------------
        if self.lang == "lua"
            && matches!(
                k,
                "local_variable_declaration"
                    | "variable_assignment"
                    | "variable_declaration"
                    | "assignment_statement"
            )
        {
            if scope == Scope::Function {
                return;
            }
            let targets: Vec<Node> = find_descendant2(node, "variable_list")
                .map(|vl| children(vl).into_iter().filter(|c| c.is_named()).collect())
                .unwrap_or_default();
            let values: Vec<Node> = find_descendant2(node, "expression_list")
                .map(|el| children(el).into_iter().filter(|c| c.is_named()).collect())
                .unwrap_or_default();
            for (index, target) in targets.iter().enumerate() {
                let value = values.get(index).copied();
                let name = text_of(*target, self.src).replace(':', ".");
                let kind = match value.map(|v| v.kind()) {
                    Some(k) if is_lua_table(k) => "object",
                    Some("function_definition") => "function",
                    _ => "variable",
                };
                let slot = self.emit(node, name, kind, prefix, parent);
                if targets.len() > 1 {
                    self.out[slot].shared_declaration = Some(true);
                }
                if let Some(node) = value {
                    let scope = if is_lua_table(node.kind()) {
                        Scope::Class
                    } else {
                        Scope::Function
                    };
                    tasks.push(Task::Enter {
                        node,
                        slot,
                        prefix: Some(self.out[slot].qualified_name.clone()),
                        scope,
                    });
                }
            }
            return;
        }
        if self.lang == "lua" && k == "field" {
            // WASM grammar: `key`/`value`. crates.io grammar: `name`/`value`.
            let key = node
                .child_by_field_name("key")
                .or_else(|| node.child_by_field_name("name"));
            let value = node.child_by_field_name("value");
            if let Some(key) = key {
                if key.kind() == "identifier" {
                    let kind = match value.map(|v| v.kind()) {
                        Some("function_definition") => "method",
                        Some(k) if is_lua_table(k) => "object",
                        _ => "field",
                    };
                    let slot = self.emit(node, text_of(key, self.src), kind, prefix, parent);
                    if let Some(node) = value {
                        let scope = if is_lua_table(node.kind()) {
                            Scope::Class
                        } else {
                            Scope::Function
                        };
                        tasks.push(Task::Enter {
                            node,
                            slot,
                            prefix: Some(self.out[slot].qualified_name.clone()),
                            scope,
                        });
                    }
                }
            }
            return;
        }

        // --- Go type declarations -------------------------------------------
        if self.lang == "go" && k == "type_spec" {
            if let Some(name) = name_of(node, self.spec, self.src) {
                let kinds: Vec<&str> = children(node).iter().map(|c| c.kind()).collect();
                let kind = if kinds.contains(&"struct_type") {
                    "struct"
                } else if kinds.contains(&"interface_type") {
                    "interface"
                } else {
                    "type"
                };
                let qualified = match prefix {
                    Some(p) => format!("{}{}{}", p, self.sep, name),
                    None => name.clone(),
                };
                let mut sym = Symbol {
                    start_offset: self.u16(node.start_byte()),
                    end_offset: self.u16(node.end_byte()),
                    name,
                    qualified_name: qualified.clone(),
                    kind: kind.to_string(),
                    start_line: node.start_position().row as u32 + 1,
                    end_line: node.end_position().row as u32 + 1,
                    children: Vec::new(),
                    comment_start_line: None,
                    comment_start_offset: None,
                    shared_declaration: None,
                    list_member: None,
                };
                if is_list_member(node, parent, self.lang) {
                    sym.list_member = Some(true);
                }
                if let Some((line, offset)) = comment_start_row(parent, node, self.spec) {
                    if line < sym.start_line {
                        sym.comment_start_line = Some(line);
                        sym.comment_start_offset = Some(self.u16(offset as usize));
                    }
                }
                self.out.push(sym);
                tasks.push(Task::Enter {
                    node,
                    slot: self.out.len() - 1,
                    prefix: Some(qualified),
                    scope: Scope::Class,
                });
            }
            return;
        }

        // --- Rust impl blocks ------------------------------------------------
        if self.lang == "rust" && k == "impl_item" {
            let target_type = node.child_by_field_name("type");
            let base = target_type.map(|t| rust_base_type(&text_of(t, self.src)));
            let impl_prefix = match &base {
                Some(ty) => Some(match prefix {
                    Some(p) => format!("{}{}{}", p, self.sep, ty),
                    None => ty.clone(),
                }),
                None => prefix.map(|p| p.to_string()),
            };
            let label = format!("impl {}", base.unwrap_or_else(|| "?".to_string()));
            let slot = self.emit(node, label, "impl", prefix, parent);
            tasks.push(Task::Enter {
                node,
                slot,
                prefix: impl_prefix,
                scope: Scope::Class,
            });
            return;
        }

        // --- Wrappers: search children transparently --------------------------
        if is_wrapper(self.spec, k) {
            tasks.push(Task::Children(node, 0));
            return;
        }

        // --- Mapped declarations ---------------------------------------------
        if let Some(base_kind) = declaration_kind(self.spec, k) {
            let mut simple = name_of(node, self.spec, self.src);
            if k == "function_definition" && is_c_family(self.lang) {
                let mut declarator = node.child_by_field_name("declarator");
                while let Some(d) = declarator.and_then(|d| d.child_by_field_name("declarator")) {
                    declarator = Some(d);
                }
                simple = declarator.map(|d| text_of(d, self.src).replace("::", "."));
            }
            if self.lang == "lua" {
                simple = simple.map(|s| s.replace(':', "."));
            }
            let effective_kind: &str =
                if self.lang == "python" && k == "function_definition" && scope == Scope::Class {
                    "method"
                } else if is_c_family(self.lang) && base_kind == "function" && scope == Scope::Class
                {
                    "method"
                } else if self.lang == "lua"
                    && simple.as_deref().map(|s| s.contains('.')).unwrap_or(false)
                    && base_kind == "function"
                {
                    "method"
                } else {
                    base_kind
                };
            if effective_kind == "variable" && scope == Scope::Function {
                return;
            }
            if k == "method_declaration" && self.lang == "go" {
                if let Some(receiver) = go_receiver_name(node, self.src) {
                    simple = Some(format!("{}.{}", receiver, simple.unwrap_or_default()));
                }
            }
            if let Some(simple) = simple {
                let qualified = match prefix {
                    Some(p) => format!("{}{}{}", p, self.sep, simple),
                    None => simple.clone(),
                };
                let start_line = if parent
                    .map(|p| p.kind() == "decorated_definition")
                    .unwrap_or(false)
                {
                    parent.unwrap().start_position().row as u32 + 1
                } else {
                    node.start_position().row as u32 + 1
                };
                let mut sym = Symbol {
                    start_offset: self.u16(declaration_start(node, parent, self.lang)),
                    end_offset: self.u16(node.end_byte()),
                    name: simple,
                    qualified_name: qualified.clone(),
                    kind: effective_kind.to_string(),
                    start_line,
                    end_line: node.end_position().row as u32 + 1,
                    children: Vec::new(),
                    comment_start_line: None,
                    comment_start_offset: None,
                    shared_declaration: None,
                    list_member: None,
                };
                if is_c_family(self.lang) {
                    if let Some(p) = parent {
                        const DECLARATOR_KINDS: [&str; 7] = [
                            "identifier",
                            "field_identifier",
                            "type_identifier",
                            "init_declarator",
                            "function_declarator",
                            "pointer_declarator",
                            "array_declarator",
                        ];
                        let pk = p.kind();
                        if matches!(pk, "declaration" | "field_declaration" | "type_definition")
                            && children(p)
                                .iter()
                                .any(|c| DECLARATOR_KINDS.contains(&c.kind()))
                        {
                            sym.shared_declaration = Some(true);
                        }
                    }
                }
                if is_list_member(node, parent, self.lang) {
                    sym.list_member = Some(true);
                }
                if let Some((line, offset)) = comment_start_row(parent, node, self.spec) {
                    if line < sym.start_line {
                        sym.comment_start_line = Some(line);
                        sym.comment_start_offset = Some(self.u16(offset as usize));
                    }
                }
                let child_scope = if is_container_kind(effective_kind) {
                    Scope::Class
                } else if is_callable_kind(effective_kind) {
                    Scope::Function
                } else {
                    Scope::Module
                };
                let slot = self.out.len();
                self.out.push(sym);
                tasks.push(Task::Enter {
                    node,
                    slot,
                    prefix: Some(qualified),
                    scope: child_scope,
                });
                return;
            }
        }

        if node.child_count() != 0 {
            tasks.push(Task::Children(node, 0));
        }
    }
}

fn language_for(lang: &'static str) -> Option<tree_sitter::Language> {
    Some(match lang {
        "typescript" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        "javascript" => tree_sitter_javascript::LANGUAGE.into(),
        "python" => tree_sitter_python::LANGUAGE.into(),
        "rust" => tree_sitter_rust::LANGUAGE.into(),
        "go" => tree_sitter_go::LANGUAGE.into(),
        "c" => tree_sitter_c::LANGUAGE.into(),
        "cpp" => tree_sitter_cpp::LANGUAGE.into(),
        "css" => tree_sitter_css::LANGUAGE.into(),
        "java" => tree_sitter_java::LANGUAGE.into(),
        "c_sharp" => tree_sitter_c_sharp::LANGUAGE.into(),
        "lua" => tree_sitter_lua::LANGUAGE.into(),
        _ => return None,
    })
}

thread_local! {
    static TL_PARSER: std::cell::RefCell<(Option<&'static str>, tree_sitter::Parser)> =
        std::cell::RefCell::new((None, tree_sitter::Parser::new()));
}

fn parse_with_tls(src: &str, lang: &'static str) -> Option<tree_sitter::Tree> {
    let language = language_for(lang)?;
    TL_PARSER.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            let (current_lang, parser) = &mut *guard;
            if *current_lang != Some(lang) {
                if parser.set_language(&language).is_err() {
                    *current_lang = None;
                    return None;
                }
                *current_lang = Some(lang);
            } else {
                parser.reset();
            }
            parser.parse(src, None)
        } else {
            parser_for(lang)?.parse(src, None)
        }
    })
}

pub(crate) fn parser_for(lang: &'static str) -> Option<tree_sitter::Parser> {
    let mut parser = tree_sitter::Parser::new();
    let language = language_for(lang)?;
    if parser.set_language(&language).is_err() {
        return None;
    }
    Some(parser)
}

#[cfg(test)]
mod syntax_error_tests {
    use super::*;

    fn site(signature: SyntaxErrorSignature, row: u32) -> SyntaxErrorSite {
        SyntaxErrorSite {
            signature,
            kind: "ERROR".to_string(),
            row,
            end_row: row,
            column: 0,
        }
    }

    #[test]
    fn syntax_error_diff_uses_a_bounded_multiset_of_signatures() {
        let original = SyntaxErrorSignature {
            kind_id: 7,
            missing: false,
            content_sha256: [1; 32],
        };
        let added = SyntaxErrorSignature {
            kind_id: 8,
            missing: true,
            content_sha256: [2; 32],
        };
        let before = SyntaxErrorSet {
            sites: vec![site(original, 1), site(original, 2)],
            truncated: false,
        };
        let after = SyntaxErrorSet {
            sites: vec![site(original, 8), site(added, 9)],
            truncated: false,
        };
        let diff = diff_syntax_errors(&before, &after).unwrap();
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].signature, added);
        assert_eq!(diff[0].row, 9);

        let incomplete = SyntaxErrorSet {
            sites: Vec::new(),
            truncated: true,
        };
        assert!(diff_syntax_errors(&before, &incomplete).is_none());
    }

    #[test]
    fn syntax_error_extraction_keeps_bounded_source_locations() {
        let source = "fn broken() {\n    let value = ;\n}";
        let (_, partial, errors) =
            Collector::extract_file_with_errors(std::path::Path::new("x.rs"), source, "rust");
        let errors = errors.expect("Rust parser is available");
        assert!(partial);
        assert!(!errors.sites.is_empty());
        assert!(errors.sites.iter().any(|site| site.row == 1));
    }
}

#[cfg(test)]
mod deep_recursion_tests {
    use super::{Collector, MAX_SYMBOL_DEPTH};
    use std::path::Path;
    use std::thread;

    fn deep_expression(depth: usize) -> String {
        format!(
            "const before = 1;\nexport const value = {}{{ inner() {{}} }}{};\nconst after = 2;\n",
            "[".repeat(depth),
            "]".repeat(depth),
        )
    }

    fn collect_on_4m_stack(
        lang: &'static str,
        file: &'static str,
        source: String,
    ) -> (Vec<crate::symbol::Symbol>, bool) {
        thread::Builder::new()
            .stack_size(4 * 1024 * 1024)
            .spawn(move || Collector::extract_file(Path::new(file), &source, lang))
            .unwrap()
            .join()
            .unwrap()
    }

    #[test]
    fn shared_pool_preserves_other_languages_on_deep_expressions() {
        let expr = format!("{}1{}", "(".repeat(1500), ")".repeat(1500));
        for (lang, file, source, expected) in [
            (
                "rust",
                "d.rs",
                format!("impl A {{ fn answer() -> i32 {{ {expr} }} }}"),
                "A::answer",
            ),
            (
                "python",
                "d.py",
                format!(
                    "def answer():
    return {expr}
"
                ),
                "answer",
            ),
            (
                "go",
                "d.go",
                format!(
                    "package demo
func answer() int {{ return {expr} }}
"
                ),
                "answer",
            ),
            (
                "cpp",
                "d.cpp",
                format!("int answer(){{ return {expr}; }}"),
                "answer",
            ),
            (
                "java",
                "d.java",
                format!("class D {{ int answer(){{return {expr};}} }}"),
                "D.answer",
            ),
        ] {
            let (symbols, partial) = collect_on_4m_stack(lang, file, source);
            assert!(!partial, "{lang}");
            assert!(
                crate::symbol::Symbol::preorder(&symbols)
                    .any(|(_, symbol)| symbol.qualified_name == expected),
                "{lang}: {symbols:?}"
            );
        }
    }

    #[test]
    fn js_mixed_local_declarators_preserve_order_and_owners() {
        let source = "function f() {\n  const obj = { m() {} }, g = () => { function h() {} }, tail = { n() {} };\n}";
        for (lang, file) in [
            ("javascript", "mixed.js"),
            ("typescript", "mixed.ts"),
            ("tsx", "mixed.tsx"),
        ] {
            let (symbols, partial) = collect_on_4m_stack(lang, file, source.to_owned());
            assert!(!partial);
            let children = &symbols[0].children;
            assert_eq!(
                children
                    .iter()
                    .map(|s| s.qualified_name.as_str())
                    .collect::<Vec<_>>(),
                ["f.m", "f.g", "f.n"],
                "{lang} mixed declarations must each be visited exactly once",
            );
            let g = &children[1];
            assert_eq!(g.children.len(), 1);
            assert_eq!(g.children[0].qualified_name, "f.g.h");
            assert_eq!(g.shared_declaration, Some(true));
            let (start, end) = g.byte_span(source, false);
            assert_eq!(&source[start..end], "g = () => { function h() {} }");
        }
    }

    fn nested_functions(depth: usize) -> String {
        let mut source = String::from("const before = 1;\nfunction f0() {");
        for index in 1..depth {
            source.push_str(&format!("function f{index}() {{"));
        }
        source.push_str("const inside = 1;");
        source.push_str(&"}".repeat(depth));
        source.push_str("\nconst after = 2;\n");
        source
    }

    #[test]
    fn js_nested_declarations_limit_only_symbol_depth_on_4m_stack() {
        for depth in [200, 500, 1_000, MAX_SYMBOL_DEPTH, MAX_SYMBOL_DEPTH + 1] {
            for (lang, file) in [
                ("javascript", "nested.js"),
                ("typescript", "nested.ts"),
                ("tsx", "nested.tsx"),
            ] {
                let (symbols, partial) = collect_on_4m_stack(lang, file, nested_functions(depth));
                assert_eq!(
                    symbols
                        .iter()
                        .map(|symbol| symbol.name.as_str())
                        .collect::<Vec<_>>(),
                    ["before", "f0", "after"],
                    "{lang} nested depth {depth} top-level order",
                );
                let mut level = &symbols[1].children;
                let mut found = 1;
                while level.len() == 1 {
                    found += 1;
                    level = &level[0].children;
                }
                assert_eq!(partial, depth > MAX_SYMBOL_DEPTH, "{lang} depth {depth}");
                assert_eq!(found, depth.min(MAX_SYMBOL_DEPTH), "{lang} depth {depth}");
            }
        }
    }

    #[test]
    fn js_family_deep_expression_preserves_order_and_inner_symbols() {
        for depth in [1, 1_400, 1_499, 1_500, 4_000] {
            for (lang, file) in [
                ("javascript", "deep.js"),
                ("typescript", "deep.ts"),
                ("tsx", "deep.tsx"),
            ] {
                let (symbols, partial) = collect_on_4m_stack(lang, file, deep_expression(depth));
                assert!(!partial, "{lang} depth {depth} should remain complete");
                assert_eq!(
                    symbols
                        .iter()
                        .map(|symbol| symbol.name.as_str())
                        .collect::<Vec<_>>(),
                    ["before", "value", "after"],
                    "{lang} depth {depth} declaration order",
                );
                assert_eq!(
                    symbols[1]
                        .children
                        .iter()
                        .map(|symbol| symbol.name.as_str())
                        .collect::<Vec<_>>(),
                    ["inner"],
                    "{lang} depth {depth} nested symbol",
                );
            }
        }
    }
}
