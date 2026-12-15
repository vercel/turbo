//! Prisma schema scanners: schema folders and the `generator` / `datasource`
//! blocks.
//!
//! Each scanner takes the main schema location (a file or a multi-file folder):
//!
//! | Scanner | Adds |
//! |---|---|
//! | `prisma-schema` | the schema as an input. A folder, a file in a folder named `schema`, or a file using the `prismaSchemaFolder` preview feature makes every `*.prisma` below the folder an input (a membership) |
//! | `prisma-generators` | generator outputs: `output = "…"` relative to the schema file; `prisma-client-js` without `output` writes the packages `@prisma/client` and `.prisma/client` ([`TaskSpec::output_package`]); providers as toolchain, `node ./gen.js` providers as entries; other generators without an `output` are uncertain |
//! | `prisma-env` | `env("X")` names in `datasource` blocks, as env inputs |
//! | `prisma-format` | the schema files as outputs (`prisma format`, `prisma db pull`) |

use std::{
    collections::{BTreeSet, VecDeque},
    path::{Path, PathBuf},
};

use turborepo_trace_core::UncertaintyKind;
use turborepo_trace_frameworks::fsx;

use super::Target;
use crate::{
    recognizers::codegen::config::{dir_of, unknown},
    registry::RecognizeCx,
    spec::{EntryLang, TaskSpec},
};

/// Maximum subdirectory depth walked below a Prisma schema folder.
const MAX_SCHEMA_DEPTH: usize = 8;
/// Maximum distinct canonical directories visited below one schema folder.
const MAX_SCHEMA_DIRS: usize = 256;
/// Maximum `*.prisma` files collected from one schema folder.
const MAX_SCHEMA_FILES: usize = 1_024;
/// Maximum directory entries inspected across one schema folder walk.
const MAX_SCHEMA_ENTRIES: usize = 4_096;

/// `prisma-schema`.
pub fn scan_schema(_cx: &RecognizeCx<'_>, t: &Target<'_>, out: &mut TaskSpec) {
    let main = t.path();
    if fsx::is_dir(&main) {
        out.membership(main, "**/*.prisma", "prisma schema folder");
        return;
    }
    out.input(main.clone());
    if let Some(dir) = multi_file_dir(&main) {
        out.membership(dir, "**/*.prisma", "prisma schema folder");
    }
}

/// `prisma-generators`.
pub fn scan_generators(cx: &RecognizeCx<'_>, t: &Target<'_>, out: &mut TaskSpec) {
    let main = t.path();
    let mut any = false;
    for f in schema_files(&main, out) {
        let Ok(text) = fsx::read_to_string(&f) else {
            continue;
        };
        let dir = dir_of(&f);
        for b in blocks(&text).into_iter().filter(|b| b.kind == "generator") {
            any = true;
            generator(cx, &dir, &b, out);
        }
    }
    if !any {
        // A missing schema or one without generators: the default client location.
        let dir = if fsx::is_dir(&main) {
            main.clone()
        } else {
            dir_of(&main)
        };
        default_client(cx, &dir, out);
    }
}

/// `prisma-env`.
pub fn scan_env(_cx: &RecognizeCx<'_>, t: &Target<'_>, out: &mut TaskSpec) {
    for f in schema_files(&t.path(), out) {
        let Ok(text) = fsx::read_to_string(&f) else {
            continue;
        };
        for b in blocks(&text).into_iter().filter(|b| b.kind == "datasource") {
            for (_, v) in &b.fields {
                if let Some(n) = env_name(v) {
                    out.env.push(n.to_string());
                }
            }
        }
    }
}

/// `prisma-format`.
pub fn scan_format(_cx: &RecognizeCx<'_>, t: &Target<'_>, out: &mut TaskSpec) {
    for f in schema_files(&t.path(), out) {
        out.output(f);
    }
}

/// The folder holding a multi-file schema containing `main`, if any.
fn multi_file_dir(main: &Path) -> Option<PathBuf> {
    let dir = dir_of(main);
    if dir.file_name().is_some_and(|n| n == "schema") {
        return Some(dir);
    }
    let text = fsx::read_to_string(main).unwrap_or_default();
    text.contains("prismaSchemaFolder").then_some(dir)
}

/// The schema files of the main schema location `main`. If walking a schema
/// folder exceeds the traversal budget, records conservative memberships and an
/// uncertainty on `out`.
fn schema_files(main: &Path, out: &mut TaskSpec) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if fsx::is_dir(main) {
        folder(main, out, &mut files);
        return files;
    }
    if let Some(dir) = multi_file_dir(main) {
        folder(&dir, out, &mut files);
        if !files.iter().any(|f| f == main) {
            files.push(main.to_path_buf());
        }
    } else {
        files.push(main.to_path_buf());
    }
    files
}

