use std::io::IsTerminal;

use crossterm::event::{EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures::StreamExt;
use tokio::{sync::mpsc, task::JoinHandle};

use super::{
    app::LayoutSections,
    event::{Direction, Event, StreamScope},
};

#[derive(Debug, Clone, Copy)]
pub struct InputOptions<'a> {
    pub focus: &'a LayoutSections,
    pub has_selection: bool,
    /// Whether a mouse selection drag is (as far as we know) in progress.
    pub is_selecting: bool,
    pub is_help_popup_open: bool,
    pub is_log_panel_open: bool,
}

pub fn start_crossterm_stream(tx: mpsc::Sender<crossterm::event::Event>) -> Option<JoinHandle<()>> {
    // quick check if stdin is tty
    if !std::io::stdin().is_terminal() {
        return None;
    }

    let mut events = EventStream::new();
    Some(tokio::spawn(async move {
        while let Some(Ok(event)) = events.next().await {
            if tx.send(event).await.is_err() {
                break;
            }
        }
    }))
}

impl InputOptions<'_> {
    /// Maps a crossterm::event::Event to a tui::Event
    pub fn handle_crossterm_event(self, event: crossterm::event::Event) -> Option<Event> {
        match event {
            crossterm::event::Event::Key(k) => translate_key_event(self, k),
            crossterm::event::Event::Mouse(m) => match m.kind {
                crossterm::event::MouseEventKind::ScrollDown
                | crossterm::event::MouseEventKind::ScrollUp => Some(Event::Mouse(m)),
                crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left)
                | crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left)
                | crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left) => {
                    Some(Event::Mouse(m))
                }
                // A hover event while we believe a drag is in progress means
                // we missed the release: terminals swallow shifted mouse
                // events (shift is the native-selection escape hatch), so a
                // shift-release is never delivered. Forward the hover so the
                // app can end the drag.
                crossterm::event::MouseEventKind::Moved if self.is_selecting => {
                    Some(Event::Mouse(m))
                }
                _ => None,
            },
            crossterm::event::Event::Resize(cols, rows) => Some(Event::Resize { rows, cols }),
            _ => None,
        }
    }
}

/// Converts a crossterm key event into a TUI interaction event
fn translate_key_event(options: InputOptions, key_event: KeyEvent) -> Option<Event> {
    // On Windows events for releasing a key are produced
    // We skip these to avoid emitting 2 events per key press.
    // There is still a `Repeat` event for when a key is held that will pass through
    // this guard.
    if key_event.kind == KeyEventKind::Release {
        return None;
    }
    match key_event.code {
        KeyCode::Char('c') if key_event.modifiers == crossterm::event::KeyModifiers::CONTROL => {
            ctrl_c()
        }
        KeyCode::Char('c') if options.has_selection => Some(Event::CopySelection),
        // Interactive branches
        KeyCode::Char('z')
            if matches!(options.focus, LayoutSections::Pane)
                && key_event.modifiers == crossterm::event::KeyModifiers::CONTROL =>
        {
            Some(Event::ExitInteractive)
        }
        // If we're in interactive mode, convert the key event to bytes to send to stdin
        _ if matches!(options.focus, LayoutSections::Pane) => Some(Event::Input {
            bytes: encode_key(key_event),
        }),
        // If we're on the list and user presses `/` enter search mode
        KeyCode::Char('/') if matches!(options.focus, LayoutSections::TaskList) => {
            Some(Event::SearchEnter)
        }
        // If we're in locked search and user presses `/` clear the search
        KeyCode::Char('/') if matches!(options.focus, LayoutSections::SearchLocked { .. }) => {
            Some(Event::SearchExit {
                restore_scroll: false,
            })
        }
        KeyCode::Esc if options.is_help_popup_open => Some(Event::ToggleHelpPopup),
        KeyCode::Esc if options.is_log_panel_open => Some(Event::ToggleLogPanel),
        KeyCode::Esc if matches!(options.focus, LayoutSections::Search { .. }) => {
            Some(Event::SearchExit {
                restore_scroll: true,
            })
        }
        KeyCode::Esc if matches!(options.focus, LayoutSections::SearchLocked { .. }) => {
            Some(Event::SearchExit {
                restore_scroll: false,
            })
        }
        KeyCode::Enter if matches!(options.focus, LayoutSections::Search { .. }) => {
            Some(Event::SearchLock)
        }
        KeyCode::Up if matches!(options.focus, LayoutSections::Search { .. }) => {
            Some(Event::SearchScroll {
                direction: Direction::Up,
            })
        }
        KeyCode::Down if matches!(options.focus, LayoutSections::Search { .. }) => {
            Some(Event::SearchScroll {
                direction: Direction::Down,
            })
        }
        KeyCode::Backspace if matches!(options.focus, LayoutSections::Search { .. }) => {
            Some(Event::SearchBackspace)
        }
        KeyCode::Char(c) if matches!(options.focus, LayoutSections::Search { .. }) => {
            Some(Event::SearchEnterChar(c))
        }
        // Fall through if we aren't in interactive mode
        KeyCode::Char('l') => Some(Event::ToggleLogPanel),
        // `h` leaves the alt screen and shows only the selected task's logs,
        // verbatim (no prefixes); `s` streams all tasks with prefixes.
        // Pressing the same key again returns to the TUI.
        KeyCode::Char('h') => Some(Event::ToggleStream {
            scope: StreamScope::SelectedTask,
        }),
        KeyCode::Char('s') => Some(Event::ToggleStream {
            scope: StreamScope::All,
        }),
        // Sidebar toggle moved to Shift+H to free up `h` for streaming.
        KeyCode::Char('H') => Some(Event::ToggleSidebar),
        KeyCode::Char('u') => Some(Event::ScrollUp),
        KeyCode::Char('d') => Some(Event::ScrollDown),
        KeyCode::PageUp | KeyCode::Char('U') => Some(Event::PageUp),
        KeyCode::PageDown | KeyCode::Char('D') => Some(Event::PageDown),
        KeyCode::Char('t') => Some(Event::JumpToLogsTop),
        KeyCode::Char('b') => Some(Event::JumpToLogsBottom),
        KeyCode::Char('C') => Some(Event::ClearLogs),
        KeyCode::Char('m') => Some(Event::ToggleHelpPopup),
        KeyCode::Char('p') => Some(Event::TogglePinnedTask),
        KeyCode::Up | KeyCode::Char('k') => Some(Event::Up),
        KeyCode::Down | KeyCode::Char('j') => Some(Event::Down),
        KeyCode::Enter | KeyCode::Char('i') => Some(Event::EnterInteractive),
        _ => None,
    }
}

