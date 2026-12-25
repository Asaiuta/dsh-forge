//! Why an empty page is empty (ported from src/absence.ts).
//!
//! `no matches` is ambiguous: the tree may genuinely not contain the thing, or
//! the query may have missed what is on disk (case, a directory the caller
//! treated as a file). This module walks the scope root directly, skipping the
//! heavy trees, under hard budgets, and turns the first hit into one clause
//! phrased as the call that would have found it. It runs only when a page came
//! back empty, so the cost is paid once per failed call.
//!
//! Deliberately not ported: `walkNewerThan`. The sidecar has no index and no
//! `scannedAt` — every search already reads the live disk — so there is no
//! staleness question for it to answer.

use std::path::{Path, PathBuf};

/// Depth of every diagnostic walk (src/absence.ts MAX_DEPTH).
const MAX_DEPTH: usize = 3;
/// Visited-entry budget. A 23k-file `node_modules` finishes well inside this.
const MAX_ENTRIES: usize = 60_000;
/// Wall-clock budget for a walk.
const BUDGET_MS: u128 = 400;
/// Matches are evidence, not an enumeration; three is enough to fix the call.
const MAX_HITS: usize = 3;
/// Directories never worth entering (pseudo-filesystems, VCS metadata).
const SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "$RECYCLE.BIN",
    "System Volume Information",
    "lost+found",
];
/// Dependency trees and build output: the index-space answer for these is the
/// visibility note, not a path, and they are most of any tree.
const HEAVY_DIRS: &[&str] = &[
    "node_modules",
    "bower_components",
    "jspm_packages",
    "target",
    "dist",
    "build",
    "out",
    "obj",
    ".venv",
    "venv",
    "site-packages",
    "__pycache__",
    ".tox",
    ".next",
    ".nuxt",
    ".turbo",
    ".parcel-cache",
    "coverage",
];
/// Longest reminder we are willing to add to a failed page.
const MAX_NOTE: usize = 360;

/// The longest run of literal characters in a pattern, ignoring separators and
/// glob/regex syntax. `**/*compaction*` -> `compaction`. Empty when nothing is
/// long enough to search for without producing noise.
pub fn literal_needle(query: &str) -> String {
    let mut best = String::new();
    for segment in query.split(['/', '\\']) {
        // Remove every non-literal char (runs included), then strip leading
        // dots: `./x` and `.hidden` are not needles.
        let literal: String = segment
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            .skip_while(|c| *c == '.')
            .collect();
        if literal.chars().count() > best.chars().count() {
            best = literal;
        }
    }
    if best.chars().count() >= 3 {
        best
    } else {
        String::new()
    }
}

pub struct AbsenceWalk {
    /// POSIX-style paths relative to the scope root.
    pub hits: Vec<(String, bool)>,
    /// The walk stopped on a budget, so absence of further hits means nothing.
    pub truncated: bool,
}

/// Breadth-first, budgeted search for names containing `needle` (case fold).
/// Symlinks are not followed, which also rules out cycles.
pub fn walk_for_name(root: &Path, needle: &str) -> AbsenceWalk {
    let lower = needle.to_lowercase();
    let mut hits: Vec<(String, bool)> = Vec::new();
    let mut queue: std::collections::VecDeque<(PathBuf, String, usize)> =
        std::collections::VecDeque::from(vec![(root.to_path_buf(), String::new(), 0)]);
    let started = std::time::Instant::now();
    let mut visited = 0usize;
    let mut truncated = false;

    'walk: while let Some((dir, rel, depth)) = queue.pop_front() {
        if started.elapsed().as_millis() > BUDGET_MS || visited >= MAX_ENTRIES {
            truncated = true;
            break;
        }
        if depth + 1 > MAX_DEPTH {
            continue;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(iter) => iter,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited >= MAX_ENTRIES || started.elapsed().as_millis() > BUDGET_MS {
                truncated = true;
                break 'walk;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if name.to_lowercase().contains(&lower) {
                hits.push((child_rel.clone(), is_dir));
                if hits.len() >= MAX_HITS {
                    break 'walk;
                }
            }
            if is_dir
                && depth + 1 <= MAX_DEPTH
                && !SKIP_DIRS.contains(&name.as_str())
                && !HEAVY_DIRS.contains(&name.as_str())
            {
                queue.push_back((dir.join(&name), child_rel, depth + 1));
            }
        }
    }
    AbsenceWalk { hits, truncated }
}

