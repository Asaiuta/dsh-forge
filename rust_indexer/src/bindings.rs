//! Conservative JS/TS import evidence. Join a specific local identifier to
//! its declaration, following unambiguous relative imports, re-exports, and
//! bounded tsconfig/jsconfig path aliases inside the workspace root.
use crate::facts::BridgeScopes;
use crate::static_query::{
    index::{module_statements, NODE_LIMIT as MAX_NODES},
    walk_tree, Visit,
};
use crate::{lang, source_index};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tree_sitter::Node;

const MAX_LINKS: usize = 6;
const MAX_MODULES: usize = 256;
const MAX_NAMES: usize = 1024;
pub fn is_js(language: &str) -> bool {
    matches!(language, "javascript" | "typescript" | "tsx")
}

fn text<'a>(node: Node, source: &'a str) -> &'a str {
    source.get(node.byte_range()).unwrap_or("")
}

fn module_name<'a>(stmt: Node, source: &'a str) -> Option<&'a str> {
    let raw = text(stmt.child_by_field_name("source")?, source);
    let value = raw.strip_prefix(['\'', '"'])?.strip_suffix(['\'', '"'])?;
    (!value.contains(['\\', '\n', '\r']) && value.len() <= 512).then_some(value)
}

fn type_only(node: Node) -> bool {
    (0..node.child_count())
        .filter_map(|i| node.child(i))
        .any(|child| child.kind() == "type")
}

#[derive(Clone)]
struct Forward {
    from: String,
    imported: String,
    exported: String,
}

/// Query-local module paths and export tables, never the syntax trees.
pub struct Resolver {
    pub modules: crate::module_resolver::Modules,
    target: Option<PathBuf>,
    allowed: HashSet<PathBuf>,
    resolutions: HashMap<(PathBuf, String), Option<PathBuf>>,
    forwards: HashMap<PathBuf, Vec<Forward>>,
    exports: HashMap<PathBuf, HashMap<String, String>>,
    pub limited: bool,
}

impl Resolver {
    pub fn new(root: &Path, target: Option<PathBuf>, paths: &[String]) -> Self {
        let allowed = if target.is_some() {
            paths.iter().map(|p| PathBuf::from(p)).collect()
        } else {
            HashSet::new()
        };
        let modules = crate::module_resolver::Modules::new(root, paths);
        Self {
            target,
            allowed,
            resolutions: HashMap::new(),
            forwards: HashMap::new(),
            exports: HashMap::new(),
            limited: modules.limited,
            modules,
        }
    }

    /// Whether a source file is the exact target selected by `file#symbol`.
    /// Target-qualified reference queries must not fall back to same-spelled
    /// declarations in unrelated files.
    pub fn target_matches(&self, file: &Path) -> bool {
        self.target.as_ref().is_none_or(|target| target == file)
    }

    fn forwards(&mut self, file: &Path) -> Vec<Forward> {
        if let Some(cached) = self.forwards.get(file) {
            return cached.clone();
        }
        if self.forwards.len() >= MAX_MODULES {
            self.limited = true;
            return vec![];
        }
        let mut edges = Vec::new();
        let Some(language) = lang::detect_lang(&file.to_string_lossy()).filter(|lang| is_js(lang))
        else {
            return vec![];
        };
        let Ok(parsed) = source_index::load(file, language) else {
            self.limited = true;
            return vec![];
        };
        let root = parsed.tree.root_node();
        if parsed.partial || root.descendant_count() > MAX_NODES {
            self.limited = true;
            return vec![];
        }
        for stmt in
            module_statements(&parsed).filter(|s| s.kind() == "export_statement" && !type_only(*s))
        {
            let Some(from) = module_name(stmt, &parsed.source) else {
                continue;
            };
            if stmt.child_by_field_name("source").is_some()
                && (0..stmt.child_count()).any(|i| stmt.child(i).is_some_and(|c| c.kind() == "*"))
            {
                if edges.len() >= MAX_NAMES {
                    self.limited = true;
                    return vec![];
                }
                edges.push(Forward {
                    from: from.to_owned(),
                    imported: "*".to_owned(),
                    exported: "*".to_owned(),
                });
            }
            walk_tree(stmt, MAX_NODES, |node| {
                if node.kind() != "export_specifier" || type_only(node) {
                    return Visit::Continue;
                }
                if let Some(name) = node.child_by_field_name("name") {
                    let alias = node.child_by_field_name("alias").unwrap_or(name);
                    if edges.len() >= MAX_NAMES
                        || name.byte_range().len() > 512
                        || alias.byte_range().len() > 512
                    {
                        self.limited = true;
                        return Visit::Stop;
                    }
                    edges.push(Forward {
                        from: from.to_owned(),
                        imported: text(name, &parsed.source).to_owned(),
                        exported: text(alias, &parsed.source).to_owned(),
                    });
                }
                Visit::Prune
            });
        }
        self.forwards.insert(file.to_owned(), edges.clone());
        edges
    }

