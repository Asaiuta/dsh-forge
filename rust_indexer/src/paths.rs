//! Single source of truth for workspace path normalization, relative-path
//! projection, Windows verbatim prefix stripping, and workspace containment.

use crate::budget::V2Error;
use std::path::{Component, Path, PathBuf};

/// Strip Windows extended-length verbatim prefixes (`\\?\UNC\...` and `\\?\C:\...`).
pub fn strip_verbatim_prefix(raw: &str) -> String {
    #[cfg(windows)]
    {
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{rest}");
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            if rest.len() >= 2 && rest.as_bytes()[0].is_ascii_alphabetic() && rest.as_bytes()[1] == b':' {
                return rest.to_string();
            }
        }
    }
    raw.to_string()
}

/// Normalize a path into a canonical lookup key (forward slashes; ASCII
/// case-folded on Windows to match NTFS case-insensitivity).
pub fn normalize_path_key(raw: &str) -> String {
    let stripped = strip_verbatim_prefix(raw).replace('\\', "/");
    let trimmed = stripped.trim_end_matches('/');
    #[cfg(windows)]
    {
        trimmed.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        trimmed.to_string()
    }
}

/// Convert `abs` to a workspace-relative forward-slash path when inside `workspace`.
pub fn rel_forward(workspace: &str, abs: &str) -> String {
    let clean_abs = strip_verbatim_prefix(abs);
    let normalized = clean_abs.replace('\\', "/");
    if workspace.is_empty() {
        return normalized;
    }
    let clean_root = strip_verbatim_prefix(workspace);
    if let Ok(relative) = Path::new(&clean_abs).strip_prefix(Path::new(&clean_root)) {
        return relative.to_string_lossy().replace('\\', "/");
    }
    #[cfg(windows)]
    {
        let root = clean_root.replace('\\', "/");
        let prefix = format!("{}/", root.trim_end_matches('/'));
        if normalized
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(&prefix))
        {
            return normalized[prefix.len()..].to_string();
        }
    }
    normalized
}

/// Strip a root prefix case-insensitively on Windows, component-by-component,
/// avoiding byte-offset slicing on Unicode lowercase strings.
pub fn strip_prefix_case_insensitive(path: &Path, root: &Path) -> Option<PathBuf> {
    if let Ok(rel) = path.strip_prefix(root) {
        return Some(rel.to_path_buf());
    }
    #[cfg(windows)]
    {
        let mut p_comps = path.components();
        for r_comp in root.components() {
            let p_comp = p_comps.next()?;
            let r_s = r_comp.as_os_str().to_string_lossy();
            let p_s = p_comp.as_os_str().to_string_lossy();
            if !r_s.eq_ignore_ascii_case(&p_s) && r_s.to_lowercase() != p_s.to_lowercase() {
                return None;
            }
        }
        return Some(p_comps.collect());
    }
    #[cfg(not(windows))]
    {
        None
    }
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
    let base = root.canonicalize()?;
    let candidate = root.join(path);
    let mut existing = candidate.as_path();
    loop {
        match existing.canonicalize() {
            Ok(real) => {
                let rel = real.strip_prefix(&base).map_err(|_| outside())?;
                let suffix = candidate.strip_prefix(existing).map_err(|_| outside())?;
                if suffix
                    .components()
                    .any(|c| !matches!(c, Component::Normal(_)))
                {
                    return Err(outside());
                }
                let mut resolved = root.to_path_buf();
                if !rel.as_os_str().is_empty() {
                    resolved.push(rel);
                }
                if !suffix.as_os_str().is_empty() {
                    resolved.push(suffix);
                }
                return Ok(resolved);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if existing.symlink_metadata().is_ok() {
                    return Err(outside());
                }
                existing = existing.parent().ok_or_else(outside)?;
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// Resolve `file` against `root` into a normalized provider-compatible absolute path string.
pub fn provider_path(root: &str, raw: &str) -> String {
    let candidate = Path::new(raw);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        Path::new(root).join(candidate)
    };
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other),
        }
    }
    strip_verbatim_prefix(&normalized.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rel_forward_handles_nested_and_slashes() {
        let root = if cfg!(windows) { r"C:\Work\Repo" } else { "/work/repo" };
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
}
