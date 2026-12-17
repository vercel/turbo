//! A small, never-executing shell-word parser for task command lines.
//!
//! It turns a command line (a `package.json` script, a Makefile recipe line, a
//! CI `run:` step) into simple [`Command`]s:
//!
//! - quoting (`'…'`, `"…"`, `\x`, line continuations) and comments;
//! - lists and pipelines: `&&`, `||`, `;`, `|`, `|&`, `&`, newlines; `( … )`
//!   subshells (whose `cd` does not leak) and `{ …; }` groups;
//! - `VAR=x cmd` prefixes ([`Command::assigns`]); bare `VAR=x` and `export
//!   VAR=x` update the environment for later words;
//! - `cd dir` / `pushd dir` / `popd` track the working directory
//!   ([`Command::cwd`]); they are not reported as commands;
//! - redirections `<`, `>`, `>>`, `2>`, `2>>`, `&>`, `<<<`, `N>&M`
//!   ([`Command::redirects`]);
//! - `$VAR`, `${VAR}`, `${VAR:-default}` expanded **only** from the provided
//!   environment.
//!
//! Anything else is not modelled and becomes a
//! [`UncertaintyKind::ShellUnsupported`] entry in [`Parsed::uncertainties`]:
//! unknown variables, command substitution (`$(…)`, backticks), arithmetic,
//! loops, conditionals, `case`, functions, here-documents, `eval`/`source`.
//! Words that contain such parts are kept with [`Word::dynamic`] set; commands
//! inside loops and conditionals are still reported (they may run).
//!
//! The parser never panics on any input and never executes anything.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
};

use turborepo_trace_core::UncertaintyKind;
use turborepo_trace_frameworks::fsx;

use crate::spec::{Command, Connector, Redirect, ShellRecovery, TaskUncertainty, Word};

/// Known variable values for expansion. Variables not in the map stay
/// unexpanded.
pub type Env = BTreeMap<String, String>;

/// The result of [`parse`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    /// Simple commands in source order (`cd`, `pushd`, `popd`, `export`,
    /// `true`, `:` and bare assignments are consumed, not reported).
    pub commands: Vec<Command>,
    /// Unsupported constructs ([`UncertaintyKind::ShellUnsupported`]),
    /// deduplicated.
    pub uncertainties: Vec<TaskUncertainty>,
    /// The working directory after the last command (for multi-line recipes
    /// that keep a shell, such as `.ONESHELL`).
    pub final_cwd: PathBuf,
    /// Whether an expansion hit [`MAX_WORD`], [`MAX_EXPANSION`], or
    /// [`MAX_RECOVERY_EXPANSION`]. Budget exhaustion drops later expansions
    /// (including paths), so callers conservatively cover more than the
    /// package directory.
    pub expansion_budget_exhausted: bool,
}

