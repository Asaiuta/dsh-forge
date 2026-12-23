//! Syntax-only diagnostics. JSON reports its first parse failure. CSS and
//! source grammars report bounded tree-sitter errors and missing tokens.
use crate::budget::V2Error;
use crate::collect::{diff_syntax_errors, FileSyntax, SyntaxErrorSet, SyntaxErrorSite};
use serde_json::{json, Value};
use std::path::Path;

fn format(path: &Path) -> Option<&'static str> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    match name.rsplit('.').next()? {
        "jsonc" => Some("jsonc"),
        "json"
            if ["tsconfig", "jsconfig"]
                .iter()
                .any(|prefix| name.starts_with(&format!("{prefix}."))) =>
        {
            Some("jsonc")
        }
        "json" => Some("json"),
        "css" => Some("css"),
        _ => None,
    }
}

fn parse_json(source: &str, language: &str) -> Option<Value> {
    let source = source.trim_start_matches('\u{feff}');
    let error = if language == "jsonc" {
        crate::jsonc::parse(source)
    } else {
        serde_json::from_str::<Value>(source)
    }
    .err()?;
    let message = error.to_string();
    let message = message.split(" at line ").next().unwrap_or(&message);
    Some(
        json!({"language":language,"line":error.line().max(1),"column":error.column().max(1),"message":message}),
    )
}

fn tree(path: &Path, source: &str, language: &'static str) -> Result<SyntaxErrorSet, V2Error> {
    FileSyntax::parse(path, source, language)
        .map(|syntax| syntax.errors(source))
        .ok_or_else(|| {
            V2Error::esyntax(
                format!("could not parse {}", path.display()),
                "check the source and retry",
            )
        })
}

pub fn site(language: &str, site: &SyntaxErrorSite) -> Value {
    let message = if site.signature.missing {
        format!("missing {}", site.kind)
    } else {
        site.kind.clone()
    };
    json!({"language":language,"line":site.row+1,"column":site.column+1,"message":message})
}

pub fn summary(issue: &Value) -> String {
    format!(
        "{}:{}:{} {} syntax error: {}",
        issue["path"].as_str().unwrap_or_default(),
        issue["line"],
        issue["column"],
        issue["language"].as_str().unwrap_or_default(),
        issue["message"].as_str().unwrap_or_default()
    )
}

/// Select the first new format error. An unchanged pre-existing JSON error
/// only identifies the first failure, so do not claim the rest parsed.
pub fn change(
    path: &Path,
    before: Option<&str>,
    after: &str,
    shown: &str,
) -> Result<Option<Value>, V2Error> {
    let Some(language) = format(path) else {
        return Ok(None);
    };
    let (mut issue, added) = if language == "css" {
        let errors = tree(path, after, language)?;
        if errors.truncated {
            return Err(V2Error::esyntax(
                "CSS diagnostic limit exceeded",
                "fix syntax before editing",
            ));
        }
        let Some(first) = errors.sites.first() else {
            return Ok(None);
        };
        let changed = if let Some(source) = before {
            let prior = tree(path, source, language)?;
            diff_syntax_errors(&prior, &errors).ok_or_else(|| {
                V2Error::esyntax(
                    "CSS diagnostic baseline truncated",
                    "fix syntax before editing",
                )
            })?
        } else {
            errors.sites.clone()
        };
        (
            site(language, changed.first().unwrap_or(first)),
            !changed.is_empty(),
        )
    } else {
        let Some(issue) = parse_json(after, language) else {
            return Ok(None);
        };
        let old = before.and_then(|s| parse_json(s, language));
        let unchanged = old.as_ref().zip(before).is_some_and(|(old, source)| {
            old["message"] == issue["message"]
                && old["column"] == issue["column"]
                && source
                    .split('\n')
                    .nth(old["line"].as_u64().unwrap() as usize - 1)
                    == after
                        .split('\n')
                        .nth(issue["line"].as_u64().unwrap() as usize - 1)
        });
        (issue, !unchanged)
    };
    issue["path"] = json!(shown);
    issue["introduced"] = json!(added);
    Ok(Some(issue))
}

pub fn require_valid(path: &Path, content: &str) -> Result<(), V2Error> {
    if let Some(issue) = change(path, None, content, &path.to_string_lossy())? {
        return Err(V2Error::esyntax(
            summary(&issue),
            "correct the proposed file before writing",
        ));
    }
    Ok(())
}

pub fn inspect(args: &Value, root: &str) -> Result<(Value, String), V2Error> {
    let root = Path::new(root).canonicalize()?;
    let names = match (args["path"].as_str(), args["files"].as_array()) {
        (Some(path), None) => vec![path],
        (None, Some(files)) if (1..=64).contains(&files.len()) => files
            .iter()
            .map(|name| {
                name.as_str().ok_or_else(|| {
                    V2Error::eparam("diagnostics expects file paths", "use an array of strings")
                })
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => {
            return Err(V2Error::eparam(
                "diagnostics needs 1-64 source paths",
                r#"use diagnostics(["a.json","style.css"])"#,
            ))
        }
    };
    let mut items = Vec::new();
    let mut complete = true;
    for name in names {
        let file = crate::static_query::canonical_file_for_query(&root, name)?;
        let path = file
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let (source, revision) = crate::read_v2::read_source(&file.to_string_lossy())?;
        let language = format(&file).or_else(|| crate::lang::detect_lang(&path));
        let (issues, truncated) = match language {
            Some(lang @ ("json" | "jsonc")) => (
                parse_json(&source, lang).into_iter().collect::<Vec<_>>(),
                false,
            ),
            Some(lang) => {
                let errors = tree(&file, &source, lang)?;
                (
                    errors.sites.iter().take(8).map(|s| site(lang, s)).collect(),
                    errors.truncated || errors.sites.len() > 8,
                )
            }
            None => (Vec::new(), false),
        };
        let status = if language.is_none() {
            "unsupported"
        } else if !issues.is_empty() {
            "failed"
        } else if truncated {
            "incomplete"
        } else {
            "passed"
        };
        complete &= !truncated && language.is_some();
        items.push(json!({"path":path,"revision":revision,"language":language,"status":status,"issues":issues,"truncated":truncated}));
    }
    Ok((
        json!({"items":items,"scanComplete":complete,"notes":["Syntax only. JSON stops at the first error."]}),
        String::new(),
    ))
}
