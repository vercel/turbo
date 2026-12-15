use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, IsTerminal},
};

use console::{Key, Style, Term, measure_text_width, truncate_str};
use turborepo_run_opts::Opts;
use turborepo_ui::ColorConfig;

pub(super) fn interactive() -> bool {
    io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && io::stderr().is_terminal()
        && !turborepo_ci::is_ci()
        && std::env::var("TERM").as_deref() != Ok("dumb")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GroupBy {
    Task,
    Package,
}

struct Choice {
    id: String,
    search: String,
    label: String,
    detail: String,
    parent: Option<usize>,
    // Package-qualified task IDs stay the same when the rows move.
    targets: Vec<String>,
}

impl Choice {
    fn checked(&self, selected: &BTreeSet<String>) -> bool {
        self.targets.iter().all(|id| selected.contains(id))
    }
}

fn choices(tasks: &BTreeMap<String, Vec<String>>, grouping: GroupBy, single: bool) -> Vec<Choice> {
    let mut groups = BTreeMap::<&str, Vec<&str>>::new();
    for (task, packages) in tasks {
        if single {
            groups.entry(task).or_default().push("");
        } else {
            for package in packages {
                let (group, child) = match grouping {
                    GroupBy::Task => (task, package),
                    GroupBy::Package => (package, task),
                };
                groups.entry(group).or_default().push(child);
            }
        }
    }
    let mut rows = Vec::new();
    for (group, mut children) in groups {
        children.sort_unstable();
        let targets: Vec<_> = children
            .iter()
            .map(|child| match grouping {
                GroupBy::Task if single => group.to_owned(),
                GroupBy::Task => format!("{child}#{group}"),
                GroupBy::Package => format!("{group}#{child}"),
            })
            .collect();
        let parent = (children.len() > 1).then_some(rows.len());
        if parent.is_some() {
            let unit = match grouping {
                GroupBy::Task => "packages",
                GroupBy::Package => "tasks",
            };
            rows.push(Choice {
                id: group.to_owned(),
                search: group.to_lowercase(),
                label: group.to_owned(),
                detail: format!("All {unit} ({})", children.len()),
                parent: None,
                targets: targets.clone(),
            });
        }
        for (child, id) in children.into_iter().zip(targets) {
            rows.push(Choice {
                label: if parent.is_some() { child } else { group }.to_owned(),
                detail: if parent.is_some() {
                    String::new()
                } else {
                    child.to_owned()
                },
                parent,
                targets: vec![id.clone()],
                search: id.to_lowercase(),
                id,
            });
        }
    }
    rows
}

struct Results<'a> {
    rows: Vec<&'a Choice>,
    column: usize,
}

impl<'a> Results<'a> {
    fn new(choices: &'a [Choice], query: &str) -> Self {
        let needle = query.to_lowercase();
        let rows: Vec<_> = choices
            .iter()
            .filter(|row| needle.is_empty() || row.search.contains(&needle))
            .collect();
        let column = rows
            .iter()
            .filter(|row| row.parent.is_none())
            .map(|row| measure_text_width(&row.label))
            .max()
            .unwrap_or(0)
            .clamp(12, 28);
        Self { rows, column }
    }
}