/// Parses `src` with working directory `cwd` (absolute) and known variables
/// `env`.
pub fn parse(src: &str, cwd: &Path, env: &Env) -> Parsed {
    let mut p = Parser {
        lx: Lexer {
            s: src.chars().collect(),
            i: 0,
            issues: Vec::new(),
            heredocs: Vec::new(),
            depth: 0,
            arrays: BTreeMap::new(),
            budget: Rc::new(ExpansionBudget::default()),
            redirect_target: false,
            assignment_value: false,
            output_option_value: false,
            preserve_single_quotes: false,
            unknown: Rc::new(BTreeSet::new()),
            unset: Rc::new(BTreeSet::new()),
            shell_templates: Rc::new(BTreeMap::new()),
            array_outputs: BTreeMap::new(),
        },
        env: Rc::new(env.clone()),
        exported: Rc::new(env.keys().cloned().collect()),
        changed_exports: Rc::new(BTreeSet::new()),
        shell_env_cache: None,
        undo: None,
        out: Vec::new(),
        cwd_unknown: false,
    };
    let mut cwd = cwd.to_path_buf();
    let mut stack = Vec::new();
    p.list(&mut cwd, &mut stack, 0);
    let expansion_budget_exhausted = p.lx.budget.exhausted.get();
    let mut issues = p.lx.issues;
    if expansion_budget_exhausted && issues.is_empty() {
        issues.push("shell expansion budget exhausted".to_owned());
    }
    let mut uncertainties: Vec<TaskUncertainty> = issues
        .into_iter()
        .map(|d| TaskUncertainty::new(UncertaintyKind::ShellUnsupported, d))
        .collect();
    uncertainties.sort();
    uncertainties.dedup();
    Parsed {
        commands: p.out,
        uncertainties,
        final_cwd: cwd,
        expansion_budget_exhausted,
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Word {
        word: Word,
        /// `NAME=` prefix (unquoted, valid name): the name and the value word.
        assign: Option<(String, Word)>,
        start: usize,
        end: usize,
        /// Entirely unquoted (keywords are recognized only then).
        bare: bool,
    },
    Op(Connector, usize),
    /// Newline or `;` (a sequence point).
    Sep(usize),
    Redir(String, usize),
    /// `<(` or `>(`: a process substitution (the parenthesis is consumed).
    ProcSubst(usize),
    LParen(usize),
    RParen(usize),
    Eof,
}

struct Lexer {
    s: Vec<char>,
    i: usize,
    issues: Vec<String>,
    /// Here-document delimiters whose bodies start after the next newline.
    heredocs: Vec<String>,
    /// Nesting of command substitutions being evaluated
    /// ([`Lexer::directory_of`]).
    depth: usize,
    /// Arrays assigned so far (`NAME=( … )`) with their words: one list per
    /// literal the name was given (branches assign different ones; a
    /// conditional append gives one with and one without). `None` once the
    /// contents are not known (an element assignment, an append to an
    /// unknown array, too many literals).
    arrays: BTreeMap<String, Option<Vec<Vec<Word>>>>,
    /// Shared by every lexer in one parse (nested array elements and
    /// command substitutions included), so a per-parse budget covers all of
    /// them.
    budget: Rc<ExpansionBudget>,
    /// Whether the current word is a redirection target, which charges
    /// [`ExpansionBudget::recovery_used`] instead of the word budget so
    /// input/output paths survive exhausted command arguments.
    redirect_target: bool,
    /// Whether the current word is an assignment value, which also charges
    /// [`ExpansionBudget::recovery_used`] so output variables derived after
    /// exhausted command arguments stay known.
    assignment_value: bool,
    /// Whether the current word is the argument of an output option.
    output_option_value: bool,
    /// Inside a double-quoted parameter default: single quotes are literal
    /// characters for the child parser rather than shell quoting syntax.
    preserve_single_quotes: bool,
    /// Names whose current shell value came from a dynamic assignment.
    unknown: Rc<BTreeSet<String>>,
    /// Names explicitly unset by an earlier shell command, distinct from
    /// ambient names whose runtime value is merely unknown.
    unset: Rc<BTreeSet<String>>,
    /// Dynamic command assignments kept as recoverable source templates for
    /// inline shell parsing, keyed by variable name.
    shell_templates: Rc<BTreeMap<String, Word>>,
    /// Sound output-path summaries retained when exact array alternatives
    /// overflow the alternative cap.
    array_outputs: BTreeMap<String, ArrayOutputSummary>,
}

#[derive(Clone, Debug, Default)]
struct ArrayOutputSummary {
    paths: BTreeSet<String>,
    unknown: bool,
}

#[derive(Debug, Default)]
struct ExpansionBudget {
    /// Bytes of expanded values written into words so far ([`MAX_EXPANSION`]).
    used: Cell<usize>,
    /// Bytes of expanded values written into redirection targets and
    /// assignment values so far ([`MAX_RECOVERY_EXPANSION`]).
    recovery_used: Cell<usize>,
    /// Bytes of expanded values copied by array expansions so far.
    array_expanded: Cell<usize>,
    /// Bytes retained in environment, unknown-name, and template snapshots.
    snapshot_used: Cell<usize>,
    /// Bytes scanned while classifying path-like expanded values.
    classification_used: Cell<usize>,
    /// Bytes of bounded output-path values retained after the main post-budget
    /// allowance is spent.
    output_used: Cell<usize>,
    /// Reserved bytes of referenced command-environment snapshots kept after
    /// the general snapshot allowance is spent.
    command_snapshot_used: Cell<usize>,
    /// Bytes scanned/retained while collecting array output summaries.
    array_output_used: Cell<usize>,
    /// Whether any expansion limit was reached.
    exhausted: Cell<bool>,
}

const MAX_NEST: usize = 64;
/// Maximum nesting of evaluated command substitutions.
const MAX_SUBST: usize = 4;
/// Maximum number of literals tracked for one array name.
const MAX_ARRAY_LITERALS: usize = 8;
/// Most bytes expanding a known variable may add to one word. A word is one
/// argument, a path or a flag; sequential assignments that duplicate a value
/// (`A=$A$A`) would otherwise grow it exponentially from a few hundred bytes
/// of source. Past it the word keeps its source text and is dynamic.
const MAX_WORD: usize = 4 * 1024;
/// Most bytes one parse copies out of the environment. Each assignment of a
/// duplicated value hands the next expansion a value no bigger than
/// [`MAX_WORD`], but the copies still add up, so the parse as a whole is
/// bounded too. Real scripts expand a few dozen values of a few dozen bytes.
const MAX_EXPANSION: usize = 64 * 1024;
/// Most bytes one parse copies into redirection targets and assignment values.
/// Kept separate from [`MAX_EXPANSION`] so input and output paths survive a
/// command whose arguments exhausted the main budget; losing an output path
/// would also lose the links from importers to the producing task.
const MAX_RECOVERY_EXPANSION: usize = 64 * 1024;
/// Expanded values at most this long still resolve after both budgets are
/// exhausted. Short values are common in paths and output variables; keeping
/// them preserves producer links without allowing a flood of large arguments.
/// Redirection targets, assignment values, and path-like values are kept
/// regardless of length so long known output paths also keep their producer
/// links.
const MAX_POST_BUDGET_VALUE: usize = 256;
/// Total extra bytes one parse may copy after its expansion budget is spent.
/// Bounds repeated short post-budget expansions so they cannot amplify into an
/// oversized array or command argument.
const MAX_POST_BUDGET_TOTAL: usize = 512 * 1024;
/// Separate bounded allowance for known output-path values, so exhausting the
/// argument budget cannot turn a later known output redirect dynamic.
const MAX_OUTPUT_RECOVERY_TOTAL: usize = 256 * 1024;
/// Total bytes one parse may retain in environment and recovery snapshots.
const MAX_SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;
/// Reserved snapshot allowance for variables referenced by dynamic commands,
/// so unrelated snapshots cannot erase a known command value and its redirect.
const MAX_COMMAND_SNAPSHOT_BYTES: usize = 512 * 1024;
/// Total bytes one parse may scan or retain while collecting literal output
/// summaries from arrays, so unused large arrays cannot force unbounded work.
const MAX_ARRAY_OUTPUT_SUMMARY_BYTES: usize = 256 * 1024;
/// Total bytes copied by repeated `${NAME[@]}` array expansions in one parse.
const MAX_ARRAY_EXPANSION_BYTES: usize = 1024 * 1024;
/// Total bytes scanned by path-like value classification in one parse.
const MAX_CLASSIFICATION_BYTES: usize = 4 * 1024 * 1024;
/// Maximum recursive ownership depth kept in [`Word::assignment_templates`].
/// Bounds stack use when a template chain is discarded.
const MAX_TEMPLATE_CHAIN: u8 = 32;

impl Lexer {
    fn peek(&self) -> Option<char> {
        self.s.get(self.i).copied()
    }

    fn peek_at(&self, k: usize) -> Option<char> {
        self.s.get(self.i + k).copied()
    }

    fn text(&self, a: usize, b: usize) -> String {
        self.s
            .get(a.min(self.s.len())..b.min(self.s.len()))
            .map(|c| c.iter().collect::<String>())
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    fn issue(&mut self, d: impl Into<String>) {
        self.issues.push(d.into());
    }

    /// Skips blanks, line continuations and comments; not newlines.
    fn skip_blank(&mut self) {
        loop {
            match self.peek() {
                // Every whitespace `is_word_end` stops at, except the newline (a command
                // separator); otherwise a vertical tab, form feed, NBSP or U+2028 yields empty
                // words forever.
                Some(c) if c != '\n' && c.is_whitespace() => self.i += 1,
                Some('\\') if self.peek_at(1) == Some('\n') => self.i += 2,
                Some('#') => {
                    while let Some(c) = self.peek() {
                        if c == '\n' {
                            break;
                        }
                        self.i += 1;
                    }
                }
                _ => return,
            }
        }
    }

    fn next(&mut self, env: &Env) -> Tok {
        loop {
            self.skip_blank();
            let start = self.i;
            let Some(c) = self.peek() else {
                return Tok::Eof;
            };
            let two = |l: &Lexer, s: &str| {
                let mut it = s.chars();
                it.next() == l.peek() && it.next() == l.peek_at(1)
            };
            match c {
                '\n' => {
                    self.i += 1;
                    self.skip_heredoc_bodies();
                    return Tok::Sep(start);
                }
                ';' => {
                    if two(self, ";;") {
                        self.i += 2;
                    } else {
                        self.i += 1;
                    }
                    return Tok::Sep(start);
                }
                '&' if two(self, "&&") => {
                    self.i += 2;
                    return Tok::Op(Connector::And, start);
                }
                '&' if two(self, "&>") => {
                    self.i += 2;
                    if self.peek() == Some('>') {
                        self.i += 1;
                        return Tok::Redir("&>>".into(), start);
                    }
                    return Tok::Redir("&>".into(), start);
                }
                '&' => {
                    self.i += 1;
                    return Tok::Op(Connector::Background, start);
                }
                '|' if two(self, "||") => {
                    self.i += 2;
                    return Tok::Op(Connector::Or, start);
                }
                '|' => {
                    self.i += 1;
                    if self.peek() == Some('&') {
                        self.i += 1;
                    }
                    return Tok::Op(Connector::Pipe, start);
                }
                '(' => {
                    self.i += 1;
                    if self.peek() == Some('(') {
                        // `(( … ))` arithmetic command.
                        self.issue("arithmetic command `(( … ))`");
                        self.skip_balanced('(', ')');
                        continue;
                    }
                    return Tok::LParen(start);
                }
                ')' => {
                    self.i += 1;
                    return Tok::RParen(start);
                }
                '<' | '>' => {
                    if let Some(tok) = self.redir(start, String::new()) {
                        return tok;
                    }
                }
                '0'..='9' => {
                    // `2>file`, `2>&1`.
                    let mut j = self.i;
                    while self.s.get(j).is_some_and(|c| c.is_ascii_digit()) {
                        j += 1;
                    }
                    if matches!(self.s.get(j), Some('<' | '>')) {
                        let fd: String = self.s[self.i..j].iter().collect();
                        self.i = j;
                        if let Some(tok) = self.redir(start, fd) {
                            return tok;
                        }
                    } else {
                        return self.word(env, start);
                    }
                }
                _ => return self.word(env, start),
            }
        }
    }

    /// `None` when the redirection was an unsupported here-document: its
    /// delimiter and body are consumed and no token is produced.
    fn redir(&mut self, start: usize, fd: String) -> Option<Tok> {
        let mut op = fd;
        let c = self.peek().unwrap_or('>');
        self.i += 1;
        op.push(c);
        if c == '<' && self.peek() == Some('<') {
            self.i += 1;
            if self.peek() == Some('<') {
                self.i += 1;
                op.push_str("<<");
            } else {
                self.issue("here-document");
                self.heredoc_delim();
                return None;
            }
        } else if c == '>' && self.peek() == Some('>') {
            self.i += 1;
            op.push('>');
        } else if c == '<' && self.peek() == Some('(') || c == '>' && self.peek() == Some('(') {
            self.issue("process substitution");
            self.i += 1;
            return Some(Tok::ProcSubst(start));
        }
        if self.peek() == Some('&') {
            self.i += 1;
            op.push('&');
        } else if self.peek() == Some('|') && op.ends_with('>') {
            self.i += 1;
        }
        Some(Tok::Redir(op, start))
    }

    /// Reads a here-document delimiter; the body is skipped at the next
    /// newline.
    fn heredoc_delim(&mut self) {
        if self.peek() == Some('-') {
            self.i += 1;
        }
        self.skip_blank();
        let mut delim = String::new();
        while let Some(c) = self.peek() {
            if c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')') {
                break;
            }
            if c != '\'' && c != '"' && c != '\\' {
                delim.push(c);
            }
            self.i += 1;
        }
        self.heredocs.push(delim);
    }

    /// After a newline: skips pending here-document bodies.
    fn skip_heredoc_bodies(&mut self) {
        for delim in std::mem::take(&mut self.heredocs) {
            loop {
                let ls = self.i;
                while let Some(c) = self.peek() {
                    if c == '\n' {
                        break;
                    }
                    self.i += 1;
                }
                let line: String = self.s.get(ls..self.i).unwrap_or(&[]).iter().collect();
                if self.peek().is_none() {
                    return;
                }
                self.i += 1;
                if line.trim() == delim {
                    break;
                }
            }
        }
    }

    /// Skips to the char after the matching `close` (the opener is already
    /// consumed), honoring quotes and nesting.
    fn skip_balanced(&mut self, open: char, close: char) {
        let mut depth = 1usize;
        while let Some(c) = self.peek() {
            self.i += 1;
            match c {
                '\\' => self.i += 1,
                '\'' => {
                    while let Some(c) = self.peek() {
                        self.i += 1;
                        if c == '\'' {
                            break;
                        }
                    }
                }
                '"' => {
                    while let Some(c) = self.peek() {
                        self.i += 1;
                        if c == '\\' {
                            self.i += 1;
                        } else if c == '"' {
                            break;
                        }
                    }
                }
                c if c == open => depth += 1,
                c if c == close => {
                    depth -= 1;
                    if depth == 0 {
                        return;
                    }
                }
                _ => {}
            }
        }
        self.i = self.i.min(self.s.len());
    }

    /// Skips an array literal to the char after its closing `)` (the opener is
    /// already consumed): quotes, nested parentheses and `#` comments are
    /// honored, so a newline or an operator between its elements does not
    /// end it.
    fn skip_array(&mut self) {
        let mut depth = 1usize;
        let mut word_start = true;
        while let Some(c) = self.peek() {
            self.i += 1;
            match c {
                '\\' => self.i += 1,
                '\'' => {
                    while let Some(c) = self.peek() {
                        self.i += 1;
                        if c == '\'' {
                            break;
                        }
                    }
                }
                '"' => {
                    while let Some(c) = self.peek() {
                        self.i += 1;
                        if c == '\\' {
                            self.i += 1;
                        } else if c == '"' {
                            break;
                        }
                    }
                }
                '#' if word_start => {
                    while self.peek().is_some_and(|c| c != '\n') {
                        self.i += 1;
                    }
                }
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            word_start = c.is_whitespace();
        }
        self.i = self.i.min(self.s.len());
    }

    /// The words of an array literal's inside, or `None` when it holds anything
    /// but words.
    fn array_words(&mut self, inner: &str, env: &Env) -> Option<Vec<Word>> {
        let mut lx = Lexer {
            s: inner.chars().collect(),
            i: 0,
            issues: Vec::new(),
            heredocs: Vec::new(),
            depth: self.depth + 1,
            arrays: BTreeMap::new(),
            budget: Rc::clone(&self.budget),
            redirect_target: false,
            // An array element is an assignment value: a known expansion past
            // the word cap keeps its value within the recovery budget instead
            // of leaving source to resolve against a later environment.
            assignment_value: true,
            output_option_value: false,
            preserve_single_quotes: false,
            unknown: Rc::clone(&self.unknown),
            unset: Rc::clone(&self.unset),
            shell_templates: Rc::clone(&self.shell_templates),
            array_outputs: BTreeMap::new(),
        };
        let mut words = Vec::new();
        let mut previous_is_option = false;
        let result = loop {
            lx.output_option_value = previous_is_option;
            match lx.next(env) {
                Tok::Word { mut word, .. } => {
                    if word.dynamic {
                        word.assignment_env = Some(env_snapshot_for(
                            &word.text,
                            &word.escaped_dollars,
                            env,
                            &self.budget,
                        ));
                        word.assignment_unknown = Some(unknown_snapshot_for(
                            &word.text,
                            &word.escaped_dollars,
                            &self.unknown,
                        ));
                        word.assignment_unset = Some(unset_snapshot_for(
                            &word.text,
                            &word.escaped_dollars,
                            &self.unset,
                        ));
                        let (templates, depth) = template_dependencies(
                            &word.text,
                            &word.escaped_dollars,
                            &self.shell_templates,
                            &self.budget,
                        );
                        word.assignment_templates = templates;
                        word.assignment_template_depth = depth;
                    }
                    previous_is_option = is_output_option(&word.text);
                    words.push(word);
                }
                Tok::Sep(_) => {}
                Tok::Eof => break Some(words),
                _ => break None,
            }
        };
        self.issues.append(&mut lx.issues);
        result
    }

    /// At the `'` of `$'…'` (ANSI-C quoting): the decoded text up to the
    /// closing quote.
    fn ansi_c(&mut self, w: &mut Word) {
        self.i += 1;
        loop {
            match self.peek() {
                None => {
                    self.issue("unterminated quote");
                    return;
                }
                Some('\'') => {
                    self.i += 1;
                    return;
                }
                Some('\\') => {
                    self.i += 1;
                    let Some(e) = self.peek() else { return };
                    self.i += 1;
                    let c = match e {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        'e' | 'E' => '\u{1b}',
                        '0' => '\0',
                        c => c,
                    };
                    if c == '$' {
                        w.escaped_dollars.push(w.text.len());
                    }
                    w.text.push(c);
                }
                Some(c) => {
                    if c == '$' {
                        w.escaped_dollars.push(w.text.len());
                    }
                    w.text.push(c);
                    self.i += 1;
                }
            }
        }
    }

    /// The directory a command substitution prints, when it is one of the
    /// idioms that derive a directory from a known absolute one: `cd DIR &&
    /// pwd` (also `;`, `-P`, `--`, output redirections) and `dirname PATH`.
    /// `None` for anything else, and when `DIR` is relative or not known
    /// (the substitution's own working directory is not).
    fn directory_of(&mut self, inner: &str, env: &Env) -> Option<String> {
        let t = inner.trim_start();
        if !(t.starts_with("cd ") || t.starts_with("dirname ")) || self.depth >= MAX_SUBST {
            return None;
        }
        // A start directory no real path is below: a result below it is relative.
        const UNKNOWN_ROOT: &str = "/\u{1}unknown-cwd";
        const UNKNOWN: &str = "/\u{1}unknown-cwd/1/2/3/4/5/6/7/8/9/10/11/12/13/14/15/16";
        let mut p = Parser {
            lx: Lexer {
                s: inner.chars().collect(),
                i: 0,
                issues: Vec::new(),
                heredocs: Vec::new(),
                depth: self.depth + 1,
                arrays: BTreeMap::new(),
                budget: Rc::clone(&self.budget),
                redirect_target: false,
                assignment_value: false,
                output_option_value: false,
                preserve_single_quotes: false,
                unknown: Rc::clone(&self.unknown),
                unset: Rc::clone(&self.unset),
                shell_templates: Rc::clone(&self.shell_templates),
                array_outputs: BTreeMap::new(),
            },
            env: Rc::new(env.clone()),
            exported: Rc::new(env.keys().cloned().collect()),
            changed_exports: Rc::new(BTreeSet::new()),
            shell_env_cache: None,
            undo: None,
            out: Vec::new(),
            cwd_unknown: false,
        };
        let mut cwd = PathBuf::from(UNKNOWN);
        p.list(&mut cwd, &mut Vec::new(), 0);
        if p.lx.issues.iter().any(|issue| !is_budget_diagnostic(issue)) {
            return None;
        }
        let [c] = p.out.as_slice() else {
            return None;
        };
        let known =
            |d: &Path| d.is_absolute() && !d.starts_with(UNKNOWN_ROOT) && d != Path::new("/");
        match c.program()? {
            "pwd" if c.argv[1..].iter().all(|w| w.text.starts_with('-')) && known(&c.cwd) => {
                Some(c.cwd.to_string_lossy().into_owned())
            }
            "dirname" => {
                let mut args = c.argv[1..].iter().filter(|w| w.text != "--");
                let (Some(a), None) = (args.next(), args.next()) else {
                    return None;
                };
                let path = fsx::normalize(Path::new(&a.text));
                if a.dynamic || a.glob || !known(&path) {
                    return None;
                }
                Some(path.parent()?.to_string_lossy().into_owned())
            }
            _ => None,
        }
    }

    fn is_word_end(c: char) -> bool {
        c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')')
    }

    fn word(&mut self, env: &Env, start: usize) -> Tok {
        let mut w = Word {
            explicit: true,
            ..Default::default()
        };
        let mut bare = true;
        let mut assign: Option<String> = None;
        // The assignment does not give the variable a value this parser knows: an
        // append (`NAME+=x`), an array element (`NAME[i]=x`) or an array
        // (`NAME=(…)`).
        let mut opaque = false;
        // Assignment prefix: NAME=, NAME+= or NAME[index]= with NAME unquoted.
        {
            let mut j = self.i;
            if self
                .s
                .get(j)
                .is_some_and(|c| c.is_ascii_alphabetic() || *c == '_')
            {
                while self
                    .s
                    .get(j)
                    .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
                {
                    j += 1;
                }
                let mut k = j;
                if self.s.get(k) == Some(&'[') {
                    // An index: up to the `]` on the same word.
                    let mut e = k + 1;
                    while self
                        .s
                        .get(e)
                        .is_some_and(|c| *c != ']' && !c.is_whitespace())
                    {
                        e += 1;
                    }
                    if self.s.get(e) == Some(&']') {
                        k = e + 1;
                    }
                }
                if self.s.get(k) == Some(&'+') && self.s.get(k + 1) == Some(&'=') {
                    k += 1;
                }
                if self.s.get(k) == Some(&'=') {
                    assign = Some(self.s[self.i..j].iter().collect());
                    opaque = k != j;
                    self.i = k + 1;
                }
            }
        }
        if assign.is_some() && self.peek() == Some('(') {
            // `NAME=( … )`: an array. Its elements are words, not commands; the parser
            // does not track array values.
            let a = self.i;
            self.i += 1;
            self.skip_array();
            let name = assign.unwrap_or_default();
            let inner: String = self
                .s
                .get(a + 1..self.i.saturating_sub(1).max(a + 1))
                .unwrap_or(&[])
                .iter()
                .collect();
            let words = if self.depth < MAX_SUBST {
                self.array_words(&inner, env)
            } else {
                None
            };
            let append = a >= 2 && self.s.get(a - 2) == Some(&'+');
            let mut output_summary: Option<ArrayOutputSummary> = None;
            let known = match (opaque, self.arrays.remove(&name), words) {
                // `NAME=( … )`: the first literal, or one more. Overflow drops
                // exact array alternatives but keeps a sound output summary.
                (false, None, Some(w)) => Some(vec![w]),
                (false, Some(Some(mut alts)), Some(w)) => {
                    if alts.contains(&w) {
                        Some(alts)
                    } else if alts.len() < MAX_ARRAY_LITERALS {
                        alts.push(w);
                        Some(alts)
                    } else {
                        let mut summary = ArrayOutputSummary::default();
                        for alt in &alts {
                            collect_array_outputs(alt, &mut summary, &self.budget);
                        }
                        collect_array_outputs(&w, &mut summary, &self.budget);
                        summary.unknown = true;
                        output_summary = Some(summary);
                        None
                    }
                }
                // `NAME+=( … )` to an array whose words are known: with and without it.
                (true, Some(Some(alts)), Some(w)) if append => {
                    let mut out = alts.clone();
                    let mut overflow = false;
                    for a in &alts {
                        let longer: Vec<Word> = a.iter().chain(&w).cloned().collect();
                        if out.contains(&longer) {
                            continue;
                        }
                        if out.len() >= MAX_ARRAY_LITERALS {
                            overflow = true;
                            break;
                        }
                        out.push(longer);
                    }
                    if overflow {
                        let mut summary = ArrayOutputSummary::default();
                        for alt in &alts {
                            collect_array_outputs(alt, &mut summary, &self.budget);
                        }
                        collect_array_outputs(&w, &mut summary, &self.budget);
                        summary.unknown = true;
                        output_summary = Some(summary);
                        None
                    } else {
                        Some(out)
                    }
                }
                _ => None,
            };
            if let Some(summary) = output_summary {
                self.array_outputs.insert(name.clone(), summary);
            } else if let Some(alts) = &known {
                let mut summary = ArrayOutputSummary::default();
                for alt in alts {
                    collect_array_outputs(alt, &mut summary, &self.budget);
                }
                self.array_outputs.insert(name.clone(), summary);
            } else {
                self.array_outputs.remove(&name);
            }
            Rc::make_mut(&mut self.unset).remove(&name);
            self.arrays.insert(name.clone(), known);
            let mut value = Word::lit(self.s[a..self.i].iter().collect::<String>());
            value.dynamic = true;
            let mut whole = Word::lit(format!("{name}={}", value.text));
            whole.dynamic = true;
            whole.explicit = false;
            return Tok::Word {
                word: whole,
                assign: Some((name, value)),
                start,
                end: self.i,
                bare: false,
            };
        }
        let first = self.i;
        let next_assignment_value = self.assignment_value || assign.is_some();
        let previous_assignment_value =
            std::mem::replace(&mut self.assignment_value, next_assignment_value);
        while let Some(c) = self.peek() {
            if !self.preserve_single_quotes && Self::is_word_end(c) {
                // `${…}` / `$(…)` are consumed by `dollar`, so a terminator here ends the word.
                break;
            }
            match c {
                '\'' if self.preserve_single_quotes => {
                    w.text.push('\'');
                    self.i += 1;
                }
                '\'' => {
                    bare = false;
                    self.i += 1;
                    loop {
                        match self.peek() {
                            None => {
                                self.issue("unterminated quote");
                                break;
                            }
                            Some('\'') => {
                                self.i += 1;
                                break;
                            }
                            Some(c) => {
                                if c == '$' {
                                    w.escaped_dollars.push(w.text.len());
                                }
                                w.text.push(c);
                                self.i += 1;
                            }
                        }
                    }
                }
                '"' => {
                    bare = false;
                    self.i += 1;
                    loop {
                        match self.peek() {
                            None => {
                                self.issue("unterminated quote");
                                break;
                            }
                            Some('"') => {
                                self.i += 1;
                                break;
                            }
                            Some('\\') => {
                                let n = self.peek_at(1);
                                match n {
                                    Some('\n') => self.i += 2,
                                    Some(c @ ('$' | '`' | '"' | '\\')) => {
                                        if c == '$' {
                                            w.escaped_dollars.push(w.text.len());
                                        }
                                        w.text.push(c);
                                        self.i += 2;
                                    }
                                    _ => {
                                        w.text.push('\\');
                                        self.i += 1;
                                    }
                                }
                            }
                            Some('$') => self.dollar(env, &mut w, true),
                            Some('`') => self.backtick(&mut w),
                            Some(c) => {
                                w.text.push(c);
                                self.i += 1;
                            }
                        }
                    }
                }
                '\\' => {
                    bare = false;
                    match self.peek_at(1) {
                        Some('\n') => self.i += 2,
                        Some(c) => {
                            if c == '$' {
                                w.escaped_dollars.push(w.text.len());
                            }
                            w.text.push(c);
                            self.i += 2;
                        }
                        None => self.i += 1,
                    }
                }
                '$' => self.dollar(env, &mut w, false),
                '`' => self.backtick(&mut w),
                '*' | '?' | '[' => {
                    w.glob = true;
                    w.text.push(c);
                    self.i += 1;
                }
                '~' if self.i == first => {
                    match env.get("HOME") {
                        Some(h) => {
                            let src = self.i..self.i + 1;
                            self.expand(&mut w, h, src);
                        }
                        None => {
                            w.dynamic = true;
                            w.text.push('~');
                            w.explicit = false;
                        }
                    }
                    self.i += 1;
                }
                c => {
                    w.text.push(c);
                    self.i += 1;
                }
            }
        }
        let end = self.i;
        w.dynamic |= opaque;
        if let Some(name) = assign.as_ref().filter(|_| opaque) {
            // `NAME[i]=x`, `NAME+=x`: whatever array it was is no longer known.
            if let Some(a) = self.arrays.get_mut(name) {
                *a = None;
            }
        }
        self.assignment_value = previous_assignment_value;
        match assign {
            Some(name) => {
                let mut whole = Word::lit(format!("{name}={}", w.text));
                whole.dynamic = w.dynamic;
                whole.explicit = w.explicit;
                whole.escaped_dollars = w
                    .escaped_dollars
                    .iter()
                    .map(|p| p + name.len() + 1)
                    .collect();
                Tok::Word {
                    word: whole,
                    assign: Some((name, w)),
                    start,
                    end,
                    bare,
                }
            }
            None => Tok::Word {
                word: w,
                assign: None,
                start,
                end,
                bare,
            },
        }
    }

    fn backtick(&mut self, w: &mut Word) {
        self.issue("command substitution (backticks)");
        let a = self.i;
        self.i += 1;
        while let Some(c) = self.peek() {
            self.i += 1;
            if c == '\\' {
                self.i += 1;
            } else if c == '`' {
                break;
            }
        }
        self.i = self.i.min(self.s.len());
        w.text
            .push_str(&self.s[a..self.i].iter().collect::<String>());
        w.dynamic = true;
        w.explicit = false;
    }

    /// At a `$`: expands a known variable or keeps the source and marks the
    /// word dynamic.
    fn dollar(&mut self, env: &Env, w: &mut Word, quoted: bool) {
        let a = self.i;
        self.i += 1;
        match self.peek() {
            Some('(') => {
                self.i += 1;
                let arithmetic = self.peek() == Some('(');
                let b = self.i;
                self.skip_balanced('(', ')');
                if !arithmetic {
                    let inner: String = self
                        .s
                        .get(b..self.i.saturating_sub(1).max(b))
                        .unwrap_or(&[])
                        .iter()
                        .collect();
                    if let Some(dir) = self.directory_of(&inner, env) {
                        self.expand(w, &dir, a..self.i);
                        return;
                    }
                }
                if arithmetic {
                    self.issue("arithmetic expansion");
                } else {
                    self.issue("command substitution `$(…)`");
                }
                w.text
                    .push_str(&self.s[a..self.i].iter().collect::<String>());
                w.dynamic = true;
                w.explicit = false;
            }
            Some('\'') if !quoted => self.ansi_c(w),
            Some('{') => {
                self.i += 1;
                let b = self.i;
                self.skip_balanced('{', '}');
                let inner: String = self
                    .s
                    .get(b..self.i.saturating_sub(1).max(b))
                    .unwrap_or(&[])
                    .iter()
                    .collect();
                let name_end = inner
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(inner.len());
                let name = &inner[..name_end];
                let rest = &inner[name_end..];
                let val = env.get(name);
                let proven_unset = val.is_none() && self.unset.contains(name);
                match (val, rest) {
                    (Some(v), "") => self.expand(w, v, a..self.i),
                    (Some(v), r) if r.starts_with(":-") || r.starts_with('-') => {
                        if v.is_empty() && r.starts_with(":-") {
                            self.expand_default(&r[2..], env, w, quoted);
                        } else {
                            self.expand(w, v, a..self.i);
                        }
                    }
                    (None, "") if proven_unset => {}
                    (None, r) if proven_unset && (r.starts_with(":-") || r.starts_with('-')) => {
                        let default = if let Some(d) = r.strip_prefix(":-") {
                            d
                        } else {
                            r.strip_prefix('-').unwrap_or(r)
                        };
                        self.expand_default(default, env, w, quoted);
                    }
                    _ => {
                        self.issue(format!("unknown variable `${{{inner}}}`"));
                        w.text
                            .push_str(&self.s[a..self.i].iter().collect::<String>());
                        w.dynamic = true;
                        w.explicit = false;
                    }
                }
            }
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                let b = self.i;
                while self
                    .peek()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    self.i += 1;
                }
                let name: String = self.s[b..self.i].iter().collect();
                match env.get(&name) {
                    Some(v) => self.expand(w, v, a..self.i),
                    None if self.unset.contains(&name) => {}
                    None => {
                        self.issue(format!("unknown variable `${name}`"));
                        w.text.push('$');
                        w.text.push_str(&name);
                        w.dynamic = true;
                        w.explicit = false;
                    }
                }
            }
            Some(c)
                if c.is_ascii_digit() || matches!(c, '@' | '*' | '#' | '?' | '$' | '!' | '-') =>
            {
                self.i += 1;
                self.issue(format!("special parameter `${c}`"));
                w.text.push('$');
                w.text.push(c);
                w.dynamic = true;
                w.explicit = false;
            }
            _ => w.text.push('$'),
        }
    }

    /// Appends the expanded value `v` to `w`, keeping the source text
    /// `self.s[src]` in its place once the word ([`MAX_WORD`]) or this parse
    /// ([`MAX_EXPANSION`], or [`MAX_RECOVERY_EXPANSION`] for a redirection
    /// target or assignment value) is past its budget. The word is then
    /// dynamic: the shell may expand it to anything, so the parser stops
    /// copying the value and reports it as a shell uncertainty.
    /// Evaluates a parameter-default word with shell expansion semantics and
    /// the shared parse budgets. Unresolved text stays dynamic with an issue so
    /// callers retain conservative input coverage.
    fn expand_default(&mut self, default: &str, env: &Env, w: &mut Word, quoted: bool) {
        if default.is_empty() {
            return;
        }
        if self.depth >= MAX_NEST {
            self.issue("parameter default nesting too deep");
            w.text.push_str(default);
            w.dynamic = true;
            w.explicit = false;
            return;
        }
        let mut inner = Lexer {
            s: default.chars().collect(),
            i: 0,
            issues: Vec::new(),
            heredocs: Vec::new(),
            depth: self.depth + 1,
            arrays: BTreeMap::new(),
            budget: Rc::clone(&self.budget),
            redirect_target: self.redirect_target,
            assignment_value: self.assignment_value,
            output_option_value: self.output_option_value,
            preserve_single_quotes: quoted,
            unknown: Rc::clone(&self.unknown),
            unset: Rc::clone(&self.unset),
            shell_templates: Rc::clone(&self.shell_templates),
            array_outputs: BTreeMap::new(),
        };
        let mut resolved = false;
        if let Tok::Word {
            word: mut expanded, ..
        } = inner.word(env, 0)
            && inner
                .s
                .get(inner.i.min(inner.s.len())..)
                .is_some_and(|rest| rest.iter().all(|c| c.is_whitespace()))
        {
            resolved = true;
            let base = w.text.len();
            w.text.push_str(&expanded.text);
            w.escaped_dollars
                .extend(expanded.escaped_dollars.drain(..).map(|p| base + p));
            w.dynamic |= expanded.dynamic;
            w.glob |= expanded.glob;
            w.explicit = false;
        }
        self.issues.append(&mut inner.issues);
        if !resolved {
            self.issue(format!("unresolved parameter default `{default}`"));
            w.text.push_str(default);
            w.dynamic = true;
            w.explicit = false;
        }
    }

    fn expand(&mut self, w: &mut Word, v: &str, src: Range<usize>) {
        let len = w.text.len().saturating_add(v.len());
        let fits_word = len <= MAX_WORD;
        let fits_recovery_word = len <= MAX_RECOVERY_EXPANSION;
        let recovery = self.redirect_target || self.assignment_value;
        let used = if recovery {
            &self.budget.recovery_used
        } else {
            &self.budget.used
        };
        let limit = if recovery {
            MAX_RECOVERY_EXPANSION
        } else {
            MAX_EXPANSION
        };
        let used_bytes = used.get();
        if fits_word && used_bytes.saturating_add(v.len()) <= limit {
            used.set(used_bytes + v.len());
            push_expanded(w, v);
            w.explicit = false;
            return;
        }
        let is_plain_path = if fits_recovery_word && !v.is_empty() {
            let scan = v.len();
            let scanned = self.budget.classification_used.get();
            if scanned.saturating_add(scan) <= MAX_CLASSIFICATION_BYTES {
                self.budget.classification_used.set(scanned + scan);
                let mut plain = true;
                let mut path = false;
                for b in v.bytes() {
                    if b == b' ' {
                        continue;
                    }
                    if b.is_ascii_whitespace()
                        || matches!(b, b';' | b'|' | b'&' | b'>' | b'<' | b'$' | b'`')
                    {
                        plain = false;
                        break;
                    }
                    if matches!(b, b'/' | b'\\' | b'.' | b':') {
                        path = true;
                    }
                }
                plain && path
            } else {
                self.budget.exhausted.set(true);
                false
            }
        } else {
            false
        };
        let option_output = w.text.starts_with('-') && w.text.contains('=');
        let preserves_output = self.redirect_target
            || self.assignment_value
            || self.output_option_value
            || option_output
            || is_plain_path;
        let fits_allowed_word = fits_word || (preserves_output && fits_recovery_word);
        let post_budget_limit = limit.saturating_add(MAX_POST_BUDGET_TOTAL);
        let post_budget_ok = used_bytes.saturating_add(v.len()) <= post_budget_limit;
        let output_bytes = self.budget.output_used.get();
        let output_budget_ok =
            preserves_output && output_bytes.saturating_add(v.len()) <= MAX_OUTPUT_RECOVERY_TOTAL;
        if fits_allowed_word
            && (preserves_output || v.len() <= MAX_POST_BUDGET_VALUE)
            && (post_budget_ok || output_budget_ok)
        {
            self.budget.exhausted.set(true);
            if post_budget_ok {
                used.set(used_bytes.saturating_add(v.len()));
            } else {
                self.budget
                    .output_used
                    .set(output_bytes.saturating_add(v.len()));
            }
            if used_bytes.saturating_add(v.len()) > limit {
                self.issue(format!(
                    "expanded values past {limit} bytes in one command line"
                ));
            }
            push_expanded(w, v);
            w.explicit = false;
            return;
        }
        self.budget.exhausted.set(true);
        if fits_word {
            self.issue(format!(
                "expanded values past {limit} bytes in one command line"
            ));
        } else {
            self.issue(format!("an expanded word past {MAX_WORD} bytes"));
        }
        let src = src.start.min(self.s.len())..src.end.min(self.s.len());
        w.text.extend(&self.s[src]);
        w.dynamic = true;
        w.explicit = false;
    }
}

