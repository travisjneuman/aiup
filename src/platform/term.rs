//! Terminal capability detection, Windows VT/UTF-8 console setup, 256-color
//! category palette, and optional pager support.

use std::io::{ErrorKind, IsTerminal, Write};
use std::process::{Command, Stdio};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};

use crate::error::Result;

#[cfg(windows)]
static WINDOWS_VT_ENABLED: AtomicBool = AtomicBool::new(false);

/// Initializes terminal capabilities for the process.
///
/// On Windows, enables `ENABLE_VIRTUAL_TERMINAL_PROCESSING` on stdout/stderr
/// and sets the console input/output code pages to UTF-8 (65001).
pub fn init_terminal() {
    #[cfg(windows)]
    {
        enable_windows_console();
    }
}

#[cfg(windows)]
fn enable_windows_console() {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_ERROR_HANDLE,
        STD_OUTPUT_HANDLE, SetConsoleCP, SetConsoleMode, SetConsoleOutputCP,
    };

    const UTF8_CODEPAGE: u32 = 65001;
    let mut any_vt = false;

    for std_handle in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: Win32 console handle queries and mode updates on standard handles.
        unsafe {
            let handle = GetStdHandle(std_handle);
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                continue;
            }
            let mut mode: u32 = 0;
            if GetConsoleMode(handle, &mut mode) == 0 {
                continue;
            }
            if (mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0 {
                any_vt = true;
            } else if SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0 {
                any_vt = true;
            }
        }
    }

    // SAFETY: Switching the process's console code page to UTF-8.
    unsafe {
        let _ = SetConsoleOutputCP(UTF8_CODEPAGE);
        let _ = SetConsoleCP(UTF8_CODEPAGE);
    }

    WINDOWS_VT_ENABLED.store(any_vt, Ordering::Relaxed);
}

/// Returns true when stdout is attached to a terminal.
pub fn is_tty_stdout() -> bool {
    std::io::stdout().is_terminal()
}

/// Returns true when stdin is attached to a terminal.
pub fn is_tty_stdin() -> bool {
    std::io::stdin().is_terminal()
}

/// Returns true when stderr is attached to a terminal.
pub fn is_tty_stderr() -> bool {
    std::io::stderr().is_terminal()
}

/// Returns whether ANSI colors should be emitted.
///
/// Precedence:
/// 1. Explicit `no_color` flag or non-empty `NO_COLOR`: false.
/// 2. Non-empty `FORCE_COLOR` (other than `0`/`false`): true.
/// 3. `TERM=dumb`: false.
/// 4. Non-TTY stdout: false.
/// 5. On Windows, requires VT processing or a modern terminal marker.
pub fn use_color(no_color: bool) -> bool {
    if no_color {
        return false;
    }
    if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    if let Ok(force) = std::env::var("FORCE_COLOR") {
        let norm = force.trim().to_ascii_lowercase();
        if !norm.is_empty() && norm != "0" && norm != "false" {
            return true;
        }
    }
    if std::env::var("TERM").ok().as_deref() == Some("dumb") {
        return false;
    }
    if !is_tty_stdout() {
        return false;
    }
    #[cfg(windows)]
    {
        if !WINDOWS_VT_ENABLED.load(Ordering::Relaxed) && is_legacy_windows_console() {
            return false;
        }
    }
    true
}

/// Returns true when ASCII fallback glyphs should be used instead of Unicode.
pub fn use_ascii(ascii_env: bool) -> bool {
    if ascii_env {
        return true;
    }
    if std::env::var("AIUP_ASCII").ok().as_deref() == Some("1") {
        return true;
    }
    if matches!(
        std::env::var("TERM").ok().as_deref(),
        Some("linux" | "dumb")
    ) {
        return true;
    }
    if non_utf8_locale() {
        return true;
    }
    #[cfg(windows)]
    {
        if is_tty_stdout() && is_legacy_windows_console() {
            return true;
        }
    }
    false
}

/// Returns true when POSIX locale environment variables explicitly request a
/// non-UTF-8 encoding (such as `C` or `POSIX`).
fn non_utf8_locale() -> bool {
    for key in ["LC_ALL", "LC_CTYPE", "LANG"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                let lower = trimmed.to_ascii_lowercase();
                return !lower.contains("utf-8") && !lower.contains("utf8");
            }
        }
    }
    false
}

#[cfg(windows)]
fn is_legacy_windows_console() -> bool {
    if std::env::var("ConEmuANSI")
        .ok()
        .is_some_and(|v| v.eq_ignore_ascii_case("ON"))
    {
        return false;
    }
    for marker in ["WT_SESSION", "TERM_PROGRAM", "TERM", "WEZTERM_PANE"] {
        if std::env::var_os(marker).is_some_and(|v| !v.is_empty()) {
            return false;
        }
    }
    true
}