#[cfg(unix)]
fn ctrl_c() -> Option<Event> {
    use nix::sys::signal;
    match signal::raise(signal::SIGINT) {
        Ok(_) => None,
        // We're unable to send the signal, stop rendering to force shutdown
        Err(_) => {
            tracing::debug!("unable to send sigint, shutting down");
            Some(Event::InternalStop)
        }
    }
}

#[cfg(windows)]
fn ctrl_c() -> Option<Event> {
    Some(Event::Interrupt)
}

// Inspired by mprocs encode_term module
// https://github.com/pvolok/mprocs/blob/08d17adebd110501106f86124ef1955fb2beb881/src/encode_term.rs
fn encode_key(key: KeyEvent) -> Vec<u8> {
    use crossterm::event::KeyCode::*;

    if key.kind == KeyEventKind::Release {
        return Vec::new();
    }

    let code = key.code;
    let mods = key.modifiers;

    let mut buf = String::new();

    let code = normalize_shift_to_upper_case(code, &mods);

    // Normalize Backspace and Delete
    let code = match code {
        Char('\x7f') => KeyCode::Backspace,
        Char('\x08') => KeyCode::Delete,
        c => c,
    };

    match code {
        Char(c) if mods.contains(KeyModifiers::CONTROL) => {
            if let Some(c) = ctrl_mapping(c) {
                if mods.contains(KeyModifiers::ALT) {
                    buf.push(0x1b as char);
                }
                buf.push(c);
            } else if (c.is_ascii_alphanumeric() || c.is_ascii_punctuation())
                && mods.contains(KeyModifiers::ALT)
            {
                buf.push(0x1b as char);
                buf.push(c);
            } else {
                buf.push(c);
            }
        }

        // When alt is pressed, send escape first to indicate to the peer that
        // ALT is pressed.  We do this only for ascii alnum characters because
        // eg: on macOS generates altgr style glyphs and keeps the ALT key
        // in the modifier set.  This confuses eg: zsh which then just displays
        // <fffffffff> as the input, so we want to avoid that.
        Char(c)
            if (c.is_ascii_alphanumeric() || c.is_ascii_punctuation())
                && mods.contains(KeyModifiers::ALT) =>
        {
            buf.push(0x1b as char);
            buf.push(c);
        }

        Enter | Esc | Backspace => {
            let c = match code {
                Enter => '\r',
                Esc => '\x1b',
                // Backspace sends the default VERASE which is confusingly
                // the DEL ascii codepoint
                Backspace => '\x7f',
                _ => unreachable!(),
            };
            if mods.contains(KeyModifiers::ALT) {
                buf.push(0x1b as char);
            }
            buf.push(c);
        }

        Tab => {
            if mods.contains(KeyModifiers::ALT) {
                buf.push(0x1b as char);
            }
            let mods = mods & !KeyModifiers::ALT;
            if mods == KeyModifiers::CONTROL {
                buf.push_str("\x1b[9;5u");
            } else if mods == KeyModifiers::CONTROL | KeyModifiers::SHIFT {
                buf.push_str("\x1b[1;5Z");
            } else if mods == KeyModifiers::SHIFT {
                buf.push_str("\x1b[Z");
            } else {
                buf.push('\t');
            }
        }

        BackTab => {
            buf.push_str("\x1b[Z");
        }

        Char(c) => {
            buf.push(c);
        }

        Home | End | Up | Down | Right | Left => {
            let c = match code {
                Up => 'A',
                Down => 'B',
                Right => 'C',
                Left => 'D',
                Home => 'H',
                End => 'F',
                _ => unreachable!(),
            };

            if mods.contains(KeyModifiers::ALT)
                || mods.contains(KeyModifiers::SHIFT)
                || mods.contains(KeyModifiers::CONTROL)
            {
                buf.push_str("\x1b[1;");
                buf.push_str(&(1 + encode_modifiers(mods)).to_string());
                buf.push(c);
            } else {
                buf.push_str("\x1b[");
                buf.push(c);
            }
        }

        PageUp | PageDown | Insert | Delete => {
            let c = match code {
                Insert => '2',
                Delete => '3',
                PageUp => '5',
                PageDown => '6',
                _ => unreachable!(),
            };

            if mods.contains(KeyModifiers::ALT)
                || mods.contains(KeyModifiers::SHIFT)
                || mods.contains(KeyModifiers::CONTROL)
            {
                buf.push_str("\x1b[");
                buf.push(c);
                buf.push_str(&(1 + encode_modifiers(mods)).to_string());
            } else {
                buf.push_str("\x1b[");
                buf.push(c);
                buf.push('~');
            }
        }

        F(n) => {
            if mods.is_empty() && n < 5 {
                // F1-F4 are encoded using SS3 if there are no modifiers
                let s = match n {
                    1 => "\x1bOP",
                    2 => "\x1bOQ",
                    3 => "\x1bOR",
                    4 => "\x1bOS",
                    _ => unreachable!("wat?"),
                };
                buf.push_str(s);
            } else {
                // Higher numbered F-keys plus modified F-keys are encoded
                // using CSI instead of SS3.
                let intro = match n {
                    1 => "\x1b[11",
                    2 => "\x1b[12",
                    3 => "\x1b[13",
                    4 => "\x1b[14",
                    5 => "\x1b[15",
                    6 => "\x1b[17",
                    7 => "\x1b[18",
                    8 => "\x1b[19",
                    9 => "\x1b[20",
                    10 => "\x1b[21",
                    11 => "\x1b[23",
                    12 => "\x1b[24",
                    _ => panic!("unhandled fkey number {n}"),
                };
                let encoded_mods = encode_modifiers(mods);
                if encoded_mods == 0 {
                    // If no modifiers are held, don't send the modifier
                    // sequence, as the modifier encoding is a CSI-u extension.
                    buf.push_str(intro);
                    buf.push('~');
                } else {
                    buf.push_str(intro);
                    buf.push(';');
                    buf.push_str(&(1 + encoded_mods).to_string());
                    buf.push('~');
                }
            }
        }

        Null => (),
        CapsLock => (),
        ScrollLock => (),
        NumLock => (),
        PrintScreen => (),
        Pause => (),
        Menu => (),
        KeypadBegin => (),
        Media(_) => (),
        Modifier(_) => (),
    };

    buf.into_bytes()
}

