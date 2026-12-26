//! Trace-specific projections of the shared workspace walk. Keep only source
//! and project paths, not a second in-memory directory tree.
use crate::walk;
use std::path::Path;

const WALK_VISIT_CAP: usize = 200_000;
/// `BINARY_EXTENSIONS` from src/binary-facts.ts, without the dot.
const BINARY_EXTS: &[&str] = &["exe", "dll", "node", "so", "elf", "wasm"];

#[derive(Default)]
pub struct Candidates {
    pub files: Vec<String>,
    pub project: Vec<String>,
    pub python: Vec<String>,
    pub cargo: Vec<String>,
    pub go: Vec<String>,
    pub truncated: bool,
    pub walk_errors: usize,
}

/// `projectMetadata` in src/js-project.ts also accepts the ts/js config family:
/// `/^(?:ts|js)config(?:\.[^/]+)?\.json$/`.
fn is_ts_js_config(name: &str) -> bool {
    let rest = match name
        .strip_prefix("tsconfig")
        .or_else(|| name.strip_prefix("jsconfig"))
    {
        Some(rest) => rest,
        None => return false,
    };
    match rest.strip_suffix(".json") {
        Some(middle) => {
            middle.is_empty()
                || (middle.starts_with('.') && !middle[1..].is_empty() && !middle.contains('/'))
        }
        None => false,
    }
}

fn classify(path: &Path, rel: String, out: &mut Candidates) {
    let name = rel.rsplit('/').next().unwrap_or(&rel);
    if name == "package.json" || name == "pnpm-workspace.yaml" || is_ts_js_config(name) {
        out.project.push(rel.clone());
    }
    if name == "pyproject.toml" || name == "setup.cfg" {
        out.python.push(rel.clone());
    }
    if name == "Cargo.toml" {
        out.cargo.push(rel.clone());
    }
    if name == "go.mod" || name == "go.work" {
        out.go.push(rel.clone());
    }
    let binary = path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| {
            BINARY_EXTS
                .iter()
                .any(|suffix| ext.eq_ignore_ascii_case(suffix))
        });
    if name == "go.mod" || walk::is_source(path) || binary {
        out.files.push(rel);
    }
}

pub fn collect(root: &str) -> Candidates {
    let base = Path::new(root);
    collect_from(base, base)
}

pub(crate) fn collect_from(base: &Path, start: &Path) -> Candidates {
    collect_limited(base, start, walk::SOURCE_LIMIT, WALK_VISIT_CAP)
}

