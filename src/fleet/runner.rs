//! Bounded SSH streaming, run reconciliation, and the coordinator barrier.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::config::Config;
use crate::engine::{EngineContext, RunReport, RunRequest, history, run_update};
use crate::error::{AiupError, Result};
use crate::paths::Paths;
use crate::{platform, redact, timeutil};

use super::protocol::{
    BREAKAWAY_WARNING, MAX_LINE, RunStream, acquire_coordinator_lock, coordinator_lock_held,
    is_link, open_regular, private_options, restore_original_path, safe_text, saved_run,
    worker_alive,
};
use super::{FleetEvent, FleetHostPhase as Phase, FleetHostState, FleetOptions, FleetTarget};

const SSH_FLAGS: &[&str] = &[
    "-n", "-T", "-o", "BatchMode=yes", "-o", "ForwardAgent=no", "-o", "ForwardX11=no",
    "-o", "ClearAllForwardings=yes", "-o", "PermitLocalCommand=no", "-o", "ControlMaster=no",
    "-o", "ControlPath=none", "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3",
    "-o", "ConnectTimeout=15",
];
const SSH_PRE_ERR: &[&str] = &[
    "permission denied", "host key verification failed", "remote host identification has changed",
    "could not resolve hostname", "connection timed out", "connection refused", "no route to host",
    "operation timed out", "kex_exchange_identification", "too many authentication failures",
    "no such identity", "banner exchange",
];
const SSH_OTHER_DIAGNOSTICS: &[&str] = &[
    "connection closed", "connection reset",
    "received disconnect", "disconnected from ", "broken pipe", "unable to negotiate",
    "no matching host key", "warning: permanently added", "warning: identity file",
    "bad configuration option", "bad owner or permissions", "sign_and_send_pubkey",
    "agent admitted failure", "pseudo-terminal will not be allocated", "add correct host key",
    "offending ", "it is possible that someone is doing something nasty",
    "someone could be eavesdropping", "please contact your system administrator",
    "the fingerprint for", "host key for ",
];
const RECONNECT_BACKOFF: [u64; 9] = [3, 5, 10, 15, 15, 15, 15, 15, 15];
const MAX_TOTAL_RECONNECTS: usize = 24;
const MAX_LOG_BYTES: usize = 16 * 1024 * 1024;
const MAX_CAPTURE_BYTES: usize = 64 * 1024 * 1024;
const HISTORY_CLOCK_SKEW: u64 = 300;
const LOG_LINE_LIMIT: usize = 200;
const LIVE_LOG_BYTES: usize = 128 * 1024;
const TUI_PUBLISH_INTERVAL: Duration = Duration::from_millis(75);
const PENDING_STDERR_LIMIT: usize = 16;
const LOG_FULL: &str = "[aiup fleet: this log reached 16 MiB; the rest is not saved]\n";
const RUN_HEADER: &str = "aiup fleet run ";
const RUN_FOLLOWUP: &str = "aiup fleet followup ";
const RUN_RESULT: &str = "aiup fleet result ";
const READONLY_LOG_SUFFIXES: &[&str] = &["dry-run", "check", "plan", "doctor", "attention", "version"];
const TRANSPORT_DEFERRED: &str = "Deferred until remote hosts finish.";
const LINE_CUT: &str = "[line cut, longer than 8 KiB]";

tokio::task_local! {
    static COORDINATOR_SUDO_TICKET: bool;
}

/// Whether fleet authenticated sudo on the local terminal before starting this run.
pub fn coordinator_sudo_ticket() -> bool {
    COORDINATOR_SUDO_TICKET.try_with(|ticket| *ticket).unwrap_or(false)
}

fn ssh_diagnostic(line: &str) -> bool {
    let line = line.trim().to_ascii_lowercase();
    ["ssh:", "ssh_", "client_loop:", "packet_write_wait:", "@@", "sha256:"]
        .iter().any(|prefix| line.starts_with(*prefix))
        || SSH_PRE_ERR.iter().chain(SSH_OTHER_DIAGNOSTICS).any(|signature| line.contains(*signature))
}