/// Map c to its Ctrl equivalent.
/// In theory, this mapping is simply translating alpha characters
/// to upper case and then masking them by 0x1f, but xterm inherits
/// some built-in translation from legacy X11 so that are some
/// aliased mappings and a couple that might be technically tied
/// to US keyboard layout (particularly the punctuation characters
/// produced in combination with SHIFT) that may not be 100%
/// the right thing to do here for users with non-US layouts.
fn ctrl_mapping(c: char) -> Option<char> {
    Some(match c {
        '@' | '`' | ' ' | '2' => '\x00',
        'A' | 'a' => '\x01',
        'B' | 'b' => '\x02',
        'C' | 'c' => '\x03',
        'D' | 'd' => '\x04',
        'E' | 'e' => '\x05',
        'F' | 'f' => '\x06',
        'G' | 'g' => '\x07',
        'H' | 'h' => '\x08',
        'I' | 'i' => '\x09',
        'J' | 'j' => '\x0a',
        'K' | 'k' => '\x0b',
        'L' | 'l' => '\x0c',
        'M' | 'm' => '\x0d',
        'N' | 'n' => '\x0e',
        'O' | 'o' => '\x0f',
        'P' | 'p' => '\x10',
        'Q' | 'q' => '\x11',
        'R' | 'r' => '\x12',
        'S' | 's' => '\x13',
        'T' | 't' => '\x14',
        'U' | 'u' => '\x15',
        'V' | 'v' => '\x16',
        'W' | 'w' => '\x17',
        'X' | 'x' => '\x18',
        'Y' | 'y' => '\x19',
        'Z' | 'z' => '\x1a',
        '[' | '3' | '{' => '\x1b',
        '\\' | '4' | '|' => '\x1c',
        ']' | '5' | '}' => '\x1d',
        '^' | '6' | '~' => '\x1e',
        '_' | '7' | '/' => '\x1f',
        '8' | '?' => '\x7f', // `Delete`
        _ => return None,
    })
}

