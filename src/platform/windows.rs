//! Windows platform operations: elevation checks, process liveness, Win32 Job
//! Objects, Toolhelp32 process enumeration, Recycle Bin, URL opening, HKCU
//! PATH updates with `WM_SETTINGCHANGE`, PowerShell `-EncodedCommand` encoding,
//! and Uninstall registry scanning.

#![cfg(windows)]

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Error, ErrorKind};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFILEOPSTRUCTW,
    SHFileOperationW, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SMTO_ABORTIFHUNG, SW_SHOWNORMAL, SendMessageTimeoutW, WM_SETTINGCHANGE,
};
use winreg::enums::{
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY, KEY_WRITE,
    RegType,
};
use winreg::{RegKey, RegValue};

use crate::error::Result;

const STILL_ACTIVE: u32 = 259;
const WINDOWS_TO_UNIX_EPOCH_100NS: u64 = 116_444_736_000_000_000;
const UNINSTALL_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";

/// Returns true if the current process has an elevated administrator token.
pub fn is_elevated() -> bool {
    // SAFETY: Queries the current process token for `TokenElevation` and closes the token handle.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 || token.is_null() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut returned_len: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast::<core::ffi::c_void>(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned_len,
        );
        let _ = CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

/// Returns true if `pid` refers to a running Windows process accessible to this user.
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: Opens a handle to `pid`, checks termination state, and closes it.
    // `ERROR_ACCESS_DENIED` typically indicates a protected/SYSTEM process (such as
    // a recycled service PID) rather than our user-owned process.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid);
        if !handle.is_null() {
            let alive = WaitForSingleObject(handle, 0) == WAIT_TIMEOUT;
            let _ = CloseHandle(handle);
            return alive;
        }
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut exit_code);
        let _ = CloseHandle(handle);
        ok != 0 && exit_code == STILL_ACTIVE
    }
}

/// Returns the OS-recorded process creation time in milliseconds since the Unix
/// epoch, or `None` when `pid` is not running or inaccessible.
pub fn process_started_ms(pid: u32) -> Option<u64> {
    if !pid_alive(pid) {
        return None;
    }
    let ticks = process_creation_ticks(pid)?;
    ticks
        .checked_sub(WINDOWS_TO_UNIX_EPOCH_100NS)
        .map(|delta| delta / 10_000)
}

pub(super) fn process_creation_ticks(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    // SAFETY: Opens a limited-query handle, reads creation FILETIME, and closes the handle.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let ticks = handle_creation_ticks(handle);
        let _ = CloseHandle(handle);
        ticks
    }
}

unsafe fn handle_creation_ticks(handle: HANDLE) -> Option<u64> {
    let mut creation = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut kernel = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut user = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let ok = unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    Some(((creation.dwHighDateTime as u64) << 32) | (creation.dwLowDateTime as u64))
}