fn is_benign_ssh_warning(lower: &str) -> bool {
    [
        "warning: permanently added",
        "pseudo-terminal will not be allocated",
        "warning: identity file",
    ]
    .iter()
    .any(|signature| lower.contains(*signature))
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn clean_line(line: &str) -> String {
    let clean = safe_text(line).replace('\n', " ");
    cap_line(clean, MAX_LINE - 1)
}

fn cap_line(line: String, limit: usize) -> String {
    if line.len() <= limit {
        return line;
    }
    format!("{} {LINE_CUT}", redact::truncate_utf8_bytes(&line, limit - LINE_CUT.len() - 1))
}

fn display_line(line: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}

struct PublishState {
    tx: Option<watch::Sender<Vec<FleetHostState>>>,
    last_sent: Instant,
}

struct Reporter {
    states: Vec<Mutex<FleetHostState>>,
    publish: Mutex<PublishState>,
    dirty: AtomicBool,
    plain: bool,
}

impl Reporter {
    fn new(
        targets: Vec<FleetTarget>, tx: Option<watch::Sender<Vec<FleetHostState>>>, plain: bool,
    ) -> Self {
        let initial: Vec<_> = targets.into_iter().map(|target| FleetHostState {
            host: target.host,
            is_local: target.is_local,
            run_id: timeutil::new_uuid_v4(),
            phase: Phase::Connecting,
            current_tool: String::new(),
            idx: 0,
            total: 0,
            elapsed_secs: 0,
            updated: 0,
            warnings: 0,
            failed: 0,
            deferred: 0,
            reconnected: false,
            reboot_needed: false,
            deferred_reasons: Vec::new(),
            log_lines: Arc::new(Vec::new()),
            summary_note: String::new(),
            exit_code: None,
        }).collect();
        if let Some(tx) = &tx {
            tx.send_replace(initial.clone());
        }
        let plain = plain || tx.is_none();
        let states = initial.into_iter().map(Mutex::new).collect();
        Self {
            states,
            publish: Mutex::new(PublishState { tx, last_sent: Instant::now() }),
            dirty: AtomicBool::new(false),
            plain,
        }
    }

    fn snapshot(&self) -> Vec<FleetHostState> {
        self.states
            .iter()
            .map(|slot| slot.lock().unwrap_or_else(|err| err.into_inner()).clone())
            .collect()
    }

    fn host_snapshot(&self, index: usize) -> FleetHostState {
        self.states[index].lock().unwrap_or_else(|err| err.into_inner()).clone()
    }

    fn publish_now(&self) {
        let mut publish = self.publish.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(tx) = &publish.tx {
            self.dirty.store(false, Ordering::Release);
            tx.send_replace(self.snapshot());
            publish.last_sent = Instant::now();
        }
    }

    fn publish_if_due(&self) {
        if self.plain {
            return;
        }
        let Ok(mut publish) = self.publish.try_lock() else {
            return;
        };
        if publish.tx.is_some()
            && self.dirty.load(Ordering::Acquire)
            && publish.last_sent.elapsed() >= TUI_PUBLISH_INTERVAL
        {
            self.dirty.store(false, Ordering::Release);
            publish.last_sent = Instant::now();
            if let Some(tx) = &publish.tx {
                tx.send_replace(self.snapshot());
            }
        }
    }

    fn change(&self, index: usize, update: impl FnOnce(&mut FleetHostState)) {
        let phase_changed = {
            let mut state = self.states[index].lock().unwrap_or_else(|err| err.into_inner());
            let before = state.phase;
            update(&mut state);
            state.phase != before
        };
        if !self.plain {
            if phase_changed {
                self.publish_now();
            } else {
                self.dirty.store(true, Ordering::Release);
                self.publish_if_due();
            }
        }
    }
}

fn log_stem(host: &str) -> String {
    let host = host.to_ascii_lowercase();
    let label: String = host.chars().take(64).map(|ch| {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') { ch } else { '_' }
    }).collect();
    let hash = Sha256::digest(host.as_bytes());
    format!(
        "host-{label}-{:016x}",
        u64::from_be_bytes([hash[0], hash[1], hash[2], hash[3], hash[4], hash[5], hash[6], hash[7]])
    )
}

fn log_path(paths: &Paths, host: &str) -> PathBuf {
    paths.fleet_dir.join(format!("{}.log", log_stem(host)))
}

fn log_path_for_mode(paths: &Paths, host: &str, mode: &str, dry_run: bool) -> PathBuf {
    if mutates(mode) && !dry_run {
        log_path(paths, host)
    } else {
        let suffix = if dry_run { "dry-run" } else { mode };
        paths.fleet_dir.join(format!("{}-{suffix}.log", log_stem(host)))
    }
}

struct FleetLog {
    file: BufWriter<File>,
    saved: usize,
    full: bool,
}

impl FleetLog {
    fn create(path: &Path, run_id: &str) -> Result<Self> {
        let next = path.with_extension(format!("{run_id}.next"));
        let mut file = private_options().write(true).create_new(true).open(&next)?;
        let header = format!("{RUN_HEADER}{run_id}\n");
        let result = file.write_all(header.as_bytes()).and_then(|()| file.flush());
        drop(file);
        if let Err(err) = result.and_then(|()| crate::paths::rename_atomic(&next, path)) {
            let _ = fs::remove_file(next);
            return Err(err.into());
        }
        let file = private_options().append(true).open(path)?;
        Ok(Self {
            file: BufWriter::with_capacity(16 * 1024, file),
            saved: header.len(),
            full: false,
        })
    }

    fn append(&mut self, line: &str) -> io::Result<()> {
        const FOOTER_RESERVE: usize = 192;
        if self.full {
            return Ok(());
        }
        let needed = line.len() + 1;
        if self.saved + needed > MAX_LOG_BYTES - LOG_FULL.len() - FOOTER_RESERVE {
            self.full = true;
            return self.file.write_all(LOG_FULL.as_bytes());
        }
        writeln!(self.file, "{line}")?;
        self.saved += needed;
        Ok(())
    }

    fn record_followup(&mut self, followup_id: &str) -> io::Result<()> {
        writeln!(self.file, "{RUN_FOLLOWUP}{followup_id}")?;
        self.file.flush()
    }

    fn finish(&mut self, phase: Phase) -> io::Result<()> {
        writeln!(self.file, "{RUN_RESULT}{}", phase_text(phase))?;
        self.file.flush()
    }
}

impl Drop for FleetLog {
    fn drop(&mut self) {
        let _ = self.file.flush();
    }
}

#[derive(Clone, Copy)]
struct FollowupBaseline {
    updated: usize,
    warnings: usize,
    failed: usize,
    deferred: usize,
    total: usize,
}

fn push_state_line(state: &mut FleetHostState, line: String, log_bytes: &mut usize) {
    *log_bytes = log_bytes.saturating_add(line.len());
    let lines = Arc::make_mut(&mut state.log_lines);
    lines.push(Arc::<str>::from(line));
    if lines.len() <= LOG_LINE_LIMIT && *log_bytes <= LIVE_LOG_BYTES {
        return;
    }
    let mut bytes = 0;
    let keep = lines.iter().rev().take(LOG_LINE_LIMIT)
        .take_while(|line| {
            bytes += line.len();
            bytes <= LIVE_LOG_BYTES
        }).count();
    let excess = lines.len() - keep;
    drop(lines.drain(..excess));
    *log_bytes = lines.iter().map(|line| line.len()).sum();
}

struct HostRun {
    reporter: Arc<Reporter>,
    index: usize,
    host: String,
    run_id: String,
    active_elapsed: Duration,
    active_since: Option<Instant>,
    started_epoch: u64,
    raw_seen: usize,
    log: Option<FleetLog>,
    log_bytes: usize,
    seen_failed: usize,
    seen_cancelled: usize,
    breakaway_degraded: bool,
    baseline: Option<FollowupBaseline>,
}

impl HostRun {
    fn new(
        paths: &Paths, reporter: Arc<Reporter>, index: usize, state: FleetHostState,
        mode: &str, dry_run: bool,
    ) -> Self {
        let path = log_path_for_mode(paths, &state.host, mode, dry_run);
        let log = FleetLog::create(&path, &state.run_id);
        let mut run = Self {
            reporter, index, host: state.host, run_id: state.run_id,
            active_elapsed: Duration::ZERO, active_since: Some(Instant::now()),
            started_epoch: timeutil::unix_secs(), raw_seen: 0, log: None, log_bytes: 0,
            seen_failed: 0, seen_cancelled: 0, breakaway_degraded: false, baseline: None,
        };
        match log {
            Ok(log) => run.log = Some(log),
            Err(err) => run.line(&format!("could not open fleet log: {err}")),
        }
        run
    }

    fn elapsed_secs(&self) -> u64 {
        let running = self
            .active_since
            .map_or(Duration::ZERO, |since| since.elapsed());
        self.active_elapsed.saturating_add(running).as_secs()
    }

    fn pause_timer(&mut self) {
        if let Some(since) = self.active_since.take() {
            self.active_elapsed = self.active_elapsed.saturating_add(since.elapsed());
        }
    }

    fn resume_timer(&mut self) {
        if self.active_since.is_none() {
            self.active_since = Some(Instant::now());
        }
    }

    fn change(&self, update: impl FnOnce(&mut FleetHostState)) {
        let elapsed = self.elapsed_secs();
        self.reporter.change(self.index, |state| {
            state.elapsed_secs = elapsed.max(state.elapsed_secs);
            update(state);
        });
    }

    fn begin_followup(&mut self, followup_id: &str) {
        let snapshot = self.reporter.host_snapshot(self.index);
        self.baseline = Some(FollowupBaseline {
            updated: snapshot.updated,
            warnings: snapshot.warnings,
            failed: snapshot.failed,
            deferred: snapshot.deferred,
            total: snapshot.total,
        });
        self.seen_failed = 0;
        self.seen_cancelled = 0;
        if let Some(log) = &mut self.log {
            if log.record_followup(followup_id).is_err() {
                self.log = None;
            }
        }
    }

    fn format_log_line(&self, cleaned: String) -> (String, String) {
        let limit = MAX_LINE.saturating_sub(self.host.len() + 4).max(LINE_CUT.len() + 2);
        let line = cap_line(cleaned, limit);
        let labelled = format!("[{}] {line}", self.host);
        (line, labelled)
    }

    fn append_file_log(&mut self, labelled: &str) {
        if let Some(log) = &mut self.log {
            if log.append(labelled).is_err() {
                self.log = None;
            }
        }
    }

    fn line(&mut self, line: &str) {
        let (line, labelled) = self.format_log_line(clean_line(line));
        self.append_file_log(&labelled);
        let elapsed = self.elapsed_secs();
        let log_bytes = &mut self.log_bytes;
        self.reporter.change(self.index, |state| {
            state.elapsed_secs = elapsed.max(state.elapsed_secs);
            push_state_line(state, line, log_bytes);
        });
        if self.reporter.plain {
            display_line(&labelled);
        }
    }

    fn finish(&mut self, phase: Phase, code: i32, note: &str) {
        let note = clean_line(note);
        let formatted = (!note.is_empty()).then(|| self.format_log_line(note.clone()));
        if let Some((_, labelled)) = &formatted {
            self.append_file_log(labelled);
        }
        let elapsed = self.elapsed_secs();
        let log_bytes = &mut self.log_bytes;
        let line_for_state = formatted.as_ref().map(|(line, _)| line.clone());
        self.reporter.change(self.index, |state| {
            state.elapsed_secs = elapsed.max(state.elapsed_secs);
            if let Some(line) = line_for_state {
                push_state_line(state, line, log_bytes);
            }
            state.phase = phase;
            state.exit_code = Some(code);
            if !note.is_empty() {
                state.summary_note = note;
            }
            state.current_tool.clear();
        });
        if let Some((_, labelled)) = &formatted {
            if self.reporter.plain {
                display_line(labelled);
            }
        }
        if let Some(log) = &mut self.log {
            let _ = log.finish(phase);
        }
    }

    fn complete(&mut self, code: i32, note: &str) {
        self.finish(if code == 0 { Phase::Done } else { Phase::Failed }, code, note);
    }

    fn heartbeat_reconnected(&self, elapsed_secs: Option<u64>) {
        self.change(|state| {
            state.reconnected = true;
            if matches!(state.phase, Phase::Connecting | Phase::Reconnecting) {
                state.phase = Phase::Running;
            }
            if let Some(elapsed) = elapsed_secs {
                state.elapsed_secs = state.elapsed_secs.max(elapsed);
            }
        });
    }

    fn event(&mut self, event: &FleetEvent, reconnected: bool) {
        let tool = event.tool.as_deref().map(clean_line);
        let message = event.message.as_deref().or(event.note.as_deref());
        if event.event_type == "log"
            && event.level.as_deref() == Some("warning")
            && message.is_some_and(|text| text.contains(BREAKAWAY_WARNING))
        {
            self.breakaway_degraded = true;
        }
        let raw_line = if let Some(msg) = message.or(event.reason.as_deref()).filter(|line| !line.is_empty()) {
            Some(clean_line(msg))
        } else {
            match event.event_type.as_str() {
                "run_started" => Some("run started".to_owned()),
                "phase" => event.phase.as_deref().map(clean_line),
                "tool_start" => tool.as_deref().map(|tool| {
                    format!("[{}/{}] {tool}", event.idx.unwrap_or(0), event.total.unwrap_or(0))
                }),
                "tool_done" => match (&tool, &event.result) {
                    (Some(tool), Some(result)) => Some(format!("{tool}: {}", clean_line(result))),
                    _ => None,
                },
                "sudo_needed" => Some("deferred: sudo password".to_owned()),
                "reboot_needed" => Some("reboot needed".to_owned()),
                _ => None,
            }
        };
        let formatted = raw_line.map(|line| self.format_log_line(line));
        if let Some((_, labelled)) = &formatted {
            self.append_file_log(labelled);
        }

        if event.event_type == "tool_done" {
            match event.result.as_deref() {
                Some("failed") => self.seen_failed = self.seen_failed.saturating_add(1),
                Some("cancelled") => self.seen_cancelled = self.seen_cancelled.saturating_add(1),
                _ => {}
            }
            if let Some(base) = &mut self.baseline {
                base.deferred = base.deferred.saturating_sub(1);
            }
        }
        let seen_failed_total = self.seen_failed.saturating_add(self.seen_cancelled);
        let baseline = self.baseline;
        let elapsed_now = self.elapsed_secs();
        let line_for_state = formatted.as_ref().map(|(line, _)| line.clone());
        let log_bytes = &mut self.log_bytes;
        self.reporter.change(self.index, |state| {
            state.elapsed_secs = elapsed_now.max(state.elapsed_secs);
            state.reconnected |= reconnected;
            if matches!(state.phase, Phase::Connecting | Phase::Reconnecting) {
                state.phase = Phase::Running;
            }
            if let Some(tool) = &tool {
                state.current_tool.clone_from(tool);
            }
            if let Some(base) = baseline {
                if let Some(total) = event.total {
                    state.total = base.total.max(total);
                }
                if let Some(idx) = event.idx {
                    let sub_total = event.total.unwrap_or(idx).max(idx);
                    state.idx = state.total.saturating_sub(sub_total.saturating_sub(idx));
                }
            } else {
                if let Some(idx) = event.idx { state.idx = idx; }
                if let Some(total) = event.total { state.total = total; }
            }
            if let Some(elapsed) = event.elapsed_secs {
                state.elapsed_secs = state.elapsed_secs.max(elapsed);
            }
            if event.event_type == "tool_done" {
                let result = event.result.as_deref();
                match result {
                    Some("updated" | "installed" | "self-updated") => state.updated += 1,
                    Some("failed" | "cancelled") => state.failed += 1,
                    _ => {}
                }
                if let Some(base) = baseline {
                    state.deferred = if result == Some("deferred") {
                        base.deferred.saturating_add(1)
                    } else {
                        base.deferred
                    };
                } else if result == Some("deferred") {
                    state.deferred += 1;
                }
                if event.warning == Some(true) || result == Some("warning") {
                    state.warnings += 1;
                }
            }
            if let Some(base) = baseline {
                if let Some(updated) = event.updated { state.updated = base.updated.saturating_add(updated); }
                if let Some(warnings) = event.warnings { state.warnings = base.warnings.saturating_add(warnings); }
                if let Some(failed) = event.failed {
                    state.failed = base.failed.saturating_add(failed.max(seen_failed_total));
                }
                if let Some(deferred) = event.deferred { state.deferred = base.deferred.saturating_add(deferred); }
            } else {
                if let Some(updated) = event.updated { state.updated = updated; }
                if let Some(warnings) = event.warnings { state.warnings = warnings; }
                if let Some(failed) = event.failed {
                    state.failed = failed.max(seen_failed_total);
                }
                if let Some(deferred) = event.deferred { state.deferred = deferred; }
            }
            if let Some(reboot_needed) = event.reboot_needed { state.reboot_needed |= reboot_needed; }
            if event.event_type == "summary" {
                state.current_tool.clear();
            }
            if event.is_terminal() {
                if let Some(message) = message.or(event.reason.as_deref()) {
                    state.summary_note = clean_line(message);
                }
            }
            match event.event_type.as_str() {
                "sudo_needed" => {
                    push_reason(state, "sudo password");
                    if let Some(reason) = event.reason.as_deref().or(message) {
                        push_reason(state, reason);
                    }
                }
                "reboot_needed" => state.reboot_needed = true,
                "tool_done" if event.result.as_deref() == Some("deferred") => {
                    if let Some(reason) = event.reason.as_deref().or(message) {
                        push_reason(state, reason);
                    }
                }
                _ => {}
            }
            if let Some(line) = line_for_state {
                push_state_line(state, line, log_bytes);
            }
        });
        if let Some((_, labelled)) = &formatted {
            if self.reporter.plain {
                display_line(labelled);
            }
        }
    }
}

fn push_reason(state: &mut FleetHostState, reason: &str) {
    let reason = clean_line(reason);
    if !reason.is_empty() && state.deferred_reasons.len() < LOG_LINE_LIMIT
        && !state.deferred_reasons.contains(&reason)
    {
        state.deferred_reasons.push(reason);
    }
}

fn remote_word(word: &str) -> Result<String> {
    // OpenSSH submits a single command string to the remote login shell.
    // Keep unquoted words to characters literal in POSIX shells, PowerShell, and cmd.exe,
    // and double-quote words with spaces or PowerShell/cmd delimiters (`,`, `=`, `@`).
    let unquoted = |b: u8| b.is_ascii_alphanumeric() || b"._/:+-".contains(&b);
    let quotable = |b: u8| unquoted(b) || b" ,=@".contains(&b);
    if !word.is_empty() && word.bytes().all(unquoted) {
        Ok(word.to_owned())
    } else if word.bytes().all(quotable) {
        Ok(format!("\"{word}\""))
    } else {
        Err(AiupError::Usage("fleet argument contains unsupported shell characters".to_owned()))
    }
}

fn ssh_command(host: &str, words: &[String]) -> Result<Command> {
    super::check_host(host)?;
    let mut command = Command::new("ssh");
    command.args(SSH_FLAGS).args(["--", host, "aiup"]);
    for word in words {
        command.arg(remote_word(word)?);
    }
    Ok(command)
}

fn mutates(mode: &str) -> bool {
    matches!(mode, "update" | "resume" | "retry")
}

fn fleet_words(opts: &FleetOptions, mode: &str, legacy: bool) -> Vec<String> {
    let mut words = Vec::new();
    if !legacy || mode != "update" {
        words.push(mode.to_owned());
    }
    for word in &opts.passthrough_args {
        if word == "--yes" && mode != "system" {
            continue;
        }
        if legacy {
            if let Some(value) = word.strip_prefix("--heartbeat-seconds=") {
                words.extend(["--heartbeat-seconds".to_owned(), value.to_owned()]);
                continue;
            }
        }
        words.push(word.clone());
    }
    for (enabled, flag) in [
        (opts.dry_run, "--dry-run"),
        (opts.force, "--force"),
        (opts.show_unchanged, "--show-unchanged"),
        (opts.verbose, "--verbose"),
        (opts.refresh, "--refresh"),
        (opts.no_sudo && !legacy, "--no-sudo"),
        (opts.plain && !legacy, "--plain"),
        (opts.yes && !legacy && mode == "system", "--yes"),
    ] {
        if enabled { words.push(flag.to_owned()); }
    }
    words
}

#[derive(Default)]
struct Frame {
    bytes: Vec<u8>,
    overlong: bool,
}

impl Frame {
    fn feed(&mut self, mut chunk: &[u8], on_line: &mut impl FnMut(&[u8])) {
        while !chunk.is_empty() {
            let newline = chunk.iter().position(|&byte| byte == b'\n');
            let end = newline.unwrap_or(chunk.len());
            // Keep a redaction margin, but never expose the prefix of an unbounded line.
            if self.bytes.len() + end > MAX_LINE + 1024 {
                self.overlong = true;
            } else if !self.overlong {
                self.bytes.extend_from_slice(&chunk[..end]);
            }
            match newline {
                Some(end) => {
                    self.finish(on_line);
                    chunk = &chunk[end + 1..];
                }
                None => break,
            }
        }
    }

    fn finish(&mut self, on_line: &mut impl FnMut(&[u8])) {
        if self.overlong {
            on_line(LINE_CUT.as_bytes());
        } else if !self.bytes.is_empty() {
            let line = self.bytes.strip_suffix(b"\r").unwrap_or(&self.bytes);
            on_line(line);
        }
        self.bytes.clear();
        self.overlong = false;
    }
}

#[derive(Clone, Copy)]
enum ProcessEnd {
    Exit(i32),
    TooMuchOutput,
    TimedOut,
}

struct PumpProcessGuard {
    #[cfg(unix)]
    pgid: Option<libc::pid_t>,
    #[cfg(windows)]
    job: Option<platform::windows::JobGuard>,
}

impl PumpProcessGuard {
    fn attach(child: &tokio::process::Child) -> Self {
        #[cfg(unix)]
        {
            let pgid = child
                .id()
                .and_then(|pid| libc::pid_t::try_from(pid).ok())
                .filter(|&pid| pid > 1 && pid as u32 != std::process::id());
            Self { pgid }
        }
        #[cfg(windows)]
        {
            let job = child.id().and_then(platform::windows::attach_job_object);
            Self { job }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = child;
            Self {}
        }
    }

    fn disarm(&mut self) {
        #[cfg(unix)]
        {
            self.pgid = None;
        }
        #[cfg(windows)]
        if let Some(job) = &mut self.job {
            job.disarm();
        }
    }

    async fn terminate(&mut self, child: &mut tokio::process::Child) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            // SAFETY: The child created its own session/process group via `setsid()`.
            let _ = unsafe { libc::killpg(pgid, libc::SIGTERM) };
            if tokio::time::timeout(Duration::from_millis(400), child.wait()).await.is_ok() {
                self.pgid = None;
                return;
            }
            // SAFETY: Escalate to SIGKILL on the isolated process group.
            let _ = unsafe { libc::killpg(pgid, libc::SIGKILL) };
            self.pgid = None;
        }
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
        let _ = child.kill().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    }
}

