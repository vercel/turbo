use std::sync::Arc;

use turborepo_log::{Logger, StructuredLogSink, sinks::collector::CollectorSink};

use crate::{ColorConfig, TerminalSink, TuiSink};

/// Owns the shared sink handles and coordinates their lifecycle.
///
/// Both `turbo run` and `turbo watch` need the same set of sinks wired
/// into the global logger. This struct is the single source of truth
/// for that setup so the init ceremony doesn't drift between call sites.
///
/// # Lifecycle
///
/// 1. `LogSinks::new()` or `LogSinks::with_stdout_reserved()` fixes whether
///    stdout is permanently reserved for machine-readable output (`--graph`,
///    `--dry=json`).
/// 2. Optionally call `with_structured_sink()` or `without_terminal()` (for
///    `--json` mode).
/// 3. `init_logger()` registers sinks with the global `turborepo_log` logger.
/// 4. Emit prelude logs (Info to stdout unless `stdout_reserved` or omitted).
/// 5. If TUI starts, its thread holds a [`ScreenGuard`](crate::ScreenGuard) on
///    `terminal`, and the caller connects `tui.connect(sender)` to forward
///    buffered events. If TUI does not start, call `enable_for_stream()` to
///    disable `tui` buffering without altering `stdout_reserved`.
pub struct LogSinks {
    pub terminal: Arc<TerminalSink>,
    pub tui: Arc<TuiSink>,
    pub structured: Option<Arc<StructuredLogSink>>,
    terminal_enabled: bool,
}

impl LogSinks {
    pub fn new(color_config: ColorConfig) -> Self {
        Self::with_stdout_reserved(color_config, false)
    }

    /// Create sinks with an immutable `stdout_reserved` policy. When `true`,
    /// `TerminalSink` never writes to stdout (keeping it clean for `--graph`
    /// or `--dry=json`) while still emitting warnings and errors to stderr.
    pub fn with_stdout_reserved(color_config: ColorConfig, stdout_reserved: bool) -> Self {
        Self {
            terminal: Arc::new(TerminalSink::with_stdout_reserved(
                color_config,
                stdout_reserved,
            )),
            tui: Arc::new(TuiSink::new()),
            structured: None,
            terminal_enabled: true,
        }
    }

    /// Set the structured log sink. Must be called before `init_logger()`.
    pub fn with_structured_sink(&mut self, sink: Arc<StructuredLogSink>) {
        self.structured = Some(sink);
    }

    /// Omit terminal and TUI sinks when registering the global logger. Used
    /// for `--json` mode where `StructuredLogSink` owns all terminal output.
    /// Must be called before `init_logger()`.
    pub fn without_terminal(&mut self) {
        self.terminal_enabled = false;
        self.tui.disable();
    }

    fn build_logger(&self) -> Logger {
        let collector = Arc::new(CollectorSink::new());
        let mut sinks: Vec<Box<dyn turborepo_log::LogSink>> = vec![Box::new(collector)];
        if self.terminal_enabled {
            sinks.push(Box::new(self.terminal.clone()));
            sinks.push(Box::new(self.tui.clone()));
        }
        if let Some(ref structured) = self.structured {
            sinks.push(Box::new(structured.clone()));
        }
        Logger::new(sinks)
    }

    /// Initialize the global logger with these sinks plus a fresh
    /// `CollectorSink`. Safe to call more than once — subsequent calls
    /// return `Err` but the original sinks remain active via `Arc`.
    pub fn init_logger(&self) {
        let _ = turborepo_log::init(self.build_logger());
    }

    /// Finish stream-mode setup when the TUI didn't start (stream mode,
    /// `--dry=json`, terminal too small, no tasks).
    ///
    /// Stops `TuiSink` from buffering events. `TerminalSink`'s
    /// `stdout_reserved` policy is immutable and unaffected.
    pub fn enable_for_stream(&self) {
        self.tui.disable();
    }
}

#[cfg(test)]
mod tests {
    use turborepo_log::{Level, LogEvent, LogSink, Source, Subsystem};

    use super::*;

    fn info_event(msg: &str) -> LogEvent {
        LogEvent::new(Level::Info, Source::turbo(Subsystem::Run), msg)
    }

    fn warn_event(msg: &str) -> LogEvent {
        LogEvent::new(Level::Warn, Source::turbo(Subsystem::Cache), msg)
    }

    #[test]
    fn dry_json_sequence_keeps_stdout_reserved_after_enable_for_stream() {
        let sinks = LogSinks::with_stdout_reserved(ColorConfig::new(true), true);

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        sinks.terminal.emit_to(
            &info_event("• Packages in scope: web"),
            &mut stdout,
            &mut stderr,
        );
        sinks
            .terminal
            .emit_to(&warn_event("prelude warning"), &mut stdout, &mut stderr);

        sinks.enable_for_stream();

        assert!(!sinks.terminal.enabled(Level::Info));
        assert!(sinks.terminal.enabled(Level::Warn));
        assert!(sinks.terminal.enabled(Level::Error));

        sinks
            .terminal
            .emit_to(&info_event("post-stream info"), &mut stdout, &mut stderr);
        sinks
            .terminal
            .emit_to(&warn_event("post-stream warning"), &mut stdout, &mut stderr);

        assert!(
            stdout.is_empty(),
            "enable_for_stream must not clear stdout_reserved in --dry=json sequence"
        );
        let stderr_text = String::from_utf8_lossy(&stderr);
        let first = stderr_text
            .find("prelude warning")
            .expect("prelude warning on stderr");
        let second = stderr_text
            .find("post-stream warning")
            .expect("post-stream warning on stderr");
        assert!(first < second, "stderr warnings must stay ordered");
    }

    #[test]
    fn tui_screen_guard_lifecycle_preserves_ordered_stream_output() {
        let sinks = LogSinks::new(ColorConfig::new(true));
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        sinks
            .terminal
            .emit_to(&info_event("prelude"), &mut stdout, &mut stderr);

        let mut screen = sinks
            .terminal
            .try_acquire_screen()
            .expect("TUI thread acquires screen");
        sinks
            .terminal
            .emit_to(&info_event("during-tui"), &mut stdout, &mut stderr);

        screen.set_raw_terminal(true);
        screen.stream(None);
        sinks
            .terminal
            .emit_to(&info_event("toggled-stream"), &mut stdout, &mut stderr);

        screen.take_screen();
        sinks
            .terminal
            .emit_to(&info_event("back-in-tui"), &mut stdout, &mut stderr);

        drop(screen);
        sinks
            .terminal
            .emit_to(&info_event("after-tui"), &mut stdout, &mut stderr);

        assert_eq!(stdout, b"prelude\ntoggled-stream\r\nafter-tui\n");
        assert!(stderr.is_empty());
    }

    #[test]
    fn without_terminal_omits_terminal_and_disables_tui_buffering() {
        let mut sinks = LogSinks::with_stdout_reserved(ColorConfig::new(true), true);
        sinks.without_terminal();

        let logger = Arc::new(sinks.build_logger());
        let handle = logger.handle(Source::turbo(Subsystem::Run));
        handle.info("json-only info").emit();
        handle.warn("json-only warn").emit();

        // TuiSink was disabled rather than buffering events forever in --json mode.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        sinks.tui.connect(crate::tui::TuiSender::new_for_test(tx));
        assert!(
            rx.try_recv().is_err(),
            "disabled TuiSink must not have buffered any events"
        );
    }
}
