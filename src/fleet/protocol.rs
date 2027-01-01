//! Fleet event framing and the on-disk spool used by attach.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::error::{AiupError, Result};
use crate::paths::Paths;
use crate::{platform, redact, timeutil};

pub const FLEET_EVENTS_SCHEMA: &str = "aiup-events-v2";
pub(super) const MAX_LINE: usize = 8 * 1024;
const ATTACH_POLL: Duration = Duration::from_millis(150);
const ATTACH_META_POLL: Duration = Duration::from_secs(1);
const ATTACH_KEEPALIVE: Duration = Duration::from_secs(15);
const DETACHED_WORKER: &str = "AIUP_FLEET_DETACHED_WORKER";
const DETACHED_NO_BREAKAWAY: &str = "AIUP_FLEET_DETACHED_NO_BREAKAWAY";
pub(super) const BREAKAWAY_WARNING: &str =
    "warning: could not break away from the parent Windows job; disconnecting SSH may stop this run";
const MAX_SPOOL_BYTES: usize = 16 * 1024 * 1024;
const SPOOL_LOG_RESERVE: usize = 64 * 1024;
const SPOOL_TERMINAL_RESERVE: usize = 16 * 1024;
const SPOOL_LOG_FULL: &str =
    "[aiup fleet: run event log reached 16 MiB; further log lines are omitted]";
const DEFAULT_RUN_KEEP_LIMIT: usize = 20;
const ORPHAN_RUN_GRACE: Duration = Duration::from_secs(3600);

pub(super) fn safe_text(input: &str) -> String {
    let mut out = redact::sanitize_and_redact(input);
    if out.contains('\u{2014}') {
        out = out.replace('\u{2014}', "-");
    }
    if out.contains(" \u{2013} ") {
        out = out.replace(" \u{2013} ", " - ");
    }
    out
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FleetEvent {
    pub schema: String,
    pub run_id: String,
    pub seq: u64,
    pub ts_ms: u64,
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", alias = "current_tool")]
    pub tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idx: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", alias = "text", alias = "line")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", alias = "status")]
    pub result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deferred: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reboot_needed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

impl FleetEvent {
    pub fn new(event_type: impl Into<String>) -> Self {
        Self {
            schema: FLEET_EVENTS_SCHEMA.to_owned(),
            event_type: event_type.into(),
            ts_ms: timeutil::unix_ms(),
            ..Self::default()
        }
    }

    pub(super) fn is_terminal(&self) -> bool {
        matches!(self.event_type.as_str(), "summary" | "run_aborted")
    }

    pub(super) fn is_valid_for(&self, run_id: &str) -> bool {
        self.schema == FLEET_EVENTS_SCHEMA
            && self.run_id == run_id
            && self.seq != 0
            && matches!(
                self.event_type.as_str(),
                "run_started" | "phase" | "tool_start" | "heartbeat" | "log" | "tool_done"
                    | "sudo_needed" | "reboot_needed" | "summary" | "run_aborted"
            )
    }

    pub(super) fn terminal_code(&self) -> i32 {
        self.exit_code.unwrap_or_else(|| {
            i32::from(self.event_type == "run_aborted" || self.failed.unwrap_or(0) != 0)
        })
    }

    fn text_fields(&mut self) -> [&mut Option<String>; 7] {
        [
            &mut self.phase, &mut self.tool, &mut self.level, &mut self.message,
            &mut self.result, &mut self.note, &mut self.reason,
        ]
    }