impl Drop for PumpProcessGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            // SAFETY: The child created its own session/process group via `setsid()`.
            let _ = unsafe { libc::killpg(pgid, libc::SIGKILL) };
        }
    }
}

async fn pump(
    mut command: Command,
    raw_seen: &mut usize,
    idle: Option<Duration>,
    mut on_line: impl FnMut(&[u8], bool),
) -> Result<ProcessEnd> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(unix)]
    // SAFETY: `setsid()` is async-signal-safe and isolates the child's process group/session.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let mut guard = PumpProcessGuard::attach(&child);
    let mut stdout = child.stdout.take().expect("stdout was piped");
    let mut stderr = child.stderr.take().expect("stderr was piped");
    let mut out_buf = [0; 4096];
    let mut err_buf = [0; 4096];
    let mut out_frame = Frame::default();
    let mut err_frame = Frame::default();
    let mut out_open = true;
    let mut err_open = true;
    let mut deadline = idle.map(|idle| tokio::time::Instant::now() + idle);
    let mut exit = None;
    while out_open || err_open || exit.is_none() {
        let (read, buffer, frame, open, is_stderr) = tokio::select! {
            res = stdout.read(&mut out_buf), if out_open => {
                (res, &out_buf, &mut out_frame, &mut out_open, false)
            }
            res = stderr.read(&mut err_buf), if err_open => {
                (res, &err_buf, &mut err_frame, &mut err_open, true)
            }
            status = child.wait(), if exit.is_none() => {
                exit = Some(status?.code().unwrap_or(1));
                guard.disarm();
                deadline = Some(tokio::time::Instant::now() + Duration::from_millis(500));
                continue;
            }
            _ = async {
                if let Some(deadline) = deadline {
                    tokio::time::sleep_until(deadline).await;
                }
            }, if deadline.is_some() => {
                if exit.is_none() {
                    guard.terminate(&mut child).await;
                    return Ok(ProcessEnd::TimedOut);
                }
                break;
            }
        };
        match read {
            Ok(0) | Err(_) => {
                *open = false;
                frame.finish(&mut |line| on_line(line, is_stderr));
            }
            Ok(count) => {
                *raw_seen += count;
                if *raw_seen > MAX_CAPTURE_BYTES {
                    guard.terminate(&mut child).await;
                    return Ok(ProcessEnd::TooMuchOutput);
                }
                if exit.is_none() {
                    deadline = idle.map(|idle| tokio::time::Instant::now() + idle);
                }
                frame.feed(&buffer[..count], &mut |line| on_line(line, is_stderr));
            }
        }
    }
    out_frame.finish(&mut |line| on_line(line, false));
    err_frame.finish(&mut |line| on_line(line, true));
    Ok(ProcessEnd::Exit(exit.unwrap_or(1)))
}

