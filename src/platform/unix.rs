//! Unix (macOS and Linux) platform operations: resource limits, process
//! inspection, tree signaling, Trash, URL opening, `SudoKeepalive`, and PATH setup.

#![cfg(unix)]

use std::collections::{HashMap, HashSet};
#[cfg(target_os = "macos")]
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{Error, ErrorKind, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
#[cfg(target_os = "macos")]
use std::path::Component;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(target_os = "linux")]
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error::Result;
use crate::timeutil;

const TARGET_NOFILE: libc::rlim_t = 4096;
const PATH_BLOCK_START: &str = "# >>> aiup PATH >>>";
const PATH_BLOCK_END: &str = "# <<< aiup PATH <<<";

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn proc_listallpids(buffer: *mut libc::c_void, buffersize: libc::c_int) -> libc::c_int;
    fn proc_pidpath(
        pid: libc::c_int,
        buffer: *mut libc::c_void,
        buffersize: u32,
    ) -> libc::c_int;
}

/// Raises `RLIMIT_NOFILE` soft limit to `min(hard, 4096)` when lower.
pub fn raise_nofile_limit() {
    let mut rl = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `rl` is a valid mutable `libc::rlimit` passed to `getrlimit`.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) } != 0 {
        return;
    }
    if rl.rlim_cur == libc::RLIM_INFINITY || rl.rlim_cur >= TARGET_NOFILE {
        return;
    }
    let new_soft = if rl.rlim_max == libc::RLIM_INFINITY {
        TARGET_NOFILE
    } else {
        rl.rlim_max.min(TARGET_NOFILE)
    };
    if new_soft > rl.rlim_cur {
        rl.rlim_cur = new_soft;
        // SAFETY: `rl` holds valid soft/hard limits within the kernel's hard bound.
        let _ = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &rl) };
    }
}