pub(super) fn pick(
    tasks: BTreeMap<String, Vec<String>>,
    mut opts: Opts,
    color: ColorConfig,
) -> io::Result<Option<Vec<String>>> {
    let task_rows = choices(&tasks, GroupBy::Task, opts.run_opts.single_package);
    let package_rows = choices(&tasks, GroupBy::Package, false);
    let mut grouping = GroupBy::Task;
    // Native Windows cursor operations bypass console's output buffer.
    let term = if cfg!(windows) {
        Term::stderr()
    } else {
        Term::buffered_stderr()
    };
    let plain = Style::new().force_styling(!color.should_strip_ansi());
    let muted = plain.clone().color256(245);
    let bold = plain.clone().bold();
    let (blue, pink) = if term.features().true_colors_supported() {
        (
            plain.clone().true_color(0, 150, 255),
            plain.clone().true_color(255, 30, 86),
        )
    } else {
        (plain.clone().color256(33), plain.clone().color256(197))
    };

    let mut selected = BTreeSet::new();
    let mut query = String::new();
    let mut cursor: usize = 0;
    let mut choices = &task_rows;
    let mut results = Results::new(choices, &query);
    loop {
        let matches = &results.rows;
        let current = matches.get(cursor).copied();
        if selected.is_empty() {
            opts.run_opts.tasks.clear();
            if let Some(row) = current {
                if grouping == GroupBy::Task {
                    opts.run_opts.tasks.push(row.id.clone());
                } else {
                    opts.run_opts.tasks.extend(row.targets.iter().cloned());
                }
            }
        }
        let command = opts.synthesize_command();
        let (height, width) = term.size();
        let width = usize::from(width.saturating_sub(1));
        let spacious = height >= 16;
        let separate = height >= 12;
        // Header, search, preview, hints and one line for the terminal cursor.
        let overhead = 5 + 3 * u16::from(spacious) + 2 * u16::from(separate);
        let rows = usize::from(height.saturating_sub(overhead)).clamp(1, 14);
        let mut lines = 0;
        let mut line = |text: &str| {
            lines += 1;
            term.write_line(&truncate_str(text, width, "…"))
        };
        if spacious {
            line("")?;
        }
        let tab = |name, active| {
            if active {
                format!("{} {}", pink.apply_to("●"), bold.apply_to(name))
            } else {
                format!("  {}", muted.apply_to(name))
            }
        };
        let mut title = if opts.run_opts.single_package {
            format!("  {}", bold.apply_to("Run tasks"))
        } else {
            format!(
                "  {}  {}   {}",
                tab("Tasks", grouping == GroupBy::Task),
                tab("Packages", grouping == GroupBy::Package),
                muted.apply_to("← →")
            )
        };
        if !selected.is_empty() {
            title.push_str(&format!(
                "    {}",
                blue.apply_to(format!("{} selected", selected.len()))
            ));
        }
        line(&title)?;
        if spacious {
            line("")?;
        }
        let search = if query.is_empty() {
            muted.apply_to("Search tasks or packages").to_string()
        } else {
            query.clone()
        };
        line(&format!("  {}  {search}", muted.apply_to("/")))?;
        if separate {
            line("")?;
        }
        if matches.is_empty() {
            line(&format!(
                "     {}",
                muted.apply_to("No matches. Tab to clear.")
            ))?;
        }
        let start = cursor
            .saturating_sub(rows / 2)
            .min(matches.len().saturating_sub(rows));
        let column = results.column.min(width / 2);
        let mut visible_group = None;
        for (index, row) in matches.iter().copied().enumerate().skip(start).take(rows) {
            let focused = index == cursor;
            let pointer = if focused {
                blue.apply_to("›").to_string()
            } else {
                " ".to_owned()
            };
            let mark = if row.checked(&selected) {
                blue.apply_to("●")
            } else if row.targets.iter().any(|id| selected.contains(id)) {
                blue.apply_to("−")
            } else {
                muted.apply_to("○")
            };
            let (indent, label, detail) = match row.parent {
                Some(parent) if visible_group == Some(&choices[parent].id) => {
                    ("    ", &row.label, &row.detail)
                }
                // Keep the group name when scrolling or filtering hides its parent.
                Some(parent) => {
                    visible_group = Some(&choices[parent].id);
                    ("", &choices[parent].label, &row.label)
                }
                None => {
                    visible_group = Some(&row.id);
                    ("", &row.label, &row.detail)
                }
            };
            let gap = column.saturating_sub(measure_text_width(label)) + 3;
            let label = if focused {
                bold.apply_to(label)
            } else {
                plain.apply_to(label)
            };
            let mut text = format!("{indent}{pointer} {mark}  {label}");
            if !detail.is_empty() {
                text.push_str(&format!("{:gap$}{}", "", muted.apply_to(detail)));
            }
            line(&text)?;
        }
        if separate {
            line("")?;
        }
        if !opts.run_opts.tasks.is_empty() {
            line(&format!("  {}  {command}", muted.apply_to("$")))?;
        }
        if spacious {
            line("")?;
        }
        let help = if width < 39 {
            "Space toggle  Enter run  Esc cancel"
        } else if width < 51 {
            "↑↓ move  Space toggle  Enter run  Esc cancel"
        } else if query.is_empty() || width < 63 {
            "↑↓ move   Space toggle   Enter run   Esc cancel"
        } else {
            "↑↓ move   Space toggle   Tab clear   Enter run   Esc cancel"
        };
        line(&format!("  {}", muted.apply_to(help)))?;
        // Park the terminal's own caret in the search field while reading input.
        let offset = lines - if spacious { 3 } else { 1 };
        term.move_cursor_up(offset)?;
        term.move_cursor_right((5 + measure_text_width(&query)).min(width))?;
        term.flush()?;
        let key = term.read_key_raw();
        term.move_cursor_down(offset)?;
        term.clear_last_lines(lines)?;
        if key.is_err() {
            term.flush()?;
        }
        let key = key?;
        match key {
            Key::Escape | Key::CtrlC => {
                term.flush()?;
                return Ok(None);
            }
            Key::ArrowLeft | Key::ArrowRight if !opts.run_opts.single_package => {
                let next = if key == Key::ArrowLeft {
                    GroupBy::Task
                } else {
                    GroupBy::Package
                };
                if grouping != next {
                    grouping = next;
                    choices = match grouping {
                        GroupBy::Task => &task_rows,
                        GroupBy::Package => &package_rows,
                    };
                    let next = Results::new(choices, &query);
                    cursor = current
                        .filter(|row| row.targets.len() == 1)
                        .and_then(|row| {
                            next.rows
                                .iter()
                                .position(|item| item.targets == row.targets)
                        })
                        .unwrap_or(0);
                    results = next;
                }
            }
            Key::ArrowDown => cursor = (cursor + 1).min(matches.len().saturating_sub(1)),
            Key::ArrowUp => cursor = cursor.saturating_sub(1),
            Key::Char(' ') => {
                if let Some(row) = current {
                    if row.checked(&selected) {
                        for id in &row.targets {
                            selected.remove(id);
                        }
                    } else {
                        selected.extend(row.targets.iter().cloned());
                    }
                    // Only a selection change can alter a checked command.
                    opts.run_opts.tasks.clear();
                    let mut rows = task_rows.iter();
                    while let Some(row) = rows.next() {
                        if row.checked(&selected) {
                            opts.run_opts.tasks.push(row.id.clone());
                            if row.targets.len() > 1 {
                                rows.nth(row.targets.len() - 1);
                            }
                        }
                    }
                    opts.run_opts.tasks.sort();
                }
            }
            Key::Enter if !opts.run_opts.tasks.is_empty() => {
                term.write_line(&command)?;
                term.flush()?;
                return Ok(Some(opts.run_opts.tasks));
            }
            Key::Backspace | Key::Tab | Key::Char(_) => {
                match key {
                    Key::Backspace => {
                        query.pop();
                    }
                    Key::Tab => query.clear(),
                    Key::Char(c) if !c.is_control() => query.push(c),
                    _ => continue,
                }
                results = Results::new(choices, &query);
                cursor = 0;
            }
            _ => {}
        }
    }
}