/// Every `*.prisma` file below `dir` (except in `migrations`). Deduplicates
/// directories by canonical path so symlink fan-out cannot multiply traversal,
/// and bounds total work across directories, entries, files and depth.
fn folder(dir: &Path, out: &mut TaskSpec, files: &mut Vec<PathBuf>) {
    let root = match fsx::realpath(dir) {
        Some(real) if real == dir || fsx::is_dir(&real) => real,
        Some(_) => return,
        None => fsx::normalize(dir),
    };
    let mut visited = BTreeSet::from([root]);
    let mut queue = VecDeque::from([(dir.to_path_buf(), 0usize)]);
    let mut entries = 0usize;
    let mut truncated = false;

    'walk: while let Some((d, depth)) = queue.pop_front() {
        for (p, is_dir) in fsx::read_dir(&d).unwrap_or_default() {
            if entries >= MAX_SCHEMA_ENTRIES {
                truncated = true;
                break 'walk;
            }
            entries += 1;

            if is_dir {
                if p.file_name().is_none_or(|n| n == "migrations") {
                    continue;
                }
                let Some(real) = fsx::realpath(&p) else {
                    continue;
                };
                if real != p && !fsx::is_dir(&real) {
                    continue;
                }
                if visited.contains(&real) {
                    continue;
                }
                if visited.len() >= MAX_SCHEMA_DIRS {
                    truncated = true;
                    break 'walk;
                }
                if depth >= MAX_SCHEMA_DEPTH {
                    truncated = true;
                    continue;
                }
                visited.insert(real);
                queue.push_back((p, depth + 1));
            } else if p.extension().is_some_and(|e| e == "prisma") {
                if files.len() >= MAX_SCHEMA_FILES {
                    truncated = true;
                    break 'walk;
                }
                files.push(p);
            }
        }
    }

    files.sort();
    files.dedup();
    if truncated {
        out.membership(dir.to_path_buf(), "**/*.prisma", "prisma schema folder");
        unknown(
            out,
            dir,
            UncertaintyKind::PatternTooBroad,
            format!(
                "prisma schema folder exceeded traversal budget ({MAX_SCHEMA_DIRS} dirs, \
                 {MAX_SCHEMA_FILES} files, {MAX_SCHEMA_ENTRIES} entries, depth {MAX_SCHEMA_DEPTH})"
            ),
        );
    }
}

fn generator(cx: &RecognizeCx<'_>, dir: &Path, b: &Block, out: &mut TaskSpec) {
    let provider = b
        .get("provider")
        .map(|p| string_value(p).unwrap_or(p).to_string())
        .unwrap_or_default();
    // A generator run as a command (`provider = "node ./gen.js"`).
    if let Some(script) = provider.strip_prefix("node ") {
        out.entry(fsx::join(dir, script.trim()), EntryLang::Js);
    } else if !provider.is_empty()
        && !provider.contains(' ')
        && !matches!(provider.as_str(), "prisma-client-js" | "prisma-client")
    {
        out.tool("npm", provider.clone());
    }
    match b.get("output") {
        Some(o) => match string_value(o) {
            Some(o) => out.output(fsx::join(dir, o)),
            None => unknown(
                out,
                dir,
                UncertaintyKind::EnvDependent,
                format!("prisma generator `{}` output `{o}`", b.name),
            ),
        },
        None if provider == "prisma-client-js" || provider.is_empty() => {
            default_client(cx, dir, out)
        }
        None => unknown(
            out,
            dir,
            UncertaintyKind::GeneratedFile,
            format!(
                "prisma generator `{}` (`{provider}`) has no output and no known default",
                b.name
            ),
        ),
    }
}

/// The default client: the packages `@prisma/client` and `.prisma/client`, as
/// resolved from the task's package, and from the nearest directory above the
/// schema where `@prisma/client` is installed when that is not on the package's
/// resolution path.
fn default_client(cx: &RecognizeCx<'_>, schema_dir: &Path, out: &mut TaskSpec) {
    let mut installed = None;
    let mut d = Some(schema_dir);
    while let Some(x) = d {
        if fsx::is_dir(&x.join("node_modules/@prisma/client")) {
            installed = Some(x.to_path_buf());
            break;
        }
        if x == cx.repo_root {
            break;
        }
        d = x.parent();
    }
    for name in [".prisma/client", "@prisma/client"] {
        out.output_package("npm", name);
        if let Some(i) = &installed
            && !cx.package_root.starts_with(i)
        {
            out.output_package_in("npm", name, i.clone());
        }
    }
}

