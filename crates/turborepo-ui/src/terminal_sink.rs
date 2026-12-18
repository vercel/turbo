use std::{
    collections::HashMap,
    io::Write,
    sync::{Arc, Mutex, MutexGuard},
};

use turborepo_log::{Level, LogEvent, LogSink, OutputChannel, Source};

use crate::{ColorConfig, ColorSelector};

/// Normalize lone `\n` to `\r\n`.
///
/// Already-correct `\r\n` sequences are left as-is. Used by [`TerminalSink`]
/// when streaming under raw mode (where a lone `\n` would staircase the
/// output) and by the TUI's virtual terminal emulator.
pub(crate) fn normalize_newlines(bytes: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(bytes.len());
    normalize_newlines_into(&mut result, bytes);
    result
}

/// Append `bytes` to `out`, converting lone `\n` to `\r\n`. Same output as
/// [`normalize_newlines`] for a single call.
fn normalize_newlines_into(out: &mut Vec<u8>, bytes: &[u8]) {
    if !has_bare_lf(bytes) {
        out.extend_from_slice(bytes);
        return;
    }
    let mut prev_cr = false;
    for &b in bytes {
        if b == b'\n' && !prev_cr {
            out.push(b'\r');
        }
        out.push(b);
        prev_cr = b == b'\r';
    }
}

/// Whether `bytes` contains a `\n` that isn't preceded by `\r` (a `\n` at the
/// very start counts), i.e. whether newline normalization would change it.
///
/// Output read from a PTY normally has none, because the kernel already
/// turns `\n` into `\r\n`. The scan is branch-free so it vectorizes.
pub(crate) fn has_bare_lf(bytes: &[u8]) -> bool {
    match bytes.first() {
        None => false,
        Some(b'\n') => true,
        Some(_) => {
            bytes[1..]
                .iter()
                .zip(bytes)
                .fold(0u8, |found, (&b, &prev)| {
                    found | u8::from((b == b'\n') & (prev != b'\r'))
                })
                != 0
        }
    }
}

/// Ownership of the terminal screen and TUI-controlled rendering options.
///
/// Only the TUI thread can leave [`ScreenOwner::Free`], by holding the single
/// [`ScreenGuard`] returned from [`TerminalSink::try_acquire_screen`]. Storing
/// `raw_terminal` and `filter` inside the guard-owned variants guarantees
/// neither can outlive the TUI thread.
#[derive(Debug, Default, PartialEq, Eq)]
enum ScreenOwner {
    /// No TUI owns the screen. `TerminalSink` emits normally (subject to
    /// `stdout_reserved`) with cooked-mode newlines and no task filter.
    #[default]
    Free,
    /// The TUI thread holds the [`ScreenGuard`] and owns the screen,
    /// suppressing all `TerminalSink` output.
    Tui { raw_terminal: bool },
    /// The TUI thread holds the [`ScreenGuard`] and has temporarily yielded
    /// the screen back to `TerminalSink` (stream-toggle mode).
    TuiStreaming {
        raw_terminal: bool,
        filter: Option<String>,
    },
}

impl ScreenOwner {
    fn raw_terminal(&self) -> bool {
        match self {
            Self::Free => false,
            Self::Tui { raw_terminal } | Self::TuiStreaming { raw_terminal, .. } => *raw_terminal,
        }
    }
}

/// Snapshot of screen state for a single write so the screen mutex is never
/// held across I/O or while locking `tasks`.
struct RenderPolicy {
    raw_terminal: bool,
    filter: Option<String>,
}

/// Exclusive handle to the terminal screen held by the TUI thread.
///
/// Acquiring a guard silences [`TerminalSink`]. While held, the TUI thread may
/// record raw-mode state and toggle back and forth between owning the screen
/// ([`Self::take_screen`]) and streaming with an optional single-task filter
/// ([`Self::stream`]). Dropping the guard releases the screen back to normal
/// streaming (still respecting `stdout_reserved`) and clears both the
/// raw-terminal flag and the task filter.
pub struct ScreenGuard {
    sink: Arc<TerminalSink>,
}