#[derive(Default, PartialEq, Eq)]
enum Wire {
    #[default]
    Unknown,
    V2,
    LegacyV1,
}

#[derive(Default)]
struct RemoteStream {
    wire: Wire,
    expect_v2: bool,
    last_seq: u64,
    saw_v2_activity: bool,
    terminal: Option<i32>,
    terminal_aborted: bool,
    legacy_started: bool,
    legacy_explicit: bool,
    ssh_pre_failed: bool,
    ssh_diag_this_call: bool,
    v2_rejected: bool,
    shell_without_aiup: bool,
    pending_stderr: Vec<String>,
    last_attach_ssh_err: Option<String>,
}

impl RemoteStream {
    fn new(expect_v2: bool) -> Self {
        Self { expect_v2, ..Self::default() }
    }

    fn flush_pending(&mut self, run: &mut HostRun) {
        for line in self.pending_stderr.drain(..) {
            run.line(&line);
        }
    }

    fn line(&mut self, run: &mut HostRun, bytes: &[u8], is_stderr: bool, attaching: bool) {
        if !is_stderr && !self.legacy_explicit && bytes.len() < MAX_LINE {
            if let Ok(event) = serde_json::from_slice::<FleetEvent>(bytes) {
                if event.is_valid_for(&run.run_id) {
                    self.wire = Wire::V2;
                    self.saw_v2_activity = true;
                    self.pending_stderr.clear();
                    if event.seq > self.last_seq && self.terminal.is_none() {
                        self.last_seq = event.seq;
                        run.event(&event, attaching);
                        if event.is_terminal() {
                            self.terminal = Some(event.terminal_code());
                            self.terminal_aborted = event.event_type == "run_aborted";
                        }
                    } else if attaching
                        && self.terminal.is_none()
                        && event.seq == self.last_seq
                        && event.event_type == "heartbeat"
                    {
                        run.heartbeat_reconnected(event.elapsed_secs);
                    }
                    return;
                }
            }
        }

        let raw = String::from_utf8_lossy(bytes);
        let line = clean_line(&raw);
        let lower = line.trim().to_ascii_lowercase();
        let is_ssh_pre = SSH_PRE_ERR.iter().any(|signature| lower.contains(*signature));
        let is_ssh_diag = ssh_diagnostic(&lower);
        self.ssh_pre_failed |= is_ssh_pre;
        self.ssh_diag_this_call |= is_ssh_diag;

        if self.wire != Wire::V2 && !lower.is_empty() && !is_ssh_diag {
            let rejects_option = ["unknown", "unexpected", "unrecognized", "invalid", "unsupported", "no such"]
                .iter().any(|word| lower.contains(*word));
            if rejects_option && (lower.contains("--events-jsonl") || lower.contains("--run-id")) {
                self.v2_rejected = true;
            } else if lower.contains("command not found")
                || lower.contains("not recognized as an internal or external command")
                || (lower.contains("not recognized as") && lower.contains("cmdlet"))
                || lower.contains("aiup: not found")
                || (lower.contains("no such file or directory") && lower.contains("aiup"))
            {
                self.shell_without_aiup = true;
            } else if !self.expect_v2
                && !attaching
                && self.wire == Wire::Unknown
                && !self.v2_rejected
                && (legacy_run_line(&lower) || (!is_stderr && legacy_stdout(&lower)))
            {
                self.wire = Wire::LegacyV1;
                self.legacy_started = true;
                self.legacy_explicit = legacy_run_line(&lower);
                run.change(|state| state.phase = Phase::Running);
            }
        }
        if self.wire == Wire::LegacyV1 && !is_ssh_diag {
            self.legacy_explicit |= legacy_run_line(&lower);
            legacy_progress(run, &line, is_legacy_summary_line(&line));
        }
        if is_stderr && is_benign_ssh_warning(&lower) {
            return;
        }
        if attaching && is_stderr && is_ssh_diag {
            if self.last_attach_ssh_err.as_deref() == Some(line.as_str()) {
                return;
            }
            self.last_attach_ssh_err = Some(line.clone());
        }
        if self.expect_v2 && self.wire == Wire::Unknown {
            if !lower.is_empty() && self.pending_stderr.len() < PENDING_STDERR_LIMIT {
                self.pending_stderr.push(line);
            }
            return;
        }
        run.line(&line);
    }
}

fn legacy_run_line(line: &str) -> bool {
    ["aiup ", "reading installed", "checking ", "updating ", "==>"].iter()
        .any(|prefix| line.starts_with(*prefix))
        || line.strip_prefix('[').and_then(|line| line.split_once(']'))
            .and_then(|(position, _)| position.split_once('/'))
            .is_some_and(|(idx, total)| idx.parse::<usize>().is_ok() && total.parse::<usize>().is_ok())
}

fn legacy_stdout(line: &str) -> bool {
    !line.eq_ignore_ascii_case(LINE_CUT)
        && !line.starts_with(['{', '@'])
        && !["welcome ", "last login", "authorized use", "usage:", "error:"].iter()
            .any(|prefix| line.starts_with(*prefix))
}

fn legacy_progress(run: &HostRun, line: &str, is_summary: bool) {
    let trimmed = line.trim();
    let lower = trimmed.to_ascii_lowercase();
    run.change(|state| {
        if let Some((position, tool)) = trimmed.strip_prefix('[').and_then(|line| line.split_once(']')) {
            if let Some((idx, total)) = position.split_once('/') {
                if let (Ok(idx), Ok(total)) = (idx.parse(), total.parse()) {
                    state.idx = idx;
                    state.total = total;
                    state.current_tool = tool.trim().to_owned();
                }
            }
        }
        if lower.starts_with("reboot needed") {
            state.reboot_needed = true;
        }
        if lower.contains("sudo") && (lower.contains("deferred") || lower.contains("needs sudo")
            || lower.contains("password is required") || lower.contains("terminal is required"))
        {
            push_reason(state, "sudo password");
        } else if lower.contains("deferred") && lower.contains("run aiup") {
            push_reason(state, trimmed);
        }
        if is_summary {
            apply_legacy_counts(state, trimmed);
        }
    });
}

fn legacy_metrics(summary: &str) -> impl Iterator<Item = (usize, &str)> {
    // v1 separates counts with a middle dot, or the replacement character on old consoles.
    let fields = summary
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
        .filter(|word| !word.is_empty());
    fields.clone().zip(fields.skip(1))
        .filter_map(|(count, name)| Some((count.parse().ok()?, name)))
}

fn count_legacy_metric_pairs(summary: &str) -> usize {
    legacy_metrics(summary).filter(|(_, name)| {
        matches!(name.to_ascii_lowercase().as_str(),
            "updated" | "warning" | "warnings" | "failed" | "cancelled" | "deferred")
    }).count()
}

