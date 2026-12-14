use std::{
    collections::{HashMap, HashSet},
    io::ErrorKind,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use globwalk::{PackageInput, fix_glob_pattern};
use ignore::{
    WalkBuilder,
    gitignore::{Gitignore, GitignoreBuilder},
};
use tracing::info;
use turbopath::{
    AbsoluteSystemPath, AbsoluteSystemPathBuf, AnchoredSystemPath, AnchoredSystemPathBuf, IntoUnix,
};
use wax::{Glob, Program, any};

use crate::{Error, GitHashes, OidHash, package_deps::InputSelection};

fn to_glob(input: &str) -> Result<Glob<'static>, Error> {
    let glob = fix_glob_pattern(input).into_unix();
    // Walked paths are package-relative and never start with `./`. Native
    // workspace contracts and authored inputs may include that prefix.
    let g = Glob::new(glob.as_str().trim_start_matches("./")).map(|g| g.into_owned())?;

    Ok(g)
}

/// Hash a set of files as git blob objects, applying CRLF→LF normalization
/// when `.gitattributes` requires it.
///
/// `attrs_root` overrides where `.gitattributes` is loaded from (e.g. the
/// git root when falling back from the git path). When `None`, uses
/// `root_path`.
///
/// `cached_attrs` reuses a pre-loaded `GitAttrs` (e.g. from `GitRepo`'s
/// `OnceLock`). When `None`, attrs are loaded from `attrs_root`.
pub(crate) fn hash_files(
    root_path: &AbsoluteSystemPath,
    files: impl Iterator<Item = impl AsRef<AnchoredSystemPath>>,
    allow_missing: bool,
    attrs_root: Option<&AbsoluteSystemPath>,
    cached_attrs: Option<&crate::crlf::GitAttrs>,
) -> Result<GitHashes, Error> {
    let effective_attrs_root = attrs_root.unwrap_or(root_path);
    let mut owned_attrs = None;
    let attrs = crate::crlf::resolve_or_load(cached_attrs, effective_attrs_root, &mut owned_attrs);
    let mut hashes = GitHashes::new();
    for file in files.into_iter() {
        let anchored = file.as_ref();
        let path = root_path.resolve(anchored);
        let root_relative = anchored.to_unix();
        let attr_path = effective_attrs_root.anchor(&path)?.to_unix();
        match hash_file_with_attrs(&path, attr_path.as_str(), attrs) {
            Ok(hash) => hashes.insert(root_relative, hash),
            Err(Error::Io(ref io_error, _))
                if allow_missing && io_error.kind() == ErrorKind::NotFound =>
            {
                continue;
            }
            Err(Error::Io(io_error, _)) => {
                return Err(Error::hash_file(path, io_error));
            }
            Err(e) => return Err(e),
        };
    }
    Ok(hashes)
}

/// Hash a file as a git blob, applying CRLF→LF normalization when
/// `.gitattributes` requires it.
///
/// `attr_path` must be relative to the root where `GitAttrs` was loaded
/// (typically turbo_root or git_root). This is NOT necessarily the same as
/// the package-relative path used for hash map insertion — callers must
/// compute the correct root-relative path.
fn hash_file_with_attrs(
    path: &AbsoluteSystemPath,
    attr_path: &str,
    attrs: Option<&crate::crlf::GitAttrs>,
) -> Result<OidHash, Error> {
    let text_attr = attrs
        .map(|a| a.resolve_text_attr(attr_path))
        .unwrap_or(crate::crlf::TextAttr::Unspecified);

    crate::crlf::manual_hash_file_maybe_normalized(path, text_attr)
}

pub(crate) fn hash_discovered_file(
    root: &AbsoluteSystemPath,
    path: &AbsoluteSystemPath,
    attr_path: &str,
    attrs: Option<&crate::crlf::GitAttrs>,
) -> Result<Option<OidHash>, Error> {
    let text_attr = attrs
        .map(|attrs| attrs.resolve_text_attr(attr_path))
        .unwrap_or(crate::crlf::TextAttr::Unspecified);
    match crate::crlf::hash_file_as_git_blob(root, path, text_attr) {
        Ok(Some(hash)) => Ok(Some(hash)),
        Ok(None) => {
            info!(%path, "skipping non-regular hash candidate");
            Ok(None)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            info!(%path, "discovered hash candidate disappeared");
            Ok(None)
        }
        Err(error) => Err(Error::hash_file(path.to_owned(), error)),
    }
}

pub(crate) fn hash_discovered_files(
    root_path: &AbsoluteSystemPath,
    files: impl Iterator<Item = impl AsRef<AnchoredSystemPath>>,
    attrs_root: Option<&AbsoluteSystemPath>,
    cached_attrs: Option<&crate::crlf::GitAttrs>,
) -> Result<GitHashes, Error> {
    let effective_attrs_root = attrs_root.unwrap_or(root_path);
    let mut owned_attrs = None;
    let attrs = crate::crlf::resolve_or_load(cached_attrs, effective_attrs_root, &mut owned_attrs);
    let mut hashes = GitHashes::new();
    for file in files {
        let anchored = file.as_ref();
        let path = root_path.resolve(anchored);
        let attr_path = effective_attrs_root.anchor(&path)?.to_unix();
        if let Some(hash) = hash_discovered_file(root_path, &path, attr_path.as_str(), attrs)? {
            hashes.insert(anchored.to_unix(), hash);
        }
    }
    Ok(hashes)
}

/// The canonical form of `path`, or the path itself when it cannot be resolved.
fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// The directories a walk of one package enters, and how often.
///
/// A directory link below the walk root is entered only when its logical path
/// has no `node_modules` component (package managers own those links, and the
/// lockfile and package graph already capture them), when it resolves inside
/// the repository and outside Git metadata, and when the walk hasn't already
/// entered the directory it resolves to. Without this, pnpm's workspace links
/// make the walk revisit each dependency once per path through the package
/// graph.
///
/// The directory a link resolves to is compared against every directory the
/// walk entered, ordinary ones included. Links to nested ancestors of one
/// subtree resolve to different targets, so counting link targets alone still
/// walks that subtree once per link and keeps a copy of its files under each
/// alias.
///
/// A directory reached without a link is walked whatever the walk entered
/// before it. It is the path the repository holds, `.gitignore` and the cache
/// key are stated in terms of it, and a link that sorts ahead of it must not
/// stand in for it.
///
/// Pruning a link costs the alias's copy of the tree, which is the point, but
/// an exclusion names one path rather than every route to a file. A file the
/// walk dropped because an exclusion matched its own path is still an input
/// while a pruned link reaches the directory that holds it and no ignore rule
/// hides the file under that link, so the walk hands the alias back for the
/// file to be read through. Ignore rules still decide which files a package
/// has at all, the same way they hide the alias's own spelling.
///
/// Maximum `(file, alias)` ignore checks performed during alias recovery so an
/// adversarial archive with N symlinks over M excluded/ignored files cannot
/// force Θ(N × M) CPU work. Exceeding the budget returns an explicit error
/// rather than a partial or over-inclusive hash map.
const MAX_ALIAS_RECOVERY_PROBES: usize = 65_536;

fn alias_recovery_budget_exceeded(package: &AbsoluteSystemPath) -> Error {
    Error::Io(
        std::io::Error::other(format!(
            "alias recovery in {package} exceeded the limit of {MAX_ALIAS_RECOVERY_PROBES} probes"
        )),
        std::backtrace::Backtrace::capture(),
    )
}

/// `skipped_dir` is pruned along with its contents.
struct BoundedWalk {
    walk_root: PathBuf,
    canonical_walk_root: PathBuf,
    repo_root: PathBuf,
    skipped_dir: Option<PathBuf>,
    /// The directory each entered path physically is, so that a directory
    /// reached without a link costs no resolution.
    canonical: HashMap<PathBuf, PathBuf>,
    /// The physical directories those entries were, so that a second route to
    /// one costs no walk.
    entered: HashSet<PathBuf>,
    /// The first logical path where each physical directory was entered.
    entered_path: HashMap<PathBuf, PathBuf>,
    /// Directory links that were entered (not pruned), so if any descendant
    /// directory beneath one is later pruned, the enclosing link's own symlink
    /// blob is still hashed to detect retargeting.
    entered_links: HashSet<PathBuf>,
    /// Directory links pruned because the walk had already entered what they
    /// name. Their own entry is still an input: it says which directory the
    /// link points at.
    pruned: Vec<PathBuf>,
    /// Every link pruned for each directory the walk had already entered, so a
    /// file an exclusion or ignore rule dropped at its own path can be read
    /// through any route whose spelling the ignore rules allow.
    pruned_aliases: HashMap<PathBuf, Vec<PathBuf>>,
}

impl BoundedWalk {
    fn new(
        walk_root: &AbsoluteSystemPath,
        repo_root: &AbsoluteSystemPath,
        skipped_dir: Option<AbsoluteSystemPathBuf>,
    ) -> Self {
        let walk_root = walk_root.as_std_path().to_owned();
        let canonical = canonical_or_self(&walk_root);
        Self {
            repo_root: canonical_or_self(repo_root.as_std_path()),
            skipped_dir: skipped_dir.map(|dir| dir.as_std_path().to_owned()),
            canonical: HashMap::from([(walk_root.clone(), canonical.clone())]),
            entered: HashSet::from([canonical.clone()]),
            entered_path: HashMap::from([(canonical.clone(), walk_root.clone())]),
            entered_links: HashSet::new(),
            pruned: Vec::new(),
            pruned_aliases: HashMap::new(),
            canonical_walk_root: canonical,
            walk_root,
        }
    }

    /// Whether the walk may yield `entry`, descending into it when it is a
    /// directory.
    fn allows(&mut self, entry: &ignore::DirEntry) -> bool {
        let path = entry.path();
        if self.skipped_dir.as_deref() == Some(path) {
            return false;
        }
        let is_dir = entry
            .file_type()
            .is_some_and(|file_type| file_type.is_dir());
        if entry.depth() == 0 || !is_dir {
            return true;
        }
        if !entry.path_is_symlink() {
            let canonical = self.canonical_of(path);
            let is_real_spelling = path
                .strip_prefix(&self.walk_root)
                .ok()
                .is_some_and(|rel| self.canonical_walk_root.join(rel) == canonical);
            if self.enter(path, canonical.clone()) {
                return true;
            }
            if is_real_spelling {
                self.canonical.insert(path.to_owned(), canonical);
                return true;
            }
            // An ordinary directory reached beneath an earlier symlink (e.g.
            // deepest-target-first overlapping ancestor links) has already been
            // entered; prune the duplicate subtree and record `path` as an
            // alias for recovery without retaining N × M directory spellings.
            let self_contained = path
                .parent()
                .and_then(|parent| self.canonical.get(parent))
                .is_some_and(|parent_phys| parent_phys.starts_with(&canonical));
            // Hash any entered enclosing directory symlink whose descendant was
            // just pruned so retargeting that link (e.g. `b -> zdata/p` to
            // `b -> zdata/r` when both `b/q` and `b/s` are pruned) still
            // invalidates the package hashes.
            self.mark_enclosing_links_pruned(path);
            if !self_contained {
                self.pruned_aliases
                    .entry(canonical)
                    .or_default()
                    .push(path.to_owned());
            }
            return false;
        }
        self.allows_link(path)
    }

    /// Record any entered directory symlink ancestor of `path` in `pruned` so
    /// its own `dirlink` hash is included whenever any descendant (ordinary
    /// directory or symlink) beneath it is pruned.
    fn mark_enclosing_links_pruned(&mut self, path: &Path) {
        let mut ancestor = path.parent();
        while let Some(dir) = ancestor {
            if self.entered_links.remove(dir) {
                self.pruned.push(dir.to_owned());
            }
            if dir == self.walk_root {
                break;
            }
            ancestor = dir.parent();
        }
    }

    /// Whether the walk may enter the directory link `path`.
    fn allows_link(&mut self, path: &Path) -> bool {
        let Some(target) = self.valid_link_target(path) else {
            return false;
        };
        if self.enter(path, target.clone()) {
            self.entered_links.insert(path.to_owned());
            return true;
        }
        self.mark_enclosing_links_pruned(path);
        // A self-contained directory link (pointing at its own enclosing
        // directory or an ancestor of it) forms a cycle and never supplies an
        // alternate recovery spelling; still hash its symlink blob entry.
        let self_contained = path
            .parent()
            .and_then(|parent| self.canonical.get(parent))
            .is_some_and(|parent_phys| parent_phys.starts_with(&target));
        if !self_contained {
            self.pruned_aliases
                .entry(target)
                .or_default()
                .push(path.to_owned());
        }
        self.pruned.push(path.to_owned());
        false
    }

    /// Resolves a directory link `path`, returning `None` if it sits inside
    /// `node_modules`, cannot be resolved, or points outside `repo_root` / into
    /// Git metadata.
    fn valid_link_target(&self, path: &Path) -> Option<PathBuf> {
        let in_node_modules = path.strip_prefix(&self.walk_root).is_ok_and(|relative| {
            relative
                .components()
                .any(|component| component.as_os_str() == "node_modules")
        });
        if in_node_modules {
            return None;
        }
        let target = std::fs::canonicalize(path).ok()?;
        let inside_repo = target.strip_prefix(&self.repo_root).is_ok_and(|relative| {
            !relative.components().any(|component| {
                component
                    .as_os_str()
                    .to_str()
                    .is_some_and(turbopath::is_git_metadata_component)
            })
        });
        inside_repo.then_some(target)
    }

    /// Record that the walk entered `path`, which physically is `canonical`,
    /// and say whether this is the first time it entered that directory.
    fn enter(&mut self, path: &Path, canonical: PathBuf) -> bool {
        let first = self.entered.insert(canonical.clone());
        if first {
            self.canonical.insert(path.to_owned(), canonical.clone());
            self.entered_path.insert(canonical, path.to_owned());
        }
        first
    }

    /// The directory `path` physically is. A directory the walk reaches without
    /// a link is its parent's directory plus its own name, so only a link pays
    /// for resolution.
    fn canonical_of(&self, path: &Path) -> PathBuf {
        path.parent()
            .zip(path.file_name())
            .and_then(|(parent, name)| Some(self.canonical.get(parent)?.join(name)))
            .unwrap_or_else(|| canonical_or_self(path))
    }

    /// Lazily visits cycle-free candidate alias spellings for `path` through
    /// pruned links that reach a directory holding it (including chained pruned
    /// links such as `adata -> bdata/inner -> zalias/inner`), nearest aliases
    /// first, deduplicating in O(1) and charging every candidate against
    /// `remaining_probes` before retaining it or invoking `visit`.
    ///
    /// `physical_parent`, when provided, gives the canonical path of
    /// `path.parent()` even when that directory was skipped by `.gitignore`
    /// during the primary walk (and therefore absent from `self.canonical`).
    /// Returns `true` if `remaining_probes` was exhausted while another
    /// candidate alias remained to be probed.
    fn for_each_alias(
        &self,
        path: &Path,
        physical_parent: Option<&Path>,
        remaining_probes: &mut usize,
        mut visit: impl FnMut(PathBuf) -> ControlFlow<()>,
    ) -> bool {
        let mut seen: HashSet<PathBuf> = HashSet::from([path.to_owned()]);
        let mut queue: std::collections::VecDeque<(PathBuf, Option<PathBuf>, Vec<PathBuf>)> =
            std::collections::VecDeque::from([(
                path.to_owned(),
                physical_parent.map(Path::to_owned),
                Vec::new(),
            )]);
        while let Some((seed, seed_phys, used_targets)) = queue.pop_front() {
            let mut current = seed.as_path();
            let mut current_phys = seed_phys.as_deref();
            let mut names = Vec::new();
            while let Some((parent, name)) = current.parent().zip(current.file_name()) {
                names.push(name);
                let physical = self
                    .canonical
                    .get(parent)
                    .map(PathBuf::as_path)
                    .or(current_phys);
                if let Some(physical) = physical
                    && !used_targets.iter().any(|u| u == physical)
                    && let Some(aliases) = self.pruned_aliases.get(physical)
                {
                    for alias in aliases {
                        // Charge every alias iteration—including cycle
                        // rejections—against the shared probe budget so
                        // repeated links cannot bypass work bounds.
                        if *remaining_probes == 0 {
                            return true;
                        }
                        *remaining_probes -= 1;

                        // Reject cyclic and self-contained alias chains: do not
                        // substitute an alias whose enclosing directory lies
                        // inside `physical` or any target already expanded on
                        // this path.
                        let alias_parent_phys = alias.parent().and_then(|p| self.canonical.get(p));
                        if alias_parent_phys.is_some_and(|p| {
                            p.starts_with(physical) || used_targets.iter().any(|u| p.starts_with(u))
                        }) {
                            continue;
                        }

                        let mut aliased = alias.clone();
                        for name in names.iter().rev() {
                            aliased.push(*name);
                        }
                        if !seen.insert(aliased.clone()) {
                            continue;
                        }
                        let next_phys = aliased
                            .parent()
                            .and_then(|p| self.canonical.get(p).cloned())
                            .or_else(|| seed_phys.clone());
                        if visit(aliased.clone()).is_break() {
                            return false;
                        }
                        let mut next_used = used_targets.clone();
                        next_used.push(physical.to_owned());
                        queue.push_back((aliased, next_phys, next_used));
                    }
                }
                current = parent;
                current_phys = current_phys.and_then(Path::parent);
            }
        }
        false
    }
}

/// The entry filter for one manual `ignore` walk, holding its [`BoundedWalk`]
/// across the walk's entries.
struct BoundedEntryFilter {
    walk: Arc<Mutex<BoundedWalk>>,
}

