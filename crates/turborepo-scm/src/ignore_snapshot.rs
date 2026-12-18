use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use ignore::{
    Match,
    gitignore::{Gitignore, GitignoreBuilder},
};
use tracing::warn;
use turbopath::{MAX_CONFIG_FILE_BYTES, read_regular_file_bounded};

use crate::GitCli;

/// A repository-wide snapshot of Git's ignore rules: every tracked `.gitignore`
/// matcher, `info/exclude`, and the global excludes file.
///
/// `info/exclude` and the global excludes file are located by asking git the
/// way `RepositoryIgnore` does — `rev-parse --git-path info/exclude` and
/// `config --path --get core.excludesFile` — so a linked worktree and a custom
/// `core.excludesFile` are honored instead of being assumed to live at fixed
/// paths under `.git` and in the user's XDG config.
pub struct IgnoreSnapshot {
    root: PathBuf,
    /// Per-directory `.gitignore` matchers, keyed by the directory that holds
    /// each file. A matcher's patterns are scoped to that directory.
    matchers: HashMap<PathBuf, Arc<Gitignore>>,
    info_exclude: Option<Arc<Gitignore>>,
    global_exclude: Option<Arc<Gitignore>>,
}

impl IgnoreSnapshot {
    /// Build a snapshot from the tracked `.gitignore` paths and the excludes
    /// git reports for `root`.
    ///
    /// `gitignore_paths` must already be sorted and deduplicated, and contain
    /// only files literally named `.gitignore`; git attaches no meaning to
    /// files that merely end in that suffix.
    pub fn build(git: &GitCli, root: &Path, gitignore_paths: &[&str]) -> Self {
        use rayon::prelude::*;

        // Building each matcher compiles globs, so spread it across threads.
        let matchers: HashMap<PathBuf, Arc<Gitignore>> = gitignore_paths
            .par_iter()
            .filter_map(|rel| {
                let path = root.join(rel);
                if !path.exists() {
                    return None;
                }
                let dir = path.parent()?.to_path_buf();
                let mut builder = GitignoreBuilder::new(&dir);
                add_gitignore_lines(&mut builder, &path);
                let matcher = builder.build().ok()?;
                if matcher.is_empty() {
                    return None;
                }
                Some((dir, Arc::new(matcher)))
            })
            .collect();

        let info_exclude =
            git_path(git, root, "info/exclude").and_then(|path| build_matcher(root, &path));
        let global_exclude =
            global_excludes_path(git, root).and_then(|path| build_matcher(root, &path));

        Self {
            root: root.to_path_buf(),
            matchers,
            info_exclude,
            global_exclude,
        }
    }

    /// Whether no ignore rule can apply.
    pub fn is_empty(&self) -> bool {
        self.matchers.is_empty() && self.info_exclude.is_none() && self.global_exclude.is_none()
    }

    /// The `.gitignore` matcher that lives in `dir`, if any.
    pub fn matcher_for_dir(&self, dir: &Path) -> Option<&Arc<Gitignore>> {
        self.matchers.get(dir)
    }

    /// Collect the matchers applicable to entries of `dir`, ordered deepest
    /// first, into `chain` (cleared first).
    pub fn ancestor_chain(&self, dir: &Path, chain: &mut Vec<Arc<Gitignore>>) {
        chain.clear();
        let mut current = dir;
        loop {
            if let Some(matcher) = self.matchers.get(current) {
                chain.push(matcher.clone());
            }
            if current == self.root {
                break;
            }
            let Some(parent) = current.parent() else {
                break;
            };
            current = parent;
        }
    }

    /// Apply git's precedence rules to a chain of ancestor matchers ordered
    /// deepest-first, then `info/exclude`, then the global excludes file: the
    /// first matcher with a verdict for `path` wins.
    ///
    /// Checking only `path` itself (not its parents) is sound because the
    /// caller prunes ignored directories, so every ancestor of a visited entry
    /// has already been ruled non-ignored, mirroring git's rule that files
    /// under an excluded directory cannot be re-included.
    pub fn is_ignored(&self, chain: &[Arc<Gitignore>], path: &Path, is_dir: bool) -> bool {
        for matcher in chain.iter().map(Arc::as_ref).chain(
            self.info_exclude
                .as_deref()
                .into_iter()
                .chain(self.global_exclude.as_deref()),
        ) {
            match matcher.matched(path, is_dir) {
                Match::None => {}
                Match::Ignore(_) => return true,
                Match::Whitelist(_) => return false,
            }
        }
        false
    }
}

/// Feeds an ignore file's lines into `builder`, reading it through a
/// regular-file, bounded reader instead of the builder's own `add`: a tracked
/// `.gitignore` comes from the checkout, so a committed link to a host stream
/// is refused rather than read until memory runs out.
fn add_gitignore_lines(builder: &mut GitignoreBuilder, path: &Path) {
    let Ok(contents) = read_regular_file_bounded(path, MAX_CONFIG_FILE_BYTES) else {
        return;
    };
    for (i, line) in contents.lines().enumerate() {
        let line = if i == 0 {
            line.trim_start_matches('\u{feff}')
        } else {
            line
        };
        let _ = builder.add_line(None, line);
    }
}

/// Build a matcher for a git-owned ignore file (`info/exclude` or the global
/// excludes file), which lives outside the checkout and is read directly.
fn build_matcher(base: &Path, path: &Path) -> Option<Arc<Gitignore>> {
    if !path.is_file() {
        return None;
    }
    let mut builder = GitignoreBuilder::new(base);
    if let Some(error) = builder.add(path) {
        warn!(%error, path = %path.display(), "invalid Git ignore file");
    }
    match builder.build() {
        Ok(matcher) if !matcher.is_empty() => Some(Arc::new(matcher)),
        Ok(_) => None,
        Err(error) => {
            warn!(%error, path = %path.display(), "invalid Git ignore file");
            None
        }
    }
}

/// Ask git where `info/exclude` (or another git path) lives.
fn git_path(git: &GitCli, root: &Path, name: &str) -> Option<PathBuf> {
    let stdout = git.output(["rev-parse", "--git-path", name]).ok()?;
    let raw = stdout.split(|byte| *byte == b'\n').next()?;
    command_path(raw, root)
}

/// Ask git for the global excludes file (`core.excludesFile`).
fn global_excludes_path(git: &GitCli, root: &Path) -> Option<PathBuf> {
    let stdout = git
        .output(["config", "--path", "--null", "--get", "core.excludesFile"])
        .ok()?;
    let raw = stdout.split(|byte| *byte == 0).next()?;
    command_path(raw, root)
}

/// Turn a line of `git` output into an absolute path rooted at `root` when git
/// answered with a relative one.
fn command_path(raw: &[u8], root: &Path) -> Option<PathBuf> {
    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
    if raw.is_empty() {
        return None;
    }
    let path = bytes_to_path(raw);
    let path = if path.is_absolute() {
        path
    } else {
        root.join(path)
    };
    Some(path)
}

fn bytes_to_path(raw: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        PathBuf::from(OsString::from_vec(raw.to_vec()))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(raw).into_owned())
    }
}
