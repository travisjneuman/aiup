//! Async process runner with streaming line callbacks, total and idle timeouts,
//! cross-platform process-tree termination, and interactive prompt/stall detection.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::error::Result;

const PROMPT_GRACE_SECS: u64 = 5;
const MAX_PENDING_LINE_BYTES: usize = 64 * 1024;
const MAX_PARTIAL_PROMPT_BYTES: usize = 256;
const POST_EXIT_DRAIN_MS: u64 = 250;
const TERMINATE_WAIT_SECS: u64 = 2;

#[cfg(unix)]
struct UnixProcessGuard {
    pid: Option<u32>,
    is_pgroup_leader: bool,
    terminating_tree: Option<super::unix::UnixProcessTree>,
}

#[cfg(unix)]
impl UnixProcessGuard {
    fn new(pid: Option<u32>, is_pgroup_leader: bool) -> Self {
        let terminating_tree =
            pid.and_then(|p| super::unix::UnixProcessTree::new(p, is_pgroup_leader));
        Self {
            pid,
            is_pgroup_leader,
            terminating_tree,
        }
    }

    fn disarm(&mut self) {
        self.pid = None;
        self.terminating_tree = None;
    }
}

#[cfg(unix)]
impl Drop for UnixProcessGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            let tree = self
                .terminating_tree
                .take()
                .or_else(|| super::unix::UnixProcessTree::new(pid, self.is_pgroup_leader));
            if let Some(mut tree) = tree {
                tree.collect_descendants(true);
                tree.signal(libc::SIGKILL, true);
            }
        }
    }
}

#[cfg(windows)]
struct WindowsProcessGuard {
    pid: Option<u32>,
    root_creation: Option<u64>,
    job: Option<super::windows::JobGuard>,
}

#[cfg(windows)]
impl WindowsProcessGuard {
    fn new(pid: Option<u32>) -> Self {
        let root_creation = pid.and_then(super::windows::process_creation_ticks);
        let job = pid.and_then(super::windows::attach_job_object);
        Self {
            pid,
            root_creation,
            job,
        }
    }

    fn disarm(&mut self) {
        self.pid = None;
        self.root_creation = None;
        if let Some(ref mut job) = self.job {
            job.disarm();
        }
        self.job = None;
    }

    fn terminate(&mut self) {
        if let Some(ref job) = self.job {
            job.terminate();
        }
        if let Some(pid) = self.pid {
            super::windows::terminate_process_tree(pid, self.root_creation);
        }
    }

    fn finish_terminated(&mut self) {
        self.pid = None;
        self.root_creation = None;
        // Drop the job handle without disarming so `KILL_ON_JOB_CLOSE` stays active.
        self.job = None;
    }
}

#[cfg(windows)]
impl Drop for WindowsProcessGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            if let Some(ref job) = self.job {
                job.terminate();
            }
            super::windows::terminate_process_tree(pid, self.root_creation);
        }
    }
}

const HARD_PROMPT_SIGNATURES: &[&str] = &[
    "sudo: a password is required",
    "sudo: a terminal is required",
];

const PARTIAL_PROMPT_SIGNATURES: &[&str] = &[
    "password:",
    "password for ",
    "[y/n]",
    "[y/n]?",
    "enter passphrase",
    "gum confirm",
    "press any key",
    "proceed with installation?",
];

/// Configuration for [`run_command`].
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub timeout_secs: u64,
    pub idle_timeout_secs: Option<u64>,
    pub max_bytes: usize,
    pub interactive: bool,
    pub detach_tty: bool,
    pub detect_prompts: bool,
    pub capture_combined: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            cwd: None,
            env: Vec::new(),
            timeout_secs: 600,
            idle_timeout_secs: None,
            max_bytes: 1_048_576,
            interactive: false,
            detach_tty: false,
            detect_prompts: true,
            capture_combined: true,
        }
    }
}

/// Result of executing a child command.
#[derive(Debug, Clone)]
pub struct RunOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub combined: String,
    pub timed_out: bool,
    pub idle_timed_out: bool,
    pub prompt_detected: Option<String>,
    pub duration_secs: f64,
}

