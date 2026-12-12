//! Private run logs, retention, and retry or resume selection.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use crate::error::Result;
use crate::model::ToolResult;
use crate::paths::Paths;
use crate::redact::sanitize_and_redact;
use crate::timeutil::{parse_run_id_epoch, random_hex, run_stamp_utc};

use super::{EngineContext, RunReport};
use super::report::tally;

const DISPLAY_BYTES: u64 = 4 * 1024 * 1024;
const META_BYTES: u64 = 8 * 1024 * 1024;
const LEGACY_LOG_GRACE: Duration = Duration::from_secs(3600);

pub(crate) struct RunLog {
    pub path: PathBuf,
    file: File,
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
            Ok(file) => file,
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
        self.file.sync_all()?;
        Paths::write_private_atomic(&self.path.with_extension("log.json"), &serde_json::to_vec_pretty(report)?)?;
        remove_if_present(&self.active)?;
        prune(&ctx.paths, ctx.config.log_limit.clamp(1, 100))
    }
}

impl Drop for RunLog {
    fn drop(&mut self) { let _ = remove_if_present(&self.active); }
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
    mode: String,
    status: String,
    freed_bytes: u64,
    tools: Vec<SavedRow>,
}

struct Record {
    log: PathBuf,
    report: Option<SavedReport>,
    modified: SystemTime,
}

fn read_saved(path: &Path) -> Option<SavedReport> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > META_BYTES {
        return None;
    }
    let reader = File::open(path).ok()?.take(META_BYTES);
    serde_json::from_reader(reader).ok()
}

fn records(paths: &Paths) -> Result<Vec<Record>> {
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
        let report = read_saved(&log.with_extension("log.json")).or_else(|| read_saved(&log.with_extension("json")));
        let modified = entry.metadata().and_then(|meta| meta.modified()).unwrap_or(UNIX_EPOCH);
        rows.push(Record { log, report, modified });
    }
    rows.sort_unstable_by(|a, b| (b.modified, &b.log).cmp(&(a.modified, &a.log)));
    Ok(rows)
}

fn prune(paths: &Paths, limit: usize) -> Result<()> {
    for record in records(paths)?.into_iter().filter(|record| {
        !active(record) && (record.report.is_some()
            || record.modified.elapsed().is_ok_and(|age| age >= LEGACY_LOG_GRACE))
    }).skip(limit) {
        for path in [
            record.log.with_extension("log.json"), record.log.with_extension("json"),
            record.log.with_extension("log.active"), record.log,
        ] {
            remove_if_present(&path)?;
        }
    }
    Ok(())
}

fn active(record: &Record) -> bool {
    let marker = record.log.with_extension("log.active");
    match fs::symlink_metadata(&marker) {
        Ok(meta) if meta.is_file() && meta.len() <= 64 => {
            let pid = File::open(marker).ok().and_then(|file| {
                let mut text = String::new();
                file.take(64).read_to_string(&mut text).ok()?;
                text.trim().parse::<u32>().ok().filter(|pid| *pid > 0)
            });
            pid.is_none_or(crate::platform::pid_alive)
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

fn name(record: &Record) -> String {
    record.log.file_name().map(|file| file.to_string_lossy().into_owned()).unwrap_or_default()
}

pub fn list_history(paths: &Paths, tool_filter: Option<&str>) -> Result<String> {
    let mut text = String::new();
    for record in records(paths)? {
        let Some(report) = &record.report else {
            if tool_filter.is_none() { let _ = writeln!(text, "{}  Legacy log", name(&record)); }
            continue;
        };
        let rows: Vec<_> = report.tools.iter().filter(|row| {
            tool_filter.is_none_or(|tool| tool == row.result.tool)
        }).collect();
        if tool_filter.is_some() && rows.is_empty() { continue; }
        let counts = tally(rows.iter().map(|row| row.result.result.as_str()));
        let counts = counts.into_iter().map(|(result, count)| format!("{count} {result}"))
            .collect::<Vec<_>>().join(", ");
        let status = if active(&record) {
            "running"
        } else if report.interrupted || report.status == "running" {
            "interrupted"
        } else {
            "complete"
        };
        let _ = writeln!(text, "{}  {status}  {}s  {}", name(&record), report.duration, sanitize_and_redact(&counts));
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

pub fn read_logs(paths: &Paths, tool_filter: Option<&str>) -> Result<String> {
    for record in records(paths)? {
        let mut text = format!("{}\n", name(&record));
        let mut file = File::open(&record.log)?;
        if let Some(tool) = tool_filter {
            let Some(row) = record.report.as_ref().and_then(|report| {
                report.tools.iter().find(|row| row.result.tool == tool)
            }) else { continue };
            if row.end > row.start {
                file.seek(SeekFrom::Start(row.start))?;
                let mut bytes = Vec::new();
                file.take((row.end - row.start).min(DISPLAY_BYTES)).read_to_end(&mut bytes)?;
                text.push_str(&sanitize_and_redact(&String::from_utf8_lossy(&bytes)));
            } else {
                let prefix = format!("[{tool}] ");
                for line in BufReader::new(file.take(DISPLAY_BYTES)).lines() {
                    let line = line?;
                    if let Some(line) = line.strip_prefix(&prefix) {
                        let _ = writeln!(text, "{}", sanitize_and_redact(line));
                    }
                }
                let _ = writeln!(text, "{}", sanitize_and_redact(&row.result.note));
            }
        } else {
            let mut bytes = Vec::new();
            file.take(DISPLAY_BYTES).read_to_end(&mut bytes)?;
            text.push_str(&sanitize_and_redact(&String::from_utf8_lossy(&bytes)));
        }
        return Ok(text);
    }
    Ok("No matching saved logs.\n".into())
}

fn targets(paths: &Paths, states: &[&str]) -> Result<Vec<String>> {
    let mut seen = BTreeSet::new();
    let mut tools = Vec::new();
    for report in records(paths)?.into_iter().filter_map(|record| record.report) {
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
    targets(paths, &["failed"])
}

pub fn cleanup_history(paths: &Paths) -> Result<String> {
    let mut text = String::new();
    for record in records(paths)? {
        let Some(report) = &record.report else { continue };
        if report.freed_bytes > 0 {
            let _ = writeln!(text, "{}  Freed {} bytes from caches.", name(&record), report.freed_bytes);
        }
        for row in &report.tools {
            if row.result.result == "cleaned" {
                let _ = writeln!(text, "{}  {}  {}", name(&record),
                    sanitize_and_redact(&row.result.tool), sanitize_and_redact(&row.result.note));
            }
        }
    }
    if text.is_empty() { text.push_str("No recorded cleanups in retained run history.\n"); }
    Ok(text)
}