impl ScreenGuard {
    /// Access the underlying sink (for example, to replay buffered TUI logs
    /// when toggling to stream mode).
    pub fn sink(&self) -> &TerminalSink {
        &self.sink
    }

    /// Record whether the terminal is in raw mode. While `true`, streamed
    /// output converts lone `\n` to `\r\n` so text does not staircase.
    pub fn set_raw_terminal(&mut self, raw: bool) {
        let mut owner = self.sink.lock_screen();
        match &mut *owner {
            ScreenOwner::Tui { raw_terminal } | ScreenOwner::TuiStreaming { raw_terminal, .. } => {
                *raw_terminal = raw;
            }
            ScreenOwner::Free => {}
        }
    }

    /// Yield the screen to streamed output, optionally restricted to a single
    /// task (`Some(task)` emits verbatim; `None` emits all tasks with
    /// prefixes). Preserves the current raw-terminal setting.
    pub fn stream(&mut self, filter: Option<String>) {
        let mut owner = self.sink.lock_screen();
        let raw_terminal = owner.raw_terminal();
        *owner = ScreenOwner::TuiStreaming {
            raw_terminal,
            filter,
        };
    }

    /// Reclaim the screen for the TUI, silencing `TerminalSink` and clearing
    /// any active task filter. Preserves the current raw-terminal setting.
    pub fn take_screen(&mut self) {
        let mut owner = self.sink.lock_screen();
        let raw_terminal = owner.raw_terminal();
        *owner = ScreenOwner::Tui { raw_terminal };
    }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        *self.sink.lock_screen() = ScreenOwner::Free;
    }
}

/// Per-task rendering state held by `TerminalSink`.
struct TaskRenderState {
    /// Pre-formatted ANSI-colored prefix (e.g., "\x1b[36mmy-app:build:
    /// \x1b[0m").
    prefix: String,
    /// Partial line buffer — bytes accumulate until `\n` before being written
    /// with the prefix prepended.
    line_buffer: Vec<u8>,
}

/// How the single-task stream filter treats a task's output.
#[derive(Debug, PartialEq, Eq)]
enum StreamDisposition {
    /// Another task is being streamed; drop this output.
    Suppress,
    /// This is the single streamed task; write its bytes exactly as the TUI
    /// pane would show them, with no per-line prefix.
    Verbatim,
    /// No filter is active; write with the usual per-task colored prefix.
    Prefixed,
}

/// Decide how to render `task`'s output given the active stream filter.
fn stream_disposition(filter: Option<&str>, task: &str) -> StreamDisposition {
    match filter {
        Some(selected) if selected == task => StreamDisposition::Verbatim,
        Some(_) => StreamDisposition::Suppress,
        None => StreamDisposition::Prefixed,
    }
}

/// Write `bytes` to `handle`, converting lone `\n` to `\r\n` when the terminal
/// is in raw mode.
fn write_bytes(handle: &mut impl Write, bytes: &[u8], raw_terminal: bool) {
    if raw_terminal {
        let _ = handle.write_all(&normalize_newlines(bytes));
    } else {
        let _ = handle.write_all(bytes);
    }
}

/// Routes [`LogEvent`]s and task output to the appropriate file
/// descriptor with color styling:
///
/// | Level | Destination | Style |
/// |-------|-------------|-------|
/// | Info  | stdout      | grey, no badge |
/// | Warn  | stderr      | yellow, `WARNING` badge |
/// | Error | stderr      | red, `ERROR` badge |
///
/// Task output bytes are rendered with a per-task colored prefix.
/// Call [`register_task`](LogSink::register_task) before a task
/// starts producing output so the sink can assign a color.
///
/// Two orthogonal facts control emission:
///
/// - **`stdout_reserved`.** Immutable after construction. When `true`
///   (`--graph`, `--dry=json`), nothing is written to stdout while Warn and
///   Error still reach stderr.
/// - **[`ScreenGuard`].** Held exclusively by the TUI thread while active.
///   Silences all output while the TUI owns the screen, and owns the
///   raw-terminal flag and optional single-task filter during stream toggles.
///
/// On GitHub Actions, `Error` events also emit a `::error::` annotation
/// line before the formatted output so the runner can parse it.
pub struct TerminalSink {
    color_config: ColorConfig,
    stdout_reserved: bool,
    ci_annotations: bool,
    color_selector: ColorSelector,
    tasks: Mutex<HashMap<String, TaskRenderState>>,
    screen: Mutex<ScreenOwner>,
}