/// RAII wrapper around a Win32 Job Object configured with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Dropping this guard closes the job
/// handle and terminates all processes in the job tree unless [`JobGuard::disarm`]
/// was called after normal child exit.
pub struct JobGuard(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: Win32 Job Object handles are process-global kernel handles that can
// be transferred across threads and terminated/closed from any thread.
unsafe impl Send for JobGuard {}
// SAFETY: Win32 Job Object handles are safe to reference across threads.
unsafe impl Sync for JobGuard {}

impl JobGuard {
    /// Immediately terminates every process assigned to this job object.
    pub fn terminate(&self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a valid Job Object handle owned by this guard.
            unsafe {
                let _ = TerminateJobObject(self.0, 1);
            }
        }
    }

    /// Clears `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and closes the job handle so
    /// legitimate background installer helpers spawned by a normally-exiting
    /// child are not terminated when this guard is dropped.
    pub fn disarm(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is owned exclusively by this guard. Clearing
            // `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` before `CloseHandle` leaves
            // surviving job members alive on normal exit.
            unsafe {
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_BREAKAWAY_OK;
                let _ = SetInformationJobObject(
                    self.0,
                    JobObjectExtendedLimitInformation,
                    (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION)
                        .cast::<core::ffi::c_void>(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                let _ = CloseHandle(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is owned exclusively by this guard and closed once.
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

/// Best-effort fallback that terminates `root_pid` and any descendant processes
/// using Toolhelp32 while checking process creation times to avoid hitting
/// recycled PIDs.
pub(super) fn terminate_process_tree(root_pid: u32, root_creation: Option<u64>) {
    let self_pid = std::process::id();
    if root_pid == 0 || root_pid == self_pid {
        return;
    }

    let mut by_parent: HashMap<u32, Vec<u32>> = HashMap::new();
    // SAFETY: Creates a Toolhelp32 process snapshot, iterates entries, and closes it.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return;
        }

        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

        let mut ok = Process32FirstW(snap, &mut entry);
        while ok != 0 {
            let pid = entry.th32ProcessID;
            let ppid = entry.th32ParentProcessID;
            if pid != 0 && pid != self_pid && ppid != 0 {
                by_parent.entry(ppid).or_default().push(pid);
            }
            ok = Process32NextW(snap, &mut entry);
        }
        let _ = CloseHandle(snap);
    }

    let mut descendants = Vec::new();
    let mut visited = HashSet::new();
    let mut stack = vec![root_pid];
    visited.insert(root_pid);

    while let Some(parent) = stack.pop() {
        if let Some(children) = by_parent.remove(&parent) {
            for child_pid in children {
                if visited.insert(child_pid) {
                    descendants.push(child_pid);
                    stack.push(child_pid);
                }
            }
        }
    }

    // Terminate descendants first, then the root process if it still matches.
    for pid in descendants {
        terminate_verified_pid(pid, root_creation, false);
    }
    terminate_verified_pid(root_pid, root_creation, true);
}

fn terminate_verified_pid(pid: u32, root_creation: Option<u64>, exact_root: bool) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    // SAFETY: Opens the target process, verifies creation time against `root_creation`,
    // terminates it when verified, and closes the handle.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE, 0, pid);
        if handle.is_null() {
            return;
        }
        let allowed = match (root_creation, handle_creation_ticks(handle)) {
            (Some(expected), Some(actual)) if exact_root => actual == expected,
            (Some(expected), Some(actual)) => actual >= expected,
            (Some(_), None) => false,
            (None, _) => true,
        };
        if allowed {
            let _ = TerminateProcess(handle, 1);
        }
        let _ = CloseHandle(handle);
    }
}

/// Creates a Win32 Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and
/// assigns process `pid` to it.
pub fn attach_job_object(pid: u32) -> Option<JobGuard> {
    if pid == 0 {
        return None;
    }
    // SAFETY: Creates an anonymous job object, configures extended limits, and
    // assigns `pid`. All handles are closed on error paths.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }

        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;

        let set_ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<core::ffi::c_void>(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if set_ok == 0 {
            let _ = CloseHandle(job);
            return None;
        }

        let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
        if proc_handle.is_null() {
            let _ = CloseHandle(job);
            return None;
        }

        let assigned = AssignProcessToJobObject(job, proc_handle);
        let _ = CloseHandle(proc_handle);
        if assigned == 0 {
            // Clear kill-on-close before closing a job that failed assignment.
            info.BasicLimitInformation.LimitFlags = 0;
            let _ = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<core::ffi::c_void>(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            let _ = CloseHandle(job);
            return None;
        }

        Some(JobGuard(job))
    }
}

/// Enumerates running Windows process executable names via Toolhelp32 snapshot.
pub fn running_process_names() -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    // SAFETY: Creates a process snapshot, iterates `PROCESSENTRY32W`, and closes the snapshot.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return out;
        }

        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

        let mut ok = Process32FirstW(snap, &mut entry);
        while ok != 0 {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if !name.is_empty() && seen.insert(name.to_ascii_lowercase()) {
                out.push(name);
            }
            ok = Process32NextW(snap, &mut entry);
        }

        let _ = CloseHandle(snap);
    }

    out
}