    fn encode_line(&self) -> Result<Vec<u8>> {
        let mut event = self.clone();
        for value in event.text_fields().into_iter().flatten() {
            *value = safe_text(value);
            value.truncate(redact::truncate_utf8_bytes(value, MAX_LINE).len());
        }
        let mut encoded = serde_json::to_vec(&event)?;
        // Truncate fields rather than the serialized bytes so attach always has valid JSON.
        while encoded.len() >= MAX_LINE {
            let value = event
                .text_fields()
                .into_iter()
                .flatten()
                .max_by_key(|value| value.len())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| AiupError::Other("fleet event headers exceed 8 KiB".to_owned()))?;
            let keep = value.len().saturating_sub(encoded.len() - MAX_LINE + 1);
            value.truncate(redact::truncate_utf8_bytes(value, keep).len());
            encoded = serde_json::to_vec(&event)?;
        }
        encoded.push(b'\n');
        Ok(encoded)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunMeta {
    pub run_id: String,
    pub pid: u32,
    pub started_ms: u64,
    pub finished_ms: Option<u64>,
    pub exit_code: Option<i32>,
}

pub fn validate_run_id(run_id: &str) -> Result<()> {
    let stem = run_id.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'0'..=b'9'));
    if run_id.is_empty()
        || run_id.len() > 64
        || run_id == "."
        || run_id.contains("..")
        || reserved
        || !run_id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        return Err(AiupError::Usage("invalid run ID".to_owned()));
    }
    Ok(())
}

fn run_paths(paths: &Paths, run_id: &str) -> Result<(PathBuf, PathBuf)> {
    validate_run_id(run_id)?;
    Ok((
        paths.runs_dir.join(format!("{run_id}.jsonl")),
        paths.runs_dir.join(format!("{run_id}.meta.json")),
    ))
}

fn run_lock_path(paths: &Paths, run_id: &str) -> Result<PathBuf> {
    validate_run_id(run_id)?;
    Ok(paths.runs_dir.join(format!("{run_id}.lock")))
}

fn coordinator_lock_path(paths: &Paths, run_id: &str) -> Result<PathBuf> {
    validate_run_id(run_id)?;
    Ok(paths.runs_dir.join(format!("fleet-{run_id}.lock")))
}

pub(super) struct RunLock {
    file: Option<File>,
    remove_on_drop: Option<PathBuf>,
}

impl Drop for RunLock {
    fn drop(&mut self) {
        // Close the OS handle before attempting removal so Windows allows unlinking.
        let _ = self.file.take();
        if let Some(path) = self.remove_on_drop.take() {
            let _ = fs::remove_file(path);
        }
    }
}

impl RunLock {
    fn acquire_new(path: &Path) -> Result<Self> {
        let file = open_exclusive_lock(path, true)?;
        Ok(Self { file: Some(file), remove_on_drop: None })
    }

    fn acquire_transient(path: &Path) -> Result<Self> {
        let file = open_exclusive_lock(path, false)?;
        Ok(Self { file: Some(file), remove_on_drop: Some(path.to_path_buf()) })
    }
}