/// Appends an expanded value to `w`, recording the `$` characters it
/// introduces: the outer shell does not expand them again, so inline shell
/// recovery leaves them for the child shell.
fn push_expanded(w: &mut Word, v: &str) {
    let base = w.text.len();
    for (i, b) in v.bytes().enumerate() {
        if b == b'$' {
            w.escaped_dollars.push(base + i);
        }
    }
    w.text.push_str(v);
}

fn charge_snapshot(budget: &ExpansionBudget, bytes: usize) -> bool {
    let used = budget.snapshot_used.get();
    if used.saturating_add(bytes) > MAX_SNAPSHOT_BYTES {
        budget.exhausted.set(true);
        return false;
    }
    budget.snapshot_used.set(used.saturating_add(bytes));
    true
}

fn charge_command_snapshot(budget: &ExpansionBudget, bytes: usize) -> bool {
    let used = budget.snapshot_used.get();
    if used.saturating_add(bytes) <= MAX_SNAPSHOT_BYTES {
        budget.snapshot_used.set(used.saturating_add(bytes));
        return true;
    }
    let reserved = budget.command_snapshot_used.get();
    if reserved.saturating_add(bytes) <= MAX_COMMAND_SNAPSHOT_BYTES {
        budget
            .command_snapshot_used
            .set(reserved.saturating_add(bytes));
        return true;
    }
    budget.exhausted.set(true);
    false
}

fn empty_env() -> std::sync::Arc<Env> {
    static EMPTY: std::sync::OnceLock<std::sync::Arc<Env>> = std::sync::OnceLock::new();
    std::sync::Arc::clone(EMPTY.get_or_init(|| std::sync::Arc::new(BTreeMap::new())))
}

/// Environment values referenced by `text`, without copying unrelated
/// variables.
fn env_snapshot_for(
    text: &str,
    escaped_dollars: &[usize],
    env: &Env,
    budget: &ExpansionBudget,
) -> std::sync::Arc<Env> {
    let mut snapshot = BTreeMap::new();
    for name in crate::spec::env_refs(text, escaped_dollars) {
        if snapshot.contains_key(name) {
            continue;
        }
        if let Some(value) = env.get(name) {
            let bytes = name.len().saturating_add(value.len());
            if charge_snapshot(budget, bytes) {
                snapshot.insert(name.to_string(), value.clone());
            }
        }
    }
    std::sync::Arc::new(snapshot)
}

/// Unknown-variable names referenced by `text`, without copying unrelated
/// names.
fn unknown_snapshot_for(
    text: &str,
    escaped_dollars: &[usize],
    unknown: &BTreeSet<String>,
) -> std::sync::Arc<BTreeSet<String>> {
    let names = crate::spec::env_refs(text, escaped_dollars)
        .into_iter()
        .filter(|name| unknown.contains(*name))
        .map(str::to_string)
        .collect();
    std::sync::Arc::new(names)
}