/// if SHIFT is held and we have KeyCode::Char('c') we want to normalize
/// that keycode to KeyCode::Char('C'); that is what this function does.
pub fn normalize_shift_to_upper_case(code: KeyCode, modifiers: &KeyModifiers) -> KeyCode {
    if modifiers.contains(KeyModifiers::SHIFT) {
        match code {
            KeyCode::Char(c) if c.is_ascii_lowercase() => KeyCode::Char(c.to_ascii_uppercase()),
            _ => code,
        }
    } else {
        code
    }
}

fn encode_modifiers(mods: KeyModifiers) -> u8 {
    let mut number = 0;
    if mods.contains(KeyModifiers::SHIFT) {
        number |= 1;
    }
    if mods.contains(KeyModifiers::ALT) {
        number |= 2;
    }
    if mods.contains(KeyModifiers::CONTROL) {
        number |= 4;
    }
    number
}

/// Checks that every key a hint advertises is bound to a TUI action, and
/// returns the events those keys produce.
#[cfg(test)]
pub(super) fn bound_hint_events(hint: &str) -> Vec<Event> {
    hint_key_labels(hint)
        .into_iter()
        .map(|label| {
            let key = hint_key_event(&label);
            hint_contexts()
                .into_iter()
                .filter_map(|options| translate_key_event(options, key))
                .find(|event| !matches!(event, Event::Input { .. }))
                .unwrap_or_else(|| panic!("hint {hint:?} names unbound key {label:?}"))
        })
        .collect()
}

