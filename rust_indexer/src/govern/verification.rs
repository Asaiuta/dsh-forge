//! Syntax-only discovery for verification. Parse exactly the bytes the host
//! already authorized and hashed. Only the host may open additional inputs.
use crate::{budget::V2Error, collect::FileSyntax, facts, lang};
use serde_json::{json, Value};
use std::path::Path;

pub fn imports(req: &Value) -> Result<(Value, String), V2Error> {
    let invalid = || {
        V2Error::eparam(
            "expected one JS/TS or Python verification input",
            "pass path and up to 512 KiB of UTF-8 source",
        )
    };
    let path = req["path"].as_str().ok_or_else(invalid)?;
    let language = lang::detect_lang(path)
        .filter(|lang| matches!(*lang, "typescript" | "tsx" | "javascript" | "python"))
        .ok_or_else(invalid)?;
    let source = req["source"]
        .as_str()
        .filter(|s| s.len() <= 512 * 1024)
        .ok_or_else(invalid)?;
    let Some((facts, mut partial)) = FileSyntax::parse(Path::new(path), source, language)
        .and_then(|syntax| facts::trace_facts_from_tree(&syntax.tree, source, language))
    else {
        return Ok((json!({"imports":[],"partial":true}), String::new()));
    };
    let mut imports = Vec::new();
    let mut unresolved = 0;
    let mut bytes = 0;
    let mut entries = 0;
    for row in ["imports", "requires", "modules"]
        .iter()
        .flat_map(|k| facts[*k].as_array().into_iter().flatten())
    {
        let Some(spec) = row["spec"].as_str() else {
            unresolved += 1;
            continue;
        };
        if row["unresolved"] == true
            || spec.is_empty()
            || spec.len() > 1024
            || (language == "python" && row["dynamic"] == true)
        {
            unresolved += 1;
            continue;
        }
        bytes += spec.len();
        if entries >= 256 || bytes > 16384 {
            partial = true;
            break;
        }
        entries += 1;
        let mut entry =
            json!({"spec":spec,"require":row["commonJs"]==true || row["importEquals"]==true});
        // A from-list can name child modules. Keep original names (before
        // aliases) within the same overall limits as module specifiers.
        if row["kind"] == "python_from" {
            let mut names = Vec::new();
            for name in row["names"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                bytes += name.len();
                if entries >= 256 || bytes > 16384 || name.len() > 1024 {
                    partial = true;
                    break;
                }
                entries += 1;
                names.push(name);
            }
            entry["names"] = json!(names);
        }
        imports.push(entry);
    }
    Ok((
        json!({"imports":imports,"partial":partial,"unresolved":unresolved}),
        String::new(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_literal_imports_and_reexports_are_followed() {
        let (result, _) = imports(&json!({"path":"a.js", "source":r#"// require('./ignored')
            export { f } from './f.js'; require('./c'); import(variable)"#}))
        .unwrap();
        assert_eq!(
            result["imports"],
            json!([{"spec":"./f.js","require":false},{"spec":"./c","require":true}])
        );
        assert_eq!(result["unresolved"], 1);
        let (result, _) = imports(&json!({"path":"a.py", "source":"from .foo import f"})).unwrap();
        assert_eq!(result["imports"][0]["spec"], ".foo");
        assert!(imports(&json!({"path":"a.js","source":" ".repeat(512*1024+1)})).is_err());
    }

    #[test]
    fn python_from_lists_keep_relative_levels_and_bound_aliases() {
        let source = "from .. import (core as calc, more)\nfrom pkg import utils as u";
        let (result, _) = imports(&json!({"path":"pkg/sub/a.py", "source":source})).unwrap();
        assert_eq!(result["imports"][0]["spec"], "..");
        assert_eq!(result["imports"][0]["names"], json!(["core", "more"]));
        assert_eq!(result["imports"][1]["names"], json!(["utils"]));
        let names = (0..300)
            .map(|i| format!("n{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let (result, _) =
            imports(&json!({"path":"a.py", "source":format!("from . import {names}")})).unwrap();
        assert_eq!(result["partial"], true);
        assert_eq!(result["imports"][0]["names"].as_array().unwrap().len(), 255);
    }
}