/// Explicitly unset names referenced by `text`, without copying unrelated
/// names.
fn unset_snapshot_for(
    text: &str,
    escaped_dollars: &[usize],
    unset: &BTreeSet<String>,
) -> std::sync::Arc<BTreeSet<String>> {
    let names = crate::spec::env_refs(text, escaped_dollars)
        .into_iter()
        .filter(|name| unset.contains(*name))
        .map(str::to_string)
        .collect();
    std::sync::Arc::new(names)
}

/// Recovery templates referenced by `text`, plus the bounded ownership depth
/// of the resulting snapshot.
fn template_dependencies(
    text: &str,
    escaped_dollars: &[usize],
    templates: &BTreeMap<String, Word>,
    budget: &ExpansionBudget,
) -> (Option<std::sync::Arc<BTreeMap<String, Word>>>, u8) {
    if templates.is_empty() {
        return (None, 0);
    }
    let mut dependencies = BTreeMap::new();
    let mut depth = 0u8;
    for reference in crate::spec::env_refs(text, escaped_dollars) {
        if dependencies.contains_key(reference) {
            continue;
        }
        if let Some(template) = templates.get(reference) {
            if !charge_snapshot(budget, template.text.len()) {
                continue;
            }
            let mut template = template.clone();
            if template.assignment_template_depth >= MAX_TEMPLATE_CHAIN {
                template.assignment_templates = None;
                template.assignment_template_depth = 0;
            }
            depth = depth.max(template.assignment_template_depth);
            dependencies.insert(reference.to_string(), template);
        }
    }
    if dependencies.is_empty() {
        (None, 0)
    } else {
        (
            Some(std::sync::Arc::new(dependencies)),
            depth.saturating_add(1),
        )
    }
}

type ValueSnapshot = (
    std::sync::Arc<Env>,
    std::sync::Arc<BTreeSet<String>>,
    std::sync::Arc<BTreeSet<String>>,
    Option<std::sync::Arc<BTreeMap<String, Word>>>,
    u8,
);

#[derive(Clone)]
struct SubshellState {
    env: Rc<Env>,
    exported: Rc<BTreeSet<String>>,
    changed_exports: Rc<BTreeSet<String>>,
    unknown: Rc<BTreeSet<String>>,
    unset: Rc<BTreeSet<String>>,
    shell_templates: Rc<BTreeMap<String, Word>>,
    shell_env_cache: Option<std::sync::Arc<Env>>,
}

/// Inverse change for an environment mutation in a potential background
/// AND/OR list. Keeping deltas instead of whole environment snapshots avoids
/// copying the accumulated environment on every ordinary assignment.
enum Undo {
    Env(String, Option<String>),
    Unknown(String, bool),
    Unset(String, bool),
    Template(String, Option<Word>),
    Exported(String, bool),
    Changed(String, bool),
}

#[derive(Default)]
struct UndoLog {
    entries: Vec<Undo>,
    touched: BTreeSet<(u8, String)>,
}

struct Parser {
    lx: Lexer,
    env: Rc<Env>,
    exported: Rc<BTreeSet<String>>,
    changed_exports: Rc<BTreeSet<String>>,
    shell_env_cache: Option<std::sync::Arc<Env>>,
    undo: Option<UndoLog>,
    out: Vec<Command>,
    /// The working directory is not known: a `cd` to a computed directory came
    /// before.
    cwd_unknown: bool,
}

/// Whether an issue is only a diagnostic that budget exhaustion still
/// preserved the expanded value, rather than a failure of the parse itself.
fn is_budget_diagnostic(detail: &str) -> bool {
    detail.starts_with("expanded values past ")
        || detail.starts_with("an expanded word past ")
        || detail.starts_with("shell expansion budget")
}

/// Whether a word is an option whose next argument may name an output path.
fn is_output_option(s: &str) -> bool {
    s.starts_with("--") || s.eq_ignore_ascii_case("-o") || s.eq_ignore_ascii_case("-O")
}

fn array_ref_name(word: &Word) -> Option<&str> {
    word.dynamic
        .then(|| {
            word.text
                .strip_prefix("${")
                .and_then(|t| t.strip_suffix("[@]}").or_else(|| t.strip_suffix("[*]}")))
        })
        .flatten()
}

fn is_output_path_option(flag: &str) -> bool {
    matches!(
        flag,
        "--outfile"
            | "--out-dir"
            | "--outdir"
            | "--output"
            | "--output-file"
            | "--out"
            | "--dest"
            | "--destination"
            | "-o"
            | "-O"
    )
}

fn charge_array_output_summary(budget: &ExpansionBudget, bytes: usize) -> bool {
    let used = budget.array_output_used.get();
    if used.saturating_add(bytes) > MAX_ARRAY_OUTPUT_SUMMARY_BYTES {
        return false;
    }
    budget.array_output_used.set(used.saturating_add(bytes));
    true
}

/// Collects literal output-path words from one set of array alternatives,
/// bounded by the parse-wide summary scan/retention allowance.
fn collect_array_outputs(
    words: &[Word],
    summary: &mut ArrayOutputSummary,
    budget: &ExpansionBudget,
) {
    if summary.unknown {
        return;
    }
    let mut i = 0;
    while i < words.len() {
        let word = &words[i];
        if !charge_array_output_summary(budget, word.text.len()) {
            summary.paths.clear();
            summary.unknown = true;
            return;
        }
        if let Some((flag, value)) = word.text.split_once('=')
            && is_output_path_option(flag)
        {
            if word.dynamic || value.is_empty() {
                summary.unknown = true;
            } else if summary.paths.insert(value.to_string())
                && !charge_array_output_summary(budget, value.len())
            {
                summary.paths.clear();
                summary.unknown = true;
                return;
            }
        } else if is_output_path_option(&word.text) {
            if let Some(next) = words.get(i + 1) {
                if next.dynamic || next.text.is_empty() || next.text.starts_with('-') {
                    summary.unknown = true;
                } else if !charge_array_output_summary(budget, next.text.len())
                    || (summary.paths.insert(next.text.clone())
                        && !charge_array_output_summary(budget, next.text.len()))
                {
                    summary.paths.clear();
                    summary.unknown = true;
                    return;
                }
                i += 1;
            } else {
                summary.unknown = true;
            }
        }
        if summary.unknown {
            summary.paths.clear();
            return;
        }
        i += 1;
    }
}

const KEYWORDS_SKIP: &[&str] = &[
    "then", "do", "else", "fi", "done", "esac", "in", "!", "{", "}",
];
/// A brace group does not run in a subshell, but pipeline/background stages
/// need its entry state to roll back assignments. Bound both nesting and total
/// retained snapshot entries so deeply nested groups cannot retain quadratic
/// environment copies.
const MAX_BRACE_NEST: usize = 32;
const MAX_BRACE_SNAPSHOT_WORK: usize = 262_144;

impl Parser {
    fn save_subshell_state(&self) -> SubshellState {
        SubshellState {
            env: Rc::clone(&self.env),
            exported: Rc::clone(&self.exported),
            changed_exports: Rc::clone(&self.changed_exports),
            unknown: Rc::clone(&self.lx.unknown),
            unset: Rc::clone(&self.lx.unset),
            shell_templates: Rc::clone(&self.lx.shell_templates),
            shell_env_cache: self.shell_env_cache.clone(),
        }
    }

    fn restore_subshell_state(&mut self, state: SubshellState) {
        self.env = state.env;
        self.exported = state.exported;
        self.changed_exports = state.changed_exports;
        self.lx.unknown = state.unknown;
        self.lx.unset = state.unset;
        self.lx.shell_templates = state.shell_templates;
        self.shell_env_cache = state.shell_env_cache;
    }

    fn undo_first(&mut self, kind: u8, name: &str) -> bool {
        self.undo
            .as_mut()
            .is_some_and(|log| log.touched.insert((kind, name.to_string())))
    }

    fn set_env_value(&mut self, name: String, value: Option<String>) {
        if self.undo_first(0, &name) {
            let old = self.env.get(&name).cloned();
            if let Some(log) = self.undo.as_mut() {
                log.entries.push(Undo::Env(name.clone(), old));
            }
        }
        match value {
            Some(value) => {
                Rc::make_mut(&mut self.env).insert(name, value);
            }
            None => {
                Rc::make_mut(&mut self.env).remove(&name);
            }
        }
    }

    fn set_unknown(&mut self, name: &str, present: bool) {
        if self.undo_first(1, name) {
            let old = self.lx.unknown.contains(name);
            if let Some(log) = self.undo.as_mut() {
                log.entries.push(Undo::Unknown(name.to_string(), old));
            }
        }
        if present {
            Rc::make_mut(&mut self.lx.unknown).insert(name.to_string());
        } else {
            Rc::make_mut(&mut self.lx.unknown).remove(name);
        }
    }

    fn set_unset(&mut self, name: &str, present: bool) {
        if self.undo_first(2, name) {
            let old = self.lx.unset.contains(name);
            if let Some(log) = self.undo.as_mut() {
                log.entries.push(Undo::Unset(name.to_string(), old));
            }
        }
        if present {
            Rc::make_mut(&mut self.lx.unset).insert(name.to_string());
        } else {
            Rc::make_mut(&mut self.lx.unset).remove(name);
        }
    }

    fn set_template(&mut self, name: String, value: Option<Word>) {
        if self.undo_first(3, &name) {
            let old = self.lx.shell_templates.get(&name).cloned();
            if let Some(log) = self.undo.as_mut() {
                log.entries.push(Undo::Template(name.clone(), old));
            }
        }
        match value {
            Some(value) => {
                Rc::make_mut(&mut self.lx.shell_templates).insert(name, value);
            }
            None => {
                Rc::make_mut(&mut self.lx.shell_templates).remove(&name);
            }
        }
    }

    fn set_exported(&mut self, name: &str, present: bool) -> bool {
        let old = self.exported.contains(name);
        if self.undo_first(4, name)
            && let Some(log) = self.undo.as_mut()
        {
            log.entries.push(Undo::Exported(name.to_string(), old));
        }
        if present {
            Rc::make_mut(&mut self.exported).insert(name.to_string());
        } else {
            Rc::make_mut(&mut self.exported).remove(name);
        }
        old
    }

    fn set_changed_export(&mut self, name: &str, present: bool) {
        if self.undo_first(5, name) {
            let old = self.changed_exports.contains(name);
            if let Some(log) = self.undo.as_mut() {
                log.entries.push(Undo::Changed(name.to_string(), old));
            }
        }
        if present {
            Rc::make_mut(&mut self.changed_exports).insert(name.to_string());
        } else {
            Rc::make_mut(&mut self.changed_exports).remove(name);
        }
    }

    fn rollback_undo(&mut self, log: Vec<Undo>) {
        for entry in log.into_iter().rev() {
            match entry {
                Undo::Env(name, value) => match value {
                    Some(value) => {
                        Rc::make_mut(&mut self.env).insert(name, value);
                    }
                    None => {
                        Rc::make_mut(&mut self.env).remove(&name);
                    }
                },
                Undo::Unknown(name, present) => {
                    if present {
                        Rc::make_mut(&mut self.lx.unknown).insert(name);
                    } else {
                        Rc::make_mut(&mut self.lx.unknown).remove(&name);
                    }
                }
                Undo::Unset(name, present) => {
                    if present {
                        Rc::make_mut(&mut self.lx.unset).insert(name);
                    } else {
                        Rc::make_mut(&mut self.lx.unset).remove(&name);
                    }
                }
                Undo::Template(name, value) => match value {
                    Some(value) => {
                        Rc::make_mut(&mut self.lx.shell_templates).insert(name, value);
                    }
                    None => {
                        Rc::make_mut(&mut self.lx.shell_templates).remove(&name);
                    }
                },
                Undo::Exported(name, present) => {
                    if present {
                        Rc::make_mut(&mut self.exported).insert(name);
                    } else {
                        Rc::make_mut(&mut self.exported).remove(&name);
                    }
                }
                Undo::Changed(name, present) => {
                    if present {
                        Rc::make_mut(&mut self.changed_exports).insert(name);
                    } else {
                        Rc::make_mut(&mut self.changed_exports).remove(&name);
                    }
                }
            }
        }
    }