    // Store exported spelling -> local declaration, including a named default
    // export. A cache fill must be independent of which name was queried first.
    fn exported_local(&mut self, file: &Path, name: &str) -> Option<String> {
        if let Some(names) = self.exports.get(file) {
            return names.get(name).cloned();
        }
        if self.exports.len() >= MAX_MODULES {
            self.limited = true;
            return None;
        }
        let language = lang::detect_lang(&file.to_string_lossy()).filter(|lang| is_js(lang))?;
        let Ok(parsed) = source_index::load(file, language) else {
            self.limited = true;
            return None;
        };
        let root = parsed.tree.root_node();
        if parsed.partial || root.descendant_count() > MAX_NODES {
            self.limited = true;
            return None;
        }
        let mut names = HashMap::new();
        for stmt in
            module_statements(&parsed).filter(|n| n.kind() == "export_statement" && !type_only(*n))
        {
            if module_name(stmt, &parsed.source).is_some() {
                continue;
            }
            let default = (0..stmt.child_count())
                .any(|i| stmt.child(i).is_some_and(|c| c.kind() == "default"));
            let mut walk = stmt.walk();
            for child in stmt.named_children(&mut walk) {
                let mut add = |id: Node| {
                    let local = text(id, &parsed.source);
                    let exported = if default { "default" } else { local };
                    names.insert(exported.to_owned(), local.to_owned());
                };
                match child.kind() {
                    "export_clause" => {
                        let mut clause = child.walk();
                        for spec in child
                            .named_children(&mut clause)
                            .filter(|n| n.kind() == "export_specifier" && !type_only(*n))
                        {
                            if let Some(original) = spec.child_by_field_name("name") {
                                let exported =
                                    spec.child_by_field_name("alias").unwrap_or(original);
                                names.insert(
                                    text(exported, &parsed.source).to_owned(),
                                    text(original, &parsed.source).to_owned(),
                                );
                            }
                        }
                    }
                    "identifier" if default => add(child),
                    "function_declaration"
                    | "generator_function_declaration"
                    | "class_declaration" => {
                        if let Some(id) = child.child_by_field_name("name") {
                            add(id);
                        }
                    }
                    "lexical_declaration" | "variable_declaration" => {
                        let mut declarations = child.walk();
                        for declaration in child
                            .named_children(&mut declarations)
                            .filter(|n| n.kind() == "variable_declarator")
                        {
                            if let Some(id) = declaration
                                .child_by_field_name("name")
                                .filter(|n| n.kind() == "identifier")
                            {
                                add(id);
                            }
                        }
                    }
                    _ => (),
                }
                if names.len() > MAX_NAMES {
                    self.limited = true;
                    return None;
                }
            }
        }
        let result = names.get(name).cloned();
        self.exports.insert(file.to_owned(), names);
        result
    }

    // Modules::js uses the importing directory, not the file name. Reuse both
    // hits and misses within this scan only. Cache saturation never drops work.
    fn resolve_js(&mut self, from: &Path, spec: &str) -> Option<PathBuf> {
        let key = (from.parent()?.to_owned(), spec.to_owned());
        if let Some(path) = self.resolutions.get(&key) {
            return path.clone();
        }
        let path = self.modules.js(from, spec);
        if self.resolutions.len() < MAX_MODULES {
            self.resolutions.insert(key, path.clone());
        }
        path
    }

    fn link(
        &mut self,
        from: &Path,
        spec: &str,
        imported: &str,
        needle: &str,
    ) -> Option<&'static str> {
        let Some(target) = self.target.clone() else {
            return (imported == needle).then_some("named_import");
        };
        let mut file = self.resolve_js(from, spec)?;
        let mut name = imported.to_string();
        let mut seen = HashSet::new();
        for hop in 0..=MAX_LINKS {
            if file == target {
                return (self.exported_local(&file, &name).as_deref() == Some(needle))
                    .then_some(if hop == 0 { "direct" } else { "reexport" });
            }
            if !self.allowed.contains(&file) || !seen.insert(file.clone()) {
                return None;
            }
            let forwards = self.forwards(&file);
            let mut named = forwards.iter().filter(|row| row.exported == name);
            if let Some(edge) = named.next() {
                if named.next().is_some() {
                    return None;
                }
                file = self.resolve_js(&file, &edge.from)?;
                name = edge.imported.clone();
            } else {
                // Only an unambiguous single star can supply a missing named
                // export. Local declarations and explicit re-exports win.
                if name == "default" || self.exported_local(&file, &name).is_some() || self.limited
                {
                    return None;
                }
                let mut stars = forwards.iter().filter(|row| row.exported == "*");
                let star = stars.next()?;
                if stars.next().is_some() {
                    return None;
                }
                file = self.resolve_js(&file, &star.from)?;
            }
        }
        self.limited = true;
        None
    }
}

#[derive(Clone)]
struct Import {
    declaration: usize,
    imported: String,
    relation: &'static str,
    namespace: bool,
    line: usize,
}

pub struct Evidence {
    pub relation: &'static str,
    pub line: usize,
    pub namespace: bool,
}

pub enum Match {
    Bound(Evidence),
    Shadowed,
    Other,
}

#[derive(Default)]
pub struct Bindings<'a> {
    declarations: Option<&'a [(usize, usize)]>,
    names: HashMap<String, Import>,
    pub incomplete: bool,
}