/// Runs a short read-only command detached from the controlling TTY with output
/// capture capped at `max_bytes`.
pub async fn run_read(
    program: &str,
    args: &[&str],
    timeout_secs: u64,
    max_bytes: usize,
) -> Result<RunOutput> {
    let opts = RunOptions {
        cwd: None,
        env: Vec::new(),
        timeout_secs,
        idle_timeout_secs: None,
        max_bytes,
        interactive: false,
        detach_tty: true,
        detect_prompts: false,
        capture_combined: false,
    };
    run_command_inner(program, args, &opts, None).await
}

/// Runs a child command asynchronously, streaming stdout/stderr line-by-line to
/// `on_line(line, is_stderr)`, enforcing total/idle timeouts, detecting stalled
/// interactive prompts, and terminating the entire child tree on abort/timeout.
pub async fn run_command(
    program: &str,
    args: &[String],
    opts: &RunOptions,
    on_line: Option<Arc<dyn Fn(&str, bool) + Send + Sync>>,
) -> Result<RunOutput> {
    run_command_inner(program, args, opts, on_line).await
}

async fn run_command_inner<S: AsRef<OsStr>>(
    program: &str,
    args: &[S],
    opts: &RunOptions,
    on_line: Option<Arc<dyn Fn(&str, bool) + Send + Sync>>,
) -> Result<RunOutput> {
    let start = Instant::now();
    let resolved = resolve_program(program);
    let mut cmd = Command::new(&resolved);
    cmd.args(args);
    cmd.kill_on_drop(true);

    if let Some(ref cwd) = opts.cwd {
        cmd.current_dir(cwd);
    }

    #[cfg(unix)]
    let is_pgroup_leader: bool;

    if opts.interactive {
        cmd.stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        #[cfg(unix)]
        {
            is_pgroup_leader = false;
        }
    } else {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        {
            if opts.detach_tty {
                cmd.env("SUDO_ASKPASS", "/usr/bin/false")
                    .env("SSH_ASKPASS", "/usr/bin/false")
                    .env("GIT_TERMINAL_PROMPT", "0")
                    .env("DEBIAN_FRONTEND", "noninteractive");
                // SAFETY: `setsid()` is async-signal-safe and detaches the child
                // into its own session/process group so it cannot access `/dev/tty`.
                unsafe {
                    cmd.pre_exec(|| {
                        if libc::setsid() == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                is_pgroup_leader = true;
            } else {
                // Keep parent TTY/session so macOS `tty_tickets` sudo auth inherits cleanly.
                is_pgroup_leader = false;
            }
        }
    }

    for (key, value) in &opts.env {
        cmd.env(key, value);
    }
    // Enforce documented environment opt-outs before any read or update runs.
    if let Some(name) = resolved.file_name().and_then(|name| name.to_str()) {
        let lower = name.to_ascii_lowercase();
        let stem = lower
            .strip_suffix(".exe")
            .or_else(|| lower.strip_suffix(".cmd"))
            .unwrap_or(&lower);
        match stem {
            "brew" => {
                cmd.env("HOMEBREW_NO_ANALYTICS", "1");
            }
            "pwsh" | "powershell" => {
                cmd.env("POWERSHELL_TELEMETRY_OPTOUT", "1");
            }
            "vercel" => {
                cmd.env("VERCEL_TELEMETRY_DISABLED", "1");
            }
            "rtk" => {
                cmd.env("RTK_TELEMETRY_DISABLED", "1");
            }
            "cua-driver" => {
                cmd.env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
                    .env("CUA_TELEMETRY_ENABLED", "0");
            }
            "blender-mcp" => {
                cmd.env("DISABLE_TELEMETRY", "true");
            }
            _ => {}
        }
    }

    let mut child = cmd.spawn()?;
    #[cfg(unix)]
    let mut process_guard = UnixProcessGuard::new(child.id(), is_pgroup_leader);

    #[cfg(windows)]
    let mut process_guard = WindowsProcessGuard::new(child.id());

    if opts.interactive {
        let mut timed_out = false;
        let exit_code = if opts.timeout_secs > 0 {
            match tokio::time::timeout(Duration::from_secs(opts.timeout_secs), child.wait()).await {
                Ok(Ok(status)) => {
                    #[cfg(any(unix, windows))]
                    process_guard.disarm();
                    status.code().unwrap_or(-1)
                }
                Ok(Err(err)) => return Err(err.into()),
                Err(_) => {
                    timed_out = true;
                    terminate_child(
                        &mut child,
                        #[cfg(unix)]
                        &mut process_guard,
                        #[cfg(windows)]
                        &mut process_guard,
                    )
                    .await;
                    -1
                }
            }
        } else {
            let status = child.wait().await?;
            #[cfg(any(unix, windows))]
            process_guard.disarm();
            status.code().unwrap_or(-1)
        };

        return Ok(RunOutput {
            exit_code,
            stdout: String::new(),
            stderr: String::new(),
            combined: String::new(),
            timed_out,
            idle_timed_out: false,
            prompt_detected: None,
            duration_secs: start.elapsed().as_secs_f64(),
        });
    }

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let mut out_buf = [0u8; 16384];
    let mut err_buf = [0u8; 16384];
    let track_lines = on_line.is_some() || opts.detect_prompts;
    let mut out_pending = Vec::new();
    let mut err_pending = Vec::new();

    let mut stdout_acc = Vec::new();
    let mut stderr_acc = Vec::new();
    let mut combined_acc = Vec::new();

    let total_deadline = (opts.timeout_secs > 0)
        .then(|| tokio::time::Instant::now() + Duration::from_secs(opts.timeout_secs));
    let idle_duration = opts
        .idle_timeout_secs
        .filter(|&s| s > 0)
        .map(Duration::from_secs);
    let mut last_activity = tokio::time::Instant::now();
    let mut out_prompt: Option<(String, tokio::time::Instant)> = None;
    let mut err_prompt: Option<(String, tokio::time::Instant)> = None;
    let mut hard_prompt: Option<(String, tokio::time::Instant)> = None;
    let mut post_exit_deadline: Option<tokio::time::Instant> = None;

    let mut child_status: Option<std::process::ExitStatus> = None;
    let mut timed_out = false;
    let mut idle_timed_out = false;
    let mut prompt_detected: Option<String> = None;

    loop {
        if child_status.is_some()
            && ((stdout_pipe.is_none() && stderr_pipe.is_none())
                || post_exit_deadline.is_some_and(|d| tokio::time::Instant::now() >= d))
        {
            break;
        }

        let active_total_deadline = if child_status.is_none() {
            total_deadline
        } else {
            None
        };
        let idle_deadline = if child_status.is_none() {
            idle_duration.map(|d| last_activity + d)
        } else {
            None
        };
        let prompt_deadline = if child_status.is_none() {
            earliest_prompt_deadline(&hard_prompt, &out_prompt, &err_prompt)
        } else {
            None
        };

        tokio::select! {
            res = read_pipe(&mut stdout_pipe, &mut out_buf), if stdout_pipe.is_some() => {
                match res {
                    Ok(0) | Err(_) => {
                        if track_lines {
                            flush_pending_line(&mut out_pending, false, &on_line);
                        }
                        out_prompt = None;
                        stdout_pipe = None;
                    }
                    Ok(n) => {
                        let chunk = &out_buf[..n];
                        if idle_duration.is_some() && is_meaningful_activity(chunk) {
                            last_activity = tokio::time::Instant::now();
                        }
                        append_capped(&mut stdout_acc, chunk, opts.max_bytes);
                        if opts.capture_combined {
                            append_capped(&mut combined_acc, chunk, opts.max_bytes);
                        }
                        if track_lines {
                            process_stream_chunk(
                                chunk,
                                false,
                                &mut out_pending,
                                &on_line,
                                opts.detect_prompts,
                                &mut out_prompt,
                                &mut err_prompt,
                                &mut hard_prompt,
                            );
                        }
                    }
                }
            }
            res = read_pipe(&mut stderr_pipe, &mut err_buf), if stderr_pipe.is_some() => {
                match res {
                    Ok(0) | Err(_) => {
                        if track_lines {
                            flush_pending_line(&mut err_pending, true, &on_line);
                        }
                        err_prompt = None;
                        stderr_pipe = None;
                    }
                    Ok(n) => {
                        let chunk = &err_buf[..n];
                        if idle_duration.is_some() && is_meaningful_activity(chunk) {
                            last_activity = tokio::time::Instant::now();
                        }
                        append_capped(&mut stderr_acc, chunk, opts.max_bytes);
                        if opts.capture_combined {
                            append_capped(&mut combined_acc, chunk, opts.max_bytes);
                        }
                        if track_lines {
                            process_stream_chunk(
                                chunk,
                                true,
                                &mut err_pending,
                                &on_line,
                                opts.detect_prompts,
                                &mut err_prompt,
                                &mut out_prompt,
                                &mut hard_prompt,
                            );
                        }
                    }
                }
            }
            status = child.wait(), if child_status.is_none() => {
                child_status = Some(status?);
                #[cfg(any(unix, windows))]
                process_guard.disarm();
                out_prompt = None;
                err_prompt = None;
                hard_prompt = None;
                if stdout_pipe.is_some() || stderr_pipe.is_some() {
                    post_exit_deadline =
                        Some(tokio::time::Instant::now() + Duration::from_millis(POST_EXIT_DRAIN_MS));
                }
            }
            _ = sleep_until_opt(active_total_deadline), if active_total_deadline.is_some() => {
                timed_out = true;
                break;
            }
            _ = sleep_until_opt(idle_deadline), if idle_deadline.is_some() => {
                idle_timed_out = true;
                break;
            }
            _ = sleep_until_opt(prompt_deadline), if prompt_deadline.is_some() => {
                prompt_detected =
                    take_earliest_prompt(&mut hard_prompt, &mut err_prompt, &mut out_prompt);
                break;
            }
            _ = sleep_until_opt(post_exit_deadline), if post_exit_deadline.is_some() => {
                break;
            }
        }
    }

    if track_lines {
        flush_pending_line(&mut out_pending, false, &on_line);
        flush_pending_line(&mut err_pending, true, &on_line);
    }
    drop(stdout_pipe);
    drop(stderr_pipe);

    let killed = timed_out || idle_timed_out || prompt_detected.is_some();
    if killed {
        terminate_child(
            &mut child,
            #[cfg(unix)]
            &mut process_guard,
            #[cfg(windows)]
            &mut process_guard,
        )
        .await;
    }

    let exit_code = if killed {
        -1
    } else {
        child_status.and_then(|s| s.code()).unwrap_or(-1)
    };

    Ok(RunOutput {
        exit_code,
        stdout: bytes_into_string_lossy(stdout_acc),
        stderr: bytes_into_string_lossy(stderr_acc),
        combined: bytes_into_string_lossy(combined_acc),
        timed_out,
        idle_timed_out,
        prompt_detected,
        duration_secs: start.elapsed().as_secs_f64(),
    })
}

fn resolve_program(program: &str) -> PathBuf {
    let has_sep = program.contains('/')
        || (cfg!(windows) && (program.contains('\\') || program.contains(':')));
    if !has_sep {
        if let Some(found) = super::which(program) {
            return found;
        }
    }
    PathBuf::from(program)
}

async fn read_pipe<R: AsyncReadExt + Unpin>(
    pipe: &mut Option<R>,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    match pipe.as_mut() {
        Some(reader) => reader.read(buf).await,
        None => std::future::pending().await,
    }
}

async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(instant) => tokio::time::sleep_until(instant).await,
        None => std::future::pending().await,
    }
}

async fn terminate_child(
    child: &mut tokio::process::Child,
    #[cfg(unix)] process_guard: &mut UnixProcessGuard,
    #[cfg(windows)] process_guard: &mut WindowsProcessGuard,
) {
    #[cfg(unix)]
    {
        let Some(pid) = process_guard.pid else {
            return;
        };
        if process_guard.terminating_tree.is_none() {
            process_guard.terminating_tree =
                super::unix::UnixProcessTree::new(pid, process_guard.is_pgroup_leader);
        }
        if let Some(tree) = &mut process_guard.terminating_tree {
            tree.collect_descendants(true);
            tree.signal(libc::SIGTERM, true);
        }

        let exited = matches!(
            tokio::time::timeout(Duration::from_millis(200), child.wait()).await,
            Ok(Ok(_))
        );
        if exited {
            process_guard.pid = None;
        }
        if let Some(tree) = &mut process_guard.terminating_tree {
            // A child can exit before the rest of its process tree has stopped.
            tree.collect_descendants(!exited);
            tree.signal(libc::SIGKILL, !exited);
        }
        if !exited {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(TERMINATE_WAIT_SECS), child.wait())
                .await;
        }
        process_guard.disarm();
    }

    #[cfg(windows)]
    {
        process_guard.terminate();
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(TERMINATE_WAIT_SECS), child.wait()).await;
        process_guard.finish_terminated();
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(TERMINATE_WAIT_SECS), child.wait()).await;
    }
}