/// Returns true when the effective UID is root (0).
pub fn is_root() -> bool {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Checks whether `pid` currently exists, is not a zombie, and is owned/accessible
/// by this user without sending a fatal signal.
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if raw_pid <= 0 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` only checks process existence and signal permission.
    // `EPERM` means the PID belongs to another user (such as a recycled system PID),
    // so treat it as not our live process.
    if unsafe { libc::kill(raw_pid, 0) } != 0 {
        return false;
    }
    !process_info(raw_pid).is_some_and(|info| info.zombie)
}

/// Returns the OS-recorded process start time in milliseconds since the Unix
/// epoch, or `None` when `pid` is not running, inaccessible, or unsupported.
pub fn process_started_ms(pid: u32) -> Option<u64> {
    if !pid_alive(pid) {
        return None;
    }
    let raw_pid = libc::pid_t::try_from(pid).ok()?;
    let info = process_info(raw_pid)?;

    #[cfg(target_os = "macos")]
    {
        Some(
            info.start
                .0
                .saturating_mul(1000)
                .saturating_add(info.start.1 / 1000),
        )
    }

    #[cfg(target_os = "linux")]
    {
        let boot_secs = linux_boot_time_secs()?;
        // SAFETY: `sysconf(_SC_CLK_TCK)` is thread-safe and has no preconditions.
        let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if clk_tck <= 0 {
            return None;
        }
        let ticks_ms = (info.start.0 as u128).saturating_mul(1000) / (clk_tck as u128);
        boot_secs
            .saturating_mul(1000)
            .checked_add(u64::try_from(ticks_ms).ok()?)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = info;
        None
    }
}

type ProcessStart = (u64, u64);

struct ProcessInfo {
    parent: libc::pid_t,
    pgid: libc::pid_t,
    start: ProcessStart,
    zombie: bool,
}

pub(super) struct UnixProcessTree {
    root: libc::pid_t,
    root_start: Option<ProcessStart>,
    use_group: bool,
    descendants: HashMap<libc::pid_t, ProcessStart>,
}

impl UnixProcessTree {
    pub(super) fn new(pid: u32, is_pgroup_leader: bool) -> Option<Self> {
        let root = libc::pid_t::try_from(pid).ok()?;
        if root <= 1 || pid == std::process::id() {
            return None;
        }
        // SAFETY: `getpgrp` has no preconditions.
        let use_group = is_pgroup_leader && root != unsafe { libc::getpgrp() };
        let root_start = process_info(root).map(|info| info.start);
        Some(Self {
            root,
            root_start,
            use_group,
            descendants: HashMap::new(),
        })
    }

    pub(super) fn collect_descendants(&mut self, root_unreaped: bool) {
        if !root_unreaped && self.descendants.is_empty() {
            return;
        }
        let mut pending: Vec<_> = root_unreaped.then_some(self.root).into_iter().collect();
        let mut by_parent: HashMap<_, Vec<_>> = HashMap::new();
        for pid in process_ids() {
            if pid <= 1 || pid == self.root || pid as u32 == std::process::id() {
                continue;
            }
            if let Some(info) = process_info(pid) {
                // Previously seen descendants may have been reparented after SIGTERM,
                // and processes in our child's group may have been reparented before walk.
                if self.descendants.get(&pid) == Some(&info.start) {
                    pending.push(pid);
                } else if self.use_group && root_unreaped && info.pgid == self.root {
                    self.descendants.insert(pid, info.start);
                    pending.push(pid);
                }
                by_parent
                    .entry(info.parent)
                    .or_default()
                    .push((pid, info.start));
            }
        }
        while let Some(parent) = pending.pop() {
            if let Some(children) = by_parent.remove(&parent) {
                for (pid, start) in children {
                    self.descendants.insert(pid, start);
                    pending.push(pid);
                }
            }
        }
    }

    pub(super) fn signal(&self, signal: libc::c_int, root_unreaped: bool) {
        if root_unreaped {
            let root_matches = match self.root_start {
                Some(expected) => {
                    process_info(self.root).is_some_and(|info| info.start == expected)
                }
                None => true,
            };
            if root_matches {
                if self.use_group {
                    // SAFETY: This group is separate from our own, its leader is unreaped,
                    // and its ID is greater than 1.
                    let _ = unsafe { libc::killpg(self.root, signal) };
                }
                // SAFETY: The child PID is still owned by the caller and is greater than 1.
                let _ = unsafe { libc::kill(self.root, signal) };
            }
        }
        for (&pid, &start) in &self.descendants {
            if let Some(info) = process_info(pid) {
                if info.start == start
                    && !info.zombie
                    && !(self.use_group && root_unreaped && info.pgid == self.root)
                {
                    // SAFETY: This positive PID matched a captured live descendant.
                    let _ = unsafe { libc::kill(pid, signal) };
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_boot_time_secs() -> Option<u64> {
    static BTIME: OnceLock<Option<u64>> = OnceLock::new();
    *BTIME.get_or_init(|| {
        let content = fs::read_to_string("/proc/stat").ok()?;
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("btime ") {
                return rest.trim().parse::<u64>().ok();
            }
        }
        None
    })
}

#[cfg(target_os = "linux")]
fn process_ids() -> impl Iterator<Item = libc::pid_t> {
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
}

#[cfg(target_os = "linux")]
fn process_info(pid: libc::pid_t) -> Option<ProcessInfo> {
    let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
    // The process name can contain spaces, ')' and non-UTF-8 bytes.
    let name_end = stat.iter().rposition(|&byte| byte == b')')?;
    let mut fields = std::str::from_utf8(&stat[name_end + 1..])
        .ok()?
        .split_ascii_whitespace();
    let state = fields.next()?; // Field 3: process state.
    let parent = fields.next()?.parse().ok()?; // Field 4: PPID.
    let pgid = fields.next()?.parse().ok()?; // Field 5: PGRP.
    let start = fields.nth(16)?.parse().ok()?; // Field 22: start time in clock ticks.
    Some(ProcessInfo {
        parent,
        pgid,
        start: (start, 0),
        zombie: matches!(state, "Z" | "X" | "x"),
    })
}

#[cfg(target_os = "macos")]
fn process_info(pid: libc::pid_t) -> Option<ProcessInfo> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: The buffer has exactly the size of the requested BSD info structure.
    let written = unsafe {
        libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size)
    };
    if written != size {
        return None;
    }
    // SAFETY: A full-size response initializes the BSD info structure.
    let info = unsafe { info.assume_init() };
    let parent = libc::pid_t::try_from(info.pbi_ppid).ok()?;
    let pgid = libc::pid_t::try_from(info.pbi_pgid).ok()?;
    Some(ProcessInfo {
        parent,
        pgid,
        start: (info.pbi_start_tvsec, info.pbi_start_tvusec),
        zombie: info.pbi_status == libc::SZOMB,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_ids() -> std::iter::Empty<libc::pid_t> {
    std::iter::empty()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_info(_pid: libc::pid_t) -> Option<ProcessInfo> {
    None
}

/// Enumerates running executable paths on macOS (via `libproc`) or Linux
/// (`/proc/<pid>/exe`).
pub fn running_exe_paths() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        macos_running_exe_paths()
    }

    #[cfg(target_os = "linux")]
    {
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir("/proc") else {
            return out;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if let Ok(exe) = fs::read_link(entry.path().join("exe")) {
                out.push(exe);
            }
        }
        out
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Vec::new()
    }
}

/// Extracts unique `.app` bundle paths (macOS) or unique executable paths (Linux)
/// from a previously captured `running_exe_paths()` snapshot.
pub fn app_paths_from_exe_paths(exe_paths: &[PathBuf]) -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for path in exe_paths {
            if let Some(bundle) = extract_app_bundle_path(path) {
                if seen.insert(bundle.clone()) {
                    out.push(bundle);
                }
            }
        }
        out
    }

    #[cfg(target_os = "linux")]
    {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for exe in exe_paths {
            if seen.insert(exe.clone()) {
                out.push(exe.clone());
            }
        }
        out
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = exe_paths;
        Vec::new()
    }
}

/// Extracts unique executable basenames from a previously captured
/// `running_exe_paths()` snapshot.
pub fn process_names_from_exe_paths(exe_paths: &[PathBuf]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for path in exe_paths {
        if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
            if !name.is_empty() && seen.insert(name.to_string()) {
                out.push(name.to_string());
            }
        }
    }
    out
}

/// Enumerates running `.app` bundle paths on macOS (via `libproc`) or running
/// executable paths from `/proc/<pid>/exe` on Linux.
pub fn running_app_paths() -> Vec<PathBuf> {
    app_paths_from_exe_paths(&running_exe_paths())
}

/// Enumerates running process basenames on macOS (`libproc`) or Linux (`/proc`).
pub fn running_process_names() -> Vec<String> {
    #[cfg(target_os = "macos")]
    {
        process_names_from_exe_paths(&macos_running_exe_paths())
    }

    #[cfg(target_os = "linux")]
    {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir("/proc") else {
            return out;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let proc_dir = entry.path();
            if let Ok(comm) = fs::read_to_string(proc_dir.join("comm")) {
                let trimmed = comm.trim();
                if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                    out.push(trimmed.to_string());
                }
            }
            if let Ok(exe) = fs::read_link(proc_dir.join("exe")) {
                if let Some(base) = exe.file_name().and_then(|s| s.to_str()) {
                    if !base.is_empty() && seen.insert(base.to_string()) {
                        out.push(base.to_string());
                    }
                }
            }
        }
        out
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Vec::new()
    }
}

#[cfg(target_os = "macos")]
fn process_ids() -> Vec<libc::pid_t> {
    // SAFETY: Passing NULL/0 queries the current PID count.
    let est = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
    if est <= 0 {
        return Vec::new();
    }
    let cap = (est as usize).saturating_add(64).min(65_536);
    let mut pids: Vec<libc::pid_t> = vec![0; cap];
    let byte_len = match libc::c_int::try_from(pids.len() * std::mem::size_of::<libc::pid_t>()) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };

    // SAFETY: `pids` is an allocated buffer of `byte_len` bytes.
    let filled = unsafe {
        proc_listallpids(
            pids.as_mut_ptr().cast::<libc::c_void>(),
            byte_len,
        )
    };
    if filled <= 0 {
        return Vec::new();
    }
    pids.truncate((filled as usize).min(pids.len()));
    pids
}

#[cfg(target_os = "macos")]
fn macos_running_exe_paths() -> Vec<PathBuf> {
    const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;

    let pids = process_ids();
    let mut out = Vec::with_capacity(pids.len());
    let mut buf = [0u8; PROC_PIDPATHINFO_MAXSIZE];
    for pid in pids {
        if pid <= 0 {
            continue;
        }
        // SAFETY: `buf` is `PROC_PIDPATHINFO_MAXSIZE` bytes long.
        let n = unsafe {
            proc_pidpath(
                pid as libc::c_int,
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len() as u32,
            )
        };
        if n > 0 {
            let len = (n as usize).min(buf.len());
            let os = OsStr::from_bytes(&buf[..len]);
            out.push(PathBuf::from(os));
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn extract_app_bundle_path(exe_path: &Path) -> Option<PathBuf> {
    let mut acc = PathBuf::new();
    for comp in exe_path.components() {
        acc.push(comp);
        if let Component::Normal(part) = comp {
            if let Some(s) = part.to_str() {
                if s.len() > 4 && s[s.len() - 4..].eq_ignore_ascii_case(".app") {
                    return Some(acc);
                }
            }
        }
    }
    None
}

/// Moves `path` to the OS Trash (`~/.Trash` on macOS, FreeDesktop Trash on Linux).
pub fn move_to_trash(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    let abs = absolute_no_follow(path)?;
    let home = crate::paths::home_dir()?;

    if abs == Path::new("/") || abs == home {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            format!("refusing to move protected path to Trash: {}", abs.display()),
        )
        .into());
    }

    #[cfg(target_os = "macos")]
    {
        let trash_dir = home.join(".Trash");
        if abs == trash_dir || abs.starts_with(&trash_dir) || trash_dir.starts_with(&abs) {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                format!("refusing to move Trash-related path: {}", abs.display()),
            )
            .into());
        }
        if !trash_dir.exists() {
            fs::create_dir_all(&trash_dir)?;
        }
        let trash_meta = fs::metadata(&trash_dir)?;
        if meta.dev() != trash_meta.dev() {
            return Err(Error::new(
                ErrorKind::CrossesDevices,
                format!(
                    "{} is on a different volume than {}",
                    abs.display(),
                    trash_dir.display()
                ),
            )
            .into());
        }
        let leaf = abs
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("item");
        let stamp = unix_timestamp_secs();
        for attempt in 0..1000u32 {
            let candidate_name = if attempt == 0 {
                leaf.to_string()
            } else {
                format!("aiup-{}-{}-{}", stamp, attempt, leaf)
            };
            let dest = trash_dir.join(candidate_name);
            if fs::symlink_metadata(&dest).is_err() {
                fs::rename(&abs, &dest)?;
                return Ok(());
            }
        }
        Err(Error::new(
            ErrorKind::AlreadyExists,
            format!("could not find a free Trash name for {}", abs.display()),
        )
        .into())
    }

    #[cfg(not(target_os = "macos"))]
    {
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".local").join("share"));
        let trash_dir = data_home.join("Trash");
        if abs == trash_dir || abs.starts_with(&trash_dir) || trash_dir.starts_with(&abs) {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                format!("refusing to move Trash-related path: {}", abs.display()),
            )
            .into());
        }

        let files_dir = trash_dir.join("files");
        let info_dir = trash_dir.join("info");
        for dir in [&trash_dir, &files_dir, &info_dir] {
            ensure_private_dir(dir)?;
        }

        let trash_meta = fs::metadata(&files_dir)?;
        if meta.dev() != trash_meta.dev() {
            // Fall back to `gio trash` for cross-device moves when available.
            if let Some(gio) = super::which("gio") {
                let status = Command::new(gio)
                    .args(["trash", "--"])
                    .arg(&abs)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()?;
                if status.success() && fs::symlink_metadata(&abs).is_err() {
                    return Ok(());
                }
            }
            return Err(Error::new(
                ErrorKind::CrossesDevices,
                format!(
                    "{} is on a different filesystem than {}",
                    abs.display(),
                    trash_dir.display()
                ),
            )
            .into());
        }

        let leaf = abs
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("item");
        let (stem, ext) = split_stem_ext(leaf);
        let trashinfo = format_trashinfo(&abs);

        for attempt in 1..10_000u32 {
            let name = if attempt == 1 {
                leaf.to_string()
            } else {
                format!("{stem}.{attempt}{ext}")
            };
            let info_path = info_dir.join(format!("{name}.trashinfo"));
            let dest = files_dir.join(&name);

            let mut file = match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&info_path)
            {
                Ok(f) => f,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            };

            if fs::symlink_metadata(&dest).is_ok() {
                drop(file);
                let _ = fs::remove_file(&info_path);
                continue;
            }

            if let Err(e) = file
                .write_all(trashinfo.as_bytes())
                .and_then(|()| file.sync_all())
            {
                drop(file);
                let _ = fs::remove_file(&info_path);
                return Err(e.into());
            }
            drop(file);

            if let Err(e) = fs::rename(&abs, &dest) {
                let _ = fs::remove_file(&info_path);
                return Err(e.into());
            }
            return Ok(());
        }

        Err(Error::new(
            ErrorKind::AlreadyExists,
            format!("could not find a free Trash name for {}", abs.display()),
        )
        .into())
    }
}

/// Opens an `http://` or `https://` URL in the user's default browser.
pub fn open_url(url: &str) -> Result<()> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "refusing to open non-http(s) URL",
        )
        .into());
    }

    if url.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "refusing to open URL containing whitespace or control characters",
        )
        .into());
    }

    #[cfg(target_os = "macos")]
    {
        spawn_detached(Path::new("/usr/bin/open"), &[url])
    }

    #[cfg(not(target_os = "macos"))]
    {
        if let Some(xdg) = super::which("xdg-open") {
            return spawn_detached(&xdg, &[url]);
        }
        if let Some(gio) = super::which("gio") {
            return spawn_detached(&gio, &["open", url]);
        }
        if let Some(wslview) = super::which("wslview") {
            return spawn_detached(&wslview, &[url]);
        }
        Err(Error::new(
            ErrorKind::NotFound,
            "no URL opener found (tried xdg-open, gio, wslview)",
        )
        .into())
    }
}