fn is_legacy_summary_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('[') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let has_summary_prefix = [
        "summary:", "done", "complete", "completed", "finished", "interrupted", "aborted", "totals:",
    ]
    .iter()
    .any(|prefix| {
        lower.strip_prefix(*prefix).is_some_and(|rest| {
            rest.is_empty() || !rest.as_bytes()[0].is_ascii_alphanumeric()
        })
    });
    let has_sep = trimmed.contains('\u{00b7}') || trimmed.contains('\u{fffd}');
    let pairs = count_legacy_metric_pairs(trimmed);
    (has_summary_prefix && pairs >= 1) || (has_sep && pairs >= 2)
}

fn apply_legacy_counts(state: &mut FleetHostState, summary: &str) {
    let mut saw_failed = false;
    let mut failed_total = 0usize;
    for (count, name) in legacy_metrics(summary) {
        match name.to_ascii_lowercase().as_str() {
            "updated" => state.updated = count,
            "warning" | "warnings" => state.warnings = count,
            "failed" | "cancelled" => {
                saw_failed = true;
                failed_total = failed_total.saturating_add(count);
            }
            "deferred" => state.deferred = count,
            _ => {}
        }
    }
    if saw_failed {
        state.failed = failed_total;
    }
}

async fn stream_remote(
    run: &mut HostRun, stream: &mut RemoteStream, words: &[String], attach: bool,
) -> Result<ProcessEnd> {
    let command = ssh_command(&run.host, words)?;
    stream.ssh_diag_this_call = false;
    let mut bytes_seen = run.raw_seen;
    // Rely on OpenSSH ServerAliveInterval/ServerAliveCountMax instead of a fixed idle kill
    // so quiet read-only runs and longer heartbeat intervals are not terminated.
    let result = pump(
        command, &mut bytes_seen, None,
        |line, is_stderr| stream.line(run, line, is_stderr, attach),
    ).await;
    run.raw_seen = bytes_seen;
    result
}

fn capture_exhausted(run: &mut HostRun, connected: bool) {
    let phase = if connected { Phase::DisconnectedActive } else { Phase::Failed };
    run.finish(phase, 1, "stopped: too much output");
}

fn post_drop_terminal_note(run: &HostRun, stream: &RemoteStream) -> &'static str {
    if stream.terminal_aborted && run.breakaway_degraded {
        "remote run stopped after SSH disconnect (Windows job breakaway unavailable)"
    } else {
        ""
    }
}

async fn run_remote(run: &mut HostRun, opts: &FleetOptions, mode: &str) {
    let mut stream = RemoteStream::new(true);
    let mut words = vec!["--events-jsonl".to_owned(), "--run-id".to_owned(), run.run_id.clone()];
    words.extend(fleet_words(opts, mode, false));
    let mut outcome = stream_remote(run, &mut stream, &words, false).await;
    if matches!(outcome, Ok(ProcessEnd::Exit(code)) if code != 255)
        && stream.wire == Wire::Unknown && stream.v2_rejected && stream.terminal.is_none()
    {
        // An explicit parse failure proves the old executable did not start the run.
        run.line("remote aiup uses the v1 output format");
        stream = RemoteStream::new(false);
        outcome = stream_remote(run, &mut stream, &fleet_words(opts, mode, true), false).await;
    }

    if let Some(code) = stream.terminal {
        run.complete(code, "");
        return;
    }

    // If SSH dropped mid-session before the first v2 event arrived, probe attach once (read-only)
    // without ever replaying the remote command.
    if stream.expect_v2
        && stream.wire == Wire::Unknown
        && !stream.ssh_pre_failed
        && !stream.shell_without_aiup
        && !stream.v2_rejected
        && matches!(outcome, Ok(ProcessEnd::Exit(255)))
    {
        let attach_words = vec![
            "attach".to_owned(), run.run_id.clone(), "--from-seq".to_owned(),
            "0".to_owned(), "--wait".to_owned(),
        ];
        stream.saw_v2_activity = false;
        let probe = stream_remote(run, &mut stream, &attach_words, true).await;
        if let Some(code) = stream.terminal {
            run.complete(code, post_drop_terminal_note(run, &stream));
            return;
        }
        if matches!(probe, Ok(ProcessEnd::TooMuchOutput)) {
            capture_exhausted(run, true);
            return;
        }
    }

    stream.flush_pending(run);

    let connected = stream.wire == Wire::V2 || stream.legacy_explicit
        || (stream.legacy_started && !stream.ssh_pre_failed);
    match outcome {
        Ok(ProcessEnd::TooMuchOutput) => {
            capture_exhausted(run, connected);
            return;
        }
        Err(err) if !connected => {
            run.finish(Phase::CouldNotConnect, 1, &format!("could not start SSH: {err}"));
            return;
        }
        Ok(ProcessEnd::Exit(code)) if stream.wire != Wire::V2 && code != 255 => {
            if stream.shell_without_aiup {
                run.complete(if code == 0 { 1 } else { code }, "remote aiup is unavailable");
                return;
            }
            if code == 0
                && (stream.wire == Wire::Unknown
                    || (!stream.legacy_explicit && mode != "version" && !stream.legacy_started))
            {
                run.complete(1, "remote aiup exited without reporting a result");
                return;
            }
            run.complete(code, "");
            return;
        }
        _ if !connected => {
            if stream.shell_without_aiup {
                run.complete(1, "remote aiup is unavailable");
            } else {
                run.finish(Phase::CouldNotConnect, 255, "could not connect over SSH");
            }
            return;
        }
        _ => {}
    }

    run.line("SSH disconnected during the run; waiting to reconnect");
    let mut legacy_run_id = None;
    let mut latest_rejected = false;
    let disconnected_epoch = timeutil::unix_secs();
    let mut consecutive = 0usize;
    let mut total_attempts = 0usize;
    while consecutive < RECONNECT_BACKOFF.len() && total_attempts < MAX_TOTAL_RECONNECTS {
        let delay = RECONNECT_BACKOFF[consecutive];
        consecutive += 1;
        total_attempts += 1;
        run.change(|state| state.phase = Phase::Reconnecting);
        tokio::time::sleep(Duration::from_secs(delay)).await;
        if stream.wire == Wire::LegacyV1 {
            let result = probe_history(&run.host, &mut run.raw_seen, &mut latest_rejected).await;
            match result {
                Ok(HistoryProbe::History(history)) => {
                    if !mutates(mode) || opts.dry_run {
                        run.change(|state| state.reconnected = true);
                        run.complete(1, "reconnected; the remote command was interrupted");
                        return;
                    }
                    let Some(entry) = parse_history(&history) else {
                        continue;
                    };
                    if run.started_epoch.saturating_sub(entry.started) > HISTORY_CLOCK_SKEW
                        || entry.started > disconnected_epoch.saturating_add(HISTORY_CLOCK_SKEW)
                        || legacy_run_id.as_ref().is_some_and(|id: &String| id != &entry.run_id)
                    {
                        continue;
                    }
                    legacy_run_id = Some(entry.run_id);
                    match entry.status {
                        "complete" => {
                            legacy_progress(run, entry.summary, true);
                            let mut failed = false;
                            run.change(|state| {
                                state.reconnected = true;
                                failed = state.failed != 0;
                            });
                            run.complete(i32::from(failed), "recovered the latest v1 run from history");
                            return;
                        }
                        "interrupted" => {
                            legacy_progress(run, entry.summary, true);
                            run.change(|state| state.reconnected = true);
                            run.complete(1, entry.summary);
                            return;
                        }
                        _ => {}
                    }
                }
                Ok(HistoryProbe::TooMuchOutput) => {
                    capture_exhausted(run, true);
                    return;
                }
                _ => {}
            }
        } else {
            let words = vec![
                "attach".to_owned(), run.run_id.clone(), "--from-seq".to_owned(),
                stream.last_seq.to_string(), "--wait".to_owned(),
            ];
            let seq_before = stream.last_seq;
            stream.saw_v2_activity = false;
            let outcome = stream_remote(run, &mut stream, &words, true).await;
            if let Some(code) = stream.terminal {
                run.complete(code, post_drop_terminal_note(run, &stream));
                return;
            }
            match outcome {
                Ok(ProcessEnd::TooMuchOutput) => {
                    capture_exhausted(run, true);
                    return;
                }
                Ok(ProcessEnd::Exit(code))
                    if code != 0
                        && code != 255
                        && !(129..=192).contains(&code)
                        && !stream.ssh_diag_this_call =>
                {
                    let note = if run.breakaway_degraded {
                        "could not reattach after SSH disconnect (Windows job breakaway unavailable)"
                    } else {
                        "could not reattach to remote run"
                    };
                    run.complete(code, note);
                    return;
                }
                _ => {}
            }
            if stream.last_seq > seq_before || stream.saw_v2_activity {
                consecutive = 0;
                stream.last_attach_ssh_err = None;
            }
        }
    }
    let elapsed = duration_label(run.elapsed_secs());
    let note = if run.breakaway_degraded {
        format!("disconnected at {elapsed} (Windows job breakaway was unavailable; check: aiup fleet status)")
    } else {
        format!("disconnected at {elapsed} (run still active; check: aiup fleet status)")
    };
    run.finish(Phase::DisconnectedActive, 255, &note);
}