fn open_exclusive_lock(path: &Path, create_new: bool) -> Result<File> {
    let mut options = private_options();
    options.write(true);
    if create_new {
        options.create_new(true);
    } else {
        options.create(true);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || link(&meta) {
        drop(file);
        if create_new {
            let _ = fs::remove_file(path);
        }
        return Err(AiupError::Other("refusing a non-regular fleet lock file".to_owned()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        for _ in 0..3 {
            // SAFETY: `file` owns a valid open file descriptor.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EOPNOTSUPP) | Some(libc::ENOSYS) | Some(libc::ENOLCK) => break,
                _ => {
                    drop(file);
                    if create_new {
                        let _ = fs::remove_file(path);
                    }
                    return Err(err.into());
                }
            }
        }
    }
    Ok(file)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockProbe {
    Held,
    Free,
    Unavailable,
}

fn probe_lock_file(path: &Path) -> LockProbe {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return LockProbe::Unavailable;
    };
    if !meta.is_file() || link(&meta) {
        return LockProbe::Unavailable;
    }
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let Ok(file) = private_options().read(true).open(path) else {
            return LockProbe::Unavailable;
        };
        let Ok(meta) = file.metadata() else {
            return LockProbe::Unavailable;
        };
        if !meta.is_file() || link(&meta) {
            return LockProbe::Unavailable;
        }
        for _ in 0..3 {
            // SAFETY: `file` owns a valid open file descriptor.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
            if rc == 0 {
                return LockProbe::Free;
            }
            match io::Error::last_os_error().kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => return LockProbe::Held,
                _ => return LockProbe::Unavailable,
            }
        }
        LockProbe::Unavailable
    }
    #[cfg(windows)]
    {
        const ERROR_SHARING_VIOLATION: i32 = 32;
        match private_options().read(true).open(path) {
            Ok(_file) => LockProbe::Free,
            Err(err) if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => LockProbe::Held,
            Err(_) => LockProbe::Unavailable,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        LockProbe::Unavailable
    }
}

pub(super) fn acquire_coordinator_lock(paths: &Paths, run_id: &str) -> Option<RunLock> {
    Paths::ensure_private_dir(&paths.runs_dir).ok()?;
    check_run_dir(&paths.runs_dir).ok()?;
    let path = coordinator_lock_path(paths, run_id).ok()?;
    RunLock::acquire_transient(&path).ok()
}

pub(super) fn coordinator_lock_held(paths: &Paths, run_id: &str) -> bool {
    let Ok(path) = coordinator_lock_path(paths, run_id) else {
        return false;
    };
    probe_lock_file(&path) == LockProbe::Held
}

pub(super) fn worker_alive(paths: &Paths, run_id: &str, meta: &RunMeta) -> bool {
    if let Ok(lock_path) = run_lock_path(paths, run_id) {
        match probe_lock_file(&lock_path) {
            LockProbe::Held => return true,
            LockProbe::Free => return false,
            LockProbe::Unavailable => {}
        }
    }
    platform::pid_alive_since(meta.pid, meta.started_ms, 15_000)
}

pub(super) fn is_link(metadata: &Metadata) -> bool {
    link(metadata)
}

fn link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn check_run_dir(dir: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if link(&meta) || !meta.is_dir() {
        return Err(AiupError::Other("fleet run directory is not a regular directory".to_owned()));
    }
    Ok(())
}

pub(super) fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(crate::paths::PRIVATE_FILE_MODE)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options
}

pub(super) fn open_regular(path: &Path) -> Result<File> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || link(&meta) {
        return Err(AiupError::Other("refusing a non-regular fleet state file".to_owned()));
    }
    let file = private_options().read(true).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || link(&meta) {
        return Err(AiupError::Other("refusing a non-regular fleet state file".to_owned()));
    }
    Ok(file)
}

fn read_meta(path: &Path, run_id: &str) -> Result<RunMeta> {
    let file = open_regular(path)?;
    let mut data = Vec::new();
    file.take(MAX_LINE as u64).read_to_end(&mut data)?;
    let meta: RunMeta = serde_json::from_slice(&data)?;
    if meta.run_id != run_id || meta.pid == 0 {
        return Err(AiupError::Other("invalid fleet run metadata".to_owned()));
    }
    Ok(meta)
}

fn write_stdout(line: &[u8]) -> io::Result<bool> {
    let mut out = io::stdout().lock();
    match out.write_all(line).and_then(|()| out.flush()) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(err) => Err(err),
    }
}

/// A single writer owns each run ID. Its stream survives a failed stdout write.
pub struct EventSink {
    file: File,
    _lock: Option<RunLock>,
    meta_path: PathBuf,
    meta: RunMeta,
    seq: u64,
    spool_bytes: usize,
    log_capped: bool,
    partial_write_dirty: bool,
    breakaway_warning_pending: bool,
    stdout: bool,
    terminal_written: bool,
}