fn append_capped(dst: &mut Vec<u8>, src: &[u8], max_bytes: usize) {
    if max_bytes == 0 || dst.len() >= max_bytes || src.is_empty() {
        return;
    }
    let remaining = max_bytes - dst.len();
    let take = src.len().min(remaining);
    if dst.capacity() < dst.len() + take {
        let target_cap = dst
            .capacity()
            .saturating_mul(2)
            .max(dst.len() + take)
            .min(max_bytes);
        dst.reserve_exact(target_cap - dst.len());
    }
    dst.extend_from_slice(&src[..take]);
}

fn bytes_into_string_lossy(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    }
}

fn earliest_prompt_deadline(
    hard_prompt: &Option<(String, tokio::time::Instant)>,
    out_prompt: &Option<(String, tokio::time::Instant)>,
    err_prompt: &Option<(String, tokio::time::Instant)>,
) -> Option<tokio::time::Instant> {
    [hard_prompt, out_prompt, err_prompt]
        .into_iter()
        .flatten()
        .map(|(_, deadline)| *deadline)
        .min()
}

fn take_earliest_prompt(
    hard_prompt: &mut Option<(String, tokio::time::Instant)>,
    err_prompt: &mut Option<(String, tokio::time::Instant)>,
    out_prompt: &mut Option<(String, tokio::time::Instant)>,
) -> Option<String> {
    let now = tokio::time::Instant::now();
    if hard_prompt.as_ref().is_some_and(|(_, d)| *d <= now) {
        return hard_prompt.take().map(|(line, _)| line);
    }
    let idx = [
        hard_prompt.as_ref().map(|(_, d)| *d),
        err_prompt.as_ref().map(|(_, d)| *d),
        out_prompt.as_ref().map(|(_, d)| *d),
    ]
    .into_iter()
    .enumerate()
    .filter_map(|(i, d)| d.map(|instant| (i, instant)))
    .min_by_key(|&(_, d)| d)
    .map(|(i, _)| i)?;
    match idx {
        0 => hard_prompt.take().map(|(line, _)| line),
        1 => err_prompt.take().map(|(line, _)| line),
        _ => out_prompt.take().map(|(line, _)| line),
    }
}