impl TerminalSink {
    pub fn new(color_config: ColorConfig) -> Self {
        Self::with_stdout_reserved(color_config, false)
    }

    pub fn with_stdout_reserved(color_config: ColorConfig, stdout_reserved: bool) -> Self {
        let ci_annotations = std::env::var("GITHUB_ACTIONS")
            .ok()
            .filter(|v| !v.is_empty())
            .is_some();

        Self {
            color_config,
            stdout_reserved,
            ci_annotations,
            color_selector: ColorSelector::default(),
            tasks: Mutex::new(HashMap::new()),
            screen: Mutex::new(ScreenOwner::Free),
        }
    }

    /// Whether stdout is permanently reserved for machine-readable output.
    pub fn stdout_reserved(&self) -> bool {
        self.stdout_reserved
    }

    /// Acquire exclusive ownership of the terminal screen for the TUI thread.
    ///
    /// Returns `None` if a [`ScreenGuard`] is already held.
    pub fn try_acquire_screen(self: &Arc<Self>) -> Option<ScreenGuard> {
        let mut owner = self.lock_screen();
        if *owner != ScreenOwner::Free {
            return None;
        }
        *owner = ScreenOwner::Tui {
            raw_terminal: false,
        };
        drop(owner);
        Some(ScreenGuard {
            sink: Arc::clone(self),
        })
    }

    fn lock_screen(&self) -> MutexGuard<'_, ScreenOwner> {
        self.screen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn is_tui_active(&self) -> bool {
        matches!(*self.lock_screen(), ScreenOwner::Tui { .. })
    }

    /// Returns `Some(RenderPolicy)` when `TerminalSink` may emit, or `None`
    /// while the TUI owns the screen.
    fn render_policy(&self) -> Option<RenderPolicy> {
        match &*self.lock_screen() {
            ScreenOwner::Free => Some(RenderPolicy {
                raw_terminal: false,
                filter: None,
            }),
            ScreenOwner::Tui { .. } => None,
            ScreenOwner::TuiStreaming {
                raw_terminal,
                filter,
            } => Some(RenderPolicy {
                raw_terminal: *raw_terminal,
                filter: filter.clone(),
            }),
        }
    }

    fn emit_with(
        &self,
        event: &LogEvent,
        write_stdout: impl FnOnce(&[u8], bool),
        write_stderr: impl FnOnce(&[u8], bool),
    ) {
        let Some(policy) = self.render_policy() else {
            return;
        };

        // When a single-task stream filter is active, suppress task-scoped
        // events from other tasks. Non-task (turbo-level) events still pass.
        if let Source::Task(id) = event.source()
            && stream_disposition(policy.filter.as_deref(), id) == StreamDisposition::Suppress
        {
            return;
        }

        match event.level() {
            Level::Info => {
                if self.stdout_reserved {
                    return;
                }
                // Print the raw message — it may carry its own ANSI
                // formatting (e.g., summary colors). Don't wrap in GREY.
                write_stdout(
                    format!("{}\n", event.message()).as_bytes(),
                    policy.raw_terminal,
                );
            }
            Level::Warn | Level::Error => {
                if let Some(line) = self.format_stderr(event) {
                    write_stderr(line.as_bytes(), policy.raw_terminal);
                }
            }
            _ => {}
        }
    }

