//! Private run logs, retention, and retry or resume selection.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use crate::error::{EXIT_INTERRUPTED, Result};
use crate::model::ToolResult;
use crate::paths::Paths;
use crate::redact::sanitize_and_redact;
use crate::timeutil::{parse_run_id_epoch, random_hex, run_stamp_utc};

use super::{EngineContext, RunReport};
use super::report::tally;

const DISPLAY_BYTES: u64 = 4 * 1024 * 1024;
const META_BYTES: u64 = 8 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 256 * 1024;
const LOG_BUFFER_BYTES: usize = 32 * 1024;
const LEGACY_LOG_GRACE: Duration = Duration::from_secs(3600);

pub(crate) struct RunLog {
    pub path: PathBuf,
    file: BufWriter<File>,
    active: PathBuf,
}

impl RunLog {
    pub fn open(paths: &Paths) -> Result<Self> {
        Paths::ensure_private_dir(&paths.logs_dir)?;
        let stamp = run_stamp_utc();
        let path = paths.logs_dir.join(format!("update-{stamp}.{}.log", random_hex(6)));
        let active = path.with_extension("log.active");
        {
            let mut marker = private_new_file(&active)?;
            if let Err(err) = writeln!(marker, "{}", std::process::id()) {
                drop(marker);
                let _ = fs::remove_file(&active);
                return Err(err.into());
            }
        }
        let file = match private_new_file(&path) {
            Ok(file) => BufWriter::with_capacity(LOG_BUFFER_BYTES, file),
            Err(err) => {
                let _ = fs::remove_file(&active);
                return Err(err);
            }
        };
        Ok(Self { path, file, active })
    }

    pub fn line(&mut self, tool: &str, line: &str) -> Result<()> {
        writeln!(self.file, "[{tool}] {line}")?;
        Ok(())
    }

    pub fn finish(&mut self, ctx: &EngineContext, report: &RunReport) -> Result<()> {
        self.file.flush()?;
        self.file.get_ref().sync_all()?;
        Paths::write_private_atomic(&self.path.with_extension("log.json"), &serde_json::to_vec_pretty(report)?)?;
        remove_if_present(&self.active)?;
        prune(&ctx.paths, ctx.config.log_limit.clamp(1, 100))
    }
}

impl Drop for RunLog {
    fn drop(&mut self) {
        let _ = self.file.flush();
        let _ = remove_if_present(&self.active);
    }
}

pub(crate) fn private_new_file(path: &Path) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(crate::paths::PRIVATE_FILE_MODE);
    }
    Ok(opts.open(path)?)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SavedRow {
    #[serde(flatten)]
    result: ToolResult,
    start: u64,
    end: u64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SavedReport {
    duration: u64,
    interrupted: bool,
    exit_code: i32,
    mode: String,
    status: String,
    freed_bytes: u64,
    tools: Vec<SavedRow>,
}

struct LogEntry {
    log: PathBuf,
    modified: SystemTime,
}

fn is_regular_file_within(path: &Path, max_bytes: u64) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() <= max_bytes)
}