/// Theme-respecting standard ANSI colors that keep contrast on both dark and
/// light terminal backgrounds (avoiding dark-on-black blue and pale 256-color
/// pastels).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnsiColor {
    Default,
    Red,
    Green,
    Yellow,
    Magenta,
    Cyan,
}

/// Maps a catalog category to a theme-safe ANSI color.
pub fn category_color(cat: &str) -> AnsiColor {
    if let Some(color) = exact_category_color(cat) {
        return color;
    }
    if let Some((parent, _)) = cat.split_once('/') {
        if let Some(color) = exact_category_color(parent) {
            return color;
        }
    }
    AnsiColor::Default
}

fn exact_category_color(cat: &str) -> Option<AnsiColor> {
    let color = match cat {
        "updates" => AnsiColor::Green,
        "infra" | "editors" | "terminals" | "sandboxes" | "dev-utils" => AnsiColor::Cyan,
        "coding-agents"
        | "community-agents"
        | "agent-tools"
        | "workspaces"
        | "orchestrators"
        | "mcp" => AnsiColor::Magenta,
        "chat" | "browsers" | "local-apps" | "local-ai" => AnsiColor::Green,
        "voice" | "image-gen" | "media" | "media-tools" => AnsiColor::Red,
        "automation"
        | "llm-utils"
        | "adapters"
        | "packages"
        | "homebrew"
        | "homebrew/casks"
        | "homebrew/fonts"
        | "homebrew/formulae"
        | "homebrew/libraries"
        | "homebrew/recommended" => AnsiColor::Yellow,
        "detected" => AnsiColor::Default,
        _ => return None,
    };
    Some(color)
}

/// Exact v1 256-color palette per category (matching `macos/aiup` `catalog_ansi`
/// and `runtime/aiup/tui/rows.py` `CATEGORY_COLORS`).
pub fn category_color_256(cat: &str) -> u8 {
    if let Some(code) = exact_category_color_256(cat) {
        return code;
    }
    if let Some((parent, _)) = cat.split_once('/') {
        if let Some(code) = exact_category_color_256(parent) {
            return code;
        }
    }
    250
}

fn exact_category_color_256(cat: &str) -> Option<u8> {
    let code = match cat {
        "updates" => 82,
        "infra" => 39,
        "coding-agents" => 171,
        "community-agents" => 165,
        "agent-tools" => 177,
        "workspaces" => 219,
        "orchestrators" => 207,
        "editors" => 111,
        "terminals" => 81,
        "mcp" => 141,
        "sandboxes" => 109,
        "chat" => 51,
        "browsers" => 45,
        "local-apps" => 85,
        "voice" => 204,
        "image-gen" => 199,
        "media" => 213,
        "media-tools" => 175,
        "automation" => 184,
        "dev-utils" => 75,
        "local-ai" => 48,
        "llm-utils" => 208,
        "adapters" => 220,
        "detected" => 250,
        "packages" => 214,
        "homebrew" => 214,
        "homebrew/casks" => 208,
        "homebrew/fonts" => 176,
        "homebrew/formulae" => 178,
        "homebrew/libraries" => 180,
        "homebrew/recommended" => 220,
        _ => return None,
    };
    Some(code)
}

/// Displays `text` through `$PAGER` (or `less -FRX`) when stdout is a TTY and
/// `no_pager` is false; otherwise writes directly to stdout.
pub fn page_text(text: &str, no_pager: bool) -> Result<()> {
    if no_pager || !is_tty_stdout() {
        return write_stdout_ignoring_broken_pipe(text);
    }

    let pager_argv: Option<(String, Vec<String>)> = match std::env::var("PAGER") {
        Ok(raw) if !raw.trim().is_empty() => {
            let mut parts = raw.split_whitespace();
            parts.next().map(|prog| {
                let args = parts.map(ToString::to_string).collect();
                (prog.to_string(), args)
            })
        }
        _ => super::which("less").map(|p| {
            (
                p.to_string_lossy().into_owned(),
                vec!["-FRX".to_string()],
            )
        }),
    };

    if let Some((prog, args)) = pager_argv {
        if let Ok(mut child) = Command::new(&prog)
            .args(&args)
            .stdin(Stdio::piped())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                if let Err(err) = stdin.write_all(text.as_bytes()) {
                    if err.kind() != ErrorKind::BrokenPipe {
                        return Err(err.into());
                    }
                }
            }
            let _ = child.wait();
            return Ok(());
        }
    }

    write_stdout_ignoring_broken_pipe(text)
}

fn write_stdout_ignoring_broken_pipe(text: &str) -> Result<()> {
    let mut out = std::io::stdout().lock();
    if let Err(err) = out.write_all(text.as_bytes()) {
        if err.kind() != ErrorKind::BrokenPipe {
            return Err(err.into());
        }
    }
    if let Err(err) = out.flush() {
        if err.kind() != ErrorKind::BrokenPipe {
            return Err(err.into());
        }
    }
    Ok(())
}