impl EventSink {
    pub fn new(paths: &Paths, run_id: &str) -> Result<Self> {
        let (stream_path, meta_path) = run_paths(paths, run_id)?;
        let lock_path = run_lock_path(paths, run_id)?;
        Paths::ensure_private_dir(&paths.runs_dir)?;
        check_run_dir(&paths.runs_dir)?;
        let lock = RunLock::acquire_new(&lock_path)?;
        let meta = RunMeta {
            run_id: run_id.to_owned(),
            pid: std::process::id(),
            started_ms: timeutil::unix_ms(),
            finished_ms: None,
            exit_code: None,
        };
        let file = match private_options().append(true).create_new(true).open(&stream_path) {
            Ok(file) => file,
            Err(err) => {
                drop(lock);
                let _ = fs::remove_file(&lock_path);
                return Err(err.into());
            }
        };
        if let Err(err) = create_meta(&meta_path, &meta) {
            drop(file);
            drop(lock);
            let _ = fs::remove_file(&stream_path);
            let _ = fs::remove_file(&lock_path);
            return Err(err);
        }
        let sink = Self {
            file,
            _lock: Some(lock),
            meta_path,
            meta,
            seq: 0,
            spool_bytes: 0,
            log_capped: false,
            partial_write_dirty: false,
            breakaway_warning_pending: is_detached_worker()
                && std::env::var_os(DETACHED_NO_BREAKAWAY).is_some_and(|value| value == "1"),
            stdout: !is_detached_worker(),
            terminal_written: false,
        };
        let _ = prune_old_runs(paths, DEFAULT_RUN_KEEP_LIMIT);
        Ok(sink)
    }

    pub fn run_id(&self) -> &str {
        &self.meta.run_id
    }

    pub fn set_stdout(&mut self, enabled: bool) {
        self.stdout = enabled && !is_detached_worker();
    }

    pub fn emit(&mut self, mut event: FleetEvent) -> Result<()> {
        if self.terminal_written {
            return Err(AiupError::Other("fleet run already has a terminal event".to_owned()));
        }
        if self.breakaway_warning_pending && event.is_terminal() {
            self.breakaway_warning_pending = false;
            self.emit_breakaway_warning();
        }
        event.schema = FLEET_EVENTS_SCHEMA.to_owned();
        event.run_id.clone_from(&self.meta.run_id);
        event.seq = self.seq + 1;
        event.ts_ms = timeutil::unix_ms();
        if !event.is_valid_for(&self.meta.run_id) {
            return Err(AiupError::Other("invalid fleet event type".to_owned()));
        }
        let line = if event.event_type == "log" {
            if self.log_capped {
                return Ok(());
            }
            let encoded = event.encode_line()?;
            if self.spool_bytes.saturating_add(encoded.len()) > MAX_SPOOL_BYTES - SPOOL_LOG_RESERVE {
                self.log_capped = true;
                event.tool = None;
                event.level = Some("warning".to_owned());
                event.message = Some(SPOOL_LOG_FULL.to_owned());
                event.encode_line()?
            } else {
                encoded
            }
        } else if event.event_type == "heartbeat"
            && self.spool_bytes >= MAX_SPOOL_BYTES - SPOOL_TERMINAL_RESERVE
        {
            return Ok(());
        } else {
            event.encode_line()?
        };

        if self.partial_write_dirty {
            self.file.write_all(b"\n")?;
            self.spool_bytes = self.spool_bytes.saturating_add(1);
            self.partial_write_dirty = false;
        }
        if let Err(err) = self.file.write_all(&line) {
            self.partial_write_dirty = true;
            return Err(err.into());
        }
        self.spool_bytes = self.spool_bytes.saturating_add(line.len());
        self.seq = event.seq;
        if event.is_terminal() {
            // Persist and sync the terminal stream line before marking meta.json finished.
            self.file.sync_all()?;
            self.terminal_written = true;
            self.finish_meta(event.terminal_code())?;
        }
        if self.stdout {
            // The spool is authoritative, including when SSH closes the parent's pipe.
            self.stdout = write_stdout(&line).unwrap_or(false);
        }
        if self.breakaway_warning_pending && !event.is_terminal() {
            self.breakaway_warning_pending = false;
            self.emit_breakaway_warning();
        }
        Ok(())
    }

    fn emit_breakaway_warning(&mut self) {
        let mut warning = FleetEvent::new("log");
        warning.level = Some("warning".to_owned());
        warning.message = Some(BREAKAWAY_WARNING.to_owned());
        let _ = self.emit(warning);
    }

