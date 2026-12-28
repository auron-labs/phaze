//! Terminal presentation: a live progress view while checking and per-ecosystem result tables.

use std::{
    io::{self, IsTerminal, Write},
    path::Path,
    process,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread::JoinHandle,
    time::Duration,
};

use phaze_core::{Diff, Update};
use slt::{Color, Context, MouseMode, RunConfig, TestBackend, widgets::SpinnerState};

const FALLBACK_WIDTH: u32 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Queued,
    Checking { done: usize, total: usize },
    Writing,
    Done,
}

#[derive(Debug)]
struct Manager {
    id: &'static str,
    step: Step,
}

#[derive(Debug, Default)]
struct State {
    detecting: bool,
    finished: bool,
    managers: Vec<Manager>,
}

/// Shared progress that the checking code updates and the live view renders.
#[derive(Debug, Clone, Default)]
pub struct Progress(Arc<Mutex<State>>);

impl Progress {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn detecting(&self) {
        self.state().detecting = true;
    }

    pub fn found(&self, id: &'static str) {
        self.state().managers.push(Manager {
            id,
            step: Step::Queued,
        });
    }

    pub fn detection_done(&self) {
        self.state().detecting = false;
    }

    pub fn checking(&self, id: &str, total: usize) {
        self.set(id, Step::Checking { done: 0, total });
    }

    pub fn checked_one(&self, id: &str) {
        if let Some(Manager {
            step: Step::Checking { done, .. },
            ..
        }) = self.state().managers.iter_mut().find(|m| m.id == id)
        {
            *done += 1;
        }
    }

    pub fn writing(&self, id: &str) {
        self.set(id, Step::Writing);
    }

    pub fn done(&self, id: &str) {
        self.set(id, Step::Done);
    }

    fn set(&self, id: &str, step: Step) {
        if let Some(manager) = self.state().managers.iter_mut().find(|m| m.id == id) {
            manager.step = step;
        }
    }
}

/// A live inline view of [`Progress`], active until dropped.
#[derive(Debug)]
pub struct Live {
    progress: Progress,
    height: u32,
    thread: Option<JoinHandle<()>>,
}

impl Live {
    /// Start the view when attached to an interactive terminal; `rows` is the most managers it lists.
    pub fn start(progress: &Progress, rows: usize) -> Option<Self> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return None;
        }
        let view = progress.clone();
        let spinner = SpinnerState::dots();
        let config = RunConfig::default()
            .mouse_mode(MouseMode::Off)
            .tick_rate(Duration::from_millis(80));
        let height = u32::try_from(rows).unwrap_or(u32::MAX).saturating_add(1);
        let thread = std::thread::spawn(move || {
            let mut frames = 0;
            let result = slt::run_inline_with(height, config, |ui| {
                let state = view.state();
                // The area is only reserved once a frame is drawn, which `erase` relies on.
                if state.finished && frames > 0 {
                    ui.quit();
                }
                frames += 1;
                render(ui, &state, &spinner);
            });
            // Raw mode swallows Ctrl+C as a key, so the view ending early means the user cancelled.
            if !view.state().finished {
                if let Err(error) = result {
                    eprintln!("phaze: progress view failed: {error}");
                }
                erase(height);
                process::exit(130);
            }
        });
        Some(Self {
            progress: progress.clone(),
            height,
            thread: Some(thread),
        })
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.progress.state().finished = true;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
            erase(self.height);
        }
    }
}

/// Remove the inline view, which leaves the cursor one line below its area.
fn erase(height: u32) {
    let mut stdout = io::stdout();
    let _ = write!(stdout, "\x1b[{}A\x1b[0J", height + 1);
    let _ = stdout.flush();
}

fn render(ui: &mut Context, state: &State, spinner: &SpinnerState) {
    ui.row(|ui| {
        if state.detecting {
            ui.spinner(spinner);
            ui.text(" Looking for package managers…");
        } else if state.managers.is_empty() {
            ui.text("No package managers found");
        } else {
            let ids: Vec<_> = state.managers.iter().map(|m| m.id).collect();
            ui.text(format!("Found {}", ids.join(", "))).bold();
        }
    });
    for manager in &state.managers {
        ui.row(|ui| {
            match manager.step {
                Step::Done => {
                    ui.text("✓").fg(Color::Green);
                }
                Step::Queued => {
                    ui.text("·").dim();
                }
                Step::Checking { .. } | Step::Writing => {
                    ui.spinner(spinner);
                }
            }
            ui.text(format!(" {:<9}", manager.id));
            match manager.step {
                Step::Queued => ui.text("waiting").dim(),
                Step::Checking { done, total } => ui.text(format!("checking {done}/{total}")),
                Step::Writing => ui.text("writing updates"),
                Step::Done => ui.text("done").dim(),
            };
        });
    }
}

