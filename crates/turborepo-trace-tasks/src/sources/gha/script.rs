//! Shell script files run by tasks (`./scripts/build.sh`, `bash x.sh`, `sh -c
//! '…'`, `source lib.sh`), shared with the `lang-shell` language plugin.
//!
//! A script a task runs is **inlined**: its file is a task entry (so the
//! `lang-shell` trace of it, including the files it sources, counts), and its
//! commands are recognized into the task's spec with the registry, as if they
//! were written in the task (with the caller's working directory, `$0` and
//! positional arguments). Sourced files are followed the same way.
//!
//! # Script-directory anchors
//!
//! Scripts locate siblings with expressions like `"$(dirname "$0")/lib.sh"`,
//! `$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)` or `${BASH_SOURCE%/*}`, the
//! shell equivalent of `__dirname`. [`rewrite_anchors`] replaces each such
//! expression with a same-length `${_TTD…}` variable reference (so byte offsets
//! are unchanged), and the caller binds those variables to the script's
//! directory before parsing.

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
};

use turborepo_trace_core::UncertaintyKind;

use crate::{
    registry::{Recognition, RecognizeCx, Recognizer, registry},
    shell::{self, Env},
    sources::npm::worse,
    spec::{Command, EntryLang, TaskSpec, Word},
};

/// Prefix of the variables [`rewrite_anchors`] introduces.
pub const ANCHOR_PREFIX: &str = "_TTD";

/// Shells whose script argument is a shell file.
pub const SHELLS: &[&str] = &["bash", "sh", "zsh", "dash", "ksh", "ash", "mksh"];

/// Extensions of shell script files.
pub const SCRIPT_EXTS: &[&str] = &["sh", "bash", "zsh", "ksh"];

/// Shell builtins without file effects (besides their redirections, which are
/// kept).
pub const SHELL_BUILTINS: &[&str] = &[
    "local",
    "declare",
    "typeset",
    "readonly",
    "read",
    "shift",
    "getopts",
    "let",
    "mapfile",
    "readarray",
    "alias",
    "unalias",
    "hash",
    "umask",
    "ulimit",
    "caller",
    "compgen",
    "complete",
    "compopt",
    "enable",
    "help",
    "history",
    "jobs",
    "disown",
    "bind",
    "dirs",
    "fg",
    "bg",
    "times",
    "break",
    "continue",
    "return",
    "exit",
    "wait",
    "trap",
    "set",
    "unset",
    "shopt",
    "true",
    "false",
    ":",
    "printf",
    "echo",
    "export",
    "type",
    "logout",
    "suspend",
    "setopt",
    "unsetopt",
    "autoload",
    "zmodload",
    "emulate",
];

/// Names of shell functions defined in `text` (`name() {`, `function name`).
pub fn functions(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let ident = |c: &char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.');
    for line in text.lines() {
        let t = line.trim_start();
        let name: String = match t.strip_prefix("function ") {
            Some(r) => r.trim_start().chars().take_while(ident).collect(),
            None => {
                let n: String = t.chars().take_while(ident).collect();
                if !n.is_empty() && t[n.len()..].trim_start().starts_with("()") {
                    n
                } else {
                    String::new()
                }
            }
        };
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// Shell builtins ([`SHELL_BUILTINS`]): no file effects besides redirections,
/// which the registry records for every program.
pub struct ShellBuiltin;

impl Recognizer for ShellBuiltin {
    fn id(&self) -> &'static str {
        "shell-builtin"
    }
    fn programs(&self) -> &'static [&'static str] {
        SHELL_BUILTINS
    }
    fn matches(&self, cmd: &Command) -> bool {
        // Builtins the `noop` recognizer already knows (`echo`, `exit`, ...) stay its
        // own.
        cmd.program().is_some_and(|p| SHELL_BUILTINS.contains(&p))
            && !crate::recognizers::fs::Ignore.matches(cmd)
    }
    fn recognize(&self, _: &Command, _: &RecognizeCx<'_>, _: &mut TaskSpec) -> Recognition {
        Recognition::Ignored
    }
}

/// Maximum nesting of scripts running or sourcing scripts.
const MAX_DEPTH: usize = 6;

/// Whether `p` names a shell script by its extension.
pub fn is_script_path(p: &str) -> bool {
    Path::new(p)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| SCRIPT_EXTS.contains(&e))
}

/// The result of [`rewrite_anchors`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rewritten {
    /// The source with every anchor expression replaced by a same-length
    /// `${_TTD…}`.
    pub text: String,
    /// The variable names introduced (bind each to the script's directory).
    pub vars: Vec<String>,
}

impl Rewritten {
    /// `env` plus every anchor variable bound to `dir`.
    pub fn env_with(&self, env: &Env, dir: &str) -> Env {
        let mut e = env.clone();
        for v in &self.vars {
            e.insert(v.clone(), dir.to_string());
        }
        e
    }
}

/// Replaces script-directory anchor expressions with same-length variable
/// references. Linear: every candidate expression is scanned at most a bounded
/// distance.
pub fn rewrite_anchors(src: &str) -> Rewritten {
    let b = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut vars: Vec<String> = Vec::new();
    let mut i = 0;
    let mut copied = 0;
    while i < b.len() {
        if b[i] != b'$' {
            i += 1;
            continue;
        }
        let end = match b.get(i + 1) {
            Some(b'(') => matching_paren(b, i + 1, 256),
            Some(b'{') => b[i + 2..]
                .iter()
                .take(64)
                .position(|&c| c == b'}')
                .map(|p| i + 2 + p),
            _ => None,
        };
        let Some(end) = end else {
            i += 1;
            continue;
        };
        let expr = &src[i..=end];
        let len = expr.len();
        if len >= 7 && is_anchor_expr(expr) {
            let name = format!(
                "{ANCHOR_PREFIX}{}",
                "_".repeat(len - 3 - ANCHOR_PREFIX.len())
            );
            out.push_str(&src[copied..i]);
            out.push_str("${");
            out.push_str(&name);
            out.push('}');
            if !vars.contains(&name) {
                vars.push(name);
            }
            i = end + 1;
            copied = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&src[copied..]);
    Rewritten { text: out, vars }
}

/// The index of the `)` matching the `(` at `open`, scanning at most `limit`
/// bytes and respecting quotes and nesting.
fn matching_paren(b: &[u8], open: usize, limit: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut j = open;
    let stop = b.len().min(open + limit);
    while j < stop {
        let c = b[j];
        match quote {
            Some(q) => {
                if c == b'\\' && q == b'"' {
                    j += 1;
                } else if c == q {
                    quote = None;
                } else if c == b'$' && q == b'"' && b.get(j + 1) == Some(&b'(') {
                    // `"$(…)"` inside double quotes nests.
                    let inner = matching_paren(b, j + 1, stop.saturating_sub(j))?;
                    j = inner;
                    quote = Some(b'"');
                }
            }
            None => match c {
                b'\\' => j += 1,
                b'\'' | b'"' => quote = Some(c),
                b'(' => depth += 1,
                b')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(j);
                    }
                }
                b'\n' => return None,
                _ => {}
            },
        }
        j += 1;
    }
    None
}

/// Whether `expr` (`$(…)` or `${…}`) evaluates to the running script's
/// directory.
pub fn is_anchor_expr(expr: &str) -> bool {
    is_anchor_expr_d(expr, 0)
}