    /// Record the final exit status and ensure there is a terminal wire event.
    pub fn finish(&mut self, exit_code: i32) -> Result<()> {
        if !self.terminal_written {
            let mut event = FleetEvent::new("summary");
            event.exit_code = Some(exit_code);
            self.emit(event)?;
        } else if self.meta.exit_code != Some(exit_code) {
            self.finish_meta(exit_code)?;
        }
        Ok(())
    }

    fn finish_meta(&mut self, exit_code: i32) -> Result<()> {
        self.meta.finished_ms = Some(timeutil::unix_ms());
        self.meta.exit_code = Some(exit_code);
        Paths::write_private_atomic(&self.meta_path, &serde_json::to_vec(&self.meta)?)
    }
}

fn create_meta(path: &Path, meta: &RunMeta) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "fleet run metadata already exists",
            )
            .into());
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let data = serde_json::to_vec(meta)?;
    Paths::write_private_atomic(path, &data)
}

#[derive(Default)]
struct Replay {
    pending: Vec<u8>,
    overlong: bool,
    seen_seq: u64,
    terminal: Option<i32>,
}

impl Replay {
    fn read_available_raw(
        &mut self, reader: &mut BufReader<File>, run_id: &str,
        mut on_event: impl FnMut(FleetEvent, &[u8]) -> Result<bool>,
    ) -> Result<bool> {
        if self.terminal.is_some() {
            return Ok(true);
        }
        loop {
            let bytes = reader.fill_buf()?;
            if bytes.is_empty() {
                return Ok(true);
            }
            let newline = bytes.iter().position(|&byte| byte == b'\n');
            let consumed = newline.map_or(bytes.len(), |index| index + 1);
            if !self.overlong && self.pending.len() + consumed < MAX_LINE + 1 {
                self.pending.extend_from_slice(&bytes[..consumed]);
            } else {
                self.overlong = true;
            }
            reader.consume(consumed);
            if newline.is_none() {
                continue;
            }
            let mut keep_reading = true;
            if !self.overlong {
                if let Ok(event) = serde_json::from_slice::<FleetEvent>(&self.pending) {
                    if event.is_valid_for(run_id) && event.seq > self.seen_seq {
                        self.seen_seq = event.seq;
                        if event.is_terminal() {
                            self.terminal = Some(event.terminal_code());
                        }
                        keep_reading = on_event(event, &self.pending)?;
                    }
                }
            }
            self.pending.clear();
            self.overlong = false;
            if !keep_reading {
                return Ok(false);
            }
            if self.terminal.is_some() {
                return Ok(true);
            }
        }
    }

    fn read_available(
        &mut self, reader: &mut BufReader<File>, run_id: &str,
        mut on_event: impl FnMut(FleetEvent) -> Result<bool>,
    ) -> Result<bool> {
        self.read_available_raw(reader, run_id, |event, _| on_event(event))
    }
}

fn is_transient_meta_err(err: &AiupError) -> bool {
    match err {
        AiupError::Io(io_err) => {
            if matches!(
                io_err.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::PermissionDenied
                    | io::ErrorKind::Interrupted
            ) {
                return true;
            }
            #[cfg(windows)]
            {
                const ERROR_SHARING_VIOLATION: i32 = 32;
                const ERROR_LOCK_VIOLATION: i32 = 33;
                if matches!(
                    io_err.raw_os_error(),
                    Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
                ) {
                    return true;
                }
            }
            false
        }
        AiupError::Json(json_err) => json_err.is_eof(),
        _ => false,
    }
}

async fn read_meta_retry(path: &Path, run_id: &str) -> Result<RunMeta> {
    for attempt in 0..6 {
        match read_meta(path, run_id) {
            Ok(meta) => return Ok(meta),
            Err(err) if attempt < 5 && is_transient_meta_err(&err) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(err) => return Err(err),
        }
    }
    read_meta(path, run_id)
}