/// Moves `path` to the Windows Recycle Bin using `SHFileOperationW` with
/// `FO_DELETE` + `FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT`.
pub fn move_to_trash(path: &Path) -> Result<()> {
    if path.as_os_str().encode_wide().any(|unit| unit == 0) {
        return Err(Error::new(ErrorKind::InvalidInput, "path contains a NUL character").into());
    }
    let abs = std::path::absolute(path)?;
    let _ = fs::symlink_metadata(&abs)?;

    if is_protected_windows_path(&abs) {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "refusing to move protected path to Recycle Bin: {}",
                abs.display()
            ),
        )
        .into());
    }

    // The shell API expects a standard drive path and a double-NUL-terminated list.
    const BACKSLASH: u16 = b'\\' as u16;
    const VERBATIM_PREFIX: [u16; 4] = [BACKSLASH, BACKSLASH, b'?' as u16, BACKSLASH];
    let mut wide: Vec<u16> = abs
        .as_os_str()
        .encode_wide()
        .map(|unit| if unit == b'/' as u16 { BACKSLASH } else { unit })
        .collect();
    if wide.starts_with(&VERBATIM_PREFIX) {
        if let Some(&[drive, colon, separator]) = wide.get(4..7) {
            if u8::try_from(drive).is_ok_and(|drive| drive.is_ascii_alphabetic())
                && colon == b':' as u16
                && separator == BACKSLASH
            {
                // Stripping the prefix could change the meaning of these components.
                if wide[7..].split(|&unit| unit == BACKSLASH).any(|part| {
                    part.last()
                        .is_some_and(|&unit| unit == b'.' as u16 || unit == b' ' as u16)
                }) {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "verbatim path contains a component ending in a dot or space",
                    )
                    .into());
                }
                drop(wide.drain(..4));
            }
        }
    }
    wide.push(0);
    wide.push(0);

    let mut op = SHFILEOPSTRUCTW {
        hwnd: std::ptr::null_mut(),
        wFunc: FO_DELETE,
        pFrom: wide.as_ptr(),
        pTo: std::ptr::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI) as u16,
        fAnyOperationsAborted: 0,
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: std::ptr::null(),
    };

    // SAFETY: `wide` holds a double-NUL-terminated path and stays alive across the call.
    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc != 0 || op.fAnyOperationsAborted != 0 {
        return Err(Error::new(
            ErrorKind::Other,
            format!(
                "SHFileOperationW failed to move {} to Recycle Bin (code {})",
                abs.display(),
                rc
            ),
        )
        .into());
    }
    Ok(())
}

/// Opens an `http://` or `https://` URL using `ShellExecuteW`.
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

    let verb = to_wide_nul("open");
    let target = to_wide_nul(url);

    // SAFETY: NUL-terminated UTF-16 strings remain alive for the duration of `ShellExecuteW`.
    let res = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    let code = res as isize;
    if code > 32 {
        return Ok(());
    }

    Err(Error::other(format!("ShellExecuteW failed to open URL (code {code})")).into())
}

const PATH_LIMIT: usize = 32767;

fn invalid_path() -> Error {
    Error::new(ErrorKind::InvalidData, "Cannot safely update the user PATH.")
}

fn decode_path(raw: &RegValue) -> std::io::Result<String> {
    if !matches!(raw.vtype, RegType::REG_SZ | RegType::REG_EXPAND_SZ)
        || raw.bytes.len() % 2 != 0 || raw.bytes.len() > PATH_LIMIT * 2
    {
        return Err(invalid_path());
    }
    let mut units: Vec<_> = raw.bytes.chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    if units.pop() != Some(0) {
        return Err(invalid_path());
    }
    let text = String::from_utf16(&units).map_err(|_| invalid_path())?;
    if text.contains(['\0', '\r', '\n']) || text.matches('"').count() % 2 != 0 {
        return Err(invalid_path());
    }
    Ok(text)
}

