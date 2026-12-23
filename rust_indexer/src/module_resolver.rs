//! Query-local module resolution shared by graph, references and caller scans.
//! Canonical paths are identities. An ambiguous candidate never becomes a binding.
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_CONFIG: u64 = 256 * 1024;
const MAX_CONFIGS: usize = 256;
const JS_EXTENSIONS: &[&str] = &["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"];

#[derive(Default)]
struct Config {
    base: Option<PathBuf>,
    paths: Vec<Alias>,
}
struct Alias {
    prefix: String,
    suffix: Option<String>,
    targets: Vec<PathBuf>,
}

fn read_config(root: &Path, path: &Path) -> Option<Value> {
    let path = path.canonicalize().ok()?;
    if !path.starts_with(root) || !path.is_file() {
        return None;
    }
    let mut raw = String::new();
    let size = std::fs::File::open(path)
        .ok()?
        .take(MAX_CONFIG + 1)
        .read_to_string(&mut raw)
        .ok()?;
    if size as u64 > MAX_CONFIG {
        return None;
    }
    crate::jsonc::parse(&raw).ok()
}

fn local_join(dir: &Path, spec: &str) -> Option<PathBuf> {
    if spec.is_empty()
        || spec.len() > 2048
        || spec.starts_with(['/', '\\'])
        || spec.contains(['\0', ':', '\\'])
    {
        return None;
    }
    let mut path = dir.to_path_buf();
    for component in spec.split('/') {
        match component {
            "" | "." => (),
            ".." => {
                if !path.pop() {
                    return None;
                }
            }
            name => path.push(name),
        }
    }
    Some(path)
}

fn load_config(root: &Path, path: &Path, depth: usize) -> Option<Config> {
    if depth > 6 {
        return None;
    }
    let json = read_config(root, path)?;
    let dir = path.parent()?;
    let mut config = if let Some(base) = json["extends"].as_str().filter(|s| s.starts_with('.')) {
        let mut path = local_join(dir, base)?;
        if !path.starts_with(root) {
            return None;
        }
        if !path.is_file() && !base.ends_with(".json") {
            path.as_mut_os_string().push(".json");
        }
        load_config(root, &path, depth + 1)?
    } else {
        Config::default()
    };
    let options = &json["compilerOptions"];
    if let Some(base) = options["baseUrl"].as_str() {
        config.base = Some(local_join(dir, base)?);
    }
    if let Some(paths) = options["paths"].as_object() {
        let base = config.base.as_deref().unwrap_or(dir);
        config.paths.clear();
        if paths.len() > 128 {
            return None;
        }
        for (pattern, values) in paths {
            let Some(list) = values.as_array() else {
                continue;
            };
            if list.len() > 16 || pattern.matches('*').count() > 1 {
                continue;
            }
            let (prefix, suffix) = pattern.split_once('*').map_or_else(
                || (pattern.clone(), None),
                |(a, b)| (a.to_owned(), Some(b.to_owned())),
            );
            let targets = list
                .iter()
                .filter_map(|v| local_join(base, v.as_str()?))
                .collect();
            config.paths.push(Alias {
                prefix,
                suffix,
                targets,
            });
        }
        config
            .paths
            .sort_by_key(|rule| (rule.suffix.is_some(), std::cmp::Reverse(rule.prefix.len())));
    }
    Some(config)
}

pub struct Modules {
    root: PathBuf,
    known_files: std::collections::HashSet<PathBuf>,
    configs: HashMap<PathBuf, Arc<Config>>,
    packages: HashMap<String, Option<(PathBuf, Value)>>,
    pub limited: bool,
}

impl Modules {
    /// Callers pass a canonical workspace root and the files in the scan scope.
    pub fn new(root: &Path, files: &[String]) -> Self {
        let mut modules = Self {
            root: root.to_owned(),
            known_files: Default::default(),
            configs: HashMap::new(),
            packages: HashMap::new(),
            limited: false,
        };
        modules.workspace_packages(files);
        modules
    }

    /// Only the trace scan passes paths canonicalized and checked in this request.
    pub fn for_trace(root: &Path, files: &[String]) -> Self {
        let mut modules = Self::new(root, files);
        modules.known_files.extend(files.iter().map(PathBuf::from));
        modules
    }

