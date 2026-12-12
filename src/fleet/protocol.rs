//! Fleet event framing and the on-disk spool used by attach.

use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{AiupError, Result};
use crate::paths::Paths;
use crate::{platform, redact, timeutil};

pub const FLEET_EVENTS_SCHEMA: &str = "aiup-events-v2";
pub(super) const MAX_LINE: usize = 8 * 1024;
const ATTACH_POLL: Duration = Duration::from_millis(150);
const DETACHED_WORKER: &str = "AIUP_FLEET_DETACHED_WORKER";

pub(super) fn safe_text(input: &str) -> String {
    redact::sanitize_and_redact(input)
        .replace('\u{2014}', "-")
        .replace(" \u{2013} ", " - ")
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
    let meta: RunMeta = serde_json::from_reader(file.take(MAX_LINE as u64))?;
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
    meta_path: PathBuf,
    meta: RunMeta,
    seq: u64,
    stdout: bool,
    terminal_written: bool,
}

impl EventSink {
    pub fn new(paths: &Paths, run_id: &str) -> Result<Self> {
        let (stream_path, meta_path) = run_paths(paths, run_id)?;
        Paths::ensure_private_dir(&paths.runs_dir)?;
        check_run_dir(&paths.runs_dir)?;
        let meta = RunMeta {
            run_id: run_id.to_owned(),
            pid: std::process::id(),
            started_ms: timeutil::unix_ms(),
            finished_ms: None,
            exit_code: None,
        };
        let file = private_options().append(true).create_new(true).open(&stream_path)?;
        if let Err(err) = create_meta(&meta_path, &meta) {
            drop(file);
            let _ = fs::remove_file(stream_path);
            return Err(err);
        }
        Ok(Self {
            file,
            meta_path,
            meta,
            seq: 0,
            stdout: !is_detached_worker(),
            terminal_written: false,
        })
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
        event.schema = FLEET_EVENTS_SCHEMA.to_owned();
        event.run_id.clone_from(&self.meta.run_id);
        event.seq = self.seq + 1;
        event.ts_ms = timeutil::unix_ms();
        if !event.is_valid_for(&self.meta.run_id) {
            return Err(AiupError::Other("invalid fleet event type".to_owned()));
        }
        let line = event.encode_line()?;
        if event.is_terminal() {
            self.finish_meta(event.terminal_code())?;
        }
        self.file.write_all(&line)?;
        self.seq = event.seq;
        if event.is_terminal() {
            self.terminal_written = true;
            self.file.sync_all()?;
        }
        if self.stdout {
            // The spool is authoritative, including when SSH closes the parent's pipe.
            self.stdout = write_stdout(&line).unwrap_or(false);
        }
        Ok(())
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
    let data = serde_json::to_vec(meta)?;
    let mut file = private_options().write(true).create_new(true).open(path)?;
    if let Err(err) = file.write_all(&data).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(err.into());
    }
    Ok(())
}

#[derive(Default)]
struct Replay {
    pending: Vec<u8>,
    overlong: bool,
    seen_seq: u64,
    terminal: Option<i32>,
}

impl Replay {
    fn read_available(
        &mut self, reader: &mut BufReader<File>, run_id: &str,
        mut on_event: impl FnMut(FleetEvent) -> Result<bool>,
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
            if !self.overlong {
                if let Ok(event) = serde_json::from_slice::<FleetEvent>(&self.pending) {
                    if event.is_valid_for(run_id) && event.seq > self.seen_seq {
                        self.seen_seq = event.seq;
                        if event.is_terminal() {
                            self.terminal = Some(event.terminal_code());
                        }
                        if !on_event(event)? {
                            return Ok(false);
                        }
                    }
                }
            }
            self.pending.clear();
            self.overlong = false;
            if self.terminal.is_some() {
                return Ok(true);
            }
        }
    }
}