    fn task_output_with(&self, task: &str, bytes: &[u8], write_stdout: impl FnOnce(&[u8])) {
        if self.stdout_reserved {
            return;
        }
        let Some(policy) = self.render_policy() else {
            return;
        };
        match stream_disposition(policy.filter.as_deref(), task) {
            StreamDisposition::Suppress => {}
            // Single-task streaming shows the task's output verbatim —
            // no per-line prefix — matching what the TUI pane displays.
            StreamDisposition::Verbatim => {
                if policy.raw_terminal {
                    write_stdout(&normalize_newlines(bytes));
                } else {
                    write_stdout(bytes);
                }
            }
            StreamDisposition::Prefixed => {
                self.write_task_output(task, bytes, policy.raw_terminal, write_stdout);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn emit_to(
        &self,
        event: &LogEvent,
        stdout: &mut impl Write,
        stderr: &mut impl Write,
    ) {
        self.emit_with(
            event,
            |bytes, raw| write_bytes(stdout, bytes, raw),
            |bytes, raw| write_bytes(stderr, bytes, raw),
        );
    }

    #[cfg(test)]
    pub(crate) fn task_output_to(&self, task: &str, bytes: &[u8], stdout: &mut impl Write) {
        self.task_output_with(task, bytes, |out| {
            let _ = stdout.write_all(out);
        });
    }

    /// Write task output bytes to stdout with per-line prefix.
    ///
    /// Buffers partial lines. On each complete line (ending with `\n`),
    /// renders `prefix + line`. Handles `\r` for progress bars by
    /// rewriting the prefix at the start of the line. All complete lines
    /// in `bytes` are rendered into one buffer and written to stdout with
    /// a single write, instead of one line-buffered write per line.
    fn write_task_output(
        &self,
        task: &str,
        bytes: &[u8],
        raw: bool,
        write_stdout: impl FnOnce(&[u8]),
    ) {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(state) = tasks.get_mut(task) else {
            // Task not registered — write raw bytes as fallback
            drop(tasks);
            if raw {
                write_stdout(&normalize_newlines(bytes));
            } else {
                write_stdout(bytes);
            }
            return;
        };

        let mut rendered = Vec::with_capacity(bytes.len() + bytes.len() / 2);

        // Split on newlines. For each complete line, render prefix + line.
        for line in split_inclusive_byte(bytes, b'\n') {
            if line.ends_with(b"\n") {
                if state.line_buffer.is_empty() {
                    render_prefixed_line(&mut rendered, &state.prefix, line, raw);
                } else {
                    state.line_buffer.extend_from_slice(line);
                    render_prefixed_line(&mut rendered, &state.prefix, &state.line_buffer, raw);
                    state.line_buffer.clear();
                }
            } else {
                state.line_buffer.extend_from_slice(line);
            }
        }
        drop(tasks);

        if !rendered.is_empty() {
            write_stdout(&rendered);
        }
    }
}

/// Size of the blocks [`find_byte`] skips at a time.
const SCAN_BLOCK: usize = 32;

/// Index of the first `needle` in `bytes`.
///
/// Whole blocks without `needle` are skipped with a branch-free test that
/// vectorizes, so long lines cost far less than a byte-at-a-time search.
fn find_byte(bytes: &[u8], needle: u8) -> Option<usize> {
    let (blocks, _) = bytes.as_chunks::<SCAN_BLOCK>();
    let skipped = blocks
        .iter()
        .take_while(|block| !block.iter().fold(false, |found, &b| found | (b == needle)))
        .count();
    let start = skipped * SCAN_BLOCK;
    bytes[start..]
        .iter()
        .position(|&b| b == needle)
        .map(|index| start + index)
}

/// Same pieces as `bytes.split_inclusive(|b| *b == needle)`, found with
/// [`find_byte`].
fn split_inclusive_byte(bytes: &[u8], needle: u8) -> impl Iterator<Item = &[u8]> {
    let mut rest = bytes;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let end = find_byte(rest, needle).map_or(rest.len(), |index| index + 1);
        let (piece, tail) = rest.split_at(end);
        rest = tail;
        Some(piece)
    })
}

/// Render a complete line with per-chunk prefix handling for `\r`.
///
/// Under raw mode each `\r`-delimited chunk is newline-normalized on its
/// own, exactly as if it had been written separately.
fn render_prefixed_line(out: &mut Vec<u8>, prefix: &str, line: &[u8], raw: bool) {
    let mut is_first = true;
    for chunk in split_inclusive_byte(line, b'\r') {
        if is_first || chunk != b"\n" {
            out.extend_from_slice(prefix.as_bytes());
        }
        if raw {
            normalize_newlines_into(out, chunk);
        } else {
            out.extend_from_slice(chunk);
        }
        is_first = false;
    }
}

impl LogSink for TerminalSink {
    fn enabled(&self, level: Level) -> bool {
        if self.is_tui_active() {
            return false;
        }
        if self.stdout_reserved {
            matches!(level, Level::Warn | Level::Error)
        } else {
            true
        }
    }