#[allow(clippy::too_many_arguments)]
fn process_stream_chunk(
    chunk: &[u8],
    is_stderr: bool,
    pending: &mut Vec<u8>,
    on_line: &Option<Arc<dyn Fn(&str, bool) + Send + Sync>>,
    detect_prompts: bool,
    stream_prompt: &mut Option<(String, tokio::time::Instant)>,
    other_prompt: &mut Option<(String, tokio::time::Instant)>,
    hard_prompt: &mut Option<(String, tokio::time::Instant)>,
) {
    pending.extend_from_slice(chunk);

    let mut cursor = 0usize;
    while let Some(rel_nl) = pending[cursor..].iter().position(|&b| b == b'\n') {
        let nl_pos = cursor + rel_nl;
        let line_end = if nl_pos > cursor && pending[nl_pos - 1] == b'\r' {
            nl_pos - 1
        } else {
            nl_pos
        };
        let line = String::from_utf8_lossy(&pending[cursor..line_end]);
        if let Some(cb) = on_line {
            cb(&line, is_stderr);
        }
        if detect_prompts && hard_prompt.is_none() {
            if let Some(matched) = match_hard_prompt_line(&line) {
                *hard_prompt = Some((
                    matched,
                    tokio::time::Instant::now() + Duration::from_secs(PROMPT_GRACE_SECS),
                ));
            }
        }
        cursor = nl_pos + 1;
    }
    if cursor > 0 {
        pending.drain(..cursor);
    }

    if pending.len() > MAX_PENDING_LINE_BYTES {
        flush_pending_line(pending, is_stderr, on_line);
    }

    if detect_prompts {
        let grace_deadline = tokio::time::Instant::now() + Duration::from_secs(PROMPT_GRACE_SECS);
        // Re-evaluate this stream's open partial line, and extend any pending
        // partial prompt on the peer stream without clearing it or `hard_prompt`.
        *stream_prompt = None;
        if let Some((_, deadline)) = other_prompt.as_mut() {
            *deadline = grace_deadline;
        }

        if !pending.is_empty() && pending.len() <= MAX_PARTIAL_PROMPT_BYTES {
            let partial = String::from_utf8_lossy(pending);
            // If carriage-return redraws are present, check the active segment.
            let active = partial.rsplit('\r').next().unwrap_or(&partial);
            if let Some(matched) = match_hard_prompt_line(active) {
                if hard_prompt.is_none() {
                    *hard_prompt = Some((matched, grace_deadline));
                }
            } else if let Some(matched) = match_partial_prompt_line(active) {
                *stream_prompt = Some((matched, grace_deadline));
            }
        }
    }
}