    fn workspace_packages(&mut self, files: &[String]) {
        let Some(manifest) = read_config(&self.root, &self.root.join("package.json")) else {
            return;
        };
        let workspaces = &manifest["workspaces"];
        let Some(patterns) = workspaces
            .as_array()
            .or_else(|| workspaces["packages"].as_array())
        else {
            return;
        };
        if patterns.len() > 128 {
            self.limited = true;
            return;
        }
        let patterns: Vec<_> = patterns
            .iter()
            .filter_map(|p| {
                let glob = p.as_str()?.trim_end_matches('/').trim_start_matches("./");
                Some((
                    glob.starts_with('!'),
                    globset::GlobBuilder::new(glob.trim_start_matches('!'))
                        .literal_separator(true)
                        .build()
                        .ok()?
                        .compile_matcher(),
                ))
            })
            .collect();
        let mut dirs = std::collections::BTreeSet::new();
        for file in files {
            for dir in Path::new(file)
                .ancestors()
                .skip(1)
                .take_while(|p| p.starts_with(&self.root) && *p != self.root)
            {
                let relative = dir.strip_prefix(&self.root).unwrap();
                if patterns.iter().any(|(neg, g)| !neg && g.is_match(relative))
                    && !patterns.iter().any(|(neg, g)| *neg && g.is_match(relative))
                {
                    dirs.insert(dir);
                    if dirs.len() > MAX_CONFIGS {
                        self.limited = true;
                        return;
                    }
                    break;
                }
            }
        }
        for dir in dirs {
            let Some(pkg) = read_config(&self.root, &dir.join("package.json")) else {
                continue;
            };
            let Some(name) = pkg["name"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            self.packages
                .entry(name.to_owned())
                .and_modify(|entry| *entry = None)
                .or_insert(Some((dir.to_owned(), pkg)));
        }
    }

    fn config(&mut self, dir: &Path) -> Arc<Config> {
        let mut visited = Vec::new();
        let mut config = Arc::new(Config::default());
        for ancestor in dir.ancestors().take_while(|p| p.starts_with(&self.root)) {
            if let Some(found) = self.configs.get(ancestor) {
                config = found.clone();
                break;
            }
            visited.push(ancestor);
            if let Some(path) = ["tsconfig.json", "jsconfig.json"]
                .map(|s| ancestor.join(s))
                .into_iter()
                .find(|p| p.is_file())
            {
                if let Some(found) = load_config(&self.root, &path, 0) {
                    config = Arc::new(found);
                }
                break;
            }
        }
        for path in visited {
            self.configs.insert(path.to_owned(), config.clone());
        }
        config
    }

    fn existing(&self, path: &Path) -> Option<PathBuf> {
        if self.known_files.contains(path) {
            return Some(path.to_owned());
        }
        if !path.starts_with(&self.root) || !path.is_file() {
            return None;
        }
        let real = path.canonicalize().ok()?;
        real.starts_with(&self.root).then_some(real)
    }

    fn unique(&self, candidates: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
        let mut hits = candidates.into_iter().filter_map(|p| self.existing(&p));
        let first = hits.next()?;
        hits.all(|p| p == first).then_some(first)
    }

    fn js_index(&self, dir: PathBuf) -> Option<PathBuf> {
        if !dir.starts_with(&self.root) {
            return None;
        }
        self.unique(
            JS_EXTENSIONS
                .iter()
                .map(|ext| dir.join("index").with_extension(ext)),
        )
    }

    fn js_file(&self, base: PathBuf) -> Option<PathBuf> {
        if !base.starts_with(&self.root) {
            return None;
        }
        if self.known_files.contains(&base) {
            return Some(base);
        }
        if base.is_file() {
            return self.existing(&base);
        }
        let fallback: &[&str] = match base.extension().and_then(|s| s.to_str()) {
            Some("js") => &["ts", "tsx"],
            Some("jsx") => &["tsx"],
            Some("mjs") => &["mts"],
            Some("cjs") => &["cts"],
            _ => &[],
        };
        if !fallback.is_empty() {
            return self.unique(fallback.iter().map(|ext| base.with_extension(ext)));
        }
        self.unique(JS_EXTENSIONS.iter().flat_map(|ext| {
            let mut direct = base.clone();
            direct.as_mut_os_string().push(format!(".{ext}"));
            [direct, base.join("index").with_extension(ext)]
        }))
    }

    fn package(&self, spec: &str, require: bool) -> Option<PathBuf> {
        let pivot = spec
            .match_indices('/')
            .nth(usize::from(spec.starts_with('@')))
            .map_or(spec.len(), |(at, _)| at);
        let (name, subpath) = spec.split_at(pivot);
        let (dir, manifest) = self.packages.get(name)?.as_ref()?;
        let entry = if let Some(exports) = manifest.get("exports") {
            let key = format!(".{subpath}");
            let (mut target, wildcard) = if let Some(exact) = exports.get(&key) {
                (exact, None)
            } else if exports
                .as_object()
                .is_some_and(|map| map.keys().any(|k| k.starts_with('.')))
            {
                let (_, target, value) = exports
                    .as_object()?
                    .iter()
                    .filter_map(|(pattern, target)| {
                        let (head, tail) = pattern.split_once('*')?;
                        let value = key.strip_prefix(head)?.strip_suffix(tail)?;
                        (!value.is_empty() && !tail.contains('*')).then_some((
                            (head.len(), tail.len()),
                            target,
                            value,
                        ))
                    })
                    .max_by_key(|row| row.0)?;
                (target, Some(value))
            } else if subpath.is_empty() {
                (exports, None)
            } else {
                return None;
            };
            // Restrict condition selection to known import/require splits. A
            // platform-specific branch cannot be inferred from the host OS.
            for _ in 0..6 {
                if target.is_string() {
                    break;
                }
                let conditions = target.as_object()?;
                if conditions
                    .keys()
                    .any(|k| !matches!(k.as_str(), "require" | "import" | "default" | "types"))
                {
                    return None;
                }
                target = conditions
                    .get(if require { "require" } else { "import" })
                    .or_else(|| conditions.get("default"))?;
            }
            let target = target.as_str()?.strip_prefix("./")?;
            if target.len() > 2048 || target.matches('*').count() > 1 {
                return None;
            }
            match wildcard {
                Some(value) => target.replacen('*', value, 1),
                None => target.to_owned(),
            }
        } else if !subpath.is_empty() {
            subpath.strip_prefix('/')?.to_owned()
        } else {
            let main = manifest["main"].as_str();
            let module = manifest["module"].as_str();
            (if require {
                main.or(module)
            } else {
                module.or(main)
            })
            .unwrap_or("index")
            .to_owned()
        };
        if entry
            .split('/')
            .any(|part| matches!(part, ".." | "node_modules"))
        {
            return None;
        }
        let path = self.js_file(local_join(dir, &entry)?)?;
        path.starts_with(dir).then_some(path)
    }

    pub fn js(&mut self, from: &Path, spec: &str) -> Option<PathBuf> {
        self.js_mode(from, spec, false)
    }

    fn js_mode(&mut self, from: &Path, spec: &str, require: bool) -> Option<PathBuf> {
        let dir = from.parent()?;
        if spec.len() > 2048 || spec.contains(['\0', ':', '\\']) || spec.starts_with('/') {
            return None;
        }
        if matches!(spec, "." | "..") || spec.starts_with("./") || spec.starts_with("../") {
            let target = local_join(dir, spec)?;
            if matches!(spec, "." | "..")
                || spec.ends_with('/')
                || spec.ends_with("/.")
                || spec.ends_with("/..")
            {
                return self.js_index(target);
            }
            return self.js_file(target);
        }
        let config = self.config(dir);
        for rule in &config.paths {
            let Some(rest) = spec.strip_prefix(&rule.prefix) else {
                continue;
            };
            let wildcard = match &rule.suffix {
                None if rest.is_empty() => "",
                Some(suffix) => {
                    let Some(mid) = rest.strip_suffix(suffix) else {
                        continue;
                    };
                    mid
                }
                _ => continue,
            };
            for target in &rule.targets {
                let Ok(rel) = target.strip_prefix(&self.root) else {
                    continue;
                };
                let Some(rel) = rel.to_str() else {
                    continue;
                };
                let relative = rel.replace('\\', "/");
                let Some(candidate) = local_join(&self.root, &relative.replacen('*', wildcard, 1))
                else {
                    continue;
                };
                if let Some(hit) = self.js_file(candidate) {
                    return Some(hit);
                }
            }
            break;
        }
        if let Some(base) = &config.base {
            if let Some(found) = local_join(base, spec).and_then(|path| self.js_file(path)) {
                return Some(found);
            }
        }
        self.package(spec, require)
    }

    pub fn python(&self, from: &Path, spec: &str) -> Option<PathBuf> {
        let level = spec.bytes().take_while(|b| *b == b'.').count();
        let dir = if level == 0 {
            self.root.as_path()
        } else {
            from.ancestors().nth(level)?
        };
        let tail = &spec[level..];
        if tail.contains(['/', '\\', ':']) || !dir.starts_with(&self.root) {
            return None;
        }
        let base = if tail.is_empty() {
            dir.to_path_buf()
        } else {
            local_join(dir, &tail.replace('.', "/"))?
        };
        let mut choices = vec![base.join("__init__.py"), base.join("__init__.pyi")];
        if !tail.is_empty() {
            choices.extend([base.with_extension("py"), base.with_extension("pyi")]);
        }
        self.unique(choices)
    }

    pub fn script(&self, from: &Path, src: &str) -> Option<PathBuf> {
        let path = src.split(['?', '#']).next()?;
        if path.starts_with("//") {
            return None;
        }
        let (base, spec) = if let Some(rel) = path.strip_prefix('/') {
            (self.root.as_path(), rel)
        } else {
            (from.parent()?, path)
        };
        self.existing(&local_join(base, spec)?)
    }

    pub fn dependency(&mut self, from: &Path, lang: &str, row: &Value) -> Option<PathBuf> {
        let spec = row["spec"].as_str()?;
        if row["unresolved"] == true || spec.len() > 2048 {
            return None;
        }
        if crate::bindings::is_js(lang) {
            return self.js_mode(
                from,
                spec,
                row["commonJs"] == true || row["importEquals"] == true,
            );
        }
        if row["dynamic"] == true {
            return None;
        }
        let parent = from.parent()?;
        match row["kind"].as_str()? {
            "python_import" | "python_from" | "python_dynamic" => self.python(from, spec),
            "rust_include" => self.existing(&local_join(parent, spec)?),
            "c_include" if row["mode"] == "quote" => self.existing(&local_join(parent, spec)?),
            "rust_mod" => {
                let mut dir = parent.to_path_buf();
                let scope = row["scope"].as_array()?;
                let stem = from.file_stem()?.to_str()?;
                if !matches!(stem, "mod" | "main" | "lib")
                    && (row.get("path").is_none() || !scope.is_empty())
                {
                    dir.push(stem);
                }
                for part in scope {
                    dir = local_join(&dir, part.as_str()?)?;
                }
                if let Some(path) = row["path"].as_str() {
                    return self.existing(&local_join(&dir, path)?);
                }
                let base = local_join(&dir, spec)?;
                self.unique([base.with_extension("rs"), base.join("mod.rs")])
            }
            "lua_require" => {
                let base = local_join(&self.root, &spec.replace('.', "/"))?;
                self.unique([base.with_extension("lua"), base.join("init.lua")])
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempWorkspace {
        root: PathBuf,
    }

    impl TempWorkspace {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "forge-modres-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self {
                root: dir.canonicalize().unwrap(),
            }
        }

        fn write(&self, rel: &str, content: &str) -> PathBuf {
            let path = self.root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, content).unwrap();
            path.canonicalize().unwrap()
        }
    }

    impl Drop for TempWorkspace {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn js_bare_dot_and_dotdot_resolve_directory_index() {
        let ws = TempWorkspace::new();
        let src_index = ws.write("src/index.ts", "export const src = 1;");
        let sub_index = ws.write("src/sub/index.ts", "export const sub = 1;");
        let child = ws.write("src/sub/child.ts", "import '.'");
        // Sibling files with the same stem as the directories should not shadow index resolution.
        ws.write("src/sub.ts", "export const sibling = 1;");
        ws.write("src.ts", "export const rootSibling = 1;");
        let root_file = ws.write("root.ts", "");

        let mut modules = Modules::new(&ws.root, &[]);
        assert_eq!(modules.js(&child, "."), Some(sub_index.clone()));
        assert_eq!(modules.js(&child, ".."), Some(src_index.clone()));
        assert_eq!(modules.js(&child, "./"), Some(sub_index));
        assert_eq!(modules.js(&child, "../"), Some(src_index));
        assert_eq!(modules.js(&root_file, ".."), None);
    }

    #[test]
    fn tsconfig_paths_skips_escaping_target_and_continues() {
        let ws = TempWorkspace::new();
        ws.write(
            "tsconfig.json",
            r#"{"compilerOptions":{"paths":{"@/*":["../shared/*","src/*"]}}}"#,
        );
        let util = ws.write("src/util.ts", "export const u = 1;");
        let app = ws.write("src/app.ts", "");

        let mut modules = Modules::new(&ws.root, &[]);
        assert_eq!(modules.js(&app, "@/util"), Some(util));
    }

    #[test]
    fn tsconfig_paths_escaping_targets_fall_through_to_baseurl_and_workspace_package() {
        let ws = TempWorkspace::new();
        ws.write("package.json", r#"{"workspaces":["packages/*"]}"#);
        ws.write(
            "packages/pkg/package.json",
            r#"{"name":"@ws/pkg","main":"index.ts"}"#,
        );
        let pkg_index = ws.write("packages/pkg/index.ts", "export const p = 1;");
        ws.write(
            "tsconfig.json",
            r#"{"compilerOptions":{"baseUrl":"base","paths":{"@ws/*":["../../outside/*"],"aliased/*":["../../outside/*"]}}}"#,
        );
        let base_mod = ws.write("base/aliased/mod.ts", "export const m = 1;");
        let app = ws.write("src/app.ts", "");

        let files = vec![pkg_index.to_string_lossy().into_owned()];
        let mut modules = Modules::new(&ws.root, &files);
        assert_eq!(modules.js(&app, "aliased/mod"), Some(base_mod));
        assert_eq!(modules.js(&app, "@ws/pkg"), Some(pkg_index));
    }
}