// Expand only for comparison and length checks. Keep the registry spelling intact.
fn expand_path(text: &str, expand: bool) -> std::io::Result<String> {
    let mut output = String::new();
    let mut rest = text;
    if expand {
        while let Some((before, tail)) = rest.split_once('%') {
            let Some((name, after)) = tail.split_once('%') else { break };
            output.push_str(before);
            match std::env::var(name) {
                Ok(value) => output.push_str(&value),
                Err(std::env::VarError::NotPresent) => output.push_str(&format!("%{name}%")),
                Err(_) => return Err(invalid_path()),
            }
            if output.len() > PATH_LIMIT * 3 {
                return Err(invalid_path());
            }
            rest = after;
        }
    }
    output.push_str(rest);
    if output.encode_utf16().count() >= PATH_LIMIT {
        return Err(invalid_path());
    }
    Ok(output)
}

fn path_entry_key(text: &str) -> PathBuf {
    // Path equality also handles repeated separators and interior "." components.
    // Keep the root separator so a drive-relative "C:" stays distinct from "C:\".
    let normalized = text.trim().replace('/', "\\").to_lowercase();
    if let Some(unc) = normalized.strip_prefix(r"\\?\unc\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    PathBuf::from(normalized.strip_prefix(r"\\?\").unwrap_or(&normalized))
}

/// Updates `HKCU\Environment` `Path` via `winreg` and broadcasts
/// `WM_SETTINGCHANGE` (`"Environment"`) via `SendMessageTimeoutW`.
pub fn setup_path(dirs: &[PathBuf]) -> Result<Vec<String>> {
    if dirs.is_empty() {
        return Ok(Vec::new());
    }

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let env_key = hkcu.open_subkey_with_flags("Environment", KEY_READ | KEY_WRITE)?;

    let read = || match env_key.get_raw_value("Path") {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let original = read()?;
    let candidates: Vec<_> = dirs.iter().filter_map(|dir| dir.to_str()).map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains(['\n', '\r', '\0', ';', '"']))
        .collect();
    let expand = match &original {
        Some(raw) => raw.vtype == RegType::REG_EXPAND_SZ,
        None => candidates.iter().any(|s| s.contains('%')),
    };
    let mut updated = original.as_ref().map(decode_path).transpose()?.unwrap_or_default();
    let expanded = expand_path(&updated, expand)?;
    let mut seen: HashSet<_> = std::env::split_paths(&expanded)
        .map(|path| path_entry_key(&path.to_string_lossy()))
        .collect();
    let initial_len = updated.len();
    for dir in candidates {
        let comparison = expand_path(dir, expand)?;
        if comparison.is_empty() || comparison.contains([';', '"', '\r', '\n']) {
            return Err(invalid_path().into());
        }
        if seen.insert(path_entry_key(&comparison)) {
            if !updated.is_empty() && !updated.ends_with(';') {
                updated.push(';');
            }
            updated.push_str(dir);
            if updated.encode_utf16().count() >= PATH_LIMIT {
                return Err(invalid_path().into());
            }
        }
    }
    if updated.len() == initial_len {
        return Ok(Vec::new());
    }
    expand_path(&updated, expand)?;
    let value = RegValue {
        bytes: updated.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect(),
        vtype: if expand { RegType::REG_EXPAND_SZ } else { RegType::REG_SZ },
    };
    // A different writer may have changed the value while we prepared the append.
    match (original, read()?) {
        (None, None) => {}
        (Some(old), Some(now)) if old.vtype == now.vtype && old.bytes == now.bytes => {}
        _ => return Err(Error::other("The user PATH changed during setup.").into()),
    }
    env_key.set_raw_value("Path", &value)?;

    let param = to_wide_nul("Environment");
    let mut result: usize = 0;
    // SAFETY: Broadcasts `WM_SETTINGCHANGE` with a NUL-terminated UTF-16 `"Environment"` string.
    unsafe {
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            param.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            5000,
            &mut result,
        );
    }

    Ok(vec![r"HKCU\Environment\Path".to_string()])
}

/// Encodes a PowerShell script as UTF-16LE Base64 suitable for `-EncodedCommand`.
pub fn encode_powershell_command(script: &str) -> String {
    let mut utf16le = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        utf16le.extend_from_slice(&unit.to_le_bytes());
    }
    base64_encode(&utf16le)
}