    /// Parses a list until EOF or (at depth > 0) a closing paren.
    fn list(&mut self, cwd: &mut PathBuf, stack: &mut Vec<PathBuf>, depth: usize) {
        let mut cur = Command {
            cwd: cwd.clone(),
            ..Default::default()
        };
        let mut start: Option<usize> = None;
        let mut end = 0usize;
        let mut pending_redir: Option<String> = None;
        // Words to skip until the next separator (`for x in …`).
        let mut skip_to_sep = false;
        let mut in_case = false;
        // Inside `[[ … ]]`: `&&`, `||`, `<`, `>` and parentheses are operators of the
        // test, not of the shell, so its words stay one command.
        let mut in_test = false;
        let mut after_op = false;
        let mut brace_depth = 0usize;
        let mut brace_snapshot_work = 0usize;
        let mut brace_budget_reported = false;
        let mut brace_states: Vec<Option<SubshellState>> = Vec::new();
        let mut closed_brace_state: Option<SubshellState> = None;
        let mut pipeline_bases: Vec<(usize, SubshellState)> = Vec::new();
        loop {
            self.lx.redirect_target = pending_redir.is_some();
            self.lx.output_option_value =
                cur.argv.last().is_some_and(|w| is_output_option(&w.text));
            let tok = self.lx.next(&self.env);
            if in_test {
                let was_op = std::mem::replace(&mut after_op, matches!(tok, Tok::Op(..)));
                match &tok {
                    Tok::Op(..) | Tok::LParen(_) | Tok::RParen(_) | Tok::Redir(..) => continue,
                    Tok::ProcSubst(_) => {}
                    // A line break continues the test only after `&&` or `||`.
                    Tok::Sep(_) if was_op => continue,
                    Tok::Sep(_) | Tok::Eof => in_test = false,
                    Tok::Word { word, bare, .. } => {
                        if *bare && word.text == "]]" {
                            in_test = false;
                        }
                    }
                }
            }
            match tok {
                Tok::Eof => {
                    self.undo = None;
                    self.finish(&mut cur, cwd, stack, start, end, Connector::Seq);
                    while let Some((_, base)) = pipeline_bases.pop() {
                        self.restore_subshell_state(base);
                    }
                    if depth > 0 {
                        self.lx.issue("unbalanced parentheses");
                    }
                    return;
                }
                Tok::RParen(_) if in_case => {}
                Tok::RParen(_) if depth > 0 => {
                    self.undo = None;
                    self.finish(&mut cur, cwd, stack, start, end, Connector::Seq);
                    while let Some((_, base)) = pipeline_bases.pop() {
                        self.restore_subshell_state(base);
                    }
                    return;
                }
                Tok::RParen(_) => self.lx.issue("unbalanced parentheses"),
                Tok::LParen(p) => {
                    if !cur.argv.is_empty() {
                        // `name() { …; }`: a function definition.
                        self.lx.issue("function definition");
                        cur.argv.clear();
                        start = None;
                        continue;
                    }
                    let _ = p;
                    if depth >= MAX_NEST {
                        self.lx.issue("nesting too deep");
                        continue;
                    }
                    // Subshell: its cwd, environment, and unset state don't leak.
                    let mut sub_cwd = cwd.clone();
                    let mut sub_stack = stack.clone();
                    let unknown = self.cwd_unknown;
                    let state = self.save_subshell_state();
                    let undo = self.undo.take();
                    self.list(&mut sub_cwd, &mut sub_stack, depth + 1);
                    self.undo = undo;
                    self.restore_subshell_state(state);
                    self.cwd_unknown = unknown;
                }
                Tok::Sep(_) => {
                    skip_to_sep = false;
                    self.undo = None;
                    self.finish(&mut cur, cwd, stack, start, end, Connector::Seq);
                    if pipeline_bases
                        .last()
                        .is_some_and(|(d, _)| *d == brace_depth)
                        && let Some((_, base)) = pipeline_bases.pop()
                    {
                        self.restore_subshell_state(base);
                    }
                    closed_brace_state = None;
                    start = None;
                }
                Tok::Op(c, _) => {
                    skip_to_sep = false;
                    let pipeline_at_scope = pipeline_bases
                        .last()
                        .is_some_and(|(d, _)| *d == brace_depth);
                    let pipe_base = if c == Connector::Pipe && !pipeline_at_scope {
                        Some(
                            closed_brace_state
                                .take()
                                .unwrap_or_else(|| self.save_subshell_state()),
                        )
                    } else {
                        None
                    };
                    let background_base = if c == Connector::Background && !pipeline_at_scope {
                        Some(
                            closed_brace_state
                                .take()
                                .unwrap_or_else(|| self.save_subshell_state()),
                        )
                    } else {
                        None
                    };
                    match c {
                        Connector::And | Connector::Or | Connector::Background => {
                            if self.undo.is_none() {
                                self.undo = Some(UndoLog::default());
                            }
                        }
                        Connector::Pipe => {}
                        Connector::Seq => self.undo = None,
                    }
                    self.finish(&mut cur, cwd, stack, start, end, c);
                    if c == Connector::Pipe {
                        if let Some(base) = pipe_base {
                            pipeline_bases.push((brace_depth, base.clone()));
                            self.restore_subshell_state(base);
                        } else if let Some((_, base)) = pipeline_bases.last() {
                            self.restore_subshell_state(base.clone());
                        }
                    } else if c == Connector::Background {
                        if let Some(base) = background_base {
                            self.restore_subshell_state(base);
                        } else if pipeline_at_scope && let Some((_, base)) = pipeline_bases.pop() {
                            self.restore_subshell_state(base);
                        }
                    } else if pipeline_at_scope && let Some((_, base)) = pipeline_bases.pop() {
                        self.restore_subshell_state(base);
                    }
                    if c == Connector::Background
                        && let Some(log) = self.undo.take()
                    {
                        self.rollback_undo(log.entries);
                    }
                    closed_brace_state = None;
                    start = None;
                }
                Tok::Redir(op, p) => {
                    start.get_or_insert(p);
                    pending_redir = Some(op);
                }
                Tok::ProcSubst(p) => {
                    // `cmd <(other)`, `done < <(other)`: `other` runs, and the word is
                    // the name of a pipe (never a file of the repository).
                    start.get_or_insert(p);
                    let redirected = pending_redir.take().is_some();
                    if depth >= MAX_NEST {
                        self.lx.issue("nesting too deep");
                        continue;
                    }
                    let mut sub_cwd = cwd.clone();
                    let mut sub_stack = stack.clone();
                    let unknown = self.cwd_unknown;
                    let state = self.save_subshell_state();
                    let undo = self.undo.take();
                    self.list(&mut sub_cwd, &mut sub_stack, depth + 1);
                    self.undo = undo;
                    self.restore_subshell_state(state);
                    self.cwd_unknown = unknown;
                    if !redirected && !cur.argv.is_empty() {
                        let mut w = Word::lit("<(…)");
                        w.dynamic = true;
                        cur.argv.push(w);
                    }
                }
                Tok::Word {
                    word,
                    assign,
                    start: s,
                    end: e,
                    bare,
                } => {
                    if let Some(op) = pending_redir.take() {
                        // `2>&1`-style: the word after `>&` is a descriptor.
                        let mut target = word;
                        if op.ends_with('&') {
                            target.text = format!("&{}", target.text);
                            for p in &mut target.escaped_dollars {
                                *p += 1;
                            }
                        }
                        if op.contains('>')
                            && !op.contains('<')
                            && target.dynamic
                            && (self.lx.budget.exhausted.get()
                                || target.text.contains(":-")
                                || target.text.contains("__TURBO_TRACE_UNKNOWN")
                                || target.text.contains("$(")
                                || target.text.contains('`'))
                        {
                            // A capped, default-ambiguous, or explicitly
                            // unresolved output redirect may name generated
                            // files whose consumer links must stay conservative.
                            cur.possible_outputs_unknown = true;
                        }
                        cur.redirects.push(Redirect {
                            op: op.trim_end_matches('&').to_string(),
                            target,
                        });
                        end = e;
                        continue;
                    }
                    if in_case {
                        if bare && word.text == "esac" {
                            in_case = false;
                        }
                        continue;
                    }
                    if skip_to_sep {
                        continue;
                    }
                    // `"${NAME[@]}"`: the words of the array, when it was assigned as a
                    // literal (`cmd=(tool --flag); "${cmd[@]}" file`).
                    let mut array_truncated = false;
                    let mut array_summary_applied = false;
                    if assign.is_none()
                        && let Some((mut alts, truncated)) = self.array_expansion(&word)
                    {
                        array_truncated = truncated;
                        if truncated {
                            array_summary_applied = true;
                            if let Some(name) = array_ref_name(&word)
                                && let Some(summary) = self.lx.array_outputs.get(name).cloned()
                            {
                                cur.possible_outputs
                                    .extend(summary.paths.into_iter().map(Word::lit));
                            }
                            // Any dropped alternative may contain an
                            // unsummarized writer.
                            cur.possible_outputs_unknown = true;
                        }
                        if (alts.len() == 1 || cur.argv.is_empty())
                            && let Some(last) = alts.pop()
                        {
                            // An array given several literals, expanded as the command: the
                            // last one takes the arguments that follow, the others run too.
                            for argv in alts {
                                let text = argv
                                    .iter()
                                    .map(|w| w.text.as_str())
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                self.out.push(Command {
                                    argv,
                                    cwd: cwd.clone(),
                                    cwd_computed: self.cwd_unknown,
                                    text,
                                    ..Default::default()
                                });
                            }
                            start.get_or_insert(s);
                            end = e;
                            cur.argv.extend(last);
                            continue;
                        }
                    }
                    if !array_summary_applied
                        && assign.is_none()
                        && let Some(name) = array_ref_name(&word)
                        && let Some(summary) = self.lx.array_outputs.get(name).cloned()
                    {
                        cur.possible_outputs
                            .extend(summary.paths.into_iter().map(Word::lit));
                        if summary.unknown || (array_truncated && cur.possible_outputs.is_empty()) {
                            cur.possible_outputs_unknown = true;
                        }
                    } else if array_truncated && !array_summary_applied {
                        cur.possible_outputs_unknown = true;
                    }
                    let at_cmd_start = cur.argv.is_empty();
                    if at_cmd_start && bare {
                        let t = word.text.as_str();
                        match t {
                            "if" | "elif" | "while" | "until" => {
                                self.lx.issue(format!("conditional or loop `{t}`"));
                                continue;
                            }
                            "for" | "select" => {
                                self.lx.issue(format!("loop `{t}`"));
                                skip_to_sep = true;
                                continue;
                            }
                            "case" => {
                                self.lx.issue("conditional `case`");
                                in_case = true;
                                continue;
                            }
                            "function" => {
                                self.lx.issue("function definition");
                                skip_to_sep = true;
                                continue;
                            }
                            "{" => {
                                brace_depth += 1;
                                let entries = self
                                    .env
                                    .len()
                                    .saturating_add(self.exported.len())
                                    .saturating_add(self.changed_exports.len())
                                    .saturating_add(self.lx.unknown.len())
                                    .saturating_add(self.lx.unset.len())
                                    .saturating_add(self.lx.shell_templates.len());
                                let next_work = brace_snapshot_work.saturating_add(entries);
                                if brace_depth > MAX_BRACE_NEST
                                    || next_work > MAX_BRACE_SNAPSHOT_WORK
                                {
                                    if !brace_budget_reported {
                                        self.lx.issue("shell brace snapshot budget exhausted");
                                        brace_budget_reported = true;
                                    }
                                    self.lx.budget.exhausted.set(true);
                                    brace_states.push(None);
                                } else {
                                    brace_snapshot_work = next_work;
                                    brace_states.push(Some(self.save_subshell_state()));
                                }
                                closed_brace_state = None;
                                continue;
                            }
                            "}" => {
                                if brace_depth > 0 {
                                    brace_depth -= 1;
                                    closed_brace_state = brace_states.pop().flatten();
                                }
                                continue;
                            }
                            _ if KEYWORDS_SKIP.contains(&t) => continue,
                            "[[" => in_test = true,
                            _ => {}
                        }
                    }
                    // `NAME=value` prefixes; the value may be quoted (`NODE_OPTIONS='--x y' tsc`).
                    if at_cmd_start && let Some((name, val)) = assign {
                        start.get_or_insert(s);
                        end = e;
                        cur.assigns.push((name, val));
                        continue;
                    }
                    start.get_or_insert(s);
                    end = e;
                    cur.argv.push(word);
                }
            }
        }
    }

    /// The literals `word` may expand to when it is exactly `${NAME[@]}` (or
    /// `[*]`) of an array whose literals are known and not empty. The flag is
    /// true when the copy budget truncated the alternatives.
    fn array_expansion(&mut self, word: &Word) -> Option<(Vec<Vec<Word>>, bool)> {
        if !word.dynamic {
            return None;
        }
        let name = array_ref_name(word)?;
        let alts = self.lx.arrays.get(name)?.as_ref()?;
        if alts.is_empty() || !alts.iter().all(|a| !a.is_empty()) {
            return None;
        }
        let mut out = Vec::new();
        let mut truncated = false;
        for alt in alts {
            let bytes: usize = alt
                .iter()
                .map(|word| word.text.len())
                .fold(0usize, usize::saturating_add);
            let used = self.lx.budget.array_expanded.get();
            if used.saturating_add(bytes) > MAX_ARRAY_EXPANSION_BYTES {
                truncated = true;
                break;
            }
            self.lx
                .budget
                .array_expanded
                .set(used.saturating_add(bytes));
            out.push(alt.clone());
        }
        if truncated {
            self.lx.issue("shell array expansion budget exhausted");
            self.lx.budget.exhausted.set(true);
        }
        Some((out, truncated))
    }

    /// Snapshot only the state referenced by one dynamic value, using the
    /// pre-command environment, unknown set, and template map.
    fn snapshot_value(&self, value: &Word) -> ValueSnapshot {
        let env = env_snapshot_for(
            &value.text,
            &value.escaped_dollars,
            &self.env,
            &self.lx.budget,
        );
        let unknown = unknown_snapshot_for(&value.text, &value.escaped_dollars, &self.lx.unknown);
        let unset = unset_snapshot_for(&value.text, &value.escaped_dollars, &self.lx.unset);
        let (templates, depth) = template_dependencies(
            &value.text,
            &value.escaped_dollars,
            &self.lx.shell_templates,
            &self.lx.budget,
        );
        (env, unknown, unset, templates, depth)
    }

    /// Keeps a dynamic assignment as a recovery template for inline shell
    /// parsing. Array literals are not command text and are skipped.
    fn remember_template(&mut self, name: String, value: &Word, snapshot: ValueSnapshot) {
        if value.text.starts_with('(') && value.text.ends_with(')') {
            self.set_template(name, None);
            return;
        }
        let (env, unknown, unset, templates, depth) = snapshot;
        let mut template = value.clone();
        template.dynamic = true;
        template.assignment_env = Some(env);
        template.assignment_unknown = Some(unknown);
        template.assignment_unset = Some(unset);
        template.assignment_templates = templates;
        template.assignment_template_depth = depth;
        self.set_template(name, Some(template));
    }

    /// Snapshot only the environment variables referenced by a command's
    /// dynamic words. Reuses a cached sparse snapshot when all referenced
    /// values are unchanged, so repeated commands do not re-copy or re-charge
    /// an unchanged large command value.
    fn shell_env_snapshot(&mut self, words: &[&Word]) -> std::sync::Arc<Env> {
        let mut names = BTreeSet::new();
        for w in words {
            for name in crate::spec::env_refs(&w.text, &w.escaped_dollars) {
                names.insert(name.to_string());
            }
        }
        if let Some(cached) = &self.shell_env_cache
            && names
                .iter()
                .all(|name| self.env.get(name) == cached.get(name))
        {
            return std::sync::Arc::clone(cached);
        }
        let mut snapshot = BTreeMap::new();
        for name in &names {
            if let Some(value) = self.env.get(name) {
                let bytes = name.len().saturating_add(value.len());
                if charge_command_snapshot(&self.lx.budget, bytes) {
                    snapshot.insert(name.clone(), value.clone());
                }
            }
        }
        let snapshot = if snapshot.is_empty() {
            empty_env()
        } else {
            std::sync::Arc::new(snapshot)
        };
        self.shell_env_cache = Some(std::sync::Arc::clone(&snapshot));
        snapshot
    }

