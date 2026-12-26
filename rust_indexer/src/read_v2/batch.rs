//! Page-local grouping. Only the source is shared; indexes, character offsets,
//! errors and revision bindings belong to the original selections.
use super::{
    decode_source, decode_text, scan_open, scan_text_open, symbol_language, symbol_lines,
    symbol_range, OpenInput, QueryBatch, Selection, SelectionRead, V2Error, READ_SOURCE_BYTES,
    READ_WINDOW_BYTES,
};
use crate::semantic_index::Batch;
use crate::source_index::Summary;
use std::io::Seek;
use std::path::Path;
use std::sync::Arc;

type Item = Result<SelectionRead, V2Error>;

struct Target {
    path: String,
    indexes: Vec<usize>,
}

struct Group {
    opened: OpenInput,
    targets: Vec<Target>,
    change: Option<i128>,
}

// A Windows alternate stream shares the base file's volume and file ID.
// On platforms without stable IDs only coalesce identical resolved names.
fn shareable(path: &str, input: &OpenInput) -> bool {
    cfg!(any(unix, windows))
        && input.identity.1 != 0
        && !(cfg!(windows)
            && Path::new(path)
                .file_name()
                .is_some_and(|s| s.to_string_lossy().contains(':')))
}

fn add(groups: &mut Vec<Group>, path: &str, index: usize) -> Result<(), V2Error> {
    if let Some(target) = groups
        .iter_mut()
        .flat_map(|g| &mut g.targets)
        .find(|t| t.path == path)
    {
        target.indexes.push(index);
        return Ok(());
    }
    let opened = OpenInput::open(path)?;
    let target = Target {
        path: path.to_owned(),
        indexes: vec![index],
    };
    if shareable(&target.path, &opened) {
        if let Some(group) = groups.iter_mut().find(|g| {
            g.opened.identity == opened.identity && shareable(&g.targets[0].path, &g.opened)
        }) {
            group.targets.push(target);
            return Ok(());
        }
    }
    let change = crate::stamp::change(Path::new(&target.path));
    groups.push(Group {
        opened,
        targets: vec![target],
        change,
    });
    Ok(())
}

pub(super) fn prepare(
    selections: &[Selection],
    root: Option<&str>,
    batch: &mut QueryBatch,
    index: usize,
    offset: usize,
) -> (Vec<Item>, Option<V2Error>) {
    let mut cache = root
        .filter(|_| selections.iter().any(|s| s.symbol.is_some()))
        .and_then(|r| Path::new(r).canonicalize().ok())
        .map(|r| batch.get(&r));
    let mut groups = Vec::new();
    let mut items = Vec::with_capacity(selections.len());
    let mut fatal = None;
    for (i, s) in selections.iter().enumerate() {
        // Even previously missing members must be resolved inside the root
        // on every continuation. Preserve an earlier stale cursor's priority.
        let path = if let Some(root) = root {
            match crate::static_query::canonical_file_for_query(Path::new(root), &s.path) {
                Ok(path) => path.to_string_lossy().into_owned(),
                Err(e) if e.code == "EIO" => {
                    items.push(Some(Err(e)));
                    continue;
                }
                Err(e) => {
                    fatal = Some(e);
                    break;
                }
            }
        } else {
            s.path.clone()
        };
        let failure = add(&mut groups, &path, i).err().map(|error| {
            // Preserve the symbol reader's own language/stat errors for a
            // path that could not be opened (notably an unrooted direct RPC).
            if let Some(name) = &s.symbol {
                if let Err(e) = symbol_range(&path, name, cache.as_deref_mut()) {
                    return Err(e);
                }
            }
            Err(error)
        });
        items.push(failure);
    }
    for mut group in groups {
        if let Err(e) = group.fill(selections, index, offset, cache.as_deref_mut(), &mut items) {
            for target in &group.targets {
                let mut error = e.clone();
                // Decoder errors name the path, not the physical file.
                if let Some(detail) = e.message.strip_prefix(&group.targets[0].path) {
                    error.message = format!("{}{detail}", target.path);
                }
                for &i in &target.indexes {
                    items[i].get_or_insert_with(|| Err(error.clone()));
                }
            }
        }
    }
    (
        items
            .into_iter()
            .map(|item| item.expect("each batch selection resolved"))
            .collect(),
        fatal,
    )
}