fn collect_limited(base: &Path, start: &Path, files: usize, visits: usize) -> Candidates {
    let mut out = Candidates::default();
    if !start.starts_with(base) {
        out.walk_errors = 1;
        return out;
    }
    let mut visited = 0;
    for entry in walk::scoped(base, start).build() {
        let Ok(entry) = entry else {
            out.walk_errors += 1;
            continue;
        };
        out.walk_errors += usize::from(entry.error().is_some());
        let path = entry.path();
        if path == start || !path.starts_with(start) {
            continue;
        }
        if visited >= visits || out.files.len() >= files {
            out.truncated = true;
            break;
        }
        visited += 1;
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let Some(rel) = crate::paths::relative_forward(base, path) else {
            out.walk_errors += 1;
            continue;
        };
        classify(path, rel, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A scratch tree under `target/`, never the system temp directory.
    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let root = Path::new("target").join("candidates-test").join(name);
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            Fixture { root }
        }

        fn file(&self, rel: &str, body: &str) {
            let path = self.root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }

        fn dir(&self, rel: &str) {
            std::fs::create_dir_all(self.root.join(rel)).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn populated(name: &str) -> Fixture {
        let fixture = Fixture::new(name);
        fixture.file(
            ".gitignore",
            "dist/\n/src/gen/**\n**/cache\n[ab].js\n\\#hash.js\nsub/only.js\n",
        );
        fixture.file("main.js", "");
        fixture.file("keep.js", "");
        fixture.file("dist/bundle.js", "");
        fixture.file("dist/deep/nested.js", "");
        fixture.file("src/gen/x.js", "");
        fixture.file("src/live.js", "");
        fixture.file("cache/c.js", "");
        fixture.file("pkg/cache/c.js", "");
        fixture.file("a.js", "");
        fixture.file("b.js", "");
        fixture.file("c.js", "");
        fixture.file("#hash.js", "");
        fixture.file("sub/only.js", "");
        fixture.file("other/sub/only.js", "");
        fixture.file("package.json", "{}");
        fixture.file("sub/tsconfig.app.json", "{}");
        fixture.file("sub/tsconfigX.json", "{}");
        fixture.file("pyproject.toml", "");
        fixture.file("Cargo.toml", "");
        fixture.file("go.mod", "");
        fixture.file("go.work", "");
        fixture.file("lib/x.dll", "");
        fixture.file("noext", "");
        fixture.dir("empty");
        fixture.file("node_modules/ignored.js", "");
        fixture.file(".git/config.js", "");
        fixture.file(".artifact/_dsh/asar-out/y.js", "");
        fixture.file(".artifact/z.js", "");
        fixture.file(".plain/y.js", "");
        fixture.dir("deep/a/b/c");
        fixture.file("deep/a/b/c/d.ts", "");
        fixture
    }

    #[test]
    fn shared_walk_preserves_source_and_project_classification() {
        let fixture = populated("shared");
        let mut walked = collect(&fixture.root.to_string_lossy());
        assert!(!walked.truncated);
        assert_eq!(walked.walk_errors, 0);
        assert_eq!(walked.cargo, ["Cargo.toml"]);
        assert_eq!(walked.python, ["pyproject.toml"]);
        walked.go.sort();
        assert_eq!(walked.go, ["go.mod", "go.work"]);
        assert!(walked.files.contains(&"lib/x.dll".to_string()));
        assert!(walked.files.contains(&"go.mod".to_string()));
        walked.project.sort();
        assert!(walked.files.contains(&"main.js".to_string()));
        assert!(walked.files.contains(&"keep.js".to_string()));
        assert!(walked.files.contains(&"src/live.js".to_string()));
        assert!(walked.files.contains(&"other/sub/only.js".to_string()));
        assert!(
            !walked.files.iter().any(|file| file.starts_with("dist/")),
            "dist/ children stay out"
        );
        assert!(
            !walked.files.contains(&"a.js".to_string()),
            "[ab].js excludes a"
        );
        assert!(
            !walked.files.contains(&"b.js".to_string()),
            "[ab].js excludes b"
        );
        assert!(
            walked.files.contains(&"c.js".to_string()),
            "the class is [ab], not [a-c]"
        );
        assert!(!walked.files.contains(&"#hash.js".to_string()));
        assert!(!walked.files.contains(&"sub/only.js".to_string()));
        assert!(!walked.files.contains(&"cache/c.js".to_string()));
        assert!(!walked.files.contains(&"pkg/cache/c.js".to_string()));
        assert!(!walked.files.contains(&"src/gen/x.js".to_string()));
        assert!(!walked
            .files
            .iter()
            .any(|file| file.starts_with("node_modules/")));
        assert!(!walked.files.iter().any(|file| file.starts_with(".git/")));
        assert!(!walked
            .files
            .iter()
            .any(|file| file.starts_with(".artifact/_dsh/")));
        assert!(
            !walked.files.contains(&".artifact/z.js".to_string()),
            "a _dsh marker skips the whole dot-directory"
        );
        assert!(
            walked.files.contains(&".plain/y.js".to_string()),
            "a dot-directory without the marker is walked"
        );
        assert_eq!(
            walked.project,
            vec!["package.json", "sub/tsconfig.app.json"]
        );
        assert!(!walked.project.iter().any(|file| file.contains("tsconfigX")));
    }

    #[test]
    fn caps_distinguish_exact_fit_from_an_unvisited_entry() {
        let fixture = Fixture::new("caps");
        let root = &fixture.root;
        fixture.file("a.ts", "");
        assert!(!collect_limited(root, root, 1, 1).truncated);
        fixture.file("b.ts", "");
        for (files, visits) in [(1, 2), (2, 1)] {
            let result = collect_limited(root, root, files, visits);
            assert!(result.truncated);
            assert_eq!(result.files.len(), 1);
        }
    }

    #[test]
    fn an_empty_root_is_empty_not_an_error() {
        let fixture = Fixture::new("empty-root");
        let walked = collect(&fixture.root.to_string_lossy());
        assert!(walked.files.is_empty());
        assert_eq!(walked.walk_errors, 0);
        assert!(!walked.truncated);
    }

    #[test]
    fn a_missing_root_reports_one_walk_error() {
        let walked = collect("target/candidates-test/does-not-exist");
        assert!(walked.files.is_empty());
        assert_eq!(walked.walk_errors, 1);
    }
}