    fn emit(&self, event: &LogEvent) {
        self.emit_with(
            event,
            |bytes, raw| {
                let stdout = turborepo_stdio::stdout();
                let mut handle = stdout.lock();
                write_bytes(&mut handle, bytes, raw);
            },
            |bytes, raw| {
                let stderr = turborepo_stdio::stderr();
                let mut handle = stderr.lock();
                write_bytes(&mut handle, bytes, raw);
            },
        );
    }

    fn task_output(&self, task: &str, _channel: OutputChannel, bytes: &[u8]) {
        self.task_output_with(task, bytes, |out| {
            let stdout = turborepo_stdio::stdout();
            let mut handle = stdout.lock();
            let _ = handle.write_all(out);
        });
    }

    fn register_task(&self, task: &str, prefix: &str) {
        let styled = self.color_selector.prefix_with_color(task, prefix);
        let formatted = self.color_config.apply(styled).to_string();
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tasks.entry(task.to_string()).or_insert(TaskRenderState {
            prefix: formatted,
            line_buffer: Vec::with_capacity(512),
        });
    }

    fn begin_task_group(&self, task: &str, is_error: bool) {
        if self.stdout_reserved || self.is_tui_active() {
            return;
        }
        if self.ci_annotations {
            let stdout = turborepo_stdio::stdout();
            let mut handle = stdout.lock();
            if is_error {
                let _ = writeln!(handle, "\x1b[;31m{task}\x1b[;0m");
            } else {
                let _ = writeln!(handle, "::group::{task}");
            }
        }
    }

    fn end_task_group(&self, _task: &str, is_error: bool) {
        if self.stdout_reserved || self.is_tui_active() {
            return;
        }
        // Error tasks use a red header instead of ::group::, so
        // emitting ::endgroup:: would be unpaired.
        if self.ci_annotations && !is_error {
            let stdout = turborepo_stdio::stdout();
            let mut handle = stdout.lock();
            let _ = writeln!(handle, "::endgroup::");
        }
    }
}

impl TerminalSink {
    fn format_stderr(&self, event: &LogEvent) -> Option<String> {
        let badge = match event.level() {
            Level::Error => self.color_config.apply(crate::BOLD_RED.apply_to(" ERROR ")),
            Level::Warn => self
                .color_config
                .apply(crate::BOLD_YELLOW_REVERSE.apply_to(" WARNING ")),
            _ => return None,
        };

        let message_style = match event.level() {
            Level::Error => &*crate::BOLD_RED,
            Level::Warn => &*crate::YELLOW,
            _ => return None,
        };

        // Build the output up front so it can be newline-normalized in one
        // pass before writing (important under raw mode).
        let mut line = String::new();

        // GitHub Actions annotation — must start the line for
        // the runner to parse it as a workflow command.
        if self.ci_annotations && event.level() == Level::Error {
            line.push_str(&format!("::error::{}\n", event.message()));
        }

        // Task-scoped events get the task ID prefix so the user
        // knows which task produced the warning/error.
        if let Source::Task(id) = event.source() {
            line.push_str(
                &self
                    .color_config
                    .apply(crate::BOLD.apply_to(format!("{id}: ")))
                    .to_string(),
            );
        }

        line.push_str(&format!(
            "{badge} {}",
            self.color_config
                .apply(message_style.apply_to(event.message()))
        ));

        for (key, value) in event.fields() {
            line.push_str(&format!(
                " {}",
                self.color_config
                    .apply(crate::GREY.apply_to(format!("{key}={value}")))
            ));
        }

        line.push('\n');
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use turborepo_log::{Logger, Source, Subsystem, sinks::collector::CollectorSink};

    use super::*;

    fn info_event(msg: &str) -> LogEvent {
        LogEvent::new(Level::Info, Source::turbo(Subsystem::Run), msg)
    }

    fn warn_event(msg: &str) -> LogEvent {
        LogEvent::new(Level::Warn, Source::turbo(Subsystem::Cache), msg)
    }

    fn task_warn_event(task: &str, msg: &str) -> LogEvent {
        LogEvent::new(Level::Warn, Source::task(task), msg)
    }

    #[test]
    fn emits_all_levels_without_panic() {
        let sink = TerminalSink::new(ColorConfig::new(true));
        let collector = Arc::new(CollectorSink::new());
        let logger = Arc::new(Logger::new(vec![
            Box::new(sink),
            Box::new(collector.clone()),
        ]));

        let handle = logger.handle(Source::turbo(Subsystem::Cache));
        handle.info("test info").emit();
        handle.warn("test warning").emit();
        handle.error("test error").field("code", 1).emit();

        assert_eq!(collector.events().len(), 3);
    }

    #[test]
    fn default_sink_enables_all_levels() {
        let sink = Arc::new(TerminalSink::new(ColorConfig::new(true)));

        assert!(!sink.stdout_reserved());
        assert!(sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));
        assert!(sink.enabled(Level::Error));
    }

