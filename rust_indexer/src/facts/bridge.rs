//! Lexical bridge scopes: a port of `BridgeScopeIndex` in src/facts.ts.
//!
//! The WASM path resolves each `obj.member` bridge site against the lexical
//! declaration that binds `obj`, and records the declaration's byte span as a
//! stable `binding` key. Trace's `supplementBridgeBindings` re-parses any file
//! whose bridge sites lack that resolution (~25% of a JS corpus, sequentially,
//! through WASM), so producing it here removes a whole second parse.
//!
//! Only the bridge subset of lexical binding is retained: resolved receivers and
//! declaration spans. No tree survives the extraction.

use super::{children, field, line, walk_named, Step, JS_MAX_DEPTH};
use std::collections::HashMap;
use tree_sitter::Node;

const FUNCTIONS: &[&str] = &[
    "function_declaration",
    "generator_function_declaration",
    "function_expression",
    "function",
    "generator_function",
    "arrow_function",
    "method_definition",
];
const BLOCKS: &[&str] = &[
    "statement_block",
    "for_statement",
    "for_in_statement",
    "catch_clause",
    "switch_body",
    "class_body",
];
/// Alias chains have their own uncertainty boundary, independent of AST depth.
const MAX_ALIAS_HOPS: usize = 8;

/// A resolved receiver, shaped for `BridgeReceiver` in src/facts.ts.
#[derive(Clone, Debug, PartialEq)]
pub struct Receiver {
    pub object: String,
    pub via_alias: bool,
    pub uncertain: bool,
    /// A known local value rather than a workspace global.
    pub local: bool,
    /// Written through window/globalThis; a same-named local alias cannot bind it.
    pub qualified: bool,
    pub binding: Option<String>,
}

impl Receiver {
    fn plain(object: String, local: bool, uncertain: bool) -> Self {
        Receiver {
            object,
            via_alias: false,
            uncertain,
            local,
            qualified: false,
            binding: None,
        }
    }
    /// A known local value that resolves to no declaration (a keyword node).
    pub fn plain_local(object: String) -> Self {
        Self::plain(object, true, false)
    }
    fn is_bridge(&self) -> bool {
        self.qualified || self.via_alias
    }
}

/// `AliasFact` in src/facts.ts, with the declaration identity attached.
pub struct Alias {
    pub name: String,
    pub object: String,
    pub line: u64,
    pub top_level: bool,
    pub binding: String,
    pub reassigned: bool,
    pub uncertain: bool,
}

struct Decl<'t> {
    node: Node<'t>,
    value: Option<Node<'t>>,
    scope: usize,
    binding: String,
    reassigned: bool,
    assigned: Vec<Node<'t>>,
}

struct Scope {
    parent: Option<usize>,
    function: bool,
    declarations: HashMap<String, usize>,
}

pub struct BridgeScopes<'t> {
    src: &'t [u8],
    /// Pure-ASCII source: byte and UTF-16 columns coincide, so span keys skip
    /// the conversion entirely.
    ascii: bool,
    scopes: Vec<Scope>,
    by_node: HashMap<usize, usize>,
    decls: Vec<Decl<'t>>,
}

impl<'t> BridgeScopes<'t> {
    /// Index `root`, then mark the declarations that are written after binding.
    pub fn new(root: Node<'t>, src: &'t [u8]) -> Self {
        let mut scopes = BridgeScopes {
            src,
            ascii: src.is_ascii(),
            scopes: vec![Scope {
                parent: None,
                function: true,
                declarations: HashMap::new(),
            }],
            by_node: HashMap::new(),
            decls: Vec::new(),
        };
        // Visit writes only after indexing every declaration: a later binding
        // still shadows the outer scope at an earlier assignment site.
        let mut writes = Vec::new();
        let parent_kind = root.parent().map_or("", |node| node.kind());
        walk_named(root, (parent_kind, 0), |node, depth, &(kind, parent)| {
            let scope = scopes.index(node, kind, parent);
            let target = match node.kind() {
                "assignment_expression" | "augmented_assignment_expression" => field(node, "left"),
                "update_expression" => field(node, "argument"),
                _ => None,
            };
            if let Some(target) = target {
                writes.push((node, target));
            }
            if depth == JS_MAX_DEPTH {
                Step::Prune
            } else {
                Step::Enter((node.kind(), scope))
            }
        });
        for (node, target) in writes {
            scopes.record_write(node, target);
        }
        scopes
    }