pub async fn attach_run(paths: &Paths, run_id: &str, from_seq: u64, wait: bool) -> Result<i32> {
    let mut stream = RunStream::open(paths, run_id)?;
    let (_, meta_path) = run_paths(paths, run_id)?;
    let mut last_meta = read_meta_retry(&meta_path, run_id).await?;
    let mut last_stdout = tokio::time::Instant::now();
    let mut last_meta_check: Option<tokio::time::Instant> = None;
    let mut meta_err_streak = 0u8;
    loop {
        if !stream.read_available_raw(|event, raw| {
            if event.seq > from_seq {
                last_stdout = tokio::time::Instant::now();
                Ok(write_stdout(raw)?)
            } else {
                Ok(true)
            }
        })? {
            return Ok(0);
        }
        if let Some(exit_code) = stream.replay.terminal {
            let final_meta = read_meta(&meta_path, run_id).unwrap_or_else(|_| last_meta.clone());
            let alive = worker_alive(paths, run_id, &final_meta);
            if final_meta.exit_code.is_some() || !wait || !alive {
                return Ok(final_meta.exit_code.unwrap_or(exit_code));
            }
        }
        let should_check_meta = !wait
            || last_meta_check.is_none_or(|checked| checked.elapsed() >= ATTACH_META_POLL);
        if should_check_meta {
            last_meta_check = Some(tokio::time::Instant::now());
            match read_meta(&meta_path, run_id) {
                Ok(meta) => {
                    last_meta = meta;
                    meta_err_streak = 0;
                }
                Err(err) if is_transient_meta_err(&err) && meta_err_streak < 10 => {
                    meta_err_streak += 1;
                }
                Err(err) => return Err(err),
            }
            let alive = worker_alive(paths, run_id, &last_meta);
            if !alive {
                // Drain once more after observing !alive so a just-written terminal line is not missed.
                if !stream.read_available_raw(|event, raw| {
                    if event.seq > from_seq {
                        last_stdout = tokio::time::Instant::now();
                        Ok(write_stdout(raw)?)
                    } else {
                        Ok(true)
                    }
                })? {
                    return Ok(0);
                }
                if let Some(exit_code) = stream.replay.terminal {
                    let final_meta = read_meta(&meta_path, run_id).unwrap_or_else(|_| last_meta.clone());
                    return Ok(final_meta.exit_code.unwrap_or(exit_code));
                }
                let mut aborted = FleetEvent::new("run_aborted");
                aborted.run_id = run_id.to_owned();
                aborted.seq = stream.replay.seen_seq.max(from_seq).saturating_add(1);
                aborted.message = Some("run ended without a summary".to_owned());
                aborted.exit_code = Some(1);
                let _ = write_stdout(&aborted.encode_line()?)?;
                return Ok(1);
            }
        }
        if !wait {
            return Ok(0);
        }
        if last_stdout.elapsed() >= ATTACH_KEEPALIVE && stream.replay.seen_seq > 0 {
            let mut keepalive = FleetEvent::new("heartbeat");
            keepalive.run_id = run_id.to_owned();
            // Reuse seen_seq so the coordinator never skips the worker's next real event
            // while still detecting BrokenPipe on closed SSH channels.
            keepalive.seq = stream.replay.seen_seq;
            keepalive.elapsed_secs =
                Some(timeutil::unix_ms().saturating_sub(last_meta.started_ms) / 1000);
            if !write_stdout(&keepalive.encode_line()?)? {
                return Ok(0);
            }
            last_stdout = tokio::time::Instant::now();
        }
        tokio::time::sleep(ATTACH_POLL).await;
    }
}

pub(super) struct RunStream {
    reader: BufReader<File>,
    replay: Replay,
    run_id: String,
}

impl RunStream {
    pub(super) fn open(paths: &Paths, run_id: &str) -> Result<Self> {
        let (stream, _) = run_paths(paths, run_id)?;
        check_run_dir(&paths.runs_dir)?;
        Ok(Self {
            reader: BufReader::new(open_regular(&stream)?),
            replay: Replay::default(),
            run_id: run_id.to_owned(),
        })
    }

