//! Cross-platform facade over Unix, Windows, plist, process execution, and
//! terminal helpers.

pub mod plist;
pub mod proc;
pub mod term;

#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
pub mod windows;

use std::ffi::OsString;
#[cfg(any(unix, windows))]
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::error::Result;

static ORIGINAL_PATH: OnceLock<Option<OsString>> = OnceLock::new();

#[cfg(unix)]
pub use unix::SudoKeepalive;

/// Lightweight Windows no-op wrapper matching Unix [`SudoKeepalive`]'s API.
#[cfg(windows)]
pub struct SudoKeepalive {
    authenticated: bool,
}

#[cfg(windows)]
impl SudoKeepalive {
    pub async fn start(_no_sudo: bool, _interactive: bool) -> Result<Self> {
        Ok(Self {
            authenticated: is_elevated(),
        })
    }

    pub fn authenticated(&self) -> bool {
        self.authenticated
    }

    pub async fn stop(self) {}
}

#[cfg(not(any(unix, windows)))]
pub struct SudoKeepalive;

#[cfg(not(any(unix, windows)))]
impl SudoKeepalive {
    pub async fn start(_no_sudo: bool, _interactive: bool) -> Result<Self> {
        Ok(Self)
    }

    pub fn authenticated(&self) -> bool {
        false
    }

    pub async fn stop(self) {}
}

/// Returns the process `PATH` captured before [`init_process`] prepends
/// fallback Unix directories, or the current `PATH` if `init_process` was not
/// called.
pub fn original_path() -> Option<OsString> {
    ORIGINAL_PATH
        .get_or_init(|| std::env::var_os("PATH"))
        .clone()
}

/// Initializes process-wide platform state at startup (single-threaded):
/// captures pre-init `PATH`, raises `RLIMIT_NOFILE`, ensures user/Homebrew PATH
/// entries on Unix, and initializes terminal VT/UTF-8 support.
pub fn init_process() {
    let _ = ORIGINAL_PATH.get_or_init(|| std::env::var_os("PATH"));
    #[cfg(unix)]
    {
        unix::raise_nofile_limit();
        unix::ensure_user_paths_in_env();
    }
    term::init_terminal();
}

#[cfg(unix)]
fn is_unix_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(windows)]
fn is_windows_exec(p: &Path) -> bool {
    if let Ok(m) = fs::metadata(p) {
        return m.is_file();
    }
    // App Execution Aliases are reparse points that `metadata` can reject.
    fs::symlink_metadata(p)
        .map(|m| !m.is_dir() && !m.file_type().is_symlink())
        .unwrap_or(false)
}

/// Finds the first executable matching `cmd` in `PATH` (handling Windows `PATHEXT`).
pub fn which(cmd: &str) -> Option<PathBuf> {
    if cmd.is_empty() || cmd.contains('\0') {
        return None;
    }

    #[cfg(unix)]
    {
        if cmd.contains('/') {
            let p = PathBuf::from(cmd);
            return is_unix_exec(&p).then_some(p);
        }

        let path_var = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(cmd);
            if is_unix_exec(&candidate) {
                return Some(candidate);
            }
        }
        None
    }

    #[cfg(windows)]
    {
        let pathext = windows_pathext();
        if cmd.contains('\\') || cmd.contains('/') || cmd.contains(':') {
            return windows_executable_candidates(Path::new(cmd), &pathext)
                .into_iter()
                .find(|candidate| is_windows_exec(candidate));
        }

        let path_var = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let base = dir.join(cmd);
            for candidate in windows_executable_candidates(&base, &pathext) {
                if is_windows_exec(&candidate) {
                    return Some(candidate);
                }
            }
        }
        None
    }

    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

/// Finds all executables matching `cmd` across `PATH` in search order.
pub fn which_all(cmd: &str) -> Vec<PathBuf> {
    if cmd.is_empty() || cmd.contains('\0') {
        return Vec::new();
    }

    #[cfg(unix)]
    {
        if cmd.contains('/') {
            let p = PathBuf::from(cmd);
            return if is_unix_exec(&p) { vec![p] } else { Vec::new() };
        }

        let Some(path_var) = std::env::var_os("PATH") else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for dir in std::env::split_paths(&path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(cmd);
            if is_unix_exec(&candidate) {
                found.push(candidate);
            }
        }
        found
    }

    #[cfg(windows)]
    {
        let pathext = windows_pathext();
        if cmd.contains('\\') || cmd.contains('/') || cmd.contains(':') {
            for candidate in windows_executable_candidates(Path::new(cmd), &pathext) {
                if is_windows_exec(&candidate) {
                    return vec![candidate];
                }
            }
            return Vec::new();
        }

        let Some(path_var) = std::env::var_os("PATH") else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for dir in std::env::split_paths(&path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let base = dir.join(cmd);
            for candidate in windows_executable_candidates(&base, &pathext) {
                if is_windows_exec(&candidate) {
                    found.push(candidate);
                    break;
                }
            }
        }
        found
    }

    #[cfg(not(any(unix, windows)))]
    {
        Vec::new()
    }
}

