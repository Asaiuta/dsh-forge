//! The symbol tree emitted by the collector. JSON shape mirrors `AstSymbol`
//! in src/ast.ts so the TypeScript view/search helpers consume it unchanged:
//! optional fields are omitted when unset (serde skip_serializing_if).

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Symbol {
    pub name: String,
    pub qualified_name: String,
    pub kind: String,
    pub start_line: u32,
    pub end_line: u32,
    pub start_offset: u32,
    pub end_offset: u32,
    pub children: Vec<Symbol>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment_start_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment_start_offset: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_declaration: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_member: Option<bool>,
}

impl Symbol {
    /// Depth-first source order, with one iterator per open scope, not per sibling.
    pub fn preorder(roots: &[Self]) -> impl Iterator<Item = (usize, &Self)> {
        let mut scopes = vec![roots.iter()];
        std::iter::from_fn(move || loop {
            if let Some(symbol) = scopes.last_mut()?.next() {
                let depth = scopes.len() - 1;
                if !symbol.children.is_empty() {
                    scopes.push(symbol.children.iter());
                }
                return Some((depth, symbol));
            }
            scopes.pop();
        })
    }

    /// Public offsets are JavaScript UTF-16 indices. Tree-sitter and Rust
    /// string ranges use UTF-8 bytes in the same normalized, unmasked source.
    pub fn byte_span(&self, text: &str, include_comment: bool) -> (usize, usize) {
        let start = if include_comment {
            self.comment_start_offset.unwrap_or(self.start_offset)
        } else {
            self.start_offset
        };
        let mut units = 0;
        let mut from = None;
        for (byte, ch) in text.char_indices() {
            if units >= start {
                from.get_or_insert(byte);
            }
            if units >= self.end_offset {
                return (from.unwrap_or(byte), byte);
            }
            units += ch.len_utf16() as u32;
        }
        (from.unwrap_or(text.len()), text.len())
    }

    pub fn occupies_lines(&self, text: &str, include_comment: bool) -> bool {
        let (start, end) = self.byte_span(text, include_comment);
        text[..start]
            .rsplit('\n')
            .next()
            .unwrap_or("")
            .trim()
            .is_empty()
            && text[end..]
                .split('\n')
                .next()
                .unwrap_or("")
                .trim()
                .is_empty()
    }
}