fn is_anchor_expr_d(expr: &str, depth: usize) -> bool {
    if depth > 3 {
        return false;
    }
    if let Some(inner) = expr.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        return matches!(
            inner,
            "BASH_SOURCE%/*" | "BASH_SOURCE[0]%/*" | "0%/*" | "0:A:h" | "0:a:h" | "0:h"
        );
    }
    let Some(inner) = expr.strip_prefix("$(").and_then(|s| s.strip_suffix(')')) else {
        return false;
    };
    let s = normalize_anchor_inner(inner, depth);
    matches!(
        s.as_str(),
        "dirname @0@" | "cd @D@ && pwd" | "cd @D@ ; pwd" | "cd @D@; pwd"
    )
}

/// Canonicalizes the inside of a `$(…)` for [`is_anchor_expr`]: script-path
/// expressions become `@0@`, nested anchors `@D@`; quotes, redirections and
/// `-P`/`--` are dropped.
fn normalize_anchor_inner(inner: &str, depth: usize) -> String {
    // Nested anchors first (`cd "$(dirname "$0")"`).
    let mut s = String::new();
    let b = inner.as_bytes();
    let mut i = 0;
    let mut copied = 0;
    while i < b.len() {
        if b[i] == b'$'
            && let Some(end) = match b.get(i + 1) {
                Some(b'(') => matching_paren(b, i + 1, 256),
                Some(b'{') => b[i + 2..]
                    .iter()
                    .take(64)
                    .position(|&c| c == b'}')
                    .map(|p| i + 2 + p),
                _ => None,
            }
        {
            let e = &inner[i..=end];
            let rep = if is_anchor_expr_d(e, depth + 1) {
                "@D@"
            } else if is_script_path_expr(e) {
                "@0@"
            } else {
                // Any other substitution: an opaque token (scanned once, not re-entered).
                "@X@"
            };
            s.push_str(&inner[copied..i]);
            s.push_str(rep);
            i = end + 1;
            copied = i;
            continue;
        }
        i += 1;
    }
    s.push_str(&inner[copied..]);
    let mut s = s.replace("$0", "@0@").replace("$BASH_SOURCE", "@0@");
    for r in [
        "&>/dev/null",
        "&> /dev/null",
        ">/dev/null",
        "> /dev/null",
        "2>&1",
        "2>/dev/null",
        "2> /dev/null",
    ] {
        s = s.replace(r, " ");
    }
    s = s.replace(['"', '\''], "");
    let words: Vec<&str> = s
        .split_whitespace()
        .filter(|w| !matches!(*w, "-P" | "-L" | "--" | "builtin" | "command"))
        .collect();
    words.join(" ")
}

/// `${0}`, `${BASH_SOURCE[0]}`, `${BASH_SOURCE}`, `$(readlink -f "$0")`,
/// `$(realpath "$0")`.
fn is_script_path_expr(e: &str) -> bool {
    if let Some(inner) = e.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        return matches!(inner, "0" | "BASH_SOURCE" | "BASH_SOURCE[0]");
    }
    if let Some(inner) = e.strip_prefix("$(").and_then(|s| s.strip_suffix(')')) {
        let n = normalize_simple(inner);
        return matches!(
            n.as_str(),
            "readlink -f @0@" | "realpath @0@" | "greadlink -f @0@" | "readlink @0@"
        );
    }
    false
}

fn normalize_simple(inner: &str) -> String {
    let s = inner
        .replace("${BASH_SOURCE[0]}", "@0@")
        .replace("${BASH_SOURCE}", "@0@")
        .replace("${0}", "@0@")
        .replace("$BASH_SOURCE", "@0@")
        .replace("$0", "@0@")
        .replace(['"', '\''], "");
    s.split_whitespace()
        .filter(|w| *w != "--")
        .collect::<Vec<_>>()
        .join(" ")
}

/// Converts possibly invalid UTF-8 to a `String` of the same byte length (each
/// invalid byte becomes `?`), so byte offsets stay valid. Whitespace other than
/// space, tab, CR and LF is blanked too ([`blank_odd_whitespace`]).
pub fn lossy_same_len(src: &[u8]) -> String {
    let mut s = String::with_capacity(src.len());
    for chunk in src.utf8_chunks() {
        s.push_str(chunk.valid());
        for _ in chunk.invalid() {
            s.push('?');
        }
    }
    blank_odd_whitespace(&s).into_owned()
}

/// The variable name of a word that is exactly `$NAME` or `${NAME}`.
fn simple_var_ref(s: &str) -> Option<&str> {
    let name = s
        .strip_prefix("${")
        .and_then(|s| s.strip_suffix('}'))
        .or_else(|| s.strip_prefix('$'))?;
    (!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .then_some(name)
}

/// Byte offset of the `}` matching the `${` whose body starts at `start`.
/// Nested braces, quotes and backslash escapes are honored.
fn matching_brace(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'\'' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'\'' {
                    i += 1;
                }
            }
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

const MAX_TEMPLATE_DEPTH: usize = 32;
const MAX_TEMPLATE_RECOVERY_VISITS: usize = 4096;
const MAX_TEMPLATE_RECOVERY_BYTES: usize = 1024 * 1024;

#[derive(Default)]
struct RecoveryWork {
    cache: std::collections::BTreeMap<usize, Option<String>>,
    visits_left: usize,
    bytes_left: usize,
    depth: usize,
}

impl RecoveryWork {
    fn new() -> RecoveryWork {
        RecoveryWork {
            visits_left: MAX_TEMPLATE_RECOVERY_VISITS,
            bytes_left: MAX_TEMPLATE_RECOVERY_BYTES,
            ..Default::default()
        }
    }
}

struct RecoveryVars<'a> {
    unknown: &'a std::collections::BTreeSet<String>,
    unset: &'a std::collections::BTreeSet<String>,
}

/// Expands known `$VAR` / `${VAR}` references in an outer inline word before
/// the child shell parses the resulting command text. Values stay literal
/// source, so operators inside a command variable become syntax only in the
/// fresh child parse. `escaped` holds byte offsets in `s` of `$` characters
/// the outer shell escaped (`\$`), which stay for the child shell. When
/// `child_env` is given, an unset outer name that only the child environment
/// defines expands to nothing, as it would in the outer shell. `templates`
/// holds source templates for dynamically assigned variables whose exact
/// value was rejected by the expansion budget.
fn outer_expand_source(
    s: &str,
    env: &Env,
    unknown: &std::collections::BTreeSet<String>,
    unset: &std::collections::BTreeSet<String>,
    escaped: &[usize],
    child_env: Option<&Env>,
    templates: Option<&std::collections::BTreeMap<String, Word>>,
) -> String {
    let mut work = RecoveryWork::new();
    let vars = RecoveryVars { unknown, unset };
    outer_expand_source_at(s, env, &vars, escaped, child_env, templates, &mut work)
}