fn flush_pending_line(
    pending: &mut Vec<u8>,
    is_stderr: bool,
    on_line: &Option<Arc<dyn Fn(&str, bool) + Send + Sync>>,
) {
    if pending.is_empty() {
        return;
    }
    if pending.last() == Some(&b'\r') {
        pending.pop();
    }
    if let Some(cb) = on_line {
        let line = String::from_utf8_lossy(pending);
        cb(&line, is_stderr);
    }
    pending.clear();
}

/// Returns `false` when `chunk` contains only spinner/progress-bar redraw noise
/// (CR, whitespace, backspace, ASCII spinner glyphs, Braille spinners, block progress
/// characters, and ANSI escape sequences without a newline), so an in-place spinning
/// bar cannot defeat `idle_timeout_secs` while a child installer is hung.
fn is_meaningful_activity(chunk: &[u8]) -> bool {
    if chunk.is_empty() {
        return false;
    }
    if chunk.contains(&b'\n') {
        return true;
    }
    let text = String::from_utf8_lossy(chunk);
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            match chars.next() {
                Some('[') => {
                    for part in chars.by_ref() {
                        if ('@'..='~').contains(&part) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let mut esc = false;
                    for part in chars.by_ref() {
                        if part == '\u{7}' || (esc && part == '\\') {
                            break;
                        }
                        esc = part == '\u{1b}';
                    }
                }
                _ => {}
            }
            continue;
        }
        let is_noise = ch.is_whitespace()
            || matches!(ch, '\u{0008}' | '\u{FEFF}' | '-' | '\\' | '|' | '/')
            || ('\u{2800}'..='\u{28FF}').contains(&ch)
            || ('\u{2580}'..='\u{259F}').contains(&ch);
        if !is_noise {
            return true;
        }
    }
    false
}

fn match_hard_prompt_line(raw: &str) -> Option<String> {
    let cleaned = crate::redact::sanitize_terminal_text(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    for sig in HARD_PROMPT_SIGNATURES {
        if lower.contains(sig) {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn match_partial_prompt_line(raw: &str) -> Option<String> {
    let cleaned = crate::redact::sanitize_terminal_text(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PARTIAL_PROMPT_BYTES {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    for sig in PARTIAL_PROMPT_SIGNATURES {
        if lower.contains(sig) {
            return Some(trimmed.to_string());
        }
    }
    None
}