#[cfg(windows)]
fn windows_pathext() -> Vec<String> {
    let raw = std::env::var("PATHEXT")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string());
    let mut exts: Vec<String> = raw
        .split(';')
        .map(str::trim)
        .filter(|e| e.starts_with('.') && e.len() > 1)
        .map(ToString::to_string)
        .collect();
    if exts.is_empty() {
        exts.extend([
            ".EXE".to_string(),
            ".CMD".to_string(),
            ".BAT".to_string(),
            ".COM".to_string(),
        ]);
    }
    exts
}

#[cfg(windows)]
fn windows_executable_candidates(base: &Path, pathext: &[String]) -> Vec<PathBuf> {
    let base_str = base.to_string_lossy();
    let lower = base_str.to_ascii_lowercase();
    let has_known_ext = pathext
        .iter()
        .any(|ext| lower.ends_with(&ext.to_ascii_lowercase()));

    let mut out = Vec::with_capacity(pathext.len() + 1);
    if has_known_ext {
        out.push(base.to_path_buf());
    }
    for ext in pathext {
        out.push(PathBuf::from(format!("{base_str}{ext}")));
    }
    if !has_known_ext {
        out.push(base.to_path_buf());
    }
    out
}

/// Returns true when running as Unix root (`euid == 0`). Always false on Windows.
pub fn is_root() -> bool {
    #[cfg(unix)]
    {
        unix::is_root()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Returns true when running with administrator/root privileges on the current OS.
pub fn is_elevated() -> bool {
    #[cfg(unix)]
    {
        unix::is_root()
    }
    #[cfg(windows)]
    {
        windows::is_elevated()
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// Returns true when the current process appears to be running over SSH.
pub fn is_ssh_session() -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .iter()
        .any(|var| std::env::var_os(var).is_some_and(|v| !v.is_empty()))
}

/// Returns true when process `pid` is currently alive and accessible to this user.
pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        unix::pid_alive(pid)
    }
    #[cfg(windows)]
    {
        windows::pid_alive(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

/// Returns the OS-recorded process start time in milliseconds since the Unix
/// epoch, or `None` when `pid` is not running, inaccessible, or unsupported.
pub fn process_started_ms(pid: u32) -> Option<u64> {
    #[cfg(unix)]
    {
        unix::process_started_ms(pid)
    }
    #[cfg(windows)]
    {
        windows::process_started_ms(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        None
    }
}

/// Returns true when `pid` is alive and its OS process creation time is within
/// `tolerance_ms` of `started_ms`, guarding against recycled PIDs after crashes
/// or reboots.
pub fn pid_alive_since(pid: u32, started_ms: u64, tolerance_ms: u64) -> bool {
    if !pid_alive(pid) {
        return false;
    }
    match process_started_ms(pid) {
        Some(actual_ms) => actual_ms.abs_diff(started_ms) <= tolerance_ms,
        None => true,
    }
}

/// Enumerates running app bundle paths (macOS `.app` bundles) or running
/// executable paths (Linux). Empty on Windows.
pub fn running_app_paths() -> Vec<PathBuf> {
    #[cfg(unix)]
    {
        unix::running_app_paths()
    }
    #[cfg(not(unix))]
    {
        Vec::new()
    }
}

/// Enumerates running process executable names on the current OS.
pub fn running_process_names() -> Vec<String> {
    #[cfg(unix)]
    {
        unix::running_process_names()
    }
    #[cfg(windows)]
    {
        windows::running_process_names()
    }
    #[cfg(not(any(unix, windows)))]
    {
        Vec::new()
    }
}

/// Moves `path` into the OS Trash / Recycle Bin without permanent deletion.
pub fn move_to_trash(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        unix::move_to_trash(path)
    }
    #[cfg(windows)]
    {
        windows::move_to_trash(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(crate::error::AiupError::PlatformUnsupported(
            "move_to_trash is unsupported on this platform".to_string(),
        ))
    }
}

/// Opens an `http://` or `https://` URL in the user's default browser.
pub fn open_url(url: &str) -> Result<()> {
    #[cfg(unix)]
    {
        unix::open_url(url)
    }
    #[cfg(windows)]
    {
        windows::open_url(url)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = url;
        Err(crate::error::AiupError::PlatformUnsupported(
            "open_url is unsupported on this platform".to_string(),
        ))
    }
}

/// Persistently adds `dirs` to the user's shell/environment `PATH`.
pub fn setup_path(dirs: &[PathBuf]) -> Result<Vec<String>> {
    #[cfg(unix)]
    {
        unix::setup_path(dirs)
    }
    #[cfg(windows)]
    {
        windows::setup_path(dirs)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = dirs;
        Ok(Vec::new())
    }
}
