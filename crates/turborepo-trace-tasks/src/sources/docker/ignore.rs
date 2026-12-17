//! `.dockerignore`: which files of the build context are sent to the builder.
//!
//! Semantics (Docker's `patternmatcher`): one pattern per line, `#` comments,
//! patterns are relative to the context root (a leading `/` or `./` is dropped,
//! paths are cleaned), `*` and `?` stay within a path segment, `**` spans
//! segments, `!` re-includes, and the **last** matching pattern wins. A pattern
//! also matches everything below a matching directory.
//!
//! [`Ignore::memberships`] turns "files under the context matching a `COPY`
//! source and not ignored" into [`Membership`]s, exactly when there are no `!`
//! exceptions and as a sound over-approximation otherwise:
//!
//! - files no pattern matches: the source glob, excluding every pattern;
//! - for each exception `!N`: files matching `N` (within the source), excluding
//!   the non-negated patterns that come after it.
//!
//! Each exception's membership repeats the exclusions that follow it, so the
//! expansion's retained bytes are charged to a budget shared by the analysis
//! ([`MAX_MEMBERSHIP_BYTES`]): past it, one membership covers the whole source,
//! which keeps more files than the build copies, never fewer.

use std::path::Path;

use crate::spec::Membership;

/// Bytes of [`Membership`]s one `.dockerignore` analysis may retain.
///
/// `N` exceptions followed by `N` exclusions ask for N² owned globs out of a
/// file of a few hundred kilobytes, and every `COPY` of the context repeats the
/// expansion. A real `.dockerignore` retains a few thousand globs at most.
/// What the vectors hold beyond their length is at most as much again.
pub const MAX_MEMBERSHIP_BYTES: usize = 4 << 20;

/// The memberships of one `COPY` source.
#[derive(Debug)]
pub struct Expansion {
    /// Files of the source the build copies (a sound over-approximation when
    /// [`truncated`](Self::truncated)).
    pub memberships: Vec<Membership>,
    /// The expansion was past [`MAX_MEMBERSHIP_BYTES`]: dropping its exclusions
    /// left the membership covering the whole source.
    pub truncated: bool,
}

/// A parsed `.dockerignore`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ignore {
    /// `(negated, pattern)` in file order.
    pub patterns: Vec<(bool, String)>,
}

/// `{p,p/**}`: `p` itself and everything below it.
fn and_below(p: &str) -> String {
    if p == "**" || p.ends_with("/**") {
        p.to_string()
    } else {
        format!("{{{p},{p}/**}}")
    }
}

/// Takes `cost` bytes from `budget`; `false`, with the budget spent, when it
/// does not fit.
fn take(budget: &mut usize, cost: usize) -> bool {
    if *budget < cost {
        *budget = 0;
        false
    } else {
        *budget -= cost;
        true
    }
}

/// Takes what a [`Membership`] holds besides its excludes: the struct, the
/// directory it clones, the pattern and the reason.
fn charge_membership(budget: &mut usize, ctx: &Path, pattern: &str, reason: &str) -> bool {
    take(
        budget,
        std::mem::size_of::<Membership>() + ctx.as_os_str().len() + pattern.len() + reason.len(),
    )
}

/// Appends each item as an owned exclude while the budget holds its copy;
/// `false` when one did not fit.
fn push_excludes<'a>(
    dst: &mut Vec<String>,
    items: impl Iterator<Item = &'a str>,
    budget: &mut usize,
) -> bool {
    for s in items {
        if !take(budget, s.len() + std::mem::size_of::<String>()) {
            return false;
        }
        dst.push(s.to_string());
    }
    true
}

/// One membership with its excludes sorted and deduplicated (a `.dockerignore`
/// pattern and a `--exclude` can name the same path).
fn finish(ctx: &Path, pattern: String, mut exclude: Vec<String>, reason: &str) -> Membership {
    exclude.sort();
    exclude.dedup();
    let mut m = Membership::new(ctx.to_path_buf(), pattern, reason);
    m.exclude = exclude;
    m
}