/// Whether result output should use colour.
pub fn use_color() -> bool {
    io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

/// Abbreviate full commit SHAs and sha256 digests to seven characters so they fit in a table cell.
fn short_digests(value: &str) -> String {
    value
        .split_inclusive(|c: char| !c.is_ascii_alphanumeric())
        .map(|part| {
            let (word, delimiter) = part.split_at(
                part.find(|c: char| !c.is_ascii_alphanumeric())
                    .unwrap_or(part.len()),
            );
            if matches!(word.len(), 40 | 64) && word.bytes().all(|b| b.is_ascii_hexdigit()) {
                format!("{}{delimiter}", &word[..7])
            } else {
                part.to_owned()
            }
        })
        .collect()
}

/// Render one ecosystem's updates as a table, optionally with ANSI colour.
pub fn updates_table(id: &str, updates: &[Update], root: &Path, color: bool) -> String {
    let manifest = |update: &Update| {
        let path = &update.dependency.manifest;
        path.strip_prefix(root)
            .unwrap_or(path)
            .display()
            .to_string()
    };
    let show_manifest = updates
        .iter()
        .any(|update| manifest(update) != manifest(&updates[0]));
    let mut headers = vec!["Package", "Current", "Update"];
    if show_manifest {
        headers.push("Manifest");
    }
    let rows: Vec<Vec<String>> = updates
        .iter()
        .map(|update| {
            let mut row = vec![
                update.dependency.name.clone(),
                short_digests(&update.dependency.current),
                short_digests(&update.next),
            ];
            if show_manifest {
                row.push(manifest(update));
            }
            row
        })
        .collect();
    let diffs: Vec<Diff> = updates.iter().map(|update| update.diff).collect();
    let mut table = slt::widgets::TableState::new(headers, rows);
    let title = format!("{id} · {} update(s)", updates.len());
    let width =
        slt::crossterm::terminal::size().map_or(FALLBACK_WIDTH, |(columns, _)| u32::from(columns));
    let height = u32::try_from(updates.len())
        .unwrap_or(u32::MAX)
        .saturating_add(4);
    let mut backend = TestBackend::new(width, height);
    backend.render(|ui| {
        ui.text(title.as_str()).bold();
        let diffs = diffs.clone();
        ui.table_with(&mut table, move |row, column, raw| {
            let style = match (column, diffs.get(row)) {
                (2, Some(Diff::Major)) => slt::Style::new().fg(Color::Red),
                (2, Some(Diff::Minor)) => slt::Style::new().fg(Color::Yellow),
                (2, Some(Diff::Patch)) => slt::Style::new().fg(Color::Green),
                _ => slt::Style::new(),
            };
            (raw.to_owned(), style)
        });
    });
    buffer_text(&backend, color)
}

fn buffer_text(backend: &TestBackend, color: bool) -> String {
    let buffer = backend.buffer();
    let mut lines = Vec::new();
    for y in 0..backend.height() {
        let mut line = String::new();
        let mut painted = None;
        let mut end = 0;
        for x in 0..backend.width() {
            if buffer.get(x, y).symbol.trim().is_empty() {
                continue;
            }
            end = x + 1;
        }
        for x in 0..end {
            let cell = buffer.get(x, y);
            let code = match cell.style.fg {
                Some(Color::Red) if color => Some(31),
                Some(Color::Green) if color => Some(32),
                Some(Color::Yellow) if color => Some(33),
                _ => None,
            };
            if code != painted {
                line.push_str(&code.map_or("\x1b[0m".to_owned(), |c| format!("\x1b[{c}m")));
                painted = code;
            }
            line.push_str(&cell.symbol);
        }
        if painted.is_some() {
            line.push_str("\x1b[0m");
        }
        lines.push(line);
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::short_digests;

    #[test]
    fn shortens_only_full_length_hex_digests() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let digest = "89abcdef".repeat(8);
        assert_eq!(
            short_digests(&format!("{sha} # v4.1.0")),
            "0123456 # v4.1.0"
        );
        assert_eq!(
            short_digests(&format!("1.27.3@sha256:{digest}")),
            "1.27.3@sha256:89abcde"
        );
        assert_eq!(
            short_digests("1.27.3@sha256:abc123"),
            "1.27.3@sha256:abc123"
        );
    }
}
