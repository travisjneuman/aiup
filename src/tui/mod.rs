//! Shared terminal lifecycle for the native pickers.

pub mod catalog_view;
pub mod fleet_view;

use std::io::{self, Stdout};
use std::sync::{Arc, Once};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::{Frame, Terminal, backend::CrosstermBackend};

use crate::error::{AiupError, Result};
use crate::platform::term;

const FRAME_INTERVAL: Duration = Duration::from_micros(8_334);
static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static INSTALL_PANIC_HOOK: Once = Once::new();

pub fn available(plain: bool) -> bool {
    !plain
        && term::is_tty_stdin()
        && term::is_tty_stdout()
        && std::env::var("TERM").ok().as_deref() != Some("dumb")
}

pub struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    pub fn enter() -> Result<Self> {
        INSTALL_PANIC_HOOK.call_once(|| {
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                restore_terminal();
                previous(info);
            }));
        });
        if TERMINAL_ACTIVE.swap(true, Ordering::AcqRel) {
            return Err(AiupError::Other("the terminal is already in use".into()));
        }

        let terminal = (|| -> io::Result<_> {
            terminal::enable_raw_mode()?;
            execute!(io::stdout(), EnterAlternateScreen)?;
            Terminal::new(CrosstermBackend::new(io::stdout()))
        })();
        match terminal {
            Ok(terminal) => Ok(Self { terminal }),
            Err(error) => {
                restore_terminal();
                Err(error.into())
            }
        }
    }

    pub fn draw(&mut self, draw: impl FnOnce(&mut Frame<'_>)) -> Result<()> {
        self.terminal.draw(draw)?;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn restore_terminal() {
    if TERMINAL_ACTIVE.swap(false, Ordering::AcqRel) {
        let _ = terminal::disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
    }
}

/// Run the blocking input loop without occupying a Tokio worker. An OS-level
/// interrupt asks the loop to leave through its terminal guard.
pub(crate) async fn run_terminal<T: Send + 'static>(
    task: impl FnOnce(&AtomicBool) -> Result<T> + Send + 'static,
) -> Result<T> {
    let interrupted = Arc::new(AtomicBool::new(false));
    let task_interrupted = Arc::clone(&interrupted);
    let mut task = tokio::task::spawn_blocking(move || task(&task_interrupted));
    let result = tokio::select! {
        result = &mut task => result,
        signal = tokio::signal::ctrl_c() => {
            interrupted.store(true, Ordering::Release);
            let _ = task.await;
            signal?;
            return Err(AiupError::Interrupted);
        }
    };
    result.map_err(|error| AiupError::Other(format!("terminal view stopped: {error}")))?
}

/// Wait for input for at most one frame, so background data can be picked up
/// without redrawing a static screen on every poll.
fn next_event(interrupted: &AtomicBool) -> Result<Option<Event>> {
    if interrupted.load(Ordering::Acquire) {
        return Err(AiupError::Interrupted);
    }
    if !event::poll(FRAME_INTERVAL)? {
        return Ok(None);
    }
    match event::read()? {
        Event::Key(key) if key.kind == KeyEventKind::Release => Ok(None),
        Event::Key(key) if ctrl(key, 'c') => Err(AiupError::Interrupted),
        event => Ok(Some(event)),
    }
}

fn ctrl(key: KeyEvent, ch: char) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
        && matches!(key.code, KeyCode::Char(value) if value.eq_ignore_ascii_case(&ch))
}

fn progress_bar(current: usize, total: usize, ascii: bool) -> String {
    let filled = if total == 0 {
        0
    } else {
        (current.min(total) as u128 * 10).div_ceil(total as u128) as usize
    };
    let (full, empty) = if ascii { ("#", ".") } else { ("█", "░") };
    format!("{}{}", full.repeat(filled), empty.repeat(10 - filled))
}
