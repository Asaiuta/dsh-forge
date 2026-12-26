//! Lazy, file-local syntax indexes. A site is a preorder position in exactly
//! one immutable parse, not a byte lookup (nodes can share spans). Keep no
//! borrowed nodes, query strings, module resolutions, or output rows here.
use super::{call_kind, callee_node, presence_check, walk_tree, walk_tree_with_state, Visit};
use crate::bindings::Bindings;
use crate::source_index::ParsedSource;
use std::sync::OnceLock;
use tree_sitter::Node;

pub(crate) const NODE_LIMIT: usize = 200_000;

#[derive(Default)]
pub(crate) struct FileFacts {
    references: OnceLock<Box<[Site]>>,
    calls: OnceLock<Box<[Site]>>,
    properties: OnceLock<Box<[PropertySite]>>,
    modules: OnceLock<Box<[u32]>>,
    pub(crate) shallow: OnceLock<bool>,
    pub(crate) declarations: OnceLock<Box<[(usize, usize)]>>,
}

// Input is capped at 8 MiB, and we only index trees within NODE_LIMIT.
struct Site {
    ordinal: u32,
    start: u32,
    end: u32,
}

impl Site {
    fn new(ordinal: u32, span: Node) -> Self {
        Self {
            ordinal,
            start: span.start_byte() as u32,
            end: span.end_byte() as u32,
        }
    }

    fn text<'a>(&self, source: &'a str) -> &'a str {
        source
            .get(self.start as usize..self.end as usize)
            .unwrap_or("")
    }
}