/// Cleans a context-relative path or pattern: drops a leading `/` and `./`, `.`
/// segments, duplicate and trailing slashes, and resolves `..` lexically (never
/// above the root).
pub fn clean(p: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

/// The literal leading segments of a glob (`apps/*/src` → `apps`).
fn static_prefix(p: &str) -> String {
    crate::glob::split_static_prefix(p).0.to_string()
}

impl Ignore {
    /// Parses `.dockerignore` text.
    pub fn parse(src: &str) -> Ignore {
        let mut patterns = Vec::new();
        for line in src.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            let (neg, p) = match t.strip_prefix('!') {
                Some(r) => (true, r.trim()),
                None => (false, t),
            };
            let c = clean(p);
            if c.is_empty() {
                continue;
            }
            patterns.push((neg, c));
        }
        Ignore { patterns }
    }

    /// Whether there are no patterns.
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Whether context-relative `path` is excluded from the context.
    pub fn excluded(&self, path: &str) -> bool {
        let path = clean(path);
        let mut ex = false;
        for (neg, p) in &self.patterns {
            if matches_or_parent(p, &path) {
                ex = !neg;
            }
        }
        ex
    }

    /// Memberships (rooted at `ctx`) for the files of source `src` (a
    /// context-relative path or glob; `None` for the whole context) that
    /// are not ignored, minus `extra` excludes (`COPY --exclude`).
    ///
    /// Charges every retained membership to `budget`; past it, the expansion
    /// falls back to one membership covering the whole source.
    pub fn memberships(
        &self,
        ctx: &Path,
        src: Option<&str>,
        extra: &[String],
        reason: &str,
        budget: &mut usize,
    ) -> Expansion {
        let s_pat = src.map_or_else(|| "**".to_string(), and_below);
        let whole_source = || Expansion {
            memberships: vec![Membership::new(ctx.to_path_buf(), s_pat.clone(), reason)],
            truncated: true,
        };
        let extra: Vec<String> = extra.iter().map(|e| and_below(&clean(e))).collect();
        if self.patterns.is_empty() {
            // Only `extra` can exceed the budget, and one dropped `--exclude`
            // covers more of the source than the build copies, never less.
            let mut exclude = Vec::new();
            let fits = push_excludes(&mut exclude, extra.iter().map(String::as_str), budget);
            return Expansion {
                memberships: vec![finish(ctx, s_pat, exclude, reason)],
                truncated: !fits,
            };
        }
        if *budget == 0 {
            return whole_source();
        }
        // Each pattern's `{p,p/**}` is built once; every membership that
        // repeats it is charged for its own copy.
        let expanded: Vec<String> = self.patterns.iter().map(|(_, p)| and_below(p)).collect();
        let exclusions: Vec<usize> = self
            .patterns
            .iter()
            .enumerate()
            .filter(|(_, (neg, _))| !neg)
            .map(|(i, _)| i)
            .collect();
        let mut out = Vec::new();
        // Files no pattern matches: the source, minus every pattern.
        let mut exclude = Vec::new();
        let mut fits = charge_membership(budget, ctx, &s_pat, reason);
        if fits {
            fits = push_excludes(&mut exclude, extra.iter().map(String::as_str), budget);
        }
        if fits {
            fits = push_excludes(&mut exclude, expanded.iter().map(String::as_str), budget);
        }
        if !fits {
            return whole_source();
        }
        out.push(finish(ctx, s_pat.clone(), exclude, reason));
        for (i, (neg, n)) in self.patterns.iter().enumerate() {
            if !neg {
                continue;
            }
            let pattern = match src {
                None => and_below(n),
                Some(s) => {
                    let (np, sp) = (static_prefix(n), static_prefix(s));
                    let under = |a: &str, b: &str| {
                        a == b || a.starts_with(&format!("{b}/")) || b.is_empty()
                    };
                    if under(&np, &sp) && !crate::glob::is_glob(s) {
                        // The exception lies within the source.
                        and_below(n)
                    } else if under(&sp, &np) || under(&np, &sp) {
                        s_pat.clone()
                    } else {
                        // Disjoint literal prefixes.
                        continue;
                    }
                }
            };
            let mut exclude = Vec::new();
            let mut fits = charge_membership(budget, ctx, &pattern, reason);
            if fits {
                fits = push_excludes(&mut exclude, extra.iter().map(String::as_str), budget);
            }
            if fits {
                fits = push_excludes(
                    &mut exclude,
                    exclusions[exclusions.partition_point(|&k| k <= i)..]
                        .iter()
                        .copied()
                        .map(|k| expanded[k].as_str()),
                    budget,
                );
            }
            if !fits {
                return whole_source();
            }
            out.push(finish(ctx, pattern, exclude, reason));
        }
        out.sort();
        out.dedup();
        Expansion {
            memberships: out,
            truncated: false,
        }
    }
}

