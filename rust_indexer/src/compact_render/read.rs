//! Display-only data stays out of the SDK value and its serialized page budget.
use super::{displayed_rev, label};
use crate::budget::READ_WINDOW_BYTES;
use serde_json::Value;
use std::fmt::Write;

/// Text already contains absolute line numbers and per-line clipping markers.
/// They cannot be recovered from the clipped source in `items[].text`.
pub(crate) enum ReadDisplay {
    Text {
        path: String,
        numbered: String,
        tail: bool,
    },
    Hex {
        path: String,
        bytes: u64,
    },
    Batch,
    Formatted(String),
}

impl ReadDisplay {
    /// Only a direct `read` RPC emits the legacy envelope, as its final output.
    pub(crate) fn rpc((value, display): (Value, Self)) -> (Value, String) {
        let text = display.render(&value, false);
        (value, text)
    }

    pub(crate) fn query(self, value: &Value) -> String {
        self.render(value, true)
    }

    fn render(self, value: &Value, compact: bool) -> String {
        let item = &value["items"][0];
        let revision = value["snapshot"].as_str().unwrap_or_default();
        let rev = displayed_rev(item, revision);
        let total = &value["total"];
        match self {
            Self::Formatted(text) => text,
            Self::Batch => {
                let mut text = String::new();
                write_batch(&mut text, value, compact).unwrap();
                text
            }
            Self::Hex { path, bytes } => {
                let text = item["text"].as_str().unwrap_or_default();
                let (mut out, suffix) = if compact {
                    let mut shown = label(&path);
                    // The reader reserves 512 bytes in addition to the raw path.
                    if text.len() + shown.len() + 512 > READ_WINDOW_BYTES {
                        shown = "[label omitted]".into();
                    }
                    (
                        format!("{shown} hex [revision={rev}]\n{text}\n("),
                        ")".to_string(),
                    )
                } else {
                    (
                        format!("<path>{path}</path>\n<type>hex</type>\n<content>\n{text}\n\n("),
                        format!(")\n</content>\n[revision={rev}]"),
                    )
                };
                if value["complete"] == true {
                    write!(out, "End of file - total {total} hex rows ({bytes} bytes)").unwrap();
                } else {
                    write!(
                        out,
                        "Showing hex rows {}-{} of {total}. Continue with ",
                        item["startLine"], item["endLine"]
                    )
                    .unwrap();
                    let next = &value["nextOffset"];
                    let hint = format!(
                        r#"read({}, format="hex", offset={next})."#,
                        serde_json::json!(path)
                    );
                    if out.len() + hint.len() + suffix.len() <= READ_WINDOW_BYTES {
                        out.push_str(&hint);
                    } else {
                        write!(out, r#"format="hex", offset={next}."#).unwrap();
                    }
                }
                out.push_str(&suffix);
                out
            }
            Self::Text {
                path,
                numbered,
                tail,
            } => {
                if item.is_null() {
                    let note = format!("(offset is past the last line; total {total} lines)");
                    return if compact {
                        format!("{} EOF [revision={rev}]\n{note}", label(&path))
                    } else {
                        format!("<path>{path}</path>\n<type>file</type>\n<content>\n{note}\n</content>\n[revision={rev}]")
                    };
                }
                let range = format!("{}-{}", item["startLine"], item["endLine"]);
                let file_lines = &item["fileLines"];
                let eof = item["eof"] == true;
                let symbol = item["symbol"].as_str();
                let notes = value["notes"].as_array().map_or(&[][..], Vec::as_slice);
                let mut label_end = 0;
                let mut out = if compact {
                    let mut head = label(&path);
                    if let Some(name) = symbol {
                        head.push('#');
                        head.push_str(&label(name));
                    }
                    label_end = head.len();
                    write!(head, " L{range}/{file_lines}").unwrap();
                    if eof {
                        head.push_str(" EOF");
                    }
                    if let Some(next) = value["nextOffset"].as_u64() {
                        write!(head, " nextOffset={next}").unwrap();
                    }
                    if item["capped"] == true || item["displayTruncated"] == true {
                        head.push_str(" [truncated]");
                    }
                    write!(head, " [revision={rev}]\n<content>\n{numbered}\n</content>").unwrap();
                    head
                } else {
                    format!("<path>{path}</path>\n<type>file</type>\n<content>\n{numbered}\n")
                };
                for note in notes.iter().filter_map(Value::as_str) {
                    write!(out, "\n{note}").unwrap();
                }
                if item["capped"] == true {
                    if tail {
                        write!(
                            out,
                            "\n(Tail output capped. Showing trailing lines {range} of {total}.)"
                        )
                        .unwrap();
                    } else {
                        write!(
                            out,
                            "\n(Output capped. Showing lines {range}. Use offset={} to continue.)",
                            item["endLine"].as_u64().unwrap() + 1
                        )
                        .unwrap();
                    }
                } else if !compact || (symbol.is_none() && !notes.is_empty()) {
                    // The compact symbol header already carries the qualified name and range.
                    if let Some(name) = symbol {
                        write!(out, "\n(Symbol {name}: lines {range} of {file_lines}.)").unwrap();
                    } else if !eof {
                        write!(out, "\n(Requested lines {range} of {file_lines}.)").unwrap();
                    } else {
                        write!(out, "\n(End of file - total {total} lines)").unwrap();
                    }
                }
                if !compact {
                    write!(out, "\n</content>\n[revision={rev}]").unwrap();
                } else if out.len() > READ_WINDOW_BYTES {
                    // Escaping a control-heavy label can exceed the raw bytes reserved for it.
                    // Keep the selected lines intact; the SDK still carries the exact label.
                    let short = format!("{}#[symbol omitted]", label(&path));
                    if symbol.is_some() && out.len() - label_end + short.len() <= READ_WINDOW_BYTES
                    {
                        out.replace_range(..label_end, &short);
                    } else {
                        out.replace_range(..label_end, "[label omitted]");
                    }
                }
                out
            }
        }
    }
}

/// Count the original channel without constructing candidate strings during
/// the fragment binary search. The same formatter produces direct RPC pages.
pub(crate) fn batch_bytes(value: &Value) -> usize {
    struct Bytes(usize);
    impl Write for Bytes {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            self.0 += s.len();
            Ok(())
        }
    }
    let mut bytes = Bytes(0);
    write_batch(&mut bytes, value, false).unwrap();
    bytes.0
}

