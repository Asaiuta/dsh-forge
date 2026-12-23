//! Symbol changes from two ledger snapshots. Never open the current file.
//! Match unchanged overloads first, then pair remaining same-name declarations
//! in source order. Duplicate names are explicitly identified as ambiguous.
use crate::collect::{FileSyntax, Utf16Map};
use crate::lang;
use crate::symbol::Symbol;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

pub const MAX_FILES: usize = 50;
pub const MAX_CHANGES: usize = 64;
const PER_FILE: usize = 12;
const MAX_DEFINITIONS: usize = 20_000;
const MAX_HASH_BYTES: usize = 64 * 1024 * 1024;

struct Definition {
    line: u32,
    end: u32,
    depth: usize,
    digest: [u8; 32],
}
type Symbols = BTreeMap<(String, String), Vec<Definition>>;

fn definitions(path: &str, raw: &str) -> Result<Symbols, &'static str> {
    let mut out = Symbols::new();
    if raw.is_empty() { return Ok(out); }
    let source = crate::read_v2::normalize(raw);
    let symbols = if let Some(language) = lang::detect_lang(path) {
        let syntax = FileSyntax::parse(Path::new(path), &source, language).ok_or("noParser")?;
        let (symbols, partial) = syntax.symbols(&source, language);
        if partial { return Err("parseErrors"); }
        symbols
    } else if crate::geo::detect_geo_lang(path).is_some() {
        crate::geo::extract_symbols(path, &source).0
    } else {
        return Err("unsupportedLanguage");
    };
    let offsets = Utf16Map::new(&source);
    let mut pending: Vec<(&Symbol, usize)> = symbols.iter().rev().map(|s| (s,0)).collect();
    let mut hashed = 0usize;
    let mut count = 0usize;
    while let Some((symbol, depth)) = pending.pop() {
        count += 1;
        if count > MAX_DEFINITIONS { return Err("definitionLimit"); }
        let start = offsets.to_byte(symbol.start_offset);
        let end = offsets.to_byte(symbol.end_offset);
        let text = source.get(start..end).ok_or("invalidRange")?;
        hashed = hashed.saturating_add(text.len());
        if hashed > MAX_HASH_BYTES { return Err("hashLimit"); }
        out.entry((symbol.qualified_name.clone(),symbol.kind.clone())).or_default()
            .push(Definition { line:symbol.start_line, end:symbol.end_line, depth, digest: Sha256::digest(text.as_bytes()).into() });
        pending.extend(symbol.children.iter().rev().map(|child| (child,depth+1)));
    }
    Ok(out)
}

pub struct Changes {
    pub rows: Vec<Value>,
    pub total: usize,
}

pub fn compare(path: &str, before: &str, after: &str) -> Result<Changes, &'static str> {
    let mut old = definitions(path, before)?;
    let mut new = definitions(path, after)?;
    for key in new.keys() {
        if !old.contains_key(key) { old.insert(key.clone(), Vec::new()); }
    }
    let mut changes = Changes { rows: vec![], total: 0 };
    for ((name, kind), left) in old {
        let right = new.remove(&(name.clone(), kind.clone())).unwrap_or_default();
        let ambiguous = left.len() > 1 || right.len() > 1;
        let mut identical = BTreeMap::<_, Vec<usize>>::new();
        for (index, definition) in right.iter().enumerate().rev() {
            identical.entry(definition.digest).or_default().push(index);
        }
        let mut matched = vec![false; right.len()];
        let left = left.iter().filter(|item| {
            if let Some(index) = identical.get_mut(&item.digest).and_then(Vec::pop) {
                matched[index] = true;
                false
            } else { true }
        }).collect::<Vec<_>>();
        let right = right.iter().enumerate().filter_map(|(i,item)| (!matched[i]).then_some(item)).collect::<Vec<_>>();
        for index in 0..left.len().max(right.len()) {
            changes.total += 1;
            if changes.rows.len() >= PER_FILE { continue; }
            let a = left.get(index);
            let b = right.get(index);
            let change = if a.is_none() { "added" } else if b.is_none() { "removed" } else { "modified" };
            let mut row = json!({"path":path,"qualifiedName":name,"kind":kind,"change":change,
                "depth":b.or(a).unwrap().depth, "evidence":"snapshot_ast"});
            if let Some(def) = a { row["before"] = json!([def.line, def.end]); }
            if let Some(def) = b { row["after"] = json!([def.line, def.end]); }
            if ambiguous { row["ambiguousIdentity"] = json!(true); }
            changes.rows.push(row);
        }
    }
    Ok(changes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_changes_in_original_source_coordinates_and_ignores_line_shifts() {
        let a = "\u{feff}// 你好🧭\r\nfunction same() { return 2; }\r\nfunction change() { return 1; }\nfunction old() {}";
        let b = "// 你好🧭\n\nfunction same() { return 2; }\nfunction change() { return 3; }\nfunction next() {}";
        let delta = compare("gone.ts",a,b).unwrap();
        assert_eq!(delta.total,3);
        let changes:Vec<_> = delta.rows.iter().map(|row|(row["qualifiedName"].as_str().unwrap(),row["change"].as_str().unwrap())).collect();
        assert_eq!(changes,[("change","modified"),("next","added"),("old","removed")]);
        assert_eq!(delta.rows[0]["before"],json!([3,3]));
        assert_eq!(delta.rows[0]["after"],json!([4,4]));
    }

    #[test]
    fn counts_bounded_results_and_declines_partial_syntax() {
        let body = (0..18).map(|i|format!("fn f{i}() {{}}\n")).collect::<String>();
        let delta = compare("a.rs","",&body).unwrap();
        assert_eq!(delta.total,18);
        assert_eq!(delta.rows.len(),PER_FILE);
        assert!(compare("a.rs",&body,"fn (").is_err());
        assert!(compare("a.bin","","hello").is_err());
    }

    #[test]
    fn sfc_same_line_and_duplicate_definitions_are_compared_by_exact_body() {
        let delta = compare("Page.vue", "<template>🧭</template><script>function x() {} function y() {}</script>",
            "<template>🧭</template><script>function x() {} function y() { work() }</script>").unwrap();
        assert_eq!(delta.total,1);
        assert_eq!(delta.rows[0]["qualifiedName"], "y");
        let a = "def f():\n    return 1\ndef f():\n    return 2\n";
        let b = "def f():\n    return 2\ndef f():\n    return 3\n";
        let result = compare("x.py",a,b).unwrap();
        assert_eq!(result.total,1);
        assert_eq!(result.rows[0]["ambiguousIdentity"],true);
    }
}