    fn t(&self, node: Node) -> &'t str {
        node.utf8_text(self.src).unwrap_or("")
    }

    /// Whether columns are bytes (pure ASCII) or need UTF-16 conversion.
    pub fn ascii(&self) -> bool {
        self.ascii
    }

    fn text_of(&self, node: Node) -> String {
        self.t(node).to_string()
    }

    /// `propertyName`: the static property of a member access.
    fn property_name(&self, node: Node) -> Option<String> {
        let prop = field(node, "property")?;
        matches!(
            prop.kind(),
            "property_identifier" | "identifier" | "private_property_identifier"
        )
        .then(|| self.text_of(prop))
    }

    /// `spanKey(spanOf(node))` — the identity a resolved alias is matched by.
    fn span_key(&self, node: Node) -> String {
        let span = super::span_of(node, self.src, self.ascii);
        format!(
            "{}:{}-{}:{}",
            span.start.line, span.start.column, span.end.line, span.end.column
        )
    }

    fn add(&mut self, scope: usize, name: Node, node: Node<'t>, value: Option<Node<'t>>) {
        let key = self.text_of(name);
        if let Some(&existing) = self.scopes[scope].declarations.get(&key) {
            self.decls[existing].reassigned = true;
            return;
        }
        let binding = self.span_key(name);
        self.decls.push(Decl {
            node,
            value,
            scope,
            binding,
            reassigned: false,
            assigned: Vec::new(),
        });
        self.scopes[scope]
            .declarations
            .insert(key, self.decls.len() - 1);
    }

    /// Binding patterns: `this.names` in src/facts.ts.
    fn names(pattern: Node<'t>) -> Vec<Node<'t>> {
        if pattern.kind() == "identifier" {
            return vec![pattern];
        }
        let mut names = Vec::new();
        let mut pending = vec![pattern];
        while let Some(pattern) = pending.pop() {
            match pattern.kind() {
                "identifier" | "shorthand_property_identifier_pattern" => names.push(pattern),
                "pair_pattern" => pending.extend(field(pattern, "value")),
                "assignment_pattern" | "object_assignment_pattern" => {
                    pending.extend(field(pattern, "left"));
                }
                "required_parameter" | "optional_parameter" => {
                    pending.extend(field(pattern, "pattern").or_else(|| field(pattern, "name")));
                }
                "object_pattern" | "array_pattern" | "rest_pattern" | "formal_parameters" => {
                    pending.extend(children(pattern).into_iter().rev());
                }
                _ => {}
            }
        }
        names
    }

    fn index(&mut self, node: Node<'t>, parent_kind: &str, parent: usize) -> usize {
        let kind = node.kind();
        let function = FUNCTIONS.contains(&kind);
        let name = (function || kind == "class_declaration")
            .then(|| field(node, "name"))
            .flatten();
        if matches!(
            kind,
            "function_declaration" | "generator_function_declaration" | "class_declaration"
        ) {
            if let Some(name) = name.filter(|n| n.kind() == "identifier") {
                self.add(parent, name, node, None);
            }
        }
        let mut scope = parent;
        if function || BLOCKS.contains(&kind) {
            self.scopes.push(Scope {
                parent: Some(parent),
                function,
                declarations: HashMap::new(),
            });
            scope = self.scopes.len() - 1;
        }
        self.by_node.insert(node.id(), scope);
        if function {
            if let Some(params) = field(node, "parameters").or_else(|| field(node, "parameter")) {
                for param in Self::names(params) {
                    self.add(scope, param, param, None);
                }
            }
            if let Some(name) = name.filter(|n| n.kind() == "identifier") {
                if matches!(
                    kind,
                    "function_expression" | "function" | "generator_function"
                ) {
                    self.add(scope, name, node, None);
                }
            }
        }
        if kind == "catch_clause" {
            if let Some(param) = field(node, "parameter") {
                for bound in Self::names(param) {
                    self.add(scope, bound, param, None);
                }
            }
        }
        if kind == "variable_declarator" {
            let pattern = field(node, "name");
            let value = field(node, "value");
            // Only `var` escapes the block to the nearest function scope.
            let mut owner = scope;
            if parent_kind == "variable_declaration" {
                while !self.scopes[owner].function {
                    match self.scopes[owner].parent {
                        Some(parent) => owner = parent,
                        None => break,
                    }
                }
            }
            if let Some(pattern) = pattern {
                let bound = pattern.kind() == "identifier";
                for name in Self::names(pattern) {
                    self.add(owner, name, node, if bound { value } else { None });
                }
            }
        }
        if kind == "import_specifier" {
            if let Some(local) = field(node, "alias").or_else(|| field(node, "name")) {
                if local.kind() == "identifier" {
                    self.add(scope, local, node, None);
                }
            }
        } else if kind == "identifier"
            && matches!(parent_kind, "import_clause" | "namespace_import")
        {
            self.add(scope, node, node, None);
        }
        scope
    }

    /// `this.writes`: a later assignment invalidates an initializer as an alias.
    fn record_write(&mut self, node: Node<'t>, target: Node<'t>) {
        for name in Self::names(target) {
            if let Some(declaration) = self.declaration(node, self.t(name)) {
                self.decls[declaration].reassigned = true;
                if let Some(value) = field(node, "right") {
                    self.decls[declaration].assigned.push(value);
                }
            }
        }
    }

    fn declaration(&self, node: Node, name: &str) -> Option<usize> {
        let mut scope = *self.by_node.get(&node.id())?;
        loop {
            if let Some(&found) = self.scopes[scope].declarations.get(name) {
                return Some(found);
            }
            scope = self.scopes[scope].parent?;
        }
    }

    /// Only a unique, unmodified local declaration is usable as import evidence.
    pub(crate) fn binding_declaration(&self,node:Node,name:&str)->Option<Node<'t>> {
        let decl=&self.decls[self.declaration(node,name)?];
        (!decl.reassigned).then_some(decl.node)
    }

    pub fn receiver(&self, node: Node<'t>) -> Receiver {
        self.resolve(node, Vec::new())
    }

    fn qualified(&self, node: Node<'t>) -> Option<Receiver> {
        if node.kind() != "member_expression" {
            return None;
        }
        let base = field(node, "object")?;
        if base.kind() != "identifier" || !matches!(self.t(base), "window" | "globalThis") {
            return None;
        }
        let member = self.property_name(node)?;
        let shadowed = self.declaration(base, self.t(base)).is_some();
        Some(Receiver {
            qualified: true,
            ..Receiver::plain(member, false, shadowed)
        })
    }

    /// Resume an alias or compound expression only if the preceding candidate
    /// was not a bridge. Alias cycle detection is local to the active path.
    fn resolve(&self, mut node: Node<'t>, mut seen: Vec<usize>) -> Receiver {
        enum Frame<'t> {
            Alias {
                id: usize,
                name: Node<'t>,
                next_write: usize,
            },
            Expression {
                node: Node<'t>,
                rest: std::vec::IntoIter<Node<'t>>,
            },
        }
        let mut frames = Vec::new();
        'visit: loop {
            let kind = node.kind();
            if kind == "parenthesized_expression" {
                if let Some(inner) = node.named_child(0) {
                    node = inner;
                    continue;
                }
            }
            let mut value = if kind == "identifier" {
                let text = self.t(node);
                match self.declaration(node, text) {
                    None => Receiver::plain(text.into(), false, false),
                    Some(id) if seen.contains(&id) => Receiver::plain(text.into(), true, false),
                    Some(id) if seen.len() >= MAX_ALIAS_HOPS => Receiver {
                        via_alias: true,
                        binding: Some(self.decls[id].binding.clone()),
                        ..Receiver::plain(text.into(), false, true)
                    },
                    Some(id) => {
                        seen.push(id);
                        frames.push(Frame::Alias {
                            id,
                            name: node,
                            next_write: 0,
                        });
                        if let Some(initial) = self.decls[id].value {
                            node = initial;
                            continue;
                        }
                        Receiver::plain(text.into(), true, false)
                    }
                }
            } else if let Some(receiver) = self.qualified(node) {
                receiver
            } else {
                // Values do not inherit the identity of their fields or bodies.
                if !FUNCTIONS.contains(&kind) && !matches!(kind, "object" | "array" | "class") {
                    let mut rest = children(node).into_iter();
                    if let Some(first) = rest.next() {
                        frames.push(Frame::Expression { node, rest });
                        node = first;
                        continue;
                    }
                }
                Receiver::plain(self.text_of(node), true, false)
            };

            while let Some(parent) = frames.pop() {
                match parent {
                    Frame::Alias {
                        id,
                        name,
                        next_write,
                    } => {
                        let decl = &self.decls[id];
                        let bridge = value.is_bridge();
                        if !bridge {
                            if let Some(&assigned) = decl.assigned.get(next_write) {
                                frames.push(Frame::Alias {
                                    id,
                                    name,
                                    next_write: next_write + 1,
                                });
                                node = assigned;
                                continue 'visit;
                            }
                        }
                        seen.pop();
                        value = Receiver {
                            object: if bridge {
                                value.object
                            } else {
                                self.text_of(name)
                            },
                            via_alias: bridge,
                            uncertain: bridge && (value.uncertain || decl.reassigned),
                            local: !bridge,
                            qualified: false,
                            binding: Some(decl.binding.clone()),
                        };
                    }
                    Frame::Expression {
                        node: expr,
                        mut rest,
                    } => {
                        // Conditional/fallback/call expressions keep only the
                        // first bridge as uncertain evidence, never a choice.
                        if value.is_bridge() {
                            value.uncertain = true;
                            value.via_alias = true;
                            value.qualified = false;
                        } else if let Some(next) = rest.next() {
                            frames.push(Frame::Expression { node: expr, rest });
                            node = next;
                            continue 'visit;
                        } else if frames.is_empty() {
                            // Parents inspect only is_bridge(). Materializing the
                            // text of every failed ancestor would be quadratic.
                            value = Receiver::plain(self.text_of(expr), true, false);
                        }
                    }
                }
            }
            return value;
        }
    }

    /// `this.alias`: a declaration whose initializer resolves to a bridge root.
    pub fn alias(&self, name: &str, value: Node<'t>) -> Option<Alias> {
        let declaration = self.declaration(value, name)?;
        let decl = &self.decls[declaration];
        let identifier = field(decl.node, "name");
        let resolved = match identifier {
            Some(identifier) if identifier.kind() == "identifier" => self.receiver(identifier),
            _ => self.resolve(decl.value.unwrap_or(value), vec![declaration]),
        };
        if !resolved.is_bridge() {
            return None;
        }
        Some(Alias {
            name: name.to_string(),
            object: resolved.object,
            line: line(decl.node),
            top_level: self.scopes[decl.scope].parent.is_none(),
            binding: decl.binding.clone(),
            reassigned: decl.reassigned,
            uncertain: resolved.uncertain,
        })
    }
}