impl Group {
    fn fill(
        &mut self,
        selections: &[Selection],
        index: usize,
        offset: usize,
        mut cache: Option<&mut Batch>,
        items: &mut [Option<Item>],
    ) -> Result<(), V2Error> {
        let mut ranges = Ranges::default();
        let mut source = PageSource::default();
        for target in &self.targets {
            // Hard links can select different grammars or SFC modes. Parse
            // once per spelling, retaining just one shared normalized body.
            let parsed = target
                .indexes
                .iter()
                .find_map(|&i| selections[i].symbol.as_deref())
                .map(|name| {
                    let path = &target.path;
                    let language = symbol_language(path)?;
                    if self.opened.before.len() > READ_SOURCE_BYTES {
                        // Reuse both the live and persisted AST cap diagnostics.
                        return symbol_range(path, name, cache.as_deref_mut()).map(|v| v.0);
                    }
                    let summary =
                        Batch::read_summary(cache.as_deref(), Path::new(path), language, || {
                            let checked = source.read_ast(path, &mut self.opened)?;
                            verify_change(self.change, path)?;
                            Ok(checked)
                        })?;
                    source.summary.get_or_insert_with(|| summary.clone());
                    Ok(summary)
                });
            for &i in &target.indexes {
                let s = &selections[i];
                let (start, end) = if let Some(name) = &s.symbol {
                    let loaded = parsed.as_ref().expect("symbol target");
                    match loaded
                        .as_ref()
                        .map_err(Clone::clone)
                        .and_then(|p| symbol_lines(p, name))
                    {
                        Ok((start, end, _)) => (start, end),
                        Err(e) if e.code == "EREV" => return Err(e),
                        Err(e) => {
                            items[i] = Some(Err(e));
                            continue;
                        }
                    }
                } else {
                    (s.start_line.unwrap_or(1), s.end_line.unwrap_or(u64::MAX))
                };
                ranges.add(
                    i,
                    &target.path,
                    start,
                    end,
                    if i == index { offset } else { 0 },
                );
            }
        }
        if ranges.rows.is_empty() {
            return Ok(());
        }
        ranges.begin_line();
        let first = &self.targets[0].path;
        let revision = if let Some(summary) = source.summary {
            for ch in summary.source.chars() {
                ranges.push(ch);
            }
            self.opened.verify(first, self.opened.before.len())?;
            summary.revision.clone()
        } else if let Some((bytes, revision)) = source.invalid {
            decode_text(
                first,
                |visit| {
                    for chunk in bytes.chunks(64 * 1024) {
                        visit(chunk)?;
                    }
                    Ok(revision)
                },
                |ch| ranges.push(ch),
            )?
        } else {
            if source.attempted {
                self.opened.input.rewind()?;
            }
            scan_text_open(first, &mut self.opened, |ch| ranges.push(ch))?
        };
        for alias in &self.targets[1..] {
            self.opened.verify(&alias.path, self.opened.before.len())?;
        }
        verify_change(self.change, first)?;
        for range in ranges.rows {
            let i = range.index;
            items[i] = Some(range.finish(ranges.line, &revision));
        }
        Ok(())
    }
}

fn verify_change(before: Option<i128>, path: &str) -> Result<(), V2Error> {
    if before.is_some() && before != crate::stamp::change(Path::new(path)) {
        return Err(V2Error::erev(
            "file changed while streaming the read",
            "retry before combining this output with another page",
        ));
    }
    Ok(())
}

/// Retain at most one AST-sized body across target spellings. Text-only
/// groups and over-cap inputs always use the streaming path.
#[derive(Default)]
struct PageSource {
    summary: Option<Arc<Summary>>,
    invalid: Option<(Vec<u8>, String)>,
    attempted: bool,
}

