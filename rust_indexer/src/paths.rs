//! Single source of truth for workspace path normalization, relative-path
//! projection, Windows verbatim prefix stripping, and workspace containment.

use crate::budget::V2Error;
use std::borrow::Cow;
use std::path::{Component, Path, PathBuf};

/// Only drive and UNC paths have an ordinary equivalent. Keep device/volume
/// namespaces intact. Borrow ordinary paths, including non-UTF-8 native names.
pub fn native_path(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    if let Some(raw) = path.to_str() {
        let [b'\\' | b'/', b'\\' | b'/', b'?', b'\\' | b'/', ..] = raw.as_bytes() else {
            return Cow::Borrowed(path);
        };
        let rest = &raw[4..];
        if rest.get(..3).is_some_and(|s| s.eq_ignore_ascii_case("UNC"))
            && matches!(rest.as_bytes().get(3), Some(b'\\' | b'/'))
        {
            let unc = rest[4..].replace('/', r"\");
            return Cow::Owned(PathBuf::from(format!(r"\\{unc}")));
        }
        if matches!(rest.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
        {
            return if rest.contains('/') {
                Cow::Owned(PathBuf::from(rest.replace('/', r"\")))
            } else {
                Cow::Borrowed(Path::new(rest))
            };
        }
    }
    Cow::Borrowed(path)
}

pub fn forward(raw: &str) -> String {
    raw.replace('\\', "/")
}

pub fn to_forward_slash(path: &Path) -> String {
    forward(&path.to_string_lossy())
}

/// Search keys, transaction identities and sorting fold Unicode only on Windows.
/// Do not apply to case-preserving source caches or persisted ledger digests.
pub fn fold_path_case(raw: &str) -> String {
    if cfg!(windows) {
        raw.to_lowercase()
    } else {
        raw.to_owned()
    }
}

/// A UNC share has an implicit root even without its last separator. A drive
/// does not: trimming `C:/` to `C:` would turn it into a drive-relative path.
fn trim_key(mut key: String, separator: char) -> String {
    let trimmed = key.trim_end_matches(separator);
    if trimmed.len() != key.len() && Path::new(trimmed).has_root() == Path::new(&key).has_root() {
        key.truncate(trimmed.len());
    }
    key
}

/// Revision handles use ASCII folding. Preserve filesystem roots (`/`, `C:/`).
pub fn normalize_path_key(raw: &str) -> String {
    let mut key = to_forward_slash(&native_path(Path::new(raw)));
    if cfg!(windows) {
        key.make_ascii_lowercase();
    }
    trim_key(key, '/')
}

/// Native spelling for component comparisons (including the RPC write fence).
pub fn native_key(path: &Path) -> String {
    let path = native_path(path);
    let key = fold_path_case(&path.to_string_lossy());
    #[cfg(windows)]
    let key = key.replace('/', r"\");
    trim_key(key, std::path::MAIN_SEPARATOR)
}

/// Lexical only: never follow aliases when comparing authorized recovery paths.
fn lexical(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

pub fn lexical_key(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    native_key(&lexical(&absolute))
}

/// A missing leaf still shares its canonical parent's identity. Unlike the RPC
/// fence, the source cache needs the leaf itself, never an ancestor alone.
pub fn canonical_or_parent(path: &Path) -> PathBuf {
    path.canonicalize()
        .ok()
        .or_else(|| Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?)))
        .unwrap_or_else(|| path.to_path_buf())
}

pub fn transaction_key(path: &Path) -> std::io::Result<String> {
    let normalized = lexical(&std::path::absolute(path)?);
    Ok(native_key(&canonical_or_parent(&normalized)))
}

/// Compare components, not byte offsets in a case-folded Unicode string.
#[cfg(any(windows, test))]
fn strip_prefix_case_insensitive(root: &Path, path: &Path) -> Option<String> {
    let mut parts = path.components().filter(|c| *c != Component::CurDir);
    for base in root.components().filter(|c| *c != Component::CurDir) {
        let part = parts.next()?;
        if base == part {
            continue;
        }
        if std::mem::discriminant(&base) != std::mem::discriminant(&part) {
            return None;
        }
        let left = base.as_os_str().to_str()?;
        let right = part.as_os_str().to_str()?;
        if !left.eq_ignore_ascii_case(right) && left.to_lowercase() != right.to_lowercase() {
            return None;
        }
    }
    let mut tail = PathBuf::new();
    for part in parts {
        let Component::Normal(name) = part else {
            return None;
        };
        tail.push(name);
    }
    Some(to_forward_slash(&tail))
}

/// Index keys and module resolution must reject non-UTF-8 input instead of
/// conflating distinct native paths via a lossy display conversion.
pub fn relative_utf8(root: &Path, path: &Path) -> Option<String> {
    path.strip_prefix(root).ok()?.to_str().map(forward)
}

/// Projection only. Filesystem containment must use canonical paths, not the
/// display spelling or a folded textual prefix.
pub fn relative_forward(root: &Path, path: &Path) -> Option<String> {
    if root.as_os_str().is_empty() {
        return None;
    }
    if let Ok(rel) = path.strip_prefix(root) {
        return Some(to_forward_slash(rel));
    }
    #[cfg(windows)]
    return strip_prefix_case_insensitive(&native_path(root), &native_path(path));
    #[cfg(not(windows))]
    None
}

pub fn display_path(root: &Path, path: &Path) -> String {
    relative_forward(root, path).unwrap_or_else(|| to_forward_slash(&native_path(path)))
}

pub fn rel_forward(workspace: &str, abs: &str) -> String {
    display_path(Path::new(workspace), Path::new(abs))
}

/// Watcher events may be relative, absolute or aliases. Unknown events must
/// trigger a full reconciliation rather than enqueueing a path outside the root.
pub fn watch_relative(root: &Path, path: &Path) -> Option<String> {
    if path.components().any(|c| c == Component::ParentDir) {
        return None;
    }
    if path.is_relative() {
        let mut rel = PathBuf::new();
        for comp in path.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(part) => rel.push(part),
                _ => return None,
            }
        }
        return Some(to_forward_slash(&rel));
    }
    relative_forward(root, path).or_else(|| relative_forward(root, &path.canonicalize().ok()?))
}

/// Only plain missing components may be peeled off. A broken link, inaccessible
/// ancestor or unresolved `..` cannot provide a safe directory for scheduling.
pub fn existing_ancestor(candidate: &Path) -> std::io::Result<Option<(PathBuf, &Path)>> {
    let mut existing = candidate;
    loop {
        match existing.canonicalize() {
            Ok(real) => {
                return Ok(candidate
                    .strip_prefix(existing)
                    .ok()
                    .map(|tail| (real, tail)))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if existing.file_name().is_none() {
                    return Ok(None);
                }
                match existing.symlink_metadata() {
                    Ok(_) => return Ok(None),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
                let Some(parent) = existing.parent() else {
                    return Ok(None);
                };
                existing = parent;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Check the physical ancestor independently of any display projection. Keep the
/// original candidate for callers that must inspect symlink metadata themselves.
pub fn checked_relative<'a>(
    root: &Path,
    candidate: &'a Path,
) -> std::io::Result<Option<(PathBuf, &'a Path)>> {
    let base = root.canonicalize()?;
    let Some((real, suffix)) = existing_ancestor(candidate)? else {
        return Ok(None);
    };
    let Ok(relative) = real.strip_prefix(&base) else {
        return Ok(None);
    };
    if suffix
        .components()
        .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Ok(None);
    }
    Ok(Some((relative.to_path_buf(), suffix)))
}

/// Resolve a requested file or directory without allowing an absolute path,
/// parent component or directory link to switch the workspace. Keep a missing
/// leaf for the walker so it still reports incomplete coverage.
pub fn workspace_scope(root: &Path, path: &str) -> Result<PathBuf, V2Error> {
    let outside = || {
        V2Error::eparam(
            "query path must stay inside the workspace",
            "use an existing workspace-relative path or omit path for the whole workspace",
        )
    };
    let path = path.trim();
    if path.is_empty() || path.contains('\0') {
        return Err(outside());
    }
    let candidate = root.join(path);
    let (rel, suffix) = checked_relative(root, &candidate)?.ok_or_else(outside)?;
    let mut resolved = root.to_path_buf();
    if !rel.as_os_str().is_empty() {
        resolved.push(rel);
    }
    if !suffix.as_os_str().is_empty() {
        resolved.push(suffix);
    }
    Ok(resolved)
}

/// Resolve `file` against `root` into a normalized provider-compatible absolute path string.
pub fn provider_path(root: &str, raw: &str) -> String {
    let root = native_path(Path::new(root));
    let file = native_path(Path::new(raw));
    lexical(&root.join(file)).to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rel_forward_handles_nested_and_slashes() {
        let root = if cfg!(windows) {
            r"C:\Work\Repo"
        } else {
            "/work/repo"
        };
        let file = if cfg!(windows) {
            r"C:\Work\Repo\src\a.ts"
        } else {
            "/work/repo/src/a.ts"
        };
        assert_eq!(rel_forward(root, file), "src/a.ts");
    }

    #[test]
    fn normalize_key_folds_slashes() {
        assert_eq!(normalize_path_key("src\\a\\b.ts"), "src/a/b.ts");
    }
    #[test]
    fn normalize_rel_path_handles_unicode_case_folding_without_panicking() {
        // U+0130 ('İ', 2 UTF-8 bytes) folds to "i\u{0307}" (3 UTF-8 bytes) and
        // U+212A ('K', 3 UTF-8 bytes) folds to "k" (1 UTF-8 byte).
        let root = Path::new("/Users/\u{0130}stanbul/\u{212A}ey/Repo");
        let child = Path::new("/users/i\u{0307}stanbul/kEy/repo/src/lib.rs");
        assert_eq!(
            strip_prefix_case_insensitive(root, child).as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            strip_prefix_case_insensitive(root, Path::new("/users/i\u{0307}stanbul/key/repo"))
                .as_deref(),
            Some("")
        );
        assert!(strip_prefix_case_insensitive(
            root,
            Path::new("/users/i\u{0307}stanbul/key/repo2/src/lib.rs")
        )
        .is_none());

        #[cfg(windows)]
        {
            let win_root = Path::new(r"C:\Users\İstanbul\Key\Repo");
            let win_child = Path::new("c:\\users\\i\u{0307}stanbul\\key\\repo\\src\\mod.rs");
            assert_eq!(
                watch_relative(win_root, win_child).as_deref(),
                Some("src/mod.rs")
            );
            let win_same_case_fold = Path::new(r"c:\users\İstanbul\Key\repo\src\a.rs");
            assert_eq!(
                watch_relative(win_root, win_same_case_fold).as_deref(),
                Some("src/a.rs")
            );
        }
    }
    #[test]
    fn projection_and_watcher_do_not_cross_component_boundaries() {
        let root = std::env::current_dir().unwrap();
        assert_eq!(display_path(&root, &root), "");
        let sibling = root.with_file_name("rust_indexer_other").join("file.ts");
        assert_eq!(relative_forward(&root, &sibling), None);
        assert_eq!(
            watch_relative(&root, Path::new("./src/数据.ts")).as_deref(),
            Some("src/数据.ts")
        );
        assert_eq!(watch_relative(&root, Path::new("src/../../escape")), None);
        let missing = root.join("missing-parent-4-5").join("file.rs");
        let (real, suffix) = existing_ancestor(&missing).unwrap().unwrap();
        assert_eq!(real, root.canonicalize().unwrap());
        assert_eq!(suffix, Path::new("missing-parent-4-5/file.rs"));
        assert_eq!(
            workspace_scope(&root, "missing-parent-4-5/file.rs").unwrap(),
            missing
        );
    }

    #[cfg(windows)]
    #[test]
    fn drive_and_unc_spellings_preserve_case_and_do_not_strip_devices() {
        let root = r"C:\Work\Repo";
        let file = r"\\?\c:\work\REPO\src\名字.TS";
        assert_eq!(rel_forward(root, file), "src/名字.TS");
        assert_eq!(rel_forward(r"\\?\C:\WORK\Repo", "C:/Work/Repo"), "");
        assert_eq!(rel_forward(root, r"\\?\C:\Work\Repo2\a"), "C:/Work/Repo2/a");
        assert_eq!(
            rel_forward(r"\\server\share\Repo", r"\\?\UNC\SERVER\Share\repo\X.ts"),
            "X.ts"
        );
        assert_eq!(
            rel_forward(r"\\server\share\Repo\", r"//?/unc/SERVER/Share/repo/X.ts"),
            "X.ts"
        );
        assert_eq!(
            rel_forward(r"//?/UNC/server/share/Repo", r"\\SERVER\SHARE\repo\X.ts"),
            "X.ts"
        );
        assert_eq!(provider_path(root, file), r"c:\work\REPO\src\名字.TS");
        assert_eq!(
            native_key(Path::new(file)),
            native_key(Path::new("C:/Work/Repo/src/名字.ts"))
        );
        assert_eq!(normalize_path_key(r"\\?\C:\"), "c:/");
        assert_eq!(
            normalize_path_key(r"\\?\UNC\server\share\File"),
            "//server/share/file"
        );
        assert_eq!(
            normalize_path_key(r"//?/unc/server/share/"),
            normalize_path_key(r"\\server\share")
        );
        assert_eq!(
            native_key(Path::new(r"//?/UNC/server/share/Repo/src/名字.ts")),
            native_key(Path::new(r"\\SERVER\SHARE\repo\src\名字.TS"))
        );
        assert_eq!(
            provider_path(root, "//?/c:/work/src/X.ts"),
            r"c:\work\src\X.ts"
        );
        assert_eq!(
            native_key(Path::new("//server/share/")),
            native_key(Path::new("//server/share"))
        );
        let device = Path::new(r"\\?\Volume{abc}\file");
        assert_eq!(native_path(device).as_ref(), device);
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_keys_keep_root_case_and_native_names() {
        assert_eq!(normalize_path_key("/"), "/");
        assert_ne!(native_key(Path::new("/A")), native_key(Path::new("/a")));
        assert_ne!(
            native_key(Path::new(r"/a\b")),
            native_key(Path::new("/a/b"))
        );
        assert_eq!(rel_forward("/Work", "/work/a"), "/work/a");
    }
}
