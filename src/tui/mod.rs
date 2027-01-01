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
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols;
use ratatui::text::Line;
use ratatui::widgets::Block;
use ratatui::{Frame, Terminal, backend::CrosstermBackend};

use crate::error::{AiupError, Result};
use crate::platform::term;

const ACTIVE_POLL: Duration = Duration::from_millis(90);
const IDLE_POLL: Duration = Duration::from_millis(250);
const ASCII_BORDER: symbols::border::Set = symbols::border::Set {
    top_left: "+",
    top_right: "+",
    bottom_left: "+",
    bottom_right: "+",
    vertical_left: "|",
    vertical_right: "|",
    horizontal_top: "-",
    horizontal_bottom: "-",
};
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

/// Wait for input for at most `timeout`, so active background streams stay
/// responsive while idle views avoid busy-polling.
fn next_event(interrupted: &AtomicBool, timeout: Duration) -> Result<Option<Event>> {
    if interrupted.load(Ordering::Acquire) {
        return Err(AiupError::Interrupted);
    }
    if !event::poll(timeout)? {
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

fn progress_bar(current: usize, total: usize, width: usize, ascii: bool) -> String {
    if width == 0 {
        return String::new();
    }
    let filled = if total == 0 || current == 0 {
        0
    } else if current >= total {
        width
    } else if width == 1 {
        0
    } else {
        let scaled = ((current as u128) * (width as u128)) / (total as u128);
        (scaled as usize).clamp(1, width - 1)
    };
    let (full, empty) = if ascii { ("#", ".") } else { ("█", "░") };
    format!("{}{}", full.repeat(filled), empty.repeat(width - filled))
}

fn ansi_color(color: term::AnsiColor) -> Color {
    match color {
        term::AnsiColor::Default => Color::Reset,
        term::AnsiColor::Red => Color::Red,
        term::AnsiColor::Green => Color::Green,
        term::AnsiColor::Yellow => Color::Yellow,
        term::AnsiColor::Magenta => Color::Magenta,
        term::AnsiColor::Cyan => Color::Cyan,
    }
}

fn fg_style(color: bool, c: Color) -> Style {
    if color {
        Style::default().fg(c)
    } else {
        Style::default()
    }
}

fn muted_style(color: bool) -> Style {
    if color {
        Style::default().add_modifier(Modifier::DIM)
    } else {
        Style::default()
    }
}

fn panel_block<'a>(title: impl Into<Line<'a>>, color: bool, ascii: bool, focused: bool) -> Block<'a> {
    let border_set = if ascii {
        ASCII_BORDER
    } else {
        symbols::border::ROUNDED
    };
    let border_style = if !color {
        Style::default()
    } else if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    };
    Block::bordered()
        .border_set(border_set)
        .border_style(border_style)
        .title(title)
}

fn advance_wrapped_runs(
    chars: impl Iterator<Item = char>,
    max_width: usize,
    rows: &mut usize,
    row_len: &mut usize,
) {
    let mut run_ws: Option<bool> = None;
    let mut token_len = 0usize;

    let flush = |is_ws: bool, token_len: usize, rows: &mut usize, row_len: &mut usize| {
        if is_ws && *row_len > 0 && *row_len + token_len > max_width {
            *rows += 1;
            *row_len = 0;
        } else if token_len > max_width {
            if *row_len > 0 {
                *rows += 1;
            }
            *rows += (token_len - 1) / max_width;
            *row_len = ((token_len - 1) % max_width) + 1;
        } else if *row_len + token_len > max_width {
            *rows += 1;
            *row_len = token_len;
        } else {
            *row_len += token_len;
        }
    };

    for ch in chars {
        let is_ws = ch.is_whitespace();
        match run_ws {
            Some(prev_ws) if prev_ws == is_ws => {
                token_len += 1;
            }
            Some(prev_ws) => {
                flush(prev_ws, token_len, rows, row_len);
                run_ws = Some(is_ws);
                token_len = 1;
            }
            None => {
                run_ws = Some(is_ws);
                token_len = 1;
            }
        }
    }
    if let Some(prev_ws) = run_ws {
        flush(prev_ws, token_len, rows, row_len);
    }
}

fn wrapped_str_lines(text: &str, max_width: usize) -> usize {
    if max_width == 0 || text.is_empty() {
        return 1;
    }
    let mut rows = 1usize;
    let mut row_len = 0usize;
    advance_wrapped_runs(text.chars(), max_width, &mut rows, &mut row_len);
    rows
}

fn wrapped_line_count(lines: &[Line<'_>], inner_width: u16) -> usize {
    let max_width = usize::from(inner_width);
    if max_width == 0 {
        return lines.len();
    }
    lines
        .iter()
        .map(|line| {
            let mut rows = 1usize;
            let mut row_len = 0usize;
            advance_wrapped_runs(
                line.spans.iter().flat_map(|span| span.content.chars()),
                max_width,
                &mut rows,
                &mut row_len,
            );
            let by_display = line.width().div_ceil(max_width).max(1);
            rows.max(by_display)
        })
        .sum()
}