    #[test]
    fn stdout_reserved_suppresses_info_and_task_output_but_keeps_stderr() {
        let sink = Arc::new(TerminalSink::with_stdout_reserved(
            ColorConfig::new(true),
            true,
        ));
        sink.register_task("a", "a");

        assert!(sink.stdout_reserved());
        assert!(!sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));
        assert!(sink.enabled(Level::Error));

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        sink.emit_to(&info_event("prelude"), &mut stdout, &mut stderr);
        sink.task_output_to("a", b"task stdout\n", &mut stdout);
        sink.emit_to(&warn_event("cache warning"), &mut stdout, &mut stderr);

        assert!(
            stdout.is_empty(),
            "reserved stdout must receive no info or task output"
        );
        assert!(
            String::from_utf8_lossy(&stderr).contains("cache warning"),
            "stderr warnings must still emit when stdout is reserved"
        );
    }

    #[test]
    fn screen_guard_is_exclusive_and_restores_on_drop() {
        let sink = Arc::new(TerminalSink::new(ColorConfig::new(true)));

        let guard = sink
            .try_acquire_screen()
            .expect("first screen acquisition should succeed");
        assert!(
            sink.try_acquire_screen().is_none(),
            "second screen acquisition must fail while guard is held"
        );
        assert!(!sink.enabled(Level::Info));
        assert!(!sink.enabled(Level::Warn));
        assert!(!sink.enabled(Level::Error));

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        sink.emit_to(&info_event("hidden info"), &mut stdout, &mut stderr);
        sink.emit_to(&warn_event("hidden warn"), &mut stdout, &mut stderr);
        assert!(stdout.is_empty());
        assert!(stderr.is_empty());

        drop(guard);

        assert!(sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));
        assert!(sink.enabled(Level::Error));
        assert!(
            sink.try_acquire_screen().is_some(),
            "screen must be acquirable again after guard drop"
        );
    }

    #[test]
    fn stdout_reserved_survives_screen_guard_toggle_and_drop() {
        let sink = Arc::new(TerminalSink::with_stdout_reserved(
            ColorConfig::new(true),
            true,
        ));
        let mut guard = sink.try_acquire_screen().expect("acquire screen");

        assert!(!sink.enabled(Level::Info));
        assert!(!sink.enabled(Level::Warn));

        guard.stream(None);
        assert!(!sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        sink.emit_to(&info_event("must not leak"), &mut stdout, &mut stderr);
        sink.emit_to(&warn_event("visible warn"), &mut stdout, &mut stderr);
        assert!(stdout.is_empty());
        assert!(String::from_utf8_lossy(&stderr).contains("visible warn"));

        drop(guard);

        assert!(!sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));
        assert!(sink.enabled(Level::Error));

        let mut stdout_after = Vec::new();
        let mut stderr_after = Vec::new();
        sink.emit_to(
            &info_event("still reserved"),
            &mut stdout_after,
            &mut stderr_after,
        );
        sink.emit_to(
            &warn_event("after drop warn"),
            &mut stdout_after,
            &mut stderr_after,
        );
        assert!(stdout_after.is_empty());
        assert!(String::from_utf8_lossy(&stderr_after).contains("after drop warn"));
    }

    #[test]
    fn screen_guard_owns_raw_terminal_and_stream_filter_and_resets_both_on_drop() {
        let sink = Arc::new(TerminalSink::new(ColorConfig::new(true)));
        sink.register_task("a", "a");
        sink.register_task("b", "b");

        let mut guard = sink.try_acquire_screen().expect("acquire screen");
        guard.set_raw_terminal(true);
        guard.stream(Some("a".to_string()));

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        sink.task_output_to("a", b"a-line\n", &mut stdout);
        sink.task_output_to("b", b"b-line\n", &mut stdout);
        sink.emit_to(&task_warn_event("a", "a-warn"), &mut stdout, &mut stderr);
        sink.emit_to(&task_warn_event("b", "b-warn"), &mut stdout, &mut stderr);
        sink.emit_to(&info_event("turbo-info"), &mut stdout, &mut stderr);

        assert_eq!(
            stdout, b"a-line\r\nturbo-info\r\n",
            "selected task streams verbatim and non-task info passes under raw mode"
        );
        let stderr_text = String::from_utf8_lossy(&stderr);
        assert!(stderr_text.contains("a-warn") && stderr_text.contains("\r\n"));
        assert!(!stderr_text.contains("b-warn"));

        guard.take_screen();
        let mut muted_out = Vec::new();
        let mut muted_err = Vec::new();
        sink.task_output_to("a", b"hidden\n", &mut muted_out);
        sink.emit_to(&warn_event("hidden"), &mut muted_out, &mut muted_err);
        assert!(muted_out.is_empty());
        assert!(muted_err.is_empty());

        guard.stream(None);
        let mut all_raw_out = Vec::new();
        sink.task_output_to("b", b"b-raw\n", &mut all_raw_out);
        assert_eq!(
            all_raw_out, b"b: b-raw\r\n",
            "take_screen clears the filter while keeping raw mode active"
        );

        drop(guard);

        let mut after_out = Vec::new();
        sink.task_output_to("a", b"a-cooked\n", &mut after_out);
        sink.task_output_to("b", b"b-cooked\n", &mut after_out);
        assert_eq!(
            after_out, b"a: a-cooked\nb: b-cooked\n",
            "dropping ScreenGuard resets raw mode and task filter"
        );
    }

    #[test]
    fn panicking_tui_thread_drops_screen_guard_and_restores_streaming() {
        let sink = Arc::new(TerminalSink::new(ColorConfig::new(true)));
        let mut guard = sink.try_acquire_screen().expect("acquire screen");
        guard.set_raw_terminal(true);
        guard.stream(Some("only-a".to_string()));
        guard.take_screen();

        let handle = std::thread::spawn(move || {
            let _held = guard;
            panic!("simulated TUI render panic");
        });
        assert!(handle.join().is_err(), "thread should panic");

        assert!(sink.enabled(Level::Info));
        assert!(sink.enabled(Level::Warn));
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        sink.emit_to(&info_event("recovered"), &mut stdout, &mut stderr);
        assert_eq!(
            stdout, b"recovered\n",
            "streaming must resume with cooked newlines after TUI panic"
        );
        assert!(sink.try_acquire_screen().is_some());
    }

    #[test]
    fn single_task_stream_is_verbatim_and_all_tasks_are_prefixed() {
        assert_eq!(
            stream_disposition(None, "a"),
            StreamDisposition::Prefixed,
            "no filter streams every task with its prefix"
        );
        assert_eq!(
            stream_disposition(Some("a"), "a"),
            StreamDisposition::Verbatim,
            "the selected task's output is shown exactly as in the TUI"
        );
        assert_eq!(
            stream_disposition(Some("a"), "b"),
            StreamDisposition::Suppress,
            "other tasks are dropped while a single task is streamed"
        );
    }

    #[test]
    fn write_bytes_normalizes_newlines_under_raw_mode() {
        let mut buf = Vec::new();
        write_bytes(&mut buf, b"a\nb\n", false);
        assert_eq!(buf, b"a\nb\n", "no normalization when not in raw mode");

        let mut buf = Vec::new();
        write_bytes(&mut buf, b"a\nb\r\n", true);
        assert_eq!(
            buf, b"a\r\nb\r\n",
            "lone \\n becomes \\r\\n, existing \\r\\n untouched"
        );
    }

    #[test]
    fn has_bare_lf_matches_normalization() {
        for (bytes, bare) in [
            (&b""[..], false),
            (b"\n", true),
            (b"\r\n", false),
            (b"\r", false),
            (b"a\r\nb\r\n", false),
            (b"a\r\nb\n", true),
            (b"\nb\r\n", true),
            (b"\r\r\n\n", true),
            (b"no newline", false),
        ] {
            assert_eq!(has_bare_lf(bytes), bare, "{bytes:?}");
            assert_eq!(normalize_newlines(bytes) != bytes, bare, "{bytes:?}");
        }
        // Long input exercises the vectorized scan, with the only bare LF last.
        let mut long = b"line\r\n".repeat(10_000);
        assert!(!has_bare_lf(&long));
        long.push(b'\n');
        assert!(has_bare_lf(&long));
    }

    #[test]
    fn split_inclusive_byte_matches_std() {
        let long = "x".repeat(100);
        let inputs = [
            String::new(),
            "\n".to_string(),
            "a\nb".to_string(),
            "a\n\n".to_string(),
            "no break".to_string(),
            format!("{long}\n{long}"),
            format!("{}\n", "y".repeat(31)),
            format!("{}\n", "y".repeat(32)),
            format!("{}\n{}\n", "y".repeat(63), "z".repeat(64)),
            format!("\r{long}\r\n{long}\r"),
        ];
        for input in &inputs {
            for needle in *b"\n\r" {
                let bytes = input.as_bytes();
                let ours: Vec<&[u8]> = split_inclusive_byte(bytes, needle).collect();
                let std: Vec<&[u8]> = bytes.split_inclusive(|b| *b == needle).collect();
                assert_eq!(ours, std, "{input:?} split on {needle}");
            }
        }
    }

    #[test]
    fn render_prefixed_line_matches_per_chunk_writes() {
        let render = |line: &[u8], raw: bool| {
            let mut out = Vec::new();
            render_prefixed_line(&mut out, "P:", line, raw);
            out
        };
        assert_eq!(render(b"a\n", false), b"P:a\n");
        assert_eq!(render(b"b\r\n", false), b"P:b\r\n");
        assert_eq!(render(b"x\ry\n", false), b"P:x\rP:y\n");
        assert_eq!(render(b"a\n", true), b"P:a\r\n");
        // Each `\r`-delimited chunk is normalized on its own, as when the
        // chunks were written separately.
        assert_eq!(render(b"b\r\n", true), b"P:b\r\r\n");
        assert_eq!(render(b"x\ry\n", true), b"P:x\rP:y\r\n");
    }

    #[test]
    fn screen_guard_only_suppresses_terminal_sink() {
        let sink = Arc::new(TerminalSink::new(ColorConfig::new(true)));
        let collector = Arc::new(CollectorSink::new());
        let logger = Arc::new(Logger::new(vec![
            Box::new(sink.clone()),
            Box::new(collector.clone()),
        ]));

        let handle = logger.handle(Source::turbo(Subsystem::Cache));
        handle.warn("before guard").emit();

        let _guard = sink.try_acquire_screen().expect("acquire screen");
        handle.warn("while guard held").emit();

        // Both events reached the collector; the screen guard only silences
        // TerminalSink.
        assert_eq!(collector.events().len(), 2);
    }
}