/// Top-level JS/TS import and export syntax only. The resolver must still
/// interpret each edge against this query's paths, config and target.
pub(crate) fn module_statements(parsed: &ParsedSource) -> impl Iterator<Item = Node<'_>> {
    let root = parsed.tree.root_node();
    debug_assert!(root.descendant_count() <= NODE_LIMIT);
    let sites = parsed.table(&parsed.sites.modules, || {
        let mut rows = Vec::new();
        let mut cursor = root.walk();
        if cursor.goto_first_child() {
            loop {
                let node = cursor.node();
                if node.is_named() && matches!(node.kind(), "import_statement" | "export_statement")
                {
                    rows.push(cursor.descendant_index() as u32);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        rows
    });
    let mut cursor = root.walk();
    sites.iter().map(move |&ordinal| {
        cursor.goto_descendant(ordinal as usize);
        cursor.node()
    })
}

/// Replay candidates in DFS order. An emitted reference prunes its entire
/// subtree, including nested sites (e.g. interpolated strings). Above the
/// cap only a live walk can count the nodes saved by query-specific pruning.
fn candidates<'tree>(
    parsed: &'tree ParsedSource,
    slot: &OnceLock<Box<[Site]>>,
    select: impl Fn(Node<'tree>) -> Option<Node<'tree>>,
    accept: impl Fn(&str) -> bool,
    mut visit: impl FnMut(Node<'tree>) -> Visit,
) -> bool {
    let root = parsed.tree.root_node();
    if root.descendant_count() > NODE_LIMIT {
        return walk_tree(root, NODE_LIMIT, visit);
    }
    let sites = parsed.table(slot, || {
        let mut sites = Vec::new();
        let mut ordinal = 0;
        walk_tree(root, NODE_LIMIT, |node| {
            if let Some(span) = select(node) {
                sites.push(Site::new(ordinal, span));
            }
            ordinal += 1;
            Visit::Continue
        });
        sites
    });
    let mut cursor = root.walk();
    let mut next = 0;
    for site in sites {
        if site.ordinal < next || !accept(site.text(&parsed.source)) {
            continue;
        }
        cursor.goto_descendant(site.ordinal as usize);
        let node = cursor.node();
        match visit(node) {
            Visit::Continue => (),
            Visit::Stop => return false,
            Visit::Prune => next = site.ordinal + node.descendant_count() as u32,
        }
    }
    true
}

pub(crate) fn references<'tree>(
    parsed: &'tree ParsedSource,
    needle: &str,
    binding_name: &str,
    aliases: &Bindings,
    visit: impl FnMut(Node<'tree>) -> Visit,
) -> bool {
    candidates(
        parsed,
        &parsed.sites.references,
        |node| {
            let kind = node.kind();
            (crate::references::is_identifier(kind) || matches!(kind, "string" | "string_literal"))
                .then_some(node)
        },
        |raw| {
            raw == needle
                || aliases.may_match(raw, binding_name)
                || raw
                    .strip_prefix(['\'', '"'])
                    .and_then(|s| s.strip_suffix(['\'', '"']))
                    == Some(needle)
        },
        visit,
    )
}

pub(super) fn calls<'tree>(
    parsed: &'tree ParsedSource,
    python: bool,
    literal: Option<&str>,
    visit: impl FnMut(Node<'tree>) -> Visit,
) -> bool {
    candidates(
        parsed,
        &parsed.sites.calls,
        |node| {
            if call_kind(node.kind()) {
                callee_node(node)
            } else if python
                && matches!(
                    node.kind(),
                    "import_statement"
                        | "import_from_statement"
                        | "export_statement"
                        | "export_declaration"
                )
            {
                Some(node)
            } else {
                None
            }
        },
        |raw| python || literal.is_none_or(|name| raw.contains(name)),
        visit,
    )
}

struct PropertySite {
    site: Site,
    // One-based index; zero denotes no enclosing check.
    parent_check: u32,
    check: Option<super::PresenceKind>,
}

fn property_sites(parsed: &ParsedSource) -> &[PropertySite] {
    parsed.table(&parsed.sites.properties, || {
        let mut rows = Vec::new();
        let mut ordinal = 0;
        walk_tree_with_state(parsed.tree.root_node(), NODE_LIMIT, |node, parent| {
            let (parent_kind, parent_check) = parent.unwrap_or(("", 0));
            let kind = node.kind();
            let check = super::presence_kind(node, &parsed.source);
            // A property access or pair may span a large subtree. Search only
            // its field/key, never the whole subtree per ancestor. A presence
            // check also needs all immediate children, including punctuation.
            let span = if check.is_some()
                || parent_check != 0
                || kind == "shorthand_property_identifier_pattern"
                || (parent_kind == "pair_pattern"
                    && matches!(kind, "property_identifier" | "string" | "string_fragment"))
            {
                Some(node)
            } else {
                super::property_field(node)
                    .map(|(field, _, _)| field)
                    .or_else(|| super::key_field(node))
            };
            if let Some(span) = span {
                rows.push(PropertySite {
                    site: Site::new(ordinal, span),
                    parent_check,
                    check,
                });
            }
            ordinal += 1;
            let own = if check.is_some() {
                rows.len() as u32
            } else {
                0
            };
            (Visit::Continue, (kind, own))
        });
        rows
    })
}

pub(super) fn properties<'tree>(
    parsed: &'tree ParsedSource,
    property: &str,
    quoted: &[String; 2],
    mut visit: impl FnMut(Node<'tree>, Option<Node<'tree>>, bool) -> Visit,
) -> bool {
    let root = parsed.tree.root_node();
    let source = &parsed.source;
    if root.descendant_count() > NODE_LIMIT {
        return walk_tree_with_state(root, NODE_LIMIT, |node, parent_state| {
            let own = super::presence_kind(node, source).is_some_and(|kind| {
                presence_check(
                    kind,
                    source.get(node.byte_range()).unwrap_or(""),
                    property,
                    quoted,
                )
            });
            let (parent, inherited) = parent_state.unzip();
            (
                visit(node, parent, own || inherited.unwrap_or(false)),
                (node, own),
            )
        });
    }
    let rows = property_sites(parsed);
    let mut own = vec![false; rows.len() + 1];
    let mut cursor = root.walk();
    for (i, row) in rows.iter().enumerate() {
        let inherited = own[row.parent_check as usize];
        let text = row.site.text(source);
        if !inherited && !text.contains(property) {
            continue;
        }
        cursor.goto_descendant(row.site.ordinal as usize);
        let node = cursor.node();
        own[i + 1] = row
            .check
            .is_some_and(|kind| presence_check(kind, text, property, quoted));
        let parent = cursor.goto_parent().then(|| cursor.node());
        if visit(node, parent, own[i + 1] || inherited) == Visit::Stop {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{query, source_index, v2::CursorStore};
    use serde_json::json;
    use std::fs;
    use std::sync::Arc;

    #[test]
    fn sparse_replay_preserves_node_identity_pruning_and_stop() {
        let path =
            std::env::temp_dir().join(format!("forge-ord-{}.tsx", crate::ledger::ticket_counter()));
        fs::write(&path, "/* 🐾 */ const f = (x:T) => <Box prop={x.foo}>hi</Box>;\nlet bad = a[; // error\nlet z = ['a', 'b'];").unwrap();
        let parsed = source_index::load(&path, "tsx").unwrap();
        let root = parsed.tree.root_node();
        assert!(root.has_error());
        let slot = OnceLock::new();
        for prune in [false, true] {
            let action = |node: Node| {
                if prune && matches!(node.kind(), "jsx_element" | "string") {
                    Visit::Prune
                } else {
                    Visit::Continue
                }
            };
            let mut expected = Vec::new();
            assert!(walk_tree(root, NODE_LIMIT, |node| {
                expected.push((node.id(), node.kind(), node.byte_range()));
                action(node)
            }));
            let mut actual = Vec::new();
            assert!(candidates(
                &parsed,
                &slot,
                Some,
                |_| true,
                |node| {
                    actual.push((node.id(), node.kind(), node.byte_range()));
                    action(node)
                }
            ));
            assert_eq!(actual, expected);
        }
        assert!(!candidates(&parsed, &slot, Some, |_| true, |_| Visit::Stop));
        source_index::invalidate(&path);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn warm_queries_rebind_unchanged_consumers_and_switch_names_and_properties() {
        let root =
            std::env::temp_dir().join(format!("forge-sites-{}", crate::ledger::ticket_counter()));
        fs::create_dir(&root).unwrap();
        let consumer = root.join("use.ts");
        let barrel = root.join("api.ts");
        fs::write(
            root.join("lib.ts"),
            "export function alpha(){}\nexport function bravo(){}",
        )
        .unwrap();
        fs::write(&barrel, "export {alpha as a, bravo as b} from './lib'").unwrap();
        fs::write(&consumer, "import {a as x, b as y} from './api';\nx(); y();\nfunction shadow(x:any) { x(); }\nif (obj.foo != null) obj.bar;\nconst {bar: z} = obj;").unwrap();
        let run = |dsl: &str| {
            let (value, _) =
                query::query(&json!({"root":root,"dsl":dsl}), &CursorStore::default()).unwrap();
            assert_eq!(value["complete"], true, "{value}");
            value["items"].as_array().unwrap().clone()
        };
        let calls = |name: &str| {
            let rows = run(&format!("unitCallers('lib.ts#{name}')"));
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0]["importRelation"], "reexport");
            rows[0]["callee"].clone()
        };
        let refs = || {
            run("refs('lib.ts#alpha')")
                .into_iter()
                .filter(|r| r["path"] == "use.ts" && r["startLine"] != 1)
                .map(|r| r["matchedName"].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(refs(), ["x"]);
        let parsed = source_index::load(&consumer, "typescript").unwrap();
        assert!(parsed.sites.declarations.get().is_some());
        assert!(parsed.sites.calls.get().is_none());
        assert_eq!(calls("bravo"), "y");
        assert_eq!(calls("alpha"), "x");
        let foo = run("slice('use.ts:4',prop='foo')");
        assert_eq!(foo.len(), 4);
        assert!(foo.iter().all(|r| r["role"] == "presence"));
        let bar = run("slice('use.ts:4',prop='bar')");
        assert_eq!(
            bar.iter().map(|r| &r["role"]).collect::<Vec<_>>(),
            ["consumer", "source"]
        );
        fs::write(&barrel, "export {bravo as a, alpha as b} from './lib'").unwrap();
        assert_eq!(refs(), ["y"]);
        assert_eq!(calls("alpha"), "y");
        fs::remove_file(barrel).unwrap();
        assert!(refs().is_empty());
        assert!(run("unitCallers('lib.ts#alpha')").is_empty());
        assert!(Arc::ptr_eq(
            &parsed,
            &source_index::load(&consumer, "typescript").unwrap()
        ));
        assert!(parsed.sites.calls.get().is_some() && parsed.sites.properties.get().is_some());
        source_index::reset(Some(&root));
        fs::remove_dir_all(root).unwrap();
    }
}