impl PageSource {
    fn read_ast(
        &mut self,
        path: &str,
        opened: &mut OpenInput,
    ) -> Result<(String, String), V2Error> {
        if let Some(old) = &self.summary {
            opened.verify(path, opened.before.len())?;
            return Ok((old.source.clone(), old.revision.clone()));
        }
        let (bytes, revision) = if let Some(invalid) = self.invalid.take() {
            invalid
        } else {
            if self.attempted {
                opened.input.rewind()?;
            }
            self.attempted = true;
            let mut bytes = Vec::with_capacity(opened.before.len() as usize);
            let (revision, _) = scan_open(path, opened, |chunk| {
                if bytes.len() + chunk.len() > READ_SOURCE_BYTES as usize {
                    return Err(V2Error::erev("file grew during the read", "retry the read"));
                }
                bytes.extend_from_slice(chunk);
                Ok(())
            })?;
            (bytes, revision)
        };
        decode_source(path, bytes, Some(revision.clone())).map_err(|(error, bytes)| {
            self.invalid = Some((bytes, revision));
            error
        })
    }
}

struct Range<'a> {
    index: usize,
    path: &'a str,
    start: u64,
    end: u64,
    offset: usize,
    total: usize,
    fragment: String,
}

impl Range<'_> {
    fn finish(self, lines: u64, revision: &str) -> Item {
        if self.start > lines {
            return Err(V2Error::eparam(
                format!("startLine exceeds {}'s {} lines", self.path, lines),
                "check the selection range",
            ));
        }
        Ok(SelectionRead {
            path: self.path.to_owned(),
            revision: revision.to_owned(),
            file_lines: lines,
            start_line: self.start,
            end_line: self.end.min(lines),
            total: self.total,
            fragment: self.fragment,
        })
    }
}

/// Keep only the original per-selection fragment budgets. Change the active
/// set only at range boundaries, never retain the line table or whole text.
#[derive(Default)]
struct Ranges<'a> {
    rows: Vec<Range<'a>>,
    active: Vec<usize>,
    line: u64,
    next: u64,
}

impl<'a> Ranges<'a> {
    fn add(&mut self, index: usize, path: &'a str, start: u64, end: u64, offset: usize) {
        self.rows.push(Range {
            index,
            path,
            start,
            end,
            offset,
            total: 0,
            fragment: String::new(),
        });
    }
    fn begin_line(&mut self) {
        self.line += 1;
        if self.line < self.next {
            return;
        }
        self.active.clear();
        self.next = u64::MAX;
        for (i, row) in self.rows.iter().enumerate() {
            if self.line < row.start {
                self.next = self.next.min(row.start);
            } else if self.line <= row.end {
                self.active.push(i);
                self.next = self.next.min(row.end.saturating_add(1));
            }
        }
    }
    fn push(&mut self, ch: char) {
        for &i in &self.active {
            let row = &mut self.rows[i];
            if ch == '\n' && self.line == row.end {
                continue;
            }
            if row.total >= row.offset && row.fragment.len() < READ_WINDOW_BYTES {
                row.fragment.push(ch);
            }
            row.total += 1;
        }
        if ch == '\n' {
            self.begin_line();
        }
    }
}

#[cfg(all(test, any(windows, unix)))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn replacing_an_alias_after_grouping_rejects_the_shared_result() {
        let root = std::env::temp_dir().join(format!("dsh-batch-alias-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let (a, b) = (root.join("a.txt"), root.join("b.txt"));
        fs::write(&a, "old").unwrap();
        fs::hard_link(&a, &b).unwrap();
        let mut groups = Vec::new();
        let selections = [&a, &b].map(|file| Selection {
            path: file.to_string_lossy().into_owned(),
            symbol: None,
            start_line: None,
            end_line: None,
        });
        for (i, selection) in selections.iter().enumerate() {
            add(&mut groups, &selection.path, i).unwrap();
        }
        assert_eq!(groups.len(), 1);
        fs::rename(&b, root.join("original.txt")).unwrap();
        fs::write(&b, "new").unwrap();
        let mut items = [None, None];
        let error = groups[0]
            .fill(&selections, 0, 0, None, &mut items)
            .unwrap_err();
        assert_eq!(error.code, "EREV");
        assert!(items.iter().all(Option::is_none));
        drop(groups);
        fs::remove_dir_all(root).unwrap();
    }
}