impl BoundedEntryFilter {
    fn new(
        walk_root: &AbsoluteSystemPath,
        repo_root: &AbsoluteSystemPath,
        skipped_dir: Option<AbsoluteSystemPathBuf>,
    ) -> Self {
        Self {
            walk: Arc::new(Mutex::new(BoundedWalk::new(
                walk_root,
                repo_root,
                skipped_dir,
            ))),
        }
    }

    /// The predicate to hand to `ignore::WalkBuilder::filter_entry`.
    fn predicate(&self) -> impl Fn(&ignore::DirEntry) -> bool + Send + Sync + 'static {
        let walk = Arc::clone(&self.walk);
        move |entry| {
            walk.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .allows(entry)
        }
    }

    /// Takes ownership of the completed [`BoundedWalk`] after the walker is
    /// dropped.
    fn into_walk(self) -> BoundedWalk {
        match Arc::try_unwrap(self.walk) {
            Ok(mutex) => mutex
                .into_inner()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            Err(arc) => {
                let mut guard = arc.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let empty = BoundedWalk {
                    walk_root: guard.walk_root.clone(),
                    canonical_walk_root: guard.canonical_walk_root.clone(),
                    repo_root: guard.repo_root.clone(),
                    skipped_dir: guard.skipped_dir.clone(),
                    canonical: HashMap::new(),
                    entered: HashSet::new(),
                    entered_path: HashMap::new(),
                    entered_links: HashSet::new(),
                    pruned: Vec::new(),
                    pruned_aliases: HashMap::new(),
                };
                std::mem::replace(&mut *guard, empty)
            }
        }
    }
}

/// Evaluates `.ignore` and `.gitignore` visibility along a logical path's
/// ancestor chain without calling `readdir` or retaining sibling file lists.
///
/// Preserves `ignore::WalkBuilder`'s source-type precedence across the full
/// ancestor chain: `.ignore` rules (deepest to shallowest, including ancestors
/// above `root`) are evaluated before `.gitignore` rules (deepest to
/// shallowest, including ancestors above `root`), `.git/info/exclude`, and
/// global gitignore. Per-directory ignore files inside `root` are compiled at
/// most once per physical directory so many aliases to the same directory share
/// one matcher.
struct IgnoreChecker {
    root: PathBuf,
    /// `.ignore` matchers for directories strictly above `root` (deepest
    /// first).
    ancestor_dotignore: Vec<Gitignore>,
    /// `.gitignore` matchers for directories strictly above `root` (deepest
    /// first), followed by `.git/info/exclude` (when present) and global
    /// gitignore.
    ancestor_gitignore: Vec<Gitignore>,
    /// Compiled `.ignore` matcher per physical directory inside `root`.
    physical_dotignore: HashMap<PathBuf, Option<Gitignore>>,
    /// Compiled `.gitignore` matcher per physical directory inside `root`.
    physical_gitignore: HashMap<PathBuf, Option<Gitignore>>,
    /// Cached logical directory -> physical directory mapping.
    dir_physical: HashMap<PathBuf, PathBuf>,
    /// Cached ignore verdict for logical directories under `root`.
    dir_ignored: HashMap<PathBuf, bool>,
}

impl IgnoreChecker {
    fn new(
        root: &Path,
        git_root: Option<&AbsoluteSystemPath>,
        known_canonical: &HashMap<PathBuf, PathBuf>,
    ) -> Self {
        let mut ancestor_dotignore = Vec::new();
        let mut ancestor_gitignore = Vec::new();
        let mut exclude_roots: Vec<PathBuf> = Vec::new();

        // `WalkBuilder` in `get_input_file_hashes_without_git` sets
        // `.require_git(false)`, which intentionally disables `.git` boundary
        // stopping in `ignore` so `.gitignore` files are inherited across `.git`
        // boundaries both above and below `root`. Mirror that behavior here so
        // recovery never disagrees with `WalkBuilder`.
        let mut parent = root.parent();
        while let Some(dir) = parent {
            if let Some(matcher) = compile_single_ignore(dir, dir, ".ignore") {
                ancestor_dotignore.push(matcher);
            }
            if let Some(matcher) = compile_single_ignore(dir, dir, ".gitignore") {
                ancestor_gitignore.push(matcher);
            }
            if dir.join(".git").join("info").join("exclude").is_file() {
                exclude_roots.push(dir.to_owned());
            }
            parent = dir.parent();
        }
        if root.join(".git").join("info").join("exclude").is_file() {
            exclude_roots.insert(0, root.to_owned());
        }
        if let Some(gr) = git_root {
            let gr_path = gr.as_std_path().to_owned();
            if gr_path.join(".git").join("info").join("exclude").is_file()
                && !exclude_roots.contains(&gr_path)
            {
                exclude_roots.insert(0, gr_path);
            }
        }
        for gr in exclude_roots {
            let exclude = gr.join(".git").join("info").join("exclude");
            let mut builder = GitignoreBuilder::new(&gr);
            builder.add(&exclude);
            if let Ok(matcher) = builder.build() {
                ancestor_gitignore.push(matcher);
            }
        }
        let (global, _) = Gitignore::global();
        if !global.is_empty() {
            ancestor_gitignore.push(global);
        }

        let mut dir_physical = known_canonical.clone();
        dir_physical
            .entry(root.to_owned())
            .or_insert_with(|| canonical_or_self(root));

        Self {
            root: root.to_owned(),
            ancestor_dotignore,
            ancestor_gitignore,
            physical_dotignore: HashMap::new(),
            physical_gitignore: HashMap::new(),
            dir_physical,
            dir_ignored: HashMap::new(),
        }
    }

    /// Records that `dir` (and its ancestors up to `self.root`) were already
    /// accepted by `WalkBuilder` and are therefore not ignored.
    fn mark_dir_visible(&mut self, dir: &Path) {
        let mut cursor = Some(dir);
        while let Some(d) = cursor {
            if d == self.root || !d.starts_with(&self.root) {
                break;
            }
            if self.dir_ignored.insert(d.to_owned(), false).is_some() {
                break;
            }
            cursor = d.parent();
        }
    }

    /// Whether `path` (which must live under `self.root`) or any of its
    /// ancestor directories inside `self.root` is ignored.
    fn is_ignored(&mut self, path: &Path, is_dir: bool) -> bool {
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return true;
        };
        let components: Vec<_> = relative.components().collect();
        if components.is_empty() {
            return false;
        }
        // Check each ancestor directory top-down so an ignored directory blocks
        // everything beneath it without descending.
        let mut ancestor = self.root.clone();
        for component in &components[..components.len() - 1] {
            ancestor.push(component);
            if self.is_dir_ignored(&ancestor) {
                return true;
            }
        }
        if is_dir {
            self.is_dir_ignored(path)
        } else {
            self.matches_single(path, false)
        }
    }

    fn is_dir_ignored(&mut self, dir: &Path) -> bool {
        if let Some(&ignored) = self.dir_ignored.get(dir) {
            return ignored;
        }
        let ignored = self.matches_single(dir, true);
        self.dir_ignored.insert(dir.to_owned(), ignored);
        ignored
    }

    /// Evaluates ignore rules for `path` assuming all strict ancestors inside
    /// `self.root` are already known not to be ignored. Matches `WalkBuilder`'s
    /// precedence: all `.ignore` files (deepest to shallowest) before all
    /// `.gitignore` files (deepest to shallowest), `.git/info/exclude`, and
    /// global gitignore.
    fn matches_single(&mut self, path: &Path, is_dir: bool) -> bool {
        // Collect logical directories from `path.parent()` up to `self.root`
        // once so both passes reuse the exact same chain.
        let mut dirs: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut cursor = path.parent();
        while let Some(dir) = cursor {
            if !dir.starts_with(&self.root) {
                break;
            }
            let physical = self.physical_of(dir);
            dirs.push((dir.to_owned(), physical));
            if dir == self.root {
                break;
            }
            cursor = dir.parent();
        }

        // Pass 1: `.ignore` across the entire ancestor chain.
        for (dir, physical) in &dirs {
            let matcher_present = self
                .physical_dotignore
                .entry(physical.clone())
                .or_insert_with(|| compile_single_ignore(physical, physical, ".ignore"))
                .is_some();
            if matcher_present
                && let Ok(rel) = path.strip_prefix(dir)
                && let Some(Some(matcher)) = self.physical_dotignore.get(physical)
            {
                let anchored = physical.join(rel);
                match matcher.matched(&anchored, is_dir) {
                    ignore::Match::Ignore(_) => return true,
                    ignore::Match::Whitelist(_) => return false,
                    ignore::Match::None => {}
                }
            }
        }
        for matcher in &self.ancestor_dotignore {
            match matcher.matched(path, is_dir) {
                ignore::Match::Ignore(_) => return true,
                ignore::Match::Whitelist(_) => return false,
                ignore::Match::None => {}
            }
        }

        // Pass 2: `.gitignore` across the entire ancestor chain, then
        // `.git/info/exclude` and global gitignore.
        for (dir, physical) in &dirs {
            let matcher_present = self
                .physical_gitignore
                .entry(physical.clone())
                .or_insert_with(|| compile_single_ignore(physical, physical, ".gitignore"))
                .is_some();
            if matcher_present
                && let Ok(rel) = path.strip_prefix(dir)
                && let Some(Some(matcher)) = self.physical_gitignore.get(physical)
            {
                let anchored = physical.join(rel);
                match matcher.matched(&anchored, is_dir) {
                    ignore::Match::Ignore(_) => return true,
                    ignore::Match::Whitelist(_) => return false,
                    ignore::Match::None => {}
                }
            }
        }
        for matcher in &self.ancestor_gitignore {
            match matcher.matched(path, is_dir) {
                ignore::Match::Ignore(_) => return true,
                ignore::Match::Whitelist(_) => return false,
                ignore::Match::None => {}
            }
        }
        false
    }

    fn physical_of(&mut self, dir: &Path) -> PathBuf {
        if let Some(p) = self.dir_physical.get(dir) {
            return p.clone();
        }
        let physical = if dir.is_symlink() {
            canonical_or_self(dir)
        } else if let Some((parent, name)) = dir.parent().zip(dir.file_name()) {
            if parent.starts_with(&self.root) {
                self.physical_of(parent).join(name)
            } else {
                canonical_or_self(dir)
            }
        } else {
            canonical_or_self(dir)
        };
        self.dir_physical.insert(dir.to_owned(), physical.clone());
        physical
    }
}

/// Encodes a relative path using Unix `/` separators so directory-link hash
/// payloads are identical across Unix and Windows for equivalent trees.
fn encode_unix_relative_path(path: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    for component in path.components() {
        if let std::path::Component::Normal(part) = component {
            if !out.is_empty() {
                out.push(b'/');
            }
            out.extend_from_slice(part.as_encoded_bytes());
        }
    }
    out
}

/// Compiles a single ignore file (`filename`, e.g. `.ignore` or `.gitignore`)
/// inside `dir`, anchored at `anchor`. Returns `None` when the file does not
/// exist.
fn compile_single_ignore(dir: &Path, anchor: &Path, filename: &str) -> Option<Gitignore> {
    let file = dir.join(filename);
    if !file.is_file() {
        return None;
    }
    let mut builder = GitignoreBuilder::new(anchor);
    builder.add(&file);
    builder.build().ok()
}

/// Whether a walk error is a directory link back to one of its ancestors.
/// The bounded walk skips those links instead of failing.
fn is_link_cycle(error: &ignore::Error) -> bool {
    match error {
        ignore::Error::Loop { .. } => true,
        ignore::Error::WithPath { err, .. }
        | ignore::Error::WithDepth { err, .. }
        | ignore::Error::WithLineNumber { err, .. } => is_link_cycle(err),
        _ => false,
    }
}

/// Whether a walk error is an entry with nothing to hash. The walker follows
/// links, so a dangling symlink is reported as a `NotFound` error instead of
/// an entry, and a file deleted mid-walk surfaces the same way. Neither is a
/// reason to fail the run.
fn is_missing_entry(error: &ignore::Error) -> bool {
    error
        .io_error()
        .is_some_and(|error| error.kind() == ErrorKind::NotFound)
}

#[cfg(test)]
pub(crate) fn get_package_file_hashes_without_git<S: AsRef<str>>(
    turbo_root: &AbsoluteSystemPath,
    package_path: &AnchoredSystemPath,
    inputs: &[S],
    include_default_files: bool,
    git_root: Option<&AbsoluteSystemPath>,
    cached_attrs: Option<&crate::crlf::GitAttrs>,
) -> Result<GitHashes, Error> {
    get_input_file_hashes_without_git(
        turbo_root,
        package_path,
        inputs,
        InputSelection::Package {
            include_default_files,
        },
        git_root,
        cached_attrs,
    )
}