/// The key labels at the start of a hint, such as the `Shift+h` in
/// `Shift+h - Show task list` or the `u/d` in `u/d - Scroll logs`.
#[cfg(test)]
fn hint_key_labels(hint: &str) -> Vec<String> {
    let Some((keys, _)) = hint.split_once(" - ") else {
        return Vec::new();
    };
    let keys = keys.rsplit_once('(').map_or(keys, |(_, keys)| keys);
    keys.split(' ')
        .filter(|token| !token.is_empty() && *token != "or")
        .flat_map(|token| {
            if token == "/" {
                vec![token]
            } else {
                token.split('/').filter(|key| !key.is_empty()).collect()
            }
        })
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
fn hint_key_event(label: &str) -> KeyEvent {
    let (modifiers, code) = match label {
        "ESC" => (KeyModifiers::empty(), KeyCode::Esc),
        "↑" => (KeyModifiers::empty(), KeyCode::Up),
        "↓" => (KeyModifiers::empty(), KeyCode::Down),
        label => {
            let (modifiers, name) = if let Some(name) = label.strip_prefix("Shift+") {
                (KeyModifiers::SHIFT, name)
            } else if let Some(name) = label
                .strip_prefix("Ctrl-")
                .or_else(|| label.strip_prefix("Ctrl+"))
            {
                (KeyModifiers::CONTROL, name)
            } else {
                (KeyModifiers::empty(), label)
            };
            let mut chars = name.chars();
            let Some(ch) = chars.next() else {
                panic!("hint key label {label:?} is empty");
            };
            assert!(
                chars.next().is_none(),
                "hint key label {label:?} is not one key"
            );
            (
                modifiers,
                normalize_shift_to_upper_case(KeyCode::Char(ch), &modifiers),
            )
        }
    };
    KeyEvent::new(code, modifiers)
}

/// The focus contexts a hint can be shown in. The terminal pane is last so its
/// fallback that forwards keys to the task's stdin does not count as a binding.
#[cfg(test)]
fn hint_contexts() -> Vec<InputOptions<'static>> {
    fn options(focus: &'static LayoutSections, has_selection: bool) -> InputOptions<'static> {
        InputOptions {
            focus,
            has_selection,
            is_selecting: false,
            is_help_popup_open: false,
            is_log_panel_open: false,
        }
    }

    static TASK_LIST: std::sync::OnceLock<LayoutSections> = std::sync::OnceLock::new();
    static SEARCH_LOCKED: std::sync::OnceLock<LayoutSections> = std::sync::OnceLock::new();
    static PANE: std::sync::OnceLock<LayoutSections> = std::sync::OnceLock::new();

    let task_list = TASK_LIST.get_or_init(|| LayoutSections::TaskList);
    let search_locked = SEARCH_LOCKED.get_or_init(|| LayoutSections::SearchLocked {
        results: crate::tui::search::SearchResults::new(&crate::tui::task::TasksByStatus::new()),
    });
    let pane = PANE.get_or_init(|| LayoutSections::Pane);

    vec![
        options(task_list, false),
        options(task_list, true),
        options(search_locked, false),
        options(pane, false),
    ]
}

#[cfg(test)]
mod test {
    use std::{mem, sync::OnceLock};

    use crossterm::event::{KeyCode, KeyEvent};
    use test_case::test_case;

    use super::*;
    use crate::tui::{search::SearchResults, task::TasksByStatus};

    fn search() -> &'static LayoutSections {
        static SEARCH: OnceLock<LayoutSections> = OnceLock::new();
        SEARCH.get_or_init(|| LayoutSections::Search {
            previous_selection: "".into(),
            results: SearchResults::new(&TasksByStatus::new()),
        })
    }

    fn in_find() -> InputOptions<'static> {
        InputOptions {
            focus: search(),
            has_selection: false,
            is_selecting: false,
            is_help_popup_open: false,
            is_log_panel_open: false,
        }
    }

    fn in_list() -> InputOptions<'static> {
        static LIST: OnceLock<LayoutSections> = OnceLock::new();
        InputOptions {
            focus: LIST.get_or_init(|| LayoutSections::TaskList),
            has_selection: false,
            is_selecting: false,
            is_help_popup_open: false,
            is_log_panel_open: false,
        }
    }

    const H: KeyEvent = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::empty());
    const SHIFT_H: KeyEvent = KeyEvent::new(KeyCode::Char('H'), KeyModifiers::SHIFT);
    const S: KeyEvent = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::empty());

    #[test]
    fn forwards_left_mouse_release() {
        let event = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::empty(),
        };

        assert!(matches!(
            in_find().handle_crossterm_event(crossterm::event::Event::Mouse(event)),
            Some(Event::Mouse(_))
        ));
    }

    #[test]
    fn forwards_mouse_scroll_with_coordinates() {
        let event = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollDown,
            column: 7,
            row: 3,
            modifiers: KeyModifiers::empty(),
        };

        assert!(matches!(
            in_list().handle_crossterm_event(crossterm::event::Event::Mouse(event)),
            Some(Event::Mouse(actual)) if actual == event
        ));
    }

    #[test_case(in_find(), H, Some(Event::SearchEnterChar('h')) ; "h while searching")]
    #[test_case(in_list(), H, Some(Event::ToggleStream { scope: StreamScope::SelectedTask }) ; "h streams selected task")]
    #[test_case(in_list(), S, Some(Event::ToggleStream { scope: StreamScope::All }) ; "s streams all tasks")]
    #[test_case(in_list(), SHIFT_H, Some(Event::ToggleSidebar) ; "shift+h toggles sidebar")]
    // Note: This only checks event variants not any data contained in the variant
    fn test_translate_key_event_variant(
        opts: InputOptions,
        key_event: crossterm::event::KeyEvent,
        expected: Option<Event>,
    ) {
        match (translate_key_event(opts, key_event), expected) {
            (Some(actual), Some(expected)) => {
                assert_eq!(mem::discriminant(&actual), mem::discriminant(&expected));
            }
            (None, None) => (),
            (None, Some(_)) => panic!("expected event, got None"),
            (Some(_), None) => panic!("expected no event, got an event"),
        }
    }
}