fn outer_expand_source_at(
    s: &str,
    env: &Env,
    vars: &RecoveryVars<'_>,
    escaped: &[usize],
    child_env: Option<&Env>,
    templates: Option<&std::collections::BTreeMap<String, Word>>,
    work: &mut RecoveryWork,
) -> String {
    const CAP: usize = 512 * 1024;
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let mut escaped_idx = 0usize;
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut escaped_prev = false;
    while i < bytes.len() {
        let prev_escaped = std::mem::take(&mut escaped_prev);
        while escaped_idx < escaped.len() && escaped[escaped_idx] < i {
            escaped_idx += 1;
        }
        if bytes[i] == b'$' {
            if escaped.get(escaped_idx) == Some(&i) {
                escaped_idx += 1;
                out.push('$');
                i += 1;
                continue;
            }
            let mut default_value: Option<(&str, bool)> = None;
            let (name, end) = if bytes.get(i + 1) == Some(&b'{') {
                let start = i + 2;
                let mut j = start;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'}') && j > start {
                    (&s[start..j], j + 1)
                } else if j > start
                    && bytes.get(j) == Some(&b':')
                    && bytes.get(j + 1) == Some(&b'-')
                {
                    let dstart = j + 2;
                    match matching_brace(bytes, dstart) {
                        Some(close) => {
                            default_value = Some((&s[dstart..close], true));
                            (&s[start..j], close + 1)
                        }
                        None => {
                            out.push_str(&s[i..]);
                            return out;
                        }
                    }
                } else if j > start && bytes.get(j) == Some(&b'-') {
                    let dstart = j + 1;
                    match matching_brace(bytes, dstart) {
                        Some(close) => {
                            default_value = Some((&s[dstart..close], false));
                            (&s[start..j], close + 1)
                        }
                        None => {
                            out.push_str(&s[i..]);
                            return out;
                        }
                    }
                } else {
                    ("", i)
                }
            } else {
                let start = i + 1;
                let mut j = start;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                if j > start {
                    (&s[start..j], j)
                } else {
                    ("", i)
                }
            };
            if !name.is_empty() {
                let template = if vars.unknown.contains(name) && work.depth < MAX_TEMPLATE_DEPTH {
                    templates.and_then(|all| all.get(name))
                } else {
                    None
                };
                if template.is_none()
                    && vars.unknown.contains(name)
                    && child_env.is_some_and(|child| child.contains_key(name))
                {
                    // An unknown outer value must stay unresolved even when a
                    // child-only binding defines the same name.
                    if in_single_quote {
                        out.push_str("'$__TURBO_TRACE_UNKNOWN'");
                    } else {
                        out.push_str(&format!("${{__TURBO_TRACE_UNKNOWN_{name}}}"));
                    }
                    i = end;
                    continue;
                }
                let recovered_template = template.and_then(|template| {
                    let key = template as *const Word as usize;
                    if let Some(cached) = work.cache.get(&key) {
                        return cached.clone();
                    }
                    if work.visits_left == 0 || work.bytes_left == 0 {
                        work.cache.insert(key, None);
                        return None;
                    }
                    work.visits_left -= 1;
                    let text = blank_odd_whitespace(&template.text);
                    let template_env = template.assignment_env.as_deref().unwrap_or(env);
                    let template_unknown = template
                        .assignment_unknown
                        .as_deref()
                        .unwrap_or(vars.unknown);
                    let template_unset = template.assignment_unset.as_deref().unwrap_or(vars.unset);
                    let template_vars = RecoveryVars {
                        unknown: template_unknown,
                        unset: template_unset,
                    };
                    work.depth += 1;
                    let recovered = outer_expand_source_at(
                        &text,
                        template_env,
                        &template_vars,
                        &template.escaped_dollars,
                        child_env,
                        template.assignment_templates.as_deref(),
                        work,
                    );
                    work.depth -= 1;
                    if recovered.len() > work.bytes_left {
                        work.bytes_left = 0;
                        work.cache.insert(key, None);
                        None
                    } else {
                        work.bytes_left -= recovered.len();
                        work.cache.insert(key, Some(recovered.clone()));
                        Some(recovered)
                    }
                });
                let expanded_default = if recovered_template.is_none()
                    && !vars.unknown.contains(name)
                    && env.get(name).is_none()
                    && vars.unset.contains(name)
                    && let Some((default, _)) = default_value
                    && work.depth < MAX_TEMPLATE_DEPTH
                {
                    work.depth += 1;
                    let expanded =
                        outer_expand_source_at(default, env, vars, &[], child_env, templates, work);
                    work.depth -= 1;
                    Some(expanded)
                } else {
                    None
                };
                let value = if recovered_template.is_some() {
                    recovered_template.as_deref()
                } else if vars.unknown.contains(name) {
                    // A dynamic assignment may hold anything, including the
                    // empty string or a value the default would change.
                    None
                } else if let Some(expanded) = expanded_default.as_deref() {
                    Some(expanded)
                } else {
                    match (env.get(name), default_value) {
                        (Some(v), Some((d, true))) if v.is_empty() => Some(d),
                        (Some(v), _) => Some(v.as_str()),
                        // An absent ambient name is unknown; an explicitly unset
                        // name without a resolvable default expands to nothing.
                        (None, _) if vars.unset.contains(name) => Some(""),
                        (None, _) => None,
                    }
                };
                if let Some(value) = value
                    && out.len().saturating_add(value.len()) <= CAP
                {
                    if in_single_quote && has_unresolved_recovery(value) {
                        // Unresolved substitutions inside child single quotes
                        // would otherwise become static literal paths.
                        out.push_str("'$__TURBO_TRACE_UNKNOWN'");
                    } else {
                        out.push_str(value);
                    }
                    i = end;
                    continue;
                }
                if in_single_quote {
                    out.push_str("'$__TURBO_TRACE_UNKNOWN'");
                    i = end;
                    continue;
                }
                if let Some(template) = template {
                    // The expanded template did not fit in the source cap; keep
                    // its unexpanded text so literal suffixes such as output
                    // redirects still reach the child parser.
                    let raw = blank_odd_whitespace(&template.text);
                    if out.len().saturating_add(raw.len()) <= CAP {
                        out.push_str(&raw);
                        i = end;
                        continue;
                    }
                }
                if default_value.is_none()
                    && !vars.unknown.contains(name)
                    && let Some(child) = child_env
                    && !env.contains_key(name)
                    && child.contains_key(name)
                {
                    i = end;
                    continue;
                }
            }
        }
        let Some(c) = s[i..].chars().next() else {
            break;
        };
        if !prev_escaped {
            if in_single_quote {
                if c == '\'' {
                    in_single_quote = false;
                }
            } else if in_double_quote {
                if c == '\\' {
                    escaped_prev = true;
                } else if c == '"' {
                    in_double_quote = false;
                }
            } else {
                match c {
                    '\\' => escaped_prev = true,
                    '\'' => in_single_quote = true,
                    '"' => in_double_quote = true,
                    _ => {}
                }
            }
        }
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// Whether recovered text still contains an unresolved shell expansion.
fn has_unresolved_recovery(s: &str) -> bool {
    let b = s.as_bytes();
    s.contains('`')
        || b.iter().enumerate().any(|(i, &c)| {
            c == b'$'
                && b.get(i + 1).is_some_and(|n| {
                    matches!(n, b'(' | b'{')
                        || n.is_ascii_alphabetic()
                        || n.is_ascii_digit()
                        || matches!(n, b'_' | b'@' | b'*' | b'#' | b'?' | b'$' | b'!' | b'-')
                })
        })
}

/// Source of a dynamic inline command word, recovered for reparsing: known
/// outer references expanded and `$` references left for the child shell.
pub(crate) fn recover_word_source_unknown(
    w: &Word,
    outer_env: &Env,
    unknown: &std::collections::BTreeSet<String>,
    unset: &std::collections::BTreeSet<String>,
    child_env: Option<&Env>,
    templates: &std::collections::BTreeMap<String, Word>,
) -> String {
    let text = blank_odd_whitespace(&w.text);
    let outer_env = w.assignment_env.as_deref().unwrap_or(outer_env);
    let unset = w.assignment_unset.as_deref().unwrap_or(unset);
    let templates = w.assignment_templates.as_deref().unwrap_or(templates);
    outer_expand_source(
        &text,
        outer_env,
        unknown,
        unset,
        &w.escaped_dollars,
        child_env,
        Some(templates),
    )
}

/// Replaces whitespace characters other than space, tab, CR and LF (vertical
/// tab, form feed, NBSP, U+2028, ...) with spaces of the same UTF-8 length. The
/// task shell parser treats them as word ends without skipping them, which
/// never terminates; task sources apply this to their command lines.
pub fn blank_odd_whitespace(s: &str) -> std::borrow::Cow<'_, str> {
    let odd = |c: char| c.is_whitespace() && !matches!(c, ' ' | '\t' | '\r' | '\n');
    if !s.chars().any(odd) {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if odd(c) {
            for _ in 0..c.len_utf8() {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Applies [`blank_odd_whitespace`] to every command line of `tasks`.
pub fn sanitize_lines(tasks: &mut [crate::sources::DiscoveredTask]) {
    for t in tasks {
        for l in &mut t.lines {
            if let std::borrow::Cow::Owned(o) = blank_odd_whitespace(l) {
                *l = o;
            }
        }
    }
}

/// The command name and arguments of a shell invocation: `bash [opts] file
/// args…` → `Script(file, args)`, `bash -c 'cmds'` → `Inline(cmds)`, `bash`
/// alone → `Stdin`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellInvocation<'a> {
    /// A script file and its arguments.
    Script(&'a Word, &'a [Word]),
    /// `-c` command string.
    Inline(&'a Word),
    /// Commands from standard input.
    Stdin,
}

/// Parses the arguments of `bash`/`sh`/... (`argv[0]` is the shell).
pub fn shell_invocation(cmd: &Command) -> ShellInvocation<'_> {
    let a = cmd.arg_words();
    let mut i = 0;
    while i < a.len() {
        let t = a[i].text.as_str();
        if t == "-c" {
            return match a.get(i + 1) {
                Some(w) => ShellInvocation::Inline(w),
                None => ShellInvocation::Stdin,
            };
        }
        if t == "--" {
            i += 1;
            break;
        }
        if t == "-o" || t == "+o" || t == "-O" || t == "+O" || t == "--rcfile" || t == "--init-file"
        {
            i += 2;
            continue;
        }
        if t.starts_with('-') || t.starts_with('+') {
            // `-euxo pipefail`: a combined flag ending in `o` takes a value.
            if t.len() > 2 && t.starts_with('-') && !t.starts_with("--") && t.ends_with('o') {
                i += 2;
            } else if t.len() > 1 && t.starts_with('-') && !t.starts_with("--") && t.contains('c') {
                return match a.get(i + 1) {
                    Some(w) => ShellInvocation::Inline(w),
                    None => ShellInvocation::Stdin,
                };
            } else {
                i += 1;
            }
            continue;
        }
        break;
    }
    match a.get(i) {
        Some(w) => ShellInvocation::Script(w, &a[i + 1..]),
        None => ShellInvocation::Stdin,
    }
}

thread_local! {
    /// Scripts being inlined on this thread (cycle and depth guard).
    static STACK: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    /// Shell functions defined by the scripts being inlined (and the files they sourced).
    static FUNCS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// `bash x.sh`, `sh -c '…'`, `./scripts/x.sh`, `source x.sh` / `. x.sh` in task
/// commands: the script is an entry and its commands are inlined.
pub struct ShellScript;

impl Recognizer for ShellScript {
    fn id(&self) -> &'static str {
        "shell-script"
    }
    fn programs(&self) -> &'static [&'static str] {
        &[
            "bash", "sh", "zsh", "dash", "ksh", "ash", "mksh", "source", ".",
        ]
    }
    fn matches(&self, cmd: &Command) -> bool {
        let Some(p) = cmd.program() else {
            return false;
        };
        if p == "." || p == "source" {
            return true;
        }
        if p.contains('/') {
            return is_script_path(p);
        }
        cmd.program_name().is_some_and(|n| SHELLS.contains(&n))
    }
    fn recognize(&self, cmd: &Command, cx: &RecognizeCx<'_>, out: &mut TaskSpec) -> Recognition {
        let prog = cmd.program().unwrap_or("").to_string();
        if prog == "." || prog == "source" {
            let Some(w) = cmd.argv.get(1) else {
                return Recognition::Ignored;
            };
            if w.dynamic {
                out.uncertain(
                    UncertaintyKind::ComputedSpecifier,
                    format!("`{prog}` of a computed path `{}`", w.text),
                );
                return Recognition::Partial;
            }
            let p = cmd.path(&w.text);
            return inline_script(&p, &w.text, cmd.argv.get(2..).unwrap_or(&[]), cmd, cx, out);
        }
        if prog.contains('/') {
            if cmd.argv.first().is_some_and(|w| w.dynamic || w.glob) {
                out.uncertain(
                    UncertaintyKind::ComputedSpecifier,
                    format!("runs a computed script `{prog}`"),
                );
                return Recognition::Partial;
            }
            let p = cmd.path(&prog);
            return inline_script(&p, &prog, cmd.arg_words(), cmd, cx, out);
        }
        let shell_name = cmd.program_name().unwrap_or("sh").to_string();
        out.tool("system", shell_name.as_str());
        match shell_invocation(cmd) {
            ShellInvocation::Script(w, args) => {
                if w.dynamic {
                    out.uncertain(
                        UncertaintyKind::ComputedSpecifier,
                        format!("`{shell_name}` runs a computed script `{}`", w.text),
                    );
                    return Recognition::Partial;
                }
                let p = cmd.path(&w.text);
                inline_script(&p, &w.text, args, cmd, cx, out)
            }
            ShellInvocation::Inline(w) => {
                if STACK.with(|s| s.borrow().len()) >= MAX_DEPTH {
                    out.uncertain(
                        UncertaintyKind::UnknownCommand,
                        format!("`{shell_name} -c` nested too deeply"),
                    );
                    return Recognition::Partial;
                }
                let outer_env = w
                    .assignment_env
                    .as_deref()
                    .unwrap_or_else(|| cmd.shell_env.as_deref().unwrap_or(cx.env));
                let known = if w.dynamic {
                    simple_var_ref(&w.text).and_then(|name| outer_env.get(name))
                } else {
                    None
                };
                let template_known = w.dynamic
                    && simple_var_ref(&w.text).is_some_and(|name| {
                        cmd.shell_recovery.templates.contains_key(name)
                            || w.assignment_templates
                                .as_ref()
                                .is_some_and(|templates| templates.contains_key(name))
                    });
                if w.dynamic && known.is_none() && !template_known {
                    out.uncertain(
                        UncertaintyKind::ShellUnsupported,
                        format!("`{shell_name} -c` with a computed command"),
                    );
                }
                let mut child_env = cx.env.clone();
                if let Some(exports) = &cmd.shell_exports {
                    for (k, v) in exports {
                        match v {
                            Some(value) => {
                                child_env.insert(k.clone(), value.clone());
                            }
                            None => {
                                child_env.remove(k);
                            }
                        }
                    }
                }
                for (k, w) in &cmd.assigns {
                    if w.is_static() {
                        let value = cx.env.get(k).cloned().unwrap_or_else(|| w.text.clone());
                        child_env.insert(k.clone(), value);
                    } else {
                        child_env.remove(k);
                    }
                }
                let outer_interpolation = w.dynamic && known.is_none();
                let source = match known {
                    Some(value) => std::borrow::Cow::Borrowed(value.as_str()),
                    None if outer_interpolation => {
                        std::borrow::Cow::Owned(recover_word_source_unknown(
                            w,
                            outer_env,
                            w.assignment_unknown
                                .as_deref()
                                .unwrap_or(&cmd.shell_recovery.unknown),
                            w.assignment_unset
                                .as_deref()
                                .unwrap_or(&cmd.shell_recovery.unset),
                            Some(&child_env),
                            &cmd.shell_recovery.templates,
                        ))
                    }
                    None => blank_odd_whitespace(&w.text),
                };
                // The child shell expands what recovery leaves for it: escaped
                // references and references introduced by an outer variable's
                // value, alongside the command-prefix environment. Unset outer
                // names that only the child environment defines were already
                // removed by recovery, as the outer shell would have done.
                let parsed = shell::parse(&source, &cmd.cwd, &child_env);
                if parsed.expansion_budget_exhausted {
                    out.membership(
                        cx.repo_root.to_path_buf(),
                        "**",
                        "shell expansion budget exhausted",
                    );
                }
                out.uncertainties
                    .extend(parsed.uncertainties.iter().cloned());
                STACK.with(|s| s.borrow_mut().push(PathBuf::from("<-c>")));
                let mut r = if parsed.uncertainties.is_empty() {
                    Recognition::Full
                } else {
                    Recognition::Partial
                };
                let child_cx = RecognizeCx {
                    env: &child_env,
                    ..*cx
                };
                for c in &parsed.commands {
                    r = worse(r, registry().recognize(c, &child_cx, out).recognition);
                }
                STACK.with(|s| {
                    s.borrow_mut().pop();
                });
                r
            }
            ShellInvocation::Stdin => {
                if cmd
                    .redirects
                    .iter()
                    .any(|r| r.is_input() && !r.target.dynamic)
                {
                    // `bash < script.sh`: the redirect is an input; its commands are unknown.
                    out.uncertain(
                        UncertaintyKind::UnknownCommand,
                        format!("`{shell_name}` reading a script from a redirect"),
                    );
                    return Recognition::Partial;
                }
                Recognition::Ignored
            }
        }
    }
}

/// Inlines the script at `path` (as written: `shown`) run with `args` by `cmd`.
fn inline_script(
    path: &Path,
    shown: &str,
    args: &[Word],
    cmd: &Command,
    cx: &RecognizeCx<'_>,
    out: &mut TaskSpec,
) -> Recognition {
    out.entry(path.to_path_buf(), EntryLang::Auto);
    // The script (and every file it sources) defines the task ([`crate::runs`]).
    out.defines(path.to_path_buf());
    let (depth, cycle) = STACK.with(|s| {
        let s = s.borrow();
        (s.len(), s.iter().any(|p| p == path))
    });
    if cycle {
        return Recognition::Full;
    }
    if depth >= MAX_DEPTH {
        out.uncertain(
            UncertaintyKind::UnknownCommand,
            format!("script `{shown}` nested too deeply"),
        );
        return Recognition::Partial;
    }
    let Ok(src) = cx.read_to_string(path) else {
        // Missing (perhaps generated by an earlier task) or unreadable: contents
        // unknown.
        out.uncertain(
            UncertaintyKind::UnknownCommand,
            format!("script `{shown}` not readable"),
        );
        return Recognition::Partial;
    };
    if let Some(interp) = shebang_interpreter(&src)
        && !SHELLS.contains(&interp.as_str())
    {
        // `./scripts/gen.sh` with a `#!/usr/bin/env node` shebang.
        return match interp.as_str() {
            "node" | "tsx" | "ts-node" | "bun" => {
                out.entries.retain(|e| e.path != path);
                out.entry(path.to_path_buf(), EntryLang::Js);
                Recognition::Full
            }
            "python" | "python3" => {
                out.entries.retain(|e| e.path != path);
                out.entry(path.to_path_buf(), EntryLang::Python);
                Recognition::Full
            }
            other => {
                out.uncertain(
                    UncertaintyKind::UnknownCommand,
                    format!("script `{shown}` run by `{other}`"),
                );
                Recognition::Partial
            }
        };
    }
    let rw = rewrite_anchors(&blank_odd_whitespace(&src));
    let dir = path
        .parent()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut env = rw.env_with(cx.env, &dir);
    env.insert("0".into(), shown.to_string());
    env.insert("BASH_SOURCE".into(), path.to_string_lossy().into_owned());
    for (i, a) in args.iter().enumerate().take(9) {
        if a.is_static() {
            env.insert((i + 1).to_string(), a.text.clone());
        }
    }
    let parsed = shell::parse(&rw.text, &cmd.cwd, &env);
    if parsed.expansion_budget_exhausted {
        out.membership(
            cx.repo_root.to_path_buf(),
            "**",
            "shell expansion budget exhausted",
        );
    }
    if !parsed.uncertainties.is_empty() {
        // Command substitutions and `eval` may start tests ([`crate::runs`]).
        crate::runs::scan_unsupported_shell(&rw.text, cx.repo_root, out);
    }
    let mut r = Recognition::Full;
    for u in &parsed.uncertainties {
        if u.detail.contains("of a shell file") {
            continue; // `source` is followed below.
        }
        out.uncertainties.push(u.clone());
        r = Recognition::Partial;
    }
    STACK.with(|s| s.borrow_mut().push(path.to_path_buf()));
    FUNCS.with(|f| f.borrow_mut().extend(functions(&rw.text)));
    let cx2 = RecognizeCx { env: &env, ..*cx };
    for c in &parsed.commands {
        let prog = c.program().unwrap_or("");
        let is_func = FUNCS.with(|f| f.borrow().iter().any(|n| n == prog));
        if SHELL_BUILTINS.contains(&prog) || is_func {
            // A builtin or a function defined by the scripts (its body's commands are
            // recognized where it is defined): only its redirections matter.
            for rd in &c.redirects {
                if rd.is_null() || rd.target.dynamic {
                    continue;
                }
                let p = c.path(&rd.target.text);
                if rd.is_input() {
                    out.input(p);
                } else if rd.op != "<<<" {
                    out.write(p, cx.repo_root);
                }
            }
            continue;
        }
        r = worse(r, registry().recognize(c, &cx2, out).recognition);
    }
    let outermost = STACK.with(|s| {
        let mut s = s.borrow_mut();
        s.pop();
        s.is_empty()
    });
    if outermost {
        FUNCS.with(|f| f.borrow_mut().clear());
    }
    r
}

/// The interpreter named by a `#!` line (`#!/usr/bin/env -S node --x` → `node`,
/// `#!/bin/bash -e` → `bash`), without a version suffix (`python3.12` →
/// `python3`).
pub fn shebang_interpreter(src: &str) -> Option<String> {
    let line = src.strip_prefix("#!")?.lines().next()?.trim();
    let mut words = line.split_whitespace();
    let first = words.next()?;
    let mut prog = first.rsplit('/').next().unwrap_or(first);
    if prog == "env" {
        prog = words.find(|w| !w.starts_with('-') && !w.contains('='))?;
        prog = prog.rsplit('/').next().unwrap_or(prog);
    }
    let base = prog.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    let name = match base {
        "python" if prog.starts_with("python3") => "python3",
        b => b,
    };
    Some(name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Budget;

    #[test]
    fn anchors_keep_length() {
        for src in [
            r#"source "$(dirname "$0")/lib.sh""#,
            r#"DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"; . "$DIR/x.sh""#,
            r#"DIR="$( cd -- "$( dirname -- "${BASH_SOURCE[0]}" )" &> /dev/null && pwd )""#,
            ". ${BASH_SOURCE%/*}/a.sh",
            "source ${0:A:h}/b.zsh",
            r#"x=$(dirname "$(readlink -f "$0")")"#,
        ] {
            let r = rewrite_anchors(src);
            assert_eq!(r.text.len(), src.len(), "{src}");
            assert!(!r.vars.is_empty(), "{src} -> {}", r.text);
        }
        let r = rewrite_anchors(r#"x=$(dirname "$FOO")"#);
        assert!(r.vars.is_empty());
        let r = rewrite_anchors("echo $(pwd)");
        assert!(r.vars.is_empty());
    }

    #[test]
    fn anchors_never_panic() {
        let seeds = [
            "$(",
            "${",
            "$((",
            "$(\"",
            "$(dirname \"$0",
            "${BASH_SOURCE%/*",
            "é$(é)",
            "$($($(",
        ];
        for s in seeds {
            for n in 0..s.len() {
                if s.is_char_boundary(n) {
                    rewrite_anchors(&s[..n]);
                }
            }
        }
        let mut x: u64 = 0x9e3779b97f4a7c15;
        for _ in 0..2000 {
            let mut v = Vec::new();
            for _ in 0..40 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let a = b"$(){}\"' \\dirname0BASH_SOURCE%/*cdpwd&\n";
                v.push(a[(x % a.len() as u64) as usize]);
            }
            let s = lossy_same_len(&v);
            let r = rewrite_anchors(&s);
            assert_eq!(r.text.len(), s.len());
        }
    }

    #[test]
    fn builtins_and_functions() {
        let root = std::path::Path::new("/repo");
        let env = std::collections::BTreeMap::new();
        let cx = RecognizeCx {
            repo_root: root,
            package_root: root,
            env: &env,
            task_name: None,
            scripts: &[],
            depth: 0,
            budget: &Budget::default(),
        };
        let parsed = crate::shell::parse("local x=1; read -r y < in.txt; shift", root, &env);
        let mut out = TaskSpec::default();
        for c in &parsed.commands {
            let r = crate::registry::registry().recognize(c, &cx, &mut out);
            assert_eq!(r.recognizer, Some("shell-builtin"), "{}", c.text);
            assert_eq!(r.recognition, Recognition::Ignored);
        }
        assert_eq!(out.inputs, [root.join("in.txt")]);
        assert!(out.uncertainties.is_empty() && out.memberships.is_empty());
        let f =
            functions("emit() {\n  echo hi\n}\nfunction log_it {\n:\n}\nx () { :; }\necho a() b");
        assert_eq!(f, ["emit", "log_it", "x"]);
    }

    #[test]
    fn shebangs() {
        assert_eq!(
            shebang_interpreter("#!/usr/bin/env node\n").as_deref(),
            Some("node")
        );
        assert_eq!(
            shebang_interpreter("#!/bin/bash -e\n").as_deref(),
            Some("bash")
        );
        assert_eq!(
            shebang_interpreter("#!/usr/bin/env -S python3.12 -u\n").as_deref(),
            Some("python3")
        );
        assert_eq!(shebang_interpreter("echo"), None);
    }

    #[test]
    fn inline_shell_environment_scope() {
        let root = Path::new("/repo");
        let env = std::collections::BTreeMap::new();
        let cx = RecognizeCx {
            repo_root: root,
            package_root: root,
            env: &env,
            task_name: None,
            scripts: &[],
            depth: 0,
            budget: &Budget::default(),
        };
        let run = |script: &str| {
            let parsed = shell::parse(script, root, &env);
            let mut out = TaskSpec::default();
            for c in &parsed.commands {
                registry().recognize(c, &cx, &mut out);
            }
            out
        };

        let out = run(r#"OUT=dist sh -c 'node gen.js > "$OUT/out.js"' _ "$@""#);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        let out = run(r#"export OUT=old; OUT=new sh -c 'node gen.js > "$OUT/out.js"' _ "$@""#);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("new/out.js")),
            "{:?}",
            out.outputs
        );
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("old/out.js")),
            "{:?}",
            out.outputs
        );

        let mut inherited = std::collections::BTreeMap::new();
        inherited.insert("OUT".to_string(), "dist".to_string());
        let inherited_cx = RecognizeCx {
            env: &inherited,
            ..cx
        };
        let parsed = shell::parse(
            r#"OUT=$(mktemp -d); sh -c "node gen.js > $OUT/out.js""#,
            root,
            &inherited,
        );
        let mut out = TaskSpec::default();
        for c in &parsed.commands {
            registry().recognize(c, &inherited_cx, &mut out);
        }
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        let out = run(r#"OUT=dist sh -c "node gen.js > $OUT/out.js""#);
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        let out = run(r#"OUT=$(printf generated); sh -c "node gen.js > ${OUT:-dist}/out.js""#);
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        // A name never assigned in the script is not proven unset at runtime;
        // recovery must not record the default path as definite.
        let out = run(r#"sh -c "node gen.js > ${OUT:-dist}/out.js""#);
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let out = run(r#"concurrently "node gen.js > ${OUT:-dist}/out.js""#);
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        let out = run(r#"OUT=$(printf generated); OUT=child sh -c "node gen.js > dist/$OUT.js""#);
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/.js") || o.path == root.join("dist/child.js")),
            "{:?}",
            out.outputs
        );

        let out =
            run(r#"OUT=$(printf generated); concurrently "node gen.js > ${OUT:-dist}/out.js""#);
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        let out = run(r#"export OUT=old; sh -c 'node gen.js > "$OUT/out.js"'"#);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("old/out.js")),
            "{:?}",
            out.outputs
        );

        let out =
            run(r#"export OUT=old; unset OUT; OUT=dist; sh -c 'node gen.js > "$OUT/out.js"'"#);
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js") || o.path == root.join("old/out.js")),
            "{:?}",
            out.outputs
        );

        // Unrelated snapshot pressure must not erase a referenced command
        // value that carries the output redirect.
        let huge = "x".repeat(40_960);
        let inline = format!(
            "node gen.js --pad={} < ../fixtures/data.json > dist/out.js",
            "x".repeat(4_200)
        );
        let mut script = format!("A={huge}; CMD='{inline}'; ");
        for i in 0..110 {
            script.push_str(&format!("I={i}; echo $MISSING; "));
        }
        script.push_str("bash -c \"$CMD\"");
        let out = run(&script);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        // Repeated ignored commands must not exhaust snapshots for an
        // unchanged large command value.
        let huge_cmd = format!(
            "node gen.js --pad={} < ../fixtures/data.json > dist/out.js",
            "x".repeat(70_000)
        );
        let mut script = format!("CMD='{huge_cmd}'; ");
        for _ in 0..80 {
            script.push_str("echo \"$CMD\"; ");
        }
        script.push_str("bash -c \"$CMD\"");
        let out = run(&script);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        // An explicitly unset variable is proven unset, so its default applies.
        let out = run(r#"unset OUT; sh -c "node gen.js > ${OUT:-dist}/out.js""#);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let out = run(r#"unset OUT; node gen.js > ${OUT:-dist}/out.js"#);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        // A nested known variable in a proven-unset default is expanded, not
        // copied as a literal filename.
        let out = run("F=../fixtures/data.json; unset OUT; cat < ${OUT:-$F} > dist/out.js");
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        assert!(
            out.inputs.iter().any(|p| p.ends_with("fixtures/data.json")),
            "{:?}",
            out.inputs
        );
        let out = run("unset OUT; cat < ${OUT:-$UNKNOWN} > dist/out.js");
        assert!(
            !out.inputs
                .iter()
                .any(|p| p.to_string_lossy().contains("$UNKNOWN")),
            "{:?}",
            out.inputs
        );
        let out = run("unset F; D=src/input.txt; cat ${F:-$D} > dist/out.js");
        assert!(
            out.inputs.iter().any(|p| p.ends_with("src/input.txt")),
            "{:?}",
            out.inputs
        );
        let out = run(r#"unset F; sh -c "cat ${F:-'../fixtures/data file.json'} > dist/out.js""#);
        assert!(
            out.inputs
                .iter()
                .any(|p| p.ends_with("fixtures/data file.json")),
            "{:?}",
            out.inputs
        );

        // Double quotes and backslash escapes in child text must not make an
        // apostrophe look like a single-quoted placeholder.
        let out = run(r#"X=$(mktemp -d); sh -c "echo \"don't\" > $X/out.js""#);
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path.to_string_lossy().contains("__TURBO_TRACE_UNKNOWN")),
            "{:?}",
            out.outputs
        );
        let out = run(r#"X=$(mktemp -d); sh -c "echo don\'t > $X/out.js""#);
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path.to_string_lossy().contains("__TURBO_TRACE_UNKNOWN")),
            "{:?}",
            out.outputs
        );

        // An overflowing command array keeps its literal output option.
        let out = run(
            "cmd=(esbuild src/index.ts --outfile=dist/out.js); cmd+=(-a); cmd+=(-b); cmd+=(-c); \
             cmd+=(-d); \"${cmd[@]}\"",
        );
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        // An unresolved substitution spliced into child single quotes stays
        // dynamic instead of becoming a static literal filename.
        let out = run(r#"OUT=$(mktemp); bash -c "node gen.js > '$OUT'""#);
        assert!(
            !out.outputs.iter().any(|o| o.path == root.join("$(mktemp)")),
            "{:?}",
            out.outputs
        );

        // The array-copy budget expiring before the build array is expanded
        // still retains its literal output option.
        let pad = "x".repeat(4096);
        let mut noise = format!("PAD={pad}; noise=(echo \"$PAD\"); ");
        for _ in 0..256 {
            noise.push_str("\"${noise[@]}\"; ");
        }
        noise.push_str(
            "build=(esbuild src/index.js --outfile=dist/out.js \"--define:PAD=$PAD\"); \
             \"${build[@]}\"",
        );
        let out = run(&noise);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        // Repeated identical large command invocations reuse a cached snapshot
        // so a later different command still recovers its redirect.
        let noop = format!("echo {}", "x".repeat(40_960 - 5));
        let command = format!(
            "node gen.js --pad={} < ../fixtures/data.json > dist/out.js",
            "x".repeat(60_000)
        );
        let mut repeated = format!("NOOP='{noop}'; CMD='{command}'; ");
        for _ in 0..120 {
            repeated.push_str("bash -c \"$NOOP\"; ");
        }
        repeated.push_str("bash -c \"$CMD\"");
        let out = run(&repeated);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        let mut composite = format!("A={}", "x".repeat(4096));
        for _ in 0..17 {
            composite.push_str("; echo $A");
        }
        composite.push_str("; O=dist/out.js; node gen.js < ../fixtures/data.json > $O");
        let out = run(&composite);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let inline = format!("bash -c '{composite}'");
        let out = run(&inline);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let out = run(&format!("SCRIPT='{composite}'; bash -c \"$SCRIPT\""));
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let out = run(&format!(
            "SCRIPT='{composite}'; bash -c \"set -e; $SCRIPT\""
        ));
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let big = format!("node gen.js --pad={} > dist/out.js", "x".repeat(70_000));
        let out = run(&format!("SCRIPT='{big}'; bash -c \"set -e; $SCRIPT\""));
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let out = run(&format!("CMD='{big}'; bash -c \"${{CMD:-}}\""));
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let out = run(&format!("CMD='{big}'; bash -c \"${{CMD-}}\""));
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let out = run(&format!(
            "CMD='node gen.js --pad={} > \"$OUT/out.js\"'; OUT=dist bash -c \"set -e; $CMD\"",
            "x".repeat(4200)
        ));
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let out = run(&format!(
            "OUT=outer; PAD={}; OUT=inner bash -c $'node gen.js > $OUT/out.js '\"--pad=$PAD\"",
            "x".repeat(4200)
        ));
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("inner/out.js")),
            "{:?}",
            out.outputs
        );
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("outer/out.js")),
            "{:?}",
            out.outputs
        );
        let mut protected = String::new();
        for i in 0..9 {
            protected.push_str(&format!(
                "I={i}; cmd=(esbuild src/index.js --outfile=dist/out.js \
                 'literal=$I'\"$EXTRA_ENTRY\"); "
            ));
        }
        protected.push_str("\"${cmd[@]}\"");
        let pout = run(&protected);
        assert!(
            pout.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            pout.outputs
        );
        let big = format!("node gen.js --pad={} > dist/out.js", "x".repeat(70_000));
        let out = run(&format!(
            "CMD='{big}'; cmd=(bash -c \"set -e; $CMD\"); CMD=$(date); \"${{cmd[@]}}\""
        ));
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        let old = format!("node gen.js --pad={} > dist/old.js", "x".repeat(70_000));
        let new = format!("node gen.js --pad={} > dist/new.js", "x".repeat(70_000));
        let script = format!(
            "CMD='{old}'\ncmd=(bash -c \"$CMD\")\nCMD='{new}'\ncmd=(bash -c \
             \"$CMD\")\n\"${{cmd[@]}}\""
        );
        let out = run(&script);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/old.js")),
            "{:?}",
            out.outputs
        );
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/new.js")),
            "{:?}",
            out.outputs
        );
        let mut script = String::new();
        for i in 0..9 {
            script.push_str(&format!(
                "I={i}; cmd=(esbuild src/index.js --outfile=dist/out.js \"$EXTRA_ENTRY\"); "
            ));
        }
        script.push_str("\"${cmd[@]}\"");
        let out = run(&script);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let inline = format!("node gen.js --pad={} > dist/out.js", "x".repeat(4200));
        let out = run(&format!(
            "CMD='{inline}'; cmd=(bash -c \"$CMD\"); CMD=true; \"${{cmd[@]}}\""
        ));
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let inline = format!("node gen.js --pad={} > dist/out.js", "x".repeat(70_000));
        let out = run(&format!(
            "CMD='{inline}'; cmd=(bash -c \"$CMD\"); CMD=true; \"${{cmd[@]}}\""
        ));
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let out = run(&format!(
            "OUT=outer; PAD={}; OUT=inner bash -c 'node gen.js > $OUT/out.js '\"--pad=$PAD\"",
            "x".repeat(4200)
        ));
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("inner/out.js")),
            "{:?}",
            out.outputs
        );
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("outer/out.js")),
            "{:?}",
            out.outputs
        );
        let out = run(&format!(
            "TPL='$OUT'; OUT=outer; PAD={}; OUT=inner bash -c \"node gen.js > $TPL/out.js \
             --pad=$PAD\"",
            "x".repeat(4200)
        ));
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("inner/out.js")),
            "{:?}",
            out.outputs
        );
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("outer/out.js")),
            "{:?}",
            out.outputs
        );
        let out = run(&format!(
            "PAD={}; OUT=dist bash -c \"node gen.js --pad=$PAD > \\$OUT/out.js\"",
            "x".repeat(4200)
        ));
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let big_command = format!("node gen.js --pad={} > dist/out.js", "x".repeat(4200));
        let out = run(&format!(
            "CMD='{big_command}'; bash -c \"$CMD; echo \\$HOME\""
        ));
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let out = run(r#"OUT=dist bash -c "node gen.js > $OUT \$HOME""#);
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let mut outer = format!("A={}", "x".repeat(4096));
        for _ in 0..17 {
            outer.push_str("; echo $A");
        }
        outer.push_str(
            "; SCRIPT='O=dist/out.js; node gen.js < ../fixtures/data.json > $O'; bash -c \
             \"$SCRIPT\"",
        );
        let out = run(&outer);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        let out = run(r#"CMD='node gen.js > dist/out.js' sh -c '$CMD'"#);
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        let out = run(
            r#"OUT=dist; sh -c 'cat ../fixtures/data.json > "${OUT:-fallback}/out.js"' _ "$@""#,
        );
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
    }

    /// A command assignment whose expansion crosses the recovery-word cap is
    /// still recoverable for the shell and command runners that consume it.
    #[test]
    fn inline_shell_recovers_rejected_command_assignment() {
        let root = Path::new("/repo");
        let env = std::collections::BTreeMap::new();
        let cx = RecognizeCx {
            repo_root: root,
            package_root: root,
            env: &env,
            task_name: None,
            scripts: &[],
            depth: 0,
            budget: &Budget::default(),
        };
        let run = |script: &str| {
            let parsed = shell::parse(script, root, &env);
            let mut out = TaskSpec::default();
            for c in &parsed.commands {
                registry().recognize(c, &cx, &mut out);
            }
            out
        };
        let pad = "x".repeat(40_000);
        let literal_pad = "x".repeat(70_000);
        let word_pad = "x".repeat(4_200);
        let scripts = [
            format!(
                "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD < ../fixtures/data.json > \
                 dist/out.js\"; bash -c \"$CMD\""
            ),
            format!(
                "PAD={pad}; export CMD=\"node gen.js --pad=$PAD$PAD > dist/out.js\"; bash -c \
                 \"$CMD\""
            ),
            format!(
                "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD > dist/out.js\"; bash -c \"set -e; \
                 $CMD\""
            ),
            format!(
                "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD > dist/out.js\"; concurrently \
                 \"$CMD\""
            ),
            // The rejected expansion is recovered against the environment at
            // CMD's assignment, not a later reassignment of its path variable.
            format!(
                "D=dist; CMD=\"node gen.js --pad={literal_pad} > $D/out.js\"; D=other; bash -c \
                 \"$CMD\""
            ),
            // A nested parameter default must consume its matching outer brace.
            format!(
                "CMD=\"node gen.js --pad={word_pad} < ../fixtures/data.json > dist/out.js\"; \
                 FALLBACK=fallback; bash -c \"${{CMD:-${{FALLBACK}}}}\""
            ),
            format!(
                "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD > dist/out.js\"; FALLBACK=fallback; \
                 bash -c \"${{CMD:-${{FALLBACK}}}}\""
            ),
            // Assignment templates resolve across variable copies, including
            // multi-hop copies, exports, and copies before reassignment.
            format!(
                "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD < ../fixtures/data.json > \
                 dist/out.js\"; NEXT=\"$CMD\"; bash -c \"$NEXT\""
            ),
            format!(
                "PAD={pad}; export CMD=\"node gen.js --pad=$PAD$PAD > dist/out.js\"; \
                 NEXT=\"$CMD\"; bash -c \"$NEXT\""
            ),
            format!(
                "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD > dist/out.js\"; NEXT1=\"$CMD\"; \
                 NEXT2=\"$NEXT1\"; bash -c \"$NEXT2\""
            ),
            // Array elements snapshot their referenced recovery templates.
            format!(
                "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD < ../fixtures/data.json > \
                 dist/out.js\"; args=(bash -c \"$CMD\"); CMD=true; \"${{args[@]}}\""
            ),
            format!(
                "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD > dist/out.js\"; NEXT=\"$CMD\"; \
                 args=(bash -c \"$NEXT\"); CMD=true; \"${{args[@]}}\""
            ),
            // A child-prefix binding with the same name does not mask the
            // recoverable outer assignment template.
            format!(
                "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD < ../fixtures/data.json > \
                 dist/out.js\"; CMD=unused bash -c \"$CMD\""
            ),
            format!(
                "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD > dist/out.js\"; CMD=unused bash -c \
                 \"set -e; $CMD\""
            ),
        ];
        for script in scripts {
            let out = run(&script);
            assert!(
                out.outputs
                    .iter()
                    .any(|o| o.path == root.join("dist/out.js")),
                "{script:.80}: {:?}",
                out.outputs
            );
        }
        // A copy keeps the template bound when it was assigned.
        let script = format!(
            "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD > dist/old.js\"; NEXT=\"$CMD\"; \
             CMD=\"node gen.js --pad=$PAD$PAD > dist/new.js\"; bash -c \"$NEXT\""
        );
        let out = run(&script);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/old.js")),
            "{:?}",
            out.outputs
        );
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/new.js")),
            "{:?}",
            out.outputs
        );
    }

    /// Security regressions for shell recovery: repeated arrays keep known
    /// outputs, `unset -f` preserves variables, recursive templates stay
    /// bounded, and malformed defaults or escaped dollars stay linear.
    #[test]
    fn recovery_bounds_and_unset_functions() {
        let root = Path::new("/repo");
        let env = std::collections::BTreeMap::new();
        let cx = RecognizeCx {
            repo_root: root,
            package_root: root,
            env: &env,
            task_name: None,
            scripts: &[],
            depth: 0,
            budget: &Budget::default(),
        };
        let run = |script: &str| {
            let parsed = shell::parse(script, root, &env);
            let mut out = TaskSpec::default();
            for c in &parsed.commands {
                registry().recognize(c, &cx, &mut out);
            }
            out
        };

        let mut quoted = String::new();
        for i in 0..12 {
            quoted.push_str(&format!(
                "I={i}; cmd=(esbuild src/index.ts --outfile=dist/out.js \"$(echo 'literal \
                 $I')\"); \"${{cmd[@]}}\"; "
            ));
        }
        let out = run(&quoted);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let mut distinct = String::new();
        for i in 0..12 {
            distinct.push_str(&format!(
                "I={i}; cmd=(esbuild src/index.ts --outfile=dist/out.js \"$I\"); \"${{cmd[@]}}\"; "
            ));
        }
        let out = run(&distinct);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        let out = run("OUT=dist/out.js; unset -f OUT; node gen.js > $OUT");
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );
        let out = run("OUT=dist/out.js; unset -v OUT; node gen.js > $OUT");
        assert!(
            !out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        let mut doubling = String::from("A=$MISSING; ");
        for _ in 0..40 {
            doubling.push_str("A=$A$A; ");
        }
        doubling.push_str("bash -c \"$A\"");
        let _ = run(&doubling);

        let mut duplicated = String::from("A=$MISSING; ");
        for _ in 0..31 {
            duplicated.push_str("A=$A$A; ");
        }
        duplicated.push_str(
            "cmd=(esbuild src/index.ts --outfile=dist/out.js \"$A\"); cmd=(esbuild src/index.ts \
             --outfile=dist/out.js \"$A\"); \"${cmd[@]}\"",
        );
        let out = run(&duplicated);
        assert!(
            out.outputs
                .iter()
                .any(|o| o.path == root.join("dist/out.js")),
            "{:?}",
            out.outputs
        );

        let mut vars = std::collections::BTreeMap::new();
        vars.insert("X".to_string(), "expanded".to_string());
        let unknown = std::collections::BTreeSet::new();
        let unset = std::collections::BTreeSet::new();
        let unmatched = format!("{}$X", "${A:-".repeat(10_000));
        let out = outer_expand_source(&unmatched, &vars, &unknown, &unset, &[], None, None);
        assert_eq!(out, unmatched);
        let escaped: Vec<usize> = (0..20_000).collect();
        let dollars = format!("{}$UNKNOWN", "$".repeat(20_000));
        let out = outer_expand_source(&dollars, &vars, &unknown, &unset, &escaped, None, None);
        assert_eq!(out, dollars);
    }

    #[test]
    fn invocations() {
        let p = |s: &str| shell::parse(s, Path::new("/r"), &Env::new()).commands[0].clone();
        let c = p("bash -euo pipefail x.sh a");
        assert!(
            matches!(shell_invocation(&c), ShellInvocation::Script(w, a) if w.text == "x.sh" && a.len() == 1)
        );
        let c = p("sh -c 'node a.js'");
        assert!(
            matches!(shell_invocation(&c), ShellInvocation::Inline(w) if w.text == "node a.js")
        );
        let c = p("bash");
        assert_eq!(shell_invocation(&c), ShellInvocation::Stdin);
    }
}