pub(crate) fn get_input_file_hashes_without_git<S: AsRef<str>>(
    turbo_root: &AbsoluteSystemPath,
    package_path: &AnchoredSystemPath,
    inputs: &[S],
    selection: InputSelection,
    git_root: Option<&AbsoluteSystemPath>,
    cached_attrs: Option<&crate::crlf::GitAttrs>,
) -> Result<GitHashes, Error> {
    let include_configs = matches!(selection, InputSelection::Package { .. });
    // An empty input list selects the package's default files, the same way an
    // explicit `$TURBO_DEFAULT$` does. The git hasher treats the two alike.
    let include_default_files = match selection {
        InputSelection::Package {
            include_default_files,
        } => include_default_files || inputs.is_empty(),
        InputSelection::Exact => false,
    };
    let full_package_path = turbo_root.resolve(package_path);
    let package_unix_path = package_path.to_unix();
    let mut hashes = GitHashes::new();
    let exact_exclusions = if include_configs {
        Vec::new()
    } else {
        crate::package_deps::exact_input_exclusions(package_unix_path.as_str(), inputs)?
    };

    let effective_attrs_root = git_root.unwrap_or(turbo_root);
    let git_metadata_path = effective_attrs_root.join_component(".git");
    let mut owned_attrs = None;
    let attrs = crate::crlf::resolve_or_load(cached_attrs, effective_attrs_root, &mut owned_attrs);

    let mut local_inclusions: Vec<String> = Vec::new();
    let mut local_exclusions: Vec<String> = Vec::new();
    let mut external_inclusions = Vec::new();
    let mut external_exclusions = Vec::new();
    for pattern in inputs {
        let input = PackageInput::resolve(package_unix_path.as_str(), pattern.as_ref())?;
        match (input.package_relative(), input.is_exclusion()) {
            (Some(relative), true) => local_exclusions.push(relative.to_owned()),
            (Some(relative), false) => local_inclusions.push(relative.to_owned()),
            (None, true) => external_exclusions.push(input.into_glob()),
            (None, false) => external_inclusions.push(input.into_glob()),
        }
    }
    for inclusion in &local_inclusions {
        external_inclusions
            .push(PackageInput::resolve(package_unix_path.as_str(), inclusion)?.into_glob());
    }
    for exclusion in &local_exclusions {
        external_exclusions.push(
            PackageInput::resolve(package_unix_path.as_str(), &format!("!{exclusion}"))?
                .into_glob(),
        );
    }
    // Config files join an explicit input walk. They are the whole input set
    // when the list is exclusion-only and no default files are selected.
    let has_explicit_inclusions = !external_inclusions.is_empty();
    if include_configs && (has_explicit_inclusions || !include_default_files) {
        for name in globwalk::PACKAGE_CONFIG_INPUTS {
            external_inclusions
                .push(PackageInput::resolve(package_unix_path.as_str(), name)?.into_glob());
        }
    }
    if !external_inclusions.is_empty() {
        let files = globwalk::globwalk_with_settings(
            turbo_root,
            &external_inclusions,
            &external_exclusions,
            globwalk::WalkType::Files,
            globwalk::Settings::default().follow_links_within_base(),
        )?;
        for file_path in &files {
            if !exact_exclusions.is_empty() {
                let repo_relative =
                    AnchoredSystemPathBuf::relative_path_between(turbo_root, file_path).to_unix();
                if exact_exclusions
                    .iter()
                    .any(|glob| glob.is_match(repo_relative.as_str()))
                {
                    continue;
                }
            }
            let relative_path =
                AnchoredSystemPathBuf::relative_path_between(&full_package_path, file_path)
                    .to_unix();
            // Use attrs-root-relative path for .gitattributes pattern matching.
            let attr_path =
                AnchoredSystemPathBuf::relative_path_between(effective_attrs_root, file_path)
                    .to_unix();
            if let Some(hash) =
                hash_discovered_file(turbo_root, file_path, attr_path.as_str(), attrs)?
            {
                hashes.insert(relative_path, hash);
            }
        }
    }

    if !include_default_files {
        return Ok(hashes);
    }

    let mut excludes = Vec::new();
    for exclusion in &local_exclusions {
        for pattern in globwalk::walk_exclusion_patterns(exclusion) {
            excludes.push(to_glob(&pattern)?);
        }
    }

    let exclude_pattern = if excludes.is_empty() {
        None
    } else {
        Some(any(excludes)?)
    };

    // Exclusions apply to the union of default files and explicit inputs, the
    // way the git hasher filters that union in memory: the glob walk never
    // drops a literal include that an exclusion matches.
    if let Some(exclude_pattern) = exclude_pattern.as_ref() {
        hashes.retain(|key, _| !exclude_pattern.is_match(key.as_str()));
    }

    // Files an exclusion dropped at their own path, in case a link the walk
    // pruned reads the same content under a name the exclusion doesn't match.
    let mut dropped: Vec<PathBuf> = Vec::new();
    // Regular files hashed by the walk or recovery (with an optional physical
    // parent for recovered aliases), tracked only when `.gitattributes` is
    // active so aliases with a different `text` attribute keep their own hash.
    let mut hashed_files: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();

    // Check whether an input exclusion drops `path`, without hashing it.
    let is_excluded = |path: &AbsoluteSystemPath| -> Result<bool, Error> {
        if !exact_exclusions.is_empty() {
            let repo_relative =
                AnchoredSystemPathBuf::relative_path_between(turbo_root, path).to_unix();
            if exact_exclusions
                .iter()
                .any(|glob| glob.is_match(repo_relative.as_str()))
            {
                return Ok(true);
            }
        }
        let relative_path = full_package_path.anchor(path)?.to_unix();
        if let Some(exclude_pattern) = exclude_pattern.as_ref()
            && exclude_pattern.is_match(relative_path.as_str())
        {
            return Ok(true);
        }
        Ok(false)
    };

    // Hash one discovered entry unless an exclusion drops it or an earlier walk
    // hashed it already, and say whether it is an input now.
    let insert_discovered =
        |hashes: &mut GitHashes, path: &AbsoluteSystemPath| -> Result<bool, Error> {
            if is_excluded(path)? {
                return Ok(false);
            }
            let relative_path = full_package_path.anchor(path)?.to_unix();
            if hashes.contains_key(&relative_path) {
                return Ok(true);
            }
            let attr_path = effective_attrs_root.anchor(path)?.to_unix();
            if let Some(hash) = hash_discovered_file(turbo_root, path, attr_path.as_str(), attrs)? {
                hashes.insert(relative_path, hash);
            }
            Ok(true)
        };

    // Hash a pruned or recovered directory symlink using a domain-separated
    // `dirlink` header over both the raw `read_link` target and its resolved
    // repo-relative canonical target so neither replacing the link with a
    // regular file nor retargeting an intermediate symlink can collide.
    let canonical_repo_root = canonical_or_self(turbo_root.as_std_path());
    let insert_dir_link = |hashes: &mut GitHashes,
                           path: &AbsoluteSystemPath|
     -> Result<bool, Error> {
        if is_excluded(path)? {
            return Ok(false);
        }
        let relative_path = full_package_path.anchor(path)?.to_unix();
        if hashes.contains_key(&relative_path) {
            return Ok(true);
        }
        match std::fs::read_link(path.as_std_path()) {
            Ok(target) => {
                let resolved = std::fs::canonicalize(path.as_std_path()).ok();
                let resolved_rel = resolved
                    .as_deref()
                    .and_then(|c| c.strip_prefix(&canonical_repo_root).ok())
                    .unwrap_or_else(|| Path::new(""));
                let target_bytes = target.as_os_str().as_encoded_bytes();
                let resolved_bytes = encode_unix_relative_path(resolved_rel);
                let mut payload = Vec::with_capacity(target_bytes.len() + 1 + resolved_bytes.len());
                payload.extend_from_slice(target_bytes);
                payload.push(0);
                payload.extend_from_slice(&resolved_bytes);
                let hash = crate::crlf::hash_dir_symlink_target(&payload)?;
                hashes.insert(relative_path, hash);
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(Error::from(err)),
        }
        Ok(true)
    };

    // Default files are the package's files that `.gitignore` doesn't hide, so
    // this walk honors ignore files even when the task has inputs of its own:
    // an exclusion is still an input. Files an explicit inclusion pulled out
    // of an ignored path are already in `hashes` from the glob walk above.
    let bounded = BoundedEntryFilter::new(&full_package_path, turbo_root, Some(git_metadata_path));
    let walker = WalkBuilder::new(&full_package_path)
        .filter_entry(bounded.predicate())
        .follow_links(true)
        .sort_by_file_name(|a, b| a.cmp(b))
        .git_ignore(true)
        .require_git(false)
        .hidden(false) // this results in yielding hidden files (e.g. .gitignore)
        .build();

    for dirent in walker {
        let dirent = match dirent {
            Err(error) if is_link_cycle(&error) => continue,
            Err(error) if is_missing_entry(&error) => {
                info!(error = %error, "skipping missing hash candidate");
                continue;
            }
            dirent => dirent?,
        };
        let metadata = match dirent.metadata() {
            Ok(metadata) => metadata,
            Err(error)
                if error
                    .io_error()
                    .is_some_and(|error| error.kind() == ErrorKind::NotFound) =>
            {
                info!(path = %dirent.path().display(), "discovered hash candidate disappeared");
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        // Skip anything that isn't a regular file (directories, symlinks,
        // sockets, FIFOs, device nodes). This must be here rather than as a
        // walker filter because the root directory is always yielded.
        if !metadata.is_file() {
            continue;
        }

        let discovered = AbsoluteSystemPath::from_std_path(dirent.path())?;
        if !insert_discovered(&mut hashes, discovered)? {
            dropped.push(dirent.path().to_path_buf());
        } else if attrs.is_some() {
            hashed_files.push((dirent.path().to_path_buf(), None));
        }
    }

    let mut walk = bounded.into_walk();

    // A directory link whose target the walk had already entered (or whose
    // descendant was pruned) is still an input: hash the link with a
    // domain-separated `dirlink` header so retargeting it or replacing it with
    // a regular file always changes the package's hashes.
    for link in std::mem::take(&mut walk.pruned) {
        insert_dir_link(&mut hashes, AbsoluteSystemPath::from_std_path(&link)?)?;
    }

    // A file dropped by an input exclusion or hidden by `.gitignore` at its
    // walked path is still an input while a pruned directory link reaches it
    // under a spelling that neither excludes nor ignores it.
    if !walk.pruned_aliases.is_empty() {
        let mut ignore_checker =
            IgnoreChecker::new(full_package_path.as_std_path(), git_root, &walk.canonical);

        // Every pruned alias was already accepted by `WalkBuilder` before
        // `allows_link` ran, so the alias directory and its ancestors are known
        // visible.
        for aliases in walk.pruned_aliases.values() {
            for alias in aliases {
                ignore_checker.mark_dir_visible(alias);
            }
        }

        if !walk.pruned_aliases.is_empty() {
            let mut remaining_probes = MAX_ALIAS_RECOVERY_PROBES;
            let mut recovery_candidates: usize = 0;
            let mut dropped_set: HashSet<PathBuf> = dropped.iter().cloned().collect();
            let mut dropped_with_phys: Vec<(PathBuf, Option<PathBuf>, bool)> =
                dropped.into_iter().map(|p| (p, None, false)).collect();

            // Scan each physical directory that has pruned aliases at most once
            // to discover files hidden by `.gitignore` only at their real path
            // while visible through an alias. Iterating sorted targets and
            // skipping already-visited directories keeps nested targets
            // reachable even when an ancestor scan pruned their directory under
            // an earlier alias spelling.
            let mut initial_targets: Vec<PathBuf> = walk.pruned_aliases.keys().cloned().collect();
            initial_targets.sort();
            let mut targets: std::collections::VecDeque<PathBuf> = initial_targets.into();
            let mut visited_physical: HashSet<PathBuf> = HashSet::new();
            let mut known_aliases: HashSet<PathBuf> =
                walk.pruned_aliases.values().flatten().cloned().collect();
            let mut skipped_ignored_dirs: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new();
            let mut new_alias_targets: HashSet<PathBuf> = HashSet::new();
            let mut recovery_entered_links: HashMap<PathBuf, PathBuf> = HashMap::new();
            while let Some(target) = targets.pop_front() {
                let Some(walked_root) = walk.entered_path.get(&target).cloned() else {
                    continue;
                };
                if !visited_physical.insert(target.clone()) {
                    continue;
                }
                let mut stack = vec![(walked_root, target)];
                while let Some((logical_dir, physical_dir)) = stack.pop() {
                    let read_dir = match std::fs::read_dir(&logical_dir) {
                        Ok(rd) => rd,
                        Err(err) if err.kind() == ErrorKind::NotFound => continue,
                        Err(err) => return Err(Error::from(err)),
                    };
                    let mut entries: Vec<(bool, std::ffi::OsString, std::fs::DirEntry)> =
                        Vec::new();
                    for entry in read_dir {
                        let entry = match entry {
                            Ok(entry) => entry,
                            Err(err) if err.kind() == ErrorKind::NotFound => continue,
                            Err(err) => return Err(Error::from(err)),
                        };
                        let file_type = match entry.file_type() {
                            Ok(ft) => ft,
                            Err(err) if err.kind() == ErrorKind::NotFound => continue,
                            Err(err) => return Err(Error::from(err)),
                        };
                        entries.push((file_type.is_symlink(), entry.file_name(), entry));
                    }
                    // Process ordinary directories before sibling symlinks so a
                    // symlink route (e.g. `adata/a -> sub`) never masks the
                    // ordinary directory (`adata/sub`).
                    entries.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
                    let mut subdirs = Vec::new();
                    for (is_symlink, file_name, entry) in entries {
                        let path = entry.path();
                        if walk.skipped_dir.as_deref() == Some(path.as_path()) {
                            continue;
                        }
                        let meta = if is_symlink {
                            match std::fs::metadata(&path) {
                                Ok(m) => m,
                                Err(err)
                                    if err.kind() == ErrorKind::NotFound
                                        || format!("{:?}", err.kind()) == "FilesystemLoop" =>
                                {
                                    continue;
                                }
                                Err(err) => return Err(Error::from(err)),
                            }
                        } else {
                            match entry.metadata() {
                                Ok(m) => m,
                                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                                Err(err) => return Err(Error::from(err)),
                            }
                        };
                        if meta.is_dir() {
                            let child_phys = if is_symlink {
                                let Some(t) = walk.valid_link_target(&path) else {
                                    continue;
                                };
                                t
                            } else {
                                physical_dir.join(&file_name)
                            };
                            let already_entered = visited_physical.contains(&child_phys)
                                || (is_symlink && walk.entered_path.contains_key(&child_phys));
                            if already_entered {
                                // Hash any enclosing directory symlink entered
                                // during recovery (or the primary walk) whose
                                // descendant was just pruned here so retargeting
                                // that enclosing link invalidates hashes.
                                let mut ancestor = path.parent();
                                while let Some(dir) = ancestor {
                                    if let Some(link_parent_phys) =
                                        recovery_entered_links.remove(dir)
                                    {
                                        let link_hashed = AbsoluteSystemPath::from_std_path(dir)
                                            .ok()
                                            .and_then(|abs| full_package_path.anchor(abs).ok())
                                            .is_some_and(|rel| hashes.contains_key(&rel.to_unix()));
                                        if !link_hashed && dropped_set.insert(dir.to_owned()) {
                                            recovery_candidates += 1;
                                            if recovery_candidates > remaining_probes {
                                                return Err(alias_recovery_budget_exceeded(
                                                    &full_package_path,
                                                ));
                                            }
                                            dropped_with_phys.push((
                                                dir.to_owned(),
                                                Some(link_parent_phys),
                                                true,
                                            ));
                                        }
                                    }
                                    if walk.entered_links.remove(dir) {
                                        insert_dir_link(
                                            &mut hashes,
                                            AbsoluteSystemPath::from_std_path(dir)?,
                                        )?;
                                    }
                                    if dir == walk.walk_root {
                                        break;
                                    }
                                    ancestor = dir.parent();
                                }

                                // A non-self-contained symlink (or ordinary
                                // directory reached beneath a symlink) pointing
                                // at an already-visited directory can still
                                // expose an alternate spelling if the primary
                                // spelling is ignored. Skip self-links back to
                                // an ancestor.
                                let is_alias_spelling = is_symlink
                                    || path.strip_prefix(&walk.walk_root).ok().is_none_or(|rel| {
                                        walk.canonical_walk_root.join(rel) != child_phys
                                    });
                                if is_alias_spelling && !physical_dir.starts_with(&child_phys) {
                                    if known_aliases.insert(path.clone()) {
                                        walk.pruned_aliases
                                            .entry(child_phys.clone())
                                            .or_default()
                                            .push(path.clone());
                                        new_alias_targets.insert(child_phys.clone());
                                    }
                                    // If the primary walk entered `child_phys`
                                    // without scanning it for alias recovery,
                                    // enqueue it now so files ignored at its
                                    // real path can still be recovered via this
                                    // newly registered alias.
                                    if is_symlink && !visited_physical.contains(&child_phys) {
                                        targets.push_back(child_phys);
                                    }
                                    // If this directory link was hidden at its
                                    // walked path (so the primary walk never
                                    // hashed its symlink blob), recover and
                                    // hash a visible alias so retargeting the
                                    // link invalidates the package hashes.
                                    if is_symlink {
                                        let link_hashed = AbsoluteSystemPath::from_std_path(&path)
                                            .ok()
                                            .and_then(|abs| full_package_path.anchor(abs).ok())
                                            .is_some_and(|rel| hashes.contains_key(&rel.to_unix()));
                                        if !link_hashed && dropped_set.insert(path.clone()) {
                                            recovery_candidates += 1;
                                            if recovery_candidates > remaining_probes {
                                                return Err(alias_recovery_budget_exceeded(
                                                    &full_package_path,
                                                ));
                                            }
                                            dropped_with_phys.push((
                                                path,
                                                Some(physical_dir.clone()),
                                                true,
                                            ));
                                        }
                                    }
                                }
                                continue;
                            }
                            if ignore_checker.is_ignored(&path, true) {
                                // A directory that has its own pruned alias is
                                // already known visible through that alias.
                                let mut any_alias_visible =
                                    walk.pruned_aliases.contains_key(&child_phys);
                                if !any_alias_visible {
                                    let exhausted = walk.for_each_alias(
                                        &path,
                                        Some(&physical_dir),
                                        &mut remaining_probes,
                                        |aliased| {
                                            if !ignore_checker.is_ignored(&aliased, true) {
                                                any_alias_visible = true;
                                                return ControlFlow::Break(());
                                            }
                                            ControlFlow::Continue(())
                                        },
                                    );
                                    if exhausted {
                                        return Err(alias_recovery_budget_exceeded(
                                            &full_package_path,
                                        ));
                                    }
                                }
                                if !any_alias_visible {
                                    skipped_ignored_dirs.push((
                                        path,
                                        physical_dir.clone(),
                                        child_phys,
                                    ));
                                    continue;
                                }
                            }
                            visited_physical.insert(child_phys.clone());
                            if is_symlink {
                                walk.canonical.insert(path.clone(), child_phys.clone());
                                recovery_entered_links.insert(path.clone(), physical_dir.clone());
                            }
                            subdirs.push((path, child_phys));
                        } else if meta.is_file() {
                            let Ok(abs) = AbsoluteSystemPath::from_std_path(&path) else {
                                continue;
                            };
                            if let Ok(rel) = full_package_path.anchor(abs)
                                && hashes.contains_key(&rel.to_unix())
                            {
                                continue;
                            }
                            if dropped_set.insert(path.clone()) {
                                recovery_candidates += 1;
                                if recovery_candidates > remaining_probes {
                                    return Err(alias_recovery_budget_exceeded(&full_package_path));
                                }
                                dropped_with_phys.push((path, Some(physical_dir.clone()), false));
                            }
                        }
                    }
                    for sub in subdirs.into_iter().rev() {
                        stack.push(sub);
                    }
                }
                // If scanning later targets revealed new aliases, reconsider
                // ignored subdirectories skipped earlier whose ancestor
                // received a new alias.
                if targets.is_empty()
                    && !new_alias_targets.is_empty()
                    && !skipped_ignored_dirs.is_empty()
                {
                    let newly_aliased = std::mem::take(&mut new_alias_targets);
                    let mut still_skipped = Vec::new();
                    for (dir_path, parent_phys, child_phys) in
                        std::mem::take(&mut skipped_ignored_dirs)
                    {
                        if visited_physical.contains(&child_phys) {
                            continue;
                        }
                        if !parent_phys.ancestors().any(|a| newly_aliased.contains(a)) {
                            still_skipped.push((dir_path, parent_phys, child_phys));
                            continue;
                        }
                        let mut any_alias_visible = walk.pruned_aliases.contains_key(&child_phys);
                        if !any_alias_visible {
                            let exhausted = walk.for_each_alias(
                                &dir_path,
                                Some(&parent_phys),
                                &mut remaining_probes,
                                |aliased| {
                                    if !ignore_checker.is_ignored(&aliased, true) {
                                        any_alias_visible = true;
                                        return ControlFlow::Break(());
                                    }
                                    ControlFlow::Continue(())
                                },
                            );
                            if exhausted {
                                return Err(alias_recovery_budget_exceeded(&full_package_path));
                            }
                        }
                        if any_alias_visible {
                            walk.entered_path
                                .entry(child_phys.clone())
                                .or_insert(dir_path);
                            targets.push_back(child_phys);
                        } else {
                            still_skipped.push((dir_path, parent_phys, child_phys));
                        }
                    }
                    skipped_ignored_dirs = still_skipped;
                }
            }

            for (path, physical_parent, is_dir) in dropped_with_phys {
                let mut err: Option<Error> = None;
                let exhausted = walk.for_each_alias(
                    &path,
                    physical_parent.as_deref(),
                    &mut remaining_probes,
                    |aliased| {
                        let Ok(abs) = AbsoluteSystemPath::from_std_path(&aliased) else {
                            return ControlFlow::Continue(());
                        };
                        match is_excluded(abs) {
                            Ok(true) => return ControlFlow::Continue(()),
                            Ok(false) => {}
                            Err(e) => {
                                err = Some(e);
                                return ControlFlow::Break(());
                            }
                        }
                        if ignore_checker.is_ignored(abs.as_std_path(), is_dir) {
                            return ControlFlow::Continue(());
                        }
                        let inserted = if is_dir {
                            insert_dir_link(&mut hashes, abs)
                        } else {
                            insert_discovered(&mut hashes, abs)
                        };
                        match inserted {
                            Ok(true) => {
                                if !is_dir && attrs.is_some() {
                                    let phys_parent = physical_parent.clone().or_else(|| {
                                        path.parent().and_then(|p| walk.canonical.get(p).cloned())
                                    });
                                    hashed_files.push((aliased, phys_parent));
                                }
                                ControlFlow::Break(())
                            }
                            Ok(false) => ControlFlow::Continue(()),
                            Err(e) => {
                                err = Some(e);
                                ControlFlow::Break(())
                            }
                        }
                    },
                );
                if let Some(e) = err {
                    return Err(e);
                }
                if exhausted {
                    return Err(alias_recovery_budget_exceeded(&full_package_path));
                }
            }

            // When `.gitattributes` contains path-scoped rules (containing `/`)
            // that can assign a different `text` mode to a pruned alias (e.g.
            // `adata/** text` vs `zalias/** -text`), record one representative
            // alias hash per distinct `TextAttr` mode so CRLF edits still
            // invalidate the package hashes without N×M copies. Uniform
            // basename rules (`* text=auto`, `*.txt text`) evaluate identically
            // under every alias and require no probing.
            if let Some(git_attrs) = attrs
                && git_attrs.has_path_scoped_rules()
            {
                let mut outcome = git_attrs.new_outcome();
                let mut relevant_targets: HashSet<&Path> = walk
                    .pruned_aliases
                    .iter()
                    .filter(|(target, aliases)| {
                        let walked_relevant = walk
                            .entered_path
                            .get(*target)
                            .and_then(|p| AbsoluteSystemPath::from_std_path(p).ok())
                            .and_then(|abs| effective_attrs_root.anchor(abs).ok())
                            .is_some_and(|rel| {
                                git_attrs.may_match_path_scoped_rule(rel.to_unix().as_str())
                            });
                        walked_relevant
                            || aliases.iter().any(|alias| {
                                AbsoluteSystemPath::from_std_path(alias)
                                    .ok()
                                    .and_then(|abs| effective_attrs_root.anchor(abs).ok())
                                    .is_some_and(|rel| {
                                        git_attrs.may_match_path_scoped_rule(rel.to_unix().as_str())
                                    })
                            })
                    })
                    .map(|(target, _)| target.as_path())
                    .collect();

                // Propagate relevance transitively across chained pruned links
                // (e.g. `bdata/inner -> ../adata` and `zalias -> bdata` with
                // `zalias/** -text`): if any ancestor directory of a pruned
                // alias for `target` is itself relevant, `target` can reach the
                // path-scoped rule through that chained alias.
                if !relevant_targets.is_empty() {
                    let mut container_to_targets: HashMap<&Path, Vec<&Path>> = HashMap::new();
                    for (target, aliases) in &walk.pruned_aliases {
                        for alias in aliases {
                            let mut cur = alias.as_path();
                            while let Some(parent) = cur.parent() {
                                if let Some(phys) = walk.canonical.get(parent) {
                                    container_to_targets
                                        .entry(phys.as_path())
                                        .or_default()
                                        .push(target.as_path());
                                }
                                if parent == walk.walk_root {
                                    break;
                                }
                                cur = parent;
                            }
                        }
                    }
                    let mut queue: std::collections::VecDeque<&Path> =
                        relevant_targets.iter().copied().collect();
                    while let Some(container) = queue.pop_front() {
                        if let Some(children) = container_to_targets.get(container) {
                            for &child in children {
                                if relevant_targets.insert(child) {
                                    queue.push_back(child);
                                }
                            }
                        }
                    }
                }

                if !relevant_targets.is_empty() {
                    for (path, physical_parent) in hashed_files {
                        let mut has_relevant = false;
                        let mut cur = path.as_path();
                        let mut cur_phys = physical_parent.as_deref();
                        while let Some(parent) = cur.parent() {
                            let phys = walk
                                .canonical
                                .get(parent)
                                .map(PathBuf::as_path)
                                .or(cur_phys);
                            if let Some(phys) = phys
                                && relevant_targets.contains(phys)
                            {
                                has_relevant = true;
                                break;
                            }
                            cur = parent;
                            cur_phys = cur_phys.and_then(Path::parent);
                        }
                        if !has_relevant {
                            continue;
                        }
                        let Ok(abs) = AbsoluteSystemPath::from_std_path(&path) else {
                            continue;
                        };
                        let Ok(attr_path) = effective_attrs_root.anchor(abs) else {
                            continue;
                        };
                        let walked_attr = git_attrs
                            .resolve_text_attr_with(attr_path.to_unix().as_str(), &mut outcome);
                        let mut seen_attrs = 1u8 << (walked_attr as u8);
                        let mut err: Option<Error> = None;
                        let exhausted = walk.for_each_alias(
                            &path,
                            physical_parent.as_deref(),
                            &mut remaining_probes,
                            |aliased| {
                                let Ok(alias_abs) = AbsoluteSystemPath::from_std_path(&aliased)
                                else {
                                    return ControlFlow::Continue(());
                                };
                                match is_excluded(alias_abs) {
                                    Ok(true) => return ControlFlow::Continue(()),
                                    Ok(false) => {}
                                    Err(e) => {
                                        err = Some(e);
                                        return ControlFlow::Break(());
                                    }
                                }
                                let Ok(alias_attr_path) = effective_attrs_root.anchor(alias_abs)
                                else {
                                    return ControlFlow::Continue(());
                                };
                                let alias_attr = git_attrs.resolve_text_attr_with(
                                    alias_attr_path.to_unix().as_str(),
                                    &mut outcome,
                                );
                                let bit = 1u8 << (alias_attr as u8);
                                if (seen_attrs & bit) != 0 {
                                    return ControlFlow::Continue(());
                                }
                                if ignore_checker.is_ignored(alias_abs.as_std_path(), false) {
                                    return ControlFlow::Continue(());
                                }
                                match insert_discovered(&mut hashes, alias_abs) {
                                    Ok(true) => {
                                        seen_attrs |= bit;
                                        if seen_attrs == 0b1111 {
                                            ControlFlow::Break(())
                                        } else {
                                            ControlFlow::Continue(())
                                        }
                                    }
                                    Ok(false) => ControlFlow::Continue(()),
                                    Err(e) => {
                                        err = Some(e);
                                        ControlFlow::Break(())
                                    }
                                }
                            },
                        );
                        if let Some(e) = err {
                            return Err(e);
                        }
                        if exhausted {
                            return Err(alias_recovery_budget_exceeded(&full_package_path));
                        }
                    }
                }
            }
        }
    }

    Ok(hashes)
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use test_case::test_case;
    use turbopath::{
        AbsoluteSystemPathBuf, AnchoredSystemPathBuf, RelativeUnixPath, RelativeUnixPathBuf,
    };

    use super::*;

    fn tmp_dir() -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
        let tmp_dir = tempfile::tempdir().unwrap();
        let dir = AbsoluteSystemPathBuf::try_from(tmp_dir.path().to_path_buf())
            .unwrap()
            .to_realpath()
            .unwrap();
        (tmp_dir, dir)
    }

    #[test_case(&["non-existent-file.txt"], true, false ; "allow_missing, all missing")]
    #[test_case(&["non-existent-file.txt", "existing-file.txt"], true, false ; "allow_missing, some missing, some not")]
    #[test_case(&["existing-file.txt"], true, false ; "allow_missing, none missing")]
    #[test_case(&["non-existent-file.txt"], false, true ; "don't allow_missing, all missing")]
    #[test_case(&["non-existent-file.txt", "existing-file.txt"], false, true ; "don't allow_missing, some missing, some not")]
    #[test_case(&["existing-file.txt"], false, false ; "don't allow_missing, none missing")]
    fn test_hash_files(files: &[&str], allow_missing: bool, want_err: bool) {
        let (_tmp, turbo_root) = tmp_dir();
        let test_file = turbo_root.join_component("existing-file.txt");
        test_file.create_with_contents("").unwrap();

        let expected = {
            let mut expected = GitHashes::new();
            if files.contains(&"existing-file.txt") {
                expected.insert(
                    RelativeUnixPathBuf::new("existing-file.txt").unwrap(),
                    OidHash::from_hex_str("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"),
                );
            }
            expected
        };

        let files = files
            .iter()
            .map(|s| AnchoredSystemPathBuf::from_raw(s).unwrap());
        match hash_files(&turbo_root, files, allow_missing, None, None) {
            Err(e) => assert!(want_err, "unexpected error {e}"),
            Ok(hashes) => assert_eq!(hashes, expected),
        }
    }

    #[test_case("./src/**"; "glob")]
    #[test_case("./src/"; "directory")]
    #[test_case("././src/**"; "repeated current directory")]
    fn test_current_directory_inputs_without_git(source_input: &str) {
        let (_tmp, root) = tmp_dir();
        root.join_component("src").create_dir_all().unwrap();
        root.join_components(&["src", "main.py"])
            .create_with_contents("VALUE = 1\n")
            .unwrap();
        root.join_components(&["src", "ignored.py"])
            .create_with_contents("ignored\n")
            .unwrap();
        root.join_component("pyproject.toml")
            .create_with_contents("[project]\n")
            .unwrap();
        let hash = |inputs: &[&str]| {
            get_package_file_hashes_without_git(
                &root,
                AnchoredSystemPath::new("").unwrap(),
                inputs,
                false,
                None,
                None,
            )
            .unwrap()
        };
        let expected = hash(&["src/**", "pyproject.toml", "!src/ignored.py"]);
        assert_eq!(expected.len(), 2);
        assert_eq!(
            hash(&[source_input, "./pyproject.toml", "!./src/ignored.py"]),
            expected
        );
    }

    #[test]
    fn test_hash_symlink() {
        let (_tmp, turbo_root) = tmp_dir();
        let from_to_file = turbo_root.join_component("symlink-from-to-file");
        let from_to_dir = turbo_root.join_component("symlink-from-to-dir");
        let broken = turbo_root.join_component("symlink-broken");

        let to_file = turbo_root.join_component("the-file-target");
        to_file.create_with_contents("contents").unwrap();

        let to_dir = turbo_root.join_component("the-dir-target");
        to_dir.create_dir_all().unwrap();

        from_to_file.symlink_to_file(to_file.to_string()).unwrap();
        from_to_dir.symlink_to_dir(to_dir.to_string()).unwrap();
        broken.symlink_to_file("does-not-exist").unwrap();

        // Symlink to file.
        let out = hash_files(
            &turbo_root,
            [AnchoredSystemPathBuf::from_raw("symlink-from-to-file").unwrap()].iter(),
            true,
            None,
            None,
        )
        .unwrap();
        let from_to_file_hash = out
            .get(&RelativeUnixPathBuf::new("symlink-from-to-file").unwrap())
            .unwrap();
        assert_eq!(
            from_to_file_hash,
            "0839b2e9412b314cb8bb9a20f587aa13752ae310"
        );

        // Symlink to dir, allow_missing = true.
        #[cfg(not(windows))]
        {
            let out = hash_files(
                &turbo_root,
                [AnchoredSystemPathBuf::from_raw("symlink-from-to-dir").unwrap()].iter(),
                true,
                None,
                None,
            );
            match out.err().unwrap() {
                Error::HashFile { path, source, .. } => {
                    assert_eq!(path, from_to_dir);
                    assert_eq!(source.kind(), ErrorKind::IsADirectory);
                }
                _ => panic!("wrong error"),
            };
        }

        // Symlink to dir, allow_missing = false.
        let out = hash_files(
            &turbo_root,
            [AnchoredSystemPathBuf::from_raw("symlink-from-to-dir").unwrap()].iter(),
            false,
            None,
            None,
        );
        #[cfg(windows)]
        let expected_err_kind = ErrorKind::PermissionDenied;
        #[cfg(not(windows))]
        let expected_err_kind = ErrorKind::IsADirectory;
        assert_matches!(
            out.unwrap_err(),
            Error::HashFile { path, source, .. }
                if path == from_to_dir && source.kind() == expected_err_kind
        );

        // Broken symlink with allow_missing = true.
        let out = hash_files(
            &turbo_root,
            [AnchoredSystemPathBuf::from_raw("symlink-broken").unwrap()].iter(),
            true,
            None,
            None,
        )
        .unwrap();
        let broken_hash = out.get(&RelativeUnixPathBuf::new("symlink-broken").unwrap());
        assert_eq!(broken_hash, None);

        // Broken symlink with allow_missing = false.
        let out = hash_files(
            &turbo_root,
            [AnchoredSystemPathBuf::from_raw("symlink-broken").unwrap()].iter(),
            false,
            None,
            None,
        );
        match out.err().unwrap() {
            Error::HashFile { path, source, .. } => {
                assert_eq!(path, broken);
                assert_eq!(source.kind(), ErrorKind::NotFound);
            }
            _ => panic!("wrong error"),
        };
    }

    #[cfg(unix)]
    #[test]
    fn test_external_recursive_input_skips_directory_symlink() {
        let (_tmp, turbo_root) = tmp_dir();
        let pkg_path = AnchoredSystemPathBuf::from_raw("packages/app").unwrap();
        let pkg_dir = turbo_root.resolve(&pkg_path);
        pkg_dir.create_dir_all().unwrap();
        pkg_dir
            .join_component("package.json")
            .create_with_contents("{}")
            .unwrap();

        let store_dir = turbo_root.join_components(&[".pnpm", "dep"]);
        store_dir.create_dir_all().unwrap();
        store_dir
            .join_component("index.js")
            .create_with_contents("module.exports = 1")
            .unwrap();
        let node_modules = turbo_root.join_component("node_modules");
        node_modules.create_dir_all().unwrap();
        node_modules
            .join_component("dep")
            .symlink_to_dir(store_dir.to_string())
            .unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["../../**/*"],
            false,
            None,
            None,
        )
        .unwrap();

        assert!(!hashes.contains_key(&RelativeUnixPathBuf::new("../../node_modules/dep").unwrap()));
        assert!(hashes.contains_key(&RelativeUnixPathBuf::new("package.json").unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn test_dangling_symlink_is_skipped_without_git() {
        let (_tmp, turbo_root) = tmp_dir();
        let pkg_path = AnchoredSystemPathBuf::from_raw("packages/app").unwrap();
        let pkg_dir = turbo_root.resolve(&pkg_path);
        pkg_dir.create_dir_all().unwrap();
        pkg_dir
            .join_component("package.json")
            .create_with_contents("{}")
            .unwrap();
        pkg_dir
            .join_component("index.js")
            .create_with_contents("1")
            .unwrap();
        pkg_dir
            .join_component("node_modules")
            .create_dir_all()
            .unwrap();
        pkg_dir
            .join_component("node_modules")
            .join_component(".bin")
            .create_dir_all()
            .unwrap();
        pkg_dir
            .join_components(&["node_modules", ".bin", "some-cli"])
            .symlink_to_file("../some-cli/dist/bin.js")
            .unwrap();

        let hashes = get_package_file_hashes_without_git::<&str>(
            &turbo_root,
            &pkg_path,
            &[],
            true,
            None,
            None,
        )
        .unwrap();

        assert!(hashes.contains_key(&RelativeUnixPathBuf::new("index.js").unwrap()));
        assert!(
            !hashes.contains_key(&RelativeUnixPathBuf::new("node_modules/.bin/some-cli").unwrap())
        );
    }

    #[test]
    fn test_parent_input_includes_configured_ancestor_git_metadata() {
        let (_tmp, repo_root) = tmp_dir();
        let git_dir = repo_root.join_component(".git");
        git_dir.create_dir_all().unwrap();
        git_dir
            .join_component("index.lock")
            .create_with_contents("lock")
            .unwrap();
        let turbo_root = repo_root.join_component("workspace");
        let pkg_path = AnchoredSystemPathBuf::from_raw("app").unwrap();
        let pkg_dir = turbo_root.resolve(&pkg_path);
        pkg_dir.create_dir_all().unwrap();
        pkg_dir
            .join_component("package.json")
            .create_with_contents("{}")
            .unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["../../**/*"],
            false,
            None,
            None,
        )
        .unwrap();

        assert!(hashes.contains_key(&RelativeUnixPathBuf::new("../../.git/index.lock").unwrap()));
    }

    #[test]
    fn test_get_package_file_hashes_from_processing_gitignore() {
        let root_ignore_contents = ["ignoreme", "ignorethisdir/"].join("\n");
        let pkg_ignore_contents = ["pkgignoreme", "pkgignorethisdir/"].join("\n");

        let (_tmp, turbo_root) = tmp_dir();

        let pkg_path = AnchoredSystemPathBuf::from_raw("child-dir/libA").unwrap();
        let unix_pkg_path = pkg_path.to_unix();
        let mut file_hash: Vec<(&str, &str, Option<&str>)> = vec![
            ("turbo.json", "turbo.json-file-contents", None),
            ("package.json", "root-package.json-file-contents", None),
            ("top-level-file", "top-level-file-contents", None),
            ("other-dir/other-dir-file", "other-dir-file-contents", None),
            ("ignoreme", "anything", None),
            (
                "child-dir/libA/turbo.json",
                "lib-turbo.json-content",
                Some("ca4dbb95c0829676756c6decae728252d4aa4911"),
            ),
            (
                "child-dir/libA/package.json",
                "lib-package.json-content",
                Some("55d57df9acc1b37d0cfc2c1c70379dab48f3f7e1"),
            ),
            (
                "child-dir/libA/some-file",
                "some-file-contents",
                Some("7e59c6a6ea9098c6d3beb00e753e2c54ea502311"),
            ),
            (
                "child-dir/libA/some-dir/other-file",
                "some-file-contents",
                Some("7e59c6a6ea9098c6d3beb00e753e2c54ea502311"),
            ),
            (
                "child-dir/libA/some-dir/another-one",
                "some-file-contents",
                Some("7e59c6a6ea9098c6d3beb00e753e2c54ea502311"),
            ),
            (
                "child-dir/libA/some-dir/excluded-file",
                "some-file-contents",
                Some("7e59c6a6ea9098c6d3beb00e753e2c54ea502311"),
            ),
            ("child-dir/libA/ignoreme", "anything", None),
            ("child-dir/libA/ignorethisdir/anything", "anything", None),
            ("child-dir/libA/pkgignoreme", "anything", None),
            ("child-dir/libA/pkgignorethisdir/file", "anything", None),
        ];

        let root_ignore_file = turbo_root.join_component(".gitignore");
        root_ignore_file
            .create_with_contents(root_ignore_contents)
            .unwrap();
        let pkg_ignore_file = turbo_root.resolve(&pkg_path).join_component(".gitignore");
        pkg_ignore_file.ensure_dir().unwrap();
        pkg_ignore_file
            .create_with_contents(pkg_ignore_contents)
            .unwrap();

        let mut expected = GitHashes::new();
        for (raw_unix_path, contents, expected_hash) in file_hash.iter() {
            let unix_path = RelativeUnixPath::new(raw_unix_path).unwrap();
            let file_path = turbo_root.join_unix_path(unix_path);
            file_path.ensure_dir().unwrap();
            file_path.create_with_contents(contents).unwrap();
            if let Some(hash) = expected_hash {
                println!("unix_path: {unix_path}");
                println!("unix_pkg_path: {unix_pkg_path}");
                let unix_pkg_file_path = unix_path.strip_prefix(&unix_pkg_path).unwrap();
                println!("unix_pkg_file_path: {unix_pkg_file_path}");
                expected.insert(unix_pkg_file_path.to_owned(), OidHash::from_hex_str(hash));
            }
        }
        expected.insert(
            RelativeUnixPathBuf::new(".gitignore").unwrap(),
            OidHash::from_hex_str("3237694bc3312ded18386964a855074af7b066af"),
        );

        let hashes = get_package_file_hashes_without_git::<&str>(
            &turbo_root,
            &pkg_path,
            &[],
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(hashes, expected);

        // set a hash for an ignored file
        for (raw_unix_path, _, expected_hash) in file_hash.iter_mut() {
            if *raw_unix_path == "child-dir/libA/pkgignorethisdir/file" {
                *expected_hash = Some("67aed78ea231bdee3de45b6d47d8f32a0a792f6d");
                break;
            }
        }

        expected = GitHashes::new();
        for (raw_unix_path, contents, expected_hash) in file_hash.iter() {
            let unix_path = RelativeUnixPath::new(raw_unix_path).unwrap();
            let file_path = turbo_root.join_unix_path(unix_path);
            file_path.ensure_dir().unwrap();
            file_path.create_with_contents(contents).unwrap();
            if let Some(hash) = expected_hash {
                let unix_pkg_file_path = unix_path.strip_prefix(&unix_pkg_path).unwrap();
                if (unix_pkg_file_path.ends_with("file")
                    || unix_pkg_file_path.ends_with("package.json")
                    || unix_pkg_file_path.ends_with("turbo.json"))
                    && !unix_pkg_file_path.ends_with("excluded-file")
                {
                    expected.insert(unix_pkg_file_path.to_owned(), OidHash::from_hex_str(hash));
                }
            }
        }

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["**/*file", "!some-dir/excluded-file"],
            false,
            None,
            None,
        )
        .unwrap();

        assert_eq!(hashes, expected);
    }

    #[test]
    fn test_nested_package_paths_in_parent_gitignore_are_applied() {
        // A root .gitignore can ignore a path nested more than one level inside
        // a package (e.g. "child-dir/libA/logs/exec"). Git-based hashing applies
        // such patterns, and the manual walk must match: with ignore 0.4.22 they
        // were silently dropped when the walk was rooted at the package
        // directory, so per-run files under the "ignored" path leaked into the
        // package's hashes and the affected tasks missed the cache on every run.
        let (_tmp, turbo_root) = tmp_dir();
        let pkg_path = AnchoredSystemPathBuf::from_raw("child-dir/libA").unwrap();

        turbo_root
            .join_component(".gitignore")
            .create_with_contents("child-dir/libA/logs/exec\nchild-dir/libA/shallow\n")
            .unwrap();

        for raw_unix_path in [
            "child-dir/libA/keep.txt",
            "child-dir/libA/shallow/run.log",
            "child-dir/libA/logs/exec/run.log",
        ] {
            let file_path =
                turbo_root.join_unix_path(RelativeUnixPath::new(raw_unix_path).unwrap());
            file_path.ensure_dir().unwrap();
            file_path.create_with_contents("contents").unwrap();
        }

        let hashes = get_package_file_hashes_without_git::<&str>(
            &turbo_root,
            &pkg_path,
            &[],
            false,
            None,
            None,
        )
        .unwrap();

        assert!(hashes.contains_key(&RelativeUnixPathBuf::new("keep.txt").unwrap()));
        assert!(
            !hashes.contains_key(&RelativeUnixPathBuf::new("shallow/run.log").unwrap()),
            "one-level-deep parent gitignore pattern must be applied"
        );
        assert!(
            !hashes.contains_key(&RelativeUnixPathBuf::new("logs/exec/run.log").unwrap()),
            "nested parent gitignore pattern must be applied"
        );
    }

    #[test]
    fn test_include_default_files_deduplicates_with_explicit_includes() {
        // When include_default_files=true AND explicit includes are provided,
        // the first walk collects files matching the includes, and the second
        // walk collects gitignore-respecting defaults. Files appearing in both
        // walks should not be hashed twice — verify that the result is correct
        // and contains each file exactly once.
        let (_tmp, turbo_root) = tmp_dir();
        let pkg_path = AnchoredSystemPathBuf::from_raw("my-pkg").unwrap();
        let pkg_dir = turbo_root.resolve(&pkg_path);
        pkg_dir.create_dir_all().unwrap();

        // Create files: one matched by the explicit include, one only in defaults
        let shared_file = pkg_dir.join_component("shared.ts");
        shared_file.create_with_contents("shared content").unwrap();

        let default_only = pkg_dir.join_component("default-only.ts");
        default_only
            .create_with_contents("default only content")
            .unwrap();

        let package_json = pkg_dir.join_component("package.json");
        package_json.create_with_contents("{}").unwrap();

        let turbo_json = pkg_dir.join_component("turbo.json");
        turbo_json.create_with_contents("{}").unwrap();

        // "*.ts" matches both shared.ts and default-only.ts in the first walk
        // (since git_ignore=false for explicit inputs). The second walk with
        // git_ignore=true should not re-hash files already found.
        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["*.ts"],
            true,
            None,
            None,
        )
        .unwrap();

        // All four files should appear exactly once
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("shared.ts").unwrap()),
            "shared.ts should be present"
        );
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("default-only.ts").unwrap()),
            "default-only.ts should be present"
        );
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("package.json").unwrap()),
            "package.json should be present (added by include pattern augmentation)"
        );
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("turbo.json").unwrap()),
            "turbo.json should be present (added by include pattern augmentation)"
        );

        // Verify the hash values are deterministic (same content = same hash)
        let hashes2 = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["*.ts"],
            true,
            None,
            None,
        )
        .unwrap();
        assert_eq!(hashes, hashes2, "hashes should be deterministic");
    }

    #[test]
    fn test_include_default_files_with_exclusion() {
        // Verify that exclusions work correctly when include_default_files=true:
        // excluded files should not appear even if the default walk finds them.
        let (_tmp, turbo_root) = tmp_dir();
        let pkg_path = AnchoredSystemPathBuf::from_raw("lib").unwrap();
        let pkg_dir = turbo_root.resolve(&pkg_path);
        pkg_dir.create_dir_all().unwrap();

        let keep = pkg_dir.join_component("keep.ts");
        keep.create_with_contents("keep").unwrap();

        let excluded = pkg_dir.join_component("excluded.ts");
        excluded.create_with_contents("excluded").unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["*.ts", "!excluded.ts"],
            true,
            None,
            None,
        )
        .unwrap();

        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("keep.ts").unwrap()),
            "keep.ts should be present"
        );
        assert!(
            !hashes.contains_key(&RelativeUnixPathBuf::new("excluded.ts").unwrap()),
            "excluded.ts should NOT be present"
        );
    }

    /// Regression test for https://github.com/vercel/turborepo/issues/15059
    ///
    /// An exclusion is the only input in these task definitions, so the walk
    /// has no inclusions to drive it. Without `.git` the manual walk is the
    /// only hasher, and hashing the ignored files it used to visit makes a
    /// task's own outputs inputs: the hash after a build differs from the one
    /// before it.
    #[test]
    fn test_exclusion_only_inputs_respect_gitignore() {
        let (_tmp, turbo_root) = tmp_dir();
        let pkg_path = AnchoredSystemPathBuf::from_raw("apps/web").unwrap();
        let pkg_dir = turbo_root.resolve(&pkg_path);
        pkg_dir.create_dir_all().unwrap();

        for (path, contents) in [
            ("package.json", "{}"),
            ("src/index.ts", "export {}"),
            ("src/index.test.ts", "test"),
            ("dist/out.js", "output"),
            ("node_modules/dep/index.js", "dependency"),
        ] {
            let file = pkg_dir.join_unix_path(RelativeUnixPathBuf::new(path).unwrap());
            file.ensure_dir().unwrap();
            file.create_with_contents(contents).unwrap();
        }
        turbo_root
            .join_component(".gitignore")
            .create_with_contents("node_modules\ndist\n")
            .unwrap();

        fn keys(hashes: &GitHashes) -> Vec<&str> {
            let mut keys: Vec<_> = hashes.keys().map(|key| key.as_str()).collect();
            keys.sort_unstable();
            keys
        }

        // `$TURBO_DEFAULT$` with an exclusion: the default files minus the
        // exclusion, which leaves the ignored outputs out.
        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["!**/*.test.ts"],
            true,
            None,
            None,
        )
        .unwrap();
        assert_eq!(keys(&hashes), ["package.json", "src/index.ts"]);

        // The same exclusion without `$TURBO_DEFAULT$` selects no package files
        // beyond the config inputs, matching the git hasher.
        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["!**/*.test.ts"],
            false,
            None,
            None,
        )
        .unwrap();
        assert_eq!(keys(&hashes), ["package.json"]);
    }

    /// Regression test for https://github.com/vercel/turborepo/issues/9574
    /// Directory names as inputs (e.g. "src") should match all files inside.
    #[test]
    fn test_directory_input_matches_all_files_inside() {
        let (_tmp, turbo_root) = tmp_dir();
        let pkg_path = AnchoredSystemPathBuf::from_raw("my-pkg").unwrap();
        let pkg_dir = turbo_root.resolve(&pkg_path);
        pkg_dir.create_dir_all().unwrap();

        let src_dir = pkg_dir.join_component("src");
        src_dir.create_dir_all().unwrap();
        src_dir
            .join_component("index.ts")
            .create_with_contents("export const x = 1")
            .unwrap();
        let nested = src_dir.join_component("utils");
        nested.create_dir_all().unwrap();
        nested
            .join_component("helper.ts")
            .create_with_contents("export const h = 2")
            .unwrap();

        // A file outside "src" that should NOT be included
        pkg_dir
            .join_component("readme.md")
            .create_with_contents("readme")
            .unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["src"],
            false,
            None,
            None,
        )
        .unwrap();

        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("src/index.ts").unwrap()),
            "src/index.ts should be present"
        );
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("src/utils/helper.ts").unwrap()),
            "src/utils/helper.ts should be present"
        );
        // package.json and turbo.json are auto-added when includes are specified
        assert!(
            !hashes.contains_key(&RelativeUnixPathBuf::new("readme.md").unwrap()),
            "readme.md should NOT be present"
        );
    }

    /// Directory input combined with include_default_files should include
    /// both the directory contents and default (gitignore-respecting) files.
    #[test]
    fn test_directory_input_with_default_files() {
        let (_tmp, turbo_root) = tmp_dir();
        let pkg_path = AnchoredSystemPathBuf::from_raw("my-pkg").unwrap();
        let pkg_dir = turbo_root.resolve(&pkg_path);
        pkg_dir.create_dir_all().unwrap();

        let src_dir = pkg_dir.join_component("src");
        src_dir.create_dir_all().unwrap();
        src_dir
            .join_component("index.ts")
            .create_with_contents("code")
            .unwrap();

        pkg_dir
            .join_component("package.json")
            .create_with_contents("{}")
            .unwrap();
        pkg_dir
            .join_component("other.ts")
            .create_with_contents("other")
            .unwrap();

        let hashes =
            get_package_file_hashes_without_git(&turbo_root, &pkg_path, &["src"], true, None, None)
                .unwrap();

        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("src/index.ts").unwrap()),
            "src/index.ts should be in explicit includes"
        );
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("other.ts").unwrap()),
            "other.ts should be in default files"
        );
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("package.json").unwrap()),
            "package.json should be present"
        );
    }

    /// Verify that the manual (non-git) hashing path produces OIDs identical
    /// to `git hash-object`. This is the manual-path counterpart of
    /// `hash_object::test::test_blob_hash_matches_git_hash_object` and
    /// covers the streaming I/O boundary conditions.
    #[test]
    fn test_manual_hash_matches_git_hash_object() {
        let (_tmp, turbo_root) = tmp_dir();

        // 128KB: spans multiple 64KB read buffers
        let multi_buf_content = vec![b'A'; 128 * 1024];
        // Exactly 64KB: boundary where one read fills the buffer and the next returns 0
        let exact_buf_content = vec![b'B'; 64 * 1024];

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("empty.txt", b"".to_vec()),
            ("hello.txt", b"hello world\n".to_vec()),
            ("binary.bin", vec![0u8, 1, 2, 255, 254, 253]),
            ("small.txt", vec![b'x'; 10_000]),
            ("multi_buf.bin", multi_buf_content),
            ("exact_buf.bin", exact_buf_content),
            // CRLF edge cases: without --filters, git hash-object hashes raw
            // bytes. These must remain stable after CRLF normalization is added
            // to ensure we only normalize when .gitattributes says to.
            ("lone-cr.txt", b"hello\rworld\n".to_vec()),
            ("mixed-eol.txt", b"line1\nline2\r\nline3\n".to_vec()),
            ("trailing-cr.bin", b"data\r".to_vec()),
            ("crlf-in-binary.bin", vec![0x00, b'\r', b'\n', 0xFF, 0xFE]),
            ("pure-crlf.txt", b"a\r\nb\r\nc\r\n".to_vec()),
        ];

        for (name, content) in &cases {
            std::fs::write(turbo_root.as_path().join(name), content).unwrap();
        }

        // Use a temp git repo so we can call `git hash-object`
        std::process::Command::new("git")
            .args(["init"])
            .current_dir(turbo_root.as_path())
            .output()
            .unwrap();

        for (name, _) in &cases {
            let output = std::process::Command::new("git")
                .args(["hash-object", name])
                .current_dir(turbo_root.as_path())
                .output()
                .unwrap();
            assert!(output.status.success(), "git hash-object failed for {name}");
            let expected_hash = String::from_utf8(output.stdout).unwrap();
            let expected_hash = expected_hash.trim();

            let path = turbo_root.join_component(name);
            let actual = crate::crlf::manual_hash_file_maybe_normalized(
                &path,
                crate::crlf::TextAttr::Unspecified,
            )
            .unwrap();
            assert_eq!(
                &*actual, expected_hash,
                "manual hash for {name} must match git hash-object"
            );
        }
    }

    // Regression test for https://github.com/vercel/turborepo/issues/10485
    //
    // Inputs referencing parent directories (e.g. "../../root-file") should be
    // included in the hash output, matching the behavior of the git path.
    #[test]
    fn test_parent_dir_inputs_are_hashed() {
        let (_tmp, turbo_root) = tmp_dir();

        // turbo_root/
        //   root-file
        //   packages/
        //     my-app/
        //       package.json
        let root_file = turbo_root.join_component("root-file");
        root_file
            .create_with_contents("root file contents")
            .unwrap();

        let pkg_path = AnchoredSystemPathBuf::from_raw("packages/my-app").unwrap();
        let full_pkg_path = turbo_root.resolve(&pkg_path);
        full_pkg_path.create_dir_all().unwrap();

        let pkg_json = full_pkg_path.join_component("package.json");
        pkg_json.create_with_contents("{}").unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["../../root-file"],
            false,
            None,
            None,
        )
        .unwrap();

        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("../../root-file").unwrap()),
            "input referencing a parent directory should be hashed, got keys: {:?}",
            hashes.keys().collect::<Vec<_>>()
        );
    }

    /// Regression test for https://github.com/vercel/turborepo/issues/15025
    ///
    /// A package-manager link must not be followed. A workspace where every
    /// package links to all of its dependencies is a DAG of links, so following
    /// them revisits each dependency once per path through the graph, which is
    /// exponential in the number of packages.
    #[cfg(unix)]
    #[test]
    fn test_package_manager_links_are_not_walked() {
        let (_tmp, turbo_root) = tmp_dir();
        let package_count = 10;
        for i in 0..package_count {
            let package = turbo_root.join_components(&["packages", &format!("p{i}")]);
            let index = package.join_components(&["src", "index.js"]);
            index.ensure_dir().unwrap();
            index
                .create_with_contents(format!("export const x = {i};"))
                .unwrap();
            package
                .join_component("package.json")
                .create_with_contents("{}")
                .unwrap();
            package
                .join_component("node_modules")
                .create_dir_all()
                .unwrap();
        }
        for i in 1..package_count {
            for j in 0..i {
                std::os::unix::fs::symlink(
                    format!("../../p{j}"),
                    turbo_root
                        .join_components(&["packages", &format!("p{i}"), "node_modules"])
                        .join_component(&format!("p{j}")),
                )
                .unwrap();
            }
        }
        turbo_root
            .join_component(".gitignore")
            .create_with_contents("node_modules\n")
            .unwrap();

        let last =
            AnchoredSystemPathBuf::from_raw(format!("packages/p{}", package_count - 1)).unwrap();
        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &last,
            &["!**/*.md"],
            true,
            None,
            None,
        )
        .unwrap();

        let mut keys = hashes.keys().collect::<Vec<_>>();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                &RelativeUnixPathBuf::new("package.json").unwrap(),
                &RelativeUnixPathBuf::new("src/index.js").unwrap(),
            ],
            "only the package's own files are inputs"
        );
    }

    /// Directory links inside the repository are still followed (the behavior
    /// #14825 introduced), but each target is entered at most once per walk,
    /// and links that leave the repository are pruned.
    #[cfg(unix)]
    #[test]
    fn test_in_repo_directory_links_are_followed_once() {
        let (_tmp, turbo_root) = tmp_dir();
        let (_outside, outside_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        for (file, contents) in [
            (package.join_component("package.json"), "{}"),
            (
                turbo_root.join_components(&["shared", "file.txt"]),
                "shared",
            ),
            (
                outside_root.join_components(&["outside", "file.txt"]),
                "outside",
            ),
        ] {
            file.ensure_dir().unwrap();
            file.create_with_contents(contents).unwrap();
        }
        let src = package.join_component("src");
        src.create_dir_all().unwrap();
        std::os::unix::fs::symlink("../../../shared", src.join_component("first")).unwrap();
        std::os::unix::fs::symlink("../../../shared", src.join_component("second")).unwrap();
        std::os::unix::fs::symlink(outside_root.as_std_path(), src.join_component("outside"))
            .unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
            &["!**/*.md"],
            true,
            None,
            None,
        )
        .unwrap();

        let followed: Vec<_> = ["src/first/file.txt", "src/second/file.txt"]
            .into_iter()
            .filter(|key| hashes.keys().any(|hashed| hashed.as_str() == *key))
            .collect();
        assert_eq!(
            followed.len(),
            1,
            "a link target is entered once per walk, got keys: {:?}",
            hashes.keys().collect::<Vec<_>>()
        );
        assert!(
            hashes
                .keys()
                .all(|key| !key.as_str().starts_with("src/outside")),
            "links that leave the repository are pruned, got keys: {:?}",
            hashes.keys().collect::<Vec<_>>()
        );
    }

    /// A link the walk pruned because it had already reached the directory the
    /// link names still shapes the package's inputs: retargeting it at another
    /// tree the walk also reached must change the hashes, or a cached task
    /// result would be reused for the new source.
    #[cfg(unix)]
    #[test]
    fn test_retargeting_a_shared_directory_link_changes_hashes() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        for (tree, contents) in [("first", "one"), ("second", "two")] {
            let file = package.join_components(&[tree, "file.txt"]);
            file.ensure_dir().unwrap();
            file.create_with_contents(contents).unwrap();
        }
        let link = package.join_component("zalias");
        std::os::unix::fs::symlink("first", &link).unwrap();
        let hashes = || {
            get_package_file_hashes_without_git(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &["!**/*.md"],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashes();
        link.remove().unwrap();
        std::os::unix::fs::symlink("second", &link).unwrap();
        let after = hashes();

        assert_ne!(
            before, after,
            "retargeting the link must change the package's hashes"
        );
    }

    /// Links to overlapping ancestors of one subtree are still one traversal of
    /// it. Every link to a distinct ancestor resolves to a distinct target, so
    /// deduplicating link targets alone still copies the subtree's files into
    /// the input set once per link, and a handful of links over a small
    /// tree retains as many hashes as the tree times the links.
    #[cfg(unix)]
    #[test]
    fn test_overlapping_directory_links_are_entered_once() {
        let (_tmp, turbo_root) = tmp_dir();
        // A tree of seven files per package, with six links naming overlapping
        // ancestors of it: the tree itself, then one level further down per
        // link. `alias*` sorts before the tree it names and `zalias*` after it,
        // so one package meets the links first and the other meets the tree
        // first.
        let build = |name: &str, tree: &str, link_prefix: &str| {
            let package = turbo_root.join_components(&["packages", name]);
            let mut dir = package.join_component(tree);
            dir.create_dir_all().unwrap();
            package
                .join_component("package.json")
                .create_with_contents("{}")
                .unwrap();
            dir.join_component("file0.txt")
                .create_with_contents("0")
                .unwrap();
            for level in 1..=6 {
                dir = dir.join_component(&format!("level{level}"));
                dir.create_dir_all().unwrap();
                dir.join_component(&format!("file{level}.txt"))
                    .create_with_contents(format!("{level}"))
                    .unwrap();
            }
            let mut target = PathBuf::from(tree);
            for alias in 0..6 {
                std::os::unix::fs::symlink(
                    &target,
                    package.join_component(&format!("{link_prefix}{alias}")),
                )
                .unwrap();
                target.push(format!("level{}", alias + 1));
            }
        };
        // The paths a package hashes under each tree it walks.
        let tree_paths = |root: &str| {
            let mut paths = Vec::new();
            let mut suffix = String::new();
            for level in 0..=6 {
                if level > 0 {
                    suffix.push_str(&format!("level{level}/"));
                }
                paths.push(format!("{root}/{suffix}file{level}.txt"));
            }
            paths
        };
        let hashed = |name: &str| {
            let mut keys = get_package_file_hashes_without_git(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw(format!("packages/{name}")).unwrap(),
                &["!**/*.md"],
                true,
                None,
                None,
            )
            .unwrap()
            .keys()
            .map(|key| key.as_str().to_owned())
            .collect::<Vec<_>>();
            keys.sort();
            keys
        };

        build("links-first", "zdata", "alias");
        build("tree-first", "adata", "zalias");

        let mut links_first = vec!["package.json".to_owned()];
        links_first.extend(tree_paths("zdata"));
        links_first.extend(tree_paths("alias0"));
        // Every link past the first names a directory the walk already entered,
        // so it contributes its own entry and no copy of the tree.
        links_first.extend((1..6).map(|alias| format!("alias{alias}")));
        links_first.sort();
        assert_eq!(hashed("links-first"), links_first);

        let mut tree_first = vec!["package.json".to_owned()];
        tree_first.extend(tree_paths("adata"));
        tree_first.extend((0..6).map(|alias| format!("zalias{alias}")));
        tree_first.sort();
        assert_eq!(hashed("tree-first"), tree_first);
    }

    /// An exclusion names one path, not every route to a file. A file dropped
    /// at its own path is still an input while a link the walk pruned reads it,
    /// so changing it keeps changing the package's hashes.
    #[cfg(unix)]
    #[test]
    fn test_file_excluded_at_its_own_path_is_still_read_through_a_pruned_link() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_component("adata");
        data.create_dir_all().unwrap();
        let file = data.join_component("file.txt");
        file.create_with_contents("v1").unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias")).unwrap();

        let hashed = || {
            get_package_file_hashes_without_git(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &["!adata/file.txt"],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        let mut keys: Vec<_> = before.keys().map(|key| key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["zalias", "zalias/file.txt"],
            "the excluded file is read through the link the walk pruned"
        );

        file.create_with_contents("v2").unwrap();
        assert_ne!(before, hashed(), "changing the file changes the hashes");
    }

    /// A `.gitignore` rule hides the alias a dropped file would be read
    /// through, so the file stays out of the input set and changing it leaves
    /// the package's hashes alone.
    #[cfg(unix)]
    #[test]
    fn test_recovered_alias_honors_gitignore() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_component("adata");
        data.create_dir_all().unwrap();
        let file = data.join_component("file.txt");
        file.create_with_contents("v1").unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias")).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("/zalias/file.txt\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &["!adata/file.txt"],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        let mut keys: Vec<_> = before.keys().map(|key| key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [".gitignore", "zalias"],
            "the ignored alias is not read"
        );

        file.create_with_contents("v2").unwrap();
        assert_eq!(before, hashed(), "an ignored alias leaves the hashes alone");
    }

    /// A `.gitignore` rule hiding a directory on the alias route hides the file
    /// the exclusion dropped inside it, so a change to the file leaves the
    /// package's hashes alone.
    #[cfg(unix)]
    #[test]
    fn test_recovered_alias_honors_an_ignored_directory() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_components(&["adata", "sub"]);
        data.create_dir_all().unwrap();
        let file = data.join_component("file.txt");
        file.create_with_contents("v1").unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias")).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("/zalias/sub/\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &["!adata/sub/file.txt"],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        let mut keys: Vec<_> = before.keys().map(|key| key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [".gitignore", "zalias"],
            "a file inside an ignored directory is not read"
        );

        file.create_with_contents("v2").unwrap();
        assert_eq!(
            before,
            hashed(),
            "an ignored directory leaves the hashes alone"
        );
    }

    /// Multiple sibling files excluded under the real directory must all be
    /// recovered through the pruned alias; caching the directory walk must not
    /// drop siblings after the first file.
    #[cfg(unix)]
    #[test]
    fn test_recovery_cache_keeps_sibling_files_under_pruned_alias() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_component("adata");
        data.create_dir_all().unwrap();
        let file_a = data.join_component("a.txt");
        let file_b = data.join_component("b.txt");
        file_a.create_with_contents("a1").unwrap();
        file_b.create_with_contents("b1").unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias")).unwrap();

        let hashed = || {
            get_package_file_hashes_without_git(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &["!adata/**"],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        let mut keys: Vec<_> = before.keys().map(|key| key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["zalias", "zalias/a.txt", "zalias/b.txt"]);

        file_b.create_with_contents("b2").unwrap();
        assert_ne!(
            before,
            hashed(),
            "editing the second sibling file must change the package hashes"
        );
    }

    /// A file hidden by `.gitignore` only at its real path is still an input
    /// when a pruned directory link reaches it under an unignored spelling.
    #[cfg(unix)]
    #[test]
    fn test_file_ignored_at_real_path_is_still_hashed_through_pruned_alias() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_component("adata");
        let sub = data.join_component("sub");
        sub.create_dir_all().unwrap();
        let file = data.join_component("file.txt");
        let nested = sub.join_component("nested.txt");
        file.create_with_contents("v1").unwrap();
        nested.create_with_contents("n1").unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias")).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("/adata/file.txt\n/adata/sub/\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git::<&str>(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &[],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        let mut keys: Vec<_> = before.keys().map(|key| key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                ".gitignore",
                "zalias",
                "zalias/file.txt",
                "zalias/sub/nested.txt",
            ],
            "files ignored only at their real path must still be hashed via the unignored alias"
        );

        file.create_with_contents("v2").unwrap();
        let after_file = hashed();
        assert_ne!(
            before, after_file,
            "editing the ignored real file must move hashes"
        );

        nested.create_with_contents("n2").unwrap();
        assert_ne!(
            after_file,
            hashed(),
            "editing a file inside an ignored real directory must move hashes"
        );
    }

    /// Many sibling subdirectories beneath a pruned alias must be recovered
    /// without restarting directory enumeration per parent.
    #[cfg(unix)]
    #[test]
    fn test_alias_recovery_with_many_sibling_directories_scales_linearly() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_component("adata");
        data.create_dir_all().unwrap();
        let count = 200;
        for i in 0..count {
            let dir = data.join_component(&format!("dir_{i:03}"));
            dir.create_dir_all().unwrap();
            dir.join_component("file.txt")
                .create_with_contents(format!("v{i}"))
                .unwrap();
        }
        std::os::unix::fs::symlink("adata", package.join_component("zalias")).unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
            &["!adata/**"],
            true,
            None,
            None,
        )
        .unwrap();

        assert_eq!(hashes.len(), count + 1);
        for i in 0..count {
            let key = RelativeUnixPathBuf::new(format!("zalias/dir_{i:03}/file.txt")).unwrap();
            assert!(hashes.contains_key(&key), "missing {key}");
        }
    }

    /// Many pruned directory links to the same target must deduplicate in O(1)
    /// and stop at the first usable alias without materializing every link.
    #[cfg(unix)]
    #[test]
    fn test_alias_recovery_with_many_pruned_links_stops_at_first_usable_alias() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_component("adata");
        data.create_dir_all().unwrap();
        data.join_component("file.txt")
            .create_with_contents("v1")
            .unwrap();
        let link_count = 300;
        for i in 0..link_count {
            std::os::unix::fs::symlink("adata", package.join_component(&format!("zalias_{i:03}")))
                .unwrap();
        }

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
            &["!adata/file.txt"],
            true,
            None,
            None,
        )
        .unwrap();

        assert_eq!(hashes.len(), link_count + 1);
        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("zalias_000/file.txt").unwrap()),
            "first usable alias should carry the recovered file"
        );
    }

    /// Ignored alias checks must evaluate directly without caching sibling
    /// listings per alias.
    #[cfg(unix)]
    #[test]
    fn test_alias_recovery_with_ignored_aliases_and_many_siblings() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_component("adata");
        data.create_dir_all().unwrap();
        for i in 0..50 {
            data.join_component(&format!("f_{i:02}.txt"))
                .create_with_contents(format!("v{i}"))
                .unwrap();
        }
        for i in 0..50 {
            std::os::unix::fs::symlink("adata", package.join_component(&format!("zalias_{i:02}")))
                .unwrap();
        }
        package
            .join_component(".gitignore")
            .create_with_contents("zalias_*/f_00.txt\n")
            .unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
            &["!adata/f_00.txt"],
            true,
            None,
            None,
        )
        .unwrap();

        assert!(
            !hashes.keys().any(|k| k.as_str().ends_with("f_00.txt")),
            "f_00.txt is excluded at adata and ignored under every alias"
        );
        // 49 remaining real files + 50 pruned links + .gitignore
        assert_eq!(hashes.len(), 49 + 50 + 1);
    }

    /// Package-level `.ignore` whitelisting must override a deeper `.gitignore`
    /// rule across directories during alias recovery, matching `WalkBuilder`.
    #[cfg(unix)]
    #[test]
    fn test_alias_recovery_respects_ancestor_dotignore_over_nested_gitignore() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_component("adata");
        data.create_dir_all().unwrap();
        let file = data.join_component("file.txt");
        file.create_with_contents("v1").unwrap();
        data.join_component(".gitignore")
            .create_with_contents("file.txt\n")
            .unwrap();
        package
            .join_component(".ignore")
            .create_with_contents("!**/file.txt\n")
            .unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias")).unwrap();

        let hashed = || {
            get_package_file_hashes_without_git(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &["!adata/file.txt"],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        assert!(
            before.contains_key(&RelativeUnixPathBuf::new("zalias/file.txt").unwrap()),
            "ancestor .ignore whitelist must keep zalias/file.txt visible despite nested \
             .gitignore"
        );

        file.create_with_contents("v2").unwrap();
        assert_ne!(
            before,
            hashed(),
            "editing the whitelisted alias file must change the package hashes"
        );
    }

    /// Many disjoint sibling directories each with a later-sorting pruned alias
    /// and no dropped files must select top targets in O(N log N).
    #[cfg(unix)]
    #[test]
    fn test_many_disjoint_pruned_alias_targets_without_dropped_files() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        package.create_dir_all().unwrap();
        let count = 300;
        for i in 0..count {
            let dir_name = format!("dir_{i:03}");
            let dir = package.join_component(&dir_name);
            dir.create_dir_all().unwrap();
            dir.join_component("file.txt")
                .create_with_contents(format!("v{i}"))
                .unwrap();
            std::os::unix::fs::symlink(&dir_name, package.join_component(&format!("zlink_{i:03}")))
                .unwrap();
        }

        let hashes = get_package_file_hashes_without_git::<&str>(
            &turbo_root,
            &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
            &[],
            true,
            None,
            None,
        )
        .unwrap();

        // 300 real files + 300 pruned symlink blobs
        assert_eq!(hashes.len(), count * 2);
    }

    /// A file ignored under both its real path and a first-hop pruned link is
    /// still recovered through a second-hop unignored pruned link.
    #[cfg(unix)]
    #[test]
    fn test_chained_pruned_aliases_recover_ignored_real_file() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let adata = package.join_component("adata");
        let bdata = package.join_component("bdata");
        adata.create_dir_all().unwrap();
        bdata.create_dir_all().unwrap();
        let file = adata.join_component("file.txt");
        file.create_with_contents("v1").unwrap();
        std::os::unix::fs::symlink("../adata", bdata.join_component("inner")).unwrap();
        std::os::unix::fs::symlink("bdata", package.join_component("zalias")).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("/adata/file.txt\n/bdata/inner/file.txt\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git::<&str>(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &[],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        assert!(
            before.contains_key(&RelativeUnixPathBuf::new("zalias/inner/file.txt").unwrap()),
            "chained pruned alias should recover the file: {:?}",
            before.keys().collect::<Vec<_>>()
        );

        file.create_with_contents("v2").unwrap();
        assert_ne!(before, hashed());
    }

    /// Cyclic pruned directory links (`a -> b` and `b -> a`) with an exclusion
    /// matching the file under every alias must terminate cleanly within the
    /// alias-recovery budget without producing unbounded paths.
    #[cfg(unix)]
    #[test]
    fn test_cyclic_pruned_aliases_with_basename_exclusion_terminate() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let dir_a = package.join_component("dir_a");
        let dir_b = package.join_component("dir_b");
        dir_a.create_dir_all().unwrap();
        dir_b.create_dir_all().unwrap();
        dir_a
            .join_component("secret.txt")
            .create_with_contents("v1")
            .unwrap();
        std::os::unix::fs::symlink("../dir_b", dir_a.join_component("to_b_1")).unwrap();
        std::os::unix::fs::symlink("../dir_b", dir_a.join_component("to_b_2")).unwrap();
        std::os::unix::fs::symlink("../dir_a", dir_b.join_component("to_a")).unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
            &["!**/secret.txt"],
            true,
            None,
            None,
        )
        .unwrap();

        assert!(
            !hashes.keys().any(|k| k.as_str().ends_with("secret.txt")),
            "basename exclusion should drop secret.txt under every alias"
        );
    }

    /// Exhausting the shared alias-recovery probe budget with excluded padding
    /// must return an explicit error rather than silently returning a partial
    /// or over-inclusive hash map.
    #[cfg(unix)]
    #[test]
    fn test_budget_exhaustion_returns_explicit_error() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_component("adata");
        data.create_dir_all().unwrap();
        // 260 basename-excluded files × 260 pruned aliases = 67,600 probes,
        // exceeding MAX_ALIAS_RECOVERY_PROBES (65,536) before `z_target.txt`.
        for i in 0..260 {
            data.join_component(&format!("pad_{i:03}.tmp"))
                .create_with_contents("p")
                .unwrap();
        }
        data.join_component("z_target.txt")
            .create_with_contents("v1")
            .unwrap();
        for i in 0..260 {
            std::os::unix::fs::symlink("adata", package.join_component(&format!("zalias_{i:03}")))
                .unwrap();
        }

        let result = get_package_file_hashes_without_git(
            &turbo_root,
            &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
            &["!**/*.tmp", "!adata/z_target.txt"],
            true,
            None,
            None,
        );
        assert!(
            result.is_err(),
            "exhausting the recovery probe budget must return an explicit error"
        );
    }

    /// An accepted symlink route (`adata/a -> sub`) whose file is ignored under
    /// `zalias/a/file.txt` must not mask the visible ordinary directory
    /// `zalias/sub/file.txt`, and vice versa.
    #[cfg(unix)]
    #[test]
    fn test_accepted_symlink_route_does_not_hide_visible_ordinary_sibling() {
        for (ignored_file, expected_key) in [
            ("/zalias/a/file.txt", "zalias/sub/file.txt"),
            ("/zalias/sub/file.txt", "zalias/a/file.txt"),
        ] {
            let (_tmp, turbo_root) = tmp_dir();
            let package = turbo_root.join_components(&["packages", "a"]);
            let data = package.join_component("adata");
            let sub = data.join_component("sub");
            sub.create_dir_all().unwrap();
            let file = sub.join_component("file.txt");
            file.create_with_contents("v1").unwrap();
            std::os::unix::fs::symlink("sub", data.join_component("a")).unwrap();
            std::os::unix::fs::symlink("adata", package.join_component("zalias")).unwrap();
            package
                .join_component(".gitignore")
                .create_with_contents(format!("/adata/a/\n/adata/sub/\n{ignored_file}\n"))
                .unwrap();

            let hashed = || {
                get_package_file_hashes_without_git::<&str>(
                    &turbo_root,
                    &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                    &[],
                    true,
                    None,
                    None,
                )
                .unwrap()
            };

            let before = hashed();
            assert!(
                before.contains_key(&RelativeUnixPathBuf::new(expected_key).unwrap()),
                "expected {expected_key} when ignoring {ignored_file}, got {:?}",
                before.keys().collect::<Vec<_>>()
            );

            file.create_with_contents("v2").unwrap();
            assert_ne!(before, hashed());
        }
    }

    /// When `.gitattributes` gives a pruned alias a different `text` mode than
    /// the walked path (`adata/** text` vs `zalias/** -text`), a CRLF-to-LF
    /// edit must still change the package hashes.
    #[cfg(unix)]
    #[test]
    fn test_pruned_alias_with_different_gitattributes_text_mode_stays_sensitive_to_crlf() {
        let (_tmp, turbo_root) = tmp_dir();
        let data = turbo_root.join_component("adata");
        data.create_dir_all().unwrap();
        let file = data.join_component("file.txt");
        file.create_with_contents("line1\r\nline2\r\n").unwrap();
        std::os::unix::fs::symlink("adata", turbo_root.join_component("zalias")).unwrap();
        turbo_root
            .join_component(".gitattributes")
            .create_with_contents("adata/** text\nzalias/** -text\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git::<&str>(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("").unwrap(),
                &[],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        assert!(
            before.contains_key(&RelativeUnixPathBuf::new("adata/file.txt").unwrap()),
            "walked spelling must be hashed"
        );
        assert!(
            before.contains_key(&RelativeUnixPathBuf::new("zalias/file.txt").unwrap()),
            "pruned alias with differing text mode must retain its raw-bytes hash"
        );

        file.create_with_contents("line1\nline2\n").unwrap();
        assert_ne!(
            before,
            hashed(),
            "CRLF-to-LF edit must change package hashes when an alias is -text"
        );
    }

    /// Uniform `.gitattributes` rules (`* text=auto`, `**/*.txt text=auto`,
    /// `"*.txt" text=auto`) apply identically to every directory alias and must
    /// not consume the recovery probe budget or fail on large trees with many
    /// pruned links.
    #[cfg(unix)]
    #[test]
    fn test_uniform_gitattributes_does_not_exhaust_alias_probe_budget() {
        for rule in [
            "* text=auto\n",
            "**/*.txt text=auto\n",
            "\"*.txt\" text=auto\n",
            "adata/** linguist-generated\n",
            "**/sub/* diff=rust\n",
        ] {
            let (_tmp, turbo_root) = tmp_dir();
            let data = turbo_root.join_component("adata");
            data.create_dir_all().unwrap();
            for i in 0..260 {
                data.join_component(&format!("f_{i:03}.txt"))
                    .create_with_contents("line1\r\n")
                    .unwrap();
            }
            for i in 0..260 {
                std::os::unix::fs::symlink(
                    "adata",
                    turbo_root.join_component(&format!("zalias_{i:03}")),
                )
                .unwrap();
            }
            turbo_root
                .join_component(".gitattributes")
                .create_with_contents(rule)
                .unwrap();

            let hashes = get_package_file_hashes_without_git::<&str>(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("").unwrap(),
                &[],
                true,
                None,
                None,
            )
            .unwrap();

            // 260 real files + 260 pruned symlink blobs + .gitattributes
            assert_eq!(hashes.len(), 260 + 260 + 1, "rule: {rule:?}");
        }
    }

    /// Ignored self-links inside a directory with a visible sibling alias must
    /// not be registered as recovery aliases or bypass the probe budget.
    #[cfg(unix)]
    #[test]
    fn test_ignored_self_links_do_not_bypass_alias_probe_budget() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_component("adata");
        data.create_dir_all().unwrap();
        for i in 0..50 {
            data.join_component(&format!("ig_{i:02}.log"))
                .create_with_contents("ignored")
                .unwrap();
            std::os::unix::fs::symlink(".", data.join_component(&format!("self_{i:02}"))).unwrap();
        }
        data.join_component("keep.txt")
            .create_with_contents("ok")
            .unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias")).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("*.log\nself_*\n")
            .unwrap();

        let hashes = get_package_file_hashes_without_git::<&str>(
            &turbo_root,
            &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
            &[],
            true,
            None,
            None,
        )
        .unwrap();

        let mut keys: Vec<_> = hashes.keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, [".gitignore", "adata/keep.txt", "zalias"]);
    }

    /// Path-scoped `.gitattributes` rules reachable only through chained pruned
    /// links (`bdata/inner -> ../adata`, `zalias -> bdata`, `* text` +
    /// `zalias/** -text`) must still preserve raw-bytes sensitivity to CRLF.
    #[cfg(unix)]
    #[test]
    fn test_chained_pruned_alias_with_path_scoped_gitattributes_stays_sensitive_to_crlf() {
        let (_tmp, turbo_root) = tmp_dir();
        let adata = turbo_root.join_component("adata");
        let bdata = turbo_root.join_component("bdata");
        adata.create_dir_all().unwrap();
        bdata.create_dir_all().unwrap();
        let file = adata.join_component("file.txt");
        file.create_with_contents("line1\r\nline2\r\n").unwrap();
        std::os::unix::fs::symlink("../adata", bdata.join_component("inner")).unwrap();
        std::os::unix::fs::symlink("bdata", turbo_root.join_component("zalias")).unwrap();
        turbo_root
            .join_component(".gitattributes")
            .create_with_contents("* text\nzalias/** -text\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git::<&str>(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("").unwrap(),
                &[],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        assert!(
            before.contains_key(&RelativeUnixPathBuf::new("zalias/inner/file.txt").unwrap()),
            "chained alias with -text must retain raw-bytes hash: {:?}",
            before.keys().collect::<Vec<_>>()
        );

        file.create_with_contents("line1\nline2\n").unwrap();
        assert_ne!(
            before,
            hashed(),
            "CRLF-to-LF edit must invalidate package hashes via chained -text alias"
        );
    }

    /// Directory-read errors (such as PermissionDenied on an execute-only
    /// subdirectory that is visible through a pruned alias) must propagate
    /// instead of silently returning an incomplete hash map.
    #[cfg(unix)]
    #[test]
    fn test_alias_recovery_propagates_read_dir_permission_error() {
        use std::os::unix::fs::PermissionsExt;

        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let sub = package.join_components(&["adata", "sub"]);
        sub.create_dir_all().unwrap();
        sub.join_component("file.txt")
            .create_with_contents("v1")
            .unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias")).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("/adata/sub/\n")
            .unwrap();

        std::fs::set_permissions(sub.as_std_path(), std::fs::Permissions::from_mode(0o111))
            .unwrap();
        let can_still_read = std::fs::read_dir(sub.as_std_path()).is_ok();
        let result = get_package_file_hashes_without_git::<&str>(
            &turbo_root,
            &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
            &[],
            true,
            None,
            None,
        );
        // Restore permissions before asserting so tempdir cleanup always works.
        let _ = std::fs::set_permissions(sub.as_std_path(), std::fs::Permissions::from_mode(0o755));

        if !can_still_read {
            assert!(
                result.is_err(),
                "PermissionDenied on a visible recovered subdirectory must propagate as an error"
            );
        }
    }

    /// A directory symlink hidden by `.gitignore` at its walked path
    /// (`/adata/hiddenlink/`) while visible under a pruned alias
    /// (`zalias/hiddenlink`) must have its visible symlink blob hashed so
    /// retargeting the link invalidates the package hashes.
    #[cfg(unix)]
    #[test]
    fn test_hidden_directory_link_retarget_invalidates_hashes_through_pruned_alias() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let bdata = package.join_components(&["adata", "bdata"]);
        let cdata = package.join_components(&["adata", "cdata"]);
        bdata.create_dir_all().unwrap();
        cdata.create_dir_all().unwrap();
        bdata
            .join_component("file.txt")
            .create_with_contents("one")
            .unwrap();
        cdata
            .join_component("file.txt")
            .create_with_contents("two")
            .unwrap();
        let hiddenlink = package.join_components(&["adata", "hiddenlink"]);
        std::os::unix::fs::symlink("bdata", &hiddenlink).unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias")).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("/adata/hiddenlink/\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git::<&str>(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &[],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        assert!(
            before.contains_key(&RelativeUnixPathBuf::new("zalias/hiddenlink").unwrap()),
            "visible alias of hidden directory link must be hashed: {:?}",
            before.keys().collect::<Vec<_>>()
        );

        std::fs::remove_file(hiddenlink.as_std_path()).unwrap();
        std::os::unix::fs::symlink("cdata", &hiddenlink).unwrap();

        assert_ne!(
            before,
            hashed(),
            "retargeting hiddenlink from bdata to cdata must change package hashes"
        );
    }

    /// An ignored link discovered during recovery (`adata/link -> ../bdata`)
    /// pointing at a sibling directory the primary walk already entered must
    /// still enqueue `bdata` for recovery so files ignored only at their real
    /// path (`/bdata/x`) are recovered through `zalias/link/x`.
    #[cfg(unix)]
    #[test]
    fn test_ignored_link_to_already_entered_sibling_recovers_ignored_file() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let adata = package.join_component("adata");
        let bdata = package.join_component("bdata");
        adata.create_dir_all().unwrap();
        bdata.create_dir_all().unwrap();
        let x = bdata.join_component("x");
        x.create_with_contents("v1").unwrap();
        std::os::unix::fs::symlink("../bdata", adata.join_component("link")).unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias")).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("/adata/link/\n/bdata/x\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git::<&str>(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &[],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        assert!(
            before.contains_key(&RelativeUnixPathBuf::new("zalias/link/x").unwrap()),
            "zalias/link/x must be recovered: {:?}",
            before.keys().collect::<Vec<_>>()
        );

        x.create_with_contents("v2").unwrap();
        assert_ne!(
            before,
            hashed(),
            "editing bdata/x must invalidate package hashes via zalias/link/x"
        );
    }

    /// Deepest-target-first overlapping ancestor links (`a000 -> zdata/d/.../d`
    /// followed by shallower ancestors) must prune already-entered descendant
    /// directories beneath later links so `BoundedWalk::canonical` stays O(N +
    /// M) rather than retaining N × M directory spellings.
    #[cfg(unix)]
    #[test]
    fn test_deepest_first_overlapping_ancestor_links_keep_canonical_map_linear() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let mut chain = package.join_component("zdata");
        let mut rel_targets = vec![String::from("zdata")];
        for i in 0..8 {
            chain = chain.join_component(&format!("d{i}"));
            rel_targets.push(format!("{}/d{i}", rel_targets.last().unwrap()));
        }
        chain.create_dir_all().unwrap();
        for m in 0..40 {
            chain
                .join_component(&format!("empty_{m:02}"))
                .create_dir_all()
                .unwrap();
        }
        let leaf = chain.join_component("leaf.txt");
        leaf.create_with_contents("v1").unwrap();

        // Create links sorted deepest-target first: a00 -> deepest, a08 -> zdata.
        for (idx, target) in rel_targets.iter().rev().enumerate() {
            std::os::unix::fs::symlink(target, package.join_component(&format!("a{idx:02}")))
                .unwrap();
        }

        let bounded = BoundedEntryFilter::new(&package, &turbo_root, None);
        let walker = WalkBuilder::new(&package)
            .filter_entry(bounded.predicate())
            .follow_links(true)
            .sort_by_file_name(|a, b| a.cmp(b))
            .git_ignore(true)
            .require_git(false)
            .hidden(false)
            .build();
        for entry in walker {
            let _ = entry.unwrap();
        }
        let walk = bounded.into_walk();
        // Unique physical directories: package + zdata + 8 d* + 40 empty_* = 50.
        // At most 2 spellings each (one symlink-entered + one real spelling),
        // far below N × M (9 × 40 = 360).
        assert!(
            walk.canonical.len() <= 120,
            "canonical map grew superlinearly under deepest-first ancestor links: {}",
            walk.canonical.len()
        );

        let hashes = get_package_file_hashes_without_git::<&str>(
            &turbo_root,
            &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
            &[],
            true,
            None,
            None,
        )
        .unwrap();
        assert!(
            hashes.keys().any(|k| k.as_str().ends_with("leaf.txt")),
            "leaf.txt must still be hashed: {:?}",
            hashes.keys().collect::<Vec<_>>()
        );
    }

    /// A subdirectory skipped because it was ignored under the aliases known
    /// when its parent was scanned (`adata/inner/sub` ignored under `adata` and
    /// `zfirst`) must be reconsidered when a later target discovers a new alias
    /// to an ancestor (`bdata/link -> ../adata/inner`, visible via
    /// `zsecond/link/sub/x.txt`).
    #[cfg(unix)]
    #[test]
    fn test_skipped_descendant_reconsidered_when_later_target_reveals_new_alias() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let sub = package.join_components(&["adata", "inner", "sub"]);
        let bdata = package.join_component("bdata");
        sub.create_dir_all().unwrap();
        bdata.create_dir_all().unwrap();
        let x = sub.join_component("x.txt");
        x.create_with_contents("v1").unwrap();
        std::os::unix::fs::symlink("../adata/inner", bdata.join_component("link")).unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zfirst")).unwrap();
        std::os::unix::fs::symlink("bdata", package.join_component("zsecond")).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("/adata/inner/sub/\n/zfirst/inner/sub/\n/bdata/link/\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git::<&str>(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &[],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        assert!(
            before.contains_key(&RelativeUnixPathBuf::new("zsecond/link/sub/x.txt").unwrap()),
            "zsecond/link/sub/x.txt must be recovered after bdata/link is discovered: {:?}",
            before.keys().collect::<Vec<_>>()
        );

        x.create_with_contents("v2").unwrap();
        assert_ne!(
            before,
            hashed(),
            "editing adata/inner/sub/x.txt must invalidate package hashes via \
             zsecond/link/sub/x.txt"
        );
    }

    /// When an entered directory symlink (`b -> zdata/p`) has its ordinary
    /// descendant (`b/q`) pruned because an earlier link (`a00 -> zdata/p/q`)
    /// already entered that target, `b`'s own symlink blob must still be hashed
    /// so retargeting `b -> zdata/r` invalidates the package hashes.
    #[cfg(unix)]
    #[test]
    fn test_retargeting_entered_link_with_pruned_descendant_invalidates_hashes() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let pq = package.join_components(&["zdata", "p", "q"]);
        let rs = package.join_components(&["zdata", "r", "s"]);
        pq.create_dir_all().unwrap();
        rs.create_dir_all().unwrap();
        pq.join_component("f.txt")
            .create_with_contents("one")
            .unwrap();
        rs.join_component("g.txt")
            .create_with_contents("two")
            .unwrap();
        std::os::unix::fs::symlink("zdata/p/q", package.join_component("a00")).unwrap();
        std::os::unix::fs::symlink("zdata/r/s", package.join_component("a01")).unwrap();
        let b = package.join_component("b");
        std::os::unix::fs::symlink("zdata/p", &b).unwrap();

        let hashed = || {
            get_package_file_hashes_without_git::<&str>(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &[],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        assert!(
            before.contains_key(&RelativeUnixPathBuf::new("b").unwrap()),
            "entered link b with pruned descendant must be hashed: {:?}",
            before.keys().collect::<Vec<_>>()
        );

        std::fs::remove_file(b.as_std_path()).unwrap();
        std::os::unix::fs::symlink("zdata/r", &b).unwrap();
        assert_ne!(
            before,
            hashed(),
            "retargeting b from zdata/p to zdata/r must change package hashes"
        );

        // Replacing the directory symlink with a regular file containing the
        // exact link-target bytes must also change the package hashes (domain
        // separation between `dirlink` and regular-file `blob`).
        let as_link = hashed();
        std::fs::remove_file(b.as_std_path()).unwrap();
        b.create_with_contents("zdata/r").unwrap();
        assert_ne!(
            as_link,
            hashed(),
            "replacing directory symlink b with a regular file containing its target bytes must \
             change package hashes"
        );
    }

    /// When a file is ignored at its real path (`/adata/f.txt`) and recovered
    /// through a text-normalized pruned alias (`b/f.txt`), a second pruned
    /// alias with `-text` (`c/f.txt`) must still be hashed raw so CRLF-to-LF
    /// edits invalidate the package hashes.
    #[cfg(unix)]
    #[test]
    fn test_ignored_primary_file_with_conflicting_alias_gitattributes_stays_sensitive_to_crlf() {
        let (_tmp, turbo_root) = tmp_dir();
        let adata = turbo_root.join_component("adata");
        adata.create_dir_all().unwrap();
        let file = adata.join_component("f.txt");
        file.create_with_contents("line1\r\nline2\r\n").unwrap();
        std::os::unix::fs::symlink("adata", turbo_root.join_component("b")).unwrap();
        std::os::unix::fs::symlink("adata", turbo_root.join_component("c")).unwrap();
        turbo_root
            .join_component(".gitignore")
            .create_with_contents("/adata/f.txt\n")
            .unwrap();
        turbo_root
            .join_component(".gitattributes")
            .create_with_contents("* text\nc/** -text\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git::<&str>(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("").unwrap(),
                &[],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        assert!(
            before.contains_key(&RelativeUnixPathBuf::new("c/f.txt").unwrap()),
            "raw -text alias c/f.txt must be hashed alongside recovered b/f.txt: {:?}",
            before.keys().collect::<Vec<_>>()
        );

        file.create_with_contents("line1\nline2\n").unwrap();
        assert_ne!(
            before,
            hashed(),
            "CRLF-to-LF edit must invalidate package hashes via -text alias c/f.txt"
        );
    }

    /// When an entered directory symlink (`c -> adata/ztarget`) contains a
    /// pruned relative child symlink (`c/q -> ../shared`) whose literal target
    /// stays identical after retargeting `c -> bdata/ztarget`, `c`'s own
    /// `dirlink` hash must be recorded so retargeting `c` invalidates hashes.
    #[cfg(unix)]
    #[test]
    fn test_retargeting_entered_link_with_pruned_symlink_descendant_invalidates_hashes() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let a_shared = package.join_components(&["adata", "shared"]);
        let b_shared = package.join_components(&["bdata", "shared"]);
        let a_ztarget = package.join_components(&["adata", "ztarget"]);
        let b_ztarget = package.join_components(&["bdata", "ztarget"]);
        a_shared.create_dir_all().unwrap();
        b_shared.create_dir_all().unwrap();
        a_ztarget.create_dir_all().unwrap();
        b_ztarget.create_dir_all().unwrap();
        a_shared
            .join_component("f")
            .create_with_contents("one")
            .unwrap();
        b_shared
            .join_component("f")
            .create_with_contents("two")
            .unwrap();
        std::os::unix::fs::symlink("../shared", a_ztarget.join_component("q")).unwrap();
        std::os::unix::fs::symlink("../shared", b_ztarget.join_component("q")).unwrap();
        let c = package.join_component("c");
        std::os::unix::fs::symlink("adata/ztarget", &c).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("/adata/ztarget/\n/bdata/ztarget/\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git::<&str>(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &[],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        assert!(
            before.contains_key(&RelativeUnixPathBuf::new("c").unwrap()),
            "entered link c with pruned symlink descendant must be hashed: {:?}",
            before.keys().collect::<Vec<_>>()
        );

        std::fs::remove_file(c.as_std_path()).unwrap();
        std::os::unix::fs::symlink("bdata/ztarget", &c).unwrap();
        assert_ne!(
            before,
            hashed(),
            "retargeting c from adata/ztarget to bdata/ztarget must change package hashes"
        );
    }

    /// Retargeting an intermediate symlink (`shared/ptr`) reached by a pruned
    /// directory symlink (`packages/a/zalias -> ../../shared/ptr`) must change
    /// the package's hashes even though `read_link(zalias)` is unchanged.
    #[cfg(unix)]
    #[test]
    fn test_retargeting_intermediate_symlink_under_pruned_link_invalidates_hashes() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let first = package.join_component("first");
        let second = package.join_component("second");
        let shared = turbo_root.join_component("shared");
        first.create_dir_all().unwrap();
        second.create_dir_all().unwrap();
        shared.create_dir_all().unwrap();
        first
            .join_component("file.txt")
            .create_with_contents("one")
            .unwrap();
        second
            .join_component("file.txt")
            .create_with_contents("two")
            .unwrap();
        let ptr = shared.join_component("ptr");
        std::os::unix::fs::symlink("../packages/a/first", &ptr).unwrap();
        std::os::unix::fs::symlink("../../shared/ptr", package.join_component("zalias")).unwrap();

        let hashed = || {
            get_package_file_hashes_without_git::<&str>(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &[],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        std::fs::remove_file(ptr.as_std_path()).unwrap();
        std::os::unix::fs::symlink("../packages/a/second", &ptr).unwrap();
        assert_ne!(
            before,
            hashed(),
            "retargeting intermediate symlink shared/ptr must change package hashes"
        );
    }

    /// Because `WalkBuilder` runs with `.require_git(false)`, `ignore` inherits
    /// `.gitignore` rules across `.git` boundaries both above and below the
    /// walk root. Alias recovery must match `WalkBuilder` so ignored files
    /// inside an outer or nested `.git` directory are neither dropped
    /// inconsistently nor falsely recovered.
    #[cfg(unix)]
    #[test]
    fn test_alias_recovery_matches_walkbuilder_across_git_boundaries() {
        // Case 1: outer `.gitignore` above `inner/.git/`.
        let (_tmp, outer) = tmp_dir();
        outer
            .join_component(".gitignore")
            .create_with_contents("/inner/zalias/file.txt\n*.log\n")
            .unwrap();
        let inner = outer.join_component("inner");
        inner.join_component(".git").create_dir_all().unwrap();
        let adata = inner.join_component("adata");
        adata.create_dir_all().unwrap();
        adata
            .join_component("file.txt")
            .create_with_contents("v1")
            .unwrap();
        adata
            .join_component("ignored.log")
            .create_with_contents("noise")
            .unwrap();
        std::os::unix::fs::symlink("adata", inner.join_component("zalias")).unwrap();

        let walkbuilder_files = |root: &AbsoluteSystemPath| -> HashSet<RelativeUnixPathBuf> {
            WalkBuilder::new(root)
                .follow_links(true)
                .git_ignore(true)
                .require_git(false)
                .hidden(false)
                .build()
                .filter_map(Result::ok)
                .filter(|d| d.metadata().is_ok_and(|m| m.is_file()))
                .filter_map(|d| {
                    let abs = AbsoluteSystemPath::from_std_path(d.path()).ok()?;
                    Some(root.anchor(abs).ok()?.to_unix())
                })
                .collect()
        };

        let outer_wb = walkbuilder_files(&inner);
        assert!(
            !outer_wb.contains(&RelativeUnixPathBuf::new("zalias/file.txt").unwrap()),
            "WalkBuilder with require_git(false) inherits outer .gitignore across inner/.git"
        );
        let outer_hashes = get_package_file_hashes_without_git(
            &inner,
            &AnchoredSystemPathBuf::from_raw("").unwrap(),
            &["!adata/file.txt"],
            true,
            None,
            None,
        )
        .unwrap();
        assert!(
            !outer_hashes.contains_key(&RelativeUnixPathBuf::new("zalias/file.txt").unwrap()),
            "recovery must match WalkBuilder on outer .gitignore: {:?}",
            outer_hashes.keys().collect::<Vec<_>>()
        );
        assert!(
            !outer_hashes.contains_key(&RelativeUnixPathBuf::new("zalias/ignored.log").unwrap()),
            "recovery must not resurrect ignored.log across inner/.git"
        );

        // Case 2: nested `adata/inner/.git/` below the package walk root.
        let (_tmp2, pkg) = tmp_dir();
        pkg.join_component(".gitignore")
            .create_with_contents("/zalias/inner/file.txt\n*.log\n")
            .unwrap();
        let nested = pkg.join_components(&["adata", "inner"]);
        nested.join_component(".git").create_dir_all().unwrap();
        nested
            .join_component("file.txt")
            .create_with_contents("v1")
            .unwrap();
        nested
            .join_component("ignored.log")
            .create_with_contents("noise")
            .unwrap();
        std::os::unix::fs::symlink("adata", pkg.join_component("zalias")).unwrap();

        let nested_wb = walkbuilder_files(&pkg);
        assert!(
            !nested_wb.contains(&RelativeUnixPathBuf::new("zalias/inner/file.txt").unwrap()),
            "WalkBuilder with require_git(false) inherits package .gitignore across nested .git"
        );
        let nested_hashes = get_package_file_hashes_without_git(
            &pkg,
            &AnchoredSystemPathBuf::from_raw("").unwrap(),
            &["!adata/inner/file.txt"],
            true,
            None,
            None,
        )
        .unwrap();
        assert!(
            !nested_hashes
                .contains_key(&RelativeUnixPathBuf::new("zalias/inner/file.txt").unwrap()),
            "recovery must match WalkBuilder on nested .git boundary: {:?}",
            nested_hashes.keys().collect::<Vec<_>>()
        );
        assert!(
            !nested_hashes
                .contains_key(&RelativeUnixPathBuf::new("zalias/inner/ignored.log").unwrap()),
            "recovery must not resurrect ignored.log across nested .git"
        );
    }

    #[test]
    fn test_encode_unix_relative_path_uses_forward_slashes() {
        assert_eq!(encode_unix_relative_path(Path::new("")), b"");
        assert_eq!(encode_unix_relative_path(Path::new("adata")), b"adata");
        let nested = Path::new("adata").join("sub").join("deep");
        assert_eq!(encode_unix_relative_path(&nested), b"adata/sub/deep");
    }

    /// A directory symlink first entered during recovery (`outer/link ->
    /// ../data/p`) whose child (`q`) was already scanned earlier must still
    /// have its visible alias (`zalias/link`) hashed as a `dirlink` so
    /// retargeting `outer/link -> ../data/r` invalidates package hashes.
    #[cfg(unix)]
    #[test]
    fn test_recovery_entered_link_with_already_visited_child_retarget_invalidates_hashes() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let pq = package.join_components(&["data", "p", "q"]);
        let rq = package.join_components(&["data", "r", "q"]);
        let outer = package.join_component("outer");
        pq.create_dir_all().unwrap();
        rq.create_dir_all().unwrap();
        outer.create_dir_all().unwrap();
        pq.join_component("f.txt")
            .create_with_contents("one")
            .unwrap();
        rq.join_component("f.txt")
            .create_with_contents("two")
            .unwrap();
        // Give `data/p/q` and `data/r/q` duplicate aliases so both `q` targets
        // are scanned during recovery before `outer`.
        std::os::unix::fs::symlink("data/p/q", package.join_component("a0_pq1")).unwrap();
        std::os::unix::fs::symlink("data/p/q", package.join_component("a1_pq2")).unwrap();
        std::os::unix::fs::symlink("data/r/q", package.join_component("a2_rq1")).unwrap();
        std::os::unix::fs::symlink("data/r/q", package.join_component("a3_rq2")).unwrap();
        let link = outer.join_component("link");
        std::os::unix::fs::symlink("../data/p", &link).unwrap();
        std::os::unix::fs::symlink("outer", package.join_component("zalias")).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("/data/\n/outer/link/\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git::<&str>(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &[],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        assert!(
            before.contains_key(&RelativeUnixPathBuf::new("zalias/link").unwrap()),
            "visible alias zalias/link of recovery-entered link must be hashed: {:?}",
            before.keys().collect::<Vec<_>>()
        );

        std::fs::remove_file(link.as_std_path()).unwrap();
        std::os::unix::fs::symlink("../data/r", &link).unwrap();
        assert_ne!(
            before,
            hashed(),
            "retargeting recovery-only link outer/link from ../data/p to ../data/r must change \
             package hashes"
        );
    }

    /// A nested pruned alias target (`zbuild -> mdata/build`) must still be
    /// recovered even when the ancestor scan entered `aalias -> mdata` and
    /// ignored `aalias/build` and `zalias/build`.
    #[cfg(unix)]
    #[test]
    fn test_nested_pruned_target_recovered_when_ancestor_scan_prunes_it() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let build = package.join_components(&["mdata", "build"]);
        build.create_dir_all().unwrap();
        let file = build.join_component("x.txt");
        file.create_with_contents("v1").unwrap();
        std::os::unix::fs::symlink("mdata", package.join_component("aalias")).unwrap();
        std::os::unix::fs::symlink("mdata", package.join_component("zalias")).unwrap();
        std::os::unix::fs::symlink("mdata/build", package.join_component("zbuild")).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("/aalias/build/\n/zalias/build/\n/mdata/build/x.txt\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git::<&str>(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &[],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        assert!(
            before.contains_key(&RelativeUnixPathBuf::new("zbuild/x.txt").unwrap()),
            "nested pruned alias zbuild/x.txt must be recovered: {:?}",
            before.keys().collect::<Vec<_>>()
        );

        file.create_with_contents("v2").unwrap();
        assert_ne!(before, hashed());
    }

    /// Rejecting an ignored symlink route (`adata/a -> sub`) during recovery
    /// must not mark `sub` visited and suppress the subsequent ordinary `sub`
    /// directory (`zalias/sub/file.txt`).
    #[cfg(unix)]
    #[test]
    fn test_rejected_symlink_route_does_not_suppress_later_visible_directory() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_component("adata");
        let sub = data.join_component("sub");
        sub.create_dir_all().unwrap();
        let file = sub.join_component("file.txt");
        file.create_with_contents("v1").unwrap();
        std::os::unix::fs::symlink("sub", data.join_component("a")).unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias")).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("/adata/a/\n/adata/sub/\n/zalias/a/\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git::<&str>(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &[],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        assert!(
            before.contains_key(&RelativeUnixPathBuf::new("zalias/sub/file.txt").unwrap()),
            "zalias/sub/file.txt must be recovered: {:?}",
            before.keys().collect::<Vec<_>>()
        );

        file.create_with_contents("v2").unwrap();
        assert_ne!(before, hashed());
    }

    /// Two links to the same directory are both pruned. When `.gitignore` hides
    /// the dropped file under the first alias, the walk must still read it
    /// through the second, or an edit to the file would leave the hashes alone.
    #[cfg(unix)]
    #[test]
    fn test_recovered_alias_tries_every_pruned_link() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let data = package.join_component("adata");
        data.create_dir_all().unwrap();
        let file = data.join_component("file.txt");
        file.create_with_contents("v1").unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias1")).unwrap();
        std::os::unix::fs::symlink("adata", package.join_component("zalias2")).unwrap();
        package
            .join_component(".gitignore")
            .create_with_contents("/zalias1/file.txt\n")
            .unwrap();

        let hashed = || {
            get_package_file_hashes_without_git(
                &turbo_root,
                &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
                &["!adata/file.txt"],
                true,
                None,
                None,
            )
            .unwrap()
        };

        let before = hashed();
        let mut keys: Vec<_> = before.keys().map(|key| key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [".gitignore", "zalias1", "zalias2", "zalias2/file.txt"],
            "the first alias is ignored, so the second reads the excluded file"
        );

        file.create_with_contents("v2").unwrap();
        assert_ne!(
            before,
            hashed(),
            "an edit to the excluded file must change the hashes"
        );
    }

    /// A directory link back to an ancestor is skipped instead of failing the
    /// walk.
    #[cfg(unix)]
    #[test]
    fn test_directory_link_cycles_are_skipped() {
        let (_tmp, turbo_root) = tmp_dir();
        let package = turbo_root.join_components(&["packages", "a"]);
        let index = package.join_components(&["src", "index.js"]);
        index.ensure_dir().unwrap();
        index.create_with_contents("export {};").unwrap();
        std::os::unix::fs::symlink("..", package.join_components(&["src", "parent"])).unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &AnchoredSystemPathBuf::from_raw("packages/a").unwrap(),
            &["!**/*.md"],
            true,
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            hashes.keys().collect::<Vec<_>>(),
            vec![&RelativeUnixPathBuf::new("src/index.js").unwrap()],
        );
    }

    // Regression test for https://github.com/vercel/turborepo/issues/10485
    //
    // Same as above but with a glob pattern that traverses parent directories.
    #[test]
    fn test_parent_dir_glob_inputs_are_hashed() {
        let (_tmp, turbo_root) = tmp_dir();

        // turbo_root/
        //   root-file
        //   packages/
        //     my-app/
        //       package.json
        let root_file = turbo_root.join_component("root-file");
        root_file
            .create_with_contents("root file contents")
            .unwrap();

        let pkg_path = AnchoredSystemPathBuf::from_raw("packages/my-app").unwrap();
        let full_pkg_path = turbo_root.resolve(&pkg_path);
        full_pkg_path.create_dir_all().unwrap();

        let pkg_json = full_pkg_path.join_component("package.json");
        pkg_json.create_with_contents("{}").unwrap();

        let hashes = get_package_file_hashes_without_git(
            &turbo_root,
            &pkg_path,
            &["../../*-file"],
            false,
            None,
            None,
        )
        .unwrap();

        assert!(
            hashes.contains_key(&RelativeUnixPathBuf::new("../../root-file").unwrap()),
            "glob input traversing parent directories should find files, got keys: {:?}",
            hashes.keys().collect::<Vec<_>>()
        );
    }
}