impl<'a> Bindings<'a> {
    pub fn build(
        parsed: &'a source_index::ParsedSource,
        file: &Path,
        needle: &str,
        resolver: &mut Resolver,
    ) -> Self {
        let root = parsed.tree.root_node();
        let source = &parsed.source;
        let mut out = Self::default();
        if root.has_error() || root.descendant_count() > MAX_NODES {
            out.incomplete = true;
            return out;
        }
        for stmt in
            module_statements(parsed).filter(|s| s.kind() == "import_statement" && !type_only(*s))
        {
            let Some(spec) = module_name(stmt, source) else {
                continue;
            };
            walk_tree(stmt, MAX_NODES, |node| {
                let (name, local, decl, namespace) = match node.kind() {
                    "import_specifier" if !type_only(node) => {
                        let Some(name) = node.child_by_field_name("name") else {
                            return Visit::Prune;
                        };
                        (
                            text(name, source),
                            node.child_by_field_name("alias").unwrap_or(name),
                            node,
                            false,
                        )
                    }
                    "identifier" if node.parent().is_some_and(|p| p.kind() == "import_clause") => {
                        ("default", node, node, false)
                    }
                    "namespace_import" => {
                        let Some(local) = node.named_child(0).filter(|n| n.kind() == "identifier")
                        else {
                            return Visit::Prune;
                        };
                        (needle, local, local, true)
                    }
                    _ => return Visit::Continue,
                };
                if name.len() > 512
                    || local.byte_range().len() > 512
                    || out.names.len() >= MAX_NAMES
                {
                    out.incomplete = true;
                    return Visit::Stop;
                }
                if let Some(relation) = resolver.link(file, spec, name, needle) {
                    out.names.insert(
                        text(local, source).into(),
                        Import {
                            declaration: decl.id(),
                            imported: name.to_owned(),
                            line: decl.start_position().row + 1,
                            relation,
                            namespace,
                        },
                    );
                }
                Visit::Prune
            });
        }
        if out.names.is_empty() {
            return out;
        }
        // Preserve the binding coverage limit even for namespace-only imports
        // with no matching literal property.
        let shallow = parsed.sites.shallow.get_or_init(|| {
            let mut cursor = root.walk();
            let mut depth = 0;
            loop {
                if cursor.goto_first_child() {
                    depth += 1;
                    if depth > 128 {
                        return false;
                    }
                    continue;
                }
                while !cursor.goto_next_sibling() {
                    if !cursor.goto_parent() {
                        return true;
                    }
                    depth -= 1;
                }
            }
        });
        if !shallow {
            out.incomplete = true;
        } else if out.names.values().any(|import| !import.namespace) || source.contains(needle) {
            out.declarations = Some(parsed.table(&parsed.sites.declarations, || {
                let scopes = BridgeScopes::new(root, source.as_bytes());
                let mut links = Vec::new();
                // Tree-local identities only. Include all names regardless of
                // which target triggered the first scope analysis. A missing
                // link still means Shadowed when a name matches an import.
                walk_tree(root, MAX_NODES, |node| {
                    if matches!(node.kind(), "identifier" | "shorthand_property_identifier") {
                        if let Some(decl) = scopes.binding_declaration(node, text(node, source)) {
                            links.push((node.id(), decl.id()));
                        }
                    }
                    Visit::Continue
                });
                links.sort_unstable_by_key(|&(id, _)| id);
                links
            }));
        }
        out
    }

    pub fn has_bindings(&self) -> bool {
        self.declarations.is_some()
    }

    /// A namespace member can bind by the requested owner, a local alias
    /// by its own spelling. Exact reference matches are checked separately.
    pub fn may_match(&self, raw: &str, needle: &str) -> bool {
        self.has_bindings() && (raw == needle || self.names.contains_key(raw))
    }

    /// Match a single identifier, or the property of a namespace member.
    /// Never promote an unrelated object's same-spelled property.
    pub fn classify(&self, node: Node, source: &str, needle: &str) -> Match {
        let Some(links) = self.declarations else {
            return Match::Other;
        };
        let namespace = node.kind() == "property_identifier";
        let local = if namespace {
            if text(node, source) != needle {
                return Match::Other;
            }
            let Some(object) = node
                .parent()
                .filter(|n| n.kind() == "member_expression")
                .and_then(|n| n.child_by_field_name("object"))
                .filter(|n| n.kind() == "identifier")
            else {
                return Match::Other;
            };
            object
        } else if matches!(node.kind(), "identifier" | "shorthand_property_identifier") {
            node
        } else {
            return Match::Other;
        };
        let name = text(local, source);
        let Some(import) = self.names.get(name).filter(|i| {
            if namespace {
                i.namespace || i.imported == needle
            } else {
                !i.namespace
            }
        }) else {
            return Match::Other;
        };
        if links
            .binary_search_by_key(&local.id(), |&(id, _)| id)
            .map_or(true, |index| links[index].1 != import.declaration)
        {
            return Match::Shadowed;
        }
        Match::Bound(Evidence {
            relation: import.relation,
            line: import.line,
            namespace,
        })
    }
}