    /// Completes the current command: handles builtins that change state, or
    /// pushes it.
    fn finish(
        &mut self,
        cur: &mut Command,
        cwd: &mut PathBuf,
        stack: &mut Vec<PathBuf>,
        start: Option<usize>,
        end: usize,
        next: Connector,
    ) {
        let mut c = std::mem::take(cur);
        cur.cwd = cwd.clone();
        if c.argv.is_empty() && c.redirects.is_empty() {
            // Bare assignments update the environment.
            let snapshots: Vec<_> = c
                .assigns
                .iter()
                .map(|(_, v)| v.dynamic.then(|| self.snapshot_value(v)))
                .collect();
            for ((k, v), snapshot) in c.assigns.into_iter().zip(snapshots) {
                if self.exported.contains(&k) {
                    self.set_changed_export(&k, true);
                }
                if v.dynamic {
                    if let Some(snapshot) = snapshot {
                        self.remember_template(k.clone(), &v, snapshot);
                    }
                    self.set_env_value(k.clone(), None);
                    self.set_unknown(&k, true);
                    self.set_unset(&k, false);
                } else {
                    self.set_template(k.clone(), None);
                    self.set_unknown(&k, false);
                    self.set_unset(&k, false);
                    self.set_env_value(k, Some(v.text));
                }
            }
            return;
        }
        c.next = next;
        c.cwd_computed = self.cwd_unknown;
        c.text = start.map(|s| self.lx.text(s, end)).unwrap_or_default();
        if self.lx.budget.exhausted.get()
            && c.argv.iter().any(|w| w.dynamic)
            && c.possible_outputs.is_empty()
        {
            // A cap prevented recovering a computed command; fail closed for
            // consumers of files it could generate.
            c.possible_outputs_unknown = true;
        }
        let prog = c.program().unwrap_or("").to_string();
        let shell_prog = matches!(
            prog.rsplit('/').next().unwrap_or(""),
            "sh" | "bash" | "dash" | "zsh" | "ksh" | "ash"
        );
        if c.argv.iter().any(|w| w.dynamic) || shell_prog {
            if c.argv.iter().any(|w| w.dynamic) {
                let dynamic_words: Vec<&Word> = c.argv.iter().filter(|w| w.dynamic).collect();
                let env = self.shell_env_snapshot(&dynamic_words);
                let mut unknown = BTreeSet::new();
                let mut unset = BTreeSet::new();
                let mut templates = BTreeMap::new();
                for w in c.argv.iter().filter(|w| w.dynamic) {
                    for name in crate::spec::env_refs(&w.text, &w.escaped_dollars) {
                        if self.lx.unknown.contains(name) {
                            unknown.insert(name.to_string());
                        }
                        if self.lx.unset.contains(name) {
                            unset.insert(name.to_string());
                        }
                        if let Some(template) = self.lx.shell_templates.get(name)
                            && !templates.contains_key(name)
                            && charge_snapshot(&self.lx.budget, template.text.len())
                        {
                            templates.insert(name.to_string(), template.clone());
                        }
                    }
                }
                c.shell_env = Some(env);
                c.shell_recovery = Box::new(ShellRecovery {
                    unknown,
                    unset,
                    templates,
                });
            }
            let mut exports = BTreeMap::new();
            for name in self.changed_exports.iter() {
                if !self.exported.contains(name) {
                    // A name unset or reassigned without `export` must not leak
                    // its later local value into the child environment.
                    exports.insert(name.clone(), None);
                    continue;
                }
                let value = self.env.get(name).cloned();
                if let Some(value) = &value
                    && !charge_snapshot(&self.lx.budget, value.len())
                {
                    exports.insert(name.clone(), None);
                    continue;
                }
                exports.insert(name.clone(), value);
            }
            if !exports.is_empty() {
                c.shell_exports = Some(exports);
            }
        }
        match prog.as_str() {
            "cd" | "pushd" => {
                let arg = c.argv.iter().skip(1).find(|w| !w.text.starts_with('-'));
                match arg {
                    Some(w) if w.is_static() && !w.glob => {
                        if prog == "pushd" {
                            stack.push(cwd.clone());
                        }
                        if Path::new(&w.text).is_absolute() {
                            self.cwd_unknown = false;
                        }
                        *cwd = fsx::join(cwd, &w.text);
                    }
                    Some(w) => {
                        self.cwd_unknown = true;
                        self.lx
                            .issue(format!("`{prog}` to a computed directory `{}`", w.text))
                    }
                    None => self.lx.issue(format!("`{prog}` without a directory")),
                }
                cur.cwd = cwd.clone();
            }
            "popd" => {
                match stack.pop() {
                    Some(d) => *cwd = d,
                    None => self.lx.issue("`popd` with an empty stack"),
                }
                cur.cwd = cwd.clone();
            }
            "export" => {
                let prepared: Vec<_> = c
                    .argv
                    .iter()
                    .skip(1)
                    .map(|w| {
                        if !w.dynamic {
                            return None;
                        }
                        let (_, v) = w.text.split_once('=')?;
                        let value_start = w.text.len() - v.len();
                        let mut value = Word::lit(v);
                        value.dynamic = true;
                        value.explicit = w.explicit;
                        value.glob = w.glob;
                        value.escaped_dollars = w
                            .escaped_dollars
                            .iter()
                            .filter_map(|p| p.checked_sub(value_start))
                            .collect();
                        let snapshot = self.snapshot_value(&value);
                        Some((value, snapshot))
                    })
                    .collect();
                for (w, prep) in c.argv.iter().skip(1).zip(prepared) {
                    if let Some((k, v)) = w.text.split_once('=') {
                        if w.dynamic {
                            if let Some((value, snapshot)) = prep {
                                self.remember_template(k.to_string(), &value, snapshot);
                            }
                            self.set_env_value(k.to_string(), None);
                            self.set_unknown(k, true);
                            self.set_unset(k, false);
                        } else {
                            self.set_template(k.to_string(), None);
                            self.set_env_value(k.to_string(), Some(v.to_string()));
                            self.set_unknown(k, false);
                            self.set_unset(k, false);
                        }
                        self.set_exported(k, true);
                        self.set_changed_export(k, true);
                    } else if w.is_static() && !w.text.starts_with('-') {
                        self.set_exported(&w.text, true);
                        if self.env.contains_key(&w.text) {
                            self.set_changed_export(&w.text, true);
                        }
                    }
                }
            }
            "unset" => {
                let mut vars = false;
                let mut funcs = false;
                let mut options = true;
                let mut names = Vec::new();
                for w in c.argv.iter().skip(1) {
                    if options && w.is_static() && w.text == "--" {
                        options = false;
                        continue;
                    }
                    if options && w.is_static() && w.text.starts_with('-') && w.text.len() > 1 {
                        for ch in w.text[1..].chars() {
                            match ch {
                                'f' => funcs = true,
                                'v' => vars = true,
                                _ => {}
                            }
                        }
                        continue;
                    }
                    if w.is_static() {
                        names.push(w.text.clone());
                    }
                }
                if vars || !funcs {
                    for name in names {
                        self.set_env_value(name.clone(), None);
                        self.set_unknown(&name, false);
                        self.set_template(name.clone(), None);
                        self.set_unset(&name, true);
                        if self.set_exported(&name, false) {
                            self.set_changed_export(&name, true);
                        }
                    }
                }
            }
            "set" | "true" | ":" | "shopt" | "trap" | "return" | "exit" => {}
            "eval" => self.lx.issue("`eval`"),
            "source" | "." => {
                self.lx.issue(format!("`{prog}` of a shell file"));
                self.out.push(c);
            }
            _ => self.out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Parsed {
        parse(s, Path::new("/r/pkg"), &Env::new())
    }

    fn argv(c: &Command) -> Vec<&str> {
        c.argv.iter().map(|w| w.text.as_str()).collect()
    }

    #[test]
    fn lists_and_quotes() {
        let r = p(r#"tsc -p "tsconfig build.json" && echo 'a b' || x\ y; c | d"#);
        assert_eq!(r.commands.len(), 5);
        assert_eq!(argv(&r.commands[0]), ["tsc", "-p", "tsconfig build.json"]);
        assert_eq!(r.commands[0].next, Connector::And);
        assert_eq!(argv(&r.commands[1]), ["echo", "a b"]);
        assert_eq!(r.commands[1].next, Connector::Or);
        assert_eq!(argv(&r.commands[2]), ["x y"]);
        assert_eq!(r.commands[3].next, Connector::Pipe);
        assert!(r.uncertainties.is_empty());
        assert_eq!(r.commands[0].text, r#"tsc -p "tsconfig build.json""#);
    }

    #[test]
    fn quoted_assignment_values() {
        let r = p("NODE_OPTIONS='--max-old-space-size=8192' A=\"x y\" tsc --noEmit");
        let c = &r.commands[0];
        assert_eq!(c.program_name(), Some("tsc"));
        assert_eq!(c.assigns[0].1.text, "--max-old-space-size=8192");
        assert_eq!(c.assigns[1].1.text, "x y");
        // A quoted assignment-looking word after the program is an argument.
        let r = p("env 'A=b' tsc");
        assert_eq!(r.commands[0].argv.len(), 3);
    }

    #[test]
    fn assigns_and_env() {
        let mut env = Env::new();
        env.insert("OUT".into(), "dist".into());
        let r = parse(
            "NODE_ENV=production A=$OUT node build.js ${OUT}/x $MISSING",
            Path::new("/r"),
            &env,
        );
        let c = &r.commands[0];
        assert_eq!(c.assigns[0].0, "NODE_ENV");
        assert_eq!(c.assigns[1].1.text, "dist");
        assert_eq!(argv(c), ["node", "build.js", "dist/x", "$MISSING"]);
        assert!(c.argv[3].dynamic);
        assert_eq!(r.uncertainties.len(), 1);
        // Bare assignments carry over.
        let r = p("X=lib; tsc --outDir $X");
        assert_eq!(argv(&r.commands[0]), ["tsc", "--outDir", "lib"]);
    }

    #[test]
    fn cd_tracking() {
        let r = p("cd packages/a && tsc && (cd ../b && make) && pwd");
        assert_eq!(r.commands[0].cwd, PathBuf::from("/r/pkg/packages/a"));
        assert_eq!(r.commands[1].cwd, PathBuf::from("/r/pkg/packages/b"));
        assert_eq!(r.commands[2].cwd, PathBuf::from("/r/pkg/packages/a"));
        assert_eq!(r.final_cwd, PathBuf::from("/r/pkg/packages/a"));
    }

    #[test]
    fn redirections() {
        let r = p("node gen.js < in.json > out.ts 2>/dev/null 2>&1 >> log.txt");
        let c = &r.commands[0];
        assert_eq!(argv(c), ["node", "gen.js"]);
        let rs: Vec<_> = c
            .redirects
            .iter()
            .map(|r| (r.op.as_str(), r.target.text.as_str()))
            .collect();
        assert_eq!(
            rs,
            [
                ("<", "in.json"),
                (">", "out.ts"),
                ("2>", "/dev/null"),
                ("2>", "&1"),
                (">>", "log.txt")
            ]
        );
    }

    #[test]
    fn unsupported() {
        let r = p("for f in *.ts; do tsc $f; done");
        assert_eq!(argv(&r.commands[0]), ["tsc", "$f"]);
        assert!(!r.uncertainties.is_empty());
        let r = p("echo $(git rev-parse HEAD) `date`");
        assert!(r.commands[0].argv[1].dynamic);
        assert!(r.commands[0].argv[2].dynamic);
        assert_eq!(r.uncertainties.len(), 2);
        let r = p("if [ -f x ]; then a; else b; fi");
        let progs: Vec<_> = r.commands.iter().filter_map(|c| c.program()).collect();
        assert_eq!(progs, ["[", "a", "b"]);
        let r = p("eval $X");
        assert!(r.commands.is_empty());
        let r = p("case $x in a) foo;; esac; bar");
        assert_eq!(r.commands.len(), 1);
        let r = p("f() { a; }; f");
        assert!(
            r.uncertainties
                .iter()
                .any(|u| u.detail.contains("function"))
        );
    }

    /// An array literal is one assignment: its elements, on one line or
    /// several, are words, never commands; an append and an element
    /// assignment are assignments too.
    #[test]
    fn arrays_and_appends_are_assignments() {
        let r =
            p("dirs=(\n  \"node_modules/\"\n  \".git/\" # it's metadata\n  dist/\n)\nrun ./a.sh");
        let progs: Vec<_> = r.commands.iter().filter_map(|c| c.program()).collect();
        assert_eq!(progs, ["run"]);
        let r = p("failed+=(\"$svc: has no src/ directory\")\nlist+=(\"$DIR/x-${id}\"); next");
        let progs: Vec<_> = r.commands.iter().filter_map(|c| c.program()).collect();
        assert_eq!(progs, ["next"]);
        let r = p("msg+=$'\\n'\"  - <$URL/$ws/x|$label>\"\nm[1]=a/b\nnext");
        let progs: Vec<_> = r.commands.iter().filter_map(|c| c.program()).collect();
        assert_eq!(progs, ["next"]);
        // The variable no longer has a value the parser knows.
        let r = p("X=lib; X+=/sub; tsc --outDir $X");
        assert!(r.commands[0].argv[2].dynamic);
    }

    /// A command kept in an array runs where the array is expanded.
    #[test]
    fn an_array_expands_to_its_words() {
        let r = p(
            "local cmd=(\n  gotestsum\n  --format testdox\n  --\n  \"$1\"\n)\n\"${cmd[@]}\" ./pkg"
        );
        let c = r.commands.last().unwrap();
        assert_eq!(
            argv(c),
            ["gotestsum", "--format", "testdox", "--", "$1", "./pkg"]
        );
        assert!(c.argv[4].dynamic);
        // An append may be conditional: as an argument the array is then not known.
        let r = p("args=(-t x); args+=(--build-arg \"A=1\")\ndocker build \"${args[@]}\" .");
        assert_eq!(argv(&r.commands[0]), ["docker", "build", "${args[@]}", "."]);
        let r = p("args=(-t x)\ndocker build \"${args[@]}\" .");
        assert_eq!(argv(&r.commands[0]), ["docker", "build", "-t", "x", "."]);
        // Branches give the name different commands: each one runs.
        let r = p(
            "if x; then fmt=(pnpm exec oxfmt); else fmt=(pnpm dlx \"oxfmt@$v\"); \
             fi\n\"${fmt[@]}\" --write a.yaml",
        );
        let got: Vec<Vec<&str>> = r.commands.iter().map(argv).collect();
        assert_eq!(
            got[1..],
            [
                vec!["pnpm", "exec", "oxfmt"],
                vec!["pnpm", "dlx", "oxfmt@$v", "--write", "a.yaml"]
            ]
        );
        // Not known: an element assignment, an append to an array that was never
        // assigned.
        let r = p("a=(x y); a[0]=z; b+=(q)\nrun \"${a[@]}\" \"${b[@]}\"");
        let c = &r.commands[0];
        assert_eq!(argv(c), ["run", "${a[@]}", "${b[@]}"]);
        assert!(c.argv[1].dynamic && c.argv[2].dynamic);
    }

    /// `<(cmd)` runs `cmd`; it is no function definition and no redirection
    /// from a file.
    #[test]
    fn process_substitution_runs_its_command() {
        let r = p("read -r a b < <(awk '\n  /^## / { n++ }\n  END { print n }\n' \"$f\")\nnext");
        let got: Vec<Vec<&str>> = r.commands.iter().map(argv).collect();
        assert_eq!(got[0][0], "awk");
        assert_eq!(got[1], ["read", "-r", "a", "b"]);
        assert!(r.commands[1].redirects.is_empty());
        assert_eq!(got[2], ["next"]);
        let r = p("diff <(sort a.txt) <(sort b.txt) > out.txt");
        let got: Vec<Vec<&str>> = r.commands.iter().map(argv).collect();
        assert_eq!(
            got,
            [
                vec!["sort", "a.txt"],
                vec!["sort", "b.txt"],
                vec!["diff", "<(…)", "<(…)"]
            ]
        );
        let r = p("while read -r f; do x \"$f\"; done < <(find . -name '*.tf')\nnext");
        let progs: Vec<_> = r.commands.iter().filter_map(|c| c.program()).collect();
        assert_eq!(progs, ["read", "x", "find", "next"]);
    }

    #[test]
    fn ansi_c_quoting() {
        let r = p("printf $'a\\tb\\n' x");
        assert_eq!(argv(&r.commands[0]), ["printf", "a\tb\n", "x"]);
        // Inside double quotes `$'` is a dollar sign and a quote.
        let r = p("echo \"cost: $'5'\" y");
        assert_eq!(argv(&r.commands[0]), ["echo", "cost: $'5'", "y"]);
    }

    /// `[[ … ]]` is one command: `&&`, `||`, `<` and parentheses inside it
    /// belong to the test.
    #[test]
    fn double_bracket_test_is_one_command() {
        let r = p("if [[ \"${A:-}\" == 1 && \"${PWD##*/}\" == site ]]; then exit 0; fi\nnext");
        let progs: Vec<_> = r.commands.iter().filter_map(|c| c.program()).collect();
        assert_eq!(progs, ["[[", "next"]);
        let r = p("[[ \"$f\" =~ ^[0-9]{14}_(.+)$ ]] && a/b.sh || c");
        let progs: Vec<_> = r.commands.iter().filter_map(|c| c.program()).collect();
        assert_eq!(progs, ["[[", "a/b.sh", "c"]);
        let r = p("[[ -n $a ||\n  -n $b ]]\nnext");
        let progs: Vec<_> = r.commands.iter().filter_map(|c| c.program()).collect();
        assert_eq!(progs, ["[[", "next"]);
        // An unterminated test ends at the line.
        let r = p("[[ -n $a\nnext x");
        assert_eq!(r.commands.len(), 2);
    }

    /// A substitution that derives a directory from a known absolute one has a
    /// value.
    #[test]
    fn directory_substitutions_are_evaluated() {
        let mut env = Env::new();
        env.insert("HERE".into(), "/r/pkg/scripts".into());
        let q = |s: &str| parse(s, Path::new("/r/pkg"), &env);
        let r = q(
            "ROOT=\"$(cd \"$HERE/..\" && pwd)\"\ndocker build -f \"$ROOT/c/Dockerfile\" \"$ROOT\"",
        );
        assert_eq!(
            argv(&r.commands[0]),
            ["docker", "build", "-f", "/r/pkg/c/Dockerfile", "/r/pkg"]
        );
        assert!(r.uncertainties.is_empty(), "{:?}", r.uncertainties);
        let r = q(
            "A=$(cd -- \"$HERE/../..\" >/dev/null 2>&1; pwd -P); B=$(dirname \"$HERE\"); x $A $B",
        );
        assert_eq!(argv(&r.commands[0]), ["x", "/r", "/r/pkg"]);
        // Not evaluated: a relative directory (the substitution's working directory is
        // not known here), an unknown one, and any other command.
        for s in [
            "x $(cd .. && pwd)",
            "x $(cd \"$NOPE/..\" && pwd)",
            "x $(cd \"$HERE\" && ls)",
            "x $(dirname \"$0\")",
            "x $(cd \"$HERE\" && pwd && echo y)",
        ] {
            let r = q(s);
            assert!(r.commands[0].argv[1].dynamic, "{s}");
        }
    }

    /// After a `cd` to a computed directory the working directory is not known,
    /// until the subshell ends or a `cd` to an absolute directory.
    #[test]
    fn computed_cd_marks_the_commands_after_it() {
        let r = p("a; (cd \"$d\" && go test ./b); c; cd \"$e\"; f; cd /abs; g");
        let got: Vec<_> = r
            .commands
            .iter()
            .map(|c| (c.program().unwrap_or(""), c.cwd_computed))
            .collect();
        assert_eq!(
            got,
            [
                ("a", false),
                ("go", true),
                ("c", false),
                ("f", true),
                ("g", false)
            ]
        );
    }

    #[test]
    fn heredoc_and_comments() {
        let r = p("cat <<EOF > x.txt\nhello $Y\nEOF\nnext # comment && no");
        assert_eq!(r.commands.len(), 2);
        assert_eq!(argv(&r.commands[1]), ["next"]);
    }

    #[test]
    fn a_long_run_of_skipped_redirections_does_not_exhaust_the_stack() {
        for src in [
            "<<EOF ".repeat(100_000),
            "cat <<EOF 2<<B ".repeat(50_000),
            "(( x )) ".repeat(100_000),
        ] {
            let r = p(&src);
            assert!(
                r.uncertainties
                    .iter()
                    .any(|u| u.detail.contains("here-document") || u.detail.contains("arithmetic"))
            );
        }
        let r = p(&format!("{}tsc -p .", "<<EOF ".repeat(100_000)));
        assert_eq!(argv(&r.commands[0]), ["tsc", "-p", "."]);
    }

    #[test]
    fn never_panics() {
        // A deterministic pseudo-random fuzz over shell-ish alphabets.
        let alphabet: Vec<char> = "ab $(){}[]'\"`\\|&;<>#=*?~\n\t-0129cdx!".chars().collect();
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..20_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let len = (seed % 40) as usize;
            let mut s = String::new();
            let mut x = seed;
            for _ in 0..len {
                x = x
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                s.push(alphabet[(x >> 33) as usize % alphabet.len()]);
            }
            let _ = p(&s);
        }
        for s in [
            "((", "))", "$((", "${", "`", "'", "\"", "\\", "<<", "2>&", "(((((((", "cd", "popd",
            "f(){",
        ] {
            let _ = p(s);
        }
        let deep = "(".repeat(10_000);
        let _ = p(&deep);
    }

    #[test]
    fn unicode_and_control_whitespace_terminates() {
        // Each used to loop forever: `is_word_end` stopped at them but `skip_blank`
        // didn't skip them.
        for ws in ['\u{0b}', '\u{0c}', '\u{a0}', '\u{2028}', '\u{3000}'] {
            let src = format!("tsc{ws}-p{ws}tsconfig.json");
            let parsed = p(&src);
            assert_eq!(parsed.commands.len(), 1, "{ws:?}");
            assert_eq!(parsed.commands[0].argv.len(), 3, "{ws:?}");
        }
    }

    /// Sequential assignments that duplicate a value (`A=$A$A`) stop at the
    /// expansion budget instead of growing the value exponentially. The
    /// variable is no longer known afterwards, so a later `$A` stays dynamic.
    #[test]
    fn expansion_past_the_budget_is_dynamic() {
        let mut src = String::from("A=0123456789");
        for _ in 0..20 {
            src.push_str("; A=$A$A");
        }
        src.push_str("; tsc --outDir $A");
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert_eq!(c.program(), Some("tsc"));
        assert_eq!(argv(c), ["tsc", "--outDir", "$A"]);
        assert!(c.argv[2].dynamic);
        assert!(
            r.uncertainties
                .iter()
                .any(|u| u.detail.contains("expanded word past")),
            "{:?}",
            r.uncertainties
        );
        assert!(r.expansion_budget_exhausted);
        // The assignment whose expansion ran out is not kept either.
        assert!(
            r.uncertainties
                .iter()
                .any(|u| u.detail.contains("unknown variable `$A`"))
        );
        // An expansion that fits is unaffected.
        let r = p("B=out; tsc --outDir $B/dist");
        assert_eq!(argv(&r.commands[0]), ["tsc", "--outDir", "out/dist"]);
        assert!(r.uncertainties.is_empty());
        assert!(!r.expansion_budget_exhausted);
    }

    /// Redirection targets keep their own expansion budget, so input and
    /// output paths survive a command that exhausted the argument budget.
    #[test]
    fn exhausted_argument_budget_still_resolves_redirection_paths() {
        let mut src = format!("A={}", "x".repeat(4096));
        for _ in 0..16 {
            src.push_str("; echo $A");
        }
        src.push_str("; F=../fixtures/data.json; O=dist/out.js; node gen.js < $F > $O");
        let r = p(&src);
        let c = r.commands.last().unwrap();
        let redirects: Vec<_> = c
            .redirects
            .iter()
            .map(|r| (r.op.as_str(), r.target.text.as_str(), r.target.dynamic))
            .collect();
        assert_eq!(
            redirects,
            [
                ("<", "../fixtures/data.json", false),
                (">", "dist/out.js", false)
            ]
        );
        assert!(r.uncertainties.is_empty(), "{:?}", r.uncertainties);
        assert!(!r.expansion_budget_exhausted);

        let mut src = format!("A={}", "x".repeat(4096));
        src.push_str(&format!("; echo {}", "$A ".repeat(16)));
        src.push_str("; echo $A; D=dist; O=$D/out.js; node gen.js > $O");
        let r = p(&src);
        assert!(r.expansion_budget_exhausted);
        let c = r.commands.last().unwrap();
        assert_eq!(c.redirects[0].target.text, "dist/out.js");
        assert!(!c.redirects[0].target.dynamic);

        let mut src = format!("A={}", "x".repeat(4096));
        for _ in 0..16 {
            src.push_str("; echo $A");
        }
        src.push_str("; echo $A; O=dist/out.js; node gen.js < ../fixtures/data.json > $O");
        let r = p(&src);
        assert!(r.expansion_budget_exhausted);
        let c = r.commands.last().unwrap();
        let redirects: Vec<_> = c
            .redirects
            .iter()
            .map(|r| (r.op.as_str(), r.target.text.as_str(), r.target.dynamic))
            .collect();
        assert_eq!(
            redirects,
            [
                ("<", "../fixtures/data.json", false),
                (">", "dist/out.js", false)
            ]
        );

        // Exhaust the recovery budget too, then check short output paths still
        // resolve as command arguments, assignment values, and redirects.
        let mut src = format!("A={}", "x".repeat(4096));
        for _ in 0..17 {
            src.push_str("; echo $A");
        }
        for _ in 0..17 {
            src.push_str("; B=$A");
        }
        src.push_str("; D=dist; O=$D/out.js; esbuild in.js --outfile=$O > $O");
        let r = p(&src);
        assert!(r.expansion_budget_exhausted);
        let c = r.commands.last().unwrap();
        assert_eq!(c.argv[2].text, "--outfile=dist/out.js");
        assert!(!c.argv[2].dynamic);
        assert_eq!(c.redirects[0].target.text, "dist/out.js");
        assert!(!c.redirects[0].target.dynamic);

        let base = format!("dist/{}", "p".repeat(300));
        let long = format!("{base}/out.js");
        let mut src = format!("A={}", "x".repeat(4096));
        for _ in 0..17 {
            src.push_str("; echo $A");
        }
        for _ in 0..17 {
            src.push_str("; B=$A");
        }
        src.push_str(&format!(
            "; D={base}; O=$D/out.js; esbuild in.js --outfile=$O > $O"
        ));
        let r = p(&src);
        assert!(r.expansion_budget_exhausted);
        let c = r.commands.last().unwrap();
        assert_eq!(c.argv[2].text, format!("--outfile={long}"));
        assert!(!c.argv[2].dynamic);
        assert_eq!(c.redirects[0].target.text, long);
        assert!(!c.redirects[0].target.dynamic);

        // A known inline shell command larger than the word limit remains
        // static so the shell recognizer can still parse its redirect.
        let inline = format!("node gen.js --pad={} > dist/out.js", "x".repeat(4200));
        let src = format!("CMD=\"{inline}\"; bash -c \"$CMD\"");
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert_eq!(c.program(), Some("bash"));
        assert_eq!(c.argv[2].text, "$CMD");
        assert!(c.argv[2].dynamic);
        assert!(
            c.shell_env
                .as_ref()
                .is_some_and(|env| env.contains_key("CMD"))
        );

        // An interpolation inside an inline command keeps the surrounding
        // command and redirect intact even when the value itself is plain.
        let plain = "x".repeat(4200);
        let src = format!("A={plain}; bash -c \"node gen.js --pad=$A > dist/out.js\"");
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert_eq!(c.program(), Some("bash"));
        assert_eq!(c.argv[2].text, "node gen.js --pad=$A > dist/out.js");
        assert!(c.argv[2].dynamic);

        // A separate output-option argument keeps its path after exhaustion.
        let mut src = format!("A={}", "x".repeat(4096));
        for _ in 0..17 {
            src.push_str("; echo $A");
        }
        src.push_str("; O=\"dist/some dir/out.js\"; esbuild in.js --outfile $O");
        let r = p(&src);
        assert!(r.expansion_budget_exhausted);
        let c = r.commands.last().unwrap();
        assert_eq!(c.argv[3].text, "dist/some dir/out.js");
        assert!(!c.argv[3].dynamic);

        let long_dest = format!("dist/some dir/{}.js", "a".repeat(4200));
        let mut src = format!("A={}", "x".repeat(4096));
        for _ in 0..17 {
            src.push_str("; echo $A");
        }
        src.push_str(&format!("; O=\"{long_dest}\"; esbuild in.js --dest $O"));
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert_eq!(c.argv[3].text, long_dest);
        assert!(!c.argv[3].dynamic);

        let nested = format!("dist/{}", "build output/".repeat(24));
        let mut src = format!("A={}", "x".repeat(4096));
        for _ in 0..17 {
            src.push_str("; echo $A");
        }
        src.push_str(&format!(
            "; O=\"{nested}\"; cmd=(tsc src/index.ts --outDir \"$O\"); \"${{cmd[@]}}\""
        ));
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert_eq!(c.argv[3].text, nested);
        assert!(!c.argv[3].dynamic);

        src.truncate(src.len() - "; \"${cmd[@]}\"".len());
        src.push_str("; cmd=(\n  tsc\n  src/index.ts\n  --outDir\n  \"$O\"\n); \"${cmd[@]}\"");
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert_eq!(c.argv[3].text, nested);
        assert!(!c.argv[3].dynamic);

        // A rejected command assignment keeps a recovery template with the
        // environment at assignment time, so a later inline shell parse still
        // sees its literal redirect.
        let pad = "x".repeat(40_000);
        let src = format!(
            "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD < ../fixtures/data.json > dist/out.js\"; \
             bash -c \"$CMD\""
        );
        let r = p(&src);
        assert!(r.expansion_budget_exhausted);
        let c = r.commands.last().unwrap();
        assert_eq!(c.program(), Some("bash"));
        let template = c
            .shell_recovery
            .templates
            .get("CMD")
            .expect("rejected command assignment template");
        assert!(
            template
                .assignment_env
                .as_ref()
                .is_some_and(|env| env.contains_key("PAD"))
        );
        assert!(
            template.text.ends_with("> dist/out.js"),
            "{}",
            template.text
        );

        let src = format!(
            "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD > dist/out.js\"; NEXT=\"$CMD\"; bash -c \
             \"$NEXT\""
        );
        let r = p(&src);
        let c = r.commands.last().unwrap();
        let next = c
            .shell_recovery
            .templates
            .get("NEXT")
            .expect("copied command template");
        assert!(
            next.assignment_templates
                .as_ref()
                .is_some_and(|templates| templates.contains_key("CMD"))
        );

        // An array element keeps the recovery templates it referenced when
        // the array literal was parsed, even after the variable is reassigned.
        let src = format!(
            "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD > dist/out.js\"; args=(bash -c \
             \"$CMD\"); CMD=true; \"${{args[@]}}\""
        );
        let r = p(&src);
        let c = r.commands.last().unwrap();
        let arg = c.argv.last().unwrap();
        assert!(
            arg.assignment_templates
                .as_ref()
                .is_some_and(|templates| templates.contains_key("CMD"))
        );
    }

    /// Array elements run in nested lexers, but they spend the same per-parse
    /// budget as the parent: two arrays cannot each keep 64 KiB of copies.
    #[test]
    fn arrays_share_the_parse_expansion_budget() {
        let mut src = String::from("A=0123456789");
        for _ in 0..8 {
            src.push_str("; A=$A$A");
        }
        let elements = " $A".repeat(25);
        src.push_str(&format!(
            "; first=({elements}); second=({elements}); echo done"
        ));
        let r = p(&src);
        assert!(r.expansion_budget_exhausted, "{:?}", r.uncertainties);
        assert!(
            r.uncertainties
                .iter()
                .any(|u| u.detail.contains("expanded")),
            "{:?}",
            r.uncertainties
        );
    }

    /// Security regressions: snapshots retain only referenced state, repeated
    /// template ownership chains stay bounded, and budget exhaustion preserves
    /// known directory and spaced output paths.
    #[test]
    fn snapshots_and_budget_paths_are_bounded() {
        let mut src = String::new();
        for i in 0..2_000 {
            src.push_str(&format!("U{i}=$MISSING; "));
        }
        src.push_str("bash -c \"$U1999\"");
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert_eq!(c.shell_recovery.unknown.len(), 1);
        assert!(c.shell_recovery.unknown.contains("U1999"));
        let template = c.shell_recovery.templates.get("U1999").unwrap();
        assert!(
            template
                .assignment_env
                .as_ref()
                .is_some_and(|env| env.is_empty())
        );
        assert!(
            template
                .assignment_unknown
                .as_ref()
                .is_some_and(|unknown| unknown.is_empty())
        );

        let big = "x".repeat(100_000);
        let r = p(&format!("BIG={big}; echo $A; echo $B; echo $C"));
        let env0 = r.commands[0].shell_env.as_ref().unwrap();
        assert!(
            r.commands[1..]
                .iter()
                .all(|c| std::sync::Arc::ptr_eq(env0, c.shell_env.as_ref().unwrap()))
        );
        let r = p(&format!(
            "BIG={big}; args=(echo \"$UNKNOWN\"); \"${{args[@]}}\""
        ));
        let arg = &r.commands.last().unwrap().argv[1];
        assert!(
            arg.assignment_env
                .as_ref()
                .is_some_and(|env| env.is_empty())
        );
        assert!(
            arg.assignment_unknown
                .as_ref()
                .is_some_and(|unknown| unknown.is_empty())
        );

        let mut src = String::from("A=$MISSING;");
        for _ in 0..3_000 {
            src.push_str(" A=$A;");
        }
        src.push_str(" A=done");
        let r = p(&src);
        assert!(r.commands.is_empty());

        let mut src = format!("ROOT=/repo/packages/app; A={}", "x".repeat(4096));
        for _ in 0..17 {
            src.push_str("; echo $A");
        }
        src.push_str("; node gen.js > $(dirname \"$ROOT/dist/out.js\")/out.js");
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert_eq!(c.redirects[0].target.text, "/repo/packages/app/dist/out.js");
        assert!(!c.redirects[0].target.dynamic);

        let long = format!("dist/some dir/{}/out.js", "a".repeat(300));
        let mut src = format!("A={}", "x".repeat(4096));
        for _ in 0..17 {
            src.push_str("; echo $A");
        }
        src.push_str(&format!("; O=\"{long}\"; cp in.txt $O"));
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert_eq!(c.argv[2].text, long);
        assert!(!c.argv[2].dynamic);

        // Exhausting the post-budget argument allowance must not turn a later
        // short output redirect dynamic.
        let mut src = format!("A={}", "x".repeat(4096));
        for _ in 0..144 {
            src.push_str("; B=$A");
        }
        src.push_str("; O=dist/out.js; node gen.js > $O");
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert_eq!(c.redirects[0].target.text, "dist/out.js");
        assert!(!c.redirects[0].target.dynamic);

        // Array overflow invalidates array knowledge instead of keeping stale
        // alternatives that omit later appends or assignments.
        let r = p("cmd=(cat); cmd+=(a); cmd+=(b); cmd+=(c); cmd+=(d); \"${cmd[@]}\"");
        let c = r.commands.last().unwrap();
        assert_eq!(c.argv[0].text, "${cmd[@]}");
        assert!(c.argv[0].dynamic);
        let r = p(
            "cmd=(a); cmd=(b); cmd=(c); cmd=(d); cmd=(e); cmd=(f); cmd=(g); cmd=(h); cmd=(i); \
             \"${cmd[@]}\"",
        );
        let c = r.commands.last().unwrap();
        assert_eq!(c.argv[0].text, "${cmd[@]}");
        assert!(c.argv[0].dynamic);

        // Referenced command values survive unrelated snapshot pressure.
        let huge = "x".repeat(40_960);
        let inline = format!(
            "node gen.js --pad={} < ../fixtures/data.json > dist/out.js",
            "x".repeat(4_200)
        );
        let mut src = format!("A={huge}; CMD=\"{inline}\"; ");
        for i in 0..110 {
            src.push_str(&format!("I={i}; echo $MISSING; "));
        }
        src.push_str("bash -c \"$CMD\"");
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert_eq!(c.program(), Some("bash"));
        let env = c.shell_env.as_ref().unwrap();
        assert_eq!(env.get("CMD"), Some(&inline));
        assert!(!env.contains_key("A"));

        // Repeated ignored commands reuse an unchanged large referenced value
        // instead of charging a fresh copy each time.
        let huge_cmd = format!("node gen.js --pad={} > dist/out.js", "x".repeat(70_000));
        let mut src = format!("CMD='{huge_cmd}'; ");
        for _ in 0..80 {
            src.push_str("echo \"$CMD\"; ");
        }
        src.push_str("bash -c \"$CMD\"");
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert!(
            c.shell_env
                .as_ref()
                .is_some_and(|env| env.get("CMD") == Some(&huge_cmd))
        );

        // Array alternative overflow keeps a sound literal output summary.
        let r = p(
            "cmd=(esbuild src/index.ts --outfile=dist/out.js); cmd+=(-a); cmd+=(-b); cmd+=(-c); \
             cmd+=(-d); \"${cmd[@]}\"",
        );
        let c = r.commands.last().unwrap();
        assert!(
            c.possible_outputs.iter().any(|w| w.text == "dist/out.js"),
            "{:?}",
            c.possible_outputs
        );

        // Repeated identical command invocations reuse their snapshot and do
        // not exhaust the budget for a later, different large command.
        let noop = format!("echo {}", "x".repeat(40_960 - 5));
        let cmd = format!(
            "node gen.js --pad={} < ../fixtures/data.json > dist/out.js",
            "x".repeat(60_000)
        );
        let mut src = format!("NOOP='{noop}'; CMD='{cmd}'; ");
        for _ in 0..120 {
            src.push_str("bash -c \"$NOOP\"; ");
        }
        src.push_str("bash -c \"$CMD\"");
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert!(
            c.shell_env
                .as_ref()
                .is_some_and(|env| env.get("CMD") == Some(&cmd))
        );

        // Array-copy budget exhaustion keeps known output metadata.
        let pad = "x".repeat(4096);
        let mut src = format!("PAD={pad}; noise=(echo \"$PAD\"); ");
        for _ in 0..256 {
            src.push_str("\"${noise[@]}\"; ");
        }
        src.push_str(
            "build=(esbuild src/index.js --outfile=dist/out.js \"--define:PAD=$PAD\"); \
             \"${build[@]}\"",
        );
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert!(
            c.possible_outputs.iter().any(|w| w.text == "dist/out.js"),
            "{:?}",
            c.possible_outputs
        );
        assert!(c.possible_outputs_unknown);

        // A large literal array's summary collection is bounded and turns into
        // a conservative unknown-output summary instead of retaining all paths.
        let mut src = String::from("arr=(");
        let padding = "x".repeat(130);
        for i in 0..8_000 {
            src.push_str(&format!("--outfile=dist/out{i}{padding}.js "));
        }
        src.push_str("); \"${arr[@]}\"");
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert!(
            c.possible_outputs.is_empty(),
            "{}",
            c.possible_outputs.len()
        );
        assert!(c.possible_outputs_unknown);

        // Explicitly unset defaults expand their referenced variables and
        // quoting with the shared budgets.
        let r = p("unset OUT; F=../fixtures/data.json; cat < ${OUT:-$F} > dist/out.js");
        let c = r.commands.last().unwrap();
        assert_eq!(c.redirects[0].target.text, "../fixtures/data.json");
        assert!(!c.redirects[0].target.dynamic);
        assert_eq!(c.redirects[1].target.text, "dist/out.js");
        assert!(!c.redirects[1].target.dynamic);

        let r = p("unset OUT; F=../fixtures/data.json; cat < ${OUT:-\"$F\"} > dist/out.js");
        let c = r.commands.last().unwrap();
        assert_eq!(c.redirects[0].target.text, "../fixtures/data.json");
        assert!(!c.redirects[0].target.dynamic);

        let r = p("unset OUT; cat < ${OUT:-$UNKNOWN} > dist/out.js");
        let c = r.commands.last().unwrap();
        assert!(c.redirects[0].target.dynamic);
        assert!(!r.uncertainties.is_empty());

        let r = p("unset F; D=src/input.txt; cat ${F:-$D} > dist/out.js");
        let c = r.commands.last().unwrap();
        assert_eq!(c.argv[1].text, "src/input.txt");
        assert!(!c.argv[1].dynamic);

        let r = p(r#"unset F; sh -c "cat ${F:-'../fixtures/data file.json'} > dist/out.js""#);
        let c = r.commands.last().unwrap();
        assert_eq!(
            c.argv[2].text,
            "cat '../fixtures/data file.json' > dist/out.js"
        );

        // Subshell unset/env changes do not leak into the parent shell.
        let r = p(r#"OUT=../fixtures; (unset OUT); node gen.js < "$OUT/data.json" > dist/out.js"#);
        let c = r.commands.last().unwrap();
        assert_eq!(c.redirects[0].target.text, "../fixtures/data.json");
        assert!(!c.redirects[0].target.dynamic);

        // Pipeline stage unset changes stay scoped to the pipeline stages.
        let r =
            p(r#"OUT=../fixtures; unset OUT | cat; node gen.js < "$OUT/data.json" > dist/out.js"#);
        let c = r.commands.last().unwrap();
        assert_eq!(c.redirects[0].target.text, "../fixtures/data.json");
        let r = p(
            r#"OUT=../fixtures; unset OUT | cat "$OUT/data.json" | wc -l; node gen.js < "$OUT/data.json" > dist/out.js"#,
        );
        let cat = r
            .commands
            .iter()
            .find(|c| c.program() == Some("cat"))
            .unwrap();
        assert_eq!(cat.argv[1].text, "../fixtures/data.json");
        let c = r.commands.last().unwrap();
        assert_eq!(c.redirects[0].target.text, "../fixtures/data.json");

        // A last-stage brace group keeps its assignments across internal
        // separators until the pipeline stage ends.
        let r = p(
            r#"OUT=../stale; node gen.js | { OUT=../fixtures; cat "$OUT/data.json" > dist/out.js; }"#,
        );
        let cat = r
            .commands
            .iter()
            .find(|c| c.program() == Some("cat"))
            .unwrap();
        assert_eq!(cat.argv[1].text, "../fixtures/data.json");
        assert!(!cat.argv[1].dynamic);

        // Background commands execute in a subshell and don't leak state.
        let r = p(
            r#"OUT=../fixtures; unset OUT & cat "$OUT/data.json"; node gen.js < "$OUT/data.json" > dist/out.js"#,
        );
        let cat = r
            .commands
            .iter()
            .find(|c| c.program() == Some("cat"))
            .unwrap();
        assert_eq!(cat.argv[1].text, "../fixtures/data.json");
        let c = r.commands.last().unwrap();
        assert_eq!(c.redirects[0].target.text, "../fixtures/data.json");
        assert!(!c.redirects[0].target.dynamic);

        // Many ordinary assignments mutate the environment in place.
        let mut assignments = String::new();
        for i in 0..10_000 {
            assignments.push_str(&format!("V{i}={i}; "));
        }
        assignments.push_str("node gen.js > dist/out.js");
        let start = std::time::Instant::now();
        let r = p(&assignments);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "ordinary assignments took {:?}",
            start.elapsed()
        );
        assert_eq!(
            r.commands.last().unwrap().redirects[0].target.text,
            "dist/out.js"
        );

        // Nested brace groups with interleaved assignments stay bounded.
        let mut nested = String::new();
        for i in 0..2_000 {
            nested.push_str(&format!("{{ V{i}={i}; "));
        }
        for _ in 0..2_000 {
            nested.push_str("}; ");
        }
        nested.push_str("node gen.js > dist/out.js");
        let start = std::time::Instant::now();
        let r = p(&nested);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "nested braces took {:?}",
            start.elapsed()
        );
        assert_eq!(
            r.commands.last().unwrap().redirects[0].target.text,
            "dist/out.js"
        );

        // A background AND-list does not leak its assignments to the parent.
        let r = p(
            r#"OUT=../fixtures; unset OUT && OUT=../other & node gen.js < "$OUT/data.json" > dist/out.js"#,
        );
        let c = r.commands.last().unwrap();
        assert_eq!(c.redirects[0].target.text, "../fixtures/data.json");
        assert!(!c.redirects[0].target.dynamic);

        // A double-quoted enclosing word preserves spaces in the default.
        let r = p(r#"A=; node gen.js < "${A:-../fixtures/a b.txt}" > dist/out.js"#);
        let c = r.commands.last().unwrap();
        assert_eq!(c.redirects[0].target.text, "../fixtures/a b.txt");
        assert!(!c.redirects[0].target.dynamic);

        // When only a prefix of array alternatives fits the copy budget, the
        // output summary for all known alternatives is still retained.
        let pad = "x".repeat(4096);
        let define = "y".repeat(2000);
        let mut src = format!("PAD={pad}; noise=(echo \"$PAD\"); ");
        for _ in 0..255 {
            src.push_str("\"${noise[@]}\"; ");
        }
        src.push_str(&format!(
            "cmd=(esbuild src/index.js --outfile=dist/first.js \"--define:PAD={define}\"); \
             cmd=(esbuild src/index.js --outfile=dist/out.js \"--define:PAD={define}\"); \
             \"${{cmd[@]}}\""
        ));
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert!(
            c.possible_outputs.iter().any(|w| w.text == "dist/out.js"),
            "{:?}",
            c.possible_outputs
        );
        assert!(
            c.possible_outputs.iter().any(|w| w.text == "dist/first.js"),
            "{:?}",
            c.possible_outputs
        );

        // A discarded alternative may hide an unsummarized writer; mark
        // unknown outputs even when other alternatives contributed paths.
        let define = "y".repeat(2000);
        let mut src = format!("PAD={pad}; noise=(echo \"$PAD\"); ");
        for _ in 0..255 {
            src.push_str("\"${noise[@]}\"; ");
        }
        src.push_str(&format!(
            "cmd=(esbuild src/index.js --outfile=dist/first.js '--define:PAD={define}'); \
             cmd=(bash -c 'cat src/index.js > dist/out.js; : <{define}>'); \"${{cmd[@]}}\""
        ));
        let r = p(&src);
        let c = r.commands.last().unwrap();
        assert!(
            c.possible_outputs.iter().any(|w| w.text == "dist/first.js"),
            "{:?}",
            c.possible_outputs
        );
        assert!(c.possible_outputs_unknown);

        // Many shallow no-op subshells after a large literal environment stay
        // linear through copy-on-write state.
        let mut src = String::new();
        for i in 0..3_000 {
            src.push_str(&format!("V{i}={i}; "));
        }
        for _ in 0..3_000 {
            src.push_str("( : ); ");
        }
        src.push_str("node gen.js > dist/out.js");
        let start = std::time::Instant::now();
        let r = p(&src);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "subshell state copies took {:?}",
            start.elapsed()
        );
        let c = r.commands.last().unwrap();
        assert_eq!(c.redirects[0].target.text, "dist/out.js");
    }
}