/// Reads `(DisplayName, DisplayVersion, InstallLocation)` entries from `HKCU`
/// and `HKLM` (64-bit and 32-bit WOW64 views) Uninstall registry keys.
pub fn read_uninstall_entries() -> Vec<(String, String, String)> {
    let views = [
        (HKEY_LOCAL_MACHINE, KEY_READ | KEY_WOW64_64KEY),
        (HKEY_LOCAL_MACHINE, KEY_READ | KEY_WOW64_32KEY),
        (HKEY_CURRENT_USER, KEY_READ),
    ];

    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for (hive, flags) in views {
        let root = RegKey::predef(hive);
        let Ok(uninstall) = root.open_subkey_with_flags(UNINSTALL_SUBKEY, flags) else {
            continue;
        };
        for sub_name in uninstall.enum_keys().flatten().take(5000) {
            let Ok(sub) = uninstall.open_subkey_with_flags(&sub_name, flags) else {
                continue;
            };
            let display_name = read_reg_string(&sub, "DisplayName");
            if display_name.is_empty() {
                continue;
            }
            if read_reg_dword(&sub, "SystemComponent").is_some_and(|v| v != 0) {
                continue;
            }
            if !read_reg_string(&sub, "ParentKeyName").is_empty()
                || !read_reg_string(&sub, "ReleaseType").is_empty()
            {
                continue;
            }
            let display_version = read_reg_string(&sub, "DisplayVersion");
            let install_location = read_reg_string(&sub, "InstallLocation")
                .trim_matches('"')
                .trim()
                .to_string();

            let dedup_key = (
                display_name.to_ascii_lowercase(),
                display_version.to_ascii_lowercase(),
                normalize_win_path_key(&install_location),
            );
            if seen.insert(dedup_key) {
                out.push((display_name, display_version, install_location));
            }
        }
    }

    out
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn to_wide_nul(s: &str) -> Vec<u16> {
    let mut out: Vec<u16> = s.encode_utf16().collect();
    out.push(0);
    out
}

fn normalize_win_path_key(s: &str) -> String {
    let normalized = s.trim().replace('/', "\\").to_ascii_lowercase();
    if let Some(unc_path) = normalized.strip_prefix(r"\\?\unc\") {
        return format!(r"\\{}", unc_path.trim_end_matches('\\'));
    }
    normalized
        .strip_prefix(r"\\?\")
        .unwrap_or(&normalized)
        .trim_end_matches('\\')
        .to_owned()
}

fn is_protected_windows_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let norm = normalize_win_path_key(&s);
    // Drive root like "c:"
    if norm.len() == 2 && norm.as_bytes()[1] == b':' {
        return true;
    }
    for var in [
        "USERPROFILE",
        "SystemRoot",
        "LOCALAPPDATA",
        "APPDATA",
        "ProgramFiles",
        "ProgramFiles(x86)",
    ] {
        if let Ok(val) = std::env::var(var) {
            let vnorm = normalize_win_path_key(&val);
            if !vnorm.is_empty()
                && (norm == vnorm || vnorm.starts_with(&format!("{norm}\\")))
            {
                return true;
            }
        }
    }
    false
}

fn read_reg_string(key: &RegKey, name: &str) -> String {
    key.get_value::<String, _>(name)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn read_reg_dword(key: &RegKey, name: &str) -> Option<u32> {
    key.get_value::<u32, _>(name).ok()
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut chunks = input.chunks_exact(3);
    for chunk in &mut chunks {
        let b0 = chunk[0];
        let b1 = chunk[1];
        let b2 = chunk[2];
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(TABLE[(((b1 & 0x0F) << 2) | (b2 >> 6)) as usize] as char);
        out.push(TABLE[(b2 & 0x3F) as usize] as char);
    }
    let rem = chunks.remainder();
    match rem.len() {
        1 => {
            let b0 = rem[0];
            out.push(TABLE[(b0 >> 2) as usize] as char);
            out.push(TABLE[((b0 & 0x03) << 4) as usize] as char);
            out.push('=');
            out.push('=');
        }
        2 => {
            let b0 = rem[0];
            let b1 = rem[1];
            out.push(TABLE[(b0 >> 2) as usize] as char);
            out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            out.push(TABLE[((b1 & 0x0F) << 2) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}