pub async fn attach_run(paths: &Paths, run_id: &str, from_seq: u64, wait: bool) -> Result<i32> {
    let mut stream = RunStream::open(paths, run_id)?;
    let (_, meta_path) = run_paths(paths, run_id)?;
    loop {
        let meta = read_meta(&meta_path, run_id)?;
        let alive = platform::pid_alive(meta.pid);
        if !stream.read_available(|event| {
            if event.seq > from_seq {
                Ok(write_stdout(&event.encode_line()?)?)
            } else {
                Ok(true)
            }
        })? {
            return Ok(0);
        }
        if let Some(exit_code) = stream.replay.terminal {
            let final_meta = read_meta(&meta_path, run_id)?;
            if final_meta.exit_code.is_some() || !wait || !alive {
                return Ok(final_meta.exit_code.unwrap_or(exit_code));
            }
        }
        if !wait {
            return Ok(0);
        }
        if !alive {
            let mut aborted = FleetEvent::new("run_aborted");
            aborted.run_id = run_id.to_owned();
            aborted.seq = stream.replay.seen_seq.max(from_seq).saturating_add(1);
            aborted.message = Some("run ended without a summary".to_owned());
            aborted.exit_code = Some(1);
            let _ = write_stdout(&aborted.encode_line()?)?;
            return Ok(1);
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

/// Start a second invocation to write the spool while this invocation follows it.
/// The caller should only use this from the CLI's initial event-stream invocation.
pub async fn run_detached(paths: &Paths, run_id: &str, args: &[OsString]) -> Result<i32> {
    let (stream_path, meta_path) = run_paths(paths, run_id)?;
    Paths::ensure_private_dir(&paths.runs_dir)?;
    check_run_dir(&paths.runs_dir)?;
    for path in [&stream_path, &meta_path] {
        match fs::symlink_metadata(path) {
            Ok(_) => return Err(AiupError::Usage("fleet run ID already exists".to_owned())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command.args(args)
        .env(DETACHED_WORKER, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(false);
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
        let detached_flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        command.creation_flags(detached_flags | CREATE_BREAKAWAY_FROM_JOB);
        match command.spawn() {
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                command.creation_flags(detached_flags).spawn()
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
            Ok(_) => return Err(AiupError::Usage("fleet run ID already exists".to_owned())),
            Err(AiupError::Io(err)) if err.kind() == io::ErrorKind::NotFound => {}
            Err(AiupError::Json(err)) if err.is_eof() => {}
            Err(err) => return Err(err),
        }
        if child.try_wait()?.is_some() {
            if let Ok(meta) = read_meta(&meta_path, run_id) {
                if meta.pid == pid {
                    return attach_run(paths, run_id, 0, true).await;
                }
                return Err(AiupError::Usage("fleet run ID already exists".to_owned()));
            }
            return Err(AiupError::Other("detached worker exited before opening its run".to_owned()));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(AiupError::Timeout("detached worker has not opened its run".to_owned()));
        }
        tokio::time::sleep(ATTACH_POLL).await;
    }
}

pub fn prune_old_runs(paths: &Paths, keep_limit: usize) -> Result<()> {
    match check_run_dir(&paths.runs_dir) {
        Err(AiupError::Io(err)) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    }
    let mut runs = Vec::new();
    for entry in fs::read_dir(&paths.runs_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(run_id) = name.to_str().and_then(|name| name.strip_suffix(".jsonl")) else {
            continue;
        };
        let Ok((stream, metadata)) = run_paths(paths, run_id) else {
            continue;
        };
        let stream_meta = match fs::symlink_metadata(&stream) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        if !stream_meta.is_file() || link(&stream_meta) {
            continue;
        }
        // Unreadable metadata can belong to a worker still opening its spool.
        let Ok(meta) = read_meta(&metadata, run_id) else {
            continue;
        };
        runs.push((meta.started_ms, stream, metadata, meta));
    }
    runs.sort_unstable_by(|a, b| (&b.0, &b.1).cmp(&(&a.0, &a.1)));
    for (_, stream, metadata, meta) in runs.into_iter().skip(keep_limit) {
        if platform::pid_alive(meta.pid) {
            continue;
        }
        remove_if_present(&stream)?;
        remove_if_present(&metadata)?;
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}