enum HistoryProbe {
    History(String),
    TooMuchOutput,
    Unreachable,
}

fn rejects_latest_option(lower: &str) -> bool {
    let Some((before, after)) = lower.split_once("--latest") else { return false };
    if after.starts_with(|ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')) {
        return false;
    }
    let mut words = before.trim_end_matches([' ', ':', '\'', '"', '`']).split_whitespace().rev();
    matches!(words.next(), Some("option" | "argument" | "flag"))
        && match words.next() {
            Some("unknown" | "unexpected" | "unrecognized" | "invalid" | "unsupported") => true,
            Some("such") => words.next() == Some("no"),
            _ => false,
        }
}

async fn probe_history(host: &str, raw_seen: &mut usize, latest_rejected: &mut bool) -> Result<HistoryProbe> {
    loop {
        let mut words = vec!["history".to_owned()];
        if !*latest_rejected { words.push("--latest".to_owned()); }
        let mut text = String::new();
        let mut rejects_latest = false;
        let mut full = false;
        let end = pump(ssh_command(host, &words)?, raw_seen, Some(Duration::from_secs(20)),
            |line, is_stderr| {
                let line = clean_line(&String::from_utf8_lossy(line));
                if ssh_diagnostic(&line) || line.trim().is_empty() { return; }
                if !*latest_rejected && line.contains("--latest") {
                    rejects_latest |= rejects_latest_option(&line.to_ascii_lowercase());
                }
                if !is_stderr && !full {
                    full = text.len() + line.len() >= 256 * 1024;
                    if !full {
                        text.push_str(&line);
                        text.push('\n');
                    }
                }
            },
        ).await?;
        match end {
            // The macOS v1 CLI treats --latest as a tool filter and exits successfully.
            // Its heading distinguishes this response from empty native history.
            ProcessEnd::Exit(0) if !*latest_rejected
                && text.lines().any(|line| line.trim() == "aiup · history")
                && text.lines().any(|line| line.trim() == "No matching saved runs.")
                && parse_history(&text).is_none() => *latest_rejected = true,
            ProcessEnd::Exit(0) if !text.is_empty() => return Ok(HistoryProbe::History(text)),
            ProcessEnd::Exit(1 | 2) if rejects_latest && !*latest_rejected => *latest_rejected = true,
            ProcessEnd::TooMuchOutput => return Ok(HistoryProbe::TooMuchOutput),
            _ => return Ok(HistoryProbe::Unreachable),
        }
    }
}

struct LegacyHistory<'a> {
    run_id: String,
    started: u64,
    status: &'a str,
    summary: &'a str,
}

fn parse_history(text: &str) -> Option<LegacyHistory<'_>> {
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let line = line.trim();
        if line.ends_with(LINE_CUT) { return None; }
        let split = line.find(char::is_whitespace).unwrap_or(line.len());
        let run_id = line[..split].strip_suffix(".log").unwrap_or(&line[..split]);
        if !run_id.starts_with("update-") {
            continue;
        }
        // Never skip an unidentifiable newest log and recover an older run instead.
        if !run_id.contains('.') { return None; }
        let started = timeutil::parse_run_id_epoch(run_id)?;
        let summary = match line[split..].trim() {
            "" => lines.next()?.trim(),
            summary => summary,
        };
        if summary.ends_with(LINE_CUT) { return None; }
        let status = summary.split(|ch: char| !ch.is_ascii_alphabetic()).next()?;
        let status = match status.to_ascii_lowercase().as_str() {
            "complete" | "completed" | "done" => {
                // Older reports can mark the run complete with tools still pending.
                let pending = legacy_metrics(summary)
                    .any(|(count, name)| count > 0 && name.eq_ignore_ascii_case("pending"));
                if pending { "interrupted" } else { "complete" }
            }
            "interrupted" | "failed" | "aborted" | "cancelled" | "incomplete" => "interrupted",
            "running" | "active" => "running",
            _ => "unknown",
        };
        return Some(LegacyHistory { run_id: run_id.to_owned(), started, status, summary });
    }
    None
}

async fn engine_run(
    ctx: &mut EngineContext, request: &RunRequest, run: &mut HostRun,
) -> Result<RunReport> {
    let paths = Arc::clone(&ctx.paths);
    let mut stream = None;
    let mut tick = tokio::time::interval(Duration::from_millis(150));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let update = run_update(ctx, request);
    tokio::pin!(update);
    let result = loop {
        tokio::select! {
            result = &mut update => break result,
            _ = tick.tick() => follow_local_spool(&paths, request, &mut stream, run),
        }
    };
    follow_local_spool(&paths, request, &mut stream, run);
    result
}

fn follow_local_spool(
    paths: &Paths, request: &RunRequest, stream: &mut Option<RunStream>, run: &mut HostRun,
) {
    if stream.is_none() {
        *stream = request.run_id.as_deref().and_then(|id| RunStream::open(paths, id).ok());
    }
    if let Some(stream) = stream {
        let _ = stream.read_available(|event| {
            run.event(&event, false);
            Ok(true)
        });
    }
}

fn finish_local(
    run: &mut HostRun, reports: &[RunReport], barrier_resolved: bool, error: Option<AiupError>,
) {
    run.change(|state| {
        let sudo_deferred = state.deferred_reasons.iter().any(|reason| reason == "sudo password");
        state.updated = 0;
        state.warnings = 0;
        state.failed = 0;
        state.deferred = 0;
        state.deferred_reasons.clear();
        for report in reports {
            let count = |result| report.counts.get(result).copied().unwrap_or(0);
            state.updated += count("updated") + count("installed") + count("self-updated");
            state.failed += count("failed") + count("cancelled");
            state.warnings += report.tools.iter().filter(|tool| tool.warning).count();
            state.deferred += count("deferred");
            if report.reboot.as_ref().is_some_and(|reboot| reboot.needed) {
                state.reboot_needed = true;
            }
            for tool in report.tools.iter().filter(|tool| tool.result == "deferred") {
                if barrier_resolved && tool.note == TRANSPORT_DEFERRED {
                    state.deferred = state.deferred.saturating_sub(1);
                } else {
                    push_reason(state, &tool.note);
                }
            }
        }
        if sudo_deferred && state.deferred > 0 {
            push_reason(state, "sudo password");
        }
    });
    if let Some(error) = error {
        run.complete(error.exit_code(), &error.to_string());
    } else {
        let code = if reports.iter().any(|report| report.interrupted) {
            130
        } else {
            reports.iter().map(|report| report.exit_code).find(|&code| code != 0).unwrap_or(0)
        };
        run.complete(code, "");
    }
}

async fn run_local(
    mut ctx: EngineContext, opts: &FleetOptions, mode: &str, mut run: HostRun,
    mut remote_barrier: oneshot::Receiver<()>,
) {
    run.change(|state| state.phase = Phase::Running);
    if !mutates(mode) {
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(err) => { run.complete(1, &err.to_string()); return; }
        };
        let mut command = Command::new(exe);
        command.args(fleet_words(opts, mode, false)).env("NO_COLOR", "1");
        restore_original_path(&mut command);
        let mut seen = 0;
        match pump(command, &mut seen, None,
            |line, _| run.line(&String::from_utf8_lossy(line))).await
        {
            Ok(ProcessEnd::Exit(code)) => run.complete(code, ""),
            Ok(ProcessEnd::TooMuchOutput) => capture_exhausted(&mut run, false),
            Ok(ProcessEnd::TimedOut) => run.complete(1, "local command timed out"),
            Err(err) => run.complete(1, &err.to_string()),
        }
        return;
    }

    let _coordinator_lock = (!ctx.provider_ctx.dry_run)
        .then(|| acquire_coordinator_lock(&ctx.paths, &run.run_id))
        .flatten();
    let remotes_running = !matches!(remote_barrier.try_recv(), Ok(()));
    ctx.provider_ctx.fleet_coordinator = remotes_running;
    ctx.provider_ctx.interactive = false;
    let saved_targets = match mode {
        "resume" => Some(history::resume_targets(&ctx.paths)),
        "retry" => Some(history::retry_targets(&ctx.paths)),
        _ => None,
    };
    let tools = match saved_targets {
        Some(Ok(tools)) if tools.is_empty() => {
            run.complete(0, "no unfinished or failed tools in saved runs");
            return;
        }
        Some(Ok(tools)) => tools,
        Some(Err(err)) => {
            run.complete(err.exit_code(), &err.to_string());
            return;
        }
        None => Vec::new(),
    };
    let request = RunRequest {
        mode: mode.to_owned(),
        tools,
        no_install: mode != "retry" || opts.passthrough_args.iter().any(|arg| arg == "--no-install"),
        yes: opts.yes,
        show_unchanged: opts.show_unchanged,
        // The run ID enables spooling. Leave stdout to the fleet renderer.
        run_id: Some(run.run_id.clone()),
        defer_transport_last: true,
        ..RunRequest::default()
    };
    let first = engine_run(&mut ctx, &request, &mut run).await;
    let mut reports = Vec::new();
    let mut error = None;
    let mut barrier_resolved = false;
    match first {
        Ok(report) => {
            let mut deferred: Vec<_> = report.tools.iter()
                .filter(|tool| tool.result == "deferred" && tool.note == TRANSPORT_DEFERRED)
                .map(|tool| tool.tool.clone()).collect();
            deferred.sort_unstable();
            deferred.dedup();
            let interrupted = report.interrupted;
            reports.push(report);
            if !deferred.is_empty() && !interrupted {
                run.line("waiting for remote runs before updating Tailscale");
                run.pause_timer();
                run.change(|state| {
                    state.phase = Phase::Waiting;
                    state.current_tool = "waiting for remotes (tailscale)".into();
                });
                if remote_barrier.await.is_ok() {
                    run.resume_timer();
                    run.change(|state| {
                        state.phase = Phase::Running;
                        state.current_tool.clear();
                    });
                    run.line("remote sessions ended; continuing the Tailscale update");
                    ctx.provider_ctx.fleet_coordinator = false;
                    let followup_id = timeutil::new_uuid_v4();
                    run.begin_followup(&followup_id);
                    let followup = RunRequest {
                        mode: "only".to_owned(),
                        tools: deferred,
                        run_id: Some(followup_id),
                        defer_transport_last: false,
                        ..request
                    };
                    match engine_run(&mut ctx, &followup, &mut run).await {
                        Ok(report) => {
                            reports.push(report);
                            barrier_resolved = true;
                        }
                        Err(err) => error = Some(err),
                    }
                }
            }
        }
        Err(err) => error = Some(err),
    }
    finish_local(&mut run, &reports, barrier_resolved, error);
}

