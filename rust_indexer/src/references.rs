//! Syntax-level reference sites. Non-code mentions stay in full-text search.
use crate::bindings::{self,Bindings,Match,Resolver};
use crate::budget::{CURSOR_TOTAL_BYTES,V2Error,json_bytes};
use crate::source_index::ParsedSource;
use crate::static_query::{Visit, index::{self, NODE_LIMIT}};
use serde_json::{Value,json};
use std::path::Path;

pub(crate) fn is_identifier(kind:&str)->bool {
    matches!(kind,"identifier"|"type_identifier"|"field_identifier"|"property_identifier"|
        "shorthand_property_identifier"|"shorthand_property_identifier_pattern"|"namespace_identifier"|
        "package_identifier"|"simple_identifier"|"constant"|"self"|"name")
}

fn role(node:tree_sitter::Node)->&'static str {
    let Some(parent)=node.parent() else{return "identifier";};
    match parent.kind(){
        "import_specifier"|"namespace_import"|"import_clause"|"export_specifier"|"aliased_import"|
        "import_from_statement"|"import_statement"|"use_declaration"|"use_as_clause"|"use_list"=>"import",
        "function_declaration"|"function_definition"|"function_item"|"method_declaration"|
        "method_definition"|"class_definition"|"class_declaration"|"variable_declarator"|
        "class_specifier"|"type_alias_declaration"|"struct_item"|"enum_item"|"trait_item"|
        "interface_declaration"|"const_item"|"static_item"|"type_item"|"parameters"|
        "formal_parameters"|"parameter"|"required_parameter"|"optional_parameter"|"let_declaration"
            if parent.child_by_field_name("name")==Some(node) || parent.child_by_field_name("pattern")==Some(node) ||
                matches!(parent.kind(),"formal_parameters"|"parameters")=>"declaration",
        "pair" if parent.child_by_field_name("key")==Some(node)=>"dispatch_key",
        _ if matches!(node.kind(),"property_identifier"|"field_identifier")=>"dispatch_key",
        _=>"identifier",
    }
}

fn snippet(source:&str, node:tree_sitter::Node)->String{
    let start=node.start_byte();
    let mut low=start.saturating_sub(node.start_position().column.min(120));
    while !source.is_char_boundary(low){low+=1;}
    source[low..].chars().take_while(|c|*c!='\n').take(300).collect()
}

/// Returns false when bounded syntax traversal omitted sites.
pub fn rows(parsed:&ParsedSource,language:&str,absolute:&Path,path:&str,needle:&str,binding_name:&str,target_file:bool,
    resolver:&mut Resolver,rows:&mut Vec<Value>,bytes:&mut usize)->Result<bool,V2Error> {
    let root=parsed.tree.root_node();
    let source=&parsed.source;
    let aliases=if bindings::is_js(language) && !parsed.partial {
        Bindings::build(parsed,absolute,binding_name,resolver)
    } else {Bindings::default()};
    let needs_binding = target_file && !resolver.target_matches(absolute);
    // Resolve imports first: a renamed re-export need not contain the needle.
    // With no possible row, the walk would never prune a subtree.
    if !aliases.has_bindings() && (needs_binding || !source.contains(needle)) {
        return Ok(!aliases.incomplete && root.descendant_count() <= NODE_LIMIT);
    }
    let finished = index::references(parsed, needle, binding_name, &aliases, |node| {
        let kind = node.kind();
        let is_key = matches!(kind, "string" | "string_literal");
        if !is_key && !is_identifier(kind) {
            return Visit::Continue;
        }
        let raw = source.get(node.byte_range()).unwrap_or("");
        let actual = if is_key {
            // Strings never participate in Bindings::classify.
            let key = raw.strip_prefix(['\'', '"']).and_then(|s| s.strip_suffix(['\'', '"']));
            if key != Some(needle) || needs_binding || !node.parent().is_some_and(|p| {
                matches!(p.kind(), "subscript_expression" | "subscript" | "element_access_expression")
                    || p.kind() == "pair" && p.child_by_field_name("key") == Some(node)
            }) {
                return Visit::Continue;
            }
            needle
        } else {
            raw
        };
        if actual.len() > 512 || (actual != needle && !aliases.has_bindings()) {
            return Visit::Continue;
        }
        let binding = aliases.classify(node, source, binding_name);
        if (actual != needle || needs_binding) && !matches!(binding, Match::Bound(_)) {
            return Visit::Continue;
        }
        let kind = if is_key { "dispatch_key" } else { role(node) };
        let binding = match binding {
            Match::Bound(value) => Some(value),
            Match::Shadowed if kind != "declaration" => return Visit::Continue,
            _ => None,
        };
        let start=node.start_position();
        let confidence=if parsed.partial {"candidate"} else if kind=="declaration" {"resolved"}
            else if binding.is_some() {"likely"} else {"candidate"};
        let mut row=json!({
            "path":path,"startLine":start.row+1,"endLine":node.end_position().row+1,
            "column":start.column+1,"startByte":node.start_byte(),"endByte":node.end_byte(),
            "text":snippet(source,node),"revision":parsed.revision,"matchedName":actual,
            "kind":kind,"confidence":confidence,
            "evidence":if binding.is_some() {"import_binding"} else {"syntax"}
        });
        if let Some(e)=binding {
            row["importLine"]=json!(e.line);
            row["importRelation"]=json!(e.relation);
        }
        *bytes+=json_bytes(&row)+1;
        if *bytes>CURSOR_TOTAL_BYTES {return Visit::Stop;}
        rows.push(row);
        Visit::Prune
    });
    if *bytes>CURSOR_TOTAL_BYTES {return Err(V2Error::epage("reference results exceed the cursor buffer","restrict the path or symbol"));}
    Ok(finished && !aliases.incomplete)
}