fn spawn_detached(program: &Path, args: &[&str]) -> Result<()> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `setsid()` is async-signal-safe and detaches the browser opener.
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    // Reap the detached opener in a tiny helper thread so it does not linger as a zombie.
    let _ = std::thread::Builder::new()
        .name("aiup-reap".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

/// Authenticates `sudo` once up front on an interactive TTY (supporting macOS
/// Touch ID natively) and keeps the ticket alive in the background every 55s.
pub struct SudoKeepalive {
    authenticated: bool,
    stop_tx: Option<tokio::sync::watch::Sender<bool>>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl SudoKeepalive {
    fn inactive() -> Self {
        Self {
            authenticated: false,
            stop_tx: None,
            handle: None,
        }
    }

    /// Starts upfront sudo authentication and background keepalive when eligible.
    pub async fn start(no_sudo: bool, interactive: bool) -> Result<Self> {
        if no_sudo || !interactive || is_root() {
            return Ok(Self::inactive());
        }
        let Some(sudo_path) = super::which("sudo") else {
            return Ok(Self::inactive());
        };

        // First probe without prompting (`sudo -n true`).
        let probe = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::process::Command::new(&sudo_path)
                .kill_on_drop(true)
                .args(["-n", "true"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        )
        .await;

        let already_authed = matches!(probe, Ok(Ok(s)) if s.success());
        if !already_authed {
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            let status = tokio::process::Command::new(&sudo_path)
                .kill_on_drop(true)
                .arg("-v")
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .await;
            match status {
                Ok(s) if s.success() => {}
                _ => return Ok(Self::inactive()),
            }
        }

        let (tx, mut rx) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn(async move {
            let interval = Duration::from_secs(55);
            loop {
                tokio::select! {
                    changed = rx.changed() => {
                        if changed.is_err() || *rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(interval) => {
                        let refresh = tokio::time::timeout(
                            Duration::from_secs(15),
                            tokio::process::Command::new(&sudo_path)
                                .kill_on_drop(true)
                                .args(["-n", "-v"])
                                .stdin(Stdio::null())
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .status(),
                        )
                        .await;
                        match refresh {
                            Ok(Ok(s)) if s.success() => {}
                            _ => break,
                        }
                    }
                }
            }
        });

        Ok(Self {
            authenticated: true,
            stop_tx: Some(tx),
            handle: Some(handle),
        })
    }

    /// Returns true if sudo authentication succeeded.
    pub fn authenticated(&self) -> bool {
        self.authenticated
    }

    /// Cleanly stops the background keepalive task.
    pub async fn stop(mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(handle) = self.handle.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl Drop for SudoKeepalive {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum BlockPlacement {
    Top,
    Bottom,
}

/// Updates user shell rc/profile files (`~/.zshenv`, `~/.zprofile`, `~/.zshrc`,
/// `~/.bashrc`, `~/.bash_profile`, `~/.profile`, or `~/.config/fish/conf.d/aiup.fish`)
/// with an idempotent `# >>> aiup PATH >>>` block.
///
/// Inserts the block at the top of `~/.bashrc` so non-interactive SSH bash
/// invocations apply PATH before distro early-return guards, updates `~/.zshenv`
/// for non-interactive SSH zsh invocations, and keeps `~/.zprofile` in parity on
/// macOS. Returns the list of modified file paths.
pub fn setup_path(dirs: &[PathBuf]) -> Result<Vec<String>> {
    let mut clean_dirs: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for dir in dirs {
        if dir
            .as_os_str()
            .as_bytes()
            .iter()
            .any(|&byte| matches!(byte, b'\n' | b'\r' | b'\0' | b':'))
        {
            continue;
        }
        let s = dir.to_string_lossy().trim().to_string();
        if !s.is_empty() && seen.insert(s.clone()) {
            clean_dirs.push(s);
        }
    }
    if clean_dirs.is_empty() {
        return Ok(Vec::new());
    }

    let home = crate::paths::home_dir()?;
    let shell = std::env::var("SHELL").unwrap_or_default();
    let shell_name = Path::new(&shell)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&shell);
    let mut updated = Vec::new();

    let mut posix_targets: Vec<(PathBuf, BlockPlacement)> = Vec::new();
    let zshenv = home.join(".zshenv");
    let zprofile = home.join(".zprofile");
    let zshrc = home.join(".zshrc");
    let bashrc = home.join(".bashrc");
    let bash_profile = home.join(".bash_profile");
    let profile = home.join(".profile");

    let want_zsh = shell_name == "zsh"
        || cfg!(target_os = "macos")
        || zshrc.exists()
        || zprofile.exists()
        || zshenv.exists();
    if want_zsh {
        posix_targets.push((zshenv, BlockPlacement::Bottom));
        if cfg!(target_os = "macos") || zprofile.exists() {
            posix_targets.push((zprofile, BlockPlacement::Bottom));
        }
        if shell_name == "zsh" || zshrc.exists() {
            posix_targets.push((zshrc, BlockPlacement::Bottom));
        }
    }

    let want_bash = shell_name == "bash" || bashrc.exists() || bash_profile.exists();
    if want_bash {
        // Place at the top of `.bashrc` so non-interactive SSH shells update PATH
        // before distro guards like `case $- in *i*) ;; *) return;; esac`.
        posix_targets.push((bashrc, BlockPlacement::Top));
        if bash_profile.exists() || (cfg!(target_os = "macos") && shell_name == "bash") {
            posix_targets.push((bash_profile, BlockPlacement::Bottom));
        }
    }

    let want_profile = !cfg!(target_os = "macos")
        || posix_targets.is_empty()
        || matches!(shell_name, "sh" | "dash" | "ksh")
        || (!want_zsh && !want_bash && profile.exists());
    if want_profile {
        posix_targets.push((profile, BlockPlacement::Bottom));
    }

    for (target, placement) in posix_targets {
        if upsert_posix_path_block(&target, &clean_dirs, placement)? {
            updated.push(target.to_string_lossy().into_owned());
        }
    }

    let fish_dir = home.join(".config").join("fish");
    if shell_name == "fish" || fish_dir.is_dir() {
        let fish_conf = fish_dir.join("conf.d").join("aiup.fish");
        if let Some(parent) = fish_conf.parent() {
            fs::create_dir_all(parent)?;
        }
        if upsert_fish_path_block(&fish_conf, &clean_dirs)? {
            updated.push(fish_conf.to_string_lossy().into_owned());
        }
    }

    Ok(updated)
}

/// Prepends existing fallback Homebrew/user directories to the process `PATH`
/// if missing.
///
/// Must be called during single-threaded startup before spawning tasks.
pub fn ensure_user_paths_in_env() {
    let mut desired: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "macos")]
    {
        desired.push(PathBuf::from("/opt/homebrew/bin"));
        desired.push(PathBuf::from("/opt/homebrew/sbin"));
    }
    #[cfg(target_os = "linux")]
    {
        desired.push(PathBuf::from("/home/linuxbrew/.linuxbrew/bin"));
        desired.push(PathBuf::from("/home/linuxbrew/.linuxbrew/sbin"));
    }
    desired.push(PathBuf::from("/usr/local/bin"));
    if let Ok(home) = crate::paths::home_dir() {
        desired.push(home.join(".local").join("bin"));
    }

    let current_os = std::env::var_os("PATH").unwrap_or_default();
    let existing: Vec<PathBuf> = std::env::split_paths(&current_os)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();

    let mut to_prepend: Vec<PathBuf> = Vec::new();
    for dir in desired {
        if dir.is_dir() && !existing.iter().any(|p| p == &dir) {
            to_prepend.push(dir);
        }
    }
    if to_prepend.is_empty() {
        return;
    }

    to_prepend.extend(existing);
    if let Ok(joined) = std::env::join_paths(&to_prepend) {
        // SAFETY: Called once at single-threaded process startup via `init_process()`
        // before spawning worker threads or async tasks.
        unsafe {
            std::env::set_var("PATH", joined);
        }
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn absolute_no_follow(path: &Path) -> Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let Some(leaf) = abs.file_name().map(ToOwned::to_owned) else {
        return Ok(PathBuf::from("/"));
    };
    let parent = abs.parent().unwrap_or_else(|| Path::new("/"));
    let resolved_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    Ok(resolved_parent.join(leaf))
}

#[cfg(target_os = "macos")]
fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(not(target_os = "macos"))]
fn ensure_private_dir(dir: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                format!("refusing non-directory or symlink Trash path: {}", dir.display()),
            )
            .into());
        }
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn split_stem_ext(leaf: &str) -> (&str, &str) {
    if let Some(dot) = leaf.rfind('.') {
        if dot > 0 {
            return (&leaf[..dot], &leaf[dot..]);
        }
    }
    (leaf, "")
}

#[cfg(not(target_os = "macos"))]
fn format_trashinfo(target: &Path) -> String {
    let encoded = percent_encode_path(target.as_os_str().as_bytes());
    let stamp = local_iso8601_now();
    format!("[Trash Info]\nPath={encoded}\nDeletionDate={stamp}\n")
}

#[cfg(not(target_os = "macos"))]
fn percent_encode_path(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

#[cfg(not(target_os = "macos"))]
fn local_iso8601_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `secs` and `tm` are valid pointers for `localtime_r`.
    let ptr = unsafe { libc::localtime_r(&secs, &mut tm) };
    if ptr.is_null() {
        return "1970-01-01T00:00:00".to_string();
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

fn escape_double_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '"' | '\\' | '$' | '`') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn escape_fish_double_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '"' | '\\' | '$') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn unescape_double_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                if matches!(next, '"' | '\\' | '$' | '`') {
                    out.push(next);
                } else {
                    out.push('\\');
                    out.push(next);
                }
            } else {
                out.push('\\');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn merge_dirs(existing_dirs: Vec<String>, new_dirs: &[String]) -> Vec<String> {
    let mut merged = Vec::new();
    let mut seen = HashSet::new();
    for dir in existing_dirs.into_iter().chain(new_dirs.iter().cloned()) {
        if !dir.is_empty()
            && !dir
                .bytes()
                .any(|byte| matches!(byte, b'\n' | b'\r' | b'\0' | b':'))
            && seen.insert(dir.clone())
        {
            merged.push(dir);
        }
    }
    merged
}

fn extract_posix_block_dirs(block_lines: &[&str]) -> Vec<String> {
    let mut legacy_dirs = Vec::new();
    let mut case_dirs = Vec::new();
    for &raw in block_lines {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed.strip_prefix("*) export PATH=\"") {
            if let Some(body) = rest
                .strip_suffix("${PATH:+:$PATH}\" ;;")
                .or_else(|| rest.strip_suffix(":$PATH\" ;;"))
            {
                let unescaped = unescape_double_quoted(body);
                if !unescaped.is_empty() {
                    case_dirs.push(unescaped);
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("export PATH=\"") {
            if let Some(body) = rest
                .strip_suffix(":$PATH\"")
                .or_else(|| rest.strip_suffix("${PATH:+:$PATH}\""))
            {
                for part in body.split(':') {
                    let unescaped = unescape_double_quoted(part);
                    if !unescaped.is_empty() {
                        legacy_dirs.push(unescaped);
                    }
                }
            }
        }
    }
    // `format_posix_path_block` emits `case` blocks in reverse order so the
    // first logical directory ends up earliest in PATH; reverse back to keep
    // repeated `setup_path` calls idempotent.
    case_dirs.reverse();
    legacy_dirs.extend(case_dirs);
    legacy_dirs
}

fn format_posix_path_block(dirs: &[String]) -> String {
    let mut lines = Vec::with_capacity(dirs.len() * 4 + 2);
    lines.push(PATH_BLOCK_START.to_string());
    // Emit in reverse order so the earliest directory ends up first in PATH.
    for dir in dirs.iter().rev() {
        let escaped = escape_double_quoted(dir);
        lines.push("case \":${PATH:-}:\" in".to_string());
        lines.push(format!("  *:\"{escaped}\":*) ;;"));
        lines.push(format!("  *) export PATH=\"{escaped}${{PATH:+:$PATH}}\" ;;"));
        lines.push("esac".to_string());
    }
    lines.push(PATH_BLOCK_END.to_string());
    lines.join("\n")
}

fn extract_fish_block_dirs(block_lines: &[&str]) -> Vec<String> {
    let mut dirs = Vec::new();
    for &raw in block_lines {
        let trimmed = raw.trim();
        let Some(rest) = trimmed.strip_prefix("fish_add_path -p ") else {
            continue;
        };
        let mut chars = rest.chars();
        while let Some(ch) = chars.next() {
            if ch != '"' {
                continue;
            }
            let mut buf = String::new();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some(next) = chars.next() {
                        buf.push(next);
                    }
                } else if c == '"' {
                    break;
                } else {
                    buf.push(c);
                }
            }
            if !buf.is_empty() {
                dirs.push(buf);
            }
        }
    }
    dirs
}

fn format_fish_path_block(dirs: &[String]) -> String {
    let fish_args: Vec<String> = dirs
        .iter()
        .map(|d| format!("\"{}\"", escape_fish_double_quoted(d)))
        .collect();
    format!(
        "{PATH_BLOCK_START}\nfish_add_path -p {}\n{PATH_BLOCK_END}",
        fish_args.join(" ")
    )
}

fn split_existing_block(existing: &str) -> Result<(Vec<&str>, Vec<&str>)> {
    let mut kept: Vec<&str> = Vec::new();
    let mut block_lines: Vec<&str> = Vec::new();
    let mut in_block = false;
    for line in existing.lines() {
        if line == PATH_BLOCK_START {
            in_block = true;
            continue;
        }
        if line == PATH_BLOCK_END {
            in_block = false;
            continue;
        }
        if in_block {
            block_lines.push(line);
        } else {
            kept.push(line);
        }
    }
    if in_block {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "unclosed aiup PATH block in shell rc file",
        )
        .into());
    }
    Ok((kept, block_lines))
}

fn upsert_posix_path_block(
    path: &Path,
    new_dirs: &[String],
    placement: BlockPlacement,
) -> Result<bool> {
    let existing = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let (kept, old_block_lines) = split_existing_block(&existing)?;
    let existing_dirs = extract_posix_block_dirs(&old_block_lines);
    let merged = merge_dirs(existing_dirs, new_dirs);
    let block = format_posix_path_block(&merged);
    write_upserted_block(path, &existing, kept, &block, placement)
}

fn upsert_fish_path_block(path: &Path, new_dirs: &[String]) -> Result<bool> {
    let existing = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let (kept, old_block_lines) = split_existing_block(&existing)?;
    let existing_dirs = extract_fish_block_dirs(&old_block_lines);
    let merged = merge_dirs(existing_dirs, new_dirs);
    let block = format_fish_path_block(&merged);
    write_upserted_block(path, &existing, kept, &block, BlockPlacement::Bottom)
}

fn write_upserted_block(
    path: &Path,
    existing: &str,
    mut kept: Vec<&str>,
    block: &str,
    placement: BlockPlacement,
) -> Result<bool> {
    let mut new_text = String::new();
    match placement {
        BlockPlacement::Bottom => {
            while kept.last().is_some_and(|l| l.is_empty()) {
                kept.pop();
            }
            if !kept.is_empty() {
                new_text.push_str(&kept.join("\n"));
                new_text.push_str("\n\n");
            }
            new_text.push_str(block);
            new_text.push('\n');
        }
        BlockPlacement::Top => {
            let shebang = kept
                .first()
                .copied()
                .filter(|line| line.starts_with("#!"));
            let start_idx = usize::from(shebang.is_some());
            let mut rest = &kept[start_idx..];
            while rest.first().is_some_and(|l| l.is_empty()) {
                rest = &rest[1..];
            }
            while rest.last().is_some_and(|l| l.is_empty()) {
                rest = &rest[..rest.len() - 1];
            }
            if let Some(line) = shebang {
                new_text.push_str(line);
                new_text.push_str("\n\n");
            }
            new_text.push_str(block);
            if !rest.is_empty() {
                new_text.push_str("\n\n");
                new_text.push_str(&rest.join("\n"));
            }
            new_text.push('\n');
        }
    }

    if new_text == existing {
        return Ok(false);
    }

    // Resolve symlinks on existing files so dotfile managers keep their link intact,
    // and refuse to clobber dangling symlinks.
    let target = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => fs::canonicalize(path).map_err(|err| {
            Error::new(
                err.kind(),
                format!(
                    "refusing to overwrite dangling symlink {}: {err}",
                    path.display()
                ),
            )
        })?,
        Ok(_) => path.to_path_buf(),
        Err(err) if err.kind() == ErrorKind::NotFound => path.to_path_buf(),
        Err(err) => return Err(err.into()),
    };
    let mode = fs::metadata(&target)
        .map(|m| m.permissions().mode() & 0o7777)
        .unwrap_or(0o644);
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("rc");

    let mut created: Option<(PathBuf, fs::File)> = None;
    for _ in 0..16 {
        let candidate = parent.join(format!(".{file_name}.aiup.{}.tmp", timeutil::random_hex(8)));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&candidate)
        {
            Ok(file) => {
                created = Some((candidate, file));
                break;
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    }
    let (tmp_path, mut tmp_file) = created.ok_or_else(|| {
        Error::new(
            ErrorKind::AlreadyExists,
            format!("could not allocate temporary file next to {}", target.display()),
        )
    })?;

    if let Err(e) = tmp_file
        .write_all(new_text.as_bytes())
        .and_then(|()| tmp_file.sync_all())
    {
        drop(tmp_file);
        let _ = fs::remove_file(&tmp_path);
        return Err(e.into());
    }
    drop(tmp_file);
    let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(mode));
    if let Err(e) = fs::rename(&tmp_path, &target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e.into());
    }

    Ok(true)
}