fn phase_text(phase: Phase) -> &'static str {
    match phase {
        Phase::Connecting => "connecting",
        Phase::Running => "running",
        Phase::Waiting => "waiting",
        Phase::Reconnecting => "reconnecting",
        Phase::Done => "done",
        Phase::Failed => "failed",
        Phase::CouldNotConnect => "could not connect over SSH",
        Phase::DisconnectedActive => "disconnected while run was active",
    }
}

fn duration_label(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}h{:02}m{:02}s", secs / 3600, secs / 60 % 60, secs % 60)
    } else if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

fn summary(paths: &Paths, states: &[FleetHostState]) -> i32 {
    let done = states.iter().filter(|state| state.phase == Phase::Done).count();
    display_line(&format!("aiup fleet: {} computers, {done} done, {} incomplete",
        states.len(), states.len() - done));
    let host_width = states.iter().map(|state| state.host.len()).max().unwrap_or(0);
    let descriptions: Vec<_> = states.iter().map(|state| {
        let mut description = phase_text(state.phase).to_owned();
        if state.reconnected {
            description.push_str(" (reconnected)");
        }
        if state.deferred_reasons.iter().any(|reason| reason.to_ascii_lowercase().contains("sudo")) {
            description.push_str(", deferred: sudo password");
        } else if state.deferred > 0 {
            description.push_str(&format!(", {} deferred", state.deferred));
        }
        if state.reboot_needed {
            description.push_str(", reboot needed");
        }
        if matches!(state.phase, Phase::DisconnectedActive | Phase::Failed)
            && !state.summary_note.is_empty()
        {
            description.push_str(&format!(" ({})", state.summary_note));
        }
        description
    }).collect();
    let description_width = descriptions.iter().map(String::len).max().unwrap_or(0);
    for (state, description) in states.iter().zip(&descriptions) {
        let local = if state.is_local { " (this computer)" } else { "" };
        display_line(&format!("  {:host_width$}  {:description_width$}  {}{local}",
            state.host, description, duration_label(state.elapsed_secs)));
    }
    display_line(&format!("Full output: {}", clean_line(&paths.fleet_dir.display().to_string())));
    i32::from(done != states.len())
}

pub async fn run_fleet(
    ctx: &mut EngineContext, opts: &FleetOptions, state_tx: Option<watch::Sender<Vec<FleetHostState>>>,
) -> Result<i32> {
    let mode = if opts.subcommand.is_empty() { "update" } else { opts.subcommand.as_str() };
    if !matches!(mode, "update" | "check" | "plan" | "doctor" | "attention" | "resume" | "retry" | "version") {
        return Err(AiupError::Usage("unknown fleet run command".to_owned()));
    }
    let paths = Arc::clone(&ctx.paths);
    let targets = super::targets(&ctx.config, &paths, &opts.only, &opts.exclude).await?;
    if targets.is_empty() {
        return Err(AiupError::Usage("no fleet hosts match the filters".to_owned()));
    }
    let has_local = targets.iter().any(|target| target.is_local);
    if targets.iter().any(|target| !target.is_local) {
        for word in fleet_words(opts, mode, false) {
            remote_word(&word)?;
        }
    }
    Paths::ensure_private_dir(&paths.fleet_dir)?;

    let keepalive = if has_local && mutates(mode) && !opts.dry_run && !ctx.provider_ctx.dry_run {
        Some(platform::SudoKeepalive::start(
            opts.no_sudo || ctx.provider_ctx.no_sudo || ctx.prefs.sudo == "never",
            platform::term::is_tty_stdin() && platform::term::is_tty_stderr(),
        ).await?)
    } else {
        None
    };
    let sudo_ticket = keepalive.as_ref().is_some_and(platform::SudoKeepalive::authenticated);
    let mut local_ctx = ctx.clone();
    local_ctx.provider_ctx.dry_run |= opts.dry_run;
    local_ctx.provider_ctx.force |= opts.force;
    local_ctx.provider_ctx.refresh |= opts.refresh;
    local_ctx.provider_ctx.no_sudo |= opts.no_sudo;
    if let Some(seconds) = opts.passthrough_args.iter().rev().find_map(|arg| {
        arg.strip_prefix("--heartbeat-seconds=")?.parse::<u64>().ok().filter(|&seconds| seconds > 0)
    }) {
        Arc::make_mut(&mut local_ctx.config).heartbeat_seconds = seconds;
        local_ctx.provider_ctx.config = Arc::clone(&local_ctx.config);
    }
    let reporter = Arc::new(Reporter::new(targets, state_tx, opts.plain));
    let _flusher = (!reporter.plain).then(|| {
        let reporter = Arc::clone(&reporter);
        AbortOnDrop(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(90));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                reporter.publish_if_due();
            }
        }))
    });
    let states = reporter.snapshot();
    let mut local = None;
    let mut remotes = JoinSet::new();
    let log_dry_run = opts.dry_run || ctx.provider_ctx.dry_run;
    for (index, state) in states.into_iter().enumerate() {
        let is_local = state.is_local;
        let mut run = HostRun::new(&paths, Arc::clone(&reporter), index, state, mode, log_dry_run);
        if is_local {
            local = Some(run);
        } else {
            let opts = (*opts).clone();
            let mode = mode.to_owned();
            remotes.spawn(async move { run_remote(&mut run, &opts, &mode).await });
        }
    }
    let (barrier_tx, barrier_rx) = oneshot::channel();
    let finished = async {
        let remote_work = async {
            while let Some(result) = remotes.join_next().await {
                result.map_err(|err| AiupError::Other(format!("fleet host task stopped: {err}")))?;
            }
            let _ = barrier_tx.send(());
            Ok(())
        };
        let local_work = async {
            if let Some(run) = local {
                COORDINATOR_SUDO_TICKET
                    .scope(sudo_ticket, run_local(local_ctx, opts, mode, run, barrier_rx)).await;
            }
        };
        let (result, ()) = tokio::join!(remote_work, local_work);
        result
    };
    let result = tokio::select! {
        result = finished => result,
        _ = tokio::signal::ctrl_c() => Err(AiupError::Interrupted),
    };
    drop(remotes);
    if let Some(keepalive) = keepalive {
        keepalive.stop().await;
    }
    result?;
    reporter.publish_now();
    let states = reporter.snapshot();
    if reporter.plain {
        Ok(summary(&paths, &states))
    } else {
        Ok(i32::from(states.iter().any(|state| state.phase != Phase::Done)))
    }
}

struct SavedFleetLog {
    id: String,
    followup_id: Option<String>,
    result: Option<String>,
}

fn parse_followup_line(line: &str) -> Option<String> {
    let candidate = line.strip_prefix(RUN_FOLLOWUP)?.trim();
    super::validate_run_id(candidate).ok()?;
    Some(candidate.to_owned())
}