/// One `generator` or `datasource` block.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Block {
    /// `generator` or `datasource`.
    pub kind: String,
    /// Block name.
    pub name: String,
    /// `key = value` assignments (raw values, quotes kept).
    pub fields: Vec<(String, String)>,
}

impl Block {
    /// The raw value of `key`.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// The `generator` and `datasource` blocks of a Prisma schema.
pub fn blocks(text: &str) -> Vec<Block> {
    let mut out = Vec::new();
    let mut cur: Option<Block> = None;
    for line in text.lines() {
        let line = strip_comment(line).trim();
        if line.is_empty() {
            continue;
        }
        match &mut cur {
            None => {
                let mut it = line.split_whitespace();
                let kw = it.next().unwrap_or("");
                if matches!(kw, "generator" | "datasource") && line.ends_with('{') {
                    cur = Some(Block {
                        kind: kw.to_string(),
                        name: it.next().unwrap_or("").trim_end_matches('{').to_string(),
                        fields: Vec::new(),
                    });
                }
            }
            Some(b) => {
                if line.starts_with('}') {
                    out.push(cur.take().unwrap_or_default());
                    continue;
                }
                if let Some((k, v)) = line.split_once('=') {
                    b.fields.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
        }
    }
    out
}

fn strip_comment(line: &str) -> &str {
    // `//` outside a string.
    let b = line.as_bytes();
    let mut in_str = false;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => in_str = !in_str,
            b'\\' if in_str => i += 1,
            b'/' if !in_str && b.get(i + 1) == Some(&b'/') => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

/// A quoted string value (`"x"` → `x`); `None` for `env("X")` and other
/// expressions.
fn string_value(v: &str) -> Option<&str> {
    let v = v.trim();
    v.strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .filter(|s| !s.contains('"'))
}

/// `env("X")` → `X`.
fn env_name(v: &str) -> Option<&str> {
    let r = v.trim().strip_prefix("env(")?.strip_suffix(')')?;
    string_value(r)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use turborepo_trace_core::DirCache;

    use super::*;
    use crate::{
        registry::{Budget, RecognizeCx},
        spec::TaskSpec,
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "tt-prisma-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&root).unwrap();
            Self(root.canonicalize().unwrap())
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn cx_for<'a>(
        root: &'a Path,
        env: &'a BTreeMap<String, String>,
        budget: &'a Budget,
    ) -> RecognizeCx<'a> {
        RecognizeCx {
            repo_root: root,
            package_root: root,
            env,
            task_name: None,
            scripts: &[],
            depth: 0,
            budget,
        }
    }

    #[test]
    fn parses_blocks() {
        let s = r#"
// comment generator x {
datasource db {
  provider = "postgresql"
  url      = env("DATABASE_URL") // the url
}
generator client {
  provider = "prisma-client-js"
  output   = "../src/generated/client" // "x"
}
model User { id Int @id }
"#;
        let b = blocks(s);
        assert_eq!(b.len(), 2);
        assert_eq!(env_name(b[0].get("url").unwrap()), Some("DATABASE_URL"));
        assert_eq!(
            string_value(b[1].get("output").unwrap()),
            Some("../src/generated/client")
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_fanout_does_not_expand_exponentially() {
        let tmp = TempDir::new("fanout");
        let schema = tmp.path().join("prisma/schema");
        std::fs::create_dir_all(&schema).unwrap();
        std::fs::write(
            schema.join("base.prisma"),
            "datasource db {\n  provider = \"postgresql\"\n  url = \
             env(\"DATABASE_URL\")\n}\ngenerator client {\n  provider = \"prisma-client-js\"\n  \
             output = \"../gen\"\n}\n",
        )
        .unwrap();
        for i in 0..16 {
            turborepo_trace_core::os::symlink(".", schema.join(format!("alias_{i}"))).unwrap();
        }

        let fs = Arc::new(DirCache::new());
        let env = BTreeMap::new();
        let budget = Budget::new();
        let cx = cx_for(tmp.path(), &env, &budget);
        let target = Target {
            text: "prisma/schema",
            base: tmp.path(),
            ctx_dir: tmp.path(),
        };
        let mut out = TaskSpec::default();
        let (_, log) = fsx::with_fs(&fs, || {
            fsx::with_log(|| {
                scan_schema(&cx, &target, &mut out);
                scan_generators(&cx, &target, &mut out);
                scan_env(&cx, &target, &mut out);
                scan_format(&cx, &target, &mut out);
            })
        });
        out.normalize();

        assert_eq!(out.env, ["DATABASE_URL"]);
        assert_eq!(
            out.outputs
                .iter()
                .map(|o| o.path.clone())
                .collect::<Vec<_>>(),
            vec![tmp.path().join("prisma/gen"), schema.join("base.prisma")]
        );
        assert!(out.uncertainties.is_empty(), "{:?}", out.uncertainties);
        assert!(
            log.listed.iter().all(|(d, _)| d == &schema),
            "descended into symlink alias: {:?}",
            log.listed
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_dag_fanout_deduplicates_canonical_targets() {
        let tmp = TempDir::new("dag");
        let root = tmp.path().join("prisma/schema");
        let levels = 8;
        for level in 0..levels {
            std::fs::create_dir_all(tmp.path().join(format!("layers/l{level}"))).unwrap();
        }
        std::fs::create_dir_all(&root).unwrap();
        for i in 0..16 {
            turborepo_trace_core::os::symlink(
                tmp.path().join("layers/l0"),
                root.join(format!("a_{i}")),
            )
            .unwrap();
        }
        for level in 0..(levels - 1) {
            let cur = tmp.path().join(format!("layers/l{level}"));
            let next = tmp.path().join(format!("layers/l{}", level + 1));
            for i in 0..16 {
                turborepo_trace_core::os::symlink(&next, cur.join(format!("a_{i}"))).unwrap();
            }
        }
        std::fs::write(
            tmp.path()
                .join(format!("layers/l{}/leaf.prisma", levels - 1)),
            "datasource db {\n  provider = \"postgresql\"\n  url = env(\"LEAF_URL\")\n}\n",
        )
        .unwrap();

        let fs = Arc::new(DirCache::new());
        let env = BTreeMap::new();
        let budget = Budget::new();
        let cx = cx_for(tmp.path(), &env, &budget);
        let target = Target {
            text: "prisma/schema",
            base: tmp.path(),
            ctx_dir: tmp.path(),
        };
        let mut out = TaskSpec::default();
        fsx::with_fs(&fs, || {
            scan_env(&cx, &target, &mut out);
            scan_format(&cx, &target, &mut out);
        });
        out.normalize();

        assert_eq!(out.env, ["LEAF_URL"]);
        assert_eq!(out.outputs.len(), 1);
        assert!(out.uncertainties.is_empty(), "{:?}", out.uncertainties);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_outside_confined_repo_is_not_descended() {
        let tmp = TempDir::new("confined");
        let repo = tmp.path().join("repo");
        let outside = tmp.path().join("outside");
        let schema = repo.join("prisma/schema");
        std::fs::create_dir_all(&schema).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            outside.join("host.prisma"),
            "datasource db {\n  provider = \"postgresql\"\n  url = env(\"HOST_SECRET\")\n}\n",
        )
        .unwrap();
        turborepo_trace_core::os::symlink(&outside, schema.join("escape")).unwrap();

        let fs = Arc::new(DirCache::new());
        fs.confine(&repo, []);
        let env = BTreeMap::new();
        let budget = Budget::new();
        let cx = cx_for(&repo, &env, &budget);
        let target = Target {
            text: "prisma/schema",
            base: &repo,
            ctx_dir: &repo,
        };
        let mut out = TaskSpec::default();
        fsx::with_fs(&fs, || {
            scan_env(&cx, &target, &mut out);
        });
        assert!(out.env.is_empty(), "{:?}", out.env);
    }

    #[test]
    fn dir_budget_truncates_with_uncertainty_and_membership() {
        let tmp = TempDir::new("dir-budget");
        let schema = tmp.path().join("prisma/schema");
        std::fs::create_dir_all(&schema).unwrap();
        for i in 0..=MAX_SCHEMA_DIRS {
            std::fs::create_dir_all(schema.join(format!("d_{i:04}"))).unwrap();
        }

        let fs = Arc::new(DirCache::new());
        let env = BTreeMap::new();
        let budget = Budget::new();
        let cx = cx_for(tmp.path(), &env, &budget);
        let cmd = crate::shell::parse("prisma generate --schema prisma/schema", tmp.path(), &env)
            .commands
            .remove(0);
        let mut out = TaskSpec::default();
        let rec = fsx::with_fs(&fs, || {
            crate::registry::registry()
                .recognize(&cmd, &cx, &mut out)
                .recognition
        });
        out.normalize();

        assert_eq!(rec, crate::registry::Recognition::Partial);
        assert!(
            out.uncertainties
                .iter()
                .any(|u| u.kind == UncertaintyKind::PatternTooBroad),
            "{:?}",
            out.uncertainties
        );
        assert!(
            out.memberships
                .iter()
                .any(|m| m.dir == schema && m.pattern == "**/*.prisma"),
            "{:?}",
            out.memberships
        );
        assert!(
            out.memberships
                .iter()
                .any(|m| m.dir == schema && m.pattern == "**"),
            "{:?}",
            out.memberships
        );
    }

    #[test]
    fn file_budget_truncates_with_uncertainty_and_membership() {
        let tmp = TempDir::new("file-budget");
        let schema = tmp.path().join("prisma/schema");
        std::fs::create_dir_all(&schema).unwrap();
        for i in 0..(MAX_SCHEMA_FILES + 5) {
            std::fs::write(schema.join(format!("m_{i:04}.prisma")), "").unwrap();
        }

        let fs = Arc::new(DirCache::new());
        let env = BTreeMap::new();
        let budget = Budget::new();
        let cx = cx_for(tmp.path(), &env, &budget);
        let target = Target {
            text: "prisma/schema",
            base: tmp.path(),
            ctx_dir: tmp.path(),
        };
        let mut out = TaskSpec::default();
        fsx::with_fs(&fs, || {
            scan_format(&cx, &target, &mut out);
        });
        out.normalize();

        assert_eq!(out.outputs.len(), MAX_SCHEMA_FILES);
        assert!(
            out.uncertainties
                .iter()
                .any(|u| u.kind == UncertaintyKind::PatternTooBroad),
            "{:?}",
            out.uncertainties
        );
        assert!(
            out.memberships
                .iter()
                .any(|m| m.dir == schema && m.pattern == "**/*.prisma"),
            "{:?}",
            out.memberships
        );
    }

    #[test]
    fn entry_budget_truncates_with_uncertainty_and_membership() {
        let tmp = TempDir::new("entry-budget");
        let schema = tmp.path().join("prisma/schema");
        std::fs::create_dir_all(&schema).unwrap();
        for i in 0..(MAX_SCHEMA_ENTRIES + 5) {
            std::fs::write(schema.join(format!("n_{i:04}.txt")), "").unwrap();
        }

        let fs = Arc::new(DirCache::new());
        let env = BTreeMap::new();
        let budget = Budget::new();
        let cx = cx_for(tmp.path(), &env, &budget);
        let target = Target {
            text: "prisma/schema",
            base: tmp.path(),
            ctx_dir: tmp.path(),
        };
        let mut out = TaskSpec::default();
        fsx::with_fs(&fs, || {
            scan_format(&cx, &target, &mut out);
        });
        out.normalize();

        assert!(
            out.uncertainties
                .iter()
                .any(|u| u.kind == UncertaintyKind::PatternTooBroad),
            "{:?}",
            out.uncertainties
        );
        assert!(
            out.memberships
                .iter()
                .any(|m| m.dir == schema && m.pattern == "**/*.prisma"),
            "{:?}",
            out.memberships
        );
    }

    #[test]
    fn depth_limit_truncates_with_uncertainty_and_membership() {
        let tmp = TempDir::new("depth-limit");
        let schema = tmp.path().join("prisma/schema");
        let mut deep = schema.clone();
        for i in 0..=MAX_SCHEMA_DEPTH {
            deep = deep.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.parent().unwrap().join("ok.prisma"), "").unwrap();
        std::fs::write(deep.join("too_deep.prisma"), "").unwrap();

        let fs = Arc::new(DirCache::new());
        let env = BTreeMap::new();
        let budget = Budget::new();
        let cx = cx_for(tmp.path(), &env, &budget);
        let target = Target {
            text: "prisma/schema",
            base: tmp.path(),
            ctx_dir: tmp.path(),
        };
        let mut out = TaskSpec::default();
        fsx::with_fs(&fs, || {
            scan_format(&cx, &target, &mut out);
        });
        out.normalize();

        assert_eq!(
            out.outputs
                .iter()
                .map(|o| o.path.clone())
                .collect::<Vec<_>>(),
            vec![deep.parent().unwrap().join("ok.prisma")]
        );
        assert!(
            out.uncertainties
                .iter()
                .any(|u| u.kind == UncertaintyKind::PatternTooBroad),
            "{:?}",
            out.uncertainties
        );
        assert!(
            out.memberships
                .iter()
                .any(|m| m.dir == schema && m.pattern == "**/*.prisma"),
            "{:?}",
            out.memberships
        );
    }
}