/// Whether `pattern` matches `path` or one of its parent directories.
fn matches_or_parent(pattern: &str, path: &str) -> bool {
    if crate::glob::matches(pattern, path) {
        return true;
    }
    let mut p = path;
    while let Some(i) = p.rfind('/') {
        p = &p[..i];
        if crate::glob::matches(pattern, p) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(ms: &[Membership], path: &str) -> bool {
        ms.iter().any(|m| {
            crate::glob::matches(&m.pattern, path)
                && !m.exclude.iter().any(|e| crate::glob::matches(e, path))
        })
    }

    #[test]
    fn matching() {
        let ig = Ignore::parse(
            "# c\nnode_modules\n/dist/\n*.md\n!README.md\n**/*.test.ts\n.git\n./tmp/../cache\n",
        );
        assert!(ig.excluded("node_modules/x/index.js"));
        assert!(ig.excluded("dist/a.js"));
        assert!(ig.excluded("CHANGELOG.md"));
        assert!(!ig.excluded("README.md"));
        // `*.md` is anchored at the context root.
        assert!(!ig.excluded("docs/guide.md"));
        assert!(ig.excluded("src/a.test.ts"));
        assert!(ig.excluded("cache/x"));
        assert!(!ig.excluded("src/a.ts"));
        assert!(!ig.excluded("apps/node_modules_x"));
    }

    #[test]
    fn memberships_agree_with_matching() {
        let ctx = Path::new("/ctx");
        for src in [
            "*\n!src\n!package.json\nsrc/**/*.snap\n",
            "node_modules\n**/*.md\n!docs/keep.md\n",
            "",
            "apps/*/dist\n!apps/web/dist/keep\n",
        ] {
            let ig = Ignore::parse(src);
            let files = [
                "package.json",
                "pnpm-lock.yaml",
                "src/a.ts",
                "src/x/a.snap",
                "node_modules/m/i.js",
                "docs/a.md",
                "docs/keep.md",
                "apps/web/dist/keep",
                "apps/web/dist/other",
                "apps/web/src/i.ts",
            ];
            for source in [
                None,
                Some("src"),
                Some("apps/web"),
                Some("docs/*.md"),
                Some("package.json"),
            ] {
                let mut budget = MAX_MEMBERSHIP_BYTES;
                let ms = ig
                    .memberships(ctx, source, &[], "t", &mut budget)
                    .memberships;
                for f in files {
                    let in_source = match source {
                        None => true,
                        Some(s) => crate::glob::matches(&and_below(s), f),
                    };
                    let want = in_source && !ig.excluded(f);
                    // Sound: everything wanted is a member.
                    assert!(!want || member(&ms, f), "{src:?} {source:?} {f}: {ms:?}");
                    if !src.contains('!') {
                        // Exact without exceptions.
                        assert_eq!(member(&ms, f), want, "{src:?} {source:?} {f}");
                    }
                }
            }
        }
        // Allow-list style stays precise for the whole context.
        let ig = Ignore::parse("*\n!src\n!package.json\n");
        let mut budget = MAX_MEMBERSHIP_BYTES;
        let ms = ig.memberships(ctx, None, &[], "t", &mut budget).memberships;
        assert!(member(&ms, "src/a.ts"));
        assert!(member(&ms, "package.json"));
        assert!(!member(&ms, "README.md"));
    }

    /// What the memberships hold, as `budget` charges it.
    fn retained(ms: &[Membership]) -> usize {
        ms.iter()
            .map(|m| {
                std::mem::size_of::<Membership>()
                    + m.dir.as_os_str().len()
                    + m.pattern.len()
                    + m.reason.len()
                    + m.exclude
                        .iter()
                        .map(|e| e.len() + std::mem::size_of::<String>())
                        .sum::<usize>()
            })
            .sum()
    }

    /// An ordinary ignore file stays exact.
    #[test]
    fn ordinary_expansion_is_not_truncated() {
        let ig = Ignore::parse("node_modules\n**/dist\n!apps/web/dist/keep\n");
        let mut budget = MAX_MEMBERSHIP_BYTES;
        let e = ig.memberships(
            Path::new("/ctx"),
            None,
            &["tmp".to_string()],
            "COPY .",
            &mut budget,
        );
        assert!(!e.truncated);
        assert_eq!(e.memberships.len(), 2);
        assert!(member(&e.memberships, "apps/web/src/i.ts"));
        assert!(!member(&e.memberships, "node_modules/m/i.js"));
        assert!(budget < MAX_MEMBERSHIP_BYTES && budget > MAX_MEMBERSHIP_BYTES - 4096);
    }

    /// N exceptions followed by N exclusions used to retain N² owned globs out
    /// of a sub-megabyte file. Past the budget one membership covers the whole
    /// source: files the build does not copy are members too, never fewer.
    #[test]
    fn exceptions_and_exclusions_expand_within_budget() {
        let n = 400;
        let mut src = String::new();
        for i in 0..n {
            src.push_str(&format!("!keep{i}/**\n"));
        }
        for i in 0..n {
            src.push_str(&format!("drop{i}/**\n"));
        }
        let ig = Ignore::parse(&src);
        let mut budget = MAX_MEMBERSHIP_BYTES;
        let e = ig.memberships(Path::new("/ctx"), None, &[], "COPY .", &mut budget);
        assert!(e.truncated);
        assert_eq!(e.memberships.len(), 1);
        assert_eq!(
            retained(&e.memberships),
            std::mem::size_of::<Membership>() + 4 + 2 + 6
        );
        // Sound: what the build copies (re-included by an exception) is a member.
        for f in ["keep0/a.ts", "keep399/a.ts", "top.ts"] {
            assert!(member(&e.memberships, f), "{f}: {:?}", e.memberships);
        }
    }

    /// The budget is shared by every `COPY` of the analysis, so a Dockerfile
    /// that copies the context repeatedly cannot multiply the expansion back
    /// up.
    #[test]
    fn budget_is_shared_across_sources() {
        let ig = Ignore::parse("!src\nsrc/gen\n");
        let ctx = Path::new("/ctx");
        let mut budget = MAX_MEMBERSHIP_BYTES;
        let mut calls = 0;
        let e = loop {
            calls += 1;
            let e = ig.memberships(ctx, None, &[], "COPY .", &mut budget);
            // Sound on every call: the exception keeps `src`.
            assert!(member(&e.memberships, "src/a.ts"));
            if e.truncated {
                assert_eq!(e.memberships.len(), 1);
                break e;
            }
        };
        assert_eq!(budget, 0);
        // `MAX_MEMBERSHIP_BYTES` of a two-membership expansion, certainly more
        // calls than one analysis of this ignore used to hold.
        assert!(calls > 1000, "{calls} calls before the budget ran out");
        // Past it every later `COPY` is the cheap whole-source membership.
        let next = ig.memberships(ctx, None, &[], "COPY .", &mut budget);
        assert!(next.truncated);
        assert_eq!(retained(&next.memberships), retained(&e.memberships));
        assert_eq!(budget, 0);
    }
}