fn write_batch(out: &mut impl Write, value: &Value, compact: bool) -> std::fmt::Result {
    let items = value["items"].as_array().unwrap();
    let delivered = items
        .iter()
        .filter(|row| row.get("error").is_none())
        .count();
    let failed = value["failed"].as_u64().unwrap_or_default();
    let more = value["pageComplete"] == false;
    write!(
        out,
        "[batch deliveredThisPage={delivered}, failed={failed}, more={more}"
    )?;
    if let Some(cursor) = value["nextCursor"].as_str() {
        write!(out, r#", continue with read(cursor="{cursor}")"#)?;
    }
    if failed > 0 {
        out.write_str(", retry only failed selections")?;
    }
    if !compact {
        write!(out, ", snapshot={}", value["snapshot"].as_str().unwrap())?;
    }
    out.write_char(']')?;
    for row in items {
        let path = row["path"].as_str().unwrap();
        out.write_char('\n')?;
        if compact && path.chars().any(|ch| ch < ' ') {
            out.write_str(&label(path))?;
        } else {
            out.write_str(path)?;
        }
        if let Some(error) = row.get("error") {
            write!(
                out,
                "\nerror: {}: {}\nrecover: {}",
                error["code"].as_str().unwrap(),
                error["message"].as_str().unwrap(),
                error["recover"].as_str().unwrap()
            )?;
            continue;
        }
        write!(out, " L{}-{}", row["startLine"], row["endLine"])?;
        if !compact || row["complete"] != true || row["offset"] != 0 {
            write!(out, " [{}:{}/{}]", row["offset"], row["end"], row["total"])?;
        }
        let revision = row["revision"].as_str().unwrap();
        if compact {
            writeln!(out, " revision={}", displayed_rev(row, revision))?;
        } else {
            writeln!(out, "\n[revision={revision}]")?;
        }
        out.write_str(row["text"].as_str().unwrap())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn long_hex_continuation_keeps_body_and_offset_within_budget() {
        let path = "segment/".repeat(110) + "data.bin";
        let body = "0".repeat(READ_WINDOW_BYTES - path.len() - 512);
        let value = json!({
            "items":[{"text":body, "startLine":1, "endLine":706}],
            "snapshot":"e".repeat(64), "nextOffset":707, "total":1500, "complete":false
        });
        for compact in [false, true] {
            let display = ReadDisplay::Hex {
                path: path.clone(),
                bytes: 24_000,
            };
            let text = display.render(&value, compact);
            assert!(text.len() <= READ_WINDOW_BYTES);
            assert!(text.contains(&path) && text.contains(&body));
            assert!(text.contains(r#"format="hex", offset=707"#));
        }
    }
}