fn saved_fleet_log(paths: &Paths, host: &str, is_local: bool) -> Result<SavedFleetLog> {
    let mut file = open_regular(&log_path(paths, host))?;
    let mut reader = BufReader::new(&mut file);
    let mut header = String::new();
    let header_len = (&mut reader).take(MAX_LINE as u64).read_line(&mut header)? as u64;
    let id = header.trim_end().strip_prefix(RUN_HEADER)
        .ok_or_else(|| AiupError::Other("fleet log has no run ID".to_owned()))?;
    super::validate_run_id(id)?;
    drop(reader);

    let end = file.seek(SeekFrom::End(0))?;
    let tail_window = (MAX_LINE * 2) as u64;
    let tail_start = end.saturating_sub(tail_window);
    let seek_start = tail_start.saturating_sub(1);
    file.seek(SeekFrom::Start(seek_start))?;
    let mut tail = Vec::new();
    (&mut file).take(end.saturating_sub(seek_start)).read_to_end(&mut tail)?;
    let tail_slice = if tail_start > 0 {
        match tail.iter().position(|&byte| byte == b'\n') {
            Some(pos) => &tail[pos + 1..],
            None => &[],
        }
    } else {
        &tail[..]
    };
    let tail_text = String::from_utf8_lossy(tail_slice);
    let mut followup_id = tail_text.lines().rev().find_map(parse_followup_line);
    let result = tail_text.lines().last()
        .and_then(|line| line.strip_prefix(RUN_RESULT))
        .filter(|phase| ["done", "failed", "could not connect over SSH", "disconnected while run was active"].contains(phase))
        .map(str::to_owned);

    // Only the local coordinator can append a separate Tailscale pass.
    if is_local && result.is_none() && followup_id.is_none() && tail_start > 0 {
        let scan_start = end.saturating_sub(MAX_LOG_BYTES as u64).max(header_len);
        let partial = scan_start > header_len;
        let read_start = if partial { scan_start.saturating_sub(1) } else { scan_start };
        file.seek(SeekFrom::Start(read_start))?;
        let mut frame = Frame::default();
        let mut buffer = [0u8; 8192];
        let mut remaining = end.saturating_sub(read_start) as usize;
        let mut need_newline = partial;
        let mut check_line = |line: &[u8]| {
            if let Ok(text) = std::str::from_utf8(line) {
                if let Some(found) = parse_followup_line(text) {
                    followup_id = Some(found);
                }
            }
        };
        while remaining != 0 {
            let limit = remaining.min(buffer.len());
            let n = file.read(&mut buffer[..limit])?;
            if n == 0 {
                break;
            }
            remaining -= n;
            let slice = if need_newline {
                if let Some(pos) = buffer[..n].iter().position(|&byte| byte == b'\n') {
                    need_newline = false;
                    &buffer[pos + 1..n]
                } else {
                    continue;
                }
            } else {
                &buffer[..n]
            };
            frame.feed(slice, &mut check_line);
        }
        frame.finish(&mut check_line);
    }

    Ok(SavedFleetLog { id: id.to_owned(), followup_id, result })
}

async fn remote_status(host: &str, saved: Option<&SavedFleetLog>) -> String {
    let mut seen = 0;
    if let Some(saved) = saved {
        let words = ["attach".to_owned(), saved.id.clone()];
        if let Ok(command) = ssh_command(host, &words) {
            let mut latest = None;
            let mut terminal = None;
            let result = pump(command, &mut seen, Some(Duration::from_secs(20)), |line, is_stderr| {
                if is_stderr || terminal.is_some() {
                    return;
                }
                if let Ok(event) = serde_json::from_slice::<FleetEvent>(line) {
                    if event.is_valid_for(&saved.id) && latest.as_ref().is_none_or(|seq| event.seq > *seq) {
                        latest = Some(event.seq);
                        if event.is_terminal() {
                            terminal = Some(event);
                        }
                    }
                }
            }).await;
            if let Some(event) = terminal {
                let status = if event.terminal_code() == 0 { "done" } else { "failed" };
                let mut result = format!("{status} ({})", saved.id);
                if event.event_type == "run_aborted" {
                    if let Some(note) = event.message.as_deref().map(clean_line).filter(|msg| !msg.is_empty()) {
                        result.push_str(&format!(": {note}"));
                    }
                }
                if event.reboot_needed == Some(true) {
                    result.push_str(", reboot needed");
                }
                if let Some(deferred) = event.deferred.filter(|&count| count != 0) {
                    result.push_str(&format!(", {deferred} deferred"));
                }
                return result;
            }
            if matches!(result, Ok(ProcessEnd::Exit(0))) && latest.is_some() {
                return format!("summary pending ({})", saved.id);
            }
        }
    }
    let mut latest_rejected = false;
    if let Ok(HistoryProbe::History(text)) = probe_history(host, &mut seen, &mut latest_rejected).await {
        if let Some(entry) = parse_history(&text) {
            let history = format!("latest history {} ({})", clean_line(entry.summary), entry.run_id);
            if let Some(saved) = saved {
                let result = saved.result.as_deref().unwrap_or("result unavailable");
                return format!("last fleet result: {result} ({}), {history}", saved.id);
            }
            return history;
        }
    }
    saved.and_then(|saved| saved.result.as_ref().map(|result|
        format!("last fleet result: {result} ({})", saved.id)))
        .unwrap_or_else(|| "no run result available".to_owned())
}

pub async fn fleet_status(cfg: &Config, paths: &Paths, only: &[String], exclude: &[String]) -> Result<String> {
    let targets = super::targets(cfg, paths, only, exclude).await?;
    if targets.is_empty() {
        return Ok("No fleet hosts match the filters.\n".to_owned());
    }
    let mut statuses = vec![(String::new(), String::new()); targets.len()];
    let mut probes = JoinSet::new();
    for (index, target) in targets.into_iter().enumerate() {
        let saved = saved_fleet_log(paths, &target.host, target.is_local).ok();
        if target.is_local {
            let status = saved.map(|saved| {
                if let Some(result) = saved.result {
                    format!("{result} ({})", saved.id)
                } else if coordinator_lock_held(paths, &saved.id) {
                    let active_id = saved.followup_id.as_deref().unwrap_or(&saved.id);
                    format!("running ({active_id})")
                } else if let Some(followup_id) = saved.followup_id.as_deref() {
                    if let Ok(meta) = saved_run(paths, followup_id) {
                        if meta.finished_ms.is_none() && worker_alive(paths, followup_id, &meta) {
                            format!("running ({followup_id})")
                        } else {
                            format!("final fleet result unavailable ({})", saved.id)
                        }
                    } else {
                        format!("final fleet result unavailable ({})", saved.id)
                    }
                } else if let Ok(meta) = saved_run(paths, &saved.id) {
                    if meta.finished_ms.is_none() && worker_alive(paths, &saved.id, &meta) {
                        format!("running ({})", saved.id)
                    } else {
                        format!("final fleet result unavailable ({})", saved.id)
                    }
                } else {
                    format!("final fleet result unavailable ({})", saved.id)
                }
            }).unwrap_or_else(|| "no saved fleet run".to_owned());
            statuses[index] = (target.host, format!("{status}, this computer"));
        } else {
            probes.spawn(async move {
                let status = remote_status(&target.host, saved.as_ref()).await;
                (index, target.host, status)
            });
        }
    }
    while let Some(result) = probes.join_next().await {
        let (index, host, status) =
            result.map_err(|err| AiupError::Other(format!("fleet status task stopped: {err}")))?;
        statuses[index] = (host, status);
    }
    let width = statuses.iter().map(|(host, _)| host.len()).max().unwrap_or(0);
    let mut text = String::new();
    for (host, status) in statuses {
        text.push_str(&format!("  {host:width$}  {status}\n"));
    }
    Ok(text)
}

fn open_host_log(paths: &Paths, host: &str) -> Result<Option<File>> {
    let stem = log_stem(host);
    let mut candidates = Vec::with_capacity(1 + READONLY_LOG_SUFFIXES.len());
    candidates.push(log_path(paths, host));
    for suffix in READONLY_LOG_SUFFIXES {
        candidates.push(paths.fleet_dir.join(format!("{stem}-{suffix}.log")));
    }
    let mut regular: Vec<(std::time::SystemTime, usize, PathBuf)> = Vec::new();
    for (order, candidate) in candidates.into_iter().enumerate() {
        let meta = match fs::symlink_metadata(&candidate) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        if !meta.is_file() || is_link(&meta) {
            continue;
        }
        let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        regular.push((mtime, order, candidate));
    }
    regular.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for (_, _, path) in regular {
        match open_regular(&path) {
            Ok(file) => return Ok(Some(file)),
            Err(AiupError::Io(err)) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}

pub async fn fleet_tail(cfg: &Config, paths: &Paths, host: &str) -> Result<i32> {
    let host = host.trim();
    super::check_host(host)?;
    let mut file = match open_host_log(paths, host)? {
        Some(file) => file,
        None => {
            let mut found = None;
            for candidate in super::resolve_local_hosts(cfg, paths, host).await? {
                if candidate.eq_ignore_ascii_case(host) {
                    continue;
                }
                if let Some(file) = open_host_log(paths, &candidate)? {
                    found = Some(file);
                    break;
                }
            }
            found.ok_or_else(|| AiupError::Other(format!("no saved fleet log for {host}")))?
        }
    };
    let end = file.seek(SeekFrom::End(0))?.min(MAX_LOG_BYTES as u64);
    let start = end.saturating_sub((MAX_LINE * (LOG_LINE_LIMIT + 1)) as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut frame = Frame::default();
    let mut buffer = [0; 4096];
    let mut remaining = (end - start) as usize;
    let mut lines = VecDeque::new();
    let mut partial = start > 0;
    let mut remember = |line: &[u8]| {
        if partial {
            partial = false;
            return;
        }
        if lines.len() == LOG_LINE_LIMIT {
            let _ = lines.pop_front();
        }
        lines.push_back(clean_line(&String::from_utf8_lossy(line)));
    };
    while remaining != 0 {
        let limit = remaining.min(buffer.len());
        let n = file.read(&mut buffer[..limit])?;
        if n == 0 { break; }
        frame.feed(&buffer[..n], &mut remember);
        remaining -= n;
    }
    frame.finish(&mut remember);
    for line in lines {
        display_line(&line);
    }
    Ok(0)
}