/// Clip a path for a note, keeping the tail (the part that names the thing).
fn clip(value: &str, max: usize) -> String {
    let count = value.chars().count();
    if count <= max {
        return value.to_string();
    }
    let head = (max - 1).div_ceil(2);
    let tail = max - 1 - head;
    let head_text: String = value.chars().take(head).collect();
    let tail_text: String = value.chars().skip(count - tail).collect();
    format!("{head_text}\u{2026}{tail_text}")
}

/// One clause, phrased as the call that would have found it. The first hit is
/// the evidence; the rest is a count. The engine probe (`canList`) only ever
/// reports "invisible" for an index exclusion — the sidecar reads the live
/// disk, so every segment is listable here.
fn clause(hit: &(String, bool), matches: usize, truncated: bool) -> String {
    let shown = clip(&hit.0, 58);
    let rest = if matches > 1 {
        format!(" (+{} more)", matches - 1)
    } else {
        String::new()
    };
    let partial = if truncated {
        "; disk walk stopped early, list is partial"
    } else {
        ""
    };
    if hit.1 {
        let segment = hit.0.split('/').next().unwrap_or("");
        return format!(
            "[files() lists files only: \"{shown}/\" is a directory{rest} — search inside it with path=\"{segment}\"{partial}]",
        );
    }
    format!("[no match, but \"{shown}\" exists on disk{rest} — the pattern matches case-sensitively{partial}]")
}

/// Explain an empty page, or `None` when the disk agrees there is nothing to
/// find (or nothing specific enough to search for). The note is a single
/// sentence by construction.
pub fn explain_absence(root: &Path, query: &str, walk: Option<&AbsenceWalk>) -> Option<String> {
    let needle = literal_needle(query);
    if needle.is_empty() {
        return None;
    }
    let owned;
    let walked = match walk {
        Some(w) => w,
        None => {
            owned = walk_for_name(root, &needle);
            &owned
        }
    };
    if walked.hits.is_empty() {
        return None;
    }
    let note = clause(&walked.hits[0], walked.hits.len(), walked.truncated);
    let count = note.chars().count();
    if count <= MAX_NOTE {
        Some(note)
    } else {
        let head: String = note.chars().take(MAX_NOTE - 1).collect();
        Some(format!("{head}\u{2026}]"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("dsh-absence-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn literal_needle_takes_the_longest_literal_run() {
        assert_eq!(literal_needle("**/*compaction*"), "compaction");
        assert_eq!(literal_needle("**/dsh-compaction/**"), "dsh-compaction");
        assert_eq!(literal_needle("ab"), "");
        assert_eq!(literal_needle("a.b.c"), "a.b.c");
        assert_eq!(literal_needle("中文"), "");
    }

    #[test]
    fn walk_finds_a_directory_hit_and_reports_it_as_one() {
        let root = temp_root("dir");
        std::fs::create_dir_all(root.join("genout")).unwrap();
        std::fs::write(root.join("genout/data.bin"), "x").unwrap();
        let walk = walk_for_name(&root, "genout");
        assert_eq!(walk.hits.len(), 1);
        assert!(walk.hits[0].1, "directory hit");
        let note = explain_absence(&root, "**/genout/**", Some(&walk)).unwrap();
        assert!(note.contains("is a directory"), "{note}");
        assert!(
            note.contains("search inside it with path=\"genout\""),
            "{note}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn walk_finds_a_file_hit_and_phrases_it_as_a_case_hint() {
        let root = temp_root("file");
        std::fs::write(root.join("HelperUtils.py"), "x").unwrap();
        let walk = walk_for_name(&root, "helper");
        assert_eq!(walk.hits.len(), 1);
        assert!(!walk.hits[0].1);
        let note = explain_absence(&root, "helpu", Some(&walk)).unwrap();
        assert!(note.starts_with("[no match, but \""), "{note}");
        assert!(note.contains("exists on disk"), "{note}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn absent_name_is_silent_and_short_queries_do_not_walk() {
        let root = temp_root("none");
        std::fs::write(root.join("a.rs"), "x").unwrap();
        assert!(explain_absence(&root, "zzzz-not-there", None).is_none());
        assert!(explain_absence(&root, "ab", None).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
