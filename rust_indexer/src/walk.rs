//! Directory visibility for live queries, replacement discovery and the search index.
//! Consumers own their projections (mtime, language, metadata) and output budgets.
use ignore::WalkBuilder;
use std::path::Path;

pub(crate) const VCS_DIRS: &[&str] = &[".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];
pub(crate) const SOURCE_LIMIT: usize = 20_000;
const ARTIFACT_MARKER: &str = "_dsh";

/// A marker change can change the visibility of every sibling, not just the
/// changed path. The incremental index must revisit the whole workspace.
pub(crate) fn changes_visibility(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    [".gitignore", ".ignore", ARTIFACT_MARKER]
        .iter()
        .any(|config| name.eq_ignore_ascii_case(config))
}

fn visible_dir(entry: &ignore::DirEntry) -> bool {
    let name = entry.file_name().to_string_lossy();
    !VCS_DIRS.contains(&name.as_ref())
        && !matches!(name.as_ref(), "node_modules" | ".dsh")
        && !(name.starts_with('.') && entry.path().join(ARTIFACT_MARKER).exists())
}

/// `include` can narrow a walk (e.g. dirty index paths), never widen it.
pub(crate) fn builder(
    root: &Path,
    include: impl Fn(&Path) -> bool + Send + Sync + 'static,
) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .ignore(true)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .parents(true)
        .require_git(false)
        .follow_links(false)
        .filter_entry(move |entry| {
            include(entry.path())
                && (!entry.file_type().is_some_and(|kind| kind.is_dir()) || visible_dir(entry))
        });
    builder
}

/// `ignore` always admits its depth-zero entry. Descend from the workspace
/// root so a scoped directory cannot bypass an excluded ancestor. Explicit
/// files bypass discovery and a missing search path still yields a walk error.
pub(crate) fn scoped(root: &Path, start: &Path) -> WalkBuilder {
    if root == start || !start.is_dir() {
        return builder(start, |_| true);
    }
    let scope = start.to_path_buf();
    builder(root, move |path| {
        path.starts_with(&scope) || scope.starts_with(path)
    })
}

pub(crate) fn is_source(path: &Path) -> bool {
    path.extension().is_some() && crate::lang::detect_lang(&path.to_string_lossy()).is_some()
}
