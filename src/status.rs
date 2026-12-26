//! Shows progress on stderr: one line that updates in place, or every step
//! when verbose. Shared by the whole program, because there is one terminal.

use std::io::{IsTerminal, Write};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const FRAME_TIME: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// Print every step on its own line.
    Verbose,
    /// Keep one line up to date.
    Live,
    /// Print nothing, such as when stderr goes to a file.
    Quiet,
}

static MODE: OnceLock<Mode> = OnceLock::new();
/// What the live line says now, if it is showing.
static CURRENT: Mutex<Option<String>> = Mutex::new(None);

/// Call once, at the start. Until then nothing is shown.
pub fn start(verbose: bool) {
    let dumb = std::env::var_os("TERM").is_none_or(|term| term == "dumb");
    let mode = if verbose {
        Mode::Verbose
    } else if std::io::stderr().is_terminal() && !dumb {
        Mode::Live
    } else {
        Mode::Quiet
    };
    if MODE.set(mode).is_ok() && mode == Mode::Live {
        // A thread, because scanning a big folder blocks the main one.
        thread::spawn(animate);
    }
}

/// Replaces the live line.
pub fn update(text: impl Into<String>) {
    if mode() == Mode::Live {
        *current() = Some(text.into());
    }
}

/// Prints a line in verbose mode only.
pub fn detail(text: impl AsRef<str>) {
    if mode() == Mode::Verbose {
        eprintln!("{}", text.as_ref());
    }
}

/// Removes the live line. Call before printing anything else.
pub fn clear() {
    let mut current = current();
    if current.take().is_some() {
        draw("\r\x1b[2K");
    }
}

fn animate() {
    let color = std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    let started = Instant::now();
    for frame in FRAMES.iter().cycle() {
        // Hold the lock while drawing, so clear() can't be drawn over.
        let current = current();
        if let Some(text) = &*current {
            draw(&line(frame, started.elapsed().as_secs(), text, color));
        }
        drop(current);
        thread::sleep(FRAME_TIME);
    }
}

/// Line wrapping is off while drawing: a wrapped line can't be updated in place.
fn line(frame: &str, seconds: u64, text: &str, color: bool) -> String {
    let (cyan, dim, reset) = if color {
        ("\x1b[36m", "\x1b[2m", "\x1b[0m")
    } else {
        ("", "", "")
    };
    format!("\r\x1b[2K\x1b[?7l{cyan}{frame}{reset} {dim}{seconds:>3}s{reset}  {text}\x1b[?7h")
}

fn draw(text: &str) {
    let mut stderr = std::io::stderr().lock();
    // Progress is not worth stopping the run for.
    let _ = stderr.write_all(text.as_bytes());
    let _ = stderr.flush();
}

fn mode() -> Mode {
    MODE.get().copied().unwrap_or(Mode::Quiet)
}

fn current() -> MutexGuard<'static, Option<String>> {
    CURRENT.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_replaces_the_last_one_and_turns_wrapping_back_on() {
        let plain = line("*", 7, "Listing ~", false);
        assert_eq!(plain, "\r\x1b[2K\x1b[?7l*   7s  Listing ~\x1b[?7h");
        assert!(line("*", 7, "Listing ~", true).contains("\x1b[36m*\x1b[0m"));
    }
}