    fn read_available_raw(
        &mut self, on_event: impl FnMut(FleetEvent, &[u8]) -> Result<bool>,
    ) -> Result<bool> {
        self.replay.read_available_raw(&mut self.reader, &self.run_id, on_event)
    }

    pub(super) fn read_available(
        &mut self, on_event: impl FnMut(FleetEvent) -> Result<bool>,
    ) -> Result<bool> {
        self.replay.read_available(&mut self.reader, &self.run_id, on_event)
    }
}

pub(super) fn saved_run(paths: &Paths, run_id: &str) -> Result<RunMeta> {
    let (_, meta_path) = run_paths(paths, run_id)?;
    check_run_dir(&paths.runs_dir)?;
    read_meta(&meta_path, run_id)
}

pub fn is_detached_worker() -> bool {
    std::env::var_os(DETACHED_WORKER).is_some_and(|value| value == "1")
}

async fn kill_startup_child(child: &mut tokio::process::Child, pid: u32) {
    #[cfg(unix)]
    if let Ok(raw_pid) = libc::pid_t::try_from(pid) {
        if raw_pid > 1 && pid != std::process::id() {
            // SAFETY: The detached worker created its own session/process group via `setsid()`.
            let _ = unsafe { libc::killpg(raw_pid, libc::SIGKILL) };
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}

pub(super) fn restore_original_path(command: &mut tokio::process::Command) {
    match platform::original_path() {
        Some(path) => {
            command.env("PATH", path);
        }
        None => {
            command.env_remove("PATH");
        }
    }
}

/// Start a second invocation to write the spool while this invocation follows it.
/// The caller should only use this from the CLI's initial event-stream invocation.
pub async fn run_detached(paths: &Paths, run_id: &str, args: &[OsString]) -> Result<i32> {
    let (stream_path, meta_path) = run_paths(paths, run_id)?;
    let lock_path = run_lock_path(paths, run_id)?;
    Paths::ensure_private_dir(&paths.runs_dir)?;
    check_run_dir(&paths.runs_dir)?;
    for path in [&stream_path, &meta_path, &lock_path] {
        match fs::symlink_metadata(path) {
            Ok(_) => return Err(AiupError::Usage("fleet run ID already exists".to_owned())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command.args(args)
        .env(DETACHED_WORKER, "1")
        .env_remove(DETACHED_NO_BREAKAWAY)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(false);
    restore_original_path(&mut command);
    #[cfg(unix)]
    // SAFETY: setsid is async-signal-safe and runs before the worker's exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    #[cfg(windows)]
    let mut child = {
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        const ERROR_ACCESS_DENIED: i32 = 5;
        let detached_flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        command.creation_flags(detached_flags | CREATE_BREAKAWAY_FROM_JOB);
        match command.spawn() {
            Err(err)
                if err.kind() == io::ErrorKind::PermissionDenied
                    || err.raw_os_error() == Some(ERROR_ACCESS_DENIED) =>
            {
                command
                    .env(DETACHED_NO_BREAKAWAY, "1")
                    .creation_flags(detached_flags)
                    .spawn()
            }
            result => result,
        }?
    };
    #[cfg(not(windows))]
    let mut child = command.spawn()?;
    let pid = child.id().ok_or_else(|| AiupError::Other("detached worker did not start".to_owned()))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        match read_meta(&meta_path, run_id) {
            Ok(meta) if meta.pid == pid => {
                // Reap a worker that exits without a summary, so its PID cannot
                // appear alive as a zombie while the foreground process follows.
                drop(tokio::spawn(async move { let _ = child.wait().await; }));
                return attach_run(paths, run_id, 0, true).await;
            }
            Ok(_) => {
                kill_startup_child(&mut child, pid).await;
                return Err(AiupError::Usage("fleet run ID already exists".to_owned()));
            }
            Err(err) if is_transient_meta_err(&err) => {}
            Err(err) => {
                kill_startup_child(&mut child, pid).await;
                return Err(err);
            }
        }
        if let Some(status) = child.try_wait()? {
            if let Ok(meta) = read_meta(&meta_path, run_id) {
                if meta.pid == pid {
                    return attach_run(paths, run_id, 0, true).await;
                }
                return Err(AiupError::Usage("fleet run ID already exists".to_owned()));
            }
            let detail = match status.code() {
                Some(code) => format!("detached worker exited with code {code} before opening its run"),
                None => "detached worker terminated by signal before opening its run".to_owned(),
            };
            return Err(AiupError::Other(detail));
        }
        if tokio::time::Instant::now() >= deadline {
            kill_startup_child(&mut child, pid).await;
            return Err(AiupError::Timeout("detached worker has not opened its run".to_owned()));
        }
        tokio::time::sleep(ATTACH_POLL).await;
    }
}

fn path_is_aged_orphan(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || link(&meta) {
        return false;
    }
    meta.modified()
        .ok()
        .and_then(|mtime| mtime.elapsed().ok())
        .is_some_and(|age| age >= ORPHAN_RUN_GRACE)
}

fn newest_regular_mtime(paths: &[&Path]) -> Option<SystemTime> {
    paths
        .iter()
        .filter_map(|path| {
            let meta = fs::symlink_metadata(path).ok()?;
            if !meta.is_file() || link(&meta) {
                return None;
            }
            meta.modified().ok()
        })
        .max()
}

pub fn prune_old_runs(paths: &Paths, keep_limit: usize) -> Result<()> {
    match check_run_dir(&paths.runs_dir) {
        Err(AiupError::Io(err)) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    }
    let mut candidate_ids = HashSet::new();
    for entry in fs::read_dir(&paths.runs_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let path = entry.path();
        if name_str.starts_with('.') && name_str.ends_with(".next") {
            if path_is_aged_orphan(&path) {
                remove_if_present(&path)?;
            }
            continue;
        }
        if let Some(rest) = name_str.strip_prefix("fleet-").and_then(|s| s.strip_suffix(".lock")) {
            if validate_run_id(rest).is_ok()
                && probe_lock_file(&path) != LockProbe::Held
                && path_is_aged_orphan(&path)
            {
                remove_if_present(&path)?;
            }
            continue;
        }
        let run_id = name_str
            .strip_suffix(".jsonl")
            .or_else(|| name_str.strip_suffix(".meta.json"))
            .or_else(|| name_str.strip_suffix(".lock"));
        if let Some(run_id) = run_id {
            if validate_run_id(run_id).is_ok() {
                candidate_ids.insert(run_id.to_owned());
            }
        }
    }

    let mut runs = Vec::new();
    for run_id in candidate_ids {
        let Ok((stream, metadata)) = run_paths(paths, &run_id) else {
            continue;
        };
        let Ok(lock) = run_lock_path(paths, &run_id) else {
            continue;
        };
        if probe_lock_file(&lock) == LockProbe::Held {
            continue;
        }
        if let Ok(meta) = read_meta(&metadata, &run_id) {
            runs.push((meta.started_ms, run_id, stream, metadata, lock, meta));
            continue;
        }
        // Orphaned or corrupt run files without valid metadata are removed only after the grace period.
        let aged = newest_regular_mtime(&[&stream, &metadata, &lock])
            .and_then(|mtime| mtime.elapsed().ok())
            .is_some_and(|age| age >= ORPHAN_RUN_GRACE);
        if aged {
            remove_if_present(&stream)?;
            remove_if_present(&metadata)?;
            remove_if_present(&lock)?;
        }
    }

    runs.sort_unstable_by(|a, b| (&b.0, &b.1).cmp(&(&a.0, &a.1)));
    for (_, run_id, stream, metadata, lock, meta) in runs.into_iter().skip(keep_limit) {
        if worker_alive(paths, &run_id, &meta) {
            continue;
        }
        remove_if_present(&stream)?;
        remove_if_present(&metadata)?;
        remove_if_present(&lock)?;
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() || link(&meta) => return Ok(()),
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}