fn read_saved(path: &Path) -> Option<SavedReport> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > META_BYTES {
        return None;
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let initial_cap = usize::try_from(meta.len().min(META_BYTES)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(initial_cap);
    file.take(META_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > META_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn load_report(log: &Path) -> Option<SavedReport> {
    read_saved(&log.with_extension("log.json")).or_else(|| read_saved(&log.with_extension("json")))
}

fn has_saved_report(log: &Path) -> bool {
    is_regular_file_within(&log.with_extension("log.json"), META_BYTES)
        || is_regular_file_within(&log.with_extension("json"), META_BYTES)
}

fn log_entries(paths: &Paths) -> Result<Vec<LogEntry>> {
    let dir = match fs::read_dir(&paths.logs_dir) {
        Ok(dir) => dir,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut rows = Vec::new();
    for entry in dir {
        let entry = entry?;
        let name = entry.file_name();
        let Some(stamp) = name.to_str().and_then(|name| name.strip_suffix(".log")) else { continue };
        if !stamp.starts_with("update-") || parse_run_id_epoch(stamp).is_none() || !entry.file_type()?.is_file() {
            continue;
        }
        let log = entry.path();
        let modified = entry.metadata().and_then(|meta| meta.modified()).unwrap_or(UNIX_EPOCH);
        rows.push(LogEntry { log, modified });
    }
    rows.sort_unstable_by(|a, b| (b.modified, &b.log).cmp(&(a.modified, &a.log)));
    Ok(rows)
}

fn prune(paths: &Paths, limit: usize) -> Result<()> {
    for entry in log_entries(paths)?.into_iter().filter(|entry| {
        !active_log(&entry.log) && (has_saved_report(&entry.log)
            || entry.modified.elapsed().is_ok_and(|age| age >= LEGACY_LOG_GRACE))
    }).skip(limit) {
        for path in [
            entry.log.with_extension("log.json"), entry.log.with_extension("json"),
            entry.log.with_extension("log.active"), entry.log,
        ] {
            remove_if_present(&path)?;
        }
    }
    Ok(())
}

fn active_log(log: &Path) -> bool {
    let marker = log.with_extension("log.active");
    match fs::symlink_metadata(&marker) {
        Ok(meta) if meta.is_file() && meta.len() <= 64 => {
            let pid = File::open(&marker).ok().and_then(|file| {
                let mut text = String::new();
                file.take(64).read_to_string(&mut text).ok()?;
                text.trim().parse::<u32>().ok().filter(|pid| *pid > 0)
            });
            match pid {
                Some(pid) => crate::platform::pid_alive(pid),
                None => meta.modified().is_ok_and(|at| at.elapsed().unwrap_or_default() < LEGACY_LOG_GRACE),
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        _ => true,
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn log_name(log: &Path) -> String {
    log.file_name().map(|file| file.to_string_lossy().into_owned()).unwrap_or_default()
}

fn tool_matches(saved: &str, filter: &str) -> bool {
    saved == filter || super::prefs::policy_ids_match(saved, filter)
}

pub fn list_history(paths: &Paths, tool_filter: Option<&str>) -> Result<String> {
    render_history(paths, tool_filter, false)
}

pub(crate) fn render_history(paths: &Paths, tool_filter: Option<&str>, latest: bool) -> Result<String> {
    let mut text = String::new();
    for entry in log_entries(paths)? {
        if latest && !text.is_empty() { break; }
        let Some(report) = load_report(&entry.log) else {
            if tool_filter.is_none() { let _ = writeln!(text, "{}  Legacy log", log_name(&entry.log)); }
            continue;
        };
        let rows: Vec<_> = report.tools.iter().filter(|row| {
            tool_filter.is_none_or(|tool| tool_matches(&row.result.tool, tool))
        }).collect();
        if tool_filter.is_some() && rows.is_empty() { continue; }
        let counts = tally(rows.iter().map(|row| row.result.result.as_str()));
        let counts = counts.into_iter().map(|(result, count)| format!("{count} {result}"))
            .collect::<Vec<_>>().join(", ");
        let status = if active_log(&entry.log) {
            "running"
        } else if report.interrupted || report.exit_code == EXIT_INTERRUPTED
            || matches!(report.status.as_str(), "running" | "interrupted" | "aborted" | "pending")
            || report.tools.iter().any(|row| row.result.result == "pending")
        {
            "interrupted"
        } else if report.exit_code != 0 || matches!(report.status.as_str(), "failed" | "cancelled") {
            "failed"
        } else {
            "complete"
        };
        let _ = writeln!(text, "{}  {status}  {}s  {}", log_name(&entry.log), report.duration, sanitize_and_redact(&counts));
        if tool_filter.is_some() {
            for row in rows {
                let row = &row.result;
                let _ = writeln!(text, "  {}  {}  {} -> {}  {}s  {}",
                    sanitize_and_redact(&row.tool), sanitize_and_redact(&row.result),
                    sanitize_and_redact(&row.before), sanitize_and_redact(&row.after),
                    row.duration, sanitize_and_redact(&row.note));
            }
        }
    }
    if text.is_empty() { text.push_str("No matching saved runs.\n"); }
    Ok(text)
}

fn trim_incomplete_utf8_tail(bytes: &mut Vec<u8>) {
    let check_from = bytes.len().saturating_sub(4);
    let tail = &bytes[check_from..];
    for offset in 0..tail.len() {
        match std::str::from_utf8(&tail[offset..]) {
            Ok(_) => return,
            Err(err) if err.error_len().is_none() => {
                bytes.truncate(check_from + offset + err.valid_up_to());
                return;
            }
            Err(_) => {}
        }
    }
}

fn read_bounded_line(reader: &mut BufReader<File>, buf: &mut Vec<u8>) -> io::Result<bool> {
    buf.clear();
    let mut total = 0usize;
    loop {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            return Ok(total > 0);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            let room = MAX_LINE_BYTES.saturating_sub(buf.len());
            if room > 0 {
                buf.extend_from_slice(&available[..take.min(room)]);
            }
            reader.consume(take);
            return Ok(true);
        }
        let len = available.len();
        let room = MAX_LINE_BYTES.saturating_sub(buf.len());
        if room > 0 {
            buf.extend_from_slice(&available[..len.min(room)]);
        }
        total = total.saturating_add(len);
        reader.consume(len);
    }
}

fn append_truncation_notice(text: &mut String) {
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str("... log output truncated at 4 MiB.\n");
}

pub fn read_logs(paths: &Paths, tool_filter: Option<&str>) -> Result<String> {
    for entry in log_entries(paths)? {
        if let Some(tool) = tool_filter {
            let Some(report) = load_report(&entry.log) else { continue };
            let Some(row) = report.tools.iter().find(|row| row.result.tool == tool)
                .or_else(|| report.tools.iter().find(|row| tool_matches(&row.result.tool, tool)))
            else { continue };
            let mut text = format!("{}\n", log_name(&entry.log));
            let mut file = File::open(&entry.log)?;
            if row.end > row.start {
                let span = row.end - row.start;
                file.seek(SeekFrom::Start(row.start))?;
                let mut bytes = Vec::new();
                let limit = span.min(DISPLAY_BYTES);
                file.take(limit).read_to_end(&mut bytes)?;
                let truncated = span > DISPLAY_BYTES && bytes.len() as u64 == DISPLAY_BYTES;
                if truncated {
                    trim_incomplete_utf8_tail(&mut bytes);
                }
                text.push_str(&sanitize_and_redact(&String::from_utf8_lossy(&bytes)));
                if truncated {
                    append_truncation_notice(&mut text);
                }
            } else {
                let prefix = format!("[{}] ", row.result.tool);
                let prefix_bytes = prefix.as_bytes();
                let mut reader = BufReader::new(file);
                let mut raw = Vec::new();
                let mut emitted: u64 = 0;
                let mut truncated = false;
                while read_bounded_line(&mut reader, &mut raw)? {
                    if !raw.starts_with(prefix_bytes) {
                        continue;
                    }
                    let mut payload = &raw[prefix_bytes.len()..];
                    if let Some(stripped) = payload.strip_suffix(b"\n") {
                        payload = stripped;
                    }
                    if let Some(stripped) = payload.strip_suffix(b"\r") {
                        payload = stripped;
                    }
                    let line = sanitize_and_redact(&String::from_utf8_lossy(payload));
                    let needed = line.len() as u64 + 1;
                    if emitted.saturating_add(needed) > DISPLAY_BYTES {
                        let remaining = usize::try_from(DISPLAY_BYTES.saturating_sub(emitted)).unwrap_or(0);
                        if remaining > 0 {
                            let mut partial = line.as_bytes()[..line.len().min(remaining)].to_vec();
                            trim_incomplete_utf8_tail(&mut partial);
                            if !partial.is_empty() {
                                text.push_str(&String::from_utf8_lossy(&partial));
                                text.push('\n');
                            }
                        }
                        truncated = true;
                        break;
                    }
                    text.push_str(&line);
                    text.push('\n');
                    emitted += needed;
                }
                if truncated {
                    append_truncation_notice(&mut text);
                }
                if !row.result.note.is_empty() {
                    let _ = writeln!(text, "{}", sanitize_and_redact(&row.result.note));
                }
            }
            return Ok(text);
        } else {
            let mut text = format!("{}\n", log_name(&entry.log));
            let file = File::open(&entry.log)?;
            let mut bytes = Vec::new();
            file.take(DISPLAY_BYTES + 1).read_to_end(&mut bytes)?;
            let truncated = bytes.len() as u64 > DISPLAY_BYTES;
            if truncated {
                bytes.truncate(DISPLAY_BYTES as usize);
                trim_incomplete_utf8_tail(&mut bytes);
            }
            text.push_str(&sanitize_and_redact(&String::from_utf8_lossy(&bytes)));
            if truncated {
                append_truncation_notice(&mut text);
            }
            return Ok(text);
        }
    }
    Ok("No matching saved logs.\n".into())
}

fn targets(paths: &Paths, states: &[&str]) -> Result<Vec<String>> {
    let mut seen = BTreeSet::new();
    let mut tools = Vec::new();
    for report in log_entries(paths)?.into_iter().filter_map(|entry| load_report(&entry.log)) {
        if report.mode == "cleanup" {
            continue;
        }
        for row in report.tools {
            let row = row.result;
            if !row.tool.is_empty() && seen.insert(row.tool.clone()) && states.contains(&row.result.as_str()) {
                tools.push(row.tool);
            }
        }
    }
    Ok(tools)
}

pub fn resume_targets(paths: &Paths) -> Result<Vec<String>> {
    targets(paths, &["pending", "deferred", "cancelled", "failed"])
}

pub fn retry_targets(paths: &Paths) -> Result<Vec<String>> {
    targets(paths, &["failed", "deferred", "cancelled"])
}

pub fn cleanup_history(paths: &Paths) -> Result<String> {
    let mut text = String::new();
    for entry in log_entries(paths)? {
        let Some(report) = load_report(&entry.log) else { continue };
        let file = log_name(&entry.log);
        if report.freed_bytes > 0 {
            let _ = writeln!(
                text,
                "{file}  Freed {} from caches.",
                super::report::format_bytes(report.freed_bytes)
            );
        }
        for row in &report.tools {
            if row.result.result == "cleaned" {
                let _ = writeln!(text, "{file}  {}  {}",
                    sanitize_and_redact(&row.result.tool), sanitize_and_redact(&row.result.note));
            }
        }
    }
    if text.is_empty() { text.push_str("No recorded cleanups in retained run history.\n"); }
    Ok(text)
}
